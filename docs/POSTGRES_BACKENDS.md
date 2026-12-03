# Postgres: a backend per connection

Status: built (stage 1), on the production serve path. Every guest
connection to Postgres has a backend of its own: its own transaction,
prepared statements, settings and temp tables. Backends share one buffer
pool, one lock table and one WAL, as Postgres processes do.

What was run and what was not is at the end ([Proven](#proven),
[Not covered](#not-covered)).

## Which Postgres

Our own build, compiled by `addons/postgres/build-pglite.sh` from Postgres
17.5 with our patches and linked into the app's module at 80 MiB. It compiles
Electric's source tree (`.toolchain/src/pglite-build`: their Postgres fork and
their glue `pg_main.c`, `interactive_one.c`); names still say pglite.

| file | what |
|---|---|
| `.toolchain/lacho-postgres.backends.wasm` | this build; what the host loads (`merge::POSTGRES_OWN_WASM`) |
| `.toolchain/lacho-postgres.own.wasm` | the one-backend build before it, left in place: `.toolchain` is shared with a checkout whose host does not answer the new imports |
| `addons/postgres/patches/backends/` | exact diffs of the engine changes ([README](../addons/postgres/patches/README.md)) |
| `crates/runtime/src/addons/backends.rs` | the host side: the pool of backends |

## How it works

### Backends

- The **leader** (slot 0, pid 1) starts as Postgres always started here
  (`pgl_initdb`, `pgl_backend`). It creates the shared memory segment and runs
  WAL recovery. The host uses it for its own work: `CHECKPOINT` on flush, the
  console, the gateway, and other statements that name no connection.
- An **attached backend** (slot N, pid N + 1) is a fresh instance of the
  app's module on the app's memory. It runs the module's start code and
  `pgl_attach(params, slot)`: it gets the pointers Postgres hands an exec'd
  child under `EXEC_BACKEND` (`pgl_backend_params`, 56 bytes from the
  leader), takes a `PGPROC`, and re-runs the shared-structure setup in attach
  mode. Nothing is forked. Attach takes 2 to 3 ms.
- Up to `MAX_BACKENDS` (15) attached backends per app, started on first
  use: Postgres has 16 `PGPROC`s (`max_connections = 16`), the leader has
  one. A backend adds 4.75 MiB to the app's memory: its C stack (3 MiB
  reserved; pages it never touched stay unbacked), its parked static range
  (669 KiB) and about 1.1 MiB of heap.
- A connection gets a free backend (one already attached first). With every
  one taken, a connection idle for 30 s outside a transaction gives its
  backend up (its next message is answered with `57P05`). Otherwise the new
  connection waits, behind those that came before it, until a backend is
  free, as a client of a connection pool waits; after `CONNECTION_WAIT`
  (60 s) it gets `53300 too many clients`, as Postgres answers. A connection
  that hangs up while it waits leaves the line.

### Memory

```
module data (read-only)            same for every backend
private static range (669 KiB)     .data, .bss, module C stack, first heap
  pgl_private_start .. __heap_end  page: one copy in place, the others parked
pages from memory.grow             each run belongs to whoever grew it:
                                   a backend's heap, its C stack (3 MiB), the
                                   shared segment, dynamic shared memory
                                   segments, the wire buffer (pgl_cma),
                                   parking areas
```

Each backend, the leader too, runs on a C stack of its own (`STACK_BYTES`,
3 MiB), not swapped: the host sets the engine's exported `__stack_pointer`
between two calls and `pgl_stack_rebase` makes it Postgres' reference point
for `max_stack_depth` (2MB, in `LOW_GUC`). The module's own 128 KiB stack
only boots the leader. The image labels keep each slot's stack
(`pg.stack.N`); a woken backend's stack pointer and reference point come back
with its globals and the memory, and nothing runs at wake for it (the memory
image is not in place yet then). A backend of an older image, without a
stack of its own, moves to one before its next statement. Before, every
backend ran on that 128 KiB, directly
above the module's static data, and `stack_base_ptr` was never set: Postgres
checked no depth at all, and a recursion (100 nested PL/pgSQL calls with
exception blocks) ran off the stack into the static data.

Wasm frames live on the host thread's native stack, which holds far more of a
recursion than the C stack (1600 PL/pgSQL levels use under 100 kB of the C
stack). `stack_is_too_deep` also asks the host (`lacho_host.engine_stack`,
`native_stack.rs`) how much native stack the call has used, and is told it is
too deep when less than 512 KiB is left before Wasmtime's limit
(`WASM_STACK_MAX`, 8 MiB) or the thread's own end. A runaway recursion gets
`54001 stack depth limit exceeded`, as from Postgres, instead of a trap (or,
on a 2 MiB thread, the host process aborting on a stack overflow).

A trap that still happens takes the backend out of the cluster and tells its
client (`XX000`, FATAL); on the leader the statement gets an `XX000` error.
Before, the trap was cleared and the client got `ReadyForQuery` as if the
statement had succeeded, with the backend's C state half undone.

The module is linked at one address, so all backends have their static
memory at the same place. Only the backend whose turn it is has its range in
place; the host copies it out to that backend's parking area and the next
one's in when the turn changes (`PgShared::make_current`). Measured: 31 µs per
switch for the 669 KiB range. `SELECT 1` is 62 µs on one backend and 95 µs
when two backends alternate. An app with one connection never switches.

`pgl_private_start` is the address of `pgl_private_start_marker`, which must
be the first byte of `.data`; `install-pglite.sh` and a test
(`the_private_range_starts_at_the_first_writable_byte`) check it on the wasm.

The shared segment (`shmget`) and dynamic shared memory segments
(`dsm_impl_lacho`) are runs of pages of their own, at one address for every
backend. `pgl_cma`, 2 MiB of wire buffer that used to be `.bss`, is allocated
on first use (one page for attached backends, which the host reaches through
their own wire files `.s.PGSQL.5432-N.*`).

### Turns, waits and signals

- Backends take turns on the engine's `Turns` (as SQLite's threads do). A
  backend gives up its turn when it waits, and at `CHECK_FOR_INTERRUPTS`
  every 256 checks after holding it 2 ms (`engine_yield`), so a slow query
  shares the engine and a fast query on another connection does not wait
  for it. It never yields holding an `LWLock` or in a critical section
  (interrupts are held off there).
- The host and a backend pass every message through four wire files per
  backend (`.s.PGSQL.5432[-N].in`, `.out` and their `.lock` names). These
  live in memory (`wasmtime_wasi::mem_files`, set on the leader's file table
  in `pglite::wire_files`): the engine opens, reads, writes, renames and
  deletes them as files, and none of it reaches the disk. On disk, each
  statement waited for a delete and a rename there; beside heavy writes one
  took 0.8 s, so a `SELECT 1` waited up to 2 s while the turns were free. A
  backend woken from an image written before still has its reply file open
  on disk; the host reads that one until its first reply comes through
  memory.
- A backend also hands its turn over at a file call (any WASI call: opens,
  reads, writes, stats) once it has held the turn 2 ms and another backend
  waits (`AddonStoreState::file_call_hand_over`). This covers stretches with
  few `CHECK_FOR_INTERRUPTS`: a backend's start (`pgl_attach` reached none)
  and the catalog loading of its first statement. Same rule: the host reads
  the backend's `InterruptHoldoffCount` and `CritSectionCount` at the
  addresses the engine exports (`pgl_holdoff_count_at`,
  `pgl_crit_section_count_at`) and keeps the turn when either is above 0. It
  hands over only while the backend's clock runs (the clock runs only while
  it holds the turn: `call_out`, `pg_wire`, `pg_attach`) and never while the
  app's file table is locked to it. Measured alone: an attach (8.5 ms) hands
  over 3 times, none before.
- The host's futex: `lacho_host.engine_wait(addr, expected, timeout_us)` and
  `engine_wake(addr, count)`. A waiting backend leaves its turn and sleeps on
  a host thread until woken or the time is up.
  - Semaphores (`LWLock` waits): a counter in shared memory
    (`sysv_sema.c`, wasi branch).
  - Latches (row and table lock waits, `pg_sleep`, condition variables):
    `WaitEventSetWaitBlock` sleeps in `pgl_wait`; `SetLatch` on another
    backend's latch wakes it.
  - `pg_usleep` sleeps in the host.
- Signals: a slot per `PGPROC` in shared memory (`pgl_backend.c`) with the
  pending signals and a wake counter. `kill()` sets the bit and wakes the
  target; it runs the handler at its next interrupt check or wait. A signal
  a backend sends itself runs its handler before `kill()` returns. A backend
  between two calls takes its signals as one waiting for its client does
  (`pgl_idle_signals`): a cancel is dropped, a terminate ends it. The host
  does that at the start of each call, and right after any call that left a
  terminate pending (`pgl_terminating`) for the idle backends it names, so
  `pg_terminate_backend` of an idle session gives its locks back at once.
  This gives `pg_cancel_backend`, `pg_terminate_backend`, `NOTIFY` and
  procsignal barriers.
- Exit: an attached backend's `proc_exit` aborts its transaction, gives
  back its locks and `PGPROC`, writes its last reply, and then ends the
  host's call into it (`pgl_host_call`, a `sigsetjmp` at the outermost frame
  of `interactive_one`, `pgl_attach`, `pgl_idle_signals`,
  `pgl_backend_exit`): as `exit()` does, it never returns into the code that
  called it. Postgres code after an `ereport(FATAL)` is unreachable by
  contract (`pg_unreachable`); before, `proc_exit` returned there, which
  ended in `pg_re_throw tried to return` at `-O0` and is undefined at `-O2`.
  Where no call can end that way (the leader), `errfinish` aborts after
  `proc_exit`: a trap the host takes, never code after a FATAL.
- Timeouts: `timeout.c` keeps its deadlines; the nearest one is checked at
  interrupt checks and around waits (`pgl_alarm_check`), and a wait never
  sleeps past it. `deadlock_timeout`, `lock_timeout` and `statement_timeout`
  work.
- One checkpoint at a time (an `LWLock` around `CreateCheckPoint`).

### Settings

`postgresql.conf` and `postgresql.auto.conf` (`ALTER SYSTEM`) apply, as in
Postgres. The host's settings (`LOW_GUC` in `pglite.rs`) are at the end of the
file: they go into `postgresql.conf.sample` before initdb, so the first boot
runs with them. The engine's command line (`WASM_PGOPTS`) wins over the file
for the settings it names: shared_buffers, work_mem, temp_buffers,
wal_buffers, min_wal_size. Backends start with Postgres' default
`search_path` (`"$user", public`).

initdb's SQL (`system_functions.sql`, `system_views.sql`, ...) runs with
initdb's settings (`-O`, `search_path=pg_catalog`, `exit_on_error`); the
first-boot leader then goes on with a backend's (`RePostgresSingleUserMain`).
A backend's command line has none of pglite's debug switches: no `-f s`
(it turned `enable_seqscan` off), no `-O` (`allow_system_table_mods` on for
every client), no `-d 1` (DEBUG1 and connection lines in the log), and
`exit_on_error` off. Before, initdb's SQL ran with the backend's
`search_path`: every system view and 80 functions went into `public`, and
the catalog's SQL functions (`round(numeric)`, `lpad`, `age`, ...) kept
their placeholder body and failed with `42601`.

Errors are promoted as in Postgres (`errstart`): an ERROR in a critical
section is a PANIC, one with no handler or after exit began is FATAL. The
wasm build had this switched off.

The settings of a client's startup packet apply, as `process_startup_options`
applies them (`pgl_apply_startup_options`): `DateStyle`, `TimeZone`,
`application_name`, `options` (`-c name=value`) and any other setting, with
`RESET` going back to them. A bad one ends the connection (`42704`,
`22023`). `user` and `database` are not settings: one user, one database.
When the connection is over the backend puts back what its client set
(`pgl_client_reset`), so the next connection starts from the server's
settings. Before, the packet was not read (`ProcessStartupPacket` is a stub).

Going idle, a backend reports its statistics to shared memory and its state
to `pg_stat_activity`, as `PostgresMain` does before each ReadyForQuery
(`pgl_going_idle`). Before, statistics reached the others only when a backend
exited, and an idle session showed `active`. (A first version of this ran at
the start of the next call, where ReadyForQuery had always been sent
already: it never ran.)

The leader writes the settings a new session of it gets
(`global/config_exec_params`); an attached backend starts from those, not
from the files, as an exec'd child of a postmaster does. A setting that needs
a restart (`max_connections`) waits for one; shared memory stays sized as the
leader sized it.

### Connections

- `sock.rs` names the guest connection in every Postgres `wire` call;
  `PgPool::run` routes it to that connection's backend.
- The guest's shims tell the host when a connection closes
  (`lacho_host.hangup`: Go `fakeNetFD.Close`, Rust tokio-shim `Drop`). The
  backend's session is reset (`DISCARD ALL`, after a `ROLLBACK` when its
  last reply left a transaction open or did not end with `ReadyForQuery`:
  `ROLLBACK` outside a transaction logs a warning, and a normal close logs
  nothing); it then serves the next connection. A client `Terminate` does
  the same.
- A client's cancel request (its own connection, as libpq, pgx, psycopg
  and JDBC send it) gets no backend: the pool checks the secret key and
  signals the backend it names, as `pg_cancel_backend` does. The key is the
  host's, one per connection, written into the `BackendKeyData` the client
  is sent: a backend outlives its connections, and Postgres' own key would
  let an earlier client cancel a later one's statements. A backend is not
  given to another connection while a cancel to it is on its way.
- A connection is in without a password. The engine asks every startup
  packet for one and takes whatever comes; the host answers that request
  itself (`pglite::forward_wire_trapped`), so the client's startup packet is
  answered with the whole welcome (`AuthenticationOk` … `ReadyForQuery`).
  The connection comes from the app's own code, as a local one under
  Postgres' `trust`. A client with no password configured (a default
  `tokio-postgres` or `sqlx` setup) gave up at the request.
- A request for TLS or GSS encryption before the startup packet (libpq and
  `sqlx` with a TLS feature send one by default) is answered `N`, as a
  Postgres without TLS answers it; the client goes on in the clear on the
  same connection. Nothing leaves the process on it.
- A backend that exits (`FATAL`, `pg_terminate_backend`) runs Postgres' exit
  callbacks: its transaction aborts and its locks and `PGPROC` go back. Its
  last words go to its client and the next message gets a new backend.
- Statements that name no connection run on the leader, or, while the leader
  is busy and not inside a transaction, on a free backend for that one call.

### Client libraries (Rust)

A Rust program reaches Postgres with the library it would use on any
server. Run in the builder suite (`runtime/rust/tests/build.rs`,
`run_pg_client`): parameters and typed rows, a transaction rolled back and
one committed, an error that leaves the connection usable, eight tasks at
once, quick requests beside slow queries, 24 connections at once, and a
statement cancelled at the client's deadline.

| library | test |
|---|---|
| `tokio-postgres` 0.7, default features | `tokio_postgres_reaches_the_postgres_addon` |
| `sqlx` 0.8, `runtime-tokio` + `postgres`, default features (macros), a pool | `sqlx_reaches_the_postgres_addon` |
| a raw `socket2` socket, blocking | `a_slow_postgres_query_over_socket2_does_not_hold_up_the_app` |

What the build does for them (`runtime/rust/src/rust.rs`), without the
program changing:

- `tokio-postgres` leaves its socket connect out on wasm32 (a `cfg` in its
  manifest and sources), and its default `runtime` feature then does not
  compile. The program is built against a copy with that `cfg` taken off;
  its `socket2` is the shim.
- `whoami` 2 (the default user name) reads the environment through `wasite`
  1, which imports WASI preview 2. `wasite` is replaced by one that reads the
  process environment (`shims/wasite-shim`).
- `home` (`sqlx` looks for `~/.pgpass`) compiles on Unix and Windows only;
  the program gets a copy whose Unix answer applies here too.
- The Tokio shim has what the two call: `net::lookup_host`, a stream's
  `try_read_buf` / `try_write` / `poll_read_ready` (how `sqlx` reads and
  writes), `time::timeout` on a host timer (Tokio's timer wheel is not
  turned, so its own never fired; a dropped timer is given back,
  `lacho_host.job_drop`), and `task::JoinHandle` / `runtime::Handle` that
  spawn on the shim's executor (a task given to Tokio's own scheduler never
  ran).
- Timers are the shim's own, on a host timer: `time::sleep` counts from
  when it is made, `time::interval` ticks (Tokio's own waited on its timer
  wheel and ticked once), late ticks follow Tokio's rules.
- A waiting timer does not keep the app awake (`SockHub::working`). A pool
  always has one (`sqlx` checks its idle connections every ten minutes);
  before, such an app was never at rest: it was dropped without an image and
  started again on the next request. Now it sleeps with its memory and its
  connections, and the first poll after the wake starts the timer again for
  the time left.
- The app's clock (`crates/runtime/src/clock.rs`) stops while the app sleeps
  and goes on from the same reading (image label `clock_ns`); it used to
  start from zero in every woken instance, so every `Instant` the program
  held was in the future. Ids the host gives out (connections, timers) go on
  after the ones in the image (`hub.next_id`), so a connection opened after
  a wake cannot get the id of one the program still holds.
- Go: the shim's poller ends its wait in the host when Go's next timer is
  due (`runtime.lachoTimerWait`, a host timer). Before, Go ran its timers
  only when a request arrived: a handler in `time.Sleep` hung, tickers and
  timeouts did not fire.
- A dialed database connection stays open between its messages (a read
  waits for the next reply; it used to see end-of-file after each one) and
  ends when the database ended it: after `Terminate`, or a `FATAL`.
- The shims apply to the program only. What Cargo builds for the build
  machine itself (the dependencies of a proc macro: `sqlx`'s macros build
  `sqlx-core` with Tokio's sockets) gets Tokio and `socket2` as they are.

Not run: TLS connectors (a client is told no and goes on in the clear, at
the host; no test builds one), `LISTEN` notifications arriving on an idle
connection through these libraries (a notification is delivered with the
next reply), `COPY`, `deadpool` and `bb8` pools, `diesel` with Postgres
(`libpq` is C).

### Sleep and wake

The app's memory image holds every backend: their heaps, parking areas and
the shared segment are pages of it. The leader's image labels hold the pool
(range, parking areas, which slot is in place, which connection has which
slot and whether it is inside a transaction); each attached backend adds an
image of its wasm globals (`postgres.bN.snap`). The app sleeps only when no
backend is inside a call. After the image, nothing touches the backends'
files: they do not exit and sessions are not reset, so the wake resumes them
as they were, open transactions and prepared statements included.

## Proven

Run on the final code unless noted.

| what | how |
|---|---|
| each connection its own transaction and session; one buffer pool and catalog | `backends_tests::every_connection_has_its_own_transaction_and_session` |
| a connection waits for a row lock inside its call; the others (and the lock holder) go on; it continues at commit | `a_connection_waits_for_a_row_lock_and_nobody_else_does` |
| a deadlock is found and exactly one side gets `40P01` | `a_deadlock_is_found_and_one_side_gives_way` |
| `statement_timeout` (sleeping and computing), `lock_timeout`, `pg_cancel_backend` from another connection | `timeouts_and_cancel_reach_a_running_backend` |
| a slow query shares the engine: fast queries on another connection answer meanwhile, worst under 500 ms | `a_slow_query_shares_the_engine_with_other_connections` |
| a starting connection shares the engine: with its file calls made slow on its turn (a 2 s start), another connection's fast queries answer meanwhile, worst under 500 ms | `a_starting_connection_does_not_hold_up_the_others` (on the engine before: 4 answers, one waited 1.43 s) |
| messages between host and Postgres never touch the disk; with the disk busy (dd writing 1 GB files with sync, in a loop), a fast query beside a backend in a slow file call stays under 500 ms | `statements_pass_through_memory_not_files` (with the wire files on disk: `.lock.out` files left there); `a_slow_file_call_of_one_backend_does_not_hold_up_the_others` 20 of 20 on Linux under that load (with the files on disk: 13 of 13 failed, waits 0.8 to 2.2 s) |
| Terminate and hang-up reset the session (open transaction rolled back, prepared statements and settings gone); the backend serves the next connection | `a_closed_connection_gives_its_backend_to_the_next_one` |
| `pg_terminate_backend`: `57P01` to its client, its transaction and locks gone, the connection carries on with a new backend | `a_terminated_backend_leaves_and_its_connection_gets_a_new_one` |
| `pg_terminate_backend` of an idle session in a transaction: a waiter on its row lock goes on at once | `an_idle_backend_told_to_terminate_lets_go_of_its_locks_at_once` |
| a cancel sent to an idle backend cancels nothing later | `a_cancel_sent_to_an_idle_backend_cancels_nothing` |
| a backend that cancels or terminates itself takes it in that statement | `a_backend_that_signals_itself_takes_the_signal_at_once` |
| a client's cancel request stops the statement of the backend it names, only with its key; a wrong key does nothing (on the code before: the request was taken for a startup and asked for a password) | `a_cancel_request_stops_the_statement_it_names` |
| a startup packet is answered with the whole welcome, no password asked (before: `AuthenticationMD5Password`, and a client with none configured gave up) | `a_connection_is_in_without_a_password` |
| a request for TLS or GSS encryption is answered `N`, and the startup packet after it on the same connection gets its welcome (before: the request was taken for a startup packet) | `a_request_for_tls_is_declined_and_the_connection_goes_on` |
| a close (Terminate or hang-up; idle, in a transaction, in a failed one, a `BEGIN` in the packet of the Terminate) draws no notice and rolls back what was open (on the code before: 2 warnings) | `closing_a_connection_draws_no_warning` |
| a new cluster's system views and catalog SQL functions are in `pg_catalog` and work, nothing is in `public` (on the engine before: 78 relations, 80 functions in `public`; `round(numeric)` `42601`) | `a_new_cluster_has_its_catalog_in_pg_catalog` |
| an idle backend's state (`idle`, `idle in transaction`) and statistics (function calls, rows inserted) reach another connection (on the engine before: calls 0, state `active`) | `an_idle_backend_reports_its_state_and_statistics` |
| backends and the leader run with a backend's settings: every plan type, system tables protected, no DEBUG or connection log lines (on the engine before: `enable_seqscan` off) | `backends_run_with_a_backends_settings` |
| `pg_import_system_collations` (initdb's locale list) draws no warning (on the engine before: `ClosePipeStream` warning) | `reading_the_system_locales_draws_no_warning` |
| startup packet settings apply, `RESET` returns to them, the next connection on the backend does not inherit them | `startup_settings_apply_and_stay_with_their_connection` |
| a bad startup setting ends the connection | `a_bad_startup_setting_ends_the_connection` |
| runaway recursion (PL/pgSQL and SQL functions) ends in `54001`; nothing else is overwritten | `runaway_recursion_ends_in_an_error` (on the engine before: no error at all) |
| a hundred nested PL/pgSQL calls with exception blocks (isolation's `subxid-overflow`) | `a_hundred_nested_calls_with_subtransactions_run` (on the engine before: `24000` at COMMIT) |
| the native-stack count, nested calls, a thread near its end | `native_stack::tests` |
| past the last backend a connection waits and is served once one closes (on the code before: `53300` at once) | `a_connection_past_the_last_backend_waits_for_one` |
| a waiting connection that hangs up leaves the line; the next one is served | `a_waiting_connection_that_hangs_up_leaves_the_line` |
| ten connections in a transaction at once, a backend each (Node `pg`'s default pool; on the code before: the 9th got `53300`) | `ten_connections_in_transactions_at_once_have_a_backend_each` |
| `NOTIFY` reaches a listening connection | `notify_reaches_a_listening_connection` |
| a backend that exited is replaced in its slot at once (before: the new one attached on the dead one's static memory and trapped) | `an_exited_backend_is_replaced_in_its_slot_at_once` (fails on the code before) |
| a backend that exits mid-call leaves no open file: the app sleeps and wakes after it (before: wake failed, `.s.PGSQL.5432-N.in` missing) | `an_app_sleeps_and_wakes_after_a_backend_exited` (fails on the engine before) |
| `postgresql.conf` reaches the leader and attached backends on first boot and after a restart; `ALTER SYSTEM SET max_connections` waits for a restart and new backends still attach | `the_config_file_reaches_every_backend` (fails on the engine before) |
| a connection creates its tables in `public`; `DISCARD ALL` returns to the default `search_path` | `a_connection_creates_its_tables_in_public` (fails on the engine before: `pg_catalog`) |
| a named extended-protocol portal, half read, goes on after sleep and wake | `a_named_portal_survives_sleep_and_wake` |
| open transactions, prepared statements and settings survive sleep and wake | `sessions_survive_sleep_and_wake` |
| the same in a deployed **Rust** app: separate transactions, a lock wait that resolves, a reported deadlock, all of it after sleep/wake, a closed connection rolled back | `runtime/rust/tests/build.rs` `postgres_connections_have_their_own_transactions` |
| the same in a deployed **Go** app | `runtime/go/tests/serve.rs` `go_postgres_connections_have_their_own_transactions` |
| an app that uses `sqlx` or `tokio-postgres` wakes with its memory, its kept connection still in its session, and connections opened after the wake are new sessions | `runtime/rust/tests/build.rs` `sqlx_reaches_the_postgres_addon`, `tokio_postgres_reaches_the_postgres_addon` (with a waiting timer counted as work, the `sqlx` app starts again: "the program started again instead of waking with its memory") |
| Tokio timers keep time and go on after a wake: `interval`, a sleep made before it is awaited, a ticker and a ten-minute timer waiting across three sleeps, the clock not going back and not counting the time asleep | `runtime/rust/tests/build.rs` `tokio_timers_keep_time_and_go_on_after_a_wake` |
| the same for Go: `time.Sleep` in a handler, a ticker, the clock, across three sleeps | `runtime/go/tests/serve.rs` `go_timers_go_on_after_a_wake` (before: the first `time.Sleep` request timed out) |
| both app tests fail without the change: with the host pointed at the one-backend build, both stop at their first check (B sees A's uncommitted row: `3`, not `2`) | run once on 2026-11-18, `merge::POSTGRES_OWN_WASM` set back to `lacho-postgres.own.wasm` for the run |
| invalidation between backends: `ALTER TABLE` / `DROP TABLE` on one is seen by the others | spike driver (`addons/postgres/spike/multi-backend`), 65 checks, single thread |
| crash recovery: every backend dropped without shutdown, one backend replays the WAL of all | spike driver |

The five suites on the final code (2026-11-18, one after another):
`lacho-runtime` lib 129 passed, `axum_e2e` 10, `guest_e2e` 13,
`lacho-builder --test build` 25 (1 ignored: it fetches from the npm
registry), `lacho-go --test serve` 22. In the first build-suite run of that
set, `a_rust_file_walk_does_not_park_per_stat` (no Postgres) took 41 ms
against its 20 ms limit; it passed 5 runs alone, 3 beside the Postgres
connections test, and the whole build suite run again.

The first full run found a host bug, since fixed: the image flush ran the
leader's `CHECKPOINT` without its turn and with another backend's static range
in place, so a flush during a running query hung
(`a_slow_postgres_query_does_not_block_other_requests`). Every direct call into
the engine now takes its turn (`AddonInstance::enter`).

Found and fixed with the settings: attached backends ran with
`search_path = pg_catalog`, so an unqualified `CREATE TABLE` on a connection
made the table in `pg_catalog`; the first boot's leader kept bootstrap's
`client_min_messages = debug3` and sent DEBUG messages to every client.

Three inherited defects were found and fixed on the way: a backend was never
entered in the invalidation array (`sinvaladt.c`), so another backend's
schema change never reached it; `MyProcPid` was never set (every backend was
pid 0, invisible in `pg_stat_activity`); timeouts were switched off.

## Not covered

- **Parallel execution.** Backends take turns: one core for Postgres per app
  (stage 2 in the history below). A slow query shares time with a fast one;
  it does not run beside it.
- **Postgres' isolation suite** (`src/test/isolation`, 117 specs, through
  the ignored test `postgres_isolation_suite`): 112 pass on the release
  engine of 2026-11-22 (99 before the fixes above, 109 before the catalog
  and settings fixes). The five left need what the platform does not have:
  - `eval-plan-qual`, `eval-plan-qual-trigger`,
    `insert-conflict-specconflict`: NOTICEs of a session waiting on a lock
    arrive when its call returns, so their order against other sessions'
    output differs. The guest's exchange answers once per call (request and
    reply); sending a reply before the statement ends needs a streaming
    exchange in every guest shim. `insert-conflict-specconflict` also runs
    for 12 minutes: its steps wait out the tester's timeouts for the
    notices.
  - `intra-grant-inplace-db` names a database `isolation_regression`: an app
    has one database.
  - `deadlock-parallel`: no parallel workers (backends take turns on one
    core; there are no background worker processes).
- **A file call that blocks in the kernel** holds the turn while it does
  (a slow disk read, an open on a slow file system). Only syncs and deletes
  run off the turn. A stretch of pure computation with no
  `CHECK_FOR_INTERRUPTS` and no file call also holds it; none is known to
  be long.
- **Statistics of an idle backend** flushed within a second of its last
  flush wait for its next statement: there is no idle timer.
- **A backend asleep on a lock blocks sleep**: the app does not sleep until
  that wait ends (lock holders are other connections of the same app, so the
  app is busy anyway). Not tested with a client that holds a lock and goes
  idle for hours.
- **`pg_reload_conf()`** is not wired: a setting changed in the file applies
  at the next restart, not at a reload.
- **One-backend engines** (the sibling build, no pool) still run on the
  module's 128 KiB stack with no depth reference point.
- **Other engines' native stacks.** The host's worker threads have 2 MiB
  stacks and Wasmtime allows 8 MiB: a deep recursion in SQLite or Valkey can
  still overflow a worker thread (Postgres stops itself first).
- **Valkey and SQLite** are unchanged.
- The spike driver's checks run on one thread; the host's turn hand-off is
  covered by the tests above, not by the driver.

## Build

`addons/postgres/build-pglite.sh` builds from `.toolchain/src/pglite-build`,
which now carries the `backends/` changes; `install-pglite.sh` checks the
marker and installs `lacho-postgres.backends.wasm`. A quick rebuild of a few
files: the staged image `lacho-pglite-stage` (see
`addons/postgres/spike/multi-backend/build.sh`).

## History

The first version of this document was the design; the spike in
`addons/postgres/spike/multi-backend/` proved attach and isolation on one
thread before the host side was written. Stage 2, not built: link Postgres
position independent (`-pie`, a PIC wasi-libc and zlib) so each backend has
its own static memory, drop the swap, and let backends run at the same time
on wasm atomics. A link attempt showed 1003 relocations to fix, all in
wasi-libc and zlib objects, none in Postgres.
