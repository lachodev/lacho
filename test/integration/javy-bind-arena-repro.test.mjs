import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { ensureLachoJsBindArenaReproApp } from "../harness/build.mjs";
import { BIND_ARENA_REPRO_APP_DYN_WASM } from "../harness/paths.mjs";
import { appDurableDir, grepLog, prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, startJavyHost } from "../harness/stack.mjs";

/**
 * Guest proof for Next onHeaders `K = res.appendHeader.bind(res)`.
 * Node-side function-bind tests cannot see arena reuse.
 */
describe("javy bind survives arena reuse", { concurrency: false }, () => {
  const appId = "javy-bind-arena-repro";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-bind-arena-repro");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      wasmPath: BIND_ARENA_REPRO_APP_DYN_WASM,
      ensureApp: ensureLachoJsBindArenaReproApp,
      addons: [],
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  async function getJson(p) {
    const res = await fetch(appUrl(appId, p), {
      signal: AbortSignal.timeout(60_000),
    });
    const text = await res.text();
    if (res.status !== 200) {
      const guest = path.join(appDurableDir(appId), "logs.ndjson");
      const host = grepLog(path.join(workDir, "host.log"), /\[lacho-host\]|TypeError|trap/);
      throw new Error(
        `${p} → ${res.status}\n${text.slice(0, 2000)}\n--- guest ---\n${
          readFileSync(guest, "utf8").slice(-4000)
        }\n--- host ---\n${host}`,
      );
    }
    return JSON.parse(text);
  }

  it("uses the Node bind shim in the guest", async () => {
    const meta = await getJson("/meta");
    assert.equal(meta.shim, true, JSON.stringify(meta));
    assert.equal(meta.bindType, "function");
  });

  it("K stays callable after bind returns and the arena is reused", async () => {
    const body = await getJson("/sync");
    assert.equal(body.bindThenBurn.afterBind.typeof, "function", JSON.stringify(body.bindThenBurn));
    assert.equal(body.bindThenBurn.afterBurn.typeof, "function", JSON.stringify(body.bindThenBurn));
    assert.equal(body.bindThenBurn.call.ok, true, JSON.stringify(body.bindThenBurn.call));
    assert.equal(body.directAfterBurn.call.ok, true, JSON.stringify(body.directAfterBurn));
    assert.equal(body.manyLocals.call.ok, true, JSON.stringify(body.manyLocals));
  });

  it("Next async onHeaders shape stays callable after await + burn + GC", async () => {
    const body = await getJson("/async");
    for (const key of ["nextShape", "nextShapeGc", "nextShapeAwaitOnly"]) {
      const probe = body[key];
      assert.equal(probe.afterBind.typeof, "function", `${key} ${JSON.stringify(probe)}`);
      assert.equal(probe.afterWork.typeof, "function", `${key} ${JSON.stringify(probe)}`);
      assert.equal(probe.call.ok, true, `${key} ${JSON.stringify(probe.call)}`);
    }
  });

  it("DetachedPromise.resolve stays callable after GC in a running async function", async () => {
    const body = await getJson("/fizz-shell");
    assert.equal(body.before.resolveType, "function", JSON.stringify(body));
    assert.equal(body.call.ok, true, JSON.stringify(body.call));
  });

  it("K survives GC while the async function is still running", async () => {
    const body = await getJson("/running-gc");
    assert.equal(body.afterGc.typeof, "function", JSON.stringify(body));
    assert.equal(body.call.ok, true, JSON.stringify(body.call));
  });

  it("real ServerResponse + NodeNext class + QJS eval still call K", async () => {
    const body = await getJson("/real");
    assert.equal(body.serverResponse.direct.ok, true, JSON.stringify(body.serverResponse));
    assert.equal(body.serverResponse.call.ok, true, JSON.stringify(body.serverResponse));
    assert.equal(body.nodeNextClass.call.ok, true, JSON.stringify(body.nodeNextClass));
    assert.equal(body.evalHuge.call.ok, true, JSON.stringify(body.evalHuge));
    assert.equal(body.evalMinified.call.ok, true, JSON.stringify(body.evalMinified));
  });

  it("guest eval of 4KB and 12KB nested bags during a request does not wasm-trap", async () => {
    const body = await getJson("/peel-eval");
    for (const key of ["nested4k", "nested12k"]) {
      const probe = body[key];
      assert.equal(probe.ok, true, `${key} ${JSON.stringify(probe)}`);
      assert.equal(probe.value, probe.expected, `${key} ${JSON.stringify(probe)}`);
    }
  });
});
