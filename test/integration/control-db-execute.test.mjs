import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { cleanAppDurable, prepareWorkDir, sleep } from "../harness/process.mjs";
import {
  FIXTURE_APP,
  deployApp,
  jsonRequest,
  startControlStack,
} from "../harness/stack.mjs";
import { CONTROL_URL } from "../harness/paths.mjs";

describe("control sqlite/execute e2e", () => {
  const appId = "e2e-db-execute";
  let workDir;
  let hostProc;
  let controlProc;
  let authToken;
  let orgId;

  before(async () => {
    workDir = prepareWorkDir("control-db-execute");
    cleanAppDurable(appId);
    const stack = await startControlStack({
      workDir,
      hostLogPath: path.join(workDir, "host.log"),
      controlLogPath: path.join(workDir, "control.log"),
    });
    hostProc = stack.hostProc;
    controlProc = stack.controlProc;
    const auth = stack.auth;
    authToken = auth.token;
    orgId = auth.orgId;

    // Create app (default state includes sqlite)
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token: authToken,
      body: {
        app_id: appId,
        name: "E2E DB Execute",
      },
    });

    // Deploy app to ensure sandbox is ready
    await deployApp(appId, { token: authToken, orgId, path: FIXTURE_APP, addons: ["sqlite"] });
  });

  after(async () => {
    controlProc?.kill();
    hostProc?.kill();
    await sleep(300);
    controlProc?.kill9();
    hostProc?.kill9();
  });

  it("can execute a LibSQL query natively through the proxy", async () => {
    // Send LibSQL query to the control endpoint
    const res = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/sqlite/execute`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "authorization": `Bearer ${authToken}`,
      },
      body: JSON.stringify({
        requests: [
          {
            type: "execute",
            stmt: { sql: "SELECT 1 as val", args: [] },
          },
        ],
        baton: null,
      }),
    });

    assert.equal(res.status, 200, "Expected 200 OK from sqlite/execute");
    const json = await res.json();

    assert.ok(json.results, "Response should have a 'results' array");
    assert.equal(json.results.length, 1);
    
    const firstResult = json.results[0];
    assert.equal(firstResult.type, "ok");
    
    const responseData = firstResult.response.result;
    assert.ok(responseData, "Response result should be present");
    assert.equal(responseData.cols[0].name, "val");
    assert.equal(responseData.rows[0][0].value, "1");

    const res2 = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/sqlite/execute`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "authorization": `Bearer ${authToken}`,
      },
      body: `{"requests":[{"type":"execute","stmt":{"sql":"SELECT m.name as tableName FROM sqlite_master AS m JOIN pragma_table_xinfo(m.name) AS p","args":[],"named_args":[],"want_rows":true}},{"type":"close"}]}`,
    });
    const txt = await res2.text();
    console.log("RESPONSE 2:", txt);
    assert.equal(res2.status, 200, "Expected 200 OK from sqlite/execute");
  });

  it("can execute a batched LibSQL payload natively through the proxy", async () => {
    const res = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/sqlite/execute`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        "authorization": `Bearer ${authToken}`,
      },
      body: JSON.stringify({
        requests: [
          {
            type: "store_sql",
            sql_id: 0,
            sql: "CREATE TABLE IF NOT EXISTS hrana_batch_test (id INTEGER)",
          },
          {
            type: "store_sql",
            sql_id: 1,
            sql: "INSERT INTO hrana_batch_test (id) VALUES (42)",
          },
          {
            type: "batch",
            batch: {
              steps: [
                {
                  stmt: { sql_id: 0, args: [] },
                },
                {
                  stmt: { sql_id: 1, args: [] },
                }
              ]
            }
          },
          {
            type: "close",
          }
        ]
      }),
    });

    assert.equal(res.status, 200, "Expected 200 OK from sqlite/execute");
    const json = await res.json();
    assert.ok(json.results, "Response should have a 'results' array");
    assert.equal(json.results.length, 4);

    assert.equal(json.results[0].response.type, "store_sql");
    assert.equal(json.results[1].response.type, "store_sql");
    assert.equal(json.results[2].response.type, "batch");
    assert.equal(json.results[3].response.type, "close");

    const batchResult = json.results[2].response.result;
    assert.equal(batchResult.step_results.length, 2);
    
    // Test the insert step actually affected 1 row
    assert.equal(batchResult.step_results[1].affected_row_count, 1);
  });

  it("rejects when the app has no sqlite addon", async () => {
    const bareId = "e2e-db-no-sqlite";
    cleanAppDurable(bareId);
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token: authToken,
      body: {
        app_id: bareId,
        name: "No SQLite",
      },
    });

    const res = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${bareId}/sqlite/execute`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${authToken}`,
      },
      body: JSON.stringify({
        requests: [{ type: "execute", stmt: { sql: "SELECT 1", args: [] } }],
      }),
    });
    assert.equal(res.status, 400);
    const body = await res.json();
    assert.match(String(body.error || ""), /sqlite addon is not attached/i);
  });
});
