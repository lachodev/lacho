import assert from "node:assert/strict";
import path from "node:path";
import { existsSync, readFileSync } from "node:fs";
import { after, before, describe, it } from "node:test";
import { appDurableDir, prepareWorkDir, sleep, writeHostConfig } from "../harness/process.mjs";
import { appUrl, startJavyHost, wakeMicros, warmHeader } from "../harness/stack.mjs";

describe("idle snap does not stall other apps", () => {
  const appA = "snap-iso-a";
  const appB = "snap-iso-b";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("idle-snap-isolation");
    const hostConfigPath = writeHostConfig(workDir, {
      idleBeforeSleep: "2s",
      warmMax: 2000,
    });
    hostProc = await startJavyHost({
      appId: appA,
      appIds: [appB],
      logPath: path.join(workDir, "host.log"),
      hostConfigPath,
    });
  });

  after(async () => {
    hostProc?.kill9();
    await sleep(300);
  });

  it("B stays a fast warm hit while A idles and snaps", async () => {
    assert.equal(warmHeader(await fetch(appUrl(appA, "/todos"))), "cold");
    assert.equal(warmHeader(await fetch(appUrl(appB, "/todos"))), "cold");
    assert.equal(warmHeader(await fetch(appUrl(appB, "/todos"))), "hit");

    const keepB = setInterval(() => {
      fetch(appUrl(appB, "/todos")).catch(() => {});
    }, 200);
    try {
      await sleep(4000);
    } finally {
      clearInterval(keepB);
    }

    const started = Date.now();
    const b = await fetch(appUrl(appB, "/todos"));
    const elapsed = Date.now() - started;
    assert.equal(warmHeader(b), "hit");
    assert.ok(
      elapsed < 2000,
      `B TTFB ${elapsed}ms — A's idle snap must not stall B`,
    );
    assert.ok(wakeMicros(b) < 2_000_000, `B wake_us=${wakeMicros(b)}`);
    assert.ok(
      existsSync(path.join(appDurableDir(appA), "image", "guest.snap")),
      "A should have completed an idle snap",
    );
  });

  it("GET A during the idle window is served without a multi-second block", async () => {
    await fetch(appUrl(appA, "/todos"));
    await sleep(2500);
    const started = Date.now();
    const mid = await fetch(appUrl(appA, "/todos"));
    const elapsed = Date.now() - started;
    assert.ok(mid.ok, "A must be served while a snap may be running");
    assert.ok(elapsed < 2000, `A TTFB ${elapsed}ms must not wait on snap fsync`);
    assert.ok(["hit", "cold"].includes(warmHeader(mid)), warmHeader(mid));
  });

  it("completed idle snap leaves A cold on the next request", async () => {
    await fetch(appUrl(appA, "/todos"));
    await sleep(4500);
    const snap = path.join(appDurableDir(appA), "image", "guest.snap");
    assert.ok(existsSync(snap), `expected idle snap at ${snap}`);
    const cold = await fetch(appUrl(appA, "/todos"));
    assert.equal(warmHeader(cold), "cold");
    const log = readFileSync(path.join(workDir, "host.log"), "utf8");
    assert.ok(log.includes("saved guest memory"), "expected guest save log");
  });
});
