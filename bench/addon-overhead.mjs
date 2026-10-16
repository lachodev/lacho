#!/usr/bin/env node
/**
 * A/B measurement of the fixed per-app cost of a sibling WASM addon.
 *
 * Both runs use the exact same Hono artifact and host binary. The host loads
 * the addon module in both runs; only the per-app policy differs. The route
 * never calls SQLite, so the RSS delta isolates instance/heap overhead rather
 * than database pages or query results.
 *
 * Usage:
 *   node addon-overhead.mjs --apps 1000 --rounds 2
 */
import { execFileSync } from "node:child_process";
import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { randomUUID } from "node:crypto";

const HERE = path.dirname(fileURLToPath(import.meta.url));
const HARNESS = path.join(HERE, "../test/harness");
const harnessUrl = (name) => pathToFileURL(path.join(HARNESS, name)).href;

const { ensureLachoJsHonoApp } = await import(harnessUrl("build.mjs"));
const { HONO_APP_DYN_WASM, HOST_URL } = await import(harnessUrl("paths.mjs"));
const {
  cleanAppDurable,
  prepareWorkDir,
  sleep,
  writeHostConfig,
} = await import(harnessUrl("process.mjs"));
const { appUrl, startJavyHost } = await import(harnessUrl("stack.mjs"));

function parseArgs(argv) {
  const args = { apps: 1000, rounds: 2, concurrency: 24, skipBuild: false };
  for (let i = 0; i < argv.length; i++) {
    const next = () => argv[++i];
    switch (argv[i]) {
      case "--apps":
        args.apps = Number(next());
        break;
      case "--rounds":
        args.rounds = Number(next());
        break;
      case "--concurrency":
        args.concurrency = Number(next());
        break;
      case "--skip-build":
        args.skipBuild = true;
        break;
      case "-h":
      case "--help":
        console.log("node addon-overhead.mjs [--apps N] [--rounds N] [--concurrency N] [--skip-build]");
        process.exit(0);
        break;
      default:
        throw new Error(`unknown argument ${argv[i]}`);
    }
  }
  if (!Number.isInteger(args.apps) || args.apps < 1) throw new Error("--apps must be positive");
  if (!Number.isInteger(args.rounds) || args.rounds < 1) throw new Error("--rounds must be positive");
  return args;
}

function rssMb(pid) {
  const value = execFileSync("ps", ["-o", "rss=", "-p", String(pid)], {
    encoding: "utf8",
  }).trim();
  return Number(value) / 1024;
}

async function stableRssMb(pid) {
  const samples = [];
  for (let i = 0; i < 7; i++) {
    samples.push(rssMb(pid));
    await sleep(150);
  }
  samples.sort((a, b) => a - b);
  return samples[Math.floor(samples.length / 2)];
}

async function mapLimit(items, concurrency, fn) {
  let cursor = 0;
  const workers = Array.from({ length: Math.min(concurrency, items.length) }, async () => {
    while (cursor < items.length) {
      const index = cursor++;
      await fn(items[index], index);
    }
  });
  await Promise.all(workers);
}

async function deploy(appId, artifact, addons) {
  const form = new FormData();
  form.append("deploy_id", randomUUID());
  form.append("artifact", new Blob([artifact]), "app.wasm");
  let response = await fetch(`${HOST_URL}/v1/control/deploy/${appId}`, {
    method: "POST",
    body: form,
  });
  if (!response.ok) throw new Error(`deploy ${appId}: ${response.status} ${await response.text()}`);

  response = await fetch(`${HOST_URL}/v1/control/apps/${appId}/policy`, {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ addons }),
  });
  if (!response.ok) throw new Error(`policy ${appId}: ${response.status} ${await response.text()}`);
}

async function runCase(args, round, mode, artifact) {
  const prefix = `addon-r${round}-${mode}`;
  const appIds = Array.from({ length: args.apps }, (_, i) => `${prefix}-${i}`);
  for (const appId of appIds) cleanAppDurable(appId);

  const workDir = prepareWorkDir(prefix);
  const hostConfigPath = writeHostConfig(workDir, {
    warmMax: args.apps,
    idleBeforeSleep: "10m",
  });
  const host = await startJavyHost({
    logPath: path.join(workDir, "host.log"),
    hostConfigPath,
    wasmPath: HONO_APP_DYN_WASM,
    ensureApp: () => {},
  });

  try {
    const boot = await stableRssMb(host.pid);
    const addons = mode === "sqlite" ? [{ kind: "sqlite" }] : [];
    await mapLimit(appIds, args.concurrency, (appId) => deploy(appId, artifact, addons));
    const cold = await stableRssMb(host.pid);
    await mapLimit(appIds, args.concurrency, async (appId) => {
      const response = await fetch(appUrl(appId, "/api/health"));
      if (!response.ok) throw new Error(`wake ${appId}: ${response.status} ${await response.text()}`);
    });
    const warm = await stableRssMb(host.pid);
    return { mode, boot, cold, warm, warmDelta: warm - boot };
  } finally {
    host.kill();
    await sleep(250);
    host.kill9();
    for (const appId of appIds) cleanAppDurable(appId);
  }
}

function median(values) {
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.floor(sorted.length / 2)];
}

async function main() {
  const args = parseArgs(process.argv.slice(2));
  if (!args.skipBuild) ensureLachoJsHonoApp();
  const artifact = readFileSync(HONO_APP_DYN_WASM);
  const pairs = [];

  console.log(`=== sibling addon fixed-overhead A/B: ${args.apps} warm apps × ${args.rounds} rounds ===`);
  for (let round = 1; round <= args.rounds; round++) {
    // Reverse order each round to reduce systematic first/second-run bias.
    const modes = round % 2 === 1 ? ["none", "sqlite"] : ["sqlite", "none"];
    const results = {};
    for (const mode of modes) {
      process.stdout.write(`[round ${round}] ${mode}: `);
      results[mode] = await runCase(args, round, mode, artifact);
      console.log(`${results[mode].warm.toFixed(1)} MB RSS`);
    }
    const extraMb = results.sqlite.warmDelta - results.none.warmDelta;
    const extraKbPerApp = (extraMb * 1024) / args.apps;
    pairs.push({ round, ...results, extraMb, extraKbPerApp });
    console.log(
      `[round ${round}] sibling tax = ${extraMb.toFixed(1)} MB total = ${extraKbPerApp.toFixed(1)} KB/app`,
    );
  }

  const extraMb = median(pairs.map((pair) => pair.extraMb));
  const extraKbPerApp = median(pairs.map((pair) => pair.extraKbPerApp));
  console.log("\n=== Result ===");
  console.log(
    JSON.stringify(
      {
        apps: args.apps,
        rounds: pairs,
        median_extra_rss_mb: Math.round(extraMb * 10) / 10,
        median_extra_rss_kb_per_app: Math.round(extraKbPerApp * 10) / 10,
        note:
          "Includes SQLite connection, allocator, WASI, and page-cache state; use addon-instance-overhead for separation machinery alone.",
      },
      null,
      2,
    ),
  );
}

main().catch((error) => {
  console.error(error);
  process.exit(1);
});
