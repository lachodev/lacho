# Lacho changes to the pglite build

Applied on top of:

- `electric-sql/pglite-build` at `c195113` (checked out in `.toolchain/src/pglite-build`)
- `electric-sql/postgres-pglite` `REL_17_5_WASM` at `c79a925`, after pglite's own
  `patches-REL_17_5_WASM` (the `postgres-*.diff` files are working-tree diffs against
  that commit, so they also contain pglite's patch hunks; the Lacho hunks are marked
  `Lacho:` / `PGL_CMA` / `__wasm_exception_handling__`).

| file | change |
|---|---|
| `pglite-build.diff` | `-mllvm -wasm-enable-sjlj`, `-lsetjmp` on every link, `--import-memory --global-base=$PG_GLOBAL_BASE`, `__heap_*` exports, `wasm-opt --translate-to-exnref` |
| `pglite-wasm.diff` | CMA is the `pgl_cma` array (not address 1), `lacho_postgres_wire` export, sjlj handler on for WASI |
| `postgres-pqcomm.diff` | `pgl_cma[]` and `PGL_CMA_AT()` for the CMA send/recv buffers |
| `postgres-sjlj.diff` | `c.h` maps `sig*jmp` to `setjmp/longjmp`; `elog.c` rethrows instead of `abort()` |

Build: `../build-pglite.sh` (Docker, alpine 3.21 amd64), then `../install-pglite.sh`.

## A backend per connection (`backends/`)

Exact diffs (before → after) of the changes that let Postgres serve each
connection on a backend of its own. They are already applied to
`.toolchain/src/pglite-build`; the files they replaced are in
`.toolchain/src/pglite-build.backup-backends-20261118`.

| file | change |
|---|---|
| `backends/postgres-backends.diff` | attach to another backend's shared memory (`ipci.c`, `postinit.c`, `proc.c`, `dsm.c`); shared and dynamic segments on pages of their own (`wasm_common.h`, `dsm_impl.c`); semaphores, latch waits and sleeps on the host's futex (`sysv_sema.c`, `latch.c`, `pgsleep.c`); signals between backends and timeouts (`pgl_backend.[ch]`, `miscadmin.h`, `timeout.c`, `signalfuncs.c`, `async.c`); a backend that exits releases its `PGPROC` (`ipc.c`, `elog.c`); every backend registered for cache invalidation (`sinvaladt.c`); one checkpoint at a time (`checkpointer.c`); `pgl_cma` allocated on first use (`pqcomm.c`) |
| `backends/pglite-wasm-backends.diff` | `pgl_attach.c` (exports `pgl_attach`, `pgl_backend_params`, `pgl_private_start`/`end`, `pgl_state`, `pgl_take_closed`, `pgl_backend_exit`, ...); `pgl_private_start_marker` first in `.data`; pids 1 and slot + 1; timeouts initialised; signals delivered between wire calls |

The build installs as `.toolchain/lacho-postgres.backends.wasm`
(`install-pglite.sh` checks the marker); the host is in
`crates/runtime/src/addons/backends.rs`. Design: `docs/POSTGRES_BACKENDS.md`.

