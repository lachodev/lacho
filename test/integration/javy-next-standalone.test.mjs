import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, startJavyHost } from "../harness/stack.mjs";
import { ensureLachoJsNextAppStandalone } from "../harness/build.mjs";
import { NEXT_APP_STANDALONE_DYN_WASM } from "../harness/paths.mjs";

/**
 * Standard Next standalone output through the generated-handler dispatcher.
 * Does not boot NextNodeServer. Custom-server coverage stays in javy-next-app.
 */
describe("javy next standalone on lacho-host", { concurrency: false, timeout: 1_200_000 }, () => {
  const appId = "javy-next-standalone";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-next-standalone");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      ensureApp: ensureLachoJsNextAppStandalone,
      wasmPath: NEXT_APP_STANDALONE_DYN_WASM,
      cpuCyclesMonthly: 5_000_000_000_000,
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET /api/health returns JSON without NextNodeServer", async () => {
    const res = await fetch(appUrl(appId, "/api/health"), {
      signal: AbortSignal.timeout(120_000),
    });
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.equal(body.ok, true);
    assert.equal(body.fixture, "next-app-coverage");
  });

  it("GET / returns RSC HTML with headers()", async () => {
    const res = await fetch(appUrl(appId, "/"), {
      headers: { "user-agent": "lacho-next-standalone-test" },
      signal: AbortSignal.timeout(120_000),
    });
    assert.equal(res.status, 200);
    const html = await res.text();
    assert.match(html, /Next app on Lacho/);
    assert.match(html, /fixture=next-app-coverage/);
    assert.match(html, /ua=(?:<!-- -->)?lacho-next-standalone-test/);
  });

  it("GET /about returns HTML and middleware header", async () => {
    const res = await fetch(appUrl(appId, "/about"), {
      signal: AbortSignal.timeout(120_000),
    });
    assert.equal(res.status, 200);
    const html = await res.text();
    assert.match(html, /route=about/);
    assert.match(html, /\/_next\/image/);
    assert.equal(res.headers.get("x-lacho-mw"), "app");
  });

  it("GET /_next/image optimizes a local PNG inside WASM", async () => {
    const res = await fetch(appUrl(appId, "/_next/image?url=%2Fdot.png&w=32&q=75"), {
      headers: { accept: "image/webp,image/jpeg" },
      signal: AbortSignal.timeout(120_000),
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
    const res = await fetch(appUrl(appId, "/posts/abc"), {
      signal: AbortSignal.timeout(120_000),
    });
    assert.equal(res.status, 200);
    const html = await res.text();
    assert.match(html, /route=posts\/(?:<!-- -->)?abc/);
  });

  it("POST /api/echo parses JSON body", async () => {
    const payload = { hello: "world", test: 123 };
    const res = await fetch(appUrl(appId, "/api/echo"), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(payload),
      signal: AbortSignal.timeout(120_000),
    });
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.deepEqual(body.echoed, payload);
  });

  it("POST /api/note runs a server action", async () => {
    const res = await fetch(appUrl(appId, "/api/note"), {
      method: "POST",
      body: new URLSearchParams({ note: "from-test" }),
      signal: AbortSignal.timeout(120_000),
    });
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.equal(body.ok, true);
    assert.equal(body.note, "from-test");
  });
});
