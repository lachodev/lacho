import assert from "node:assert/strict";
import path from "node:path";
import { statSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, startJavyHost } from "../harness/stack.mjs";
import { JS_DIR } from "../harness/paths.mjs";

async function buildSnapshot(appDir, workDir, outWasm) {
  console.log(`\n[build] building snapshot for ${appDir}...`);
  execFileSync("node", ["build.mjs", `--app-dir=${appDir}`, `--work-dir=${workDir}`], {
    cwd: JS_DIR,
    stdio: "inherit",
  });
  const size = statSync(outWasm).size;
  console.log(`[build] ${path.basename(outWasm)} size: ${(size / 1024 / 1024).toFixed(2)} MB`);
  return size;
}

async function measureColdWake(appId, wasmPath, testPath = "/") {
  const workDir = prepareWorkDir(appId);
  console.log(`[test] starting lacho-host for ${appId}...`);
  const hostProc = await startJavyHost({
    appId,
    logPath: path.join(workDir, "host.log"),
    wasmPath,
    ensureApp: () => {}, // We already built it
  });

  try {
    const url = appUrl(appId, testPath);
    console.log(`[test] sending cold request to ${url}...`);
    const res = await fetch(url);
    const wakeMicros = res.headers.get("x-lacho-wake-micros");
    const wakeMs = (parseInt(wakeMicros, 10) / 1000).toFixed(2);
    console.log(`[test] ${appId} cold wake: ${wakeMs} ms`);
    return parseFloat(wakeMs);
  } finally {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  }
}

async function run() {
  console.log("=== Framework Snapshot Scaling Benchmark ===");
  
  // 1. Build and test Hono (small)
  const honoDir = "test/fixtures/hono-app";
  const honoWork = "dist/hono-app";
  const honoWasm = path.join(JS_DIR, honoWork, "app.wasm");
  const honoSize = await buildSnapshot(honoDir, honoWork, honoWasm);
  const honoWake1 = await measureColdWake("bench-hono", honoWasm, "/api/health");
  const honoWake2 = await measureColdWake("bench-hono", honoWasm, "/api/health");

  // 2. Build and test Nuxt (large)
  const nuxtDir = "test/fixtures/nuxt-coverage";
  const nuxtWork = "dist/nuxt-coverage";
  const nuxtWasm = path.join(JS_DIR, nuxtWork, "app.wasm");
  const nuxtSize = await buildSnapshot(nuxtDir, nuxtWork, nuxtWasm);
  const nuxtWake1 = await measureColdWake("bench-nuxt", nuxtWasm, "/api/health");
  const nuxtWake2 = await measureColdWake("bench-nuxt", nuxtWasm, "/api/health");

  console.log("\n=== Results ===");
  console.log(`Hono: ${(honoSize / 1024 / 1024).toFixed(2)} MB snapshot -> Pass 1: ${honoWake1.toFixed(2)} ms | Pass 2: ${honoWake2.toFixed(2)} ms`);
  console.log(`Nuxt: ${(nuxtSize / 1024 / 1024).toFixed(2)} MB snapshot -> Pass 1: ${nuxtWake1.toFixed(2)} ms | Pass 2: ${nuxtWake2.toFixed(2)} ms`);
}

run().catch(console.error);
