import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import {
  cleanAppDurable,
  prepareWorkDir,
  sleep,
  waitForHostPolicy,
} from "../harness/process.mjs";
import {
  FIXTURE_APP,
  appUrl,
  deployApp,
  jsonRequest,
  startControlStack,
} from "../harness/stack.mjs";
import { CONTROL_URL, HOST_URL } from "../harness/paths.mjs";

describe("control deploy e2e", () => {
  const appId = "e2e-todo";
  let workDir;
  let hostProc;
  let controlProc;

  before(async () => {
    workDir = prepareWorkDir("control-deploy");
    cleanAppDurable(appId);
    const stack = await startControlStack({
      workDir,
      hostLogPath: path.join(workDir, "host.log"),
      controlLogPath: path.join(workDir, "control.log"),
    });
    hostProc = stack.hostProc;
    controlProc = stack.controlProc;
    const { token, orgId } = stack.auth;

    const me = await jsonRequest(`${CONTROL_URL}/v1/me`, { token });
    assert.equal(me.org_id, orgId);

    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: {
        app_id: appId,
        name: "E2E todo",
        limits: { http: { request_size: "2mb" } },
      },
    });

    const policy = await waitForHostPolicy(appId, (p) =>
      Boolean(p?.http?.request_size),
    );
    assert.match(JSON.stringify(policy), /request_size/);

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

  it("GET /todos starts empty", async () => {
    const body = await jsonRequest(appUrl(appId, "/todos"));
    assert.deepEqual(body.todos, []);
  });

  it("POST /todos creates a todo", async () => {
    const created = await jsonRequest(appUrl(appId, "/todos"), {
      method: "POST",
      body: { title: "E2E from control API" },
    });
    assert.equal(created.title, "E2E from control API");
    assert.equal(created.done, 0);

    const list = await jsonRequest(appUrl(appId, "/todos"));
    assert.equal(list.todos.length, 1);
    assert.equal(list.todos[0].title, "E2E from control API");
  });
});
