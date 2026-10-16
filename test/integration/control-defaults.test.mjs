import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { prepareWorkDir, sleep, waitForHostPolicy } from "../harness/process.mjs";
import { jsonRequest, jsonRequestRaw, startControlStack } from "../harness/stack.mjs";
import { CONTROL_URL, HOST_URL, TEST_PLATFORM_ORG_KEY } from "../harness/paths.mjs";

describe("control platform key + allow_control", () => {
  let workDir;
  let hostProc;
  let controlProc;
  let tenantToken;
  let tenantOrgId;
  let defaultsOrgKey;
  let defaultsOrgId;

  before(async () => {
    workDir = prepareWorkDir("control-defaults");
    const stack = await startControlStack({
      workDir,
      hostLogPath: path.join(workDir, "host.log"),
      controlLogPath: path.join(workDir, "control.log"),
      platformApps: true,
    });
    hostProc = stack.hostProc;
    controlProc = stack.controlProc;
    tenantToken = stack.auth.token;
    tenantOrgId = stack.auth.orgId;
    assert.ok(stack.platformAuth, "expected first-party org from provision");
    defaultsOrgKey = stack.platformAuth.platformOrgKey;
    defaultsOrgId = stack.platformAuth.platformOrgId;
  });

  after(async () => {
    controlProc?.kill();
    hostProc?.kill();
    await sleep(300);
    controlProc?.kill9();
    hostProc?.kill9();
  });

  it("creates reserved apps with the platform key on a provisioned org", async () => {
    assert.match(defaultsOrgKey, /^lacho_/);
    assert.ok(defaultsOrgId);

    const platformMe = await jsonRequest(`${CONTROL_URL}/v1/me`, {
      token: TEST_PLATFORM_ORG_KEY,
    });
    assert.equal(platformMe.role, "platform");

    const me = await jsonRequest(`${CONTROL_URL}/v1/me`, { token: defaultsOrgKey });
    assert.equal(me.role, "org");
    assert.equal(me.org_id, defaultsOrgId);

    const apps = await jsonRequest(`${CONTROL_URL}/v1/orgs/${defaultsOrgId}/apps`, {
      token: defaultsOrgKey,
    });
    const ids = apps.apps.map((a) => a.app_id).sort();
    assert.deepEqual(ids, ["api", "dashboard"]);
  });

  it("pushes allow_control=true only for control_access apps", async () => {
    const apiBody = await waitForHostPolicy(
      "api",
      (p) => p?.egress?.allow_control === true,
    );
    assert.equal(apiBody.egress?.allow_control, true);

    const dashBody = await waitForHostPolicy(
      "dashboard",
      (p) => p?.egress?.allow_control === true,
    );
    assert.equal(dashBody.egress?.allow_control, true);
  });

  it("strips client-supplied allow_control on create", async () => {
    const created = await jsonRequest(`${CONTROL_URL}/v1/orgs/${tenantOrgId}/apps`, {
      method: "POST",
      token: tenantToken,
      body: {
        app_id: "tenant-app",
        name: "Tenant",
        limits: { egress: { allow_control: true, timeout: "3s" } },
      },
    });
    assert.equal(created.app.app_id, "tenant-app");
    assert.equal(created.app.limits?.egress?.allow_control, false);

    const body = await waitForHostPolicy(
      "tenant-app",
      (p) => p?.egress?.allow_control === false,
    );
    assert.equal(body.egress?.allow_control, false);
  });

  it("strips client-supplied allow_control on patch", async () => {
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${tenantOrgId}/apps/tenant-app`, {
      method: "PATCH",
      token: tenantToken,
      body: {
        limits: { egress: { allow_control: true, timeout: "4s" } },
      },
    });

    const app = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${tenantOrgId}/apps/tenant-app`,
      { token: tenantToken },
    );
    assert.equal(app.app.limits?.egress?.allow_control, false);
    assert.equal(app.app.limits?.egress?.timeout, "4s");

    const body = await waitForHostPolicy(
      "tenant-app",
      (p) => p?.egress?.timeout === "4s" && p?.egress?.allow_control === false,
    );
    assert.equal(body.egress?.allow_control, false);
  });

  it("refuses delete of control_access apps", async () => {
    const res = await jsonRequestRaw(
      `${CONTROL_URL}/v1/orgs/${defaultsOrgId}/apps/dashboard`,
      { method: "DELETE", token: defaultsOrgKey },
    );
    assert.equal(res.status, 403);
    const apps = await jsonRequest(`${CONTROL_URL}/v1/orgs/${defaultsOrgId}/apps`, {
      token: defaultsOrgKey,
    });
    assert.deepEqual(apps.apps.map((a) => a.app_id).sort(), ["api", "dashboard"]);
  });

  it("refuses delete of an organization that owns control_access apps", async () => {
    const res = await jsonRequestRaw(
      `${CONTROL_URL}/v1/orgs/${defaultsOrgId}`,
      { method: "DELETE", token: defaultsOrgKey },
    );
    assert.equal(res.status, 403);
    assert.match(String(res.text || res.body?.error || ""), /control_access/i);
    const apps = await jsonRequest(`${CONTROL_URL}/v1/orgs/${defaultsOrgId}/apps`, {
      token: defaultsOrgKey,
    });
    assert.deepEqual(apps.apps.map((a) => a.app_id).sort(), ["api", "dashboard"]);
  });
});
