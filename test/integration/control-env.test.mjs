import assert from "node:assert/strict";
import { existsSync, readFileSync, statSync } from "node:fs";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { CONTROL_URL, HOST_DIR } from "../harness/paths.mjs";
import { appDurableDir, cleanAppDurable, prepareWorkDir, sleep } from "../harness/process.mjs";
import { jsonRequest, startControlStack } from "../harness/stack.mjs";

describe("app env (host env.json via control API)", { concurrency: false }, () => {
  const appId = "env-app";
  const otherAppId = "env-other";
  let workDir;
  let hostProc;
  let controlProc;
  let token;
  let orgId;

  before(async () => {
    workDir = prepareWorkDir("app-env");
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

    for (const id of [appId, otherAppId]) {
      await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
        method: "POST",
        token,
        body: { app_id: id, name: id },
      });
    }
  });

  after(async () => {
    controlProc?.kill();
    hostProc?.kill();
    await sleep(300);
    controlProc?.kill9();
    hostProc?.kill9();
  });

  it("rejects env access without token", async () => {
    const res = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/env`);
    assert.equal(res.status, 401);
  });

  it("PUT writes host env.json; GET lists keys only", async () => {
    const put = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/env`, {
      method: "PUT",
      token,
      body: {
        API_URL: "https://api.example.com",
        API_KEY: "secret-key-value",
      },
    });
    assert.deepEqual(put.keys.sort(), ["API_KEY", "API_URL"]);
    assert.ok(put.updated_at);

    const get = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/env`, { token });
    assert.deepEqual(get.keys.sort(), ["API_KEY", "API_URL"]);
    assert.equal(get.API_URL, undefined);
    assert.equal(get.API_KEY, undefined);

    const envPath = path.join(appDurableDir(appId, orgId), "env.json");
    const raw = readFileSync(envPath, "utf8");
    const onDisk = JSON.parse(raw);
    assert.equal(onDisk.v, 2);
    assert.ok(typeof onDisk.entries.API_URL === "string");
    assert.ok(onDisk.entries.API_URL.length > 20);
    assert.equal(onDisk.API_URL, undefined);
    assert.equal(raw.includes("https://api.example.com"), false);
    assert.equal(raw.includes("secret-key-value"), false);
    assert.equal(statSync(envPath).mode & 0o777, 0o600);

    const keyPath = path.join(appDurableDir(appId, orgId), "env.key");
    assert.equal(readFileSync(keyPath, "utf8").trim().length, 44);
    assert.equal(statSync(keyPath).mode & 0o777, 0o600);
  });

  it("env is isolated per app_id", async () => {
    const otherPath = path.join(appDurableDir(otherAppId, orgId), "env.json");
    assert.equal(existsSync(otherPath), false, "other app should not inherit env.json");

    const otherGet = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${otherAppId}/env`, { token });
    assert.deepEqual(otherGet.keys, []);
  });

  it("PUT merges keys; DELETE can remove specific keys", async () => {
    // Start from a clean slate — earlier tests may have left keys on this app.
    await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/env`, {
      method: "DELETE",
      headers: { Authorization: `Bearer ${token}` },
    }).then((r) => assert.equal(r.status, 204));

    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/env`, {
      method: "PUT",
      token,
      body: { FIRST: "one", KEEP: "keep-me" },
    });
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/env`, {
      method: "PUT",
      token,
      body: { SECOND: "two" },
    });
    let get = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/env`, { token });
    assert.deepEqual(get.keys.sort(), ["FIRST", "KEEP", "SECOND"]);

    await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/env`, {
      method: "DELETE",
      headers: {
        Authorization: `Bearer ${token}`,
        "Content-Type": "application/json",
      },
      body: JSON.stringify({ keys: ["FIRST"] }),
    }).then((r) => assert.equal(r.status, 204));

    get = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/env`, { token });
    assert.deepEqual(get.keys.sort(), ["KEEP", "SECOND"]);
  });

  it("DELETE clears host env.json", async () => {
    await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/env`, {
      method: "DELETE",
      headers: { Authorization: `Bearer ${token}` },
    }).then((r) => assert.equal(r.status, 204));

    const get = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/env`, { token });
    assert.deepEqual(get.keys, []);
  });
});
