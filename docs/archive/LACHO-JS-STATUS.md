> **Archived.** Superseded by [`runtime/js/README.md`](../../runtime/js/README.md) and [`test/fixtures/README.md`](../../runtime/js/test/fixtures/README.md).

# lacho-js — current status (handoff)

**Last updated:** 2026-07-26  
**Audience:** engineers / agents continuing Lacho work  
**Scope:** `runtime/js`, framework fixtures, deploy pipeline, Javy runtime

---

## Executive summary

| Track | Status |
|-------|--------|
| **Express on lacho-host (Javy WASM)** | ✅ Works end-to-end |
| **Hono on lacho-host (Javy WASM)** | ✅ Works end-to-end (`javy-hono.test.mjs`) |
| **Fastify on lacho-host (Javy WASM)** | ✅ Works end-to-end (`javy-fastify.test.mjs`) |
| **Nuxt on lacho-host (Javy WASM)** | ✅ Works end-to-end (`javy-nuxt.test.mjs`) |
| **Astro on lacho-host (Javy WASM)** | ✅ Works end-to-end (`javy-astro.test.mjs`) |
| **Koa on lacho-host (Javy WASM)** | ✅ Works end-to-end (`javy-koa.test.mjs`) |
| **SvelteKit on lacho-host (Javy WASM)** | ✅ Works end-to-end (`javy-sveltekit.test.mjs`) |
| **NestJS on lacho-host (Javy WASM)** | ✅ Works end-to-end (`javy-nestjs.test.mjs`) |
| **Remix on lacho-host (Javy WASM)** | ✅ Works end-to-end (`javy-remix.test.mjs`) |
| **lacho-js unit tests** | ✅ 59 tests pass (`npm test`) |
| **lacho-control deploy pipeline** | ✅ install → framework build → `build.mjs` (lockfile PM detect) |
| **Node upstream compat (`test/parallel`)** | 🟡 ~110 pass / ~240 fail / 400 ran (not +100 target) |
| **Next.js** | ❌ **Not working yet** — removed from lacho-js (QuickJS compile limits + idle-hot mismatch) |
| **GitHub deploy source** | ✅ App git binding + clone + path-aware webhook (`006_git_source`) |

**Bottom line:** The production path is proven for **Express, Hono, Fastify, Nuxt, Astro, Koa, SvelteKit, NestJS, and Remix** on lacho-host. **Next.js support is not working yet** (tried and failed — leave last). Extend **shims + build/runtime** only; no in-app adapters.

---

## Product rules (do not violate)

1. **Shims only** — Node built-ins and npm packages are replaced/implemented under `runtime/js/shims/`. No framework-specific Lacho packages (`lacho/next`, OpenNext, etc.).
2. **No user-facing `lacho/cache`** — platform cache is internal (`platform-cache.js`, fs `/.next/cache`, fetch cache options).
3. **Deploy assets** — read-only VFS at deploy (`public/`, `.next/`, `.output/public`); writable `/tmp` and platform cache paths only.
4. **Do not change fixture apps to “make Lacho work”** — e.g. switching Nuxt Nitro preset or adding Lacho bootstrap entries. Fixtures must stay representative; fixes belong in shims/build/host.
5. **Honest compat** — removed `test/node-compat/native/` re-exports that faked ~499/500 passes. Preload routes **only** to `shims/*` (`cjs-preload.cjs`).

---

## Toolchain versions

| Component | Version |
|-----------|---------|
| **Node.js** | 24 (`.nvmrc`; dev on v24.17.0) |
| **esbuild** | ^0.25.0 |
| **Javy** | v8.1.1 (`.toolchain/javy`) |
| **Nuxt fixture** | Nuxt **4.4.8**, Vue **3.5.38**, Nitro **2.13.4**, Vite **7.3.5** |
| **Express fixture** | express **^4.22.2** |
| **Hono fixture** | hono **^4.11.4**, `@hono/node-server` **^1.19.9** |
| **Fastify fixture** | fastify **^5.7.4** |
| **Astro fixture** | astro **^5.12**, `@astrojs/node` **^9.4** |
| **Koa fixture** | koa **^2.16**, koa-router **^13**, koa-bodyparser **^4.4** |
| **SvelteKit fixture** | `@sveltejs/kit` **^2.22**, `@sveltejs/adapter-node` **^5.2**, svelte **^5.34** |
| **NestJS fixture** | `@nestjs/common|core|platform-express` **^11**, reflect-metadata, rxjs |
| **Remix fixture** | Remix **^2.16** + `@remix-run/express` + Vite **^6** |

---

## What works today

### Express → WASM → lacho-host

- Fixture: `test/fixtures/express-app/`
- Build: `node build.mjs --dynamic --app-dir=test/fixtures/express-app`
- Output: ~**1.2 MB** `bundle.js` → ~**2.5 MB** `app-dyn.wasm`
- Integration: `test/integration/javy-express.test.mjs` (CRUD, bodies, multipart)
- HTTP model: app calls `listen()` → `shims/http.cjs` sets `globalThis.__lacho_http_handler` → host calls `__lacho_dispatch()` per request

### Hono → WASM → lacho-host

- Fixture: `test/fixtures/hono-app/` ([Hono](https://hono.dev/) + `@hono/node-server`)
- Build: `npm run build:fixture:hono` or `node build.mjs --dynamic --app-dir=test/fixtures/hono-app --work-dir=dist/hono-app`
- Output: ~**208 KB** `bundle.js` → ~**585 KB** `app-dyn.wasm` (typical; varies with deps)
- Integration: `test/integration/javy-hono.test.mjs` (`/`, `/api/health`, JSON echo)
- HTTP model: same as Express — `serve({ fetch: app.fetch })` wires `getRequestListener` into lacho’s HTTP shim
- Shim notes: `@hono/node-server` needs `http2` stub, `createServer(opts, listener)`, global `URL`, `IncomingMessage.rawBody`, and `Request` stream body reads

### Fastify → WASM → lacho-host

- Fixture: `test/fixtures/fastify-app/` ([Fastify](https://fastify.dev/))
- Build: `npm run build:fixture:fastify` or `node build.mjs --dynamic --app-dir=test/fixtures/fastify-app --work-dir=dist/fastify-app`
- Output: ~**1.6 MB** `bundle.js` → ~**4.4 MB** `app-dyn.wasm` (typical; includes ajv + fast-json-stringify)
- Integration: `test/integration/javy-fastify.test.mjs` (`/`, `/api/health`, JSON echo)
- HTTP model: `fastify.listen()` → `http.createServer(options, handler)` (same 2-arg shim path as Hono)
- Shim notes: bundle guard must **not** stub `ajv/` (Fastify schema validation); `assert.cjs` callable export; `Server.setTimeout()` no-op; `Readable.setEncoding()` for JSON body parser

### Nuxt → WASM → lacho-host

- Fixture: `test/fixtures/nuxt-coverage/` (Nuxt 4 + Nitro stock `node-server`)
- Build: `npm run test:try-build:nuxt` or `node test/try-build.mjs nuxt-coverage`
- Output: ~**2.0 MB** `bundle.js` → ~**6.0 MB** `app-dyn.wasm` (typical)
- Integration: `test/integration/javy-nuxt.test.mjs` — `/api/health`, JSON echo, JWT sign, bcrypt hash/compare, SQLite FK flow
- Also covered by edge routing smoke in `test/integration/control-edge-routing.test.mjs` (Nuxt deploy + `/api/health`)
- HTTP model: Nitro node-server entry (`.output/server/index.mjs`) → async handler wiring in `shims/http.cjs` → host `__lacho_dispatch()`
- Host note: `EgressGate::new` runs via `tokio::task::spawn_blocking` so blocking reqwest setup is safe on the async runtime

### Astro → WASM → lacho-host

- Fixture: `test/fixtures/astro-coverage/` (Astro 5 + `@astrojs/node` **middleware** mode)
- Build: `npm run test:try-build:astro` or `node test/try-build.mjs astro-coverage`
- Output: ~**1.2 MB** `bundle.js` → ~**3.1 MB** `app-dyn.wasm` (typical)
- Integration: `test/integration/javy-astro.test.mjs` — SSR `/`, `/api/health`, JSON echo
- HTTP model: exported `handler` from `dist/server/entry.mjs` → autowire in `patch-warm-cache.mjs`
- Runtime notes: stub `es-module-lexer`; patch Astro `resolveClientDir` (bundled `import.meta.url` loop); `fs.stat` callback API for `send`; `http2.Http2ServerResponse` for `NodeApp.writeResponse`; `ASTRO_NODE_AUTOSTART=disabled`

### Koa → WASM → lacho-host

- Fixture: `test/fixtures/koa-app/` (Koa 2 + koa-router + bodyparser)
- Build: `npm run test:try-build:koa` or `node test/try-build.mjs koa-app`
- Output: ~**1.3 MB** `bundle.js` → ~**2.7 MB** `app-dyn.wasm`
- Integration: `test/integration/javy-koa.test.mjs` — `/`, `/api/health`, echo GET/POST
- HTTP model: `app.listen()` → http shim `__lacho_http_handler`

### SvelteKit → WASM → lacho-host

- Fixture: `test/fixtures/sveltekit-coverage/` (SvelteKit 2 + `@sveltejs/adapter-node`)
- Build: `npm run test:try-build:sveltekit` or `node test/try-build.mjs sveltekit-coverage`
- Output: ~**0.5 MB** `bundle.js` → ~**1.4 MB** `app-dyn.wasm`
- Integration: `test/integration/javy-sveltekit.test.mjs` — SSR `/`, `/api/health`, echo GET/POST
- Entry: `build/handler.js` (exported handler, not listen-at-import)
- Runtime notes: generic deferred-module top-level `await` rewrite (see `patchDeferredModuleAwait`) for CJS adapter-node entries; Web Crypto `getRandomValues` + `btoa` for CSP nonces

### NestJS → WASM → lacho-host

- Fixture: `test/fixtures/nestjs-app/` (Nest 11 + Express adapter)
- Build: `npm run test:try-build:nestjs` or `node test/try-build.mjs nestjs-app`
- Output: ~**2.4 MB** `bundle.js` → ~**5.9 MB** `app-dyn.wasm`
- Integration: `test/integration/javy-nestjs.test.mjs` — `/`, `/api/health`, echo GET/POST
- HTTP model: async `NestFactory.create` → `app.listen()` (boot drain waits for handler)
- Bundle notes: stub optional Nest peers (`class-validator`, websockets, microservices)

### Remix → WASM → lacho-host

- Fixture: `test/fixtures/remix-coverage/` (Remix 2 Vite + `@remix-run/express`)
- Build: `npm run test:try-build:remix` or `node test/try-build.mjs remix-coverage`
- Output: ~**3.3 MB** `bundle.js` → ~**8.7 MB** `app-dyn.wasm`
- Integration: `test/integration/javy-remix.test.mjs` — SSR `/`, `/api/health`, echo GET/POST
- Entry: root `index.js` Express `listen()` wrapping `build/server`
- SSR: fixture `app/entry.server.tsx` uses `renderToString` (pipeable streaming still needs more stream work)
- Runtime notes: `Request.signal`; `URLSearchParams.getAll` + search sync; `TextEncoder.encodeInto`; Duplex/`PassThrough.write`; delayed `setTimeout` must not fire immediately

### lacho-js tests (`npm test`)

Covers: shim smoke, body-prime, http, multer, lacho-io, durability routes, fetch shim, express integration, vfs+platform cache, resolve-entry.

### Deploy pipeline (`lacho-control`)

Before `build.mjs`:

1. Lockfile-based package manager (npm/pnpm/yarn/bun)
2. `npm run build` (or equivalent) in app dir
3. WASM compile via lacho-js

Config: `control/config/lacho-control.toml` `[build]` — `skip_install`, `skip_build`, optional `package_manager`.

Local path deploy: `POST /v1/apps/:app_id/deploy` `{ "path": "/local/path" }`.

### Read-only VFS + platform cache

- `lib/pack-vfs.mjs` — packs `public/`, `.next/`, `.output/public` into deploy manifest (for SPAs, omits large/structural assets like `.js` and `.css` to keep WASM payload small and strictly offload them to the CDN).
- `shims/vfs.js`, `shims/fs.js` — bundled paths EROFS; `/.next/cache` → platform store
- `shims/fetch.js` — `cache: force-cache|no-store`, `next.revalidate` options

---

## Framework fixtures

Location: `runtime/js/test/fixtures/`  
Docs: `test/fixtures/README.md`

| Fixture | Purpose | Framework build | WASM entry (default) |
|---------|---------|-----------------|----------------------|
| `express-app` | E2E baseline | n/a | `index.js` |
| `hono-app` | E2E baseline (Web Standards router) | n/a | `index.js` |
| `fastify-app` | E2E baseline (Node HTTP router) | n/a | `index.js` |
| `assets-app` | VFS pack smoke | n/a | `index.js` |
| `nuxt-coverage` | Broad Nitro/pages/API coverage (~14 routes) | ✅ | `.output/server/index.mjs` |
| `astro-coverage` | Astro SSR + API routes (`@astrojs/node` middleware) | ✅ | `dist/server/entry.mjs` |
| `koa-app` | Koa HTTP router baseline | ✅ | `index.js` |
| `sveltekit-coverage` | SvelteKit SSR + API (`adapter-node` handler) | ✅ | `build/handler.js` |
| `nestjs-app` | NestJS Express adapter | ✅ | `dist/main.js` |
| `remix-coverage` | Remix Vite + Express | ✅ | `index.js` |

**Harness:** `test/try-build.mjs` — install → framework build → `build.mjs --dynamic`  
Scripts: `npm run test:try-build`, `npm run test:try-build:hono`, `npm run test:try-build:fastify`, `npm run test:try-build:nuxt`, `npm run test:try-build:astro`, `npm run test:try-build:koa`, `npm run test:try-build:sveltekit`

Fixtures include source + lockfiles; `node_modules/`, `.next/`, `.output/`, `.nuxt/` are gitignored.

---

## Framework WASM status (detail)

### Next.js

**Removed.** Prior `next-coverage` work (standalone lazy VFS, webpack transpile, runtime guards) was deleted. Next standalone does not fit QuickJS compile limits or the idle-hot checkpoint model.

### Nuxt — `nuxt-coverage` (stock **`node-server`** preset)

| Step | Result | Notes |
|------|--------|-------|
| `nuxt build` | ✅ | Default Nitro `node-server`; Nitro output ~1.76 MB on disk |
| esbuild bundle | ✅ | ~**2.0 MB** `bundle.js` (after general build fixes below) |
| Javy compile | ✅ | ~**6.0 MB** `app-dyn.wasm` |
| lacho-host request | ✅ | End-to-end via `javy-nuxt.test.mjs` |

**Fixes that made this green (keep):**

- **Guest traps:** Nuxt Nitro (h3) exports async handlers — `http.cjs` awaits return values, auto-wires exported handlers when `listen()` is absent, and implements `ServerResponse` APIs such as `writableEnded`.
- **Node built-ins:** `async_hooks`, `worker_threads`, `perf_hooks`, `diagnostics_channel`, plus extended `fs`/`buffer`/`crypto` coverage used by JWT/bcrypt routes.
- **EgressGate:** Construct `reqwest::blocking::Client` inside `tokio::task::spawn_blocking` (no longer panics on the async runtime).

---

## Node compat (`test/node-compat`)

- Upstream `test/parallel/*.js` downloaded to `test/node-compat/vendor/node/`
- Run: `npm run test:node-compat` (optional `--limit=400`)
- Score (last known): **~110 pass / ~240 fail / 400 ran** — target was +100 tests; stalled
- High-failure buckets: **fs**, **assert**, **buffer**
- High-ROI fix already landed: `vendor/common/index.js` `expectsError()` was no-op; fixing unlocked many `assert.throws` tests
- `run-javy.mjs` — scaffold to run single parallel tests in Javy; not fully wired for CI

**Removed mistake:** `test/node-compat/native/` re-exporting host Node modules — deleted.

---

## Build pipeline implementation (`build.mjs`)

Key files:

| File | Role |
|------|------|
| `build.mjs` | esbuild + Javy; `--app-dir`, `--dynamic`, `--skip-assets`, `--entry=` |
| `lib/resolve-entry.mjs` | Entry candidates: `index.js`, `.output/server/index.mjs`, … |
| `lib/pack-vfs.mjs` | Asset manifest + `emitVfsBootstrap()` |
| `lib/esbuild-bundle-guard.mjs` | Stub optional deps; skip `.map` / `LICENSE` as JS |
| `patch-warm-cache.mjs` | Javy warm instance: module cache + once-guard around bundle init |

### Recent general-purpose build fixes (keep)

1. **Subpath aliases:** `fs/promises`, `stream/web`, `util/types` → dedicated shim files + `build.mjs` aliases
2. **`https` shim:** `shims/https.cjs` (Nitro imports `node:https`)
3. **esbuild `format: "cjs"`** — Javy/QuickJS does not support top-level `export` (was breaking Nuxt bundle end)
4. **esbuild `target: es2020`** — `import.meta` (warning reduction)
5. **`esbuild-bundle-guard`** — stubs webpack/react-server-dom/critters/etc.; `onLoad` for `.map` and `LICENSE`
6. **`patch-warm-cache`** — regex-based `__esm` / `__esm2` patching; once-guard with optional boot `try/catch` (does not catch WASM unreachable traps)
7. **VFS bootstrap** — `hydrateBundledAssets(JSON.parse(...))` instead of inline object literal (reduces QuickJS parse pressure)

### Entry resolution order

```text
index.js | index.mjs | … | .output/server/index.mjs
```

Explicit override: `node build.mjs --entry=path/to/file`

---

## lacho-control project build

| File | Role |
|------|------|
| `control/src/project_build.rs` | PM install + `build` script before WASM |
| `control/src/deploy.rs` | Orchestrates deploy |
| `control/src/source/filesystem.rs` | Accepts dir with `package.json` or `index.js` |

---

## Commands cheat sheet

```bash
cd runtime/js && nvm use

# Unit tests (always run after shim changes)
npm test

# Build plugin + Express WASM
npm run build:plugin
node build.mjs --dynamic --app-dir=test/fixtures/express-app

# Framework try-build (install + framework build + WASM)
node test/try-build.mjs express-app
node test/try-build.mjs hono-app
node test/try-build.mjs nuxt-coverage --skip-install

# Node compat sample
npm run test:node-compat:download
node test/node-compat/run.mjs --limit=400

# Run Express on host (see test or BUILD.md)
cd test && npm test
# Nuxt E2E specifically:
# node --test integration/javy-nuxt.test.mjs
```
---

## Recommended next steps (priority order)

1. **Node compat — fs bucket** — Largest fail count; drives real npm code paths.
2. **GitHub deploy source** — `control/src/github.rs` still stub.
3. **CI gating** — optionally gate framework try-build vs run-on-host separately if wall time grows.

---

## Explicitly rejected approaches

| Approach | Why rejected |
|----------|--------------|
| `test/node-compat/native/` host re-exports | Fake compat scores |
| `lacho/next`, OpenNext, public `lacho/cache` | Product rule |
| Nuxt `node-listener` / `lacho-entry.cjs` | Modifies framework app = adapter |
| “Minimal” one-page Nuxt fixtures only | User wanted coverage-heavy fixtures |
| Next.js on Lacho | Out of scope — removed from lacho-js |

---

## Related docs

- [`BUILD.md`](../BUILD.md) — host Javy mode, deploy layout, durability routes
- [`COMPILER_PHASE0.md`](COMPILER_PHASE0.md) — Phase 0 compiler verdict (same archive folder)
- [`ARCHITECTURE.md`](../ARCHITECTURE.md) — system overview
- [`runtime/js/test/fixtures/README.md`](../../runtime/js/test/fixtures/README.md) — fixture routes
- [`test/README.md`](../../test/README.md) — integration test matrix

---

## Open questions

1. Should `try-build` gate CI for frameworks separately (build-only vs run-on-host) as wall time grows?
2. How far can dashboard-scale Nuxt bundles (auth + UI deps) push QuickJS compile / memory caps beyond the ~6 MB fixture WASM?
