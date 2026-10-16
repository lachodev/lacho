import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { fetchRaw, jsonRequest, startControlStack } from "../harness/stack.mjs";
import { CONTROL_URL } from "../harness/paths.mjs";

describe("app_id validation", () => {
  let workDir;
  let hostProc;
  let controlProc;
  let token;
  let orgId;

  before(async () => {
    workDir = prepareWorkDir("app-id-validation");
    const stack = await startControlStack({
      workDir,
      hostLogPath: path.join(workDir, "host.log"),
      controlLogPath: path.join(workDir, "control.log"),
    });
    hostProc = stack.hostProc;
    controlProc = stack.controlProc;
    token = stack.auth.token;
    orgId = stack.auth.orgId;
  });

  after(async () => {
    controlProc?.kill();
    hostProc?.kill();
    await sleep(300);
    controlProc?.kill9();
    hostProc?.kill9();
  });

  async function createApp(appId) {
    return fetchRaw(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: appId, name: appId },
    });
  }

  it("accepts hyphenated slug for subdomain", async () => {
    const appId = "my-app-prod";
    const res = await createApp(appId);
    assert.equal(res.status, 200, res.text);
    const body = JSON.parse(res.text);
    assert.equal(body.app.app_id, appId);
    assert.match(body.app.url, /^http:\/\/my-app-prod\.localhost\//);
  });

  it("rejects leading hyphen", async () => {
    const res = await createApp("-bad");
    assert.equal(res.status, 400);
    assert.match(res.text, /must start with/i);
  });

  it("rejects trailing hyphen", async () => {
    const res = await createApp("bad-");
    assert.equal(res.status, 400);
    assert.match(res.text, /must end with/i);
  });

  it("rejects reserved subdomain", async () => {
    const res = await createApp("api");
    assert.equal(res.status, 400);
    assert.match(res.text, /reserved/i);
  });

  it("rejects slug longer than DNS label (63)", async () => {
    const res = await createApp("a".repeat(64));
    assert.equal(res.status, 400);
    assert.match(res.text, /too long/i);
  });

  it("rejects uppercase", async () => {
    const res = await createApp("MyApp");
    assert.equal(res.status, 400);
    assert.match(res.text, /must start with/i);
  });

  it("rejects duplicate app_id globally", async () => {
    const appId = "dup-slug";
    const first = await createApp(appId);
    assert.equal(first.status, 200, first.text);
    const second = await createApp(appId);
    assert.equal(second.status, 400);
    assert.match(second.text, /already exist/i);
  });

  it("public_host is app_id on platform base only", async () => {
    const app = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/my-app-prod`, {
      token,
    });
    assert.match(app.app.url, /^http:\/\/my-app-prod\.localhost\//);
  });
});
