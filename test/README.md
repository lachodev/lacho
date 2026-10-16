# test

End-to-end **correctness** tests for **lacho-host** + **lacho-control** + **`runtime/js`**
(real WASM, real SQLite, real deploy).

Express in the fixture path is just a sample Node app — the same pipeline applies to any Node bundle built with `runtime/js`.

**Perf / density does not live here.** Use [`bench/`](../bench/) (`density-real.mjs` + the load binary). This package only has a small smoke that the bench binary runs (`bench-smoke.test.mjs`).

## Run

```bash
cd test && npm test
```

Write or extend tests first (unit in `control`, integration in `integration/*.test.mjs`), confirm failure, then implement. `app_id` unit tests: `cd control && cargo test app_id`.

Requires built artifacts (tests build missing pieces automatically):

- `host/target/release/lacho-host`
- `control/target/release/lacho-control`
- `edge/target/release/lacho-edge`
- Static Web Server is auto-downloaded into `.toolchain/test-bin/` on first static-asset / edge test run
- `.toolchain/javy.wasm` + `runtime/js/dist/app-dyn.wasm`

Tests use `--test-concurrency=1` (host `:8080`, control `:3001`, edge health `:9090`, public `:8443`). Work dirs go under `test/.work/` (gitignored).

## Coverage

| Test | What it proves |
|------|----------------|
| `javy-express.test.mjs` | Node app on host: HTTP, CRUD, text/raw/multipart bodies |
| `javy-webcrypto.test.mjs` | Javy guest (not Node): `crypto.*`, `structuredClone`, latin1 `btoa` HMAC, Set-Cookie → Cookie verify |
| `javy-headers-oauth.test.mjs` | Javy guest: `new Headers` + `fetch` keeps `Authorization` when `Object.prototype.forEach` is a no-op (Nuxt/core-js / GitHub user-info) |
| `javy-boot-object-trap.test.mjs` | Boot `Object.getPrototypeOf(null)` or `throw null` is a JS 500 with `uncaught`, not wasm `unreachable` |
| `javy-hono.test.mjs` | [Hono](https://hono.dev/) on host: `/`, `/api/health`, JSON echo |
| `javy-fastify.test.mjs` | [Fastify](https://fastify.dev/) on host: `/`, `/api/health`, JSON echo |
| `javy-durability.test.mjs` | File-backed sqlite survives `kill -9` |
| `memory-snapshot.test.mjs` | Idle eviction saves `image/guest.snap`; cold wake restores memory |
| `idle-eviction.test.mjs` | Idle TTL evicts warm slot; data intact on cold wake |
| `warm-cold.test.mjs` | `x-lacho-warm` cold → hit → reload → cold |
| `multi-app-isolation.test.mjs` | Separate durable dirs + SQLite per `app_id` |
| `control-deploy.test.mjs` | Control API → build → host traffic |
| `control-edge-routing.test.mjs` | Control → edge routes, snapshot/push, public `:8443` path |
| `static-assets.test.mjs` | Control publishes `.br`/`.gz` sidecars; SWS serves them; edge preserves encoding; redeploy replaces old files |
| `control-domains.test.mjs` | Custom domains: pending/active, CNAME verify (DNS stub), exclusive active, edge route |
| `control-tls-domains.test.mjs` | Domain verify → per-host PEM → edge SNI HTTPS `:9443` |
| `control-auth.test.mjs` | 401/403/404 auth matrix |
| `control-api-keys.test.mjs` | Scoped key (`lacho_sk_…`) mint / list / revoke |
| `control-defaults.test.mjs` | platform key + `control_access` strip/derive |
| `lacho-api-plane.test.mjs` | Public lacho-api scoped-key proxy + webhook |
| `control-app-id.test.mjs` | DNS-safe app_id slug + global uniqueness |
| `control-state.test.mjs` | Addons are opt-in; sqlite/postgres attach via `/addons`; unknown kinds rejected |
| `control-postgres.test.mjs` | Postgres HTTP execute, private addon-gw `postgres://`, in-app `pg` Client/Pool |
| `addon-only-wake.test.mjs` | Pre-manifest sqlite/postgres job execute; guest HTTP 404 until deploy |
| `control-env.test.mjs` | Per-app env via API → host `env.json`; GET returns keys only |
| `control-deploy-failure.test.mjs` | Failed deploy recorded in DB |
| `policy-limits.test.mjs` | Request size policy → 413 |
| `egress-blocklist.test.mjs` | Host egress blocklist feeds |
| `bench-smoke.test.mjs` | `bench` spread/load smoke |
| `control-umami-next.test.mjs` | Unmodified Umami via control deploy; Chromium must paint a login/setup password field |
| `control-formbricks-next.test.mjs` | Unmodified Formbricks via control deploy; Chromium must paint signup/login |

**Unit tests** (shims, in-process): `cd runtime/js && npm test`

## Not covered yet

Host `/v1/control/*` auth, deploy artifact caps, host/edge health failover, full GitHub App deploy, perf regression gates.
ACME/HTTPS TLS for custom domains against a public CA (Pebble / Let’s Encrypt staging).
Dogfood of api/dashboard as live Lacho apps (metadata + privilege covered; full deploy loop TBD).
