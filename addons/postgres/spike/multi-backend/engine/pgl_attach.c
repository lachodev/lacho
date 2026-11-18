/*
 * Lacho spike: a second backend on the shared memory the first one created.
 *
 * The first backend starts as today (pgl_backend): it creates the shared
 * memory segment (buffer pool, lock tables, PGPROC array) and runs
 * StartupXLOG. Every later backend is a fresh process image that attaches:
 * it gets the few pointers Postgres passes to a child under EXEC_BACKEND
 * (PglBackendParams, read from the first backend with pgl_backend_params),
 * takes a PGPROC of its own, and re-runs the shared-structure setup in attach
 * mode. Nothing is forked and nothing is copied from the first backend.
 */
#include "storage/pg_shmem.h"
#include "storage/shmem.h"
#include "storage/spin.h"
#include "storage/lwlock.h"
#include "storage/proc.h"
#include "storage/dsm.h"

extern slock_t *ShmemLock;
extern slock_t *ProcStructLock;
extern PGPROC *AuxiliaryProcs;
extern bool pgl_attached_backend;
extern void pgl_attach_shmem_structs(void);
extern void main_post();
extern void dsm_set_control_handle(dsm_handle h);

#define PGL_PARAMS_MAGIC 0x4C504742		/* "LPGB" */

/* What a backend needs to find the shared memory (all 4-byte fields first). */
typedef struct PglBackendParams
{
	uint32		magic;
	void	   *shmem_seg;		/* PGShmemHeader */
	slock_t    *shmem_lock;
	PGSemaphore *spinlock_semas;
	int			named_tranche_requests;
	NamedLWLockTranche *named_tranches;
	LWLockPadded *main_lwlocks;
	slock_t    *proc_struct_lock;
	PROC_HDR   *proc_global;
	PGPROC	   *aux_procs;
	PGPROC	   *prepared_procs;
	int			max_backends;
	TimestampTz start_time;
} PglBackendParams;

/* On the backend that created the shared memory: fill *p. Returns its size. */
__attribute__((export_name("pgl_backend_params")))
int
pgl_backend_params(PglBackendParams *p)
{
	p->magic = PGL_PARAMS_MAGIC;
	p->shmem_seg = UsedShmemSegAddr;
	p->shmem_lock = ShmemLock;
	p->spinlock_semas = SpinlockSemaArray;
	p->named_tranche_requests = NamedLWLockTrancheRequests;
	p->named_tranches = NamedLWLockTrancheArray;
	p->main_lwlocks = MainLWLockArray;
	p->proc_struct_lock = ProcStructLock;
	p->proc_global = ProcGlobal;
	p->aux_procs = AuxiliaryProcs;
	p->prepared_procs = PreparedXactProcs;
	p->max_backends = MaxBackends;
	p->start_time = PgStartTime;
	return (int) sizeof(PglBackendParams);
}

/* This backend's slot in the PGPROC array, or -1 before it has one. */
__attribute__((export_name("pgl_proc_number")))
int
pgl_proc_number(void)
{
	return MyProc ? (int) MyProcNumber : -1;
}

static void
PglAttachSingleUserMain(int argc, char *argv[], const char *username,
						const PglBackendParams *p, int slot)
{
	const char *dbname = NULL;

	InitStandaloneProcess(argv[0]);
	/* getpid() is one number for every backend of the module */
	MyProcPid += slot;

	InitializeGUCOptions();
	process_postgres_switches(argc, argv, PGC_POSTMASTER, &dbname);
	if (dbname == NULL)
		dbname = username;
	if (!SelectConfigFiles(userDoption, progname))
		proc_exit(1);
	checkDataDir();
	ChangeToDataDir();
	/* No CreateDataDirLockFile: the first backend holds the directory. */
	LocalProcessControlFile(false);
	process_shared_preload_libraries();
	InitializeMaxBackends();
	process_shmem_requests();
	InitializeShmemGUCs();
	InitializeWalConsistencyChecking();

	if (MaxBackends != p->max_backends)
		elog(FATAL, "attach: MaxBackends %d here, %d in shared memory",
			 MaxBackends, p->max_backends);

	/*
	 * Attach instead of CreateSharedMemoryAndSemaphores(): first the pointers
	 * that cannot be looked up, as restore_backend_variables() does.
	 */
	pgl_attached_backend = true;
	UsedShmemSegAddr = p->shmem_seg;
	InitShmemAccess(p->shmem_seg);
	dsm_set_control_handle(((PGShmemHeader *) p->shmem_seg)->dsm_control);
	ShmemLock = p->shmem_lock;
	SpinlockSemaArray = p->spinlock_semas;
	NamedLWLockTrancheRequests = p->named_tranche_requests;
	NamedLWLockTrancheArray = p->named_tranches;
	MainLWLockArray = p->main_lwlocks;
	ProcStructLock = p->proc_struct_lock;
	ProcGlobal = p->proc_global;
	AuxiliaryProcs = p->aux_procs;
	PreparedXactProcs = p->prepared_procs;
	PgStartTime = p->start_time;

	/* A PGPROC of our own from the shared free list (LWLocks need one). */
	InitProcess();

	/*
	 * Local pointers to every shared structure. ShmemInitStruct() and
	 * friends attach rather than create when IsUnderPostmaster is set.
	 */
	IsUnderPostmaster = true;
	pgl_attach_shmem_structs();
	IsUnderPostmaster = false;

	SetProcessingMode(InitProcessing);
	BaseInit();

	/* The cluster is up: with pgl_attached_backend set, InitPostgres runs no
	 * StartupXLOG and registers no ShutdownXLOG. */
	InitPostgres(dbname, InvalidOid, username, InvalidOid,
				 (!am_walsender) ? INIT_PG_LOAD_SESSION_LIBS : 0, NULL);

	if (PostmasterContext)
	{
		MemoryContextDelete(PostmasterContext);
		PostmasterContext = NULL;
	}
	SetProcessingMode(NormalProcessing);
	BeginReportingGUCOptions();
	pgstat_report_connect(MyDatabaseId);

	MessageContext = AllocSetContextCreate(TopMemoryContext, "MessageContext",
										   ALLOCSET_DEFAULT_SIZES);
	row_description_context = AllocSetContextCreate(TopMemoryContext,
													"RowDescriptionContext",
													ALLOCSET_DEFAULT_SIZES);
	MemoryContextSwitchTo(row_description_context);
	initStringInfo(&row_description_buf);
	MemoryContextSwitchTo(TopMemoryContext);
}

/*
 * Start this process image as backend `slot` (1, 2, ...) of a running
 * cluster. main() and pgl_initdb() have run here; pgl_backend() has not.
 * Returns the backend's PGPROC number.
 */
__attribute__((export_name("pgl_attach")))
int
pgl_attach(const PglBackendParams *p, int slot)
{
	if (p->magic != PGL_PARAMS_MAGIC || slot <= 0)
		return -1;

	main_post();

	char	   *single_argv[] = {
		g_argv[0],
		"--single",
		"-d", "1",
		"-B", "16", "-S", "512", "-f", "siobtnmh",
		"-D", PGDATA,
		"-F", "-O", "-j",
		WASM_PGOPTS,
		getenv("PGDATABASE"),
		NULL
	};
	int			single_argc = sizeof(single_argv) / sizeof(char *) - 1;

	optind = 1;
	setenv("PGUSER", PGUSER, 1);
	PglAttachSingleUserMain(single_argc, single_argv, PGUSER, p, slot);
	IsPostmasterEnvironment = true;
	return (int) MyProcNumber;
}
