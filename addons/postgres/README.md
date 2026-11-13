# Postgres addon (kind `postgres`)

Two builds:

- **Sibling** (below): Electric's stock `pglite.wasi`, its own instance and memory.
- **One wasm**: our own build linked into the guest at 80 MiB
  (`build-pglite.sh` → `install-pglite.sh` → `.toolchain/lacho-postgres.own.wasm`).
  See [`../README.md`](../README.md#one-wasm-guest--engines-in-one-module-one-memory).

Public name is **Postgres**. The sibling WASM is Electric’s WASI
[`pglite.wasi`](https://github.com/electric-sql/pglite) (libpglite), vendored
via `vendor/pglite-wasi-17.tar.gz`. Tenants never import `@electric-sql/pglite`.

```bash
./build.sh
# → ../.toolchain/lacho-postgres.wasm
# → ../.toolchain/pglite-prefix/
```

The stock binary exports `pgl_initdb` / `interactive_one`, not `lacho_addon_*`.
The host uses the same WASI linker as sqlite and maps `LAC1` methods `wire` and
`sql` onto file transport (`{durable}/postgres/pglite/base/.s.PGSQL.5432.*`).
PGDATA is file-backed. `shared_buffers` is forced to 8MB after initdb.

Measured `Memory::data_size` after `open` (debug host test): **~161 MB**.
That is the wasm heap + catalog, not the 3 MB gzip download. Postgres stays
the heavy addon; SQLite stays the default. On idle the host checkpoints
PGDATA, writes `guest.snap`, and drops the Store (no `postgres.snap`, no
keep-warm pin). Wake is a new instantiate + `open` on the same files.

Apps use `pg` / postgres.js / Prisma against `127.0.0.1:5432`. The runtime
`net.Socket` shim forwards packets with `addon_call` target `postgres`.

Remote / job door (same PGDATA): private addon-gw Postgres wire on control
(`[addon_gw].listen_postgres`, prefer loopback). Build/run jobs use an
ephemeral deploy key; operators may also use an org token. Not a public
internet listener. Build `DATABASE_URL` uses `sslmode=disable` (listener
answers SSLRequest with `N`). Extended-protocol frontend messages are read
through `Sync`/`Flush` before one host `wire` call.

The stock WASI prefix only ships `plpgsql`. `build.sh` installs SQL-only
`pgcrypto` and `vector` stubs under `share/postgresql/extension/` so
`CREATE EXTENSION pgcrypto` / `CREATE EXTENSION vector` work;
`gen_random_uuid()` is core PG ≥13.
Detaching the addon wipes durable PGDATA for that app.
