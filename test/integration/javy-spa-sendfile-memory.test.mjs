import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { ensureLachoJsSpaApp } from "../harness/build.mjs";
import { SPA_APP_DYN_WASM } from "../harness/paths.mjs";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, startJavyHost } from "../harness/stack.mjs";

const APP_ID = "spa-sendfile";
const WARMUP = 8;
const HITS = 25;
/** After warmup, isolate memory must hold. 1 MiB is tighter than the dashboard 22→24. */
const MAX_DELTA = 1024 * 1024;

const BROWSER_HEADERS = {
  accept: "text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8",
  "user-agent":
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36",
  cookie: "cookieyes-consent=consentid:test,consent:yes,action:yes",
};

async function getDocument() {
  const res = await fetch(appUrl(APP_ID, "/"), { headers: BROWSER_HEADERS });
  const text = await res.text();
  const memory = Number(res.headers.get("x-lacho-memory-bytes") || "0");
  return { status: res.status, text, memory, warm: res.headers.get("x-lacho-warm") };
}

describe("Searchly-shaped Express sendFile isolate memory", () => {
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-spa-sendfile-memory");
    hostProc = await startJavyHost({
      appId: APP_ID,
      logPath: path.join(workDir, "host.log"),
      wasmPath: SPA_APP_DYN_WASM,
      ensureApp: ensureLachoJsSpaApp,
      addons: [],
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET / serves packed index.html", async () => {
    const res = await getDocument();
    assert.equal(res.status, 200, res.text.slice(0, 400));
    assert.ok(res.text.includes("searchly-spa"), res.text.slice(0, 200));
    assert.ok(res.memory > 0, `expected live isolate memory, got ${res.memory}`);
  });

  it("repeated GET / after warmup does not grow isolate memory", async () => {
    for (let i = 0; i < WARMUP; i++) {
      const res = await getDocument();
      assert.equal(res.status, 200, `warmup ${i}: ${res.text.slice(0, 200)}`);
    }
    const before = await getDocument();
    assert.equal(before.status, 200);
    assert.ok(before.memory > 0, `need a warm isolate, got ${before.memory}`);

    const samples = [before.memory];
    for (let i = 0; i < HITS; i++) {
      const res = await getDocument();
      assert.equal(res.status, 200, `hit ${i}: ${res.text.slice(0, 200)}`);
      samples.push(res.memory);
    }
    const after = samples[samples.length - 1];
    const delta = after - before.memory;
    console.log(
      `[spa-sendfile-memory] warmup=${WARMUP} hits=${HITS} before=${before.memory} after=${after} delta=${delta} samples=${samples.join(",")}`,
    );
    assert.ok(
      delta < MAX_DELTA,
      `Searchly-shaped sendFile leaked ${delta} bytes over ${HITS} GETs (warm=${before.memory} now=${after})`,
    );
  });
});
