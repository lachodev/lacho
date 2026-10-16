# Lacho — Implementation Roadmap

A phased plan ordered to **kill the biggest risks cheapest first**, then build toward the product. Each phase has a concrete, falsifiable exit criterion.

---

## Phase 0 — Compiler reality check *(highest risk, ~3 days)* ← **DONE**

**Verdict:** **GO** — archived write-up: [`archive/COMPILER_PHASE0.md`](archive/COMPILER_PHASE0.md).

Pipeline proven: Express-style todo app → esbuild + Lacho shims → Javy → WASM →
wasmtime. Dynamic per-app module **27.7 KB** (+ 1.2 MB shared JS runtime).
Javy is wired into `lacho-host` with binary IO (`lacho-io`). Living docs:
[`../runtime/js/README.md`](../runtime/js/README.md).

---

## Phase 1 — The bare-metal proof  ← **DONE**

Prove the execution layer end-to-end on one machine. **No compiler, no network DB, no distribution.**

### Step 1 — `lacho-rust` + `lacho-host` run locally  ← **DONE**
- **`lacho-rust`** (Rust → `wasm32-wasip1`): opens in-memory SQLite, creates a table, inserts `"Hello from Lacho"`, reads it back, prints to stdout. Output: a ~1.5–2 MB `.wasm`.
- **`lacho-host`** (Rust + `wasmtime` + `wasmtime-wasi`): loads the module with **`PoolingAllocationConfig`** + **`memory_init_cow(true)`**, applies a **per-instance memory cap + per-request fuel budget + denied network**, instantiates, and runs it. (Wall-clock **epoch interruption** is planned, not wired yet.)
- **Exit criterion:** `cargo run --release` in `lacho-host` executes the guest and prints the SQLite result, with limits enforced.

### Step 2 — HTTP router + per-app routing  ← **DONE**
- Wired `lacho-host` to `axum`. `GET /<app_id>` wakes an instance from the pool, runs the handler, captures stdout (an HTML page), returns it, drops the instance.
- Each app gets its own `/data` dir (a granted WASI capability) so its file-backed SQLite persists across requests; a different app id starts fresh → per-app state isolation.
- **Exit criterion (met):** `curl /<app_id>` returns dynamic HTML rendered from a live SQL query; the DB-backed visit counter climbs across hits (1→2→3…); idle apps hold no instance (scale-to-zero). Measured end-to-end per-request latency ~1.6–2.6 ms (dominated by file-backed SQLite open + query + render; pure pool instantiation is sub-ms). Wake latency + fuel used are exposed via `x-lacho-wake-micros` / `x-lacho-fuel-used` response headers.

### Step 3 — The honest density benchmark  ← **DONE** (see `BENCHMARKS.md`)
- Built `bench` (raw-HTTP tokio load gen); generated **10,000 distinct apps** each with its own SQLite DB; drove skewed concurrency.
- **Results (M1 Max, 32 GB):** 10,000 dormant apps cost **+34 MB RSS** (~3.4 KB/app; disk-bound, not RAM-bound → ~1M apps/1TB). Uncontended warm service **~1.5 ms p50**. Saturates **~1,900 req/s** active; **~0.2 MB RSS per concurrent active instance** (peak 183 MB at concurrency 200).
- **Verdict:** cost-to-serve a dormant app ≈ $0; binding constraint is the small *active* working set, not total app count. Thesis empirically supported.
- Caveats recorded: shared code module (best-case COW), cold-open-per-request (worst-case latency), no durability yet, laptop/macOS.

### Step 4 — Snapshot-loaded lacho-connect DB  ← **DONE** (see `BENCHMARKS.md`)
- Refactored `lacho-rust` from a WASI command into a reactor library with a tiny host ABI (`lacho_alloc`, `lacho_handle`, `lacho_response_ptr/len`).
- Added Wizer pre-initialization: `wizer.initialize` opens and seeds `:memory:` SQLite at build time, then snapshots the initialized memory image.
- Updated `lacho-host` to call the reactor directly instead of passing env/stdout/filesystem capabilities.
- **Results (M1 Max, 32 GB):** single-stream p50 **256 us**, p99 **346 us**; concurrency-8 p99 **418 us**; saturated throughput **18k+ req/s**; 10k app spread in **0.52s** with ~flat RSS.
- **Verdict:** lacho-connect worked. The request path no longer opens SQLite; cold-from-snapshot is sub-ms. Persistence/replay remains explicitly deferred to Phase 2.

---

## Phase 2 — Durability spike

Starting point: Step 4 proved the lacho-connect snapshot path. Each fresh instance
starts from the immutable Wizer seed snapshot; writes currently mutate private COW
pages and disappear when the instance is dropped. Phase 2 turns those writes into
real persisted state.

### Phase 2a — Durability v0  ← **DONE**
- Added a host-owned per-app append-only visit log at `host/lacho-durable/<app_id>/visits.log`.
- Host appends and `sync_data()`s one logical visit event before rendering; conservative policy: durable before response.
- Host passes the durable visit count into the fresh snapshot instance; guest replays that count into in-memory SQLite and renders from SQL.
- Restart test passed: app rendered visits 1→2→3, host restarted, next request rendered 4 from the log.
- **Limitation:** this proves snapshot+replay mechanics for one known app-level write, not generic SQLite persistence.

### Phase 2a result — replay-from-seed is the WRONG shape  ← **negative result**
- The single-hot-app benchmark proved replay-from-seed is O(n²): one app's wake grew
  4 ms → 45 ms over 2,500 requests (~10.5x), extrapolating to ~170 ms at 10k visits.
- Conclusion: a stateful app must be woken *from* its current state, never *rebuilt*
  from genesis per request. v0 stays in git history as the motivating negative result.

### Phase 2 decision — adopt the warm app-slot state model
- See **`STATE_MODEL.md`** for the full decision record.
- Durable-Object-style lifecycle: one live writable app slot (guest + declared
  addon WASMs), warm while active and restored from per-module snapshots when
  cold.
- File-backed SQLite owns `db.sqlite` and its native durability. The superseded
  Lacho SQL-string `wal.log` / `checkpoint.bin` path is removed.
- Warm app-slot cache is **promoted** from "perf knob" to the foundation of state.

### Phase 2b — Build the state model  ← **MOSTLY DONE (single node)**
1. Warm-instance manager: per-app live instance, LRU+TTL eviction, single-writer lock.  **DONE**
2. Guest + addon memory snapshots under `image/*.snap`.  **DONE**
3. File-backed sibling SQLite with addon-owned durability and fd rebind.  **DONE**
4. Javy binary HTTP IO (`lacho-io`) and typed binary addon ABI.  **DONE**
5. Cold wake + `kill -9` recovery.  **DONE** — `test`
6. Aggregate guest+addon fuel and memory enforcement.  **DONE**
7. Host-mediated outbound HTTP (`lacho-fetch` + `lacho_host::fetch`).  **DONE**
8. Lazy mmap/page-fault snapshot restore (copy restore today).  **NOT STARTED**
9. Cluster / per-app object-store replicate + placement router.  **NOT STARTED**

---

## Phase 3 — The product slice (`push` → run)  ← **current focus**

### Done (local dev)
- **`lacho-control`** (Rust, axum, SQLite): explicitly seeded platform org/key
  + tenant org API keys, orgs, apps CRUD (org-scoped),
  deploy (`POST /v1/orgs/:org/apps/:app_id/deploy` → async job + poll), writes
  `manifest.json` + `artifact/app.wasm` under `lacho-durable/<app_id>/`.
  See [`control/README.md`](../control/README.md).
- **Explicit lifecycle:** `migrate` owns schema creation; host connections
  register themselves; `seed` creates only the platform org/key; the platform
  org creates apps through the API; normal control startup performs none of these.
- **Operator privilege:** top-level `control_access` maps independently to host
  `egress.allow_control`.
- **`apps/api`:** public GitHub webhooks (and future command/job routes); DB access is private addon-gw on control;
  control stays private. Short keys (`lacho_sk_…`) via `/v1/orgs/.../keys`.
- Per-app bytecode from manifest.
- Per-app `env.json` → `/v1/runtime/env` on cold wake.
- **Separate WASM addons:** `lacho-sqlite.wasm` runs beside the guest with its
  own memory/snapshot/durable files and no network hop. Guest↔addon uses a
  compact typed binary ABI. Fixed Wasmtime separation measured at 4.2 KB per
  warm addon instance (1,000-instance benchmark).
- **One app resource envelope:** addon fuel is debited from the guest request
  budget; guest + addon memories share one aggregate `runtime.memory` limiter.
  Diagnostic headers expose total and addon fuel. Pooling includes addon GC
  heaps/instance slots.
- **Subdomain routing (single box):** `lacho-edge` (Pingora in-process); control pushes
  `{app_id}.{public_base}` → host backend on app create/delete;
  Socket.IO sends a full snapshot whenever edge connects.
  Shared `app_id` slug rules in `lacho-control` / `lacho-host` (DNS label, globally unique;
  reserved names blocked for tenant orgs and allowed for the platform org).
  See [`edge/README.md`](../edge/README.md).

### Not done (MVP to strangers)
- GitHub App + webhook → same deploy pipeline (primary deploy path) — App install + installation tokens + webhook via lacho-api; tag/release triggers TBD.
- GitHub OAuth (replace provision-only signup path on dashboard).
- TLS + DNS on a public VPS (`https://<app>.lacho.dev`).
- Custom domains (separate from `app_id` slug) — implemented locally; public ACME dogfood TBD.
- Dogfood **lacho-api + dashboard as Lacho apps** (today: develop outside,
  create/deploy through the platform org API when ready).
- The **cost valve** as product policy: hard aggregate package
  fuel/memory/request/egress ceilings are enforced in host; rolling CPU,
  storage quotas, plan tiers, reservation/priority, and usage persistence are
  not done.
- **Exit criterion:** a stranger connects a repo, push to `main`, gets a live sandboxed URL with resource caps.

### Host execution scheduler and plan accounting

Different apps already execute across CPU cores (`spawn_blocking` on Tokio's
multithreaded runtime); one app is intentionally serialized. Before public
multi-tenant production:

1. **Execution admission:** gate active Wasmtime requests with a configurable
   semaphore derived from assigned cores; do not let the unbounded blocking
   pool become the scheduler.
2. **Multicore proof:** benchmark 1/2/4/8 cores with many apps and 0/1/3 addons;
   record throughput, p50/p99, worker count, CPU utilization, and saturation.
3. **Fairness:** maintain rolling per-app CPU credits, weighted by plan; queue
   or reject work when credits are exhausted.
4. **Wall time:** enable epoch interruption and apply deadlines to host calls,
   because fuel does not account for blocked I/O.
5. **Warm-map scaling:** profile checkout contention; shard by app id only when
   measurements show the current short global mutex is material.
6. **Hot-app concurrency:** retain one writer; introduce concurrent reads or
   stateless execution only through explicit guest/addon capability contracts.
7. **Usage ledger:** persist CPU, memory high-water, request bytes, egress,
   snapshot/storage, and warm time by `app_id`; control maps plans to host
   policy. Addons consume the package allowance rather than multiplying it.

**Exit criterion:** node throughput scales materially with assigned cores,
worker count remains bounded, a noisy app cannot starve peers, and measured
usage reconciles to the app package's plan.

### Alpha gaps (explicitly deferred)

Items we agreed to skip for single-box alpha but must not lose track of. These are
**not blockers** for local dogfooding; they gate production hardening and multi-host.

| Gap | Today | Target phase | Notes |
|---|---|---|---|
| Host `/v1/control/*` auth | Unauthenticated if host bind is reachable | Phase 3 hardening | OK for alpha when host listens on private network only |
| Edge + host health checks | No probes; routes stay until control deletes app | Phase 5 | Needed before automatic failover |
| Multi-host edge routing | One edge, one host backend | Phase 5 | Control enqueues `host → backend` to connected edges via orch; placement in control, not DNS |
| Edge→host transport | HTTP through edge to `:8080` | Phase 5 (optional) | Binary/mesh TCP discussed; deferred — HTTP path works for alpha |
| Custom domains | Working locally (`app_domains` + verify) | Phase 3 | Public ACME + real DNS for strangers |
| Control DB | SQLite | Phase 3 / 5 | Postgres (or managed SQL) before multi-tenant prod |
| Wall-clock request timeout | Fuel cap only; no epoch interrupt | Phase 1 carry-over | `wasmtime` epoch interruption planned, not wired |
| WASM execution admission | `spawn_blocking` without a core-sized app execution gate | Phase 3 hardening | Add configurable semaphore; benchmark core multiplier |
| Rolling CPU quota / fairness | Hard per-request aggregate fuel only | Phase 3 hardening | Per-app credits + weighted plan queue |
| App-package usage ledger | Response diagnostics only; no durable billing rollup | Phase 3 hardening | Aggregate guest + addons by `app_id` |
| Warm-map contention | One short global mutex | Phase 4/5, measurement-gated | Profile first; shard only if material |
| One hot app concurrency | Single-writer mutex | Deliberate default | Add read/stateless concurrency only with capability contracts |
| Deploy artifact caps (enforced) | Config exists; not fully tested | Phase 3 | See `test` “Not covered yet” |
| Egress self-targeting + app-to-app policy | URL host/literal-IP checks only; Lacho domains are not separately authorized | Phase 3 hardening | Resolve and pin validated IPs to stop DNS rebinding; block private, metadata, and this host’s IPs; deny Lacho app-to-app egress by default and allow only explicitly declared app targets |
| Concurrent deploy job queue | Serialized builds + isolated work dirs | **Done** | `POST .../deploy` → 202; poll org-scoped deploy |
| Perf regression gates in CI | Manual benchmarks only | Phase 4 / 5 | `bench` smoke exists; no automated thresholds |
| Dashboard | Exists (`apps/dashboard`); runs outside Lacho for now | Phase 3 / 5 | Deploy as a platform app — see [`GO_LIVE.md`](GO_LIVE.md) |

Also tracked elsewhere: [`README.md`](../README.md) status table,
[`control/README.md`](../control/README.md) limitations,
[`docs/ARCHITECTURE.md`](ARCHITECTURE.md) §10,
[`edge/README.md`](../edge/README.md), [`test/README.md`](../test/README.md).

---

## Phase 4 — Compiler & DX (Phase 0 verdict: **GO**)
- Build `lacho build` CLI: esbuild bundle + Javy compile + Wizer snapshot in one command.
- Ship Javy dynamic linking: shared JS runtime (~869 KB, COW across all apps) +
  per-app bytecode modules (1–16 KB each).
- Expand Node shim coverage incrementally: `stream`, `crypto`, `events`, `async_hooks`.
- Transparent npm shims for common native addons (`bcrypt` → `bcryptjs`, etc.).
- Per-app `env.json` secrets injected into `process.env` on cold wake. **DONE** (`/v1/runtime/env`).
- Add sqlite-vec to the SQLite addon (or ship a dedicated vector addon WASM)
  without changing the app-package accounting model.

**Exit criterion:** a vibecoder writes ordinary Express/Hono code and ships it via
GitHub push (or `lacho build` + deploy) without knowing WASM exists.

### If Phase 0 had failed (historical):
- Narrow to a Lacho SDK in a supported compile-to-WASM language (Rust, Go, AssemblyScript).
- Revisit JS pipeline when Javy/QuickJS ecosystem matures.

---

## Phase 5 — Harden for real traffic (deferred until paying users)

- Per-app durable sync to object storage (S3 prefix per `app_id`: checkpoint + wal tail).
- Placement router: `app_id` → primary host (consistent hash or lookup table).
- Failover: new primary downloads that app's prefix, cold wakes, becomes writer.
- Observability, billing, dashboard.
- Node scheduler: bounded execution workers, plan-weighted fairness, rolling
  quotas, epoch deadlines, and overload shedding.

---

## Current toolchain status / prerequisites

- **`lacho-host`** and **`lacho-control`**: native Rust target only (`cargo run`).
- **`runtime/rust` guest**: needs `rustup target add wasm32-wasip1` + WASI sysroot (see [`BUILD.md`](BUILD.md)).
- **`runtime/js`**: Node 20+ at build time; Javy 8.1.1 in `.toolchain/javy`; shared runtime via `npm run build:runtime`.
- **Pinned runtime:** `wasmtime` 27, pooling + COW + fuel enabled.
