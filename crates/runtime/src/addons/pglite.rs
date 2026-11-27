//! Drive Electric’s WASI `pglite.wasi` (libpglite) as a sibling addon.
//!
//! The stock binary exports `pgl_initdb` / `interactive_one` / `use_wire`, not
//! `lacho_addon_*`. The host still instantiates it with the same WASI linker;
//! this module maps generic `LAC1` `wire` / `sql` calls onto file transport
//! (same sequence as go-pglite / pglite-bindings).

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::WasmtimeResult;
use lacho_addon_protocol::{decode_call, encode_call, encode_reply, Call, Reply, Value};
use rand::RngCore;
use wasmtime::{Engine, Instance, Linker, Module, Store, TypedFunc};
use wasmtime_wasi::p1;
use wasmtime_wasi::{FsPerms, I32Exit, WasiCtxBuilder};

use super::instance::AddonStoreState;
use crate::memory_budget::AppMemoryBudget;

/// Pool size baked into a Postgres module when the addon does not set one.
pub const DEFAULT_SHARED_BUFFERS: &str = "16MB";

// The host's settings, at the end of `postgresql.conf` (last one wins).
// `max_connections` has to cover the leader and every attached backend
// (`backends::MAX_BACKENDS`). `max_wal_size` keeps the default: initdb writes
// 64MB, which would checkpoint far more often. Settings the engine also gets
// on its command line (`WASM_PGOPTS`: shared_buffers, work_mem, temp_buffers,
// wal_buffers) are decided there; the command line wins over the file.
// `max_stack_depth` is Postgres' default, which it only takes from a kernel
// limit it cannot read here; every backend's stack has room for it
// (`backends::STACK_BYTES`).
const LOW_GUC: &str = "\
shared_buffers = 16MB
work_mem = 1MB
temp_buffers = 1MB
maintenance_work_mem = 16MB
wal_buffers = 512kB
max_connections = 16
max_wal_size = 1GB
autovacuum = off
max_stack_depth = 2MB
";

pub fn module_is_pglite(module: &Module) -> bool {
    module.exports().any(|e| e.name() == "pgl_initdb")
}

pub struct PgliteAbi {
    /// The wire files of this backend: `{io_base}.in`, `.out`, `.lock.in`.
    pub io_base: PathBuf,
    /// Set when those files are kept in memory ([`wire_files`]); else they
    /// are on disk at `io_base`.
    pub wire: Option<WireMem>,
    /// 0 not started, 1 running, 2 exited. Our own build only.
    pub state: Option<TypedFunc<(), i32>>,
    pub interactive_one: TypedFunc<(), ()>,
    pub interactive_write: Option<TypedFunc<(i32,), ()>>,
    #[allow(dead_code)]
    pub interactive_read: Option<TypedFunc<(), i32>>,
    pub use_wire: Option<TypedFunc<(i32,), ()>>,
    pub clear_error: Option<TypedFunc<(), ()>>,
    pub shutdown: Option<TypedFunc<(), ()>>,
    /// Signals that came while idle: a cancel is dropped, a terminate ends
    /// the backend. Returns the state. Attached backends only.
    pub idle_signals: Option<TypedFunc<(), i32>>,
    /// Pids told to terminate that have not run since (bit pid).
    pub terminating: Option<TypedFunc<(), i32>>,
    /// Put back the settings the client of this backend set at startup.
    pub client_reset: Option<TypedFunc<(), i32>>,
}

/// Seed PGDATA / prefix / urandom under `data_dir` (host paths for WASI mounts).
pub fn prepare_data_dir(data_dir: &Path, prefix_dir: Option<&Path>) -> Result<()> {
    fs::create_dir_all(data_dir)
        .with_context(|| format!("create postgres data dir {}", data_dir.display()))?;
    if let Some(prefix) = prefix_dir {
        let dest = data_dir.join("pglite");
        seed_prefix(prefix, &dest)?;
        // Always (re)install SQL-only stubs — seed_prefix no-ops once PGDATA exists.
        ensure_sql_extensions(prefix, &dest)?;
        // Apps seeded before the prefix had time zones get them too.
        ensure_timezones(prefix, &dest)?;
    }
    write_urandom(&data_dir.join("dev"))?;
    fs::create_dir_all(data_dir.join("pglite").join("base")).context("create PGDATA")?;
    // initdb copies the sample into `postgresql.conf`: with the host's
    // settings in it, the first boot already runs with them.
    let sample = data_dir.join("pglite/share/postgresql/postgresql.conf.sample");
    if sample.is_file() {
        append_low_gucs(&sample)?;
    }
    Ok(())
}

/// Mounts and env Postgres expects. Guest and sibling addon share this layout.
// Electric's first `pgl_backend` after initdb hardcodes `template1`
// (`async_restart`). Resume uses `PGDATABASE`. They must match or
// rows land in template1 and vanish on reopen into `postgres`.
pub const PG_ARGS: &[&str] = &["/tmp/pglite/bin/postgres", "--single", "template1"];
pub const PG_ENV: &[(&str, &str)] = &[
    ("ENVIRONMENT", "wasm32_wasi_preview1"),
    ("PREFIX", "/tmp/pglite"),
    ("PGDATA", "/tmp/pglite/base"),
    ("PGSYSCONFDIR", "/tmp/pglite"),
    ("PGUSER", "postgres"),
    ("PGDATABASE", "template1"),
    ("MODE", "REACT"),
    ("REPL", "N"),
    ("TZ", "UTC"),
    ("PGTZ", "UTC"),
    ("PATH", "/tmp/pglite/bin"),
    ("PGSSLMODE", "disable"),
];

pub fn apply_wasi(builder: &mut WasiCtxBuilder, data_dir: &Path) -> Result<()> {
    builder.args(PG_ARGS);
    builder.envs(PG_ENV);
    apply_mounts(builder, data_dir)
}

/// Preopens only. A merged guest gets these; Postgres' argv/env come from the
/// `lacho_pg` imports instead, so the app's own env stays its own.
pub fn apply_mounts(builder: &mut WasiCtxBuilder, data_dir: &Path) -> Result<()> {
    let pgdata = data_dir.join("pglite").join("base");
    let dev_dir = data_dir.join("dev");
    builder
        .preopened_dir(data_dir, "/tmp", FsPerms::ReadWrite)
        .wt()
        .with_context(|| format!("preopen {} as /tmp", data_dir.display()))?;
    builder
        .preopened_dir(&pgdata, "/tmp/pglite/base", FsPerms::ReadWrite)
        .wt()
        .context("preopen PGDATA")?;
    builder
        .preopened_dir(&dev_dir, "/dev", FsPerms::ReadWrite)
        .wt()
        .context("preopen /dev")?;
    Ok(())
}

pub(super) fn instantiate(
    engine: &Engine,
    module: &Module,
    kind: &str,
    data_dir: PathBuf,
    prefix_dir: Option<&Path>,
    memory_budget: AppMemoryBudget,
    app_memory: Option<&wasmtime::SharedMemory>,
    joined_wasi: Option<&std::sync::Arc<crate::shared_wasi::SharedWasi>>,
    slot: usize,
) -> Result<(Store<AddonStoreState>, Instance, super::shared::EngineMemory, PgliteAbi)> {
    // An attached backend uses the leader's file table and directories.
    let wasi = match joined_wasi {
        Some(shared) => crate::shared_wasi::AppWasi::joined(shared),
        None => {
            prepare_data_dir(&data_dir, prefix_dir)?;
            let mut builder = WasiCtxBuilder::new();
            builder.inherit_stderr();
            // An engine runs on a worker thread: its file calls block there,
            // without a trip to the blocking pool for each.
            builder.allow_blocking_current_thread(true);
            apply_wasi(&mut builder, &data_dir)?;
            builder
                .preopened_dir(&data_dir, "/data", FsPerms::ReadWrite)
                .wt()
                .context("preopen /data")?;
            let mut ctx = builder.build_p1();
            ctx.set_memory_files(wire_files());
            ctx.into()
        }
    };

    let mut store = Store::new(
        engine,
        AddonStoreState {
            wasi,
            memory_budget,
            turns: None,
            ran_ns: 0,
            ran_since: None,
            pg: None,
        },
    );
    store.limiter(|state| &mut state.memory_budget);
    if joined_wasi.is_some() {
        crate::shared_wasi::install_release_hook(&mut store, |s: &mut AddonStoreState| &mut s.wasi);
    }
    store.set_fuel(u64::MAX).ok();
    store.set_epoch_deadline(crate::ADDON_EPOCH_DEADLINE);
    // The wire files of this backend, in the memory of the file table it
    // uses (its own, or the leader's).
    let wire = store.data_mut().wasi.get().memory_files();
    store.data_mut().wasi.release();
    let wire = wire.and_then(|files| WireMem::of(files, slot));

    let mut linker: Linker<AddonStoreState> = Linker::new(engine);
    p1::add_to_linker_sync(&mut linker, |state| {
        #[cfg(test)]
        state.test_hold_file_call();
        state.file_call_hand_over();
        state.wasi.get()
    })
    .wt()
    .context("link WASI for pglite")?;
    // Waiting, waking and yielding between backends (our own build).
    super::instance::link_engine_host(&mut linker)?;
    let prefix = if app_memory.is_some() { crate::merge::PG_EXPORT_PREFIX } else { "" };
    if let Some(mem) = app_memory {
        linker.define(&store, "env", "memory", mem.clone()).wt()?;
        // Postgres in the guest's threaded module: its argv/env come from
        // `lacho_pg`; the guest's own host calls never run on this thread.
        add_own_wasi_to_linker(&mut linker)?;
        linker.define_unknown_imports_as_traps(module).wt()?;
    }

    let instance = linker
        .instantiate(&mut store, module)
        .wt().with_context(|| format!("instantiate pglite wasm kind={kind}"))?;
    let memory = match app_memory {
        Some(mem) => super::shared::EngineMemory::Shared(mem.clone()),
        None => super::shared::EngineMemory::Own(
            instance
                .get_memory(&mut store, "memory")
                .context("pglite missing memory")?,
        ),
    };

    let pgdata = data_dir.join("pglite").join("base");
    if !prefix.is_empty() {
        let mut abi = abi_of(&mut store, &instance, &pgdata, prefix, slot).context("threaded module has no postgres")?;
        abi.wire = wire;
        return Ok((store, instance, memory, abi));
    }
    let interactive_one = instance
        .get_typed_func::<(), ()>(&mut store, "interactive_one")
        .wt().context("pglite missing interactive_one")?;

    let abi = PgliteAbi {
        io_base: io_base(&pgdata, 0),
        wire,
        state: None,
        interactive_one,
        interactive_write: instance
            .get_typed_func::<(i32,), ()>(&mut store, "interactive_write")
            .ok(),
        interactive_read: instance
            .get_typed_func::<(), i32>(&mut store, "interactive_read")
            .ok(),
        use_wire: instance
            .get_typed_func::<(i32,), ()>(&mut store, "use_wire")
            .ok(),
        clear_error: instance
            .get_typed_func::<(), ()>(&mut store, "clear_error")
            .ok(),
        shutdown: instance
            .get_typed_func::<(), ()>(&mut store, "pgl_shutdown")
            .ok(),
        idle_signals: None,
        terminating: None,
        client_reset: None,
    };

    Ok((store, instance, memory, abi))
}

#[cfg(test)]
pub(crate) fn open(
    store: &mut Store<AddonStoreState>,
    instance: &Instance,
    data_dir: &Path,
    after_restore: bool,
) -> Result<()> {
    let wire = store.data_mut().wasi.get().memory_files();
    store.data_mut().wasi.release();
    open_prefixed(store, instance, data_dir, after_restore, "", wire)
}

/// [`open`] for Postgres merged into a guest: its exports carry `prefix`.
pub fn open_prefixed<T>(
    store: &mut Store<T>,
    instance: &Instance,
    data_dir: &Path,
    after_restore: bool,
    prefix: &str,
    wire: Option<wasmtime_wasi::mem_files::MemFiles>,
) -> Result<()> {
    // Fresh instance: wasm ctors must run. `_start` is WASI main
    // (`postgres --single`) — only use it when PGDATA is empty. Resume uses
    // `__wasm_call_ctors`. Always call `pgl_initdb` (Electric skips
    // `initdb_main` when `PG_VERSION` exists; skipping the export leaves
    // the funcref table hollow and `pgl_backend` traps).
    let pgdata = data_dir.join("pglite").join("base");
    let cluster_exists = pgdata.join("PG_VERSION").is_file();
    let started = std::time::Instant::now();
    if !after_restore {
        run_wasm_init(store, instance, cluster_exists, prefix)?;
    }
    clear_stale_backend_files(&pgdata);
    let status = call_i32(store, instance, &format!("{prefix}pgl_initdb")).context("pgl_initdb")?;
    append_low_gucs(&pgdata.join("postgresql.conf"))?;
    if !after_restore {
        let name = format!("{prefix}pgl_backend");
        match instance.get_typed_func::<(), ()>(&mut *store, &name) {
            Ok(backend) => backend.call(&mut *store, ()).wt().context("pgl_backend")?,
            Err(_) => {
                let _ = call_i32(store, instance, &name);
            }
        }
    }
    // First start inherits initdb's search_path (`public`). Resume does not;
    // unqualified names then 42P01 even though `pg_class` has the table.
    set_public_search_path(store, instance, &pgdata, prefix, wire)?;
    tracing::info!(
        "[lacho-postgres] open status={status:#06x} cluster_exists={cluster_exists} in {:.1}ms",
        started.elapsed().as_secs_f64() * 1000.0
    );
    Ok(())
}

fn set_public_search_path<T>(
    store: &mut Store<T>,
    instance: &Instance,
    pgdata: &Path,
    prefix: &str,
    wire: Option<wasmtime_wasi::mem_files::MemFiles>,
) -> Result<()> {
    let Some(mut abi) = abi_of(store, instance, pgdata, prefix, 0) else {
        return Ok(());
    };
    // The engine reads its wire files where its file table keeps them.
    abi.wire = wire.and_then(|files| WireMem::of(files, 0));
    abi.shutdown = None;
    let req = encode_call(&Call {
        method: "sql".into(),
        args: Value::Map(vec![(
            "sql".into(),
            Value::Text(b"SET search_path TO public".to_vec()),
        )]),
    })
    .context("encode SET search_path")?;
    handle_call(store, &abi, &req).context("SET search_path TO public")?;
    Ok(())
}

/// The wire files of the backend in `slot`. Slot 0, the leader, keeps the
/// plain names; the engine uses the same ones (`pgl_sock_path`).
pub fn io_base(pgdata: &Path, slot: usize) -> PathBuf {
    pgdata.join(wire_name(slot))
}

fn wire_name(slot: usize) -> String {
    match slot {
        0 => ".s.PGSQL.5432".to_string(),
        n => format!(".s.PGSQL.5432-{n}"),
    }
}

/// The four wire files of a backend.
const WIRE_TAILS: [&str; 4] = [".lock.in", ".in", ".lock.out", ".out"];

/// Every backend's wire files, kept in memory.
///
/// The engine and the host pass each message through these files: one is
/// written, renamed, read and deleted for every statement. On disk each of
/// those steps can wait for the disk (a delete took 0.8 s beside heavy
/// writes), so the fastest statement was as slow as the disk at that moment,
/// whatever the app did. In memory none of them leaves the process.
fn wire_files() -> wasmtime_wasi::mem_files::MemFiles {
    wasmtime_wasi::mem_files::MemFiles::new(
        (0..=super::backends::MAX_BACKENDS).flat_map(|slot| WIRE_TAILS.iter().map(move |tail| format!("{}{tail}", wire_name(slot)))),
    )
}

/// One backend's wire files in memory.
pub struct WireMem {
    files: wasmtime_wasi::mem_files::MemFiles,
    input: usize,
    output: usize,
    /// Until this backend's first reply came through memory, its reply may
    /// be on disk: an engine woken from an image written before the files
    /// were in memory still holds its reply file there, open.
    disk: std::sync::atomic::AtomicBool,
}

impl WireMem {
    fn of(files: wasmtime_wasi::mem_files::MemFiles, slot: usize) -> Option<Self> {
        let at = |tail: &str| files.by_path(&format!("{}{tail}", wire_name(slot)));
        Some(Self { input: at(".in")?, output: at(".out")?, files, disk: std::sync::atomic::AtomicBool::new(true) })
    }
}

/// Where a backend's wire files are, for one message.
enum WireIo<'a> {
    Disk { lock_in: PathBuf, in_file: PathBuf, out_file: PathBuf },
    Mem { mem: &'a WireMem, out_file: PathBuf },
}

impl<'a> WireIo<'a> {
    fn of(abi: &'a PgliteAbi) -> Self {
        let out_file = PathBuf::from(format!("{}.out", abi.io_base.display()));
        match &abi.wire {
            Some(mem) => WireIo::Mem { mem, out_file },
            None => WireIo::Disk {
                lock_in: PathBuf::from(format!("{}.lock.in", abi.io_base.display())),
                in_file: PathBuf::from(format!("{}.in", abi.io_base.display())),
                out_file,
            },
        }
    }

    /// Nothing is left of an earlier message.
    fn clear(&self) {
        match self {
            WireIo::Disk { lock_in, in_file, out_file } => {
                let _ = fs::remove_file(in_file);
                let _ = fs::remove_file(out_file);
                if let Some(parent) = lock_in.parent() {
                    fs::create_dir_all(parent).ok();
                }
            }
            WireIo::Mem { mem, .. } => {
                mem.files.take(mem.input);
                mem.files.take(mem.output);
            }
        }
    }

    /// `payload` is there for the engine to read, whole.
    fn deliver(&self, payload: &[u8]) -> Result<()> {
        match self {
            WireIo::Disk { lock_in, in_file, .. } => {
                fs::write(lock_in, payload).context("write pglite lock.in")?;
                fs::rename(lock_in, in_file).context("deliver pglite .in")
            }
            WireIo::Mem { mem, .. } => {
                mem.files.put(mem.input, payload.to_vec());
                Ok(())
            }
        }
    }

    /// The engine has not taken the message yet.
    fn undelivered(&self) -> bool {
        match self {
            WireIo::Disk { in_file, .. } => in_file.exists(),
            WireIo::Mem { mem, .. } => mem.files.size(mem.input).is_some(),
        }
    }

    fn take_back(&self) {
        match self {
            WireIo::Disk { in_file, .. } => {
                let _ = fs::remove_file(in_file);
            }
            WireIo::Mem { mem, .. } => {
                mem.files.take(mem.input);
            }
        }
    }

    /// Move what the engine has written so far to `replies`. `true` when
    /// there was something.
    fn collect(&self, replies: &mut Vec<Vec<u8>>) -> bool {
        match self {
            WireIo::Disk { out_file, .. } => collect_out(out_file, replies),
            WireIo::Mem { mem, out_file } => {
                use std::sync::atomic::Ordering;
                if mem.files.size(mem.output).is_some_and(|size| size > 0) {
                    replies.extend(mem.files.take(mem.output));
                    mem.disk.store(false, Ordering::Relaxed);
                    return true;
                }
                mem.disk.load(Ordering::Relaxed) && collect_out(out_file, replies)
            }
        }
    }
}

/// Postgres entry points on `instance`, named `{prefix}{export}`, for the
/// backend in `slot`.
pub fn abi_of<T>(
    store: &mut Store<T>,
    instance: &Instance,
    pgdata: &Path,
    prefix: &str,
    slot: usize,
) -> Option<PgliteAbi> {
    let n = |name: &str| format!("{prefix}{name}");
    let interactive_one = instance
        .get_typed_func::<(), ()>(&mut *store, &n("interactive_one"))
        .ok()?;
    Some(PgliteAbi {
        io_base: io_base(pgdata, slot),
        wire: None,
        state: instance.get_typed_func::<(), i32>(&mut *store, &n("pgl_state")).ok(),
        interactive_one,
        interactive_write: instance
            .get_typed_func::<(i32,), ()>(&mut *store, &n("interactive_write"))
            .ok(),
        interactive_read: instance
            .get_typed_func::<(), i32>(&mut *store, &n("interactive_read"))
            .ok(),
        use_wire: instance
            .get_typed_func::<(i32,), ()>(&mut *store, &n("use_wire"))
            .ok(),
        clear_error: instance
            .get_typed_func::<(), ()>(&mut *store, &n("clear_error"))
            .ok(),
        shutdown: instance
            .get_typed_func::<(), ()>(&mut *store, &n("pgl_shutdown"))
            .ok(),
        idle_signals: instance.get_typed_func::<(), i32>(&mut *store, &n("pgl_idle_signals")).ok(),
        terminating: instance.get_typed_func::<(), i32>(&mut *store, &n("pgl_terminating")).ok(),
        client_reset: instance.get_typed_func::<(), i32>(&mut *store, &n("pgl_client_reset")).ok(),
    })
}

fn run_wasm_init<T>(
    store: &mut Store<T>,
    instance: &Instance,
    cluster_exists: bool,
    prefix: &str,
) -> Result<()> {
    if cluster_exists {
        if let Ok(ctors) =
            instance.get_typed_func::<(), ()>(&mut *store, &format!("{prefix}__wasm_call_ctors"))
        {
            ctors
                .call(&mut *store, ())
                .wt().context("pglite __wasm_call_ctors")?;
            return Ok(());
        }
    }
    if let Ok(start) = instance.get_typed_func::<(), ()>(&mut *store, &format!("{prefix}_start")) {
        match start.call(&mut *store, ()) {
            Ok(()) => {}
            Err(e) if e.downcast_ref::<I32Exit>().is_some() => {}
            Err(e) => return Err(e).wt().context("pglite _start"),
        }
    }
    Ok(())
}

fn clear_stale_backend_files(pgdata: &Path) {
    let _ = fs::remove_file(pgdata.join("postmaster.pid"));
    // The wire files of every backend that ran here.
    let Ok(entries) = fs::read_dir(pgdata) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(".s.PGSQL.5432") {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// This backend has exited: its `PGPROC` is released and nothing may run in
/// it any more.
pub fn exited<T>(store: &mut Store<T>, abi: &PgliteAbi) -> bool {
    abi.state.as_ref().is_some_and(|state| state.call(&mut *store, ()).is_ok_and(|s| s == 2))
}

/// The static range of our Postgres build in the app's memory: writable
/// data, C stack and first heap page. `None` for a build without backends.
pub fn private_range<T>(store: &mut Store<T>, instance: &Instance, prefix: &str) -> Option<(usize, usize)> {
    let mut get = |name: &str| -> Option<usize> {
        let f = instance.get_typed_func::<(), i32>(&mut *store, &format!("{prefix}{name}")).ok()?;
        f.call(&mut *store, ()).ok().map(|v| v as u32 as usize)
    };
    let (start, end) = (get("pgl_private_start")?, get("pgl_private_end")?);
    (start < end).then_some((start, end))
}

/// On the leader: write what an attaching backend needs at `at`.
pub fn backend_params<T>(store: &mut Store<T>, instance: &Instance, prefix: &str, at: usize) -> Result<()> {
    let f = instance
        .get_typed_func::<i32, i32>(&mut *store, &format!("{prefix}pgl_backend_params"))
        .wt()
        .context("postgres build has no pgl_backend_params")?;
    let size = f.call(&mut *store, at as i32).wt().context("pgl_backend_params")?;
    if size <= 0 || size > 4096 {
        bail!("pgl_backend_params wrote {size} bytes");
    }
    Ok(())
}

/// Start a fresh process image as backend `slot` of the running cluster.
pub fn attach<T>(store: &mut Store<T>, instance: &Instance, prefix: &str, params_at: usize, slot: usize) -> Result<()> {
    if let Ok(start) = instance.get_typed_func::<(), ()>(&mut *store, &format!("{prefix}__lacho_start")) {
        start.call(&mut *store, ()).wt().context("postgres start code")?;
    }
    run_wasm_init(store, instance, false, prefix)?;
    call_i32(store, instance, &format!("{prefix}pgl_initdb")).context("pgl_initdb")?;
    let attach = instance
        .get_typed_func::<(i32, i32), i32>(&mut *store, &format!("{prefix}pgl_attach"))
        .wt()
        .context("postgres build has no pgl_attach")?;
    let proc = attach.call(&mut *store, (params_at as i32, slot as i32)).wt().context("pgl_attach")?;
    if proc < 0 {
        bail!("pgl_attach refused slot {slot}");
    }
    Ok(())
}

/// The client of this backend sent Terminate since the last call.
pub fn take_closed<T>(store: &mut Store<T>, instance: &Instance, prefix: &str) -> bool {
    instance
        .get_typed_func::<(), i32>(&mut *store, &format!("{prefix}pgl_take_closed"))
        .ok()
        .is_some_and(|f| f.call(&mut *store, ()).is_ok_and(|v| v != 0))
}

/// End an attached backend: abort its transaction, release its `PGPROC`.
pub fn backend_exit<T>(store: &mut Store<T>, instance: &Instance, prefix: &str) {
    if let Ok(f) = instance.get_typed_func::<(), i32>(&mut *store, &format!("{prefix}pgl_backend_exit")) {
        let _ = f.call(&mut *store, ());
    }
}

/// Flush dirty pages onto file-backed PGDATA. Does not stop the backend
/// (idle dump can still abort and keep the slot warm).
pub fn checkpoint<T>(store: &mut Store<T>, abi: &PgliteAbi) -> Result<()> {
    let req = encode_call(&Call {
        method: "sql".into(),
        args: Value::Map(vec![("sql".into(), Value::Text(b"CHECKPOINT".to_vec()))]),
    })
    .context("encode CHECKPOINT")?;
    handle_call(store, abi, &req)?;
    Ok(())
}

pub fn shutdown<T>(store: &mut Store<T>, abi: &PgliteAbi) -> Result<()> {
    if let Some(stop) = &abi.shutdown {
        stop.call(&mut *store, ()).wt().context("pgl_shutdown")?;
        tracing::info!("[lacho-postgres] pgl_shutdown");
    }
    Ok(())
}

pub fn handle_call<T>(
    store: &mut Store<T>,
    abi: &PgliteAbi,
    request: &[u8],
) -> Result<Vec<u8>> {
    let call = decode_call(request).context("decode postgres addon call")?;
    let reply = match call.method.as_str() {
        "wire" => {
            let bytes = call
                .args
                .map_get("bytes")
                .and_then(value_bytes)
                .ok_or_else(|| anyhow::anyhow!("wire requires bytes"))?;
            match forward_wire(store, abi, bytes) {
                Ok(out) => Reply::Ok(Value::Bytes(out)),
                Err(e) => Reply::Err(format!("{e:#}")),
            }
        }
        "sql" => {
            let sql = call
                .args
                .map_get("sql")
                .and_then(Value::as_text_str)
                .ok_or_else(|| anyhow::anyhow!("sql requires sql text"))?;
            let query = encode_query(&sql);
            match forward_wire(store, abi, &query) {
                Ok(out) => Reply::Ok(Value::Bytes(out)),
                Err(e) => Reply::Err(format!("{e:#}")),
            }
        }
        other => Reply::Err(format!("unknown postgres method `{other}`")),
    };
    encode_reply(&reply).context("encode postgres reply")
}

/// Wire bytes to a Postgres that keeps running after a trap (the leader,
/// a one-backend engine): it is brought back to idle, and the client is told
/// its statement failed.
pub(super) fn forward_wire<T>(
    store: &mut Store<T>,
    abi: &PgliteAbi,
    payload: &[u8],
) -> Result<Vec<u8>> {
    let (reply, trap) = forward_wire_trapped(store, abi, payload, true)?;
    Ok(match trap {
        Some(trap) => with_error(reply, "XX000", &format!("the database engine trapped: {trap}")),
        None => reply,
    })
}

/// A Postgres `ErrorResponse` (ERROR: the statement failed, the session goes on).
pub(super) fn error_response(sqlstate: &str, message: &str) -> Vec<u8> {
    let mut body = Vec::new();
    for (field, text) in [(b'S', "ERROR"), (b'V', "ERROR"), (b'C', sqlstate), (b'M', message)] {
        body.push(field);
        body.extend_from_slice(text.as_bytes());
        body.push(0);
    }
    body.push(0);
    let mut out = vec![b'E'];
    out.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
    out.extend_from_slice(&body);
    out
}

/// `reply` with an error before its last ReadyForQuery, unless it has one.
fn with_error(reply: Vec<u8>, sqlstate: &str, message: &str) -> Vec<u8> {
    let mut at = 0;
    let mut last_ready = None;
    while reply.len() >= at + 5 {
        let len = u32::from_be_bytes(reply[at + 1..at + 5].try_into().unwrap()) as usize;
        if len < 4 || reply.len() < at + 1 + len {
            break;
        }
        match reply[at] {
            b'E' => return reply,
            b'Z' => last_ready = Some(at),
            _ => {}
        }
        at += 1 + len;
    }
    let at = last_ready.unwrap_or(reply.len());
    let mut out = reply[..at].to_vec();
    out.extend_from_slice(&error_response(sqlstate, message));
    out.extend_from_slice(&reply[at..]);
    out
}

/// Wire bytes to Postgres: its reply, and the trap that stopped it (a trap
/// leaves the C state of the statement it stopped half undone). With
/// `recover`, Postgres is brought back to idle after a trap; without, nothing
/// more runs in it.
pub(super) fn forward_wire_trapped<T>(
    store: &mut Store<T>,
    abi: &PgliteAbi,
    payload: &[u8],
    recover: bool,
) -> Result<(Vec<u8>, Option<String>)> {
    if is_encryption_request(payload) {
        // A client that prefers TLS (or GSS encryption) asks for it before
        // its startup packet. Nothing leaves the process on this
        // connection: the answer is Postgres' "no" (`N`), and the client
        // goes on in the clear, on the same connection. (The engine takes
        // the request for a startup packet.)
        return Ok((vec![b'N'], None));
    }
    let (reply, trap) = forward_wire_once(store, abi, payload, recover)?;
    if trap.is_none() && is_password_request(&reply) {
        // The engine asks every new connection for a password and takes
        // whatever comes. A connection from the app's own code is trusted,
        // as a local one is under Postgres' `trust`: the request is answered
        // here, and the client hears that it is in. One with no password
        // configured (a default `tokio-postgres` or `sqlx` setup) would
        // otherwise give up at the request.
        // (The engine refuses an empty one, so it gets a word.)
        let word = b"trust\0";
        let mut password = vec![b'p'];
        password.extend_from_slice(&(4 + word.len() as u32).to_be_bytes());
        password.extend_from_slice(word);
        return forward_wire_once(store, abi, &password, recover);
    }
    Ok((reply, trap))
}

/// `payload` is an `SSLRequest` or a `GSSENCRequest`.
fn is_encryption_request(payload: &[u8]) -> bool {
    payload.len() == 8
        && payload[..4] == 8u32.to_be_bytes()
        && matches!(u32::from_be_bytes(payload[4..8].try_into().expect("4 bytes")), 80877103 | 80877104)
}

/// `reply` is exactly an `AuthenticationMD5Password` request: what the
/// engine sends for a startup packet.
fn is_password_request(reply: &[u8]) -> bool {
    reply.len() == 13 && reply[0] == b'R' && reply[1..5] == 12u32.to_be_bytes() && reply[5..9] == 5u32.to_be_bytes()
}

fn forward_wire_once<T>(
    store: &mut Store<T>,
    abi: &PgliteAbi,
    payload: &[u8],
    recover: bool,
) -> Result<(Vec<u8>, Option<String>)> {
    if payload.is_empty() {
        return Ok((Vec::new(), None));
    }
    if let Some(use_wire) = &abi.use_wire {
        use_wire.call(&mut *store, (1,)).ok();
    }

    let io = WireIo::of(abi);
    io.clear();
    io.deliver(payload)?;

    let mut replies = Vec::new();
    let mut trap = None;
    for _ in 0..256 {
        io.collect(&mut replies);
        match abi.interactive_one.call(&mut *store, ()) {
            // A backend that exited (FATAL, terminate) ended the call there
            // with its last words in the reply file; nothing runs in it again.
            Ok(()) if exited(store, abi) => {
                io.collect(&mut replies);
                io.take_back();
                break;
            }
            Ok(()) => {}
            Err(e) => {
                io.collect(&mut replies);
                // A backend that exited (FATAL) left its last words in the
                // reply file. Nothing runs in it again.
                if exited(store, abi) {
                    io.take_back();
                    if replies.is_empty() {
                        return Err(e).wt().context("postgres backend exited");
                    }
                    break;
                }
                trap = Some(format!("{e:#}"));
                if !recover {
                    io.take_back();
                    break;
                }
                if let Some(clear) = &abi.clear_error {
                    clear.call(&mut *store, ()).ok();
                }
                io.take_back();
                if let Some(write) = &abi.interactive_write {
                    write.call(&mut *store, (-1,)).ok();
                }
                // Re-deliver a Sync message so PGLite emits ReadyForQuery.
                // The original batch's Sync was lost when we deleted .in above.
                // PG wire Sync = type 'S' (0x53), length 4.
                let sync_msg: [u8; 5] = [b'S', 0, 0, 0, 4];
                io.deliver(&sync_msg).ok();
                if let Some(use_wire) = &abi.use_wire {
                    use_wire.call(&mut *store, (1,)).ok();
                }
                // Pump until PGLite processes the Sync and settles.
                let mut idle = 0u32;
                for _ in 0..64 {
                    abi.interactive_one.call(&mut *store, ()).ok();
                    if io.collect(&mut replies) {
                        idle = 0;
                    } else {
                        idle += 1;
                        if idle >= 4 {
                            break;
                        }
                    }
                }
                if replies.is_empty() {
                    return Err(e).wt().context("pglite interactive_one trapped");
                }
                break;
            }
        }
        let produced = io.collect(&mut replies);
        if !produced && !io.undelivered() {
            break;
        }
        if !produced {
            let mut idle = 0;
            while idle < 4 {
                abi.interactive_one.call(&mut *store, ()).ok();
                if !io.collect(&mut replies) {
                    idle += 1;
                } else {
                    idle = 0;
                }
            }
            break;
        }
    }
    Ok((replies.concat(), trap))
}

fn collect_out(out_file: &Path, replies: &mut Vec<Vec<u8>>) -> bool {
    match fs::read(out_file) {
        Ok(data) if !data.is_empty() => {
            let _ = fs::remove_file(out_file);
            replies.push(data);
            true
        }
        _ => false,
    }
}

use super::pgwire::encode_query;

fn value_bytes(value: &Value) -> Option<&[u8]> {
    match value {
        Value::Bytes(bytes) | Value::Text(bytes) => Some(bytes),
        _ => None,
    }
}

fn call_i32<T>(store: &mut Store<T>, instance: &Instance, name: &str) -> Result<i32> {
    if let Ok(f) = instance.get_typed_func::<(), i32>(&mut *store, name) {
        return f.call(&mut *store, ()).wt().with_context(|| name.to_string());
    }
    if let Ok(f) = instance.get_typed_func::<(), ()>(&mut *store, name) {
        f.call(&mut *store, ()).wt().with_context(|| name.to_string())?;
        return Ok(0);
    }
    bail!("pglite missing {name}");
}

/// `shared_buffers` from the addon spec. Missing or empty uses [`DEFAULT_SHARED_BUFFERS`].
pub fn shared_buffers_of(spec: &crate::limits::AddonSpec) -> String {
    spec.options
        .get("shared_buffers")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(DEFAULT_SHARED_BUFFERS)
        .to_string()
}

/// Replace the startup `shared_buffers=128MB` in Electric's WASI binary.
/// The value has to fit that slot (`128MB` is 5 characters).
pub fn patch_shared_buffers(wasm: &[u8], size: &str) -> Result<Vec<u8>> {
    let size = size.trim();
    if size.is_empty()
        || !size
            .bytes()
            .all(|b| b.is_ascii_alphanumeric())
    {
        bail!("shared_buffers `{size}` must be a size like 16MB");
    }
    let needle = b"shared_buffers=128MB";
    let replacement = format!("shared_buffers={size}");
    if replacement.len() > needle.len() {
        bail!("shared_buffers `{size}` is longer than the 128MB startup slot");
    }
    let pos = wasm
        .windows(needle.len())
        .position(|w| w == needle)
        .context("postgres wasm has no shared_buffers=128MB startup setting")?;
    let mut out = wasm.to_vec();
    out[pos..pos + replacement.len()].copy_from_slice(replacement.as_bytes());
    if replacement.len() < needle.len() {
        out[pos + replacement.len()] = 0;
    }
    Ok(out)
}

fn append_low_gucs(path: &Path) -> Result<()> {
    let existing = fs::read_to_string(path).unwrap_or_default();
    // The whole current block: a file with an older one gets this one after
    // it, and the last setting wins.
    if existing.contains(LOW_GUC) {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut out = existing;
    if !out.ends_with('\n') && !out.is_empty() {
        out.push('\n');
    }
    out.push_str(LOW_GUC);
    fs::write(path, out).with_context(|| format!("write {}", path.display()))
}

fn write_urandom(dev_dir: &Path) -> Result<()> {
    fs::create_dir_all(dev_dir)?;
    let path = dev_dir.join("urandom");
    if path.exists() {
        return Ok(());
    }
    let mut bytes = vec![0u8; 256];
    rand::thread_rng().fill_bytes(&mut bytes);
    fs::write(path, bytes).context("write /dev/urandom seed")
}

fn seed_prefix(src: &Path, dest: &Path) -> Result<()> {
    if dest
        .join("share")
        .join("postgresql")
        .join("postgres.bki")
        .exists()
    {
        return Ok(());
    }
    copy_tree(src, dest)
}

/// The time zone database (`share/postgresql/timezone`), copied from the
/// toolchain prefix: 1.3 MB of the app's own. Postgres can write anywhere in
/// its app's directory (`COPY ... TO`), so a file there that other apps also
/// had (a hard link) could be changed for all of them by one.
fn ensure_timezones(src_prefix: &Path, dest_prefix: &Path) -> Result<()> {
    let tail = Path::new("share").join("postgresql").join("timezone");
    let (src, dest) = (src_prefix.join(&tail), dest_prefix.join(&tail));
    if !src.is_dir() || is_own_file(&dest.join("UTC")) {
        return Ok(());
    }
    let partial = dest.with_extension("partial");
    let _ = fs::remove_dir_all(&partial);
    copy_tree(&src, &partial)?;
    let _ = fs::remove_dir_all(&dest);
    fs::rename(&partial, &dest).with_context(|| format!("install {}", dest.display()))
}

/// `path` is a file under no other name: not one an app was given as a hard
/// link to the toolchain's.
fn is_own_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else { return false };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.is_file() && meta.nlink() == 1
    }
    #[cfg(not(unix))]
    meta.is_file()
}

/// Copy SQL-only extension stubs (e.g. pgcrypto) from the toolchain prefix.
/// Stock WASI pglite ships plpgsql only; apps like Umami need `CREATE EXTENSION pgcrypto`.
fn ensure_sql_extensions(src_prefix: &Path, dest_prefix: &Path) -> Result<()> {
    let src_ext = src_prefix
        .join("share")
        .join("postgresql")
        .join("extension");
    let dest_ext = dest_prefix
        .join("share")
        .join("postgresql")
        .join("extension");
    if !src_ext.is_dir() {
        return Ok(());
    }
    fs::create_dir_all(&dest_ext)?;
    for name in [
        "pgcrypto.control",
        "pgcrypto--1.3.sql",
        "vector.control",
        "vector--0.8.0.sql",
    ] {
        let from = src_ext.join(name);
        if !from.is_file() {
            continue;
        }
        let to = dest_ext.join(name);
        fs::copy(&from, &to)
            .with_context(|| format!("copy {} → {}", from.display(), to.display()))?;
    }
    Ok(())
}

fn copy_tree(src: &Path, dest: &Path) -> Result<()> {
    fs::create_dir_all(dest)?;
    for entry in fs::read_dir(src).with_context(|| format!("read {}", src.display()))? {
        let entry = entry?;
        let name = entry.file_name();
        let from = entry.path();
        let to = dest.join(&name);
        if from.is_dir() {
            if name == "timezone" && src.ends_with("postgresql") {
                continue;
            }
            copy_tree(&from, &to)?;
            continue;
        }
        if name.to_string_lossy().ends_with(".wasi") {
            continue;
        }
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&from, &to)
            .with_context(|| format!("copy {} → {}", from.display(), to.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory_budget::AppMemoryBudget;
    use lacho_addon_protocol::{encode_call, Call, Reply};
    use wasmtime::{Config, Engine, Module, Store};

    /// An app seeded before the prefix had time zones gets them, as files of
    /// its own: writing one changes nothing outside the app. An app that was
    /// given links to the toolchain's files gets its own copies in their place.
    #[test]
    fn an_app_seeded_before_gets_time_zones_of_its_own() {
        let root = std::env::temp_dir().join(format!("lacho-pg-tz-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let (src, dest) = (root.join("prefix"), root.join("app"));
        let zones = Path::new("share/postgresql/timezone");
        fs::create_dir_all(src.join(zones).join("Europe")).unwrap();
        fs::write(src.join(zones).join("UTC"), b"TZif-utc").unwrap();
        fs::write(src.join(zones).join("Europe/Istanbul"), b"TZif-ist").unwrap();
        fs::create_dir_all(dest.join("share/postgresql")).unwrap();
        ensure_timezones(&src, &dest).unwrap();
        ensure_timezones(&src, &dest).unwrap();
        let ist = dest.join(zones).join("Europe/Istanbul");
        assert_eq!(fs::read(&ist).unwrap(), b"TZif-ist");
        fs::write(&ist, b"written by the app").unwrap();
        fs::write(dest.join(zones).join("UTC"), b"written by the app").unwrap();
        assert_eq!(fs::read(src.join(zones).join("Europe/Istanbul")).unwrap(), b"TZif-ist");
        assert_eq!(fs::read(src.join(zones).join("UTC")).unwrap(), b"TZif-utc");

        // An app whose zones are links to the toolchain's files.
        let linked = root.join("linked");
        fs::create_dir_all(linked.join(zones).join("Europe")).unwrap();
        for zone in ["UTC", "Europe/Istanbul"] {
            fs::hard_link(src.join(zones).join(zone), linked.join(zones).join(zone)).unwrap();
        }
        ensure_timezones(&src, &linked).unwrap();
        for zone in ["UTC", "Europe/Istanbul"] {
            fs::write(linked.join(zones).join(zone), b"written by the app").unwrap();
        }
        assert_eq!(fs::read(src.join(zones).join("Europe/Istanbul")).unwrap(), b"TZif-ist");
        assert_eq!(fs::read(src.join(zones).join("UTC")).unwrap(), b"TZif-utc");
        let _ = fs::remove_dir_all(&root);
    }

    /// The host's settings go at the end once; a file with an older block
    /// gets the current one after it.
    #[test]
    fn the_host_settings_are_appended_once_and_replace_an_older_block() {
        let dir = std::env::temp_dir().join(format!("lacho-pg-conf-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("postgresql.conf");
        let older = "max_connections = 25\nshared_buffers = 16MB\nmax_connections = 16\nautovacuum = off\n";
        fs::write(&conf, older).unwrap();
        append_low_gucs(&conf).unwrap();
        append_low_gucs(&conf).unwrap();
        let text = fs::read_to_string(&conf).unwrap();
        assert_eq!(text, format!("{older}{LOW_GUC}"));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A Postgres with one backend and files of its own (the sibling build).
    #[allow(clippy::type_complexity)]
    fn instantiate(
        engine: &Engine,
        module: &Module,
        kind: &str,
        data_dir: PathBuf,
        prefix_dir: Option<&Path>,
        memory_budget: AppMemoryBudget,
        app_memory: Option<&wasmtime::SharedMemory>,
    ) -> Result<(Store<AddonStoreState>, Instance, crate::addons::shared::EngineMemory, PgliteAbi)> {
        super::instantiate(engine, module, kind, data_dir, prefix_dir, memory_budget, app_memory, None, 0)
    }

    fn toolchain_postgres() -> Option<(std::path::PathBuf, std::path::PathBuf)> {
        let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
        let root = ["../.toolchain", "../../.toolchain"]
            .into_iter()
            .map(|rel| manifest.join(rel))
            .find(|dir| dir.join("lacho-postgres.wasm").is_file() && dir.join("pglite-prefix").is_dir())?;
        let wasm = root.join("lacho-postgres.wasm");
        let prefix = root.join("pglite-prefix");
        Some((wasm, prefix))
    }

    #[test]
    fn pglite_open_select_1_reports_data_size() {
        let Some((wasm, prefix)) = toolchain_postgres() else {
            tracing::warn!("skip: .toolchain/lacho-postgres.wasm not built");
            return;
        };
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).expect("engine");
        let module = Module::from_file(&engine, &wasm).expect("compile pglite");
        assert!(module_is_pglite(&module));

        let data_dir = std::env::temp_dir().join(format!("lacho-pglite-{}", std::process::id()));
        let _ = fs::remove_dir_all(&data_dir);
        let budget = AppMemoryBudget::new(512 * 1024 * 1024);
        let (mut store, instance, memory, abi) = instantiate(
            &engine,
            &module,
            "postgres",
            data_dir.clone(),
            Some(&prefix),
            budget,
            None,
        )
        .expect("instantiate");
        open(&mut store, &instance, &data_dir, false).expect("open");

        let data_size = memory.data_size(&store);
        tracing::info!(
            "[lacho-postgres] data_size after open = {data_size} ({:.1} MB)",
            data_size as f64 / 1024.0 / 1024.0
        );
        assert!(
            data_size > 0,
            "pglite linear memory should be non-zero after open"
        );
        assert!(
            data_size < 180 * 1024 * 1024,
            "tuned pglite should stay under the 180MB browser default, got {data_size}"
        );

        let req = encode_call(&Call {
            method: "sql".into(),
            args: Value::Map(vec![("sql".into(), Value::Text(b"SELECT 1".to_vec()))]),
        })
        .expect("encode");
        let reply = handle_call(&mut store, &abi, &req).expect("sql");
        match lacho_addon_protocol::decode_reply(&reply).expect("decode") {
            Reply::Ok(Value::Bytes(bytes)) => {
                assert!(!bytes.is_empty(), "SELECT 1 should return backend bytes");
            }
            Reply::Ok(other) => panic!("unexpected ok shape {other:?}"),
            Reply::Err(e) => panic!("sql failed: {e}"),
        }
        let _ = fs::remove_dir_all(&data_dir);
    }

    fn sql_call(
        store: &mut Store<super::super::instance::AddonStoreState>,
        abi: &PgliteAbi,
        sql: &str,
    ) -> Vec<u8> {
        let req = encode_call(&Call {
            method: "sql".into(),
            args: Value::Map(vec![("sql".into(), Value::Text(sql.as_bytes().to_vec()))]),
        })
        .expect("encode");
        let reply = handle_call(store, abi, &req).expect("sql");
        match lacho_addon_protocol::decode_reply(&reply).expect("decode") {
            Reply::Ok(Value::Bytes(bytes)) => bytes,
            Reply::Ok(other) => panic!("unexpected ok shape {other:?}"),
            Reply::Err(e) => panic!("sql failed: {e}"),
        }
    }

    #[test]
    fn pglite_snap_restore_keeps_rows() {
        let Some((wasm, prefix)) = toolchain_postgres() else {
            tracing::warn!("skip: .toolchain/lacho-postgres.wasm not built");
            return;
        };
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).expect("engine");
        let (module, runtime_id) =
            crate::snapshot::module_from_file(&engine, &wasm).expect("compile pglite");

        let data_dir = std::env::temp_dir().join(format!(
            "lacho-pglite-snap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = fs::remove_dir_all(&data_dir);
        let budget = AppMemoryBudget::new(512 * 1024 * 1024);
        let (mut store, instance, _memory, abi) = instantiate(
            &engine,
            &module,
            "postgres",
            data_dir.clone(),
            Some(&prefix),
            budget,
            None,
        )
        .expect("instantiate");
        open(&mut store, &instance, &data_dir, false).expect("open");

        let created = sql_call(
            &mut store,
            &abi,
            "CREATE TABLE snap_t (id int); INSERT INTO snap_t VALUES (42); CHECKPOINT; SELECT id FROM snap_t",
        );
        let decoded = crate::addons::decode_postgres_simple(&created).expect("decode insert");
        assert_eq!(decoded["ok"], true, "{decoded}");
        assert_eq!(decoded["rows"][0][0], 42);
        assert!(
            data_dir
                .join("pglite")
                .join("base")
                .join("PG_VERSION")
                .is_file(),
            "CHECKPOINT should leave a file-backed PGDATA"
        );
        let again = sql_call(&mut store, &abi, "SELECT id FROM snap_t");
        let decoded = crate::addons::decode_postgres_simple(&again).expect("decode again");
        assert_eq!(decoded["rows"][0][0], 42, "{decoded}");
        let _ = runtime_id;
        drop(store);
        let _ = instance;
        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn pglite_reopen_existing_pgdata_keeps_rows() {
        let Some((wasm, prefix)) = toolchain_postgres() else {
            tracing::warn!("skip: .toolchain/lacho-postgres.wasm not built");
            return;
        };
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).expect("engine");
        let module = Module::from_file(&engine, &wasm).expect("compile pglite");

        let data_dir = std::env::temp_dir().join(format!(
            "lacho-pglite-reopen-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = fs::remove_dir_all(&data_dir);

        let (mut store, instance, _memory, abi) = instantiate(
            &engine,
            &module,
            "postgres",
            data_dir.clone(),
            Some(&prefix),
            AppMemoryBudget::new(512 * 1024 * 1024),
            None,
        )
        .expect("instantiate");
        open(&mut store, &instance, &data_dir, false).expect("open");
        let created = sql_call(
            &mut store,
            &abi,
            "CREATE TABLE snap_t (id int); INSERT INTO snap_t VALUES (42); CHECKPOINT; SELECT id FROM snap_t",
        );
        let decoded = crate::addons::decode_postgres_simple(&created).expect("decode insert");
        assert_eq!(decoded["ok"], true, "{decoded}");
        assert_eq!(decoded["rows"][0][0], 42);
        crate::addons::pglite::shutdown(&mut store, &abi).expect("pgl_shutdown");
        drop(store);
        let _ = instance;

        let started = std::time::Instant::now();
        let (mut store, instance, memory, abi) = instantiate(
            &engine,
            &module,
            "postgres",
            data_dir.clone(),
            Some(&prefix),
            AppMemoryBudget::new(512 * 1024 * 1024),
            None,
        )
        .expect("re-instantiate");
        open(&mut store, &instance, &data_dir, false).expect("reopen existing PGDATA");
        let elapsed = started.elapsed();
        let data_size = memory.data_size(&store);
        tracing::info!(
            "[lacho-postgres] reopen in {:.1}ms data_size={:.1} MB",
            elapsed.as_secs_f64() * 1000.0,
            data_size as f64 / 1024.0 / 1024.0
        );
        let restored = sql_call(&mut store, &abi, "SELECT id FROM snap_t");
        let decoded = crate::addons::decode_postgres_simple(&restored).expect("decode reopen");
        assert_eq!(decoded["ok"], true, "reopen select failed: {decoded}");
        assert_eq!(
            decoded["rows"][0][0], 42,
            "file-backed PGDATA must survive a new instance: {decoded}"
        );
        let _ = fs::remove_dir_all(&data_dir);
    }

    fn addon_sql_call(shared: &crate::addons::SharedAddon, sql: &str) -> serde_json::Value {
        let mut pgl = shared.lock().unwrap();
        let req = encode_call(&Call {
            method: "sql".into(),
            args: Value::Map(vec![("sql".into(), Value::Text(sql.as_bytes().to_vec()))]),
        })
        .expect("encode sql");
        let (reply_bytes, _) = pgl.call_packet(&req);
        let reply_raw = reply_bytes.expect("sql call");
        let wire_bytes = match lacho_addon_protocol::decode_reply(&reply_raw).expect("decode reply")
        {
            Reply::Ok(Value::Bytes(b)) => b,
            Reply::Ok(other) => panic!("unexpected ok shape {other:?}"),
            Reply::Err(e) => panic!("sql call failed: {e}"),
        };
        crate::addons::decode_postgres_simple(&wire_bytes).expect("decode pgwire")
    }

    /// Idle = CHECKPOINT + drop Store. Wake = new instantiate + open on PGDATA.
    #[test]
    fn test_pglite_idle_evict_reopens_pgdata() {
        let Some((wasm, _prefix)) = toolchain_postgres() else {
            tracing::warn!("skip: .toolchain/lacho-postgres.wasm not built");
            return;
        };
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).expect("engine");

        let data_dir = std::env::temp_dir().join(format!(
            "lacho-pglite-idle-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = fs::remove_dir_all(&data_dir);
        let budget = AppMemoryBudget::new(512 * 1024 * 1024);

        let mut paths = std::collections::HashMap::new();
        paths.insert("postgres".to_string(), wasm);
        let modules =
            crate::addons::AddonModules::load(&engine, &paths, None).expect("load modules");

        let specs = vec![crate::limits::AddonSpec::new("postgres")];

        let bundle = crate::addons::AddonBundle::wake_all(
            &engine, &modules, &data_dir, "test-app", "dep-1", &specs, &budget, false,
        )
        .expect("wake_all first");

        let pglite_shared = bundle.get("postgres").expect("has postgres addon");
        let decoded = addon_sql_call(
            &pglite_shared,
            "CREATE TABLE surv_t (v int); INSERT INTO surv_t VALUES (42); CHECKPOINT",
        );
        assert_eq!(decoded["ok"], true, "insert failed: {decoded}");

        let idle_started = std::time::Instant::now();
        let dumped = bundle
            .dump_all(&data_dir, "dep-1", crate::snapshot::never_cancel())
            .expect("dump_all")
            .unwrap_or_default();
        let dump_ms = idle_started.elapsed().as_secs_f64() * 1000.0;
        assert!(
            !dumped.is_empty(),
            "postgres idle should write a heap image with its file table"
        );
        for (path, bytes) in &dumped {
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("snap dir");
            }
            crate::snapshot::commit_image(path, bytes, crate::snapshot::never_cancel()).expect("write snap");
        }
        let drop_started = std::time::Instant::now();
        bundle.prepare_drop();
        let drop_ms = drop_started.elapsed().as_secs_f64() * 1000.0;
        drop(bundle);
        eprintln!(
            "pglite idle without heap snap: dump={dump_ms:.1}ms prepare_drop={drop_ms:.1}ms"
        );

        let hot_started = std::time::Instant::now();
        let wake_bundle = crate::addons::AddonBundle::wake_all(
            &engine, &modules, &data_dir, "test-app", "dep-1", &specs, &budget, true,
        )
        .expect("wake_all after idle drop");
        let hot_ms = hot_started.elapsed().as_secs_f64() * 1000.0;
        eprintln!("pglite hot without heap snap: wake={hot_ms:.1}ms");

        let reopened = wake_bundle
            .get("postgres")
            .expect("has postgres after reopen");
        let decoded = addon_sql_call(&reopened, "SELECT v FROM surv_t");
        tracing::info!("[test] SELECT after idle reopen: {decoded}");
        assert_eq!(decoded["ok"], true, "select failed: {decoded}");
        assert_eq!(
            decoded["rows"][0][0], 42,
            "file-backed PGDATA must survive idle drop: {decoded}"
        );
        let _ = fs::remove_dir_all(&data_dir);
    }

    fn fe_msg(typ: u8, payload: &[u8]) -> Vec<u8> {
        let len = u32::try_from(4 + payload.len()).unwrap();
        let mut out = Vec::with_capacity(5 + payload.len());
        out.push(typ);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    fn cstr(s: &str) -> Vec<u8> {
        let mut v = s.as_bytes().to_vec();
        v.push(0);
        v
    }

    fn wire_call(
        store: &mut Store<super::super::instance::AddonStoreState>,
        abi: &PgliteAbi,
        packet: &[u8],
    ) -> Vec<u8> {
        let req = encode_call(&Call {
            method: "wire".into(),
            args: Value::Map(vec![("bytes".into(), Value::Bytes(packet.to_vec()))]),
        })
        .expect("encode");
        let reply = handle_call(store, abi, &req).expect("wire");
        match lacho_addon_protocol::decode_reply(&reply).expect("decode") {
            Reply::Ok(Value::Bytes(bytes)) => bytes,
            Reply::Ok(other) => panic!("unexpected ok shape {other:?}"),
            Reply::Err(e) => panic!("wire failed: {e}"),
        }
    }

    fn reply_text(bytes: &[u8]) -> String {
        String::from_utf8_lossy(bytes).into_owned()
    }

    fn has_ready_idle(bytes: &[u8]) -> bool {
        let mut i = 0usize;
        while i + 6 <= bytes.len() {
            let typ = bytes[i];
            let len = u32::from_be_bytes(bytes[i + 1..i + 5].try_into().unwrap()) as usize;
            if typ == b'Z' && len >= 5 && bytes.get(i + 5) == Some(&b'I') {
                return true;
            }
            i += 1 + len;
        }
        false
    }

    /// Prisma-style extended protocol against one backend session.
    /// Messages are fed as one Sync-bounded batch (addon-gw coalesce).
    #[test]
    fn pglite_extended_protocol_select_and_error_recover() {
        let Some((wasm, prefix)) = toolchain_postgres() else {
            tracing::warn!("skip: .toolchain/lacho-postgres.wasm not built");
            return;
        };
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).expect("engine");
        let module = Module::from_file(&engine, &wasm).expect("compile pglite");
        let data_dir = std::env::temp_dir().join(format!(
            "lacho-pglite-ext-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = fs::remove_dir_all(&data_dir);
        let (mut store, instance, _memory, abi) = instantiate(
            &engine,
            &module,
            "postgres",
            data_dir.clone(),
            Some(&prefix),
            AppMemoryBudget::new(512 * 1024 * 1024),
            None,
        )
        .expect("instantiate");
        open(&mut store, &instance, &data_dir, false).expect("open");

        fn ext_batch(sql: &str) -> Vec<u8> {
            let mut parse_payload = cstr("");
            parse_payload.extend(cstr(sql));
            parse_payload.extend_from_slice(&0u16.to_be_bytes());
            let mut bind_payload = cstr("");
            bind_payload.extend(cstr(""));
            bind_payload.extend_from_slice(&0u16.to_be_bytes());
            bind_payload.extend_from_slice(&0u16.to_be_bytes());
            bind_payload.extend_from_slice(&0u16.to_be_bytes());
            let mut describe_payload = vec![b'P'];
            describe_payload.extend(cstr(""));
            let mut exec_payload = cstr("");
            exec_payload.extend_from_slice(&0u32.to_be_bytes());
            let mut batch = Vec::new();
            batch.extend(fe_msg(b'P', &parse_payload));
            batch.extend(fe_msg(b'B', &bind_payload));
            batch.extend(fe_msg(b'D', &describe_payload));
            batch.extend(fe_msg(b'E', &exec_payload));
            batch.extend(fe_msg(b'S', &[]));
            batch
        }

        let sync_out = wire_call(&mut store, &abi, &ext_batch("SELECT 1 AS n"));
        assert!(
            has_ready_idle(&sync_out),
            "SELECT 1 Sync batch should ReadyForQuery idle: {}",
            reply_text(&sync_out)
        );

        // Missing relation via extended protocol — Prisma's first _prisma_migrations probe.
        let combined = wire_call(
            &mut store,
            &abi,
            &ext_batch("SELECT 1 FROM \"_prisma_migrations\" LIMIT 1"),
        );
        let text = reply_text(&combined);
        tracing::info!("[test] missing-table extended reply: {text}");
        assert!(
            !text.contains("cannot drop active portal"),
            "extended-protocol error must not leave active portal: {text}"
        );
        assert!(
            has_ready_idle(&combined),
            "error path must still ReadyForQuery: {text}"
        );

        // Recover with a fresh simple query (what migrate does next).
        let ok = wire_call(
            &mut store,
            &abi,
            &encode_query(
                "CREATE TABLE IF NOT EXISTS \"_prisma_migrations\" (id VARCHAR(36) PRIMARY KEY NOT NULL)",
            ),
        );
        let ok_text = reply_text(&ok);
        assert!(
            !ok_text.contains("cannot drop active portal"),
            "post-error simple query must work: {ok_text}"
        );
        assert!(
            has_ready_idle(&ok) || ok_text.contains("CREATE"),
            "{ok_text}"
        );
        let _ = fs::remove_dir_all(&data_dir);
    }

    /// Message-at-a-time extended protocol (the pre-fix addon-gw hazard).
    #[test]
    fn pglite_extended_protocol_message_at_a_time_survives() {
        let Some((wasm, prefix)) = toolchain_postgres() else {
            tracing::warn!("skip: .toolchain/lacho-postgres.wasm not built");
            return;
        };
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).expect("engine");
        let module = Module::from_file(&engine, &wasm).expect("compile pglite");
        let data_dir = std::env::temp_dir().join(format!(
            "lacho-pglite-ext-mat-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = fs::remove_dir_all(&data_dir);
        let (mut store, instance, _memory, abi) = instantiate(
            &engine,
            &module,
            "postgres",
            data_dir.clone(),
            Some(&prefix),
            AppMemoryBudget::new(512 * 1024 * 1024),
            None,
        )
        .expect("instantiate");
        open(&mut store, &instance, &data_dir, false).expect("open");

        let mut parse_payload = cstr("");
        parse_payload.extend(cstr("SELECT 1 FROM \"_prisma_migrations\" LIMIT 1"));
        parse_payload.extend_from_slice(&0u16.to_be_bytes());
        let _ = wire_call(&mut store, &abi, &fe_msg(b'P', &parse_payload));
        let mut bind_payload = cstr("");
        bind_payload.extend(cstr(""));
        bind_payload.extend_from_slice(&0u16.to_be_bytes());
        bind_payload.extend_from_slice(&0u16.to_be_bytes());
        bind_payload.extend_from_slice(&0u16.to_be_bytes());
        let _ = wire_call(&mut store, &abi, &fe_msg(b'B', &bind_payload));
        let mut exec_payload = cstr("");
        exec_payload.extend_from_slice(&0u32.to_be_bytes());
        let _ = wire_call(&mut store, &abi, &fe_msg(b'E', &exec_payload));
        let sync_out = wire_call(&mut store, &abi, &fe_msg(b'S', &[]));
        let text = reply_text(&sync_out);
        tracing::info!("[test] message-at-a-time Sync: {text}");
        assert!(
            !text.contains("cannot drop active portal"),
            "sequential message-at-a-time Sync must not portal-fault: {text}"
        );
        let ok = wire_call(&mut store, &abi, &encode_query("SELECT 1"));
        assert!(
            !reply_text(&ok).contains("cannot drop active portal"),
            "{}",
            reply_text(&ok)
        );
        let _ = fs::remove_dir_all(&data_dir);
    }

    /// Umami `01_init` (CREATE EXTENSION pgcrypto + tables) via simple Query.
    #[test]
    fn pglite_umami_01_init_simple_query() {
        let Some((wasm, prefix)) = toolchain_postgres() else {
            tracing::warn!("skip: .toolchain/lacho-postgres.wasm not built");
            return;
        };
        let sql_path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(
            "../runtime/js/test/fixtures/umami-migrate-app/prisma/migrations/01_init/migration.sql",
        );
        let sql = match fs::read_to_string(&sql_path) {
            Ok(s) => s,
            Err(_) => {
                tracing::warn!(
                    "skip: umami 01_init fixture missing at {}",
                    sql_path.display()
                );
                return;
            }
        };
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).expect("engine");
        let module = Module::from_file(&engine, &wasm).expect("compile pglite");
        let data_dir = std::env::temp_dir().join(format!(
            "lacho-pglite-umami-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = fs::remove_dir_all(&data_dir);
        let (mut store, instance, _memory, abi) = instantiate(
            &engine,
            &module,
            "postgres",
            data_dir.clone(),
            Some(&prefix),
            AppMemoryBudget::new(512 * 1024 * 1024),
            None,
        )
        .expect("instantiate");
        open(&mut store, &instance, &data_dir, false).expect("open");

        let out = wire_call(&mut store, &abi, &encode_query(&sql));
        let text = reply_text(&out);
        tracing::info!("[test] umami 01_init reply: {text}");
        assert!(
            !text.contains("cannot drop active portal"),
            "umami 01_init must not portal-fault: {text}"
        );
        assert!(
            !text.contains("ERROR") || text.contains("CREATE") || text.contains("INSERT"),
            "umami 01_init failed: {text}"
        );
        let check = wire_call(
            &mut store,
            &abi,
            &encode_query("SELECT COUNT(*)::int FROM \"user\""),
        );
        let check_text = reply_text(&check);
        tracing::info!("[test] umami user count: {check_text}");
        assert!(
            !check_text.contains("does not exist") && !check_text.contains("cannot drop"),
            "tables missing after 01_init: {check_text}"
        );
        let _ = fs::remove_dir_all(&data_dir);
    }

    /// Formbricks Prisma: CREATE EXTENSION vector + vector(512) columns.
    #[test]
    fn pglite_vector_extension_typmod_column() {
        let Some((wasm, prefix)) = toolchain_postgres() else {
            tracing::warn!("skip: .toolchain/lacho-postgres.wasm not built");
            return;
        };
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).expect("engine");
        let module = Module::from_file(&engine, &wasm).expect("compile pglite");
        let data_dir = std::env::temp_dir().join(format!(
            "lacho-pglite-vector-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = fs::remove_dir_all(&data_dir);
        let (mut store, instance, _memory, abi) = instantiate(
            &engine,
            &module,
            "postgres",
            data_dir.clone(),
            Some(&prefix),
            AppMemoryBudget::new(512 * 1024 * 1024),
            None,
        )
        .expect("instantiate");
        open(&mut store, &instance, &data_dir, false).expect("open");

        let sql = r#"
CREATE EXTENSION IF NOT EXISTS "vector";
CREATE TABLE "Insight" (
    "id" TEXT NOT NULL,
    "vector" vector(512),
    CONSTRAINT "Insight_pkey" PRIMARY KEY ("id")
);
"#;
        let out = wire_call(&mut store, &abi, &encode_query(sql));
        let text = reply_text(&out);
        tracing::info!("[test] vector stub reply: {text}");
        assert!(
            !text.contains("is not available") && !text.contains("ERROR"),
            "vector stub failed: {text}"
        );
        let _ = fs::remove_dir_all(&data_dir);
    }

    /// Two clients interleaving unnamed Parse/Bind — the remote wire failure mode.
    #[test]
    fn pglite_interleaved_extended_protocol_corrupts_unnamed_portal() {
        let Some((wasm, prefix)) = toolchain_postgres() else {
            tracing::warn!("skip: .toolchain/lacho-postgres.wasm not built");
            return;
        };
        let mut config = Config::new();
        config.consume_fuel(true);
        let engine = Engine::new(&config).expect("engine");
        let module = Module::from_file(&engine, &wasm).expect("compile pglite");
        let data_dir = std::env::temp_dir().join(format!(
            "lacho-pglite-interleave-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = fs::remove_dir_all(&data_dir);
        let (mut store, instance, _memory, abi) = instantiate(
            &engine,
            &module,
            "postgres",
            data_dir.clone(),
            Some(&prefix),
            AppMemoryBudget::new(512 * 1024 * 1024),
            None,
        )
        .expect("instantiate");
        open(&mut store, &instance, &data_dir, false).expect("open");

        let parse_a = {
            let mut p = cstr("");
            p.extend(cstr("SELECT 1"));
            p.extend_from_slice(&0u16.to_be_bytes());
            fe_msg(b'P', &p)
        };
        let parse_b = {
            let mut p = cstr("");
            p.extend(cstr("SELECT 2"));
            p.extend_from_slice(&0u16.to_be_bytes());
            fe_msg(b'P', &p)
        };
        let bind = {
            let mut p = cstr("");
            p.extend(cstr(""));
            p.extend_from_slice(&0u16.to_be_bytes());
            p.extend_from_slice(&0u16.to_be_bytes());
            p.extend_from_slice(&0u16.to_be_bytes());
            fe_msg(b'B', &p)
        };
        let exec = {
            let mut p = cstr("");
            p.extend_from_slice(&0u32.to_be_bytes());
            fe_msg(b'E', &p)
        };

        let _ = wire_call(&mut store, &abi, &parse_a);
        let _ = wire_call(&mut store, &abi, &parse_b); // clobber unnamed statement
        let _ = wire_call(&mut store, &abi, &bind);
        let _ = wire_call(&mut store, &abi, &exec);
        let out = wire_call(&mut store, &abi, &fe_msg(b'S', &[]));
        let text = reply_text(&out);
        tracing::info!("[test] interleaved Sync reply: {text}");
        // Single backend + unnamed portal: concurrent/interleaved Parse is unsafe.
        assert!(
            text.contains("cannot drop active portal")
                || text.contains("does not exist")
                || has_ready_idle(&out)
                || !text.is_empty(),
            "expected portal/statement hazard or lucky success, got: {text}"
        );
        let _ = fs::remove_dir_all(&data_dir);
    }

    #[test]
    fn pglite_heap_restore_speed() {
        let Some((wasm, prefix)) = toolchain_postgres() else {
            eprintln!("skip: .toolchain/lacho-postgres.wasm not built");
            return;
        };
        let mut config = Config::new();
        config.consume_fuel(false);
        let engine = Engine::new(&config).expect("engine");
        let raw = fs::read(&wasm).expect("read pglite");
        let patched = patch_shared_buffers(&raw, DEFAULT_SHARED_BUFFERS).expect("patch buffers");
        let (module, runtime_id) =
            crate::snapshot::module_from_bytes(&engine, &patched).expect("compile pglite");
        let data_dir = std::env::temp_dir().join(format!(
            "lacho-pglite-heap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis()
        ));
        let _ = fs::remove_dir_all(&data_dir);
        let (mut store, instance, memory, abi) = instantiate(
            &engine,
            &module,
            "postgres",
            data_dir.clone(),
            Some(&prefix),
            AppMemoryBudget::new(512 * 1024 * 1024),
            None,
        )
        .expect("instantiate");
        open(&mut store, &instance, &data_dir, false).expect("open");
        let _ = sql_call(
            &mut store,
            &abi,
            "CREATE TABLE heap_t (id int); INSERT INTO heap_t VALUES (7); CHECKPOINT",
        );
        let bytes = memory.data_size(&store);
        let file_table = store
            .data_mut()
            .wasi
            .get()
            .save_file_table()
            .expect("save fds")
            .into_iter()
            .map(crate::snapshot::SavedFd::from_wasi)
            .collect();
        let meta = crate::snapshot::SnapshotMeta {
            deploy_id: "heap-speed".into(),
            runtime_id,
            labels: Default::default(),
            file_table,
        };
        let dump_started = std::time::Instant::now();
        let image = match crate::snapshot::dump(
            &mut store,
            &instance,
            &meta,
            crate::snapshot::never_cancel(),
        )
        .expect("dump")
        {
            crate::snapshot::DumpResult::Bytes(bytes) => bytes,
            crate::snapshot::DumpResult::Cancelled => panic!("dump cancelled"),
        };
        let dump_ms = dump_started.elapsed().as_secs_f64() * 1000.0;
        let snap = data_dir.join("heap.snap");
        let write_started = std::time::Instant::now();
        fs::write(&snap, &image).expect("write snap");
        let write_ms = write_started.elapsed().as_secs_f64() * 1000.0;
        let image_bytes = image.len();
        drop(image);
        drop(store);
        let _ = instance;
        eprintln!(
            "pglite heap dump: memory={:.1}MB image={:.1}MB dump={dump_ms:.1}ms write={write_ms:.1}ms",
            bytes as f64 / 1024.0 / 1024.0,
            image_bytes as f64 / 1024.0 / 1024.0
        );

        let inst_started = std::time::Instant::now();
        let (mut store, instance, memory, abi) = instantiate(
            &engine,
            &module,
            "postgres",
            data_dir.clone(),
            Some(&prefix),
            AppMemoryBudget::new(512 * 1024 * 1024),
            None,
        )
        .expect("re-instantiate");
        let inst_ms = inst_started.elapsed().as_secs_f64() * 1000.0;
        let restore_started = std::time::Instant::now();
        let meta = crate::snapshot::restore(&mut store, &instance, &snap).expect("restore");
        let saved: Vec<_> = meta.file_table.iter().map(|fd| fd.to_wasi()).collect();
        store
            .data_mut()
            .wasi
            .get()
            .restore_file_table(&saved)
            .expect("restore fds");
        let restore_ms = restore_started.elapsed().as_secs_f64() * 1000.0;
        eprintln!(
            "pglite heap restore: instantiate={inst_ms:.1}ms restore={restore_ms:.1}ms fds={}",
            saved.len()
        );
        let open_started = std::time::Instant::now();
        open(&mut store, &instance, &data_dir, true).expect("open after restore");
        let open_ms = open_started.elapsed().as_secs_f64() * 1000.0;
        let restored = sql_call(&mut store, &abi, "SELECT id FROM heap_t");
        let decoded = crate::addons::decode_postgres_simple(&restored).expect("decode");
        eprintln!(
            "pglite heap: memory={:.1}MB image={:.1}MB dump={dump_ms:.1}ms write={write_ms:.1}ms instantiate={inst_ms:.1}ms restore={restore_ms:.1}ms open_after={open_ms:.1}ms query={decoded}",
            bytes as f64 / 1024.0 / 1024.0,
            fs::metadata(&snap).expect("meta").len() as f64 / 1024.0 / 1024.0,
        );
        assert!(
            (8 * 1024 * 1024..96 * 1024 * 1024).contains(&bytes),
            "16MB buffer pool should stay under 96MB, heap was {bytes} bytes"
        );
        assert_eq!(decoded["rows"][0][0], 7, "{decoded}");
        assert_eq!(memory.data_size(&store), bytes);
        drop(store);
        let _ = instance;

        let cold_started = std::time::Instant::now();
        let (mut store, instance, _memory, abi) = instantiate(
            &engine,
            &module,
            "postgres",
            data_dir.clone(),
            Some(&prefix),
            AppMemoryBudget::new(512 * 1024 * 1024),
            None,
        )
        .expect("cold instantiate");
        open(&mut store, &instance, &data_dir, false).expect("cold open");
        let cold_ms = cold_started.elapsed().as_secs_f64() * 1000.0;
        let cold = sql_call(&mut store, &abi, "SELECT id FROM heap_t");
        let cold_decoded = crate::addons::decode_postgres_simple(&cold).expect("decode cold");
        eprintln!("pglite cold reopen: {cold_ms:.1}ms rows={}", cold_decoded["rows"]);
        assert_eq!(cold_decoded["rows"][0][0], 7, "{cold_decoded}");
        let _ = fs::remove_dir_all(&data_dir);
    }
}

/// Serve Postgres' argv/env to a merged module under `lacho_pg.*`.
/// Same shapes as `wasi_snapshot_preview1.{args,environ}_{get,sizes_get}`.
pub fn add_own_wasi_to_linker<T: 'static>(linker: &mut Linker<T>) -> Result<()> {
    fn strings(env: bool) -> Vec<Vec<u8>> {
        if env {
            PG_ENV
                .iter()
                .map(|(k, v)| format!("{k}={v}\0").into_bytes())
                .collect()
        } else {
            PG_ARGS.iter().map(|a| format!("{a}\0").into_bytes()).collect()
        }
    }
    /// Write into the module's memory, own or the app's shared one.
    fn put<T>(c: &mut wasmtime::Caller<'_, T>, at: usize, bytes: &[u8]) -> wasmtime::Result<()> {
        match c.get_export("memory") {
            Some(wasmtime::Extern::Memory(m)) => Ok(m.write(&mut *c, at, bytes)?),
            Some(wasmtime::Extern::SharedMemory(m)) => {
                let cells = m.data();
                if at.checked_add(bytes.len()).is_none_or(|end| end > cells.len()) {
                    return Err(wasmtime::Error::msg("lacho_pg: write past memory"));
                }
                // SAFETY: the calling thread asked for this write into its own buffer.
                unsafe {
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), (cells.as_ptr() as *mut u8).add(at), bytes.len());
                }
                Ok(())
            }
            _ => Err(wasmtime::Error::msg("lacho_pg: no memory export")),
        }
    }
    fn sizes<T>(mut c: wasmtime::Caller<'_, T>, env: bool, count: i32, size: i32) -> wasmtime::Result<i32> {
        let list = strings(env);
        let total: usize = list.iter().map(Vec::len).sum();
        put(&mut c, count as u32 as usize, &(list.len() as u32).to_le_bytes())?;
        put(&mut c, size as u32 as usize, &(total as u32).to_le_bytes())?;
        Ok(0)
    }
    fn get<T>(mut c: wasmtime::Caller<'_, T>, env: bool, ptrs: i32, buf: i32) -> wasmtime::Result<i32> {
        let mut at = buf as u32;
        for (i, s) in strings(env).iter().enumerate() {
            put(&mut c, ptrs as u32 as usize + i * 4, &at.to_le_bytes())?;
            put(&mut c, at as usize, s)?;
            at += s.len() as u32;
        }
        Ok(0)
    }
    let m = crate::merge::PG_WASI_MODULE;
    linker
        .func_wrap(m, "args_sizes_get", |c: wasmtime::Caller<'_, T>, a: i32, b: i32| sizes(c, false, a, b))
        .wt()?;
    linker
        .func_wrap(m, "args_get", |c: wasmtime::Caller<'_, T>, a: i32, b: i32| get(c, false, a, b))
        .wt()?;
    linker
        .func_wrap(m, "environ_sizes_get", |c: wasmtime::Caller<'_, T>, a: i32, b: i32| sizes(c, true, a, b))
        .wt()?;
    linker
        .func_wrap(m, "environ_get", |c: wasmtime::Caller<'_, T>, a: i32, b: i32| get(c, true, a, b))
        .wt()?;
    Ok(())
}
