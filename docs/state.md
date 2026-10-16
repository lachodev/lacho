# Next.js support — current state

Living snapshot. **15 September 2026.**

`NEXTJS.md` is the older pipeline note (lazy VFS, bytecode, image plugin).
This file is the **support bar** and the **Umami `/` status**. If they
diverge, this file wins.

---

## Product (does not change)

Lacho runs stock Node apps as a WASM guest (Javy + QuickJS) on a Rust host.
Umami is the **testbed**, not the product.

- If a valid Node Next app fails, the bug is **edge, host, or `runtime/js`**.
- Do not patch `apps/*`, fixtures, or Umami to paper over a runtime hole.
- Custom Next servers (`next()` + `prepare()` + `listen()` / `NextNodeServer`)
  are **unsupported**. That is accepted.
- Native Next on the attach path must **not** start an HTTP server
  (`http.createServer` / `server.listen` stay off that path).
- JS interpreter frames must **not** live in a prepaid C-stack hole.
  The app uses the org plan (default **512 MB**). Heap grows on demand.
  A tiny wasm C slab for compiled interpreter code is required; that is not
  a reserved JS nest.

**Done** means Umami `GET /` is `200` / `302` / `307` and the body matches
`/umami|login|password|username/i`. A `500` is failure. There is no
partial-credit status.

Gate: `engine/test/integration/control-umami-next.test.mjs`.

---

## What Next support is

Ordinary Express/Hono stay on the one-bundle Javy path. A tree with `.next`
goes through **lazy VFS**: tiny boot wasm, modules loaded on the request,
pack-time QuickJS bytecode where compile-src succeeds.

The production attach path for Next 16 `output: 'standalone'` is **not**
`NextNodeServer`. Route modules export `handler(req, res, ctx)`. Pack
rewrites `.next/standalone/server.js` to a lean CJS adapter. The guest
entry is `globalThis.__lacho_http_handler`. Dispatcher:

`engine/runtime/js/lib/next-generated-dispatch.cjs`
(packed at `/.lacho/next-generated-dispatch.cjs`).

`resolveEntry` picks `.next/standalone/server.js` unless a handwritten
root `server.js` looks like `require('next')` / `from 'next'` / `next({`.
Those handwritten custom servers are left on the old entry and are
unsupported.

Host drain: `lacho_js_dispatch` → `__lacho_dispatch` →
`drain_shim_until_idle`. Shims are read from disk at deploy. Runtime C/Rust
changes need `./engine/runtime/js/build-runtime.sh` (`all` perms).

Guest stream shim is `engine/runtime/js/shims/stream.cjs`. Do not mutate
`~/.cargo/registry`. QuickJS lives in
`engine/runtime/js/patches/rquickjs-sys/`.

---

## What is green

Last fixture run after the LIFO frame arena: **27/27**.

| Path | Test | Notes |
|------|------|--------|
| Static export | `javy-next-export.test.mjs` | HTML from `out/` |
| Pages Router | `javy-next-pages.test.mjs` | SSR, API, middleware |
| App Router | `javy-next-app.test.mjs` | RSC, actions, `/_next/image` |
| Standalone generated-handler | `javy-next-standalone.test.mjs` | GET + POST + actions, no `NextNodeServer` |
| Handler spike | `next-generated-handler-spike.test.mjs` | Manifest dispatcher |
| Umami control | `control-umami-next.test.mjs` | Unmodified Next 16 standalone, `GET /` login HTML |

Also green: JPEG/PNG/WebP `next/image` in guest WASM (AVIF not encoded),
standalone pack allowlist (`lacho-next.json` + nft/require), incoming
headers as a normal `{}` (Next 16 `prepare()` calls `headers.hasOwnProperty`),
Node `Readable` / `Transform` / string→`Buffer` (without this, Flight saw
an empty stream and threw `Connection closed.`).

`engine/runtime/js` `npm test` (shims) is green on the same runtime.

Custom-server fixtures (`javy-next-app` / `javy-next-pages` still
`listen()` in some setups) have been green as an accident of the
interpreter, not a support promise.

---

## What is not supported

- Handwritten `next()` + `prepare()` + `listen()` / `NextNodeServer`
- AVIF encode
- Treating `ARCHITECTURE.md` §7 (esbuild + shims only) as a complete
  Next inventory — Next uses lazy VFS + pack-time bytecode

---

## Umami

Unmodified Umami (Next 16 App Router, `output: 'standalone'`), customer
path: control installs + builds, host boots. Postgres addon. No prebuilt
wasm.

**`GET /` is red** (`control-umami-next.test.mjs`, 15 September 2026).
Not a Lacho 500: Chromium gets **title Umami** and App Router HTML.
The gate fails on `self.__next_f.push` before `__next_f` exists (React
`#412`, missing `<!DOCTYPE`).

Cycle GC at a 2 MB threshold collected the suspended Fizz frame
(`DetachedPromise.resolve` → `undefined`, then wasm trap on unwind).
`gc_threshold` is **384 MB** (heap still capped at the 512 MB plan).
64 MB still fired mid-Umami SSR. Bind-arena / Next standalone stay green.

### Current `/` failure (15 Sep)

Four SSR chunks load. Promise jobs run **before** `setImmediate` as
**one job (or one immediate batch) per HTTP turn**. No RangeError.
The HTTP handler now **finishes** (no stall log): Node `readableEnded` /
`readableLength` let Next `pullFlightData` observe `end` and close the
inlined RSC PassThrough.

Chromium then hydrates **Flight without bootstrap**:

`self.__next_f.push(...)` with no
`(self.__next_f=self.__next_f||[]).push([0])` →
`Cannot read properties of undefined (reading 'push')` and React `#412`.
`htmlHead` still starts at `<html lang="en">`.

The stall was the inlined pipe hanging after one Flight chunk. Closing
that pipe dropped the bootstrap script. Do not treat “end the stream”
and “bootstrap then push” as the same bug.

Runtime now snapshots queued chunks as soon as the injection `for await`
starts (not only after `readableEnded`), and `ServerResponse.write`
inserts the Next Flight bootstrap script immediately before a lone
`<script>self.__next_f.push`. `pipe({ end: false })` and real
`cork`/`uncork` match Node. Standalone stays 7/7.

15 Sep evening Chromium: bootstrap is present (no `undefined.push`).
Guest body is **15737 bytes**, `</html>` present, **no `<!DOCTYPE`**,
**3** `self.__next_f.push` data scripts, no password field. Raw body
starts with the Flight `<script>` tags (DOM serialize still shows
`<html lang="en" class="inter_…">`). React `#412` is **Connection
closed** — Flight ended with rows still pending. Cork did not change
the 15737-byte size.

React Flight `flushCompletedChunks` writes `currentView.subarray(0, n)`
from a reused 4096-byte `Uint8Array`. Stream `write`/`push` now copy
those views so the next flush cannot clobber already-queued RSC.

After that copy, **#412 is gone**. GET `/` hydrates: title
`Websites | Umami`, real Flight text (`1:"$Sreact.fragment"`),
`data-theme`. The gate then times out on a password field. Client
`fetch` of JSON returns 500 / truncated body (`Unexpected end of JSON
input`). Guest: `TypeError: parent class must be constructor` while
loading Prisma (`[root-of-the-server]__08jx36v._.js`) and
`node:tls` is a proxy stub. Standalone stays 7/7.

Tried and **reverted** (do not retry):

- Own `process.nextTick` queue dumped before microtasks — guest
  `RangeError: Maximum call stack size exceeded` during GET `/`.
- Freeze `waitForResponse` `pendingLeft` while `_handlerPending` —
  standalone `GET /` and `GET /posts/:id` 500 after ~61s.
- 64 QuickJS jobs pumped *inside* `drainTasks` — RangeError again
  (`JS_Call(drain)` → `JS_Call(Fizz)`). That was not a new Next bug;
  it was dumping event-loop turns on one JS stack.

In tree for the pipe:

- `Readable.fromWeb` (Next `webToReadable` / `nodestreamToUint8Array`)
- WHATWG `TransformStream` string chunks coerced to bytes so Next's
  `createBufferedTransformStream` cannot swallow the Fizz shell
  (`chunk.byteLength` is `undefined` on a string)
- Drain **QuickJS promise jobs before `setImmediate`**. That stopped
  Flight-first. Dumping those jobs in a 64-iteration loop *inside*
  `drainTasks` (JS_Call(drain) → JS_Call(Fizz)) was the RangeError.
  HTTP pump now runs **one job or one immediate batch per turn**.

Do not restore ident-lift. Do not add a prepaid JS nest. Do not patch Umami.
Running async locals must not be extra-decref'd (`cur_sp == NULL`).

`Function.prototype.bind` stays the Node builtin.

Frame arena: empty chunks must not return to `js_malloc` (that is the
object pool). Rewind is LIFO-only. C slab is 8 MB / `max_stack_size`
6 MB. `JS_CallInternal_inner` is a 160-byte frame; 26 KB was code size.

`Function.prototype.bind` stays the Node builtin. Do not patch Umami.

Fix (runtime, not Umami):

1. `extractTurbopackExportArray` — same lazy-factory split as webpack
   dense maps (`evalCjsWrapper`).
2. `peelCallablesInScope` — a 1.37 MB pnpm factory is still one
   function with thousands of inners. Peel those to
   `eval(globalThis.__lacho_tp_bags[i][n])` so each inner compiles
   later, in the factory’s lexical scope.
3. Pack-time `.__lacho_tp.json` sidecar (`buildTurbopackSidecar`) so
   the guest never scans 1 MB+ at request time (that burned wasm
   fuel). Guest evals a ~10 KB remainder and pre-peeled factories.

`Function.prototype.bind` stays the Node builtin. Do not patch Umami.

### What `/` loads

1. `/.next/server/chunks/ssr/[root-of-the-server]__0nj7816._.js` (~213 KB)
2. `/node_modules/next/dist/compiled/next-server/app-page-turbo.runtime.prod.js` (~694 KB)
3. `/.next/server/chunks/ssr/_09t_628._.js` (~1.2 MB, 178 Turbopack factories)
4. `/.next/server/chunks/ssr/node_modules__pnpm_0am58p1._.js` (~1.4 MB, one 1.37 MB factory)

(3) and (4) now split + pack-time peel. Several other
`[root-of-the-server]__*.js` remainders still fail pack-time compile
with `stack underflow (op=112, pc=99)` and fall back to source eval.

### Earlier `/` 500s that are **already fixed** (do not re-diagnose)

- Missing modules / wrong `Host` / cookie skips — **do not** “fix” in the app
- `req.headers` was `Object.create(null)` → `hasOwnProperty` not a function
- Pull `Readable` never called `_read`; strings emitted instead of `Buffer`
  → empty RSC → `Connection closed.`
- `Intl.DateTimeFormat` without `new`
- `waitForResponse` growing a guest `Promise.then` chain
- 0-arg `Function.prototype.bind` + `lacho_heap_alloca(0)` returning NULL
  → leaked `JS_UNINITIALIZED` (`[uninitialized]`)

`Function.prototype.bind` is the Node builtin (compat `function-bind.js`,
banner + `register-globals`). Next’s `res.appendHeader.bind(res)` must
stay a function; that is language, not an Umami patch.

### What has been ruled out

- **Umami is wrong.** Same app works on Node. Do not patch it.
- **Missing file / bad pack.** Four chunks load. Deploy is live.
- **Prepaid C-stack size.** 1 / 4 / 16 MB `-zstack-size` with heap frames
  all died after the same four chunks. 128 MB **alloca** (JS frames on the
  C slab) did serve login. That proves the page can render; it does **not**
  make a reserved JS nest acceptable.
- `--initial-memory` / other prepaid guest RAM — same class of reject.

The `K is not a function` / OOB story was a **symptom** of compiling
those two Turbopack chunks as one function. Guest bind+arena repros
are green. Capture-lifetime experiments that **broke already-green
fixtures** or **made Umami worse**. Do not retry:

- Mark undetached `*pvalue` through the function — App Router `GET /`
  500. Bellard mark stays (detached refs only).
- Box at `get_var_ref` + rewrite loc opcodes — export and almost
  every Next fixture 500.
- Eager-GC-root at `get_var_ref` (`pvalue` still on the stack,
  `JSVarRef` on `gc_obj_list` from first capture) — export 500.
- Compiler-directed boxes at frame start (`is_captured` → detached
  cell, parent loc rewrite) — CJS boot `TypeError: not an object`
  (`buffer_exports` still `UNDEFINED`). Incomplete rewrite, not a
  near-miss.
- Walk every live `var_ref_list` and `js_dup` into a slab on rewind
  (or after `JS_FreeValue`) — Umami became `0xfffffffc` / wild OOB.
  C-call argv slabs are not locals. That walk is closed.

`list_del` in `close_var_refs` before `add_gc_object` is **in tree**.
Bellard `get_var_ref` / mark stay. Arena-only frames stay.

---

## Interpreter model in tree now

QuickJS fork: `engine/runtime/js/patches/rquickjs-sys/`
(rquickjs-sys **0.11.0**, `[patch.crates-io]`).

| Knob | Value | Role |
|------|--------|------|
| wasm `-zstack-size` | **8 MB** | C/Rust interpreter frames only |
| `max_stack_size` | **6 MB** | Must stay below remaining C slab or `update_stack_limit` underflows |
| `memory_limit` | **512 MB** | Org-plan ceiling; heap grows |
| `gc_threshold` | **384 MB** | Cycle GC during Next SSR was collecting suspended Fizz frames (`s.resolve` → undefined). 64 MB still fired mid-Umami SSR. Heap still grows to the 512 MB plan cap. |
| JS locals / C-call argv | LIFO frame arena (`lacho_heap_alloca`) | Heap alloca: chunked, grow-on-demand, never `js_free` into the object pool while a caller is live |
| JS frame ceiling | 8192 | Runaway JS, not a C-slab budget |
| `lacho_c_depth` | 256 | C nests that skip `JSStackFrame` (JSON, Proxy, …) |

No trampoline. Arena frames + Bellard mark (only suspended async
frames). Running stacks stay alive by leftover refcounts. Async
`async_func_init` frames stay on `js_malloc` until `async_func_free`.

---

## What “done” is not

- Another C-slab size experiment sold as progress
- App / Umami / fixture patches
- `http.createServer` on the attach path
- Another bind / arena / rewind-walk experiment

---

Hashed Next client files (JS, CSS, `next/font` woff2) are published at
deploy from `.next/static` onto the static server as `/_next/static/`.
Edge matches that prefix and never wakes the guest for those paths.
Guest `serveStatic` stays as a host-direct fallback.

A 128 MB alloca nest once served login HTML. That is **not** the bar.
Drain already matches Node’s check phase (nested immediates wait;
microtasks including the next Fizz pull run first). The gate still
requires `<!DOCTYPE` first, no `data-dgst`, and `__next_f` init before
push — once `/` is a real page again.

---

## Next move (when coding)

Umami `GET /` is the support bar and it is **red**. Four chunks load and
Fizz now emits Umami HTML. The gate fails because the HTTP response is
not the full shell (`<!DOCTYPE` + `__next_f` init). Do **not** start
another box / mark / rewind-walk that already broke fixtures.
Do **not** restore ident-lift. Do **not** add a prepaid JS nest.

Bind-candidate / res-method-dead diagnostic logs are gone. The 1 MB
bytecode skip stays: those Turbopack arrays must eval+split, not load
qjs of the raw file. `.__lacho_tp.json` is only written when a factory
is large enough to peel.

Other `[root-of-the-server]__*.js` pack-time `stack underflow` still
falls back to source eval. That is accepted.

Export / standalone must stay green. Do not gut tests. Do not
patch Umami.
