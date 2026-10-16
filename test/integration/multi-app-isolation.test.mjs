import assert from "node:assert/strict";
import path from "node:path";
import { existsSync } from "node:fs";
import { after, before, describe, it } from "node:test";
import { appDurableDir, cleanAppDurable, prepareWorkDir, sleep } from "../harness/process.mjs";
import { FIXTURE_APP, appUrl, deployApp, jsonRequest, startControlStack } from "../harness/stack.mjs";
import { CONTROL_URL } from "../harness/paths.mjs";

describe("multi-app tenant isolation", () => {
  const appA = "tenant-a";
  const appB = "tenant-b";
  let workDir;
  let hostProc;
  let controlProc;
  let token;
  let orgId;

  before(async () => {
    workDir = prepareWorkDir("multi-app");
    cleanAppDurable(appA);
    cleanAppDurable(appB);
    const stack = await startControlStack({
      workDir,
      hostLogPath: path.join(workDir, "host.log"),
      controlLogPath: path.join(workDir, "control.log"),
    });
    hostProc = stack.hostProc;
    controlProc = stack.controlProc;
    token = stack.auth.token;
    orgId = stack.auth.orgId;

    for (const appId of [appA, appB]) {
      await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
        method: "POST",
        token,
        body: { app_id: appId, name: appId },
      });
      const { deploy } = await deployApp(appId, { token, orgId, path: FIXTURE_APP, addons: ["sqlite"] });
      assert.equal(deploy.status, "live");
    }
  });

  after(async () => {
    controlProc?.kill();
    hostProc?.kill();
    await sleep(300);
    controlProc?.kill9();
    hostProc?.kill9();
  });

  it("separate durable dirs per app", () => {
    assert.ok(existsSync(appDurableDir(appA, orgId)));
    assert.ok(existsSync(appDurableDir(appB, orgId)));
    assert.notEqual(appDurableDir(appA, orgId), appDurableDir(appB, orgId));
  });

  it("sqlite state is isolated between apps", async () => {
    assert.deepEqual((await jsonRequest(appUrl(appB, "/todos"))).todos, []);

    await jsonRequest(appUrl(appA, "/todos"), {
      method: "POST",
      body: { title: "only on A" },
    });

    const a = await jsonRequest(appUrl(appA, "/todos"));
    const b = await jsonRequest(appUrl(appB, "/todos"));
    assert.equal(a.todos.length, 1);
    assert.equal(a.todos[0].title, "only on A");
    assert.deepEqual(b.todos, []);
  });
});
