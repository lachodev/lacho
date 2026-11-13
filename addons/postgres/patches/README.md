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
