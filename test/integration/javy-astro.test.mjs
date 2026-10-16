import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, startJavyHost } from "../harness/stack.mjs";
import { ensureLachoJsAstroApp } from "../harness/build.mjs";
import { ASTRO_APP_DYN_WASM } from "../harness/paths.mjs";

describe("javy astro on lacho-host", () => {
  const appId = "javy-astro";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-astro");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      ensureApp: ensureLachoJsAstroApp,
      wasmPath: ASTRO_APP_DYN_WASM,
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
    assert.match(html, /Astro on Lacho/);
    assert.match(html, /fixture=astro-coverage/);
  });

  it("GET /api/health returns 200 OK", async () => {
    const res = await fetch(appUrl(appId, "/api/health"));
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.equal(body.ok, true);
    assert.equal(body.fixture, "astro-coverage");
  });

  it("POST /api/echo parses JSON body", async () => {
    const payload = { hello: "world", test: 123 };
    const res = await fetch(appUrl(appId, "/api/echo"), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(payload),
    });
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.deepEqual(body.echoed, payload);
  });
});
