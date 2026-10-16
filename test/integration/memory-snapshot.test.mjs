import assert from "node:assert/strict";
import path from "node:path";
import { existsSync, readFileSync } from "node:fs";
import { after, before, describe, it } from "node:test";
import {
  appDurableDir,
  prepareWorkDir,
  sleep,
  writeHostConfig,
} from "../harness/process.mjs";
import { appUrl, jsonRequest, startJavyHost } from "../harness/stack.mjs";

describe("wasm memory snapshot restore", () => {
  const appId = "mem-snap";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("memory-snapshot");
    const hostConfigPath = writeHostConfig(workDir, {
      idleBeforeSleep: "2s",
      warmMax: 2000,
    });
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      hostConfigPath,
    });
  });

  after(async () => {
    hostProc?.kill9();
    await sleep(300);
  });

  it("saves guest.snap on idle and restores without re-boot", async () => {
    await jsonRequest(appUrl(appId, "/todos"), {
      method: "POST",
      body: { title: "survives-memory-restore" },
    });

    // Wait for idle TTL eviction (2s) + sweeper tick.
    await sleep(4500);

    const snap = path.join(appDurableDir(appId), "image", "guest.snap");
    const sqliteSnap = path.join(appDurableDir(appId), "image", "sqlite.snap");
    assert.ok(existsSync(snap), `expected memory snapshot at ${snap}`);
    assert.ok(existsSync(sqliteSnap), `expected sqlite addon snapshot at ${sqliteSnap}`);

    const body = await jsonRequest(appUrl(appId, "/todos"));
    assert.ok(
      Array.isArray(body.todos) &&
        body.todos.some((t) => t.title === "survives-memory-restore"),
      `todos missing restored row: ${JSON.stringify(body)}`,
    );

    const log = readFileSync(path.join(workDir, "host.log"), "utf8");
    assert.ok(log.includes("saved guest memory"), "expected guest save log");
    assert.ok(log.includes("saved addon memory kind=sqlite"), "expected addon save log");
    assert.ok(log.includes("restored guest memory"), "expected guest restore log");
  });
});
