import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import {
  ensureControlBinary,
  ensureEdgeBinary,
  ensureHostBinary,
  ensureLachoJsApp,
} from "../harness/build.mjs";
import {
  CONTROL_DIR,
  CONTROL_URL,
  EDGE_DIR,
  EDGE_URL,
  HOST_DIR,
  HOST_URL,
  ORCH_TOKEN,
  TEST_PLATFORM_ORG_KEY,
} from "../harness/paths.mjs";
import {
  killPorts,
  prepareWorkDir,
  sleep,
  spawnProcess,
  waitForEdgeHealth,
  waitForHttp,
  waitForLogMatch,
  waitForPath,
  writeControlConfig,
  writeEdgeConfig,
  writeHostConfig,
} from "../harness/process.mjs";
import { jsonRequest, stopControlStack } from "../harness/stack.mjs";

/**
 * Catch the real failure: control already has routes in its snapshot, but edge
 * was offline (or those routes were never pending orch commands). On orch
 * connect, edge must receive a full reconcile — not only leftover pendings.
 * Custom-domain PEMs are the same: one live upsert_cert each, not a pending row.
 */
describe("orch edge connect syncs routing and cert snapshots", () => {
  const appId = "late-edge-app";
  let workDir;
  let hostProc;
  let controlProc;
  let edgeProc;
  let auth;
  let dbPath;

  before(async () => {
    ensureHostBinary();
    ensureEdgeBinary();
    ensureLachoJsApp();
    const controlBin = ensureControlBinary();
    workDir = prepareWorkDir("control-orch-edge-sync");
    dbPath = path.join(workDir, "lacho.db");
    killPorts([8080, 3001, 9090]);
    await sleep(400);

    const cfgPath = writeControlConfig(workDir, { edge: true });
    execFileSync(controlBin, ["migrate", "--config", cfgPath], {
      cwd: CONTROL_DIR,
      stdio: "pipe",
    });
    const hostLog = path.join(workDir, "host.log");
    const hostConfigPath = writeHostConfig(workDir);
    hostProc = spawnProcess(
      "lacho-host",
      path.join(HOST_DIR, "target/release/lacho-host"),
      ["--config", hostConfigPath],
      {
        cwd: HOST_DIR,
        logPath: hostLog,
      },
    );
    await waitForHttp(`${HOST_URL}/`);

    const controlLog = path.join(workDir, "control.log");
    controlProc = spawnProcess(
      "lacho-control",
      controlBin,
      ["--config", cfgPath],
      {
        cwd: CONTROL_DIR,
        logPath: controlLog,
      },
    );
    await waitForHttp(`${CONTROL_URL}/health`);
    await waitForLogMatch(hostLog, /orch: connected to control/);
    await waitForLogMatch(controlLog, /orch host registered/);

    const provisioned = await jsonRequest(`${CONTROL_URL}/v1/provision`, {
      method: "POST",
      token: TEST_PLATFORM_ORG_KEY,
      body: { name: "edge-sync", token_name: "t" },
    });
    auth = { token: provisioned.token, orgId: provisioned.org.id };

    // Create app while edge is down — the route exists in control's database.
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${auth.orgId}/apps`, {
      method: "POST",
      token: auth.token,
      body: { app_id: appId, name: "Late edge" },
    });

    const customHost = "www.late-edge.test";
    execFileSync("sqlite3", [
      dbPath,
      `INSERT INTO app_domains (id, app_id, hostname, status, verified_at)
       VALUES ('dom-late', '${appId}', '${customHost}', 'active', datetime('now'));
       INSERT INTO app_certs (id, hostname, app_id, issuer, cert_pem, key_pem, not_before, not_after)
       VALUES ('crt-late', '${customHost}', '${appId}', 'self_signed', 'TESTCERT', 'TESTKEY',
               '2020-01-01T00:00:00Z', '2030-01-01T00:00:00Z');`,
    ]);

    // Drop edge orch rows so this matches "route exists in DB, nothing pending"
    // (apps created before orch, or already acked while edge was empty).
    execFileSync("sqlite3", [
      dbPath,
      "DELETE FROM orch_commands WHERE target = 'edge';",
    ]);
  });

  after(async () => {
    await stopControlStack({ hostProc, controlProc, edgeProc });
  });

  it("edge that starts later receives routes that had no pending orch commands", async () => {
    const edgeLog = path.join(workDir, "edge.log");
    const { cfgPath } = writeEdgeConfig(workDir);
    edgeProc = spawnProcess(
      "lacho-edge",
      path.join(EDGE_DIR, "target/release/lacho-edge"),
      ["--config", cfgPath],
      {
        cwd: EDGE_DIR,
        logPath: edgeLog,
      },
    );
    await waitForHttp(`${EDGE_URL}/health`);
    await waitForLogMatch(edgeLog, /orch: connected to control/);

    const health = await waitForEdgeHealth(EDGE_URL, (h) => h.routes >= 1);
    assert.ok(health.routes >= 1, `edge missing routes after connect; got ${health.routes}`);

    const certPath = path.join(workDir, "edge-state", "certs", "www.late-edge.test", "cert.pem");
    await waitForPath(certPath);
    const certs = await waitForEdgeHealth(EDGE_URL, (h) => h.certs >= 1);
    assert.ok(certs.certs >= 1, `edge missing certs after connect; got ${certs.certs}`);
  });
});
