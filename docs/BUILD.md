# Lacho — Build & Run

Reproducible steps for guests, host, Javy apps, and local deploy via `lacho-control`.
Production / single-box go-live: [`GO_LIVE.md`](GO_LIVE.md).

## Prerequisites (one-time)

This machine started with Homebrew Rust (native target only, no `rustup`). Step 1
requires the `wasm32-wasip1` target plus a WASI sysroot to cross-compile the C
SQLite that is bundled into the guest.

```bash
# 1. rustup + stable toolchain + wasm target
#    (rustup binary already installed at ~/.cargo/bin/rustup)
rustup toolchain install stable --profile minimal
rustup default stable
rustup target add wasm32-wasip1

# 2. WASI sysroot (provides libc headers like stdio.h for the bundled SQLite C code)
mkdir -p .toolchain && cd .toolchain
curl -fsSL -o wasi-sysroot.tar.gz \
  https://github.com/WebAssembly/wasi-sdk/releases/download/wasi-sdk-27/wasi-sysroot-27.0.tar.gz
tar xzf wasi-sysroot.tar.gz   # -> .toolchain/wasi-sysroot-27.0
cd ..
```

Ensure rustup's toolchain wins over Homebrew's:

```bash
export PATH="$HOME/.cargo/bin:$PATH"
```

## Build the guest (customer app -> WASM)

Apple's clang can target wasm32; it just needs the sysroot for headers.

```bash
cd runtime/rust
export WASI_SYSROOT="$(cd ../../.toolchain/wasi-sysroot-27.0 && pwd)"
export CFLAGS_wasm32_wasip1="--sysroot=$WASI_SYSROOT"
cargo build --release --target wasm32-wasip1
# Artifact: target/wasm32-wasip1/release/lacho-rust.wasm  (~943 KB)
```

Copy it to the stable path the host expects:

```bash
mkdir -p dist
cp target/wasm32-wasip1/release/lacho-rust.wasm dist/lacho-rust.wasm
```

> Note: in this sandboxed environment `CARGO_TARGET_DIR` is redirected to a cache
> dir, so the artifact may land there instead of `./target`. `find . -name lacho-rust.wasm`
> locates it; the `dist/` copy keeps the run step stable.

## Build the snapshot reactor guest (lacho-connect DB)

The fast path is now the reactor library, not the WASI command binary. It exports
`wizer.initialize`, which opens/seeds `:memory:` SQLite at build time.

```bash
cd runtime/rust
export WASI_SYSROOT="$(cd ../../.toolchain/wasi-sysroot-27.0 && pwd)"
export CFLAGS_wasm32_wasip1="--sysroot=$WASI_SYSROOT"
cargo build --release --target wasm32-wasip1 --lib

# Install Wizer once:
cargo install wizer --features env_logger,structopt --locked

# Snapshot the initialized DB into the artifact the host loads:
RAW="$(find "$CARGO_TARGET_DIR" -path '*wasm32-wasip1/release/lacho_rust.wasm' -print -quit)"
mkdir -p dist
wizer --allow-wasi -o dist/lacho-rust.wasm "$RAW"
```

Expected size: ~981 KB. This artifact already contains an open, seeded in-memory
SQLite connection; the request path calls `lacho_handle()` directly and does not
open/connect SQLite.

## Build & run the host (orchestrator)

```bash
cd host
cargo run --release            # defaults to ../runtime/rust/dist/lacho-rust.wasm
# or: cargo run --release -- /path/to/some.wasm
```

Expected output:

```
[lacho-host] building engine (pooling + COW, 10000 slots)...
[lacho-host] loading guest: ../runtime/rust/dist/lacho-rust.wasm
[lacho-host] --- guest output ---
Hello from Lacho
[lacho-host] guest completed. fuel consumed: 533886
```

## Run the HTTP server (Step 2)

```bash
cd host
cargo run --release            # serves on http://127.0.0.1:8080
```

Then:

```bash
curl "http://127.0.0.1:8080/alice?name=Ferhat"   # dynamic HTML from SQL
curl "http://127.0.0.1:8080/alice"               # refresh: visit counter climbs
curl "http://127.0.0.1:8080/bob"                 # a different app, fresh state
```

With the snapshot reactor + warm-instance state model, each `app_id` keeps its own
checkpoint + WAL under host `data_root/<org_id>/<app_id>/`. Response headers expose
hot/cold behavior directly:

- `x-lacho-wake-micros`
- `x-lacho-fuel-used`
- `x-lacho-warm` (`hit` or `cold`)
- `x-lacho-warm-count`

Warm-instance tuning — set in **`host/config/lacho-host.toml`** or per-app policy
(`PUT /v1/control/apps/:app_id/policy`):

```toml
[host]
warm_max = 2000

[defaults.limits.lifecycle]
idle_before_sleep = "15s"

[defaults.limits.sqlite]
flush_at = "256kb"
flush_interval = "5m"
```

Or override the config file path:

```bash
cargo run --release -- --config /path/to/lacho-host.toml
```

> **Note:** `LACHO_IDLE_TTL_MS`, `LACHO_WARM_MAX`, `LACHO_CHECKPOINT_*` env vars are
> **not** read by lacho-host today. Use TOML or per-app policy instead.

> **Build footgun:** if `CARGO_TARGET_DIR` points at a sandbox cache, `cargo build`
> may not update `./target/release/lacho-host`. Run `unset CARGO_TARGET_DIR` before
> building the host.

## Build Addons (`addons/`)

Compile the sibling addon WASMs:

```bash
cd addons
./build.sh
# Outputs:
#   .toolchain/lacho-sqlite.wasm
#   .toolchain/lacho-postgres.wasm (+ .toolchain/pglite-prefix/)
#   .toolchain/lacho-valkey.wasm
```

## Javy mode (`runtime/js`)

```bash
unset CARGO_TARGET_DIR
export PATH="$PWD/.toolchain:$PATH"

cd runtime/js
npm install
npm run build:runtime                   # → ../.toolchain/javy.wasm
node build.mjs --dynamic --app-dir=/path/to/your-app

cd ../../host
cargo run --release
```

Then deploy through control (or write `{data_root}/{app}/manifest.json` + `artifact/app.wasm`). The host does not load a global app wasm.

**Request path:** host writes a binary request blob to guest memory, invokes
`__lacho_dispatch` (warm) or full bundle (first hit), reads binary response from
memory. Internal durability routes: `GET /v1/runtime/ping` (boot before restore),
`GET /v1/runtime/export`, `POST /v1/runtime/restore`, `POST /v1/runtime/wal-replay`,
`POST /v1/runtime/env`.

**Durability layout** (per app, not global):

```
data_root/<org_id>/<app_id>/
  manifest.json       # written by lacho-control deploy
  artifact/app.wasm   # per-app Javy module
  wal.log             # SQL mutation lines since last fold
  checkpoint.bin      # sqlite3 serialize snapshot (after background fold)
  env.json            # optional secrets encrypted with this app's key
```

Control generates each app key and stores it in app metadata. Host caches the
key as `data_root/<org_id>/<app_id>/env.key` for cold wake.

Checkpoint fold runs **off the request path** (background sweeper: WAL size or
timer; on evict only if tail is large). Writes append logical SQL lines to WAL
(captured in `lacho-sql` plugin at `exec`/`run`, drained per response) + fsync policy.

**SQL capture path (Javy):**

```
app → better-sqlite3 shim (API only) → LachoSql.run/exec
       → lacho-sql plugin (rusqlite execute + record mutation)
       → drain on response → host wal.log
```

Replay and checkpoint serialize/deserialize also live in the plugin; Node shims do
not participate in durability.

Run unit tests:

```bash
cd runtime/js && npm test
```

Run integration tests (real host + control + WASM):

```bash
cd test && npm test
```

See [`../test/README.md`](../test/README.md) for the full matrix.

## Deploy via lacho-control (local control plane)

Terminal 1 — runtime:

```bash
unset CARGO_TARGET_DIR
cd host
cargo run --release
```

Terminal 2 — control (config: `control/config/lacho-control.toml`):

```bash
cd control
unset CARGO_TARGET_DIR
export LACHO_PLATFORM_KEY="lacho_platform_$(openssl rand -hex 16)"
export LACHO_PLATFORM_ORG_KEY="$LACHO_PLATFORM_KEY"
cargo run -- migrate
cargo run
# optional: cargo run -- --config /path/to/lacho-control.toml
```

Terminal 3 — create app + deploy:

```bash
# Mint a tenant org (returns org API key once)
curl -s -X POST http://127.0.0.1:3001/v1/provision \
  -H "Authorization: Bearer $LACHO_PLATFORM_ORG_KEY" \
  -H 'Content-Type: application/json' \
  -d '{"name":"acme","token_name":"cli"}'
# export TOKEN=… ORG_ID=… from the response

curl -s -X POST "http://127.0.0.1:3001/v1/orgs/$ORG_ID/apps" \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"app_id":"todo","name":"Todo"}'

curl -s -X POST "http://127.0.0.1:3001/v1/orgs/$ORG_ID/apps/todo/deploy" \
  -H "Authorization: Bearer $TOKEN" \
  -H 'Content-Type: application/json' \
  -d '{"path":"../runtime/js/test/fixtures/express-app"}'

# Via edge (see edge/README.md)
curl -s -H 'Host: todo.localhost' http://127.0.0.1:8443/todos

# Direct host path (no edge)
curl http://127.0.0.1:8080/todo/todos
```

Optional fourth terminal — edge stack for public URLs:

```bash
cd edge && cargo run --release          # public :8443/:9443 + health :9090
```

Full API reference: [`control/README.md`](../control/README.md).
Edge routing: [`edge/README.md`](../edge/README.md).

## Local full stack (host + control + edge)

One-time JS toolchain:

```bash
cd runtime/js
npm install
npm run build:runtime
npm run build:fixture   # optional bootstrap wasm until first deploy
```

Create the database and set the platform key before starting control:

```bash
cd control
export LACHO_PLATFORM_KEY="lacho_platform_$(openssl rand -hex 16)"
export LACHO_PLATFORM_ORG_KEY="$LACHO_PLATFORM_KEY"
cargo run -- migrate
```

| Terminal | Command |
|----------|---------|
| 1 — host | `cd host && unset CARGO_TARGET_DIR && cargo run --release` |
| 2 — control | `cd control && unset CARGO_TARGET_DIR && cargo run` |
| 3 — edge | `cd edge && cargo run --release` (`:8443` / `:9443` public, `:9090` health) |
| optional — api | `cd apps/api && LACHO_CONTROL_URL=http://127.0.0.1:3001 LACHO_API_KEY_SECRET=dev-api-key-secret-change-me npm start` |
| optional — dashboard | Same `LACHO_PLATFORM_ORG_KEY`; see [`apps/dashboard/README.md`](../apps/dashboard/README.md) |

Minimal path without edge: terminals **1 + 2** only; hit host as
`http://127.0.0.1:8080/{app_id}/…`.

## What this proves

- **In-process SQLite**: the guest ran a real SQL `CREATE/INSERT/SELECT` with no
  network and no DB server — the SQLite engine lives inside the Wasm module.
- **Pooling allocator + COW**: the engine reserved 10,000 instance slots in virtual
  memory at boot without consuming physical RAM.
- **The cost valve works**: reactor requests run under a **5×10⁹** fuel budget;
  Javy requests under **5×10¹⁰** (see `x-lacho-fuel-used`), plus a **32 MiB**
  per-instance memory cap, filesystem + network denied by default.

## Versions pinned

- Rust stable 1.96.0, target `wasm32-wasip1`
- `rusqlite` 0.32 (`bundled`), `libsqlite3-sys` 0.30
- `wasmtime` / `wasmtime-wasi` 27
- WASI sysroot 27.0
- Javy 8.1.1 (`.toolchain/javy`), esbuild 0.28

## JS Express app → WASM (`runtime/js`)

Living docs: [`../runtime/js/README.md`](../runtime/js/README.md).
Historical Phase 0 verdict: [`archive/COMPILER_PHASE0.md`](archive/COMPILER_PHASE0.md).

```bash
export PATH="$PWD/.toolchain:$PATH"

cd runtime/js
npm install
npm run build:runtime             # runtime → ../.toolchain/javy.wasm
npm run build:fixture             # app-dyn.wasm from test fixture only
npm test

# Standalone wasmtime smoke (not lacho-host warm path):
echo '{"method":"GET","path":"/todos","query":{},"body":null}' | wasmtime dist/app.wasm

echo '{"method":"POST","path":"/todos","body":{"title":"test"}}' | \
  wasmtime --preload javy-default-plugin-v3=../../.toolchain/javy.wasm dist/app-dyn.wasm
```

Node.js is **build-time only** (esbuild). Runtime is Wasmtime + QuickJS in WASM.
