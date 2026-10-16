import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, startJavyHost } from "../harness/stack.mjs";
import { ensureLachoJsNextPagesApp } from "../harness/build.mjs";
import { NEXT_PAGES_APP_DYN_WASM } from "../harness/paths.mjs";

describe("javy next pages on lacho-host", { concurrency: false }, () => {
  const appId = "javy-next-pages";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-next-pages");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      ensureApp: ensureLachoJsNextPagesApp,
      wasmPath: NEXT_PAGES_APP_DYN_WASM,
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET / SSR HTML from getServerSideProps", async () => {
    const res = await fetch(appUrl(appId, "/"));
    assert.equal(res.status, 200);
    const html = await res.text();
    assert.match(html, /Next pages on Lacho/);
    assert.match(html, /fixture=next-pages-coverage/);
    assert.match(html, /builtAt=/);
  });

  it("GET /about returns HTML", async () => {
    const res = await fetch(appUrl(appId, "/about"));
    assert.equal(res.status, 200);
    const html = await res.text();
    assert.match(html, /route=about/);
    assert.equal(res.headers.get("x-lacho-mw"), "pages");
  });

  it("GET /posts/abc is a dynamic page", async () => {
    const res = await fetch(appUrl(appId, "/posts/abc"));
    assert.equal(res.status, 200);
    const html = await res.text();
    assert.match(html, /route=posts\//);
    assert.match(html, /abc/);
  });

  it("GET /api/health returns JSON", async () => {
    const res = await fetch(appUrl(appId, "/api/health"));
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.equal(body.ok, true);
    assert.equal(body.fixture, "next-pages-coverage");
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
