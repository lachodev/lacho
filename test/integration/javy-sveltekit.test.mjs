import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { ensureLachoJsSvelteKitApp } from "../harness/build.mjs";
import { SVELTEKIT_APP_DYN_WASM } from "../harness/paths.mjs";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, jsonRequest, startJavyHost } from "../harness/stack.mjs";

describe("javy sveltekit on lacho-host", () => {
  const appId = "javy-sveltekit";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-sveltekit");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      wasmPath: SVELTEKIT_APP_DYN_WASM,
      ensureApp: ensureLachoJsSvelteKitApp,
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET / returns SSR HTML", async () => {
    const res = await fetch(appUrl(appId, "/"));
    assert.equal(res.status, 200);
    const html = await res.text();
    assert.match(html, /SvelteKit on Lacho/);
    assert.match(html, /fixture=sveltekit-coverage/);
  });

  it("GET /api/health returns JSON", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/health"));
    assert.equal(body.ok, true);
    assert.equal(body.fixture, "sveltekit-coverage");
    assert.equal(body.framework, "sveltekit");
  });

  it("GET /api/echo reads query string", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/echo?msg=wasm"));
    assert.equal(body.echo, "wasm");
  });

  it("POST /api/echo parses JSON body", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/echo"), {
      method: "POST",
      body: { title: "from-sveltekit-wasm" },
    });
    assert.deepEqual(body.received, { title: "from-sveltekit-wasm" });
  });
});
