import { execFileSync } from "node:child_process";
import { existsSync, mkdirSync, readdirSync, rmSync, statSync, symlinkSync, writeFileSync } from "node:fs";
import path from "node:path";
import {
  APP_DYN_WASM,
  SPA_APP_DYN_WASM,
  CONFIG_CRATE_DIR,
  CONTROL_DIR,
  EDGE_DIR,
  FIXTURE_APP,
  FIXTURE_SPA_APP,
  FIXTURE_HONO_APP,
  FIXTURE_FASTIFY_APP,
  FIXTURE_NUXT_APP,
  FIXTURE_ASTRO_APP,
  FIXTURE_KOA_APP,
  FIXTURE_SVELTEKIT_APP,
  FIXTURE_NESTJS_APP,
  FIXTURE_REMIX_APP,
  FIXTURE_NEXT_EXPORT_APP,
  FIXTURE_NEXT_PAGES_APP,
  FIXTURE_NEXT_APP_APP,
  FIXTURE_WEBCRYPTO_APP,
  FIXTURE_ASYNC_IO_APP,
  FIXTURE_HTTP_BODY_TYPES_APP,
  FIXTURE_HEADERS_OAUTH_APP,
  FIXTURE_BIND_ARENA_REPRO_APP,
  FIXTURE_BOOT_OBJECT_TRAP_APP,
  FIXTURE_BOOT_THROW_NULL_APP,
  FIXTURE_BOOT_REJECT_NULL_APP,
  FIXTURE_BOOT_UNHANDLED_REJECT_APP,
  FIXTURE_BOOT_ASYNC_THROW_APP,
  HONO_APP_DYN_WASM,
  FASTIFY_APP_DYN_WASM,
  NUXT_APP_DYN_WASM,
  ASTRO_APP_DYN_WASM,
  KOA_APP_DYN_WASM,
  SVELTEKIT_APP_DYN_WASM,
  NESTJS_APP_DYN_WASM,
  ORCH_PROTOCOL_CRATE_DIR,
  REMIX_APP_DYN_WASM,
  NEXT_EXPORT_APP_DYN_WASM,
  NEXT_PAGES_APP_DYN_WASM,
  NEXT_APP_APP_DYN_WASM,
  NEXT_APP_STANDALONE_DYN_WASM,
  WEBCRYPTO_APP_DYN_WASM,
  ASYNC_IO_APP_DYN_WASM,
  HTTP_BODY_TYPES_APP_DYN_WASM,
  HEADERS_OAUTH_APP_DYN_WASM,
  BIND_ARENA_REPRO_APP_DYN_WASM,
  NODE_COMPAT_APP_DYN_WASM,
  FIXTURE_NODE_COMPAT_APP,
  BOOT_OBJECT_TRAP_APP_DYN_WASM,
  BOOT_THROW_NULL_APP_DYN_WASM,
  BOOT_REJECT_NULL_APP_DYN_WASM,
  BOOT_UNHANDLED_REJECT_APP_DYN_WASM,
  BOOT_ASYNC_THROW_APP_DYN_WASM,
  HOST_DIR,
  JS_DIR,
  JAVY_RUNTIME_WASM,
  ROOT,
  SQLITE_WASM,
  POSTGRES_WASM,
  VALKEY_WASM,
} from "./paths.mjs";

function run(cmd, args, cwd = ROOT, extraEnv = {}) {
  execFileSync(cmd, args, {
    cwd,
    stdio: "inherit",
    env: { ...process.env, CARGO_TARGET_DIR: undefined, ...extraEnv },
  });
}

const QJS_BYTECODE_CACHE = path.join(ROOT, "data/cache/build/pkg/qjs-bytecode");

const SKIP_DIRS = new Set(["target", "node_modules", "dist", ".git"]);

function newestSourceMtime(root, extensions) {
  let newest = 0;
  function consider(file, mtimeMs) {
    if (!extensions.some((ext) => file.endsWith(ext))) return;
    newest = Math.max(newest, mtimeMs);
  }
  function walk(p) {
    let st;
    try {
      st = statSync(p);
    } catch {
      return;
    }
    if (st.isFile()) {
      consider(p, st.mtimeMs);
      return;
    }
    if (!st.isDirectory()) return;
    let entries;
    try {
      entries = readdirSync(p, { withFileTypes: true });
    } catch {
      return;
    }
    for (const ent of entries) {
      if (ent.isDirectory()) {
        if (SKIP_DIRS.has(ent.name)) continue;
        walk(path.join(p, ent.name));
        continue;
      }
      consider(path.join(p, ent.name), statSync(path.join(p, ent.name)).mtimeMs);
    }
  }
  walk(root);
  return newest;
}

function isArtifactStale(artifact, sourceRoots, extensions = [".rs", ".toml", ".lock"]) {
  if (!existsSync(artifact)) return true;
  const artifactMtime = statSync(artifact).mtimeMs;
  for (const root of sourceRoots) {
    if (newestSourceMtime(root, extensions) > artifactMtime) return true;
  }
  return false;
}

export function ensureHostBinary() {
  const bin = path.join(HOST_DIR, "target/release/lacho-host");
  if (isArtifactStale(bin, [HOST_DIR, CONFIG_CRATE_DIR, ORCH_PROTOCOL_CRATE_DIR])) {
    run("cargo", ["build", "--release"], HOST_DIR);
  }
  return bin;
}

/** Sibling addon WASMs the host loads from `[addons]` in lacho-host.toml. */
export function ensureAddonWasms() {
  const addonsDir = path.join(ROOT, "addons");
  const stale =
    isArtifactStale(VALKEY_WASM, [path.join(addonsDir, "valkey"), path.join(addonsDir, "abi")]) ||
    !existsSync(SQLITE_WASM) ||
    !existsSync(POSTGRES_WASM);
  if (stale) {
    run("bash", [path.join(addonsDir, "build.sh")], addonsDir);
  }
}

export function ensureControlBinary() {
  const inputs = [CONTROL_DIR, CONFIG_CRATE_DIR, ORCH_PROTOCOL_CRATE_DIR];
  const release = path.join(CONTROL_DIR, "target/release/lacho-control");
  const debug = path.join(CONTROL_DIR, "target/debug/lacho-control");
  if (process.env.LACHO_CONTROL_DEBUG === "1") {
    if (isArtifactStale(debug, inputs)) run("cargo", ["build"], CONTROL_DIR);
    return debug;
  }
  if (!isArtifactStale(release, inputs)) return release;
  try {
    run("cargo", ["build", "--release"], CONTROL_DIR);
    return release;
  } catch {
    // Current macOS ld rejects the release sqlx-macros dylib (mis-aligned
    // LINKEDIT). Linux/CI release builds are fine. Debug control is the same
    // code; skip the 70s fail next time with LACHO_CONTROL_DEBUG=1.
    console.warn(
      "[lacho-test] release lacho-control failed; building debug (sqlx-macros LINKEDIT)",
    );
    run("cargo", ["build"], CONTROL_DIR);
    return debug;
  }
}

export function ensureEdgeBinary() {
  const bin = path.join(EDGE_DIR, "target/release/lacho-edge");
  if (isArtifactStale(bin, [EDGE_DIR, CONFIG_CRATE_DIR, ORCH_PROTOCOL_CRATE_DIR])) {
    run("cargo", ["build", "--release"], EDGE_DIR);
  }
  return bin;
}

export function ensureLachoJsRuntime() {
  const inputs = [
    path.join(JS_DIR, "plugins"),
    path.join(JS_DIR, "runtime"),
    path.join(JS_DIR, "patches"),
    path.join(JS_DIR, "Cargo.toml"),
    path.join(JS_DIR, "Cargo.lock"),
    path.join(JS_DIR, "build-runtime.sh"),
    path.join(JS_DIR, "shims"),
  ];
  if (isArtifactStale(JAVY_RUNTIME_WASM, inputs, [".rs", ".toml", ".lock", ".js", ".mjs", ".sh"])) {
    run("npm", ["run", "build:runtime"], JS_DIR);
  }
}

function needsAppRebuild(wasmPath, fixtureDir, watchRelPaths) {
  if (!existsSync(wasmPath)) return true;
  const wasmMtime = statSync(wasmPath).mtimeMs;
  const inputs = [
    ...watchRelPaths.map((rel) => path.join(fixtureDir, rel)),
    path.join(JS_DIR, "build.mjs"),
    path.join(JS_DIR, "shims"),
    path.join(JS_DIR, "lib"),
    path.join(JS_DIR, "tools/lacho-qjs-compile/src"),
    JAVY_RUNTIME_WASM,
  ];
  for (const file of inputs) {
    try {
      const st = statSync(file);
      const mtime = st.isDirectory()
        ? newestSourceMtime(file, [".js", ".cjs", ".mjs", ".ts", ".rs"])
        : st.mtimeMs;
      if (mtime > wasmMtime) return true;
    } catch {
      return true;
    }
  }
  return false;
}

function ensureFixtureBuilt(fixtureDir, markerRelPath) {
  const marker = path.join(fixtureDir, markerRelPath);
  const lock = path.join(fixtureDir, "package-lock.json");
  if (!existsSync(path.join(fixtureDir, "node_modules"))) {
    run("npm", existsSync(lock) ? ["ci"] : ["install"], fixtureDir);
  }
  const configCandidates = ["next.config.js", "next.config.mjs"].map((name) =>
    path.join(fixtureDir, name),
  );
  let needBuild = !existsSync(marker);
  if (!needBuild) {
    const markerMtime = statSync(marker).mtimeMs;
    for (const cfg of configCandidates) {
      try {
        if (statSync(cfg).mtimeMs > markerMtime) needBuild = true;
      } catch {
        /* missing */
      }
    }
  }
  if (needBuild) {
    run("npm", ["run", "build"], fixtureDir);
  }
}

function ensureLachoJsAppFor({ fixtureDir, wasmPath, watchRelPaths, dynamic = true, entry }) {
  ensureLachoJsRuntime();
  if (needsAppRebuild(wasmPath, fixtureDir, watchRelPaths)) {
    const args = ["build.mjs", `--app-dir=${fixtureDir}`, `--work-dir=${path.dirname(wasmPath)}`];
    if (dynamic) {
      args.push("--dynamic");
    }
    if (entry) {
      args.push(`--entry=${entry}`);
    }
    run("node", args, JS_DIR, { LACHO_QJS_CACHE: QJS_BYTECODE_CACHE });
  }
}

export function ensureLachoJsApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_APP,
    wasmPath: APP_DYN_WASM,
    watchRelPaths: ["routes.js"],
  });
}

export function ensureLachoJsSpaApp() {
  const distDir = path.join(FIXTURE_SPA_APP, "dist");
  mkdirSync(distDir, { recursive: true });
  const htmlPath = path.join(distDir, "index.html");
  const payload = "a".repeat(64 * 1024);
  const html = `<!doctype html><title>searchly-spa</title><!-- spa-payload --><pre>${payload}</pre>\n`;
  if (!existsSync(htmlPath) || statSync(htmlPath).size !== Buffer.byteLength(html)) {
    writeFileSync(htmlPath, html);
  }
  const nm = path.join(FIXTURE_SPA_APP, "node_modules");
  if (!existsSync(path.join(nm, "express"))) {
    if (existsSync(nm)) rmSync(nm, { recursive: true, force: true });
    symlinkSync(path.join(FIXTURE_APP, "node_modules"), nm);
  }
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_SPA_APP,
    wasmPath: SPA_APP_DYN_WASM,
    watchRelPaths: ["server.js", "dist/index.html"],
  });
}

export function ensureLachoJsHonoApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_HONO_APP,
    wasmPath: HONO_APP_DYN_WASM,
    watchRelPaths: ["app.js", "index.js"],
  });
}

export function ensureLachoJsFastifyApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_FASTIFY_APP,
    wasmPath: FASTIFY_APP_DYN_WASM,
    watchRelPaths: ["app.js", "index.js"],
  });
}

export function ensureLachoJsNuxtApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_NUXT_APP,
    wasmPath: NUXT_APP_DYN_WASM,
    watchRelPaths: [".output/server/index.mjs"],
  });
}

export function ensureLachoJsAstroApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_ASTRO_APP,
    wasmPath: ASTRO_APP_DYN_WASM,
    watchRelPaths: ["dist/server/entry.mjs"],
  });
}

export function ensureLachoJsKoaApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_KOA_APP,
    wasmPath: KOA_APP_DYN_WASM,
    watchRelPaths: ["app.js", "index.js"],
  });
}

export function ensureLachoJsSvelteKitApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_SVELTEKIT_APP,
    wasmPath: SVELTEKIT_APP_DYN_WASM,
    watchRelPaths: ["build/handler.js"],
  });
}

export function ensureLachoJsNestJsApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_NESTJS_APP,
    wasmPath: NESTJS_APP_DYN_WASM,
    watchRelPaths: ["dist/main.js"],
  });
}

export function ensureLachoJsRemixApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_REMIX_APP,
    wasmPath: REMIX_APP_DYN_WASM,
    watchRelPaths: ["index.js", "build/server/index.js"],
  });
}

export function ensureLachoJsNextExportApp() {
  ensureFixtureBuilt(FIXTURE_NEXT_EXPORT_APP, "out/index.html");
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_NEXT_EXPORT_APP,
    wasmPath: NEXT_EXPORT_APP_DYN_WASM,
    watchRelPaths: ["app/page.jsx", "app/about/page.jsx", "out/index.html"],
  });
}

export function ensureLachoJsNextPagesApp() {
  ensureFixtureBuilt(FIXTURE_NEXT_PAGES_APP, ".next/BUILD_ID");
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_NEXT_PAGES_APP,
    wasmPath: NEXT_PAGES_APP_DYN_WASM,
    watchRelPaths: ["server.js", "pages/index.js", "next.config.js", ".next/BUILD_ID"],
  });
}

export function ensureLachoJsNextAppApp() {
  ensureFixtureBuilt(FIXTURE_NEXT_APP_APP, ".next/BUILD_ID");
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_NEXT_APP_APP,
    wasmPath: NEXT_APP_APP_DYN_WASM,
    watchRelPaths: [
      "server.js",
      "app/page.jsx",
      "app/about/page.jsx",
      "public/dot.png",
      "next.config.js",
      ".next/BUILD_ID",
    ],
  });
}

export function ensureLachoJsNextAppStandalone() {
  ensureFixtureBuilt(FIXTURE_NEXT_APP_APP, ".next/standalone/server.js");
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_NEXT_APP_APP,
    wasmPath: NEXT_APP_STANDALONE_DYN_WASM,
    entry: path.join(FIXTURE_NEXT_APP_APP, ".next/standalone/server.js"),
    watchRelPaths: [
      "app/page.jsx",
      "app/about/page.jsx",
      "public/dot.png",
      "next.config.js",
      ".next/standalone/server.js",
    ],
  });
}

export function ensureLachoJsNodeCompatApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_NODE_COMPAT_APP,
    wasmPath: NODE_COMPAT_APP_DYN_WASM,
    watchRelPaths: [
      "index.js",
      "run-one.cjs",
      "node-test.cjs",
      "compat-http.cjs",
      "compat-net.cjs",
      "compat-domain.cjs",
      "compat-js-stream-socket.cjs",
    ],
  });
}

export function ensureLachoJsWebCryptoApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_WEBCRYPTO_APP,
    wasmPath: WEBCRYPTO_APP_DYN_WASM,
    watchRelPaths: ["index.js"],
  });
}

export function ensureLachoJsAsyncIoApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_ASYNC_IO_APP,
    wasmPath: ASYNC_IO_APP_DYN_WASM,
    watchRelPaths: ["index.js"],
  });
}

export function ensureLachoJsHttpBodyTypesApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_HTTP_BODY_TYPES_APP,
    wasmPath: HTTP_BODY_TYPES_APP_DYN_WASM,
    watchRelPaths: ["index.js"],
  });
}

export function ensureLachoJsHeadersOauthApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_HEADERS_OAUTH_APP,
    wasmPath: HEADERS_OAUTH_APP_DYN_WASM,
    watchRelPaths: ["index.js"],
  });
}

export function ensureLachoJsBindArenaReproApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_BIND_ARENA_REPRO_APP,
    wasmPath: BIND_ARENA_REPRO_APP_DYN_WASM,
    watchRelPaths: ["index.js"],
  });
}

export function ensureLachoJsBootObjectTrapApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_BOOT_OBJECT_TRAP_APP,
    wasmPath: BOOT_OBJECT_TRAP_APP_DYN_WASM,
    watchRelPaths: ["index.js", "eager-null.js"],
  });
}

export function ensureLachoJsBootThrowNullApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_BOOT_THROW_NULL_APP,
    wasmPath: BOOT_THROW_NULL_APP_DYN_WASM,
    watchRelPaths: ["index.js"],
  });
}

export function ensureLachoJsBootRejectNullApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_BOOT_REJECT_NULL_APP,
    wasmPath: BOOT_REJECT_NULL_APP_DYN_WASM,
    watchRelPaths: ["index.js"],
  });
}

export function ensureLachoJsBootUnhandledRejectApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_BOOT_UNHANDLED_REJECT_APP,
    wasmPath: BOOT_UNHANDLED_REJECT_APP_DYN_WASM,
    watchRelPaths: ["index.js"],
  });
}

export function ensureLachoJsBootAsyncThrowApp() {
  ensureLachoJsAppFor({
    fixtureDir: FIXTURE_BOOT_ASYNC_THROW_APP,
    wasmPath: BOOT_ASYNC_THROW_APP_DYN_WASM,
    watchRelPaths: ["index.js"],
  });
}

export function ensureStaticWebServerBinary() {
  const version = "2.44.0";
  const cacheDir = path.join(ROOT, ".toolchain", "test-bin");
  const target = resolveSwsTarget();
  const archiveName = `static-web-server-v${version}-${target}.tar.gz`;
  const archivePath = path.join(cacheDir, archiveName);
  const extractDir = path.join(cacheDir, `static-web-server-v${version}-${target}`);
  const binPath = path.join(extractDir, "static-web-server");
  if (existsSync(binPath)) {
    return binPath;
  }
  const checksum = resolveSwsChecksum(target);
  execFileSync("bash", ["-lc", `mkdir -p ${shellQuote(cacheDir)}`], { stdio: "inherit" });
  if (!existsSync(archivePath)) {
    execFileSync("curl", [
      "-fsSL",
      "-o",
      archivePath,
      `https://github.com/static-web-server/static-web-server/releases/download/v${version}/${archiveName}`,
    ], { stdio: "inherit" });
  }
  execFileSync("bash", [
    "-lc",
    `echo "${checksum}  ${archivePath}" | ${process.platform === "darwin" ? "shasum -a 256 -c" : "sha256sum -c"}`,
  ], { stdio: "inherit" });
  execFileSync("tar", ["-xzf", archivePath, "-C", cacheDir], { stdio: "inherit" });
  return binPath;
}

function resolveSwsTarget() {
  if (process.platform === "darwin" && process.arch === "arm64") return "aarch64-apple-darwin";
  if (process.platform === "darwin" && process.arch === "x64") return "x86_64-apple-darwin";
  if (process.platform === "linux" && process.arch === "x64") return "x86_64-unknown-linux-musl";
  if (process.platform === "linux" && process.arch === "arm64") return "aarch64-unknown-linux-musl";
  throw new Error(`unsupported platform for SWS integration tests: ${process.platform}/${process.arch}`);
}

function resolveSwsChecksum(target) {
  const checksums = {
    "aarch64-apple-darwin": "5f22e1d0072a0f5bf8bb32468885d6ba7bc9df470d37f16bdd71f9697832964f",
    "x86_64-apple-darwin": "484708863fa0fa39fbfe1a46d99c3671f46c72862dff724da2b480cdc79ced1b",
    "x86_64-unknown-linux-musl": "804bc0c31c78385ac04e9a36f3c2aa3d3170eb77d66807c2a1660c56b2026bb1",
    "aarch64-unknown-linux-musl": "e9d6bd0b05dea441028eb4e690249ab585d711b311646bf9f420fcea01449670",
  };
  const checksum = checksums[target];
  if (!checksum) throw new Error(`missing SWS checksum for ${target}`);
  return checksum;
}

function shellQuote(value) {
  return `'${String(value).replace(/'/g, `'\\''`)}'`;
}

function findOnPath(name) {
  const dirs = (process.env.PATH ?? "").split(path.delimiter).filter(Boolean);
  for (const dir of dirs) {
    const candidate = path.join(dir, name);
    if (existsSync(candidate)) {
      try {
        if (statSync(candidate).mode & 0o111) return candidate;
      } catch {
        /* ignore */
      }
    }
  }
  return null;
}

export function ensureBenchBinary() {
  const bin = path.join(ROOT, "bench/target/release/bench");
  if (isArtifactStale(bin, [path.join(ROOT, "bench")])) {
    run("cargo", ["build", "--release"], path.join(ROOT, "bench"));
  }
  return bin;
}
