# addons

In-guest WASM addons as **standalone WASI modules**. Not Javy plugins. Not linked into `javy.wasm`.

Each addon is its own `*.wasm`. The host loads it **beside** the app guest (same
hot/cold slot). No network between guest and addons. Calls use one generic
`addon_call` ABI (`method` + typed `value`); the host copies opaque packets and
does not interpret addon-specific schemas.

## Addons

| crate | artifact | role |
|---|---|---|
| `abi/` | Rust lib (`lacho-addon-protocol`) | Shared generic `method + value` codec |
| `sqlite/` | `lacho-sqlite.wasm` | File-backed SQLite at `/data/db.sqlite` |
| `postgres/` | `lacho-postgres.wasm` (Electric WASI pglite) | File-backed Postgres at `{durable}/postgres/` |
| `valkey/` | `lacho-valkey.wasm` | Valkey-compatible RESP at `{durable}/valkey/` |

Postgres uses the same sibling slot and `addon_call` routing. The vendored
`pglite.wasi` speaks libpglite (`pgl_initdb`); the host maps `wire` / `sql`.

## One wasm (guest + engines in one module, one memory)

Socket guests — Go, and normal Rust programs (a `src/main.rs` bin, built for
`wasm32-wasip1-threads` with the tokio/socket2/libsqlite3 shims) — get the engines
the app attached **linked into the guest module at deploy**
(`crates/runtime/src/merge.rs` `prepare_shared_guest`). The module runs on one
shared memory: the guest on its thread, each engine on a thread of its own, so a
database call never blocks the app. The guest keeps its
`lacho_host.{sqlite_exec,valkey_wire,postgres_wire}` calls; the host passes them
to the engine's thread. Layout (`ENGINE_BAND`):

| range | owner |
|---|---|
| `[0, 64 MiB)` | guest data, stack and initial heap |
| `[64, 72) MiB` | SQLite (`lacho-sqlite.placed.wasm`) |
| `[72, 80) MiB` | Valkey (`lacho-valkey.placed.wasm`) |
| `[80 MiB, __heap_end)` | Postgres (`lacho-postgres.own.wasm`, our own build) |
| after that | grown heaps (Go heap starts at the last engine's `__heap_end`) |

Each engine is linked with `--import-memory --global-base=<slot> --initial-memory=<slot end>`
so its libc heap never reaches the next slot. If any engine is not in its slot or the
guest's memory reaches 64 MiB, **nothing** is merged and all engines stay siblings.

```bash
./build-placed.sh                  # SQLite + Valkey into their slots
./postgres/build-pglite.sh         # our Postgres (Docker, wasi-sdk 25, ~20 min)
./postgres/install-pglite.sh       # → .toolchain/lacho-postgres.own.wasm + pglite-own-prefix
```

Postgres is built from Electric's `pglite-build` tree with: a real CMA array
(`pgl_cma`) instead of "memory address 1", an in-module `lacho_postgres_wire`
export, and **real setjmp/longjmp** (`-mllvm -wasm-enable-sjlj -lsetjmp`, then
`wasm-opt --translate-to-exnref` for Wasmtime's exception handling), so
`elog(ERROR)` unwinds inside Postgres instead of trapping the module.

Idle: the guest yields at its top-level wait (Go `lachoIdlePause`; Rust
`lacho_host.pause` from the tokio shim's executor, resumed in `lacho_resume`),
the host flushes the engines and writes one memory image with the WASI fd table
and every funcref table; wake restores it and the engines resume as they were.

The Go runtime is patched by overlay (`runtime/go`): `osinit` does not claim
pages past the Go heap start, and every `mem_sbrk.go` path syncs `bloc` with the
true memory end, so Go never hands out pages an engine grew.

Merged engines keep their data dirs and mounts (`/sqlite`, `/valkey`,
`/tmp/pglite/base`); their siblings are not opened for that app. Gateway,
console and libSQL HTTP calls run inside the guest's `wait` on its own store.
Before an idle dump the host flushes them (Valkey `save`, SQLite `checkpoint`,
Postgres `CHECKPOINT`).

## SQLite: several queries at once

The database is in WAL mode with one primary connection and three read-only
ones, each on a host thread of its own (`EnginePool` in
`crates/runtime/src/addons/mod.rs`). A statement goes to a free reader first; it
answers a plain read and declines everything else (writes, transactions, PRAGMAs,
anything while the primary has an open transaction), which then runs on the
primary. Readers never wait for a write and a write never waits for them.

SQLite is built without threads, so the host runs one of its threads at a time
(`addons/turns.rs`) and they hand over every 1,000 VM steps
(`lacho_host.engine_yield`). A slow query shares the engine with the others
instead of holding them up; it does not use a second core.

The build turns WAL on for WASI (`sqlite-wal.sh`) and uses SQLite's `unix-excl`
VFS, which keeps the wal-index on the heap, with file locks answered in process:
this engine is the only one that opens the database.

## Resource accounting

- Guest and addon execution are charged to the same per-request fuel budget.
  The addon Store receives the guest's remaining fuel; consumed addon fuel is
  debited from the guest before execution resumes.
- Guest and addon Stores share one aggregate `runtime.memory` limiter. Every
  initial allocation/grow is charged to the app package; adding addons does
  not multiply the plan's memory allowance. Idle instances return their share.
- Fixed sibling overhead is measured by
  [`bench/addon-overhead.mjs`](../bench/addon-overhead.mjs), using
  the same guest artifact with and without the addon.

## Build

```bash
./build.sh
# → .toolchain/lacho-sqlite.wasm
# → .toolchain/lacho-postgres.wasm (+ pglite-prefix)
# → .toolchain/lacho-valkey.wasm
```

Requires the same WASI sysroot and clang as `runtime/js` (see `docs/BUILD.md`).

## Injected Environment Variables

When an addon is attached and the user has **not** set the corresponding env var, the platform injects connection settings automatically. User-set `DATABASE_URL` or `REDIS_URL` means bring-your-own (external) — no platform override.

**Primary SQL:** the first `sqlite` or `postgres` entry in the app `addons` list owns auto-injected `DATABASE_URL`.

| Phase | Postgres | SQLite | Valkey |
|---|---|---|---|
| **Build / run job** | Wire URL + ephemeral deploy key via private addon-gw (`postgres://app:key@host:port/postgres`) | Libsql HTTP URL via private addon-gw + deploy key | `REDIS_URL=redis://127.0.0.1:6379` (env check; guest Valkey is loopback at run) |
| **Run** | Loopback `DATABASE_URL` + `PG*` + `LACHO_POSTGRES=1` | Loopback `DATABASE_URL=http://127.0.0.1/lacho/sqlite` + `LACHO_SQLITE=1` | `REDIS_URL` + `LACHO_VALKEY=1` |

Deploy keys are minted for the build subprocess only and revoked when the build finishes (success or fail).

**Runtime client paths:**

- **Postgres:** `pg` / Prisma → loopback `127.0.0.1:5432` via the `node:net` shim → `addon_call`.
- **SQLite (ORM/libsql):** `@libsql/client` / Prisma libsql → loopback `/lacho/sqlite` via the `fetch` shim → `handleLibsql`.
- **SQLite (native):** `better-sqlite3` / `sqlite3` shims talk to the plugin directly (ignore path and `DATABASE_URL`).

Build and migrate traffic uses the **private addon gateway** on control (`[addon_gw].listen_postgres` wire + `[addon_gw].listen_http` libsql). Prefer loopback binds; Docker builds reach them via `host.docker.internal`. Sleeping addons are woken on first access during build. lacho-api is **not** a database door.

The runtime's `node:net` shim transparently routes loopback connections (`127.0.0.1:5432` for Postgres, `127.0.0.1:6379` for Valkey) in-process via `lacho_host::addon_call`. No actual TCP socket or network stack is used inside the guest.

## Lifecycle & Durability Strategy

Addons differ in their idle and wake strategy based on their storage architecture:

| Addon | Idle / Drop Strategy | Wake Strategy | Typical Wake Latency |
|---|---|---|---|
| **SQLite** | Saves WASM memory heap snapshot (`image/sqlite.snap`) | Restores heap snapshot, rebinds `/data/db.sqlite` fd | < 1 ms |
| **Valkey** | Saves heap snapshot (`image/valkey.snap`) + writes `/data/dump.rdb` | Restores heap snapshot (or loads `dump.rdb` on cold boot) | ~1.4 ms |
| **Postgres (PGlite)** | `CHECKPOINT` dirty buffers + `pgl_shutdown` | Cold instantiate + `open` against file-backed PGDATA | ~50–60 ms |

### Parallel Wake (`max(guest, addon)`)

On cold wake, the host initializes the guest instance and all attached addons in parallel on sibling threads. Total wake time is bounded by the slowest component (`max(guest, addon)`), rather than their sum. If the guest restore fails, pending addon threads join and execute their cleanup (`prepare_drop`) safely.

## Lifecycle

```
hot:   guest instance  +  addon instance(s)   in RAM
idle:  save image/guest.snap + image/<addon>.snap  →  drop instances
cold:  instantiate → restore snaps → (sqlite: rebind WASI fds to same files) → serve
```

See [`docs/STATE_MODEL.md`](../docs/STATE_MODEL.md) for the &lt;100ms goal, copy vs mmap,
and why file-backed sqlite rebinds handles after a memory restore.

## Shape

```
guest adapter                 host                         addon.wasm
─────────────                 ────                         ──────────
encode Call{method,args}
addon_call(target) ─────────► copy bytes + meter
                              invoke lacho_addon_call ───► decode + run method
                              copy reply ◄──────────────── encode Reply
decode Reply
```

Attach/detach is control-plane config (`/v1/.../addons`). **Detach** asks the
host to wipe that addon's durable data only (`{durable}/{kind}/`,
`image/{kind}.snap`). **App delete** detaches every attached addon first (each
addon owns its wipe), then removes app-owned paths (env, logs, artifact,
`guest.snap`, …) — it does **not** `rm -rf` addon directories.
