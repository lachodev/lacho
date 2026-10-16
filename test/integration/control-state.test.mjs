import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { CONTROL_URL, FIXTURE_APP, HOST_DIR } from "../harness/paths.mjs";
import { cleanAppDurable, prepareWorkDir, sleep } from "../harness/process.mjs";
import { deployApp, jsonRequest, jsonRequestRaw, startControlStack } from "../harness/stack.mjs";

describe("app addons", { concurrency: false }, () => {
  const appId = "stateless-api";
  let workDir;
  let hostProc;
  let controlProc;
  let token;
  let orgId;

  before(async () => {
    workDir = prepareWorkDir("app-state");
    cleanAppDurable(appId);
    const stack = await startControlStack({
      workDir,
      hostLogPath: path.join(workDir, "host.log"),
      controlLogPath: path.join(workDir, "control.log"),
      plan: "vibe",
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

  it("creates an app with no addons", async () => {
    const created = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: appId, name: "Stateless API" },
    });
    assert.deepEqual(created.app.addons, []);
    assert.equal(created.app.state, undefined);
    assert.equal(created.app.limits.state, undefined);
    assert.equal(created.app.limits.addons, undefined);
  });

  it("serves without sqlite files when sqlite is not attached", async () => {
    await deployApp(appId, { token, orgId, path: FIXTURE_APP });

    const res = await fetch(`http://127.0.0.1:8080/${appId}/`);
    assert.equal(res.status, 200);
    assert.equal(await res.text(), "lacho express fixture");

    const durable = path.join(HOST_DIR, "data/apps", orgId, appId);
    assert.equal(existsSync(path.join(durable, "sqlite")), false);
    assert.equal(existsSync(path.join(durable, "image", "sqlite.snap")), false);
    assert.equal(existsSync(path.join(durable, "wal.log")), false);
    assert.equal(existsSync(path.join(durable, "checkpoint.bin")), false);
  });

  it("attaches sqlite through the addons API", async () => {
    const created = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/addons`, {
      method: "POST",
      token,
      body: { kind: "sqlite" },
    });
    assert.equal(created.addon.kind, "sqlite");

    const listed = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/addons`, {
      token,
    });
    assert.equal(listed.addons.length, 1);
    assert.equal(listed.addons[0].kind, "sqlite");

    const app = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}`, { token });
    assert.equal(app.app.addons.length, 1);
    assert.equal(app.app.addons[0].kind, "sqlite");
  });

  it("rejects a second sqlite attach", async () => {
    const res = await jsonRequestRaw(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/addons`, {
      method: "POST",
      token,
      body: { kind: "sqlite" },
    });
    assert.equal(res.status, 409);
    assert.match(String(res.body.error || ""), /already attached/i);
  });

  it("attaches postgres through the addons API", async () => {
    const created = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/addons`, {
      method: "POST",
      token,
      body: { kind: "postgres" },
    });
    assert.equal(created.addon.kind, "postgres");
    const listed = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/addons`, {
      token,
    });
    assert.equal(listed.addons.some((a) => a.kind === "postgres"), true);
  });

  it("rejects an unknown addon kind", async () => {
    const res = await jsonRequestRaw(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/addons`, {
      method: "POST",
      token,
      body: { kind: "cassandra" },
    });
    assert.equal(res.status, 400);
    assert.match(String(res.body.error || ""), /unknown addon kind `cassandra`/i);
  });

  it("does not switch addons through a legacy state field", async () => {
    const res = await jsonRequestRaw(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}`, {
      method: "PATCH",
      token,
      body: { state: { kind: "none" } },
    });
    assert.equal(res.status, 400);
    assert.match(String(res.body.error || ""), /nothing to update/i);
  });
});
