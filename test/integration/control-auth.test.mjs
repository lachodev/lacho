import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { fetchRaw, jsonRequest, startControlStack } from "../harness/stack.mjs";
import { CONTROL_URL } from "../harness/paths.mjs";

describe("control API auth and access", () => {
  let workDir;
  let hostProc;
  let controlProc;
  let token;
  let orgId;
  let platformKey;

  before(async () => {
    workDir = prepareWorkDir("control-auth");
    const stack = await startControlStack({
      workDir,
      hostLogPath: path.join(workDir, "host.log"),
      controlLogPath: path.join(workDir, "control.log"),
    });
    hostProc = stack.hostProc;
    controlProc = stack.controlProc;
    token = stack.auth.token;
    orgId = stack.auth.orgId;
    platformKey = stack.auth.platformKey;
  });

  after(async () => {
    controlProc?.kill();
    hostProc?.kill();
    await sleep(300);
    controlProc?.kill9();
    hostProc?.kill9();
  });

  it("GET /v1/me without token returns 401", async () => {
    const res = await fetchRaw(`${CONTROL_URL}/v1/me`);
    assert.equal(res.status, 401);
    assert.match(res.text, /missing Authorization/i);
  });

  it("GET /v1/me with bad token returns 401", async () => {
    const res = await fetchRaw(`${CONTROL_URL}/v1/me`, { token: "lacho_bad_token" });
    assert.equal(res.status, 401);
    assert.match(res.text, /invalid api token/i);
  });

  it("org API key cannot call provision", async () => {
    const res = await fetchRaw(`${CONTROL_URL}/v1/provision`, {
      method: "POST",
      token,
      body: { name: "stolen-org" },
    });
    assert.equal(res.status, 403);
    assert.match(res.text, /platform key required/i);
  });

  it("platform org key can provision and returns an org API token once", async () => {
    const body = await jsonRequest(`${CONTROL_URL}/v1/provision`, {
      method: "POST",
      token: platformKey,
      body: { name: "auth-second-org", token_name: "ops" },
    });
    assert.ok(body.org?.id);
    assert.match(body.token, /^lacho_[0-9a-f-]+$/i);
    assert.notEqual(body.token, platformKey);

    const me = await jsonRequest(`${CONTROL_URL}/v1/me`, { token: body.token });
    assert.equal(me.role, "org");
    assert.equal(me.org_id, body.org.id);
  });

  it("POST app to wrong org returns 403", async () => {
    const res = await fetchRaw(`${CONTROL_URL}/v1/orgs/wrong-org/apps`, {
      method: "POST",
      token,
      body: { app_id: "nope", name: "Nope" },
    });
    assert.equal(res.status, 403);
    assert.match(res.text, /org mismatch/i);
  });

  it("deploy to unregistered app returns 404", async () => {
    const res = await fetchRaw(`${CONTROL_URL}/v1/orgs/${orgId}/apps/ghost-app/deploy`, {
      method: "POST",
      token,
      body: { path: "/tmp" },
    });
    assert.equal(res.status, 404);
    assert.match(res.text, /app not found/i);
  });

  it("valid token can create and read an app", async () => {
    const appId = "auth-ok";
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: appId, name: "Auth OK" },
    });
    const app = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}`, { token });
    assert.equal(app.app.app_id, appId);
  });

  it("PATCH /v1/orgs/:id renames the organization", async () => {
    const provisioned = await jsonRequest(`${CONTROL_URL}/v1/provision`, {
      method: "POST",
      token: platformKey,
      body: { name: "rename-me", token_name: "ops" },
    });
    const empty = await fetchRaw(`${CONTROL_URL}/v1/orgs/${provisioned.org.id}`, {
      method: "PATCH",
      token: provisioned.token,
      body: { name: "   " },
    });
    assert.equal(empty.status, 400);

    const renamed = await jsonRequest(`${CONTROL_URL}/v1/orgs/${provisioned.org.id}`, {
      method: "PATCH",
      token: provisioned.token,
      body: { name: "renamed-org" },
    });
    assert.equal(renamed.org.name, "renamed-org");
    assert.equal(renamed.org.org_id, provisioned.org.id);

    const got = await jsonRequest(`${CONTROL_URL}/v1/orgs/${provisioned.org.id}`, {
      token: provisioned.token,
    });
    assert.equal(got.org.name, "renamed-org");
  });

  it("DELETE /v1/orgs/:id cascades apps and invalidates the org token", async () => {
    const provisioned = await jsonRequest(`${CONTROL_URL}/v1/provision`, {
      method: "POST",
      token: platformKey,
      body: { name: "delete-me", token_name: "ops" },
    });
    const orgIdToDelete = provisioned.org.id;
    const orgToken = provisioned.token;
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgIdToDelete}/apps`, {
      method: "POST",
      token: orgToken,
      body: { app_id: "doomed-app", name: "Doomed" },
    });

    const del = await fetchRaw(`${CONTROL_URL}/v1/orgs/${orgIdToDelete}`, {
      method: "DELETE",
      token: orgToken,
    });
    assert.equal(del.status, 204);

    const me = await fetchRaw(`${CONTROL_URL}/v1/me`, { token: orgToken });
    assert.equal(me.status, 401);

    const app = await fetchRaw(
      `${CONTROL_URL}/v1/orgs/${orgIdToDelete}/apps/doomed-app`,
      { token },
    );
    assert.equal(app.status, 403);
  });

  it("platform key can mint a replacement org token", async () => {
    const minted = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/tokens`, {
      method: "POST",
      token: platformKey,
      body: { name: "operator-recovery" },
    });
    assert.match(minted.token, /^lacho_[0-9a-f-]+$/i);
    assert.equal(minted.org_id, orgId);

    const me = await jsonRequest(`${CONTROL_URL}/v1/me`, { token: minted.token });
    assert.equal(me.role, "org");
    assert.equal(me.org_id, orgId);

    const missing = await fetchRaw(`${CONTROL_URL}/v1/orgs/no-such-org/tokens`, {
      method: "POST",
      token: platformKey,
      body: { name: "x" },
    });
    assert.equal(missing.status, 404);
  });
});

