import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { cleanAppDurable, prepareWorkDir, sleep } from "../harness/process.mjs";
import {
  ADDON_GW_HTTP,
  API_URL,
  CONTROL_URL,
  FIXTURE_APP,
  deployApp,
  fetchRaw,
  githubWebhookSignature,
  jsonRequest,
  startControlStack,
  startLachoApi,
} from "../harness/stack.mjs";

describe("lacho-api public plane", () => {
  const appId = "api-plane-app";
  let workDir;
  let hostProc;
  let controlProc;
  let apiProc;
  let token;
  let orgId;
  let userKey;

  before(async () => {
    workDir = prepareWorkDir("lacho-api-plane");
    cleanAppDurable(appId);
    const stack = await startControlStack({
      workDir,
      hostLogPath: path.join(workDir, "host.log"),
      controlLogPath: path.join(workDir, "control.log"),
      githubWebhookSecret: "any",
    });
    hostProc = stack.hostProc;
    controlProc = stack.controlProc;
    token = stack.auth.token;
    orgId = stack.auth.orgId;

    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: appId, name: "API plane" },
    });
    await deployApp(appId, { token, orgId, path: FIXTURE_APP, addons: ["sqlite"] });

    const created = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/keys`,
      {
        method: "POST",
        token,
        body: { name: "cli", scopes: ["run"] },
      },
    );
    userKey = created.key;
    assert.match(userKey, /^lacho_sk_[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/);

    apiProc = await startLachoApi({
      logPath: path.join(workDir, "lacho-api.log"),
    });
  });

  after(async () => {
    apiProc?.kill();
    controlProc?.kill();
    hostProc?.kill();
    await sleep(300);
    apiProc?.kill9();
    controlProc?.kill9();
    hostProc?.kill9();
  });

  it("GET /health is up", async () => {
    const res = await fetch(`${API_URL}/health`);
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.equal(body.status, "ok");
  });

  it("does not expose sqlite on the public api plane", async () => {
    const res = await fetchRaw(`${API_URL}/v1/apps/${appId}/sqlite/execute`, {
      method: "POST",
      token: userKey,
      body: {
        requests: [{ type: "execute", stmt: { sql: "SELECT 1", args: [] } }],
      },
    });
    assert.equal(res.status, 404);
  });

  it("private addon-gw http executes sqlite with org key", async () => {
    const res = await fetch(`${ADDON_GW_HTTP}/v1/apps/${appId}/sqlite/execute`, {
      method: "POST",
      headers: {
        authorization: `Bearer ${token}`,
        "content-type": "application/json",
      },
      body: JSON.stringify({
        requests: [{ type: "execute", stmt: { sql: "SELECT 7 as n", args: [] } }],
      }),
    });
    assert.equal(res.status, 200, await res.clone().text());
    const json = await res.json();
    assert.equal(json.results[0].type, "ok");
    assert.equal(json.results[0].response.result.rows[0][0].value, "7");
  });

  it("private addon-gw accepts authToken query with org key", async () => {
    const res = await fetch(
      `${ADDON_GW_HTTP}/v1/apps/${appId}/sqlite/execute?authToken=${encodeURIComponent(token)}`,
      {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          requests: [{ type: "execute", stmt: { sql: "SELECT 3 as n", args: [] } }],
        }),
      },
    );
    assert.equal(res.status, 200, await res.clone().text());
    const json = await res.json();
    assert.equal(json.results[0].response.result.rows[0][0].value, "3");
  });

  it("returns 404 for non-allowlisted paths", async () => {
    const res = await fetchRaw(`${API_URL}/v1/orgs/${orgId}/apps/${appId}/env`, {
      token: userKey,
    });
    assert.equal(res.status, 404);
  });

  it("queues a run via public api with run-scoped key", async () => {
    const res = await fetch(`${API_URL}/v1/apps/${appId}/run`, {
      method: "POST",
      headers: {
        authorization: `Bearer ${userKey}`,
        "content-type": "application/json",
      },
      body: JSON.stringify({
        command: "node -e \"console.log('ok')\"",
        install: false,
        path: FIXTURE_APP,
      }),
    });
    assert.equal(res.status, 202, await res.clone().text());
    const body = await res.json();
    assert.ok(body.run_id);
    assert.equal(body.status, "queued");

    let status = "queued";
    let run;
    for (let i = 0; i < 60 && (status === "queued" || status === "running"); i++) {
      await sleep(500);
      const poll = await fetch(`${API_URL}/v1/apps/${appId}/runs/${body.run_id}`, {
        headers: { authorization: `Bearer ${userKey}` },
      });
      assert.equal(poll.status, 200, await poll.clone().text());
      run = (await poll.json()).run;
      status = run.status;
    }
    assert.equal(status, "succeeded", JSON.stringify(run));
    assert.match(String(run.log || ""), /ok/);
  });

  it("forwards github webhook to control", async () => {
    const body = JSON.stringify({
      ref: "refs/heads/main",
      repository: { full_name: "acme/nope" },
      commits: [],
    });
    const res = await fetch(`${API_URL}/v1/webhooks/github`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-github-event": "push",
        "x-hub-signature-256": githubWebhookSignature("any", body),
      },
      body,
    });
    assert.equal(res.status, 200);
    const json = await res.json();
    assert.equal(json.ok, true);
  });

  it("clears an org binding when GitHub deletes the installation", async () => {
    const installationId = 987654;
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/github`, {
      method: "PUT",
      token,
      body: { installation_id: installationId },
    });

    const body = JSON.stringify({
      action: "deleted",
      installation: { id: installationId },
      sender: { login: "octocat" },
    });
    const forged = await fetch(`${API_URL}/v1/webhooks/github`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-github-event": "installation",
        "x-hub-signature-256": "sha256=deadbeef",
      },
      body,
    });
    assert.equal(forged.status, 401);
    assert.equal(
      (await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/github`, { token }))
        .installation_id,
      installationId,
    );

    const deleted = await fetch(`${API_URL}/v1/webhooks/github`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "x-github-event": "installation",
        "x-hub-signature-256": githubWebhookSignature("any", body),
      },
      body,
    });
    assert.equal(deleted.status, 200);
    assert.deepEqual(await deleted.json(), {
      ok: true,
      installation_id: installationId,
      cleared: 1,
    });
    assert.equal(
      (await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/github`, { token }))
        .installation_id,
      null,
    );
  });

  it("revoked key fails on api run", async () => {
    const created = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/keys`,
      {
        method: "POST",
        token,
        body: { name: "api-revoke", scopes: ["run"] },
      },
    );
    await fetchRaw(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/keys/${created.id}`,
      { method: "DELETE", token },
    );

    const res = await fetchRaw(`${API_URL}/v1/apps/${appId}/run`, {
      method: "POST",
      token: created.key,
      body: { command: "true", install: false, path: FIXTURE_APP },
    });
    assert.equal(res.status, 401);
  });
});
