import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { fetchRaw, jsonRequest, postDeploy, startControlStack, waitForDeploy } from "../harness/stack.mjs";
import { CONTROL_URL } from "../harness/paths.mjs";

describe("control deploy failures", () => {
  const appId = "deploy-fail";
  let workDir;
  let hostProc;
  let controlProc;
  let token;
  let orgId;

  before(async () => {
    workDir = prepareWorkDir("deploy-failure");
    const stack = await startControlStack({
      workDir,
      hostLogPath: path.join(workDir, "host.log"),
      controlLogPath: path.join(workDir, "control.log"),
    });
    hostProc = stack.hostProc;
    controlProc = stack.controlProc;
    token = stack.auth.token;
    orgId = stack.auth.orgId;

    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: appId, name: "Deploy fail" },
    });
  });

  after(async () => {
    controlProc?.kill();
    hostProc?.kill();
    await sleep(300);
    controlProc?.kill9();
    hostProc?.kill9();
  });

  it("returns 202 immediately then records failed deploy for bad path", async () => {
    const queued = await postDeploy(appId, {
      token,
      orgId,
      path: "/nonexistent/lacho-app-path",
    });
    assert.equal(queued.status, "queued");
    assert.ok(queued.deploy_id);

    await assert.rejects(
      () => waitForDeploy(queued.deploy_id, { token, orgId }),
      /project path|build failed|not found|missing entry/i,
    );

    const history = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/deploys`, { token });
    assert.ok(history.deploys.length >= 1);
    const latest = history.deploys[0];
    assert.equal(latest.status, "failed");
    assert.ok(latest.error_message, "failed deploy should carry error_message");
  });

  it("rejects empty path with 400", async () => {
    const res = await fetchRaw(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/deploy`, {
      method: "POST",
      token,
      body: { path: "   " },
    });
    assert.equal(res.status, 400);
  });

  it("rejects a second deploy while one is queued or building", async () => {
    const [a, b] = await Promise.all([
      fetchRaw(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/deploy`, {
        method: "POST",
        token,
        body: { path: "/nonexistent/lacho-in-flight-a" },
      }),
      fetchRaw(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/deploy`, {
        method: "POST",
        token,
        body: { path: "/nonexistent/lacho-in-flight-b" },
      }),
    ]);
    const statuses = [a.status, b.status].sort((x, y) => x - y);
    assert.deepEqual(statuses, [202, 409], `${a.status}:${a.text} / ${b.status}:${b.text}`);
    const accepted = a.status === 202 ? a : b;
    const conflict = a.status === 409 ? a : b;
    assert.equal(conflict.json.deploy_id, accepted.json.deploy_id);
    assert.match(String(conflict.json.status), /queued|building/);
    assert.match(String(conflict.json.error), /already queued or building/i);
    await assert.rejects(
      () => waitForDeploy(accepted.json.deploy_id, { token, orgId }),
      /project path|build failed|not found|missing entry/i,
    );
  });
});
