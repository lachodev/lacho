import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { cleanAppDurable, prepareWorkDir, sleep } from "../harness/process.mjs";
import {
  CONTROL_URL,
  FIXTURE_APP,
  deployApp,
  fetchRaw,
  jsonRequest,
  startControlStack,
} from "../harness/stack.mjs";

describe("scoped API keys (HMAC)", () => {
  const appId = "keys-app";
  const otherAppId = "keys-other";
  let workDir;
  let hostProc;
  let controlProc;
  let token;
  let orgId;

  before(async () => {
    workDir = prepareWorkDir("control-api-keys");
    cleanAppDurable(appId);
    cleanAppDurable(otherAppId);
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
      body: { app_id: appId, name: "Keys App" },
    });
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: otherAppId, name: "Keys Other" },
    });
    await deployApp(appId, { token, orgId, path: FIXTURE_APP, addons: ["sqlite"] });
  });

  after(async () => {
    controlProc?.kill();
    hostProc?.kill();
    await sleep(300);
    controlProc?.kill9();
    hostProc?.kill9();
  });

  it("mints a run-scoped key once and lists metadata without the secret", async () => {
    const created = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/keys`,
      {
        method: "POST",
        token,
        body: { name: "runner", scopes: ["run"] },
      },
    );
    assert.ok(created.key);
    assert.ok(created.id);
    assert.deepEqual(created.scopes, ["run"]);
    assert.match(created.key, /^lacho_sk_[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/);
    assert.ok(created.key.length < 120, `key too long: ${created.key.length}`);

    const me = await jsonRequest(`${CONTROL_URL}/v1/me`, { token: created.key });
    assert.equal(me.role, "api_key");
    assert.equal(me.app_id, appId);
    assert.deepEqual(me.scopes, ["run"]);

    const listed = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/keys`,
      { token },
    );
    assert.deepEqual(listed.available_scopes, ["run"]);
    const row = listed.keys.find((k) => k.id === created.id);
    assert.ok(row);
    assert.equal(row.name, "runner");
    assert.equal(row.key, undefined);
    assert.ok(row.prefix);
    assert.match(row.prefix, /^lacho_sk_/);
  });

  it("run-scoped key can queue a one-off command", async () => {
    const created = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/keys`,
      {
        method: "POST",
        token,
        body: { name: "exec", scopes: ["run"] },
      },
    );

    const res = await fetch(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/run`,
      {
        method: "POST",
        headers: {
          authorization: `Bearer ${created.key}`,
          "content-type": "application/json",
        },
        body: JSON.stringify({
          command: "node -e \"console.log(1)\"",
          install: false,
          path: FIXTURE_APP,
        }),
      },
    );
    assert.equal(res.status, 202, await res.clone().text());
    const body = await res.json();
    assert.ok(body.run_id);
  });

  it("scoped key cannot hit non-run org routes", async () => {
    const created = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/keys`,
      {
        method: "POST",
        token,
        body: { name: "blocked", scopes: ["run"] },
      },
    );
    const res = await fetchRaw(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/env`,
      { token: created.key },
    );
    assert.equal(res.status, 403);
    assert.match(res.text, /scoped api key cannot access this route/i);
  });

  it("scoped key is rejected for a different app", async () => {
    const created = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/keys`,
      {
        method: "POST",
        token,
        body: { name: "cross-app", scopes: ["run"] },
      },
    );
    const res = await fetchRaw(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${otherAppId}/run`,
      {
        method: "POST",
        token: created.key,
        body: { command: "true", install: false, path: FIXTURE_APP },
      },
    );
    assert.equal(res.status, 403);
    assert.match(res.text, /app mismatch/i);
  });

  it("rejects unsupported user scopes on create (sqlite/postgres/admin)", async () => {
    for (const scope of ["sqlite", "postgres", "admin"]) {
      const res = await fetchRaw(
        `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/keys`,
        {
          method: "POST",
          token,
          body: { name: `bad-${scope}`, scopes: [scope] },
        },
      );
      assert.equal(res.status, 400, scope);
      assert.match(res.text, /unsupported scope/i);
    }
  });

  it("revoked key is rejected", async () => {
    const created = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/keys`,
      {
        method: "POST",
        token,
        body: { name: "to-revoke", scopes: ["run"] },
      },
    );

    const del = await fetchRaw(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/keys/${created.id}`,
      { method: "DELETE", token },
    );
    assert.equal(del.status, 204);

    const res = await fetchRaw(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/run`,
      {
        method: "POST",
        token: created.key,
        body: { command: "true", install: false, path: FIXTURE_APP },
      },
    );
    assert.equal(res.status, 401);
  });

  it("org key still works for sqlite execute", async () => {
    const res = await fetch(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/sqlite/execute`,
      {
        method: "POST",
        headers: {
          authorization: `Bearer ${token}`,
          "content-type": "application/json",
        },
        body: JSON.stringify({
          requests: [{ type: "execute", stmt: { sql: "SELECT 2 as n", args: [] } }],
        }),
      },
    );
    assert.equal(res.status, 200);
  });
});
