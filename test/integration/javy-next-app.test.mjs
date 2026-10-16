import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, startJavyHost } from "../harness/stack.mjs";
import { ensureLachoJsNextAppApp } from "../harness/build.mjs";
import { NEXT_APP_APP_DYN_WASM } from "../harness/paths.mjs";

describe("javy next app on lacho-host", { concurrency: false }, () => {
  const appId = "javy-next-app";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-next-app");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      ensureApp: ensureLachoJsNextAppApp,
      wasmPath: NEXT_APP_APP_DYN_WASM,
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET / returns RSC HTML with headers()", async () => {
    const res = await fetch(appUrl(appId, "/"), {
      headers: { "user-agent": "lacho-next-app-test" },
    });
    assert.equal(res.status, 200);
    const html = await res.text();
    assert.match(html, /Next app on Lacho/);
    assert.match(html, /fixture=next-app-coverage/);
    assert.match(html, /ua=(?:<!-- -->)?lacho-next-app-test/);
  });

  it("GET /about returns HTML", async () => {
    const res = await fetch(appUrl(appId, "/about"));
    assert.equal(res.status, 200);
    const html = await res.text();
    assert.match(html, /route=about/);
    assert.match(html, /\/_next\/image/);
    assert.equal(res.headers.get("x-lacho-mw"), "app");
  });

  it("GET /_next/image optimizes a local PNG inside WASM", async () => {
    const res = await fetch(appUrl(appId, "/_next/image?url=%2Fdot.png&w=32&q=75"), {
      headers: { accept: "image/webp,image/jpeg" },
    });
    assert.equal(res.status, 200);
    const ct = res.headers.get("content-type") || "";
    assert.match(ct, /image\/(webp|jpeg)/);
    const buf = Buffer.from(await res.arrayBuffer());
    assert.ok(buf.length > 32);
    if (ct.includes("webp")) {
      assert.ok(buf.toString("latin1").includes("WEBP"), "webp payload");
    } else {
      assert.equal(buf[0], 0xff);
      assert.equal(buf[1], 0xd8);
    }
  });

  it("GET /posts/abc is a dynamic page", async () => {
    const res = await fetch(appUrl(appId, "/posts/abc"));
    assert.equal(res.status, 200);
    const html = await res.text();
    assert.match(html, /route=posts\/(?:<!-- -->)?abc/);
  });

  it("GET /api/health returns JSON", async () => {
    const res = await fetch(appUrl(appId, "/api/health"));
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.equal(body.ok, true);
    assert.equal(body.fixture, "next-app-coverage");
  });

  it("POST /api/echo parses JSON body via Request.clone().json()", async () => {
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

  it("POST /api/note runs a server action", async () => {
    const res = await fetch(appUrl(appId, "/api/note"), {
      method: "POST",
      body: new URLSearchParams({ note: "from-test" }),
    });
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.equal(body.ok, true);
    assert.equal(body.note, "from-test");
  });
});
