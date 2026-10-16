import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import {
  ensureLachoJsBootObjectTrapApp,
  ensureLachoJsBootThrowNullApp,
  ensureLachoJsBootRejectNullApp,
  ensureLachoJsBootUnhandledRejectApp,
  ensureLachoJsBootAsyncThrowApp,
} from "../harness/build.mjs";
import {
  BOOT_OBJECT_TRAP_APP_DYN_WASM,
  BOOT_THROW_NULL_APP_DYN_WASM,
  BOOT_REJECT_NULL_APP_DYN_WASM,
  BOOT_UNHANDLED_REJECT_APP_DYN_WASM,
  BOOT_ASYNC_THROW_APP_DYN_WASM,
} from "../harness/paths.mjs";
import { appDurableDir, prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, startJavyHost } from "../harness/stack.mjs";

function assertNoUnexplainedTrap(ndjson) {
  assert.match(ndjson, /\[lacho-js\] shims=gopn-34/);
  assert.match(ndjson, /\[lacho-js\] uncaught during boot:/);
  assert.doesNotMatch(ndjson, /javy boot trap:/);
  assert.doesNotMatch(ndjson, /wasm `unreachable`/);
}

describe("javy boot Object.getPrototypeOf(null) is a JS error, not a wasm trap", () => {
  const appId = "javy-boot-object-trap";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-boot-object-trap");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      wasmPath: BOOT_OBJECT_TRAP_APP_DYN_WASM,
      ensureApp: ensureLachoJsBootObjectTrapApp,
      addons: [],
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET / returns boot-failed JSON with a JS stack", async () => {
    const res = await fetch(appUrl(appId, "/"));
    const text = await res.text();
    assert.equal(res.status, 500, text);
    assert.doesNotMatch(text, /unreachable/);
    const body = JSON.parse(text);
    assert.equal(body.error, "boot failed");
    assert.match(String(body.detail), /uncaught/);
    assert.match(String(body.detail), /getPrototypeOf/);
  });

  it("logs.ndjson has the JS stack instead of a lone null + wasm dump", async () => {
    const ndjson = readFileSync(path.join(appDurableDir(appId), "logs.ndjson"), "utf8");
    assertNoUnexplainedTrap(ndjson);
    assert.match(ndjson, /getPrototypeOf/);
  });
});

describe("javy boot throw null is a JS error, not a wasm trap", () => {
  const appId = "javy-boot-throw-null";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-boot-throw-null");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      wasmPath: BOOT_THROW_NULL_APP_DYN_WASM,
      ensureApp: ensureLachoJsBootThrowNullApp,
      addons: [],
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET / returns boot-failed JSON naming the thrown null", async () => {
    const res = await fetch(appUrl(appId, "/"));
    const text = await res.text();
    assert.equal(res.status, 500, text);
    assert.doesNotMatch(text, /unreachable/);
    const body = JSON.parse(text);
    assert.equal(body.error, "boot failed");
    assert.match(String(body.detail), /uncaught/);
    assert.match(String(body.detail), /thrown null/);
  });

  it("logs.ndjson has the uncaught reason instead of a lone null + wasm dump", async () => {
    const ndjson = readFileSync(path.join(appDurableDir(appId), "logs.ndjson"), "utf8");
    assertNoUnexplainedTrap(ndjson);
    assert.match(ndjson, /thrown null/);
  });
});

describe("javy boot Promise.reject(null) has null-rejection trap diagnostics", () => {
  const appId = "javy-boot-reject-null";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-boot-reject-null");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      wasmPath: BOOT_REJECT_NULL_APP_DYN_WASM,
      ensureApp: ensureLachoJsBootRejectNullApp,
      addons: [],
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET / returns boot-failed JSON naming the thrown null", async () => {
    const res = await fetch(appUrl(appId, "/"));
    const text = await res.text();
    assert.equal(res.status, 500, text);
    assert.doesNotMatch(text, /unreachable/);
    const body = JSON.parse(text);
    assert.equal(body.error, "boot failed");
    assert.match(String(body.detail), /uncaught/);
  });

  it("logs.ndjson captures the null-rejection trap stack trace", async () => {
    const ndjson = readFileSync(path.join(appDurableDir(appId), "logs.ndjson"), "utf8");
    assert.match(ndjson, /null-rejection trap/);
    assert.match(ndjson, /Promise\.reject\(null\)/);
  });
});

describe("javy boot unhandled Promise.reject(Error) keeps the original message", () => {
  const appId = "javy-boot-unhandled-reject";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-boot-unhandled-reject");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      wasmPath: BOOT_UNHANDLED_REJECT_APP_DYN_WASM,
      ensureApp: ensureLachoJsBootUnhandledRejectApp,
      addons: [],
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET / returns boot-failed JSON with the original Error", async () => {
    const res = await fetch(appUrl(appId, "/"));
    const text = await res.text();
    assert.equal(res.status, 500, text);
    assert.doesNotMatch(text, /unreachable/);
    const body = JSON.parse(text);
    assert.equal(body.error, "boot failed");
    assert.match(String(body.detail), /unique-unhandled-reject-xyz/);
  });

  it("logs.ndjson has unhandledRejection with the original Error", async () => {
    const ndjson = readFileSync(path.join(appDurableDir(appId), "logs.ndjson"), "utf8");
    assert.match(ndjson, /unhandledRejection/);
    assert.match(ndjson, /unique-unhandled-reject-xyz/);
    assert.doesNotMatch(ndjson, /wasm `unreachable`/);
  });
});

describe("javy boot awaited async throw keeps the original Error", () => {
  const appId = "javy-boot-async-throw";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-boot-async-throw");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      wasmPath: BOOT_ASYNC_THROW_APP_DYN_WASM,
      ensureApp: ensureLachoJsBootAsyncThrowApp,
      addons: [],
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET / returns boot-failed JSON with the original Error", async () => {
    const res = await fetch(appUrl(appId, "/"));
    const text = await res.text();
    assert.equal(res.status, 500, text);
    assert.doesNotMatch(text, /unreachable/);
    const body = JSON.parse(text);
    assert.equal(body.error, "boot failed");
    assert.match(String(body.detail), /unique-async-throw-xyz/);
  });

  it("logs.ndjson has the original Error instead of a wasm dump", async () => {
    const ndjson = readFileSync(path.join(appDurableDir(appId), "logs.ndjson"), "utf8");
    assert.match(ndjson, /unique-async-throw-xyz/);
    assert.doesNotMatch(ndjson, /wasm `unreachable`/);
  });
});

