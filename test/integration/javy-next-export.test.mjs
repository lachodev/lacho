import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, startJavyHost } from "../harness/stack.mjs";
import { ensureLachoJsNextExportApp } from "../harness/build.mjs";
import { NEXT_EXPORT_APP_DYN_WASM } from "../harness/paths.mjs";

describe("javy next export on lacho-host", { concurrency: false }, () => {
  const appId = "javy-next-export";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-next-export");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      ensureApp: ensureLachoJsNextExportApp,
      wasmPath: NEXT_EXPORT_APP_DYN_WASM,
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET / returns exported HTML", async () => {
    const res = await fetch(appUrl(appId, "/"));
    assert.equal(res.status, 200);
    const html = await res.text();
    assert.match(html, /Next export on Lacho/);
    assert.match(html, /fixture=next-export-coverage/);
  });

  it("GET /about/ returns nested HTML", async () => {
    const res = await fetch(appUrl(appId, "/about/"));
    assert.equal(res.status, 200);
    const html = await res.text();
    assert.match(html, /route=about/);
  });

  it("GET /posts/hello/ returns nested HTML", async () => {
    const res = await fetch(appUrl(appId, "/posts/hello/"));
    assert.equal(res.status, 200);
    const html = await res.text();
    assert.match(html, /route=posts\/hello/);
  });

  it("serves hashed /_next/static assets from the guest VFS", async () => {
    const page = await fetch(appUrl(appId, "/"));
    const html = await page.text();
    const match = html.match(/\/_next\/static\/[^"' ]+\.js/);
    assert.ok(match, "exported HTML should reference /_next/static/*.js");
    const res = await fetch(appUrl(appId, match[0]));
    assert.equal(res.status, 200);
    const body = await res.text();
    assert.ok(body.length > 0);
  });
});
