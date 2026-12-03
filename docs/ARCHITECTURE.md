# Lacho — Architecture

This document describes the technical design that makes "lacho idle cost, lacho cold start" physically real, and — just as importantly — what it deliberately does **not** try to do yet.

---

## 1. Design goals (in priority order)

1. **Idle app cost → ~$0.** A dormant app must consume no RAM and no CPU — just bytes on disk.
2. **Sub-millisecond wake.** A request to a sleeping app must execute almost immediately (no JIT warmup, no container boot).
3. **Safe multi-tenancy of untrusted code.** We run strangers' code for free; isolation must be the default, not bolted on.
4. **Bounded blast radius.** No single app can exhaust CPU, memory, or network and take down the box or the bill.
5. **Density.** Thousands of apps share one box; per-instance overhead must be minimal.

## 2. The core insight: the app slot is a colocated WASM bundle

A "Lacho app" is one metered hot/cold slot containing the guest plus its
declared addon modules (`lacho-sqlite.wasm`, `lacho-postgres.wasm`, `lacho-valkey.wasm`).
Addons run as sibling WASM instances in the same host process — not separate database servers.
There is no network hop and no separately provisioned database. Guest and addons share one app-level
CPU budget while keeping separate linear memories for isolation. Their allocations are summed
under one app-level memory budget.

```
┌─────────────────────────────── one app slot ───────────────────────────────┐
│  guest + javy.wasm          lacho-sqlite.wasm   lacho-postgres  lacho-valkey│
│  user handler + JS heap     SQLite / Postgres / Valkey + separate memories  │
│           └──────── compact typed ABI; no TCP network ────────┘            │
│                 one fuel & memory accounting envelope                       │
└─────────────────────────────────────────────────────────────────────────────┘
```

The measured Wasmtime separation machinery is **4.2 KB per warm addon
instance** at 1,000 instances; see [`BENCHMARKS.md`](BENCHMARKS.md). Addon
working memory is not overhead: it is part of the app package's resource use
and would also exist in an embedded design.

## 3. The runtime: Wasmtime, in Rust

**Why Rust + Wasmtime** (decided): Wasmtime is Rust-native, so the features our moat depends on are first-class; no GC means predictable density and latency; memory safety while hosting untrusted code. Go (GC + lagging CGO bindings, or wazero without pooling+COW) and C++ (manual memory over untrusted code, no upside) were rejected.

### 3.1 Density via the Pooling Allocator + Copy-on-Write

Two Wasmtime features do the heavy lifting:

- **`PoolingAllocationConfig`** — pre-reserves a fixed *virtual* memory layout for up to N instances at boot. Virtual address space is cheap; physical RAM is only touched on use. This avoids the per-instance ~6–8 GB guard-page reservation that would exhaust virtual memory if you naïvely spawned thousands of instances.
- **`Config::memory_init_cow(true)`** — maps the module's initial linear memory image **copy-on-write**. Every instance shares one read-only physical copy of the code/data; the kernel only allocates private pages when an instance *mutates* state. 10,000 identical guests → one physical copy of the bytes until they diverge.

**Honest caveat:** COW sharing is huge for *identical* code, but each app's *mutated* heap/DB pages become private and must be resident **while active**. So the real capacity metric is **max concurrent *active* instances**, set by the traffic distribution — not "total apps." Total dormant apps is bounded mainly by disk + metadata.

### 3.2 Scale-to-zero lifecycle

```
deployed → on disk, 0 RAM
  │  request arrives for /:app_id
  ▼
instantiate from pool (COW map) → run handler → respond
  │  idle for T seconds
  ▼
instance returned to pool / torn down → back to 0 RAM
```

No request = no instance = no cost. This lifecycle *is* the "lacho idle cost" guarantee.

### 3.3 Addon modules and the app slot

Every provided addon is a separate versioned WASM artifact:
- `lacho-sqlite.wasm`: Embedded relational SQLite instance, memory snapshot + `/data/db.sqlite` file backing.
- `lacho-postgres.wasm`: Full Postgres 17 engine (WASI PGlite), file-backed PGDATA with `CHECKPOINT` / `pgl_shutdown`.
- `lacho-valkey.wasm`: In-memory Redis-compatible key-value store, memory snapshot + `/data/dump.rdb` RDB fallback.

The host loads the declared modules beside the guest and treats the set as **one app slot**:

- one hot/cold lifecycle and eviction decision,
- parallel wake across guest and addons (`max(guest, addon)` wall time),
- one aggregate memory allowance, tracked and reported per addon kind (`app`, `sqlite`, `postgres`, `valkey`),
- one request CPU/fuel allowance,
- separate linear memories, snapshots, and durable directories,
- in-process networking via `node:net` loopback shims (`127.0.0.1:5432`, `127.0.0.1:6379`),
- compact typed binary calls through host imports.

Separation is the default architecture, not a special path for large addons.
It gives addon isolation, independent implementation/runtime choice, and a
stable extension ABI without turning each addon into a network service.
Measured fixed Wasmtime machinery is 4.2 KB per warm addon instance; actual
addon working state is charged to the app package.

### 3.4 Multicore execution and concurrency

`lacho-host` is one process but not one execution thread:

- Tokio runs a multithreaded runtime.
- Synchronous Wasmtime work is moved to `spawn_blocking`, allowing different
  apps to execute on different CPU cores.
- Wasmtime's shared `Engine` and compiled modules are thread-safe.
- Requests for one app are serialized by that app's mutex (the current
  single-writer/state-consistency rule).
- Each addon mutex belongs to one app; there is no global SQLite/addon lock.
- Guest→addon calls are synchronous on the same blocking worker. They do not
  use another process, socket, or global dispatcher.

Thousands of **warm** instances therefore do not imply thousands of active
threads. CPU cost comes from concurrently executing requests. The host can use
all cores across apps, while one hot app is currently limited to one active
request at a time.

Current scalability risks and committed remedies:

| Risk | Current behavior | Required design |
|---|---|---|
| Blocking-pool oversubscription | `spawn_blocking` may create far more workers than physical cores | Add a host execution semaphore sized from available cores and benchmark a small configurable multiplier |
| Warm-map contention | One mutex protects warm-app lookup/insertion; critical sections are short | Shard the map by app id or move to a concurrent map after contention appears in profiles |
| Single hot-app ceiling | Per-app mutex serializes all requests | Keep serialization for stateful writes; later permit bounded concurrent read/stateless execution with explicit addon capabilities |
| No node-wide CPU fairness | Fuel bounds one request but does not schedule tenants over time | Add rolling per-app CPU credits, weighted queues, and plan priority before public multi-tenant production |
| Fuel cannot stop blocked host I/O | Fuel meters WASM instructions only | Enable Wasmtime epoch interruption and host-operation deadlines |

The acceptance benchmark is multicore saturation at 1/2/4/8 assigned cores,
with many app ids and 0/1/3 addons, reporting throughput, p50/p99 latency,
blocking-thread count, warm-map contention, and fairness under one noisy app.

## 4. Isolation & the cost valve (day-1, not later)

The WASM sandbox is our security model and it's mostly free:

- **Deny by default.** A guest gets *no* filesystem, *no* network, *no* syscalls unless we explicitly grant a WASI capability. Running untrusted code is the thing this architecture is *better* at than containers.
- **Aggregate memory ceiling (live today).** Guest and addon Stores share one
  `runtime.memory` limiter. Initial memories and every later grow draw from the
  same app allowance; attaching three addons does not create three allowances.
- **Aggregate CPU ceiling via Wasmtime fuel (live today).** Each request runs
  under a hard fuel budget (`5×10⁹` reactor, `5×10¹⁰` Javy). Addon fuel is
  debited from the guest's remaining request budget. Total consumption is
  returned in `x-lacho-fuel-used`; `x-lacho-addon-fuel-used` is diagnostic only.
- **Wall-clock preemption (planned).** Wasmtime `epoch_interruption` for max wall time per request — not wired yet; fuel alone does not bound slow host I/O or pathological native-call patterns.
- **Egress control.** Outbound HTTP/HTTPS is **host-mediated** via `lacho_host::fetch`
  (see `plugins/lacho-fetch`, `shims/fetch.js`). Guests cannot open raw sockets.
  Defaults: 5s timeout, 60 req/min per app, http/https only, host + per-app blocklists,
  SSRF guards on private/loopback IPs. First-party apps listed in control
  control `control_access` get `egress.allow_control` and may call **only** the
  configured host `control_url` origin (exact scheme/host/port) — not arbitrary
  private IPs. Tenants cannot set `allow_control` via the API.
  Idle TTL resets on outbound activity; instances with `in_use > 0` cannot evict mid-request.
- **Kill switch.** Per-tenant disable to instantly stop an abusive app.

Memory, CPU, egress, and the kill switch form the cost valve that keeps
"free for idle" from becoming "bankrupt on one viral app."

### 4.1 Plans and usage accounting

The billable/schedulable unit is the **app package**, never an individual WASM
instance. A package is `guest + declared addons`; internal module count is an
implementation detail.

| Resource | Accounting unit | Enforcement |
|---|---|---|
| CPU | Sum of guest + all addon fuel per request; later monthly/rolling credits per account or app | Hard request fuel is live; monthly consumption billing is not designed yet |
| Memory | Sum of live guest/addon memories; product intent is a fixed account-wide pool across apps | Per-app aggregate limiter is live; account-wide pool is pending |
| Requests/body | Per app | Request/response byte limits are live |
| Egress | Sum of guest-mediated outbound traffic for the app | Rate, size, timeout, and destination controls are live |
| Storage | Guest snapshots + addon snapshots + durable addon files | Must be measured and reported per app; plan storage ceilings are pending |
| Warm capacity | One logical app slot, physically `1 + addon_count` instances | Host warm/LRU caps are live; plan priority/reservation is pending |

Adding an addon grants **no new CPU or memory**. It consumes the app's existing
envelope. A user may choose a larger plan or reduce another component's usage.
This preserves VPS-style economics: a node has finite CPU, RAM, disk, and
egress; every app package draws from those same physical pools.

Two product modes can share this accounting:

- **Dynamic/shared:** burst within hard request/memory limits, consume rolling
  credits, and yield under node pressure according to plan priority.
- **Reserved:** control reserves an app package's memory and minimum CPU share
  during placement; unused reservation is still billable.

Control-plane plan work must translate product plans into host policy, reject
attachments that cannot fit a reserved package, aggregate usage by `app_id`,
and never charge “three addons = three plans.” Addon-specific storage or
licensed features may be priced separately, but compute remains one envelope.

## 5. Durability

Execution memory and durable addon data are separate concerns:

- Guest and addon linear memories/globals are saved as
  `image/<module>.snap` when an app slot evicts.
- File-backed SQLite owns `sqlite/db.sqlite` and SQLite's native journal files.
  Lacho does not maintain a second SQL-string WAL.
- After restoring SQLite's WASM memory, stale WASI descriptors are abandoned
  and rebound to the same durable files. This is a handle rebind, not replay.
- Pure in-WASM addons keep their logical state in their own memory snapshot.
- The old `checkpoint.bin` + `wal.log` replay/fold design was benchmarked,
  rejected, and removed.

Single-node `kill -9` recovery is tested. Multi-host handoff/object-store
replication is not implemented. See [`STATE_MODEL.md`](STATE_MODEL.md) for the
authoritative lifecycle and disk layout.

## 6. Request path (current)

### 6.0 Public routing (single-box alpha)

```text
client → lacho-edge Pingora (:8443)
       → parse Host header → app_id = first label (todo.localhost → todo)
       → (Static Assets Phase)
           → matches static routes (e.g. /_nuxt/, /_next/static/, favicon.ico)?
           → yes: proxy to Static Web Server as /{app_id}/_nuxt/…
       → (Dynamic Phase)
           → rewrite path to /{app_id}{original_path}
           → backend cluster → lacho-host :8080
```

- **lacho-control** is source of truth: on app create, sets `public_host` and parses static routes (e.g., `_nuxt/`, `favicon.ico`) during build. Edge and host dial control orch: edge gets routes/certs/ACME; host gets policy/env/deploy/logs/sqlite RPC. Deploy stages WASM on a shared artifacts dir; orch notifies host to read and install.
- **lacho-edge** holds routes in memory and applies them in Pingora (accept →
  SNI / `Host` → path rewrite). Control never talks to a separate proxy.
- **Transparent Static Routing**: Known static paths are proxied by edge to a local static file server (same public Host — no CDN redirect), bypassing the WASM host.
- **Direct host access** (`http://127.0.0.1:8080/:app_id/…`) still works for dev/debug without the edge stack.

### 6.1 Host execution

```
HTTP router (axum) on lacho-host
       → resolve app_id from URL /:app_id/*
       → warm app slot exists?
          - yes: lock app slot (single writer)
          - no: instantiate guest + declared addon WASMs, restore snapshots,
                rebind addon files
       → apply one aggregate memory allowance
       → set one request fuel tank; addon work debits the same total
       → guest calls addons through compact typed host-mediated packets
       → outbound HTTP via host fetch() only
       → response (+ x-lacho-wake-micros headers)
       → evict by TTL/LRU when idle
```

- **Warm hit:** reuse live instance → ~1 ms (Javy) / ~0.26 ms (reactor).
- **Cold hit:** restore module snapshots; SQLite rebinds its durable files.
- **One app = one serial executor.** Concurrent requests to the same `app_id` queue;
  different `app_id`s run in parallel on different locks.
- **Different apps use multiple cores.** Wasmtime execution runs via Tokio's
  blocking pool; a core-sized admission gate and fair scheduler are required
  before public production (see §3.4 and `ROADMAP.md`).

### 6.2 Guest I/O

An app is a normal program (`_start`): an axum or Go `net/http` server. It
binds its listener as usual; the host takes the place of the socket.

1. The edge hands the request to the app's hub as raw HTTP/1.1 bytes.
2. The program waits in `lacho_host::wait` and takes the request with
   `try_accept`; it answers with `respond`, also raw HTTP/1.1.
3. Its other I/O goes through the host the same way: files, timers, an
   outbound connection (`fetch` through the egress rules), and the databases
   (SQLite, Postgres and Valkey, reached by their own wire protocols).
   Each call that has to wait parks the program's future, so other requests
   go on meanwhile.
4. A program stuck in its own code for longer than the request timeout
   (before its first `wait`: the boot timeout) is stopped, and the next
   request starts a fresh instance.

When the app goes idle, `wait` asks it to pause; its memory image is saved,
and a later wake resumes it in `lacho_resume`.

### 6.3 Per-app durability on disk

Each `app_id` has its own directory (not a global WAL):

```
data_root/<org_id>/
  plan.json
  cpu.json
  <app_id>/
    manifest.json
    artifact/app.wasm
    image/
    sqlite/
    env.json
    env.key
    policy.json
    org_id
```

Control generates a random key when it creates an app and stores that key in
the app row. Host caches a mode-`0600` copy at
`data_root/<org_id>/<app_id>/env.key` so cold wakes do not depend on a control RPC.
The former global host environment key and its file format are unsupported.

- A warm slot uses its live memories and open addon files.
- On eviction, all module memories are snapshotted and instances are dropped.
- On cold wake, snapshots are restored; file-backed addons rebind their files.
- Future HA replicates the whole app directory (artifacts, module snapshots,
  addon files) under one-writer placement.

### 6.4 Deploy path (lacho-control, local)

1. Client calls `POST /v1/apps/:app_id/deploy` with source path → **202** + `deploy_id`.
2. Background builder runs `runtime/js/build.mjs`.
3. **Atomic Deploy**: The builder first uploads static assets to the CDN, then pushes the compiled WASM payload to the host, ensuring lacho downtime and preventing broken states.
4. Client polls `GET /v1/deploys/:deploy_id` until `live` or `failed`.

GitHub webhook → same pipeline is Phase 3 MVP work.

## 7. JS/TS compiler pipeline — how vibecoder code becomes WASM

The runtime (§3–6) is language-agnostic: it runs any WASM/WASI module. The compiler
pipeline is what lets vibecoders push standard Node.js/Express/Nuxt/Next apps.

### 7.1 Strategy: Javy + Node API shims (not a JS compiler)

We do **not** compile JavaScript to native WASM instructions. Instead:

1. **esbuild** bundles the vibecoder's app + all npm deps into one JS file. A Lacho
   alias plugin swaps Node built-in imports (`http`, `fs`, `path`, etc.) for Lacho
   shim modules that translate Node APIs to platform primitives.
2. **Javy** (Bytecode Alliance, QuickJS-based, v9, production at Shopify) compiles
   the bundled JS to QuickJS bytecode inside a WASM module.
3. **Wizer** pre-initializes the module (run module-level code, set up routes, open
   SQLite) so the request path starts from a warm snapshot.

This is the same strategy Cloudflare Workers uses (shim Node APIs with platform
primitives, not full Node compatibility).

### 7.2 Dynamic linking — the density multiplier

Javy supports dynamic linking, splitting output into:

- **Shared JS runtime** (`javy.wasm`, ~869 KB) — the JS engine. Identical for all apps.
  Loaded once, COW-shared across every instance. Maps perfectly to our pooling
  allocator.
- **Per-app bytecode module** (1–16 KB) — just the user's compiled JS + QuickJS
  bytecode. This is the only per-app artifact on disk.

This is even denser than the current Rust guest prototype: per-app disk drops from
~1 MB to ~1–16 KB, so a 1 TB disk holds **tens of millions** of distinct apps.

### 7.3 Node API shim layer — minimum viable surface

Shims are implemented at the Node module level, not the framework level. Any
framework (Express, Hono, Fastify, Koa, Next.js, Nuxt/Nitro, Remix) that uses
shimmed modules works automatically.

| Node module | Difficulty | Lacho strategy |
|---|---|---|
| `http` (server) | Medium | Binary IO in shared memory (`lacho-io` plugin); not stdin JSON |
| `fs` (read) | Medium | Virtual FS or SQLite-backed asset store |
| `fs` (write) | Denied | Platform policy |
| `path`, `url`, `querystring` | Easy | Pure JS polyfills (npm) |
| `buffer` | Easy | TypedArray wrapper (npm polyfill) |
| `events` | Easy | Pure JS EventEmitter (npm polyfill) |
| `stream` | Medium | Minimal Readable/Writable shim |
| `crypto` | Medium | Partial: HMAC-SHA256, pbkdf2, randomBytes (JS) |
| `util`, `assert`, `os` | Easy | Pure JS polyfills or static values |
| `process.env` | Easy | Host injects per-app secrets from `data_root/<org_id>/<app_id>/env.json` on cold wake |
| npm native addons | Shimmed | e.g. `bcrypt` → pure-JS `bcryptjs` at bundle time; user keeps `import bcrypt from "bcrypt"` |
| `net`, `tls`, `dgram` | **Host fetch only** | `globalThis.fetch` → `lacho_host::fetch` (http/https) |
| `child_process` | **Denied** | No spawning |
| `worker_threads` | **Denied** | Single-threaded by design |

### 7.4 Batteries included — what vibecoders get for free

Because addon WASMs are colocated inside the app slot, features that competing
platforms sell as network services can share Lacho's $0-idle lifecycle:

- **Full-text search** — SQLite FTS5 (already compiled in)
- **Vector / AI embeddings** — sqlite-vec inside the SQLite addon, or a dedicated addon WASM
- **Auth** — bring your own npm stack (`express`, `bcrypt`, `jsonwebtoken`, `express-session`); Lacho shims Node built-ins and transparent npm aliases
- **Auto-generated REST API** — generated from `sqlite_master` schema
- **Realtime** — single-writer knows every mutation; push to WebSocket clients
- **Blob storage** — small files as SQLite BLOBs; large files via platform store

This displaces Supabase (Postgres + Auth + Realtime + Storage + Edge Functions +
Vector + PostgREST), all bundled into the same $0-idle app package and resource
envelope.

## 8. What this is NOT (current scope boundaries)

- Not a general container platform. Workloads must compile to WASM/WASI.
- Not full Node.js. We shim the ~15 built-in modules vibecoders use; native addons
  and unsupported APIs produce clear build-time errors.
- Not multi-region / HA yet. Single box; per-app local durability. Planned: S3
  replicate per `app_id` + placement router (see `ROADMAP.md` Phase 5).
- Not a public multi-tenant product yet. `lacho-control` + `apps/api` + single-box
  edge routing work locally; GitHub App + OAuth + public TLS validation remain Phase 3 gaps.
  Custom domains exist; public ACME needs real DNS. First-party api/dashboard are
  metadata + privilege today — full on-Lacho first-party deployment comes later (see §10).
- Not synchronously globally durable. See §5.

## 9. Components (target system)

| Component | Role | Language | Latency-critical? |
|---|---|---|---|
| `runtime/rust` | Rust reactor guest/reference runtime (legacy fixtures may embed SQLite) | Rust | yes (in guest) |
| `runtime/js` | JS guest: esbuild bundle + shims + Javy app module + `plugins/*` composed by `runtime/` → `javy.wasm` | JS + Rust plugins | yes (in guest) |
| `addons` | Separate provided addon WASMs; SQLite today, more engines later | Rust/WASM | yes (sibling) |
| `addons/abi` | Generic `method + value` guest↔addon ABI (host-opaque) | Rust | yes |
| `lacho-host` | runtime: pooling + COW + app slots + aggregate limits + HTTP router | **Rust** | **yes** |
| Durability | guest/addon snapshots + addon-owned files; future object-store replicate | Rust | partially |
| `lacho-control` | **Private** control plane: provision, orgs, apps, deploy, policy, routing | **Rust** | no |
| `apps/api` | **Public** API plane: GitHub webhooks + one-off `run` jobs; not a DB door | Node (Fastify) | no |
| `lacho-edge` | public HTTP/TLS (Pingora); Host → path rewrite; static paths proxy to file server | **Rust** | partially |
| Dashboard | signup UI, org keys, app ops (calls control privately; public URLs via lacho-api) | Nuxt | no |

The hot path (`lacho-host`) is Rust. The control plane (`lacho-control`) is also Rust for
now; it must not dictate hot-path design. A dashboard can be any frontend calling
the API.

## 10. Control planes & first-party apps

```text
                    ┌─────────────────┐
  tenants / CLI  →  │   lacho-api     │  public (:8787) — scoped keys / webhooks
                    └────────┬────────┘
                             │ private
                    ┌────────▼────────┐
  dashboard BFF  →  │ lacho-control   │  private (:3001) — org keys, provision
                    └────────┬────────┘
                             │
                    ┌────────▼────────┐
                    │   lacho-host    │  private (:8080)
                    └─────────────────┘
```

- **Control stays private.** Dashboard and ops talk to it with org API keys; the
  platform org key may create tenant orgs. Do not expose control publicly.
- **lacho-api is the public surface** for GitHub webhooks (and future command
  routes). Database access for builds uses control’s private addon gateway —
  not lacho-api.
- **The platform key is config-owned.** TOML `platform_key = "${LACHO_PLATFORM_KEY}"`
  (value from `control.env`). It is not an org token and is not stored in sqlite.
- **Reserved `app_id`s** (`api`, `www`, …) are blocked for tenant org tokens;
  the platform Bearer may create `api` and `dashboard` on a provisioned org.
  TOML `control_access` independently maps to host `egress.allow_control`.
- **No heavy `app_type=platform` product concept.** Privilege is config
  (`control_access` → host `allow_control` + `control_url`), not a tenant-visible
  platform mode. Tenant UI never manages this flag.
- **Local workflow:** develop `apps/api` / dashboard as normal apps outside the
  Lacho runtime while they change quickly; deploy them inside Lacho through the
  normal API after explicit migration.

See [`control/README.md`](../control/README.md),
[`apps/api/README.md`](../apps/api/README.md),
[`host/README.md`](../host/README.md),
[`GO_LIVE.md`](GO_LIVE.md).
