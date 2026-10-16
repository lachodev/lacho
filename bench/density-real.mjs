#!/usr/bin/env node
/**
 * Real-app density benchmark for a laptop (or any single host).
 *
 * Builds framework fixtures → starts lacho-host → deploys N apps (cycling
 * frameworks, including Express+SQLite) via the host deploy API → measures RSS
 * warm vs idle → runs bench load with matching --path-cycle.
 *
 * Reuses test harness for host start / fixture builds only — this file
 * lives in bench (perf/density), not test.
 *
 * Usage (from bench):
 *   node density-real.mjs
 *   node density-real.mjs --apps 50 --frameworks express,hono,fastify
 *   node density-real.mjs --apps 20 --frameworks express --skip-load
 *
 * Prerequisites:
 *   - JS runtime built (npm run build:runtime in lacho-js)
 *   - for Nuxt/Astro/SvelteKit/Nest/Remix: fixture `npm install && npm run build`
 *     (or `node test/try-build.mjs <fixture>` in lacho-js)
 */
import { execFileSync } from "node:child_process";
import { existsSync, readFileSync, readdirSync, statSync } from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { randomUUID } from "node:crypto";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const TEST_HARNESS = path.join(HERE, "../test/harness");
const harnessUrl = (name) => pathToFileURL(path.join(TEST_HARNESS, name)).href;

const {
  ensureBenchBinary,
  ensureLachoJsApp,
  ensureLachoJsAstroApp,
  ensureLachoJsFastifyApp,
  ensureLachoJsHonoApp,
  ensureLachoJsKoaApp,
  ensureLachoJsNestJsApp,
  ensureLachoJsNuxtApp,
  ensureLachoJsRemixApp,
  ensureLachoJsSvelteKitApp,
  ensureLachoJsNextAppStandalone,
} = await import(harnessUrl("build.mjs"));
const {
  APP_DYN_WASM,
  ASTRO_APP_DYN_WASM,
  FASTIFY_APP_DYN_WASM,
  HONO_APP_DYN_WASM,
  HOST_URL,
  KOA_APP_DYN_WASM,
  NESTJS_APP_DYN_WASM,
  NUXT_APP_DYN_WASM,
  REMIX_APP_DYN_WASM,
  SVELTEKIT_APP_DYN_WASM,
  NEXT_APP_STANDALONE_DYN_WASM,
  HOST_DIR,
} = await import(harnessUrl("paths.mjs"));
const {
  cleanAppDurable,
  prepareWorkDir,
  sleep,
  writeHostConfig,
} = await import(harnessUrl("process.mjs"));
const { appUrl, startJavyHost } = await import(harnessUrl("stack.mjs"));

const CATALOG = {
  express: {
    name: "express",
    ensure: ensureLachoJsApp,
    wasm: APP_DYN_WASM,
    path: "/todos",
    sqlite: true,
  },
  hono: {
    name: "hono",
    ensure: ensureLachoJsHonoApp,
    wasm: HONO_APP_DYN_WASM,
    path: "/api/health",
    sqlite: false,
  },
  fastify: {
    name: "fastify",
    ensure: ensureLachoJsFastifyApp,
    wasm: FASTIFY_APP_DYN_WASM,
    path: "/api/health",
    sqlite: false,
  },
  koa: {
    name: "koa",
    ensure: ensureLachoJsKoaApp,
    wasm: KOA_APP_DYN_WASM,
    path: "/api/health",
    sqlite: false,
  },
  nuxt: {
    name: "nuxt",
    ensure: ensureLachoJsNuxtApp,
    wasm: NUXT_APP_DYN_WASM,
    path: "/api/health",
    sqlite: false,
  },
  astro: {
    name: "astro",
    ensure: ensureLachoJsAstroApp,
    wasm: ASTRO_APP_DYN_WASM,
    path: "/api/health",
    sqlite: false,
  },
  sveltekit: {
    name: "sveltekit",
    ensure: ensureLachoJsSvelteKitApp,
    wasm: SVELTEKIT_APP_DYN_WASM,
    path: "/api/health",
    sqlite: false,
  },
  nestjs: {
    name: "nestjs",
    ensure: ensureLachoJsNestJsApp,
    wasm: NESTJS_APP_DYN_WASM,
    path: "/api/health",
    sqlite: false,
  },
  remix: {
    name: "remix",
    ensure: ensureLachoJsRemixApp,
    wasm: REMIX_APP_DYN_WASM,
    path: "/api/health",
    sqlite: false,
  },
  "next-standalone": {
    name: "next-standalone",
    ensure: ensureLachoJsNextAppStandalone,
    wasm: NEXT_APP_STANDALONE_DYN_WASM,
    path: "/api/health",
    paths: ["/", "/about", "/posts/abc", "/api/health"],
    sqlite: false,
  },
};

const DEFAULT_FRAMEWORKS = ["express", "hono", "fastify", "koa"];

function parseArgs(argv) {
  const out = {
    apps: 48,
    frameworks: DEFAULT_FRAMEWORKS,
    prefix: "fx",
    idleMs: 20_000,
    warmMax: 2000,
    requests: 2_000,
    concurrency: 8,
    skipLoad: false,
    skipBuild: false,
    touchSqlite: true,
  };
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    const next = () => argv[++i];
    switch (a) {
      case "--apps":
        out.apps = Number(next());
        break;
      case "--frameworks":
        out.frameworks = next()
          .split(",")
          .map((s) => s.trim())
          .filter(Boolean);
        break;
      case "--prefix":
        out.prefix = next();
        break;
      case "--idle-ms":
        out.idleMs = Number(next());
        break;
      case "--warm-max":
        out.warmMax = Number(next());
        break;
      case "--requests":
        out.requests = Number(next());
        break;
      case "--concurrency":
        out.concurrency = Number(next());
        break;
      case "--skip-load":
        out.skipLoad = true;
        break;
      case "--skip-build":
        out.skipBuild = true;
        break;
      case "--no-touch-sqlite":
        out.touchSqlite = false;
        break;
      case "-h":
      case "--help":
        printHelp();
        process.exit(0);
        break;
      default:
        console.error(`Unknown arg: ${a}`);
        printHelp();
        process.exit(1);
    }
  }
  return out;
}

function printHelp() {
  console.log(`Usage: node density-real.mjs [options]

Options:
  --apps N              number of apps to deploy (default 48)
  --frameworks LIST     comma list from: ${Object.keys(CATALOG).join(",")}
                        (default ${DEFAULT_FRAMEWORKS.join(",")})
  --prefix NAME         app id prefix (default fx → fx-0, fx-1, …)
  --idle-ms MS          wait after touch before idle RSS (default 20000)
  --warm-max N          host warm_max (default 2000)
  --requests N          bench load requests (default 2000)
  --concurrency N       bench concurrency (default 8)
  --skip-load           deploy + RSS only
  --skip-build          assume wasm artifacts already built
  --no-touch-sqlite     skip POST /todos seed on express apps
`);
}

function rssMb(pid) {
  if (!pid) return null;
  try {
    const out = execFileSync("ps", ["-o", "rss=", "-p", String(pid)], {
      encoding: "utf8",
    }).trim();
    const kb = Number(out);
    if (!Number.isFinite(kb)) return null;
    return kb / 1024;
  } catch {
    return null;
  }
}

function durableDiskMb(prefix, apps) {
  const durableRoot = path.join(HOST_DIR, "data/apps");
  let total = 0;
  for (let i = 0; i < apps; i++) {
    total += dirBytes(path.join(durableRoot, "test-org", `${prefix}-${i}`));
  }
  return total / (1024 * 1024);
}

function dirBytes(dir) {
  if (!existsSync(dir)) return 0;
  let n = 0;
  const stack = [dir];
  while (stack.length) {
    const cur = stack.pop();
    for (const name of readdirSync(cur)) {
      const p = path.join(cur, name);
      const s = statSync(p);
      if (s.isDirectory()) stack.push(p);
      else n += s.size;
    }
  }
  return n;
}

async function deployWasm(appId, wasmPath) {
  const bytes = readFileSync(wasmPath);
  const fd = new FormData();
  fd.append("deploy_id", randomUUID());
  fd.append("artifact", new Blob([bytes]), "app.wasm");
  const res = await fetch(`${HOST_URL}/v1/control/deploy/${appId}`, {
    method: "POST",
    body: fd,
  });
  if (!res.ok) {
    throw new Error(`deploy ${appId} → ${res.status} ${await res.text()}`);
  }
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  for (const name of args.frameworks) {
    if (!CATALOG[name]) {
      console.error(`Unknown framework "${name}". Known: ${Object.keys(CATALOG).join(", ")}`);
      process.exit(1);
    }
  }

  const mix = args.frameworks.map((n) => CATALOG[n]);
  const pathCycle = mix
    .flatMap((f) => (Array.isArray(f.paths) && f.paths.length ? f.paths : [f.path]))
    .join(",");

  console.log("=== Lacho real-app density ===");
  console.log(
    `apps=${args.apps} frameworks=${args.frameworks.join(",")} prefix=${args.prefix}`,
  );

  if (!args.skipBuild) {
    console.log("\n[build] ensuring WASM artifacts…");
    for (const f of mix) {
      try {
        f.ensure();
      } catch (e) {
        console.error(
          `[build] failed ${f.name}: ${e.message}\n` +
            `  Hint: cd runtime/js && node test/try-build.mjs ${f.name === "express" ? "express-app" : f.name === "nuxt" ? "nuxt-coverage" : f.name === "astro" ? "astro-coverage" : f.name === "sveltekit" ? "sveltekit-coverage" : f.name === "nestjs" ? "nestjs-app" : f.name === "remix" ? "remix-coverage" : f.name + "-app"}`,
        );
        throw e;
      }
      const mb = statSync(f.wasm).size / (1024 * 1024);
      console.log(`  ${f.name}: ${mb.toFixed(2)} MB  (${f.wasm})`);
    }
  } else {
    for (const f of mix) {
      if (!existsSync(f.wasm)) {
        throw new Error(`missing ${f.wasm} (omit --skip-build)`);
      }
    }
  }

  const workDir = prepareWorkDir("density-real");
  const hostConfigPath = writeHostConfig(workDir, {
    warmMax: args.warmMax,
    idleBeforeSleep: "5s",
  });

  for (let i = 0; i < args.apps; i++) {
    cleanAppDurable(`${args.prefix}-${i}`);
  }

  console.log("\n[host] starting lacho-host…");
  const hostProc = await startJavyHost({
    logPath: path.join(workDir, "host.log"),
    hostConfigPath,
    wasmPath: mix[0].wasm,
    ensureApp: () => {},
    cpuCyclesMonthly: args.frameworks.includes("next-standalone")
      ? 5_000_000_000_000
      : undefined,
  });

  const bootRss = rssMb(hostProc.pid);
  console.log(`[host] pid=${hostProc.pid} boot RSS=${fmtMb(bootRss)}`);

  try {
    console.log(`\n[deploy] pushing ${args.apps} apps…`);
    const t0 = Date.now();
    for (let i = 0; i < args.apps; i++) {
      const fw = mix[i % mix.length];
      const appId = `${args.prefix}-${i}`;
      await deployWasm(appId, fw.wasm);
      if ((i + 1) % 10 === 0 || i + 1 === args.apps) {
        process.stdout.write(`  deployed ${i + 1}/${args.apps}\r`);
      }
    }
    console.log(
      `\n[deploy] done in ${((Date.now() - t0) / 1000).toFixed(1)}s  (no cold wake yet)`,
    );
    const afterDeployRss = rssMb(hostProc.pid);
    console.log(`[rss] after deploy (still cold) = ${fmtMb(afterDeployRss)}`);

    console.log("\n[touch] one request per app (cold wake + SQLite seed for express)…");
    const touchT0 = Date.now();
    let touchOk = 0;
    let touchErr = 0;
    for (let i = 0; i < args.apps; i++) {
      const fw = mix[i % mix.length];
      const appId = `${args.prefix}-${i}`;
      try {
        const res = await fetch(appUrl(appId, fw.path));
        if (!res.ok) throw new Error(`status ${res.status}`);
        if (args.touchSqlite && fw.sqlite) {
          await fetch(appUrl(appId, "/todos"), {
            method: "POST",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ title: `seed-${i}` }),
          });
        }
        touchOk++;
      } catch (e) {
        touchErr++;
        if (touchErr <= 5) {
          console.error(`  touch fail ${appId}: ${e.message}`);
        }
      }
    }
    console.log(
      `[touch] ok=${touchOk} err=${touchErr} in ${((Date.now() - touchT0) / 1000).toFixed(1)}s`,
    );
    const warmRss = rssMb(hostProc.pid);
    console.log(`[rss] after touch (warm set) = ${fmtMb(warmRss)}`);

    console.log(`\n[idle] waiting ${args.idleMs}ms for TTL eviction…`);
    await sleep(args.idleMs);
    const idleRss = rssMb(hostProc.pid);
    const diskMb = durableDiskMb(args.prefix, args.apps);
    console.log(`[rss] after idle = ${fmtMb(idleRss)}`);
    console.log(`[disk] durable dirs ≈ ${diskMb.toFixed(1)} MB (${(diskMb / args.apps).toFixed(2)} MB/app)`);

    if (bootRss != null && idleRss != null) {
      const delta = idleRss - bootRss;
      console.log(
        `[density] idle delta ≈ ${delta.toFixed(1)} MB for ${args.apps} apps` +
          ` (${((delta * 1024) / args.apps).toFixed(1)} KB/app RSS)`,
      );
    }
    if (bootRss != null && warmRss != null) {
      const delta = warmRss - bootRss;
      console.log(
        `[density] warm delta ≈ ${delta.toFixed(1)} MB` +
          ` (~${(delta / Math.min(args.apps, args.warmMax)).toFixed(2)} MB/warm slot)`,
      );
    }

    if (!args.skipLoad) {
      const benchBin = ensureBenchBinary();
      console.log("\n[load] bench…");
      const loadArgs = [
        "load",
        "--apps",
        String(args.apps),
        "--requests",
        String(args.requests),
        "--concurrency",
        String(args.concurrency),
        "--prefix",
        args.prefix,
        "--path-cycle",
        pathCycle,
        "--hot-frac",
        "0.1",
        "--hot-prob",
        "0.8",
      ];
      console.log(`  ${benchBin} ${loadArgs.join(" ")}`);
      execFileSync(benchBin, loadArgs, { stdio: "inherit" });
      console.log(`[rss] after load = ${fmtMb(rssMb(hostProc.pid))}`);
    }

    console.log("\n=== Summary ===");
    console.log(
      JSON.stringify(
        {
          apps: args.apps,
          frameworks: args.frameworks,
          pathCycle: pathCycle.split(","),
          rss_mb: {
            boot: round1(bootRss),
            after_deploy: round1(afterDeployRss),
            warm: round1(warmRss),
            idle: round1(idleRss),
          },
          durable_disk_mb: round1(diskMb),
          durable_disk_mb_per_app: round1(diskMb / args.apps),
        },
        null,
        2,
      ),
    );
  } finally {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  }
}

function fmtMb(v) {
  return v == null ? "?" : `${v.toFixed(1)} MB`;
}

function round1(v) {
  return v == null || Number.isNaN(v) ? null : Math.round(v * 10) / 10;
}

main().catch((e) => {
  console.error(e);
  process.exit(1);
});
