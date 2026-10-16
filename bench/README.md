# bench

Load generator and **density / perf tooling** for `lacho-host`.

| Piece | Role |
|---|---|
| `bench` (Rust) | Raw HTTP/1.1 spread + load (`Connection: close`) |
| `density-real.mjs` | Real framework density: build → deploy → RSS → load |
| `addon-overhead.mjs` | Same-artifact A/B: fixed RSS tax of one sibling addon |

**Not** integration tests — those stay in [`test/`](../test/). This crate may
reuse `test/harness` helpers; scripts that measure density/perf still live **here**.

## Phases (`bench` binary)

| Phase | Purpose |
|---|---|
| `spread` | Hit every app id once (create / cold-wake N apps) |
| `load` | Skewed hot/cold traffic; report client + `x-lacho-wake-micros` percentiles |

## Build

```bash
cd bench && cargo build --release
```

## Load gen examples

```bash
# Classic single-module / bootstrap path
./target/release/bench spread --apps 1000 --concurrency 64
./target/release/bench load --apps 1000 --requests 20000 --concurrency 64 --path /todos

# Multi-framework density (app ids fx-0, fx-1, … with cycling paths)
./target/release/bench load \
  --apps 48 --requests 2000 --concurrency 8 \
  --prefix fx \
  --path-cycle /todos,/api/health,/api/health,/api/health
```

Flags: `--base`, `--apps`, `--requests`, `--concurrency`, `--hot-frac`, `--hot-prob`,
`--path`, `--prefix`, `--path-cycle`.

## Real framework density (laptop)

```bash
cd bench
node density-real.mjs --apps 48 --frameworks express,hono,fastify,koa
node density-real.mjs --help
```

Full write-up: [`docs/BENCHMARKS.md`](../docs/BENCHMARKS.md).

## Sibling addon overhead

```bash
cd bench
# Isolate Store + Instance + empty linear-memory machinery from addon workload:
cargo run --release --bin addon-instance-overhead -- 1000

# Compare compact binary ABI encode/decode with the removed JSON wire:
cargo run --release --bin addon-codec-overhead -- 100000

# Measure production SQLite sibling RSS against the same guest with no addon:
node addon-overhead.mjs --apps 1000 --rounds 2
```

Both sides use the same Hono artifact and host binary. The addon module is
loaded by the host in both cases; only per-app policy changes (`addons: []` vs
`addons: [{kind:"sqlite"}]`). The route does not call SQLite, isolating the
fixed instance/heap cost from database data and query work. Each round reverses
run order and reports the median RSS delta in KB per warm app.

`addon-instance-overhead` uses an empty one-memory module. It separately reports
Store and Instance RSS, excluding SQLite connection/page-cache memory that the
embedded design would also require.
