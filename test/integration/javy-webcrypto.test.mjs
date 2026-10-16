import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { ensureLachoJsWebCryptoApp } from "../harness/build.mjs";
import { WEBCRYPTO_APP_DYN_WASM } from "../harness/paths.mjs";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, jsonRequest, startJavyHost } from "../harness/stack.mjs";

describe("javy web crypto on lacho-host", () => {
  const appId = "javy-webcrypto";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-webcrypto");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      wasmPath: WEBCRYPTO_APP_DYN_WASM,
      ensureApp: ensureLachoJsWebCryptoApp,
      addons: [],
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET /api/pbkdf2 runs 10000 SHA-512 rounds on the Rust plugin", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/pbkdf2"));
    assert.equal(body.sha512, createHash("sha512").update("abc").digest("hex"));
    assert.equal(
      body.key,
      "72629a41b076e588fba8c71ca37fadc9acdc8e7321b9cb4ea55fd0bf9fe8ed72",
    );
  });

  it("GET /api/crypto uses randomUUID, getRandomValues, and subtle.digest", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/crypto"));
    assert.match(
      body.uuid,
      /^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/,
    );
    assert.equal(Array.isArray(body.random), true);
    assert.equal(body.random.length, 16);
    assert.ok(body.random.some((n) => n !== 0), "getRandomValues should not be all zeros");
    assert.notDeepEqual(body.random, body.random2, "two OS draws should not be identical");
    assert.equal(body.sha256, createHash("sha256").update("lacho").digest("hex"));
  });

  it("GET /api/clone uses structuredClone on a Date (Javy, not Node)", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/clone"));
    assert.equal(body.isDate, true, body.error);
    assert.equal(body.iso, "2026-08-22T12:00:00.000Z");
    assert.equal(body.sameRef, false);
    assert.equal(body.originalToken, "tok");
    assert.equal(body.clonedToken, null);
  });

  it("GET /api/wasm-add runs a guest WebAssembly.Instance", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/wasm-add"));
    assert.equal(body.sum, 42, body.error);
    assert.equal(body.hasCompile, true);
  });

  it("GET /api/wasm-bindgen-string keeps JS memory writes across buffer getter", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/wasm-bindgen-string"));
    assert.equal(body.ptr, 64, body.error);
    assert.equal(body.len, 5, body.error);
    assert.equal(body.text, "hello", body.error);
  });

  it("GET /api/wasm-bindgen-bool maps JS true to wasm i32 1", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/wasm-bindgen-bool"));
    assert.equal(body.obj, 1, body.error);
    assert.equal(body.nul, 0, body.error);
    assert.equal(body.str, 0, body.error);
  });

  it("GET /api/readonly-search-params constructs Next ReadonlyURLSearchParams", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/readonly-search-params"));
    assert.equal(body.a, "1", body.error);
    assert.equal(body.b, "2", body.error);
    assert.equal(body.c, "3", body.error);
  });

  it("GET /api/btoa HMAC-SHA256 signature is 44 latin1 base64 chars", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/btoa"));
    assert.equal(body.length, 44, body.error);
    assert.equal(body.endsWithPad, true);
    assert.equal(body.verified, true);
  });

  it("signin Set-Cookie then callback Cookie verifies (host HTTP)", async () => {
    const state = "oauth-state-abc123";
    const signin = await fetch(appUrl(appId, `/api/signin?state=${state}`), {
      redirect: "manual",
    });
    assert.equal(signin.status, 302, await signin.text());
    const cookies = typeof signin.headers.getSetCookie === "function"
      ? signin.headers.getSetCookie()
      : [signin.headers.get("set-cookie")].filter(Boolean);
    const stateCookie = cookies.find((c) => /^state=/.test(c));
    assert.ok(stateCookie, `missing state Set-Cookie: ${JSON.stringify(cookies)}`);
    const cookieHeader = stateCookie.split(";", 1)[0];

    const callback = await fetch(appUrl(appId, `/api/callback?state=${state}`), {
      headers: { cookie: cookieHeader },
    });
    const body = await callback.json();
    assert.equal(callback.status, 200, JSON.stringify(body));
    assert.deepEqual(body, { ok: true, state });
  });
});
