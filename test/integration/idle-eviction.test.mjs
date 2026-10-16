import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, jsonRequest, pushHostPolicy, startJavyHost, warmHeader } from "../harness/stack.mjs";

describe("idle TTL eviction", () => {
  const appId = "idle-evict";
  let workDir;
  let hostProc;

  async function todoCount() {
    const body = await jsonRequest(appUrl(appId, "/todos"));
    return body.todos?.length ?? 0;
  }

  before(async () => {
    workDir = prepareWorkDir("idle-eviction");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
    });
    await pushHostPolicy(appId, {
      lifecycle: { idle_before_sleep: "2s" },
      addons: [{ kind: "sqlite" }],
    });

    await jsonRequest(appUrl(appId, "/todos"), {
      method: "POST",
      body: { title: "survives idle eviction" },
    });
    assert.equal(await todoCount(), 1);

    const warm = await fetch(appUrl(appId, "/todos"));
    assert.equal(warmHeader(warm), "hit");
  });

  after(async () => {
    hostProc?.kill9();
    await sleep(300);
  });

  it("cold-wakes after idle TTL with WAL data intact", async () => {
    // Sweeper ticks every 1s and evicts when idle > TTL (strict), not >=.
    await sleep(3500);

    const cold = await fetch(appUrl(appId, "/todos"));
    assert.equal(warmHeader(cold), "cold");
    assert.equal(await todoCount(), 1);
  });
});
