import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { ensureLachoJsKoaApp } from "../harness/build.mjs";
import { KOA_APP_DYN_WASM } from "../harness/paths.mjs";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, jsonRequest, startJavyHost } from "../harness/stack.mjs";

describe("javy koa on lacho-host", () => {
  const appId = "javy-koa";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-koa");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      wasmPath: KOA_APP_DYN_WASM,
      ensureApp: ensureLachoJsKoaApp,
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET / returns fixture banner", async () => {
    const res = await fetch(appUrl(appId, "/"));
    assert.equal(res.status, 200);
    assert.equal(await res.text(), "lacho koa fixture");
  });

  it("GET /api/health returns JSON", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/health"));
    assert.equal(body.ok, true);
    assert.equal(body.fixture, "koa-app");
    assert.equal(body.framework, "koa");
  });

  it("GET /api/echo reads query string", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/echo?msg=wasm"));
    assert.equal(body.echo, "wasm");
  });

  it("POST /api/echo parses JSON body", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/echo"), {
      method: "POST",
      body: { title: "from-koa-wasm" },
    });
    assert.deepEqual(body.received, { title: "from-koa-wasm" });
  });
});
