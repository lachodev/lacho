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
  console, the gateway, and SDK statements that name no connection.
- An **attached backend** (slot N, pid N + 1) is a fresh instance of the
  app's module on the app's memory. It runs the module's start code and
  `pgl_attach(params, slot)`: it gets the pointers Postgres hands an exec'd
  child under `EXEC_BACKEND` (`pgl_backend_params`, 56 bytes from the
  leader), takes a `PGPROC`, and re-runs the shared-structure setup in attach
  mode. Nothing is forked. Attach takes 2 to 3 ms.
- Up to `MAX_BACKENDS` (8) attached backends per app, started on first use.
  A connection gets a free backend (one already attached first). With every
  one taken, a connection idle for 30 s outside a transaction gives its
  backend up (its next message is answered with `57P05`); otherwise the new
  connection gets `53300 too many clients`, as Postgres answers. Nothing
  queues behind an idle transaction.

### Memory

```
module data (read-only)            same for every backend
private static range (669 KiB)     .data, .bss, C stack, first heap page:
  pgl_private_start .. __heap_end  one copy in place, the others parked
pages from memory.grow             each run belongs to whoever grew it:
                                   a backend's heap, the shared segment,
                                   dynamic shared memory segments, the
                                   wire buffer (pgl_cma), parking areas
```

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
  target; it runs the handler at its next interrupt check, wait, or wire
  call. This gives `pg_cancel_backend`, `pg_terminate_backend`, `NOTIFY` and
  procsignal barriers.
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
  backend's transaction is rolled back and its session reset
  (`ROLLBACK; DISCARD ALL`); it then serves the next connection. A client
  `Terminate` does the same.
- A backend that exits (`FATAL`, `pg_terminate_backend`) runs Postgres' exit
  callbacks: its transaction aborts and its locks and `PGPROC` go back. Its
  last words go to its client and the next message gets a new backend.
- SDK calls that name no connection run on the leader, or, while the leader
  is busy and not inside a transaction, on a free backend for that one call.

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
| Terminate and hang-up reset the session (open transaction rolled back, prepared statements and settings gone); the backend serves the next connection | `a_closed_connection_gives_its_backend_to_the_next_one` |
| `pg_terminate_backend`: `57P01` to its client, its transaction and locks gone, the connection carries on with a new backend | `a_terminated_backend_leaves_and_its_connection_gets_a_new_one` |
| `53300` past the last backend, served again once one closes | `connections_past_the_last_backend_are_refused` |
| `NOTIFY` reaches a listening connection | `notify_reaches_a_listening_connection` |
| a backend that exited is replaced in its slot at once (before: the new one attached on the dead one's static memory and trapped) | `an_exited_backend_is_replaced_in_its_slot_at_once` (fails on the code before) |
| a backend that exits mid-call leaves no open file: the app sleeps and wakes after it (before: wake failed, `.s.PGSQL.5432-N.in` missing) | `an_app_sleeps_and_wakes_after_a_backend_exited` (fails on the engine before) |
| `postgresql.conf` reaches the leader and attached backends on first boot and after a restart; `ALTER SYSTEM SET max_connections` waits for a restart and new backends still attach | `the_config_file_reaches_every_backend` (fails on the engine before) |
| a connection creates its tables in `public`; `DISCARD ALL` returns to the default `search_path` | `a_connection_creates_its_tables_in_public` (fails on the engine before: `pg_catalog`) |
| a named extended-protocol portal, half read, goes on after sleep and wake | `a_named_portal_survives_sleep_and_wake` |
| open transactions, prepared statements and settings survive sleep and wake | `sessions_survive_sleep_and_wake` |
| the same in a deployed **Rust** app: separate transactions, a lock wait that resolves, a reported deadlock, all of it after sleep/wake, a closed connection rolled back | `runtime/rust/tests/build.rs` `postgres_connections_have_their_own_transactions` |
| the same in a deployed **Go** app | `runtime/go/tests/serve.rs` `go_postgres_connections_have_their_own_transactions` |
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
- **Load.** No concurrency or stress run beyond the tests above (up to 8
  backends, a few hundred statements). Postgres' own isolation suite
  (`src/test/isolation`) has not been run against the pool.
- **A backend asleep on a lock blocks sleep**: the app does not sleep until
  that wait ends (lock holders are other connections of the same app, so the
  app is busy anyway). Not tested with a client that holds a lock and goes
  idle for hours.
- **Time zones.** The build ships no time zone database
  (`share/postgresql/timezone`): only GMT and fixed offsets work, and
  `SET TIME ZONE 'Europe/Istanbul'` fails. The host sets GMT.
- **`pg_reload_conf()`** is not wired: a setting changed in the file applies
  at the next restart, not at a reload.
- **Memory of an exited backend.** The next backend of the slot starts a new
  heap; the old one's pages (about 1.15 MiB, measured over 20 exits) stay in
  the app's memory and its image until a cold restart. A closed connection
  costs nothing: its backend is reset and reused.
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
