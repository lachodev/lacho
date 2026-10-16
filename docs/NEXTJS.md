# Next.js on Lacho — status snapshot

Working note. **Pages Router, App Router, standalone generated-handler, and
`next/image` (JPEG/PNG/WebP) host tests are green.** That is the bar we set
for calling Next “working” on Lacho. It is not a product promise that every
Next feature (AVIF is not encoded) works.

`ARCHITECTURE.md` §7 is the *intended* story (esbuild + Node shims + Javy,
frameworks “work automatically”). It does **not** describe the Next path we
built (lazy VFS, pack-time QuickJS bytecode, webpack factories). Treat that
section as strategy, not a complete Next inventory.

`docs/archive/LACHO-JS-STATUS.md` is stale: it says Next was **removed**.
The pipeline below is in tree.

---

## Goal

Run a **standard** Next app on Lacho: official `next build` + official custom
server (`app.prepare().then(() => listen())`). No `lacho/next`, no OpenNext,
no fixture hacks. If a valid Node Next app fails, the bug is edge, host, or
`runtime/js`.

## Rungs

| Rung | What | Status |
|------|------|--------|
| 1 | Static `next export` / `output: 'export'` → `out/` | **Green.** `javy-next-export.test.mjs` |
| 2 | Pages Router Node `listen` + SSR / API / middleware | **Green.** `javy-next-pages.test.mjs` (5/5) |
| 3 | App Router (RSC, route handlers, server actions) | **Green.** `javy-next-app.test.mjs` (7/7, includes `/_next/image`) |
| 3b | Standalone generated-handler (no `NextNodeServer`) | **Green.** `javy-next-standalone.test.mjs` (7/7) |
| 4 | Lazy VFS + pack-time QJS bytecode | **Pipeline works.** Proven by Pages and App on host |
| 5 | `next/image` without native sharp | **Green** for JPEG/PNG/WebP inside guest WASM. AVIF is not encoded. |
| 6 | `lacho-next.json` + nft/require pack allowlist | **Green on standalone.** Blob **56 MB** (was 527 MB). `lib/next-pack-trace.mjs` |
| 7 | Route residency | Guest LRU (default 32). Host already COWs the wasm instance. Route-history RSS: `bench/density-next-routes.mjs` |
| 8 | Automatic standalone cutover | **In tree.** `resolveEntry` picks `.next/standalone/server.js` unless a handwritten `server.js` (`next()` + `prepare()`) exists. |

Fixtures: `runtime/js/test/fixtures/next-export-coverage`,
`next-pages-coverage`, `next-app-coverage`.

---

## What has been done

Ordinary Express/Hono stay on the **one-bundle Javy** path. Apps with `.next`
go through **lazy VFS**: many files on disk, tiny boot wasm, load modules on
the request.

Same chunk layout as before (`index.json` + `data-NNN.json`), but JS modules
are precompiled at pack time with the Javy plugin `compile-src`. Guest
`require` loads **bytecode**, it does not `eval` source on the request.

Apps with `"type": "module"` get an **ESM** `.next/standalone/server.js` from
Next (`import path from 'node:path'` …). Pack rewrites that prelude to the CJS
form (`const path = require('path')`) so the lazy loader can boot it — see
`lib/rewrite-next-standalone.mjs`.

| Piece | Where |
|-------|--------|
| Plugin: `BYTECODE` cell + `compile-src-named` | `runtime/js/patches/javy-plugin-api` |
| Guest load: `__lacho_load_qjs_bytecode` | `runtime/js/runtime/src/lib.rs` |
| Pack compiler (wasmtime 27, 32MB stack) | `runtime/js/tools/lacho-qjs-compile/` |
| Plan / wrap / compile / sidecars | `runtime/js/lib/compile-vfs-bytecode.mjs` |
| Guest prefer sidecar over eval | `runtime/js/shims/lacho-require.cjs` |
| Image plugin (JPEG/PNG/WebP, sharp stand-in) | `runtime/js/plugins/lacho-image` + `shims/sharp.cjs` |

Sidecar: `path.__lacho_qjs.json` `{ v:1, remainder: "<b64>", entries?: [...] }`.
Original `.js` kept for `fs.readFile`. Index flag: `lazyBytecode: true`.

Skip ESM-looking files and `.runtime.dev.` / `-experimental.runtime`.
Hard-fail pack only if a **webpack IIFE remainder** fails. Factory failures
fall back to `{eval: source}`. `LACHO_SKIP_QJS_COMPILE=1` packs source-only.

Latest App pack (order of magnitude): ~5.8k compile jobs, ~3k modules with
bytecode, ~12 source fallbacks, boot wasm ~1.8 MB, VFS ~283 chunks / ~7k files.

---

## What works

- Static export fixture serves HTML on the host (rung 1).
- Pack-time bytecode for lazy VFS: compile, sidecar, guest load of remainder
  + most webpack factories.
- Next custom server **does `listen()`**.
- **Pages host tests are green** (`javy-next-pages.test.mjs`):
  GET `/` SSR, GET `/about` (Edge middleware + `x-lacho-mw: pages`),
  GET `/posts/abc`, GET `/api/health`, POST `/api/echo`.
- **App Router host tests are green** (`javy-next-app.test.mjs`):
  GET `/` RSC HTML + `headers()`, GET `/about` (static + middleware),
  GET `/posts/abc` (`await params`), GET `/api/health`, POST `/api/echo`,
  POST `/api/note` (server action), GET `/_next/image` (local PNG → WebP/JPEG
  via the guest `lacho-image` plugin; `Accept: image/webp`).
- Node unit tests around compile / split-dense-map / lacho-require / streams / ALS.

App Router needed extra runtime (not fixture) work:

- JS `JSON.stringify` / `JSON.parse` so React Flight `toJSON` and revivers can
  re-enter without QuickJS “already borrowed”.
- `Promise.prototype.then` ALS wrap + keep the outermost `AsyncLocalStorage`
  store for the request so `headers()` / `params` work after `ALS.run` returns
  a stream. Do **not** assign `ctx.globalThis = ctx` in `vm.runInNewContext`.
- `ReadableStream.pipeThrough` and `ReadableStream.tee` (RSC HTML pipeline
  tees the flight stream, then pipes through transforms).
- `next/image`: guest plugin `lacho-image` (pure-Rust JPEG/PNG/GIF decode,
  JPEG/PNG/lossless WebP encode) behind `require("sharp")`. Host VFS returns
  binary files as base64. `fs.stat` is etag-compatible; `fs.promises.statfs`
  and `fs.ReadStream` exist so Next's `send` + image disk LRU can run.

Pages Edge middleware (stock `NextResponse.next()`): guest `vm.runInContext`
runs compiled `.next/server/middleware.js`. Needed shims include `Crypto` /
`CryptoKey` / `SubtleCrypto`, dummy `WebAssembly.compile`, `buffer.File`,
`stream/web` readers, `util.types` ArrayBuffer predicates, `vm` script eval
with `_ENTRIES` seed, empty-GET `req.body = {}` so Next skips `raw-body`, and
`setTimeout` returning a Node-like handle with `Symbol.toPrimitive` (Next’s
`webSetTimeoutPolyfill` calls `timeout[Symbol.toPrimitive]()`).

- In-place generator desugar (`desugarGeneratorsInSource`): `function*` and
  object/class `*method` yields → push into an array, then
  `globalThis.__lacho_gen_iter` so both `for-of` and `.next()` work. ncc
  webpack shells (`{id: fn → IIFE}`) are peeled before compile-src. Wired in
  `planQjsJobs` and guest factory eval. `#f34` compile-src succeeds. Unit tests
  iterate the real Superstruct bodies on Node.
- `TextEncoderStream` / `TextDecoderStream` on `globalThis` (and `stream/web`).
- Unhandled rejection during a request: guest can `res.end(500)`; if the
  response is still empty, host synthesizes 500 and **keeps the instance warm**.

App webpack maps are `a.modules={...}` (not only `var e={...}`).
`findModuleMap` / `webpackMapSidecar` extract `ident.modules=` so page
factories compile separately (otherwise pre-hoist of handler `M` breaks
closures: `h is not defined`).

---

## What does not work

AVIF encoding in the image plugin (Next’s default `images.formats` is
`image/webp` only; Chrome `Accept: image/avif` is unused unless the app opts
in). Animated GIFs are skipped by Next itself (`is-animated`), not sharp.

Do **not** skip babel-code-frame, stub superstruct, or patch fixtures.

Tried and **rejected**:

| Approach | Result |
|----------|--------|
| Split nested functions into separate modules | Breaks closures (`compose is not defined` in babel-code-frame) |
| Flatten nested functions at runtime | Wasm trap / fuel exhaustion |
| `/function\s*\*/.test(source)` to skip generators | False positive: babel-code-frame’s tokenizer regex contains the text `function*` |
| Raise QuickJS codegen / wasm stack for `#f34` | Wrong diagnosis — the failing unit was one `*refiner` method |
| In-place `function*` desugar alone | Missed object/class `*method` syntax |
| Always stringify `Error.stack` after `captureStackTrace` | Bundled `send`/depd reads CallSite `.getFileName()` at module load (`not a function`) |
| Identity `zlib.createGzip` (pass-through) | Next sets `Content-Encoding: gzip`; undici gunzip fails `Z_DATA_ERROR` |
| `ctx.globalThis = ctx` in `vm.runInNewContext` | Next `deepFreeze(sandbox)` infinite-walks → wasm stack exhaust |

Do **not** re-split nested factories in `planQjsJobs`. Detect real generators
with `factoryHasGenerator` / `innermostGeneratorSpan` (includes `*method`).

---

## Next engineering step

- Run `control-umami-next.test.mjs` on the standalone allowlist path (Umami
  already sets `output: 'standalone'` off Vercel).
- Tighten `density-next-routes.mjs` so every-route RSS cannot grow without bound.
- AVIF in the guest plugin if an app sets `images.formats` to include it.

Do **not** skip babel-code-frame, stub Superstruct, stringify depd CallSites, or
patch fixtures.

---

## Do not

- Patch `apps/*` or fixtures to work around the runtime.
- Put Next in the main Javy bundle or spawn Javy per VFS file.
- Treat this note as a guarantee of every Next API. Host tests are the bar.
