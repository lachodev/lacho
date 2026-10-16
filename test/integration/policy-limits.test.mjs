import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { FIXTURE_APP, appUrl, deployApp, fetchRaw, jsonRequest, startControlStack } from "../harness/stack.mjs";
import { CONTROL_URL } from "../harness/paths.mjs";

describe("policy limits enforcement", () => {
  const appId = "policy-tiny";
  let workDir;
  let hostProc;
  let controlProc;
  let token;
  let orgId;

  before(async () => {
    workDir = prepareWorkDir("policy-limits");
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
      body: {
        app_id: appId,
        name: "Tiny body cap",
        limits: { http: { request_size: "64b" } },
      },
    });

    const { deploy } = await deployApp(appId, { token, orgId, path: FIXTURE_APP, addons: ["sqlite"] });
    assert.equal(deploy.status, "live");
  });

  after(async () => {
    controlProc?.kill();
    hostProc?.kill();
    await sleep(300);
    controlProc?.kill9();
    hostProc?.kill9();
  });

  it("rejects oversized request body with 413", async () => {
    const res = await fetchRaw(appUrl(appId, "/todos"), {
      method: "POST",
      body: { title: "this request body is definitely longer than sixty-four bytes total" },
    });
    assert.equal(res.status, 413);
  });

  it("allows small request bodies", async () => {
    const created = await jsonRequest(appUrl(appId, "/todos"), {
      method: "POST",
      body: { title: "ok" },
    });
    assert.equal(created.title, "ok");
  });
});
