import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { ensureLachoJsHeadersOauthApp } from "../harness/build.mjs";
import { HEADERS_OAUTH_APP_DYN_WASM } from "../harness/paths.mjs";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, startJavyHost } from "../harness/stack.mjs";

const TOKEN = "Bearer ghu_live_xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx";

describe("javy Headers + fetch Authorization (Nuxt proto forEach)", () => {
  const appId = "javy-headers-oauth";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-headers-oauth");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      wasmPath: HEADERS_OAUTH_APP_DYN_WASM,
      ensureApp: ensureLachoJsHeadersOauthApp,
      addons: [],
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  async function getJson(p) {
    const res = await fetch(appUrl(appId, p));
    const text = await res.text();
    let body;
    try {
      body = JSON.parse(text);
    } catch {
      body = { parseError: text };
    }
    return { status: res.status, body, text };
  }

  it("GET /health is up", async () => {
    const got = await getJson("/health");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.equal(got.body.ok, true);
  });

  it("new Headers({authorization}) survives Object.prototype.forEach", async () => {
    const got = await getJson("/headers-ctor");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.equal(got.body.authorization, TOKEN);
    assert.equal(got.body.userAgent, "better-auth");
    assert.equal(got.body.accept, "application/json");
  });

  it("new Headers still fills when proto forEach throws", async () => {
    const got = await getJson("/headers-ctor-throw");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.equal(got.body.authorization, TOKEN);
    assert.equal(got.body.userAgent, "better-auth");
  });

  it("fetch(url, {headers: Headers}) keeps Bearer after proto forEach", async () => {
    const got = await getJson("/github-user");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.equal(got.body.ctorAuth, TOKEN);
    assert.equal(got.body.echoStatus, 200);
    assert.equal(got.body.echoAuth, TOKEN);
    assert.equal(got.body.echoUa, "better-auth");
    assert.equal(got.body.authLen, TOKEN.length);
    assert.notEqual(got.body.authLen, 0);
  });

  it("same fetch without proto forEach still forwards Authorization", async () => {
    const got = await getJson("/github-user-plain");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.equal(got.body.echoAuth, TOKEN);
    assert.equal(got.body.echoUa, "better-auth");
  });

  it("better-fetch context spread keeps Authorization", async () => {
    const got = await getJson("/github-user-context");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.equal(got.body.echoAuth, TOKEN);
    assert.equal(got.body.echoUa, "better-auth");
    assert.equal(got.body.authLen, TOKEN.length);
  });

  it("fetch(URL, {headers}) keeps Authorization", async () => {
    const got = await getJson("/github-user-url");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.equal(got.body.echoAuth, TOKEN);
  });

  it("loopback 127.0.0.1:PORT/echo sees Authorization", async () => {
    const got = await getJson("/github-user-127");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.equal(got.body.echoAuth, TOKEN);
    assert.equal(got.body.authLen, TOKEN.length);
  });

  it("empty Headers does not invent Authorization", async () => {
    const got = await getJson("/github-user-empty");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.equal(got.body.echoAuth, "");
    assert.equal(got.body.invented, false);
  });

  it("Headers from pair list keeps Authorization under proto forEach", async () => {
    const got = await getJson("/github-user-pairs");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.equal(got.body.echoAuth, TOKEN);
  });

  it("Headers copied from Headers keeps Authorization under proto forEach", async () => {
    const got = await getJson("/github-user-copy");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.equal(got.body.echoAuth, TOKEN);
  });

  it("Javy host-mock serialize keeps Bearer on api.github.com/user", async () => {
    const got = await getJson("/github-host-mock");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.equal(got.body.id, 583231);
    assert.equal(got.body.seenAuth, TOKEN);
    assert.equal(got.body.seenUa, "better-auth");
    assert.equal(got.body.authLen, TOKEN.length);
    assert.ok(got.body.keys.includes("authorization"), String(got.body.keys));
  });

  it("host log has no guest empty-response or write_response failure", async () => {
    const log = readFileSync(path.join(workDir, "host.log"), "utf8");
    assert.doesNotMatch(log, /write_response failed/);
    assert.doesNotMatch(log, /guest returned empty response/);
  });
});
