import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { ensureLachoJsAsyncIoApp } from "../harness/build.mjs";
import { ASYNC_IO_APP_DYN_WASM } from "../harness/paths.mjs";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, jsonRequest, startJavyHost } from "../harness/stack.mjs";

describe("javy inbound HTTP overlap on one isolate", () => {
  const appId = "javy-http-queue";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-http-queue");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      wasmPath: ASYNC_IO_APP_DYN_WASM,
      ensureApp: ensureLachoJsAsyncIoApp,
      addons: [],
      env: { LACHO_TEST_EGRESS_DELAY_MS: "200" },
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("a second inbound request runs while the first is waiting on fetch", async () => {
    await jsonRequest(appUrl(appId, "/trace"));
    const slowP = jsonRequest(appUrl(appId, "/slow"), { timeoutMs: 15_000 });
    await sleep(60);
    const fast = await jsonRequest(appUrl(appId, "/fast"), { timeoutMs: 15_000 });
    const slow = await slowP;
    assert.equal(fast.route, "fast", JSON.stringify(fast));
    assert.equal(slow.route, "slow", JSON.stringify(slow));

    const trace = await jsonRequest(appUrl(appId, "/trace"));
    const started = trace.events.indexOf("slow-start");
    const fastStart = trace.events.indexOf("fast-start");
    const ended = trace.events.indexOf("slow-end");
    assert.ok(started >= 0, JSON.stringify(trace));
    assert.ok(fastStart >= 0, JSON.stringify(trace));
    assert.ok(ended >= 0, JSON.stringify(trace));
    assert.ok(
      started < fastStart && fastStart < ended,
      `expected slow-start, fast-start, slow-end; got ${JSON.stringify(trace.events)}`,
    );
  });

  it("overlapping inbound fetches do not 502 unknown fetch id", async () => {
    const slowP = jsonRequest(appUrl(appId, "/slow"), { timeoutMs: 15_000 });
    await sleep(60);
    const busy = await jsonRequest(appUrl(appId, "/busy"), { timeoutMs: 15_000 });
    const slow = await slowP;
    assert.equal(slow.route, "slow", JSON.stringify(slow));
    assert.equal(busy.route, "busy", JSON.stringify(busy));
    assert.ok(Array.isArray(busy.results) && busy.results.length === 2, JSON.stringify(busy));
    for (const item of busy.results) {
      const body = String(item.body ?? item.err ?? "");
      assert.doesNotMatch(body, /unknown fetch id/, JSON.stringify(busy));
    }
  });
});
