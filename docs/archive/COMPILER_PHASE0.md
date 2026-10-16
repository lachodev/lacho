> **Archived.** Historical Phase 0 verdict. Current toolchain: [`runtime/js/README.md`](../../runtime/js/README.md).

# Lacho — Compiler Phase 0 Verdict

**Date:** 2026-06-18  
**Toolchain:** Javy v8.1.1, esbuild 0.28, Node v23 (Homebrew), wasmtime 45

## Question

Can a vibecoder-style Express + SQLite app be compiled to WASM and run on the Lacho
runtime stack?

## Answer: **GO (with scoped caveats)** — wired into `lacho-host` as of Phase 2b

The pipeline works end-to-end:

```
Express-style app → esbuild + Lacho shims → Javy → WASM → lacho-host (warm + binary IO)
```

This is sufficient to proceed with `lacho build` CLI and GitHub deploy. Full npm
`express` package is **not** yet runnable without either more Node shims or our
Express-compatible shim layer.

---

## What we built

| Component | Path |
|---|---|
| Build script | `lacho-js/build.mjs` (app), `lacho-js/build-plugin.sh` (plugin + wizer) |
| Node shims | `lacho-js/shims/` (`http`, `express`, `better-sqlite3`, …) |
| Plugin source | `lacho-js/plugins/lacho-sql/` (library crate) |
| Runtime composer | `lacho-js/runtime/` → links plugins into one `plugin.wasm` |
| Express fixture | `lacho-js/test/fixtures/express-app/` (integration tests only; `npm run build:fixture`) |
| Javy binary | `.toolchain/javy` (v8.1.1) |
| QuickJS plugin | `.toolchain/plugin.wasm` (built by `lacho-js/build-plugin.sh`) |

---

## Size results (Express todo app)

| Artifact | Size | Notes |
|---|---:|---|
| JS bundle (esbuild + shims) | **9.3 KB** | down from 1.1 MB with real npm express |
| Static `.wasm` | **1,252 KB** | self-contained (engine + bytecode) |
| Dynamic `.wasm` | **27.7 KB** | bytecode only; needs shared plugin |
| Shared plugin (once per host) | **1,212 KB** | COW across all apps |

Compare to Rust `lacho-rust`: ~1 MB static snapshot (similar ballpark).

**Density implication:** with dynamic linking, per-app disk is **~28 KB** not MB.
1 TB holds ~35M distinct apps (plus one shared engine copy in RAM via COW).

---

## Functional test results

Run via wasmtime with JSON request on stdin:

```bash
cd lacho-js
node build.mjs --app-dir=test/fixtures/express-app
echo '{"method":"GET","path":"/todos","query":{},"body":null}' | wasmtime dist/app.wasm
# → {"status":200,"body":"{\"todos\":[]}"}

echo '{"method":"POST","path":"/todos","body":{"title":"Buy milk"}}' | wasmtime dist/app.wasm
# → {"status":201,"body":"{\"id\":1,\"title\":\"Buy milk\",\"done\":0}"}
```

| Test | Result |
|---|---|
| GET /todos | PASS |
| POST /todos | PASS |
| Route params (GET /todos/:id) | Implemented, not re-tested in script |
| DELETE /todos/:id | Implemented, not re-tested in script |
| State persists across requests | **YES** in `lacho-host` warm mode (`x-lacho-warm: hit`); **NO** in standalone wasmtime (cold each run) |

State persistence in `lacho-host` Javy mode verified:

```bash
cd host
LACHO_GUEST_MODE=javy cargo run --release
curl -X POST http://127.0.0.1:8080/todo/todos -H 'Content-Type: application/json' -d '{"title":"Buy milk"}'
curl http://127.0.0.1:8080/todo/todos
# → {"todos":[{"id":1,"title":"Buy milk","done":0}]}  (x-lacho-warm: hit)
```

App pattern: write normal Express/`http` code (`app.listen(...)`). The bundler installs Lacho runtime + once-guard automatically.

---

## What worked without drama

- Javy compiles bundled JS to WASM reliably
- Dynamic linking produces tiny per-app modules
- Lacho shims for `http`, `process`, `path`, `events`, `stream`, `util`, `buffer`
- Express-**compatible** API shim (same source code, no npm express tree)
- In-memory `better-sqlite3`-compatible DB shim

---

## What broke (and fixes)

| Issue | Cause | Fix applied / next step |
|---|---|---|
| `process is not defined` | Express deps use global, not import | Build banner injects `globalThis.process` |
| `depd` stack trace APIs | QuickJS lacks `Error.captureStackTrace` | Stub `depd` shim |
| Full npm `express` fails | body-parser, depd, deep Node internals | Express-compat shim (Phase 0); expand shims OR bundle real express later |
| Dynamic build CLI | Javy 8.x flag order | `javy build input.js -o out.wasm -C dynamic -C plugin=...` |
| State lost between runs | Cold instance per wasmtime invocation | **Fixed:** warm module cache + bundle once-guard in `patch-warm-cache.mjs` |

---

## Node modules still needed for *real* npm express

Priority order if we want full npm express (not compat shim):

1. `querystring`, `url` — easy polyfills
2. `net`, `tls` — deny with clear errors
3. `body-parser` / `raw-body` / `iconv-lite` — medium effort
4. `async_hooks` — hard (needed for Next.js/Nuxt later)

**Recommendation:** ship `lacho-express` compat shim first (same API, lacho deps).
Expand to real npm express incrementally. Hono/Fastify need fewer shims and should
be tested next.

---

## nodenv / Node version management

Not required for Phase 0. Node is **build-time only** (esbuild bundling). Runtime
is Wasmtime + QuickJS inside WASM. Homebrew Node v23 is fine. Pin with
`.node-version` later if reproducible CI builds need it.

---

## Verdict

| Question | Answer |
|---|---|
| Is JS→WASM pipeline tractable? | **Yes** (Javy + esbuild + shims) |
| Is per-app size compatible with density thesis? | **Yes** (~28 KB dynamic + shared engine) |
| Can we run Express-style apps today? | **Yes** (compat shim; not full npm express yet) |
| Is Lacho a runtime company or compiler company? | **Runtime company** with a shim layer, not a JS compiler |

**Next steps (updated):**

1. ~~Add Javy adapter in `lacho-host`~~ **DONE** — warm instances + binary IO (`lacho-io`)
2. ~~Prove state persists across requests~~ **DONE** — checkpoint + WAL + `npm test` Express integration |
3. **`lacho-control` local deploy** — **DONE**; GitHub webhook + public URLs next (Phase 3)
4. Test Hono (fewer deps) with same pipeline
5. Expand Node shims incrementally; document `lacho build` CLI in BUILD.md
6. Per-plan fuel/memory tiers in control plane (metering on top of host hard caps)
