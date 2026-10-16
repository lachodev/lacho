# Lacho — Density Benchmark (Step 3)

First empirical run of the unit economics. **This is the number that decides the business.**

> **Historical note:** Sections below record the Phase 1→2 benchmark progression
> (file-backed SQLite → snapshot reactor → durability v0 visit log → warm-instance +
> checkpoint). The **current production path** is warm-instance + per-app
> `checkpoint.bin` + `wal.log` + binary Javy IO; see [`STATE_MODEL.md`](STATE_MODEL.md)
> Run `cd runtime/js && npm test` for Express + body shim coverage.

## Sibling addon overhead (2026-08-01)

The addon boundary is now a compact typed binary ABI. The host copies opaque
packets; it does not parse JSON. Addon instructions run with the guest's
remaining request fuel and are debited from the same app-level fuel total.

Measured locally in release mode:

| Measurement | Result |
|---|---:|
| Empty sibling Store + Instance, 1,000 instances | **4.2 KB/app** (**4.2 MB total**) |
| Store portion | 2.4 KB/app |
| Instance + one-memory-slot portion | 1.8 KB/app |
| Binary request + reply encode/decode | **924 ns/call** |
| Previous JSON request + reply encode/decode | 1,672 ns/call |
| Codec speedup | **1.81×** |
| Binary request / reply packet | 67 B / 89 B |
| JSON request / reply packet | 70 B / 131 B |

The production SQLite A/B uses the same Hono guest with `addons: []` versus one
unused SQLite sibling. Across three 200-app order-reversed rounds, the median
increment was **335 KB/app** (**65.5 MB total**). That number is deliberately
not labeled separation overhead: it includes SQLite's live connection,
allocator, WASI, and page-cache state, which an embedded SQLite also needs.
The empty-module result isolates the Wasmtime separation machinery.

Commands:

```bash
cd bench
cargo run --release --bin addon-instance-overhead -- 1000
cargo run --release --bin addon-codec-overhead -- 100000
node addon-overhead.mjs --apps 200 --rounds 3 --skip-build
```

## Real framework density (laptop)

**Home: [`bench/`](../bench/)** — not `test`.  
`test` only smokes that the load binary runs; density/perf lives with the bench.

The Phase 1–2 numbers **below** used a **shared** Rust/Javy module. For honest
multi-tenant numbers with **real framework apps** (Express + in-process SQLite,
Hono, Fastify, Koa, Nuxt, …), use:

```bash
cd bench
# lighter mix (good default on a laptop)
node density-real.mjs --apps 48 --frameworks express,hono,fastify,koa

# express-only (every app has SQLite todos)
node density-real.mjs --apps 100 --frameworks express

# include heavier frameworks (build fixtures first if needed)
cd ../runtime/js
node test/try-build.mjs nuxt-coverage
cd ../../bench
node density-real.mjs --apps 36 --frameworks express,nuxt,hono
```

What it does:

1. Ensures each selected fixture’s `app-dyn.wasm` (via `test` harness helpers — import only).
2. Starts `lacho-host` (Javy mode).
3. Deploys `fx-0 … fx-(N-1)` cycling frameworks through `POST /v1/control/deploy/:id`
   (distinct artifacts — not one shared module).
4. Touches each app once (Express also seeds a todo via SQLite).
5. Reports **boot / warm / idle RSS** and durable **disk / app**.
6. Runs `bench load` with `--prefix fx` and a matching `--path-cycle`.

Binary flags for the same mix manually: `--prefix`, `--path-cycle`
(see [`bench/README.md`](../bench/README.md)).

### Results — 2026-07-28 (laptop, real frameworks)

#### Run A — express, hono, fastify, koa (48 apps)

| | |
|---|---|
| **Mix** | 48 apps cycling `express,hono,fastify,koa` (distinct WASM each) |
| **Load** | 2000 req, concurrency 8, hot-frac 0.1 / hot-prob 0.8 |

| Stage | Host RSS |
|---|---:|
| Boot | 166.8 MB |
| After deploy (cold) | 181.1 MB |
| After touch (warm) | 378.3 MB |
| After idle eviction | 181.8 MB |
| After load | 518.9 MB |

| Metric | Value |
|---|---:|
| Idle RSS delta (boot→idle) | **+15.0 MB** ≈ **312 KB/app** |
| Warm RSS delta (boot→warm) | **+211.5 MB** ≈ **4.4 MB/warm app** |
| Durable disk | **122 MB** ≈ **2.5 MB/app** |
| Throughput | **119 req/s** |
| Server wake p50 / p90 / p99 | **56 / 119 / 276 ms** |
| Errors | 0 |

#### Run B — + Nuxt (48 apps, five-way cycle)

| | |
|---|---|
| **Mix** | 48 apps cycling `express,hono,fastify,koa,nuxt` (~10 of each) |
| **Nuxt artifact** | `app-dyn.wasm` ≈ **6.0 MB** (bundle.js ≈ 2.0 MB) |
| **Load** | same as Run A |

| Stage | Host RSS |
|---|---:|
| Boot | 166.1 MB |
| After deploy (cold) | 197.8 MB |
| After touch (warm) | 441.5 MB |
| After idle eviction | 198.4 MB |
| After load | 600.7 MB |

| Metric | Value |
|---|---:|
| Idle RSS delta (boot→idle) | **+32.4 MB** ≈ **690 KB/app** |
| Warm RSS delta (boot→warm) | **+275.4 MB** ≈ **5.7 MB/warm app** |
| Durable disk | **153 MB** ≈ **3.2 MB/app** |
| Throughput | **119 req/s** |
| Server wake p50 / p90 / p99 | **53 / 138 / 206 ms** |
| Errors | 0 |

**Run A → B (adding Nuxt to the mix)**

| | Run A | Run B | Δ |
|---|---:|---:|---:|
| Idle KB/app | 312 | 690 | **~2.2×** |
| Warm MB/app | 4.4 | 5.7 | **+30%** |
| Disk MB/app | 2.5 | 3.2 | **+28%** |
| After-load RSS | 519 | 601 | **+82 MB** |
| req/s | 119 | 119 | flat (this load shape) |

**Takeaways**

- Idle is still cheap vs warm, but **not** the old shared-module ~3.4 KB/app story: real distinct artifacts land nearer **~0.3–0.7 MB RSS/app** idle and **~2.5–3.2 MB disk/app** (mix-dependent).
- Warm working set (~4–6 MB/app after touch; higher under load) is the RAM binder — not total signup count.
- **Nuxt (~6 MB wasm) moves the needle on idle RSS and disk** more than on this load’s throughput/p50 (hot set is still mostly light frameworks + skewed traffic).
- Latency is **Javy framework reality** (tens–hundreds of ms), not the Rust snapshot sub-ms path. Compare to historical shared-module numbers below carefully.
- Extrapolation (order-of-magnitude, Run B mix): at ~3.2 MB disk/app → ~**300k idle / 1 TB disk**; at ~6 MB warm → ~**150–170k warm / 1 TB RAM** before OS/headroom. Heavier all-Nuxt fleets would be worse.

## Setup

- **Machine:** Apple M1 Max, 32 GB RAM, 10 cores (macOS). *(Note: a laptop, not the
  target Linux bare-metal box — Linux COW/`madvise` behavior should be at least as good.)*
- **Build:** Rust 1.96 release, `wasmtime` 27, pooling allocator + COW.
- **Guest:** one shared `lacho-rust.wasm` (~970 KB) — request handler + in-process SQLite.
- **Per request:** wake instance from pool → open *file-backed* SQLite in the app's
  granted `/data` dir → `INSERT` a visit → `SELECT` → render HTML → drop instance.
- **Caps enforced the whole time:** per-request fuel budget, 32 MiB memory cap,
  filesystem scoped to one dir, **network denied**.
- **Load tool:** `bench` (raw HTTP/1.1, one connection per request — conservative).

## Results

## Warm-Instance + Checkpoint Prototype (state model proof)

We replaced the replay-from-seed request path with a warm-instance manager:

- One live instance per app while active (single-writer via per-app lock).
- Idle eviction by TTL/LRU (warm set bounded in RAM).
- On eviction, host checkpoints app state from guest `:memory:` SQLite using
  SQLite serialize bytes (`lacho_serialize`) and drops the instance.
- On cold wake, host instantiates from the shared Wizer snapshot and restores
  that app's checkpoint (`lacho_restore`) before serving.

Test run on the same M1 Max box (`LACHO_IDLE_TTL_MS=3000`, warm cap 128):

### Warm-hit latency (same app, kept warm)

| Metric | Value |
|---|---:|
| first hit (cold) wake | 1,204 us |
| warm wake p50 | **261 us** |
| warm wake p90 | 269 us |
| warm wake p99 | 290 us |
| warm wake max | 375 us |

### Cold wake vs app age (after forced TTL eviction)

Method per age bucket:
1) Send N requests to one app (build app history),
2) sleep past TTL (8s > 3s),
3) send one request and record `x-lacho-wake-micros`.

| Prior requests on app | Cold wake samples (us) | p50 (us) |
|---:|---:|---:|
| 1 | 1,036 / 1,013 | **1,024** |
| 100 | 2,145 / 925 | **1,535** |
| 1,000 | 1,476 / 2,042 | **1,759** |
| 5,000 | 2,025 / 2,338 | **2,181** |

Interpretation:

- The old replay-from-seed failure mode (4 ms → 45 ms growth by history size)
  is gone.
- Cold wake remains in low single-digit milliseconds with no history-proportional
  replay loop.
- Warm hits stay near the snapshot fast path (~0.26 ms p50 server wake).

## Snapshot Reactor Update (Wizer + `:memory:` SQLite)

We then removed SQLite open/seed from the request path:

- `lacho-rust` now exports a reactor ABI (`lacho_alloc`, `lacho_handle`,
  `lacho_response_ptr`, `lacho_response_len`).
- `wizer.initialize` opens and seeds a stock `rusqlite::Connection::open_in_memory()`
  at build time.
- Wizer writes a preinitialized `.wasm` snapshot. Each request instantiates from
  that image and calls `lacho_handle()` against an already-open DB.
- Persistence is intentionally deferred: every fresh instance starts from the
  snapshot seed state; writes mutate private COW pages for that one invocation.

### Snapshot results

| Test | Concurrency | Throughput | Server wake p50 | p99 | Notes |
|---|---:|---:|---:|---:|---|
| Single-stream | 1 | **1,920 req/s** | **256 us** | **346 us** | full request, HTML from SQL |
| Warm-ish service | 8 | **13,453 req/s** | **276 us** | **418 us** | sub-ms p99 achieved |
| 10k spread | 256 | **19,133 req/s** | **266 us** | 3.0 ms | client p99 shows queueing |
| Saturated, skewed | 200 | **18,266 req/s** | **266 us** | 2.5 ms | 100k requests, 0 errors |

Snapshot idle RSS:

| State | Host RSS |
|---|---:|
| Booted, snapshot reactor | **111.1 MB** |
| After 10,000 app IDs | **118.2 MB** |
| After 100k saturated load | **120.3 MB** |

**Interpretation:** lacho-connect worked. Removing file-backed SQLite open from the
request path dropped server-side request time from ~1.5 ms p50 to ~0.26 ms p50 and
raised throughput from ~1.8k req/s to ~13–19k req/s on the M1 Max. Dormant app RAM
remains effectively flat because instances are still dropped after each request.

## Durability v0 Restart Test

After the snapshot reactor, we added a narrow host-owned log for the demo app's
`visit` write:

- `host/lacho-durable/<app_id>/visits.log`
- append one visit event before response
- `sync_data()` the log file
- pass the durable visit count to the fresh snapshot instance
- guest replays that count into `:memory:` SQLite before rendering

Restart test:

| Step | Rendered visit count | Durable log lines |
|---|---:|---:|
| Hit 1 | 1 | 1 |
| Hit 2 | 2 | 2 |
| Hit 3 | 3 | 3 |
| Restart host | — | 3 |
| First hit after restart | **4** | **4** |

This proves snapshot + append-only log + replay can survive host process death.
It was the **motivating prototype** for the state-model decision (Phase 2a).

**Current path (Phase 2b):** generic SQL durability via `lacho-sql` plugin capture
→ per-app `wal.log` + `checkpoint.bin` + bounded tail replay. See
[`STATE_MODEL.md`](STATE_MODEL.md) and [`ARCHITECTURE.md`](ARCHITECTURE.md) §5.3.

## Durability Mode Comparison (strict vs fast)

Historical numbers from the old host-owned WAL (fsync before response vs later).
That path is gone; durability is SQLite’s on-disk files.

Measured on identical clean runs:

| Test | Mode | Throughput | Server wake p50 | p99 |
|---|---|---:|---:|---:|
| 5k req, c=1, apps=50 | strict | 106 req/s | 8957 us | 13661 us |
| 5k req, c=1, apps=50 | fast | **176 req/s** | **4881 us** | **10953 us** |
| 20k req, c=8, apps=200 | strict | 331 req/s | 23418 us | 40066 us |
| 20k req, c=8, apps=200 | fast | **810 req/s** | **9090 us** | **19112 us** |

Interpretation:

- Moving fsync off the request path helps immediately (about 1.7x at c=1 and
  ~2.4x at c=8 in these runs).
- We are still replaying an ever-growing logical visit log on each request in
  durability v0, so latencies are still much higher than the pure snapshot
  (no-durability) path.
- Next milestone remains the same: generic SQLite change capture + checkpointing
  to bound replay cost.

### Idle density — the headline metric

| State | Host RSS | Notes |
|---|---|---|
| Just booted, 0 apps | **107.8 MB** | fixed cost: engine + 10k-slot pool reservation + module |
| After creating **10,000** distinct apps | **141.5 MB** | +33.7 MB for 10k apps once dormant |
| Idle after 50k-request load | 138.4 MB | returns to ~flat — instances dropped |

- **~3.4 KB resident RAM per dormant app.** Dormant apps are essentially free in RAM.
- **~15.6 KB on disk per app** (156 MB for 10,003 app DBs).
- **Implication:** dormant capacity is bounded by *disk*, not RAM. On a 1 TB box that's
  on the order of **~1,000,000 dormant apps**; RAM for them is negligible.

### Active capacity & latency

| Test | Concurrency | Throughput | Server wake p50 | p99 | Peak RSS |
|---|---|---|---|---|---|
| Uncontended | 1 | 514 req/s | **1.5 ms** | 2.8 ms | — |
| Warm (≈cores) | 8 | 1,773 req/s | 4.0 ms | 7.9 ms | — |
| Saturated, skewed | 200 | 1,922 req/s | 53 ms* | 336 ms* | **183 MB** |
| Cold create (spread) | 256 | 1,222 req/s | 187 ms* | 507 ms* | — |

\* High-concurrency latency is **CPU queueing**, not wake cost: 200 in-flight wasm
executions oversubscribe a 10-core laptop. True per-request service time is the
uncontended **~1.5 ms** figure; the box saturates at **~1,900 req/s** of full
cold-open requests regardless of added concurrency.

- **~0.2 MB additional RSS per concurrent active request** ((183−141 MB)/200). Even
  1,000 simultaneously-active instances would add only ~200 MB.

## Interpretation (cost-to-serve)

On a single 10-core machine, conservatively:
- Hold **hundreds of thousands of dormant apps** (disk-bound), at ~0 RAM each.
- Serve **a few hundred concurrently active** apps within a few hundred MB.
- Sustain **~1,900 full DB-backed requests/sec** (worst case: cold file open every hit).

This directly supports the business thesis: **cost-to-serve a dormant app ≈ $0** — the
binding constraint is the small *active* working set, not the total app count.

## Honest caveats (what these numbers do NOT yet prove)

1. **Shared code module.** All apps run the *same* `lacho-rust.wasm`, so COW code-sharing
   is best-case. Distinct *data* per app (the real per-app cost) **is** captured via
   per-app SQLite files. Distinct *code* per app would reduce code-page sharing (but code
   is a small, amortizable fraction).
2. **Cold-open-per-request is worst case (Step 3 baseline).** That benchmark opened
   SQLite on every hit; warm-instance + checkpoint model fixes this for active apps.
   Javy warm path today: ~1.8 ms p50; reactor warm ~0.26 ms p50.
3. **Durability is single-node.** Per-app checkpoint + WAL on local NVMe; S3 replicate
   and placement router are Phase 5 (not started).
4. **Laptop, macOS.** The target is Linux bare metal; numbers will differ (likely better
   density, different I/O profile).
5. **Throughput is active-bound.** ~1,900 req/s (Step 3 file-open baseline) is an
   *active* ceiling on that hardware; it does not shrink the idle-density win, which
   is the actual moat.

## Reproduce

```bash
# terminal 1
cd host && ulimit -n 30000 && cargo run --release

# terminal 2
cd bench
cargo run --release -- spread --apps 10000 --concurrency 256          # create 10k apps
cargo run --release -- load   --apps 10000 --requests 50000 --concurrency 200   # saturate
cargo run --release -- load   --apps 200   --requests 20000 --concurrency 8     # warm latency
cargo run --release -- load   --apps 50    --requests 5000  --concurrency 1     # uncontended
# sample host RSS:  ps -o rss= -p <host_pid>
```
