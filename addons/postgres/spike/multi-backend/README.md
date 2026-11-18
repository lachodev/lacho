# Spike: several Postgres backends on one memory

Proof for [`docs/POSTGRES_BACKENDS.md`](../../../../docs/POSTGRES_BACKENDS.md).
Nothing here is built or loaded by the product.

Three instances of our own Postgres build (the `lacho-postgres.own.wasm`
sources, not Electric's stock binary) import one linear memory. The first
starts as lacho starts Postgres today and creates Postgres' shared memory
segment. The other two are fresh process images that attach to it
(`pgl_attach`) and take a `PGPROC` each. One backend runs at a time; the
driver swaps the module's private static range between them.

| path | what |
|---|---|
| `engine/postgres.diff` | Postgres changes: shared segment and dynamic segments on pages of their own, attach hook, no `StartupXLOG` in an attached backend |
| `engine/pgl_attach.c`, `engine/pglite-wasm.diff` | `pgl_backend_params` and `pgl_attach` exports |
| `build.sh` | builds `pglite-mb.wasi` in the staged build image (about 2 minutes) |
| `driver/` | Rust program (wasmtime) that runs the backends and checks the results |
| `run.log` | output of the last run |

```bash
./build.sh
```

```bash
cd driver && cargo run --release -- ../../../../../.toolchain/pglite-build-out/spike-multi-backend/pglite-mb.wasi ../../../../../.toolchain/pglite-own-prefix /tmp/pg-multi-backend-spike
```

The driver prints `[spike]` lines and exits 0 when every check passed. The
engine's own debug output goes to the same stdout and stderr.

`build.sh` needs the docker image `lacho-pglite-stage`: a `docker commit` of
the `build-pglite.sh` container after the Postgres tree was compiled. Without
it, run `../../build-pglite.sh` with the same patches applied to
`.toolchain/src/pglite-build` (a full build).
