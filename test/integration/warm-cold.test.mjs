import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import {
  appUrl,
  forceCold,
  startJavyHost,
  wakeMicros,
  warmHeader,
} from "../harness/stack.mjs";

describe("warm vs cold wake headers", () => {
  const appId = "warm-cold";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("warm-cold");
    hostProc = await startJavyHost({
      appId,
      appIds: ["warm-a", "warm-b"],
      logPath: path.join(workDir, "host.log"),
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("first request is cold, second is a warm hit", async () => {
    const cold = await fetch(appUrl(appId, "/todos"));
    assert.equal(warmHeader(cold), "cold");

    const hit = await fetch(appUrl(appId, "/todos"));
    assert.equal(warmHeader(hit), "hit");
    assert.ok(wakeMicros(hit) <= wakeMicros(cold), "warm hit should wake faster than cold");
  });

  it("reload forces another cold wake", async () => {
    await forceCold(appId);
    const again = await fetch(appUrl(appId, "/todos"));
    assert.equal(warmHeader(again), "cold");
  });

  it("distinct apps get separate warm slots", async () => {
    const a = await fetch(appUrl("warm-a", "/"));
    const b = await fetch(appUrl("warm-b", "/"));
    assert.equal(warmHeader(a), "cold");
    assert.equal(warmHeader(b), "cold");
    const countB = Number(b.headers.get("x-lacho-warm-count"));
    assert.ok(countB >= 2, "warm count should reflect multiple apps");
  });
});
