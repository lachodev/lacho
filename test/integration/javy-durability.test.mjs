import assert from "node:assert/strict";
import path from "node:path";
import { existsSync } from "node:fs";
import { after, before, describe, it } from "node:test";
import { HOST_DIR } from "../harness/paths.mjs";
import { killPorts, prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, jsonRequest, startJavyHost } from "../harness/stack.mjs";
import { ensureHostBinary, ensureLachoJsApp } from "../harness/build.mjs";

describe("javy file-backed sqlite durability (kill -9)", () => {
  const appId = "javy-durability";
  let workDir;
  let hostProc;

  async function todoCount() {
    const body = await jsonRequest(appUrl(appId, "/todos"));
    return body.todos?.length ?? 0;
  }

  async function bootHost(clean) {
    hostProc?.kill9();
    killPorts([8080]);
    await sleep(500);
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      clean,
    });
  }

  before(async () => {
    ensureHostBinary();
    ensureLachoJsApp();
    workDir = prepareWorkDir("javy-durability");
    await bootHost(true);

    for (let i = 1; i <= 3; i++) {
      await jsonRequest(appUrl(appId, "/todos"), {
        method: "POST",
        body: { title: `item-${i}` },
      });
    }
    assert.equal(await todoCount(), 3);

    const db = path.join(HOST_DIR, "data/apps", "test-org", appId, "sqlite", "db.sqlite");
    assert.ok(existsSync(db), `expected file-backed db at ${db}`);
    // Lacho no longer writes its own wal.log / checkpoint.bin.
    assert.equal(existsSync(path.join(HOST_DIR, "data/apps", "test-org", appId, "wal.log")), false);
    assert.equal(
      existsSync(path.join(HOST_DIR, "data/apps", "test-org", appId, "checkpoint.bin")),
      false,
    );
  });

  after(async () => {
    hostProc?.kill9();
    await sleep(300);
  });

  it("keeps todos on the sqlite file after kill -9", async () => {
    hostProc.kill9();
    hostProc = null;
    await sleep(500);
    await bootHost(false);

    assert.equal(await todoCount(), 3, "todos restored from sqlite file after cold wake");

    await jsonRequest(appUrl(appId, "/todos"), {
      method: "POST",
      body: { title: "after-restart" },
    });
    assert.equal(await todoCount(), 4);
  });
});
