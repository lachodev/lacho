import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { cleanAppDurable, prepareWorkDir, sleep } from "../harness/process.mjs";
import {
  CONTROL_URL,
  FIXTURE_APP,
  FIXTURE_PG_APP,
  HOST_URL,
  appUrl,
  deployApp,
  jsonRequest,
  startControlStack,
} from "../harness/stack.mjs";

/**
 * First-deploy / build jobs must wake addons without guest manifest.json.
 * HTTP guest traffic stays undeployed until a real deploy.
 */
describe("addon-only wake before guest deploy", { concurrency: false }, () => {
  let workDir;
  let hostProc;
  let controlProc;
  let token;
  let orgId;

  before(async () => {
    workDir = prepareWorkDir("addon-only-wake");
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

  it("sqlite execute works without deploy; guest HTTP is 404", async () => {
    const appId = "addon-only-sqlite";
    cleanAppDurable(appId);
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: appId, name: "Addon-only sqlite" },
    });
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/addons`, {
      method: "POST",
      token,
      body: { kind: "sqlite" },
    });

    const guest = await fetch(appUrl(appId, "/"), { signal: AbortSignal.timeout(10_000) });
    assert.equal(guest.status, 404, await guest.clone().text());

    const res = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/sqlite/execute`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({
        requests: [{ type: "execute", stmt: { sql: "SELECT 42 as n", args: [] } }],
      }),
      signal: AbortSignal.timeout(60_000),
    });
    assert.equal(res.status, 200, await res.clone().text());
    const json = await res.json();
    assert.equal(json.results[0].type, "ok");
    assert.equal(json.results[0].response.result.rows[0][0].value, "42");

    const guest2 = await fetch(appUrl(appId, "/"), { signal: AbortSignal.timeout(10_000) });
    assert.equal(guest2.status, 404);

    const { deploy } = await deployApp(appId, {
      token,
      orgId,
      path: FIXTURE_APP,
      timeoutMs: 300_000,
    });
    assert.equal(deploy.status, "live");

    const live = await fetch(appUrl(appId, "/"), { signal: AbortSignal.timeout(30_000) });
    assert.ok(live.status < 500, `after deploy got ${live.status}`);
  });

  it("postgres execute works without deploy; guest HTTP is 404", async () => {
    const appId = "addon-only-postgres";
    cleanAppDurable(appId);
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: appId, name: "Addon-only postgres" },
    });
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/addons`, {
      method: "POST",
      token,
      body: { kind: "postgres" },
    });

    const guest = await fetch(`${HOST_URL}/${appId}/`, {
      signal: AbortSignal.timeout(10_000),
    });
    assert.equal(guest.status, 404, await guest.clone().text());

    const res = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/postgres`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({ sql: "SELECT 7 AS n" }),
      signal: AbortSignal.timeout(180_000),
    });
    assert.equal(res.status, 200, await res.clone().text());
    const json = await res.json();
    assert.equal(json.ok, true, JSON.stringify(json));
    assert.equal(json.rows[0][0], 7);

    const guest2 = await fetch(`${HOST_URL}/${appId}/`, {
      signal: AbortSignal.timeout(10_000),
    });
    assert.equal(guest2.status, 404);

    const { deploy } = await deployApp(appId, {
      token,
      orgId,
      path: FIXTURE_PG_APP,
      timeoutMs: 300_000,
    });
    assert.equal(deploy.status, "live");
  });
});
