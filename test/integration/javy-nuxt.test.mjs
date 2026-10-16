import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, startJavyHost } from "../harness/stack.mjs";
import { ensureLachoJsNuxtApp } from "../harness/build.mjs";
import { NUXT_APP_DYN_WASM } from "../harness/paths.mjs";

describe("javy nuxt on lacho-host", () => {
  const appId = "javy-nuxt";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-nuxt");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      ensureApp: ensureLachoJsNuxtApp,
      wasmPath: NUXT_APP_DYN_WASM,
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET /api/health returns 200 OK", async () => {
    const res = await fetch(appUrl(appId, "/api/health"));
    assert.equal(res.status, 200);
    
    // We expect the JSON payload from the Nuxt health API
    const body = await res.json();
    assert.equal(body.ok, true);
    assert.equal(body.fixture, "nuxt-coverage");
  });

  it("POST /api/echo parses JSON body", async () => {
    const payload = { hello: "world", test: 123 };
    const res = await fetch(appUrl(appId, "/api/echo"), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(payload)
    });
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.deepEqual(body.echoed, payload);
  });

  it("POST /api/jwt signs a token", async () => {
    const res = await fetch(appUrl(appId, "/api/jwt"), {
      method: "POST",
    });
    assert.equal(res.status, 200);
    const bodyStr = await res.text();
    let body;
    try {
      body = JSON.parse(bodyStr);
    } catch (e) {
      assert.fail(`Response was not JSON: ${res.status}\n${bodyStr}`);
    }
    assert.equal(body.ok, true, body.error + (body.stack ? "\n" + body.stack : ""));
    assert.ok(body.token);
  });

  it("POST /api/bcrypt hashes and compares", async () => {
    const res = await fetch(appUrl(appId, "/api/bcrypt"), {
      method: "POST",
      headers: { "accept": "application/json" }
    });
    const bodyStr = await res.text();
    assert.equal(res.status, 200, `Expected 200 OK, got ${res.status}: ${bodyStr}`);
    const body = JSON.parse(bodyStr);
    assert.equal(body.ok, true, body.error + (body.stack ? "\n" + body.stack : ""));
    assert.ok(body.hash);
    assert.equal(body.match, true);
  });

  it("POST /api/fk-flow: insert user then todo with FK reference succeeds", async () => {
    const res = await fetch(appUrl(appId, "/api/fk-flow"), {
      method: "POST",
      headers: { "accept": "application/json" }
    });
    const bodyStr = await res.text();
    assert.equal(res.status, 200, `FK flow got ${res.status}: ${bodyStr}`);
    const body = JSON.parse(bodyStr);
    assert.equal(body.ok, true, `FK flow failed: ${body.error}\n${body.stack}`);
    assert.ok(body.user?.id, "user should have id");
    assert.ok(body.todo?.user_id, "todo should have user_id");
    assert.equal(body.todo.user_id, body.user.id, "todo.user_id must match user.id");
  });
});
