#!/usr/bin/env node
/**
 * Route-history density for the generated-handler Next path.
 *
 * One app. Measure host RSS after: one route, every route, repeated hot
 * routes. This is the Phase 2 gate script — it prints numbers; it does not
 * yet fail on growth (residency LRU is guest-side; host COW is still open).
 *
 *   node density-next-routes.mjs
 *   node density-next-routes.mjs --skip-build
 */
import { execFileSync } from "node:child_process";
import { existsSync, statSync } from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const TEST_HARNESS = path.join(HERE, "../test/harness");
const harnessUrl = (name) => pathToFileURL(path.join(TEST_HARNESS, name)).href;

const { ensureLachoJsNextAppStandalone } = await import(harnessUrl("build.mjs"));
const { NEXT_APP_STANDALONE_DYN_WASM } = await import(harnessUrl("paths.mjs"));
const { prepareWorkDir, sleep } = await import(harnessUrl("process.mjs"));
const { appUrl, startJavyHost } = await import(harnessUrl("stack.mjs"));

const APP_ID = "density-next-routes";
const ROUTES = ["/", "/about", "/posts/abc", "/api/health"];

function parseArgs(argv) {
  const out = { skipBuild: false, hotRepeats: 20 };
  for (let i = 0; i < argv.length; i++) {
    if (argv[i] === "--skip-build") out.skipBuild = true;
    else if (argv[i] === "--hot-repeats") out.hotRepeats = Number(argv[++i]);
  }
  return out;
}

function rssMb(pid) {
  if (!pid) return null;
  try {
    const out = execFileSync("ps", ["-o", "rss=", "-p", String(pid)], {
      encoding: "utf8",
    }).trim();
    const kb = Number(out);
    return Number.isFinite(kb) ? kb / 1024 : null;
  } catch {
    return null;
  }
}

async function hit(pathname) {
  const res = await fetch(appUrl(APP_ID, pathname), {
    signal: AbortSignal.timeout(120_000),
  });
  if (!res.ok) throw new Error(`${pathname} → ${res.status}`);
  await res.arrayBuffer();
}

const args = parseArgs(process.argv.slice(2));
if (!args.skipBuild) {
  console.log("[build] ensuring next standalone wasm…");
  ensureLachoJsNextAppStandalone();
} else if (!existsSync(NEXT_APP_STANDALONE_DYN_WASM)) {
  throw new Error(`missing ${NEXT_APP_STANDALONE_DYN_WASM}`);
}
console.log(
  `[build] wasm=${(statSync(NEXT_APP_STANDALONE_DYN_WASM).size / (1024 * 1024)).toFixed(2)} MB`,
);

const workDir = prepareWorkDir("density-next-routes");
const hostProc = await startJavyHost({
  appId: APP_ID,
  logPath: path.join(workDir, "host.log"),
  ensureApp: () => {},
  wasmPath: NEXT_APP_STANDALONE_DYN_WASM,
  cpuCyclesMonthly: 5_000_000_000_000,
});

const summary = {
  wasm_mb: Math.round((statSync(NEXT_APP_STANDALONE_DYN_WASM).size / (1024 * 1024)) * 10) / 10,
  rss_mb: {},
};

try {
  const boot = rssMb(hostProc.pid);
  summary.rss_mb.boot = boot;
  console.log(`[rss] boot = ${boot == null ? "?" : boot.toFixed(1)} MB`);

  await hit("/api/health");
  const one = rssMb(hostProc.pid);
  summary.rss_mb.one_route = one;
  console.log(`[rss] after one route (/api/health) = ${one == null ? "?" : one.toFixed(1)} MB`);

  for (const p of ROUTES) await hit(p);
  const all = rssMb(hostProc.pid);
  summary.rss_mb.every_route = all;
  console.log(`[rss] after every route = ${all == null ? "?" : all.toFixed(1)} MB`);

  for (let i = 0; i < args.hotRepeats; i++) await hit("/api/health");
  const hot = rssMb(hostProc.pid);
  summary.rss_mb.hot_repeats = hot;
  console.log(
    `[rss] after ${args.hotRepeats}× /api/health = ${hot == null ? "?" : hot.toFixed(1)} MB`,
  );

  if (one != null && all != null) {
    summary.route_history_delta_mb = Math.round((all - one) * 10) / 10;
    console.log(`[density] every-route − one-route = ${summary.route_history_delta_mb} MB`);
  }

  console.log("\n=== Summary ===");
  console.log(JSON.stringify(summary, null, 2));
} finally {
  hostProc?.kill();
  await sleep(300);
  hostProc?.kill9();
}
