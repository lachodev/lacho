import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import {
  ensureControlBinary,
  ensureHostBinary,
  ensureLachoJsApp,
} from "../harness/build.mjs";
import {
  CONTROL_DIR,
  CONTROL_URL,
  HOST_DIR,
  HOST_URL,
  TEST_PLATFORM_ORG_KEY,
} from "../harness/paths.mjs";
import {
  killPorts,
  prepareWorkDir,
  sleep,
  spawnProcess,
  waitForHostPolicy,
  waitForHttp,
  waitForLogMatch,
  writeControlConfig,
  writeHostConfig,
} from "../harness/process.mjs";
import { jsonRequest, stopControlStack } from "../harness/stack.mjs";

/**
 * Durable orch: control can enqueue before host is up; host reconnect restores pending.
 */
describe("control orch durable delivery", () => {
  let workDir;
  let controlProc;
  let hostProc;
  let auth;

  before(async () => {
    ensureHostBinary();
    ensureLachoJsApp();
    const controlBin = ensureControlBinary();
    workDir = prepareWorkDir("control-orch");
    killPorts([8080, 3001]);
    await sleep(400);

    const cfgPath = writeControlConfig(workDir);
    execFileSync(controlBin, ["migrate", "--config", cfgPath], {
      cwd: CONTROL_DIR,
      stdio: "pipe",
    });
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

    const hostLog = path.join(workDir, "register-host.log");
    const hostConfigPath = writeHostConfig(workDir);
    hostProc = await startHost(hostLog, hostConfigPath);
    await waitForLogMatch(controlLog, /orch host registered/);

    const provisioned = await jsonRequest(`${CONTROL_URL}/v1/provision`, {
      method: "POST",
      token: TEST_PLATFORM_ORG_KEY,
      body: { name: "orch-test", token_name: "t" },
    });
    auth = {
      token: provisioned.token,
      orgId: provisioned.org.id,
    };

    hostProc.kill9();
    hostProc = null;
    killPorts([8080]);
    await sleep(400);

    // Create app while host is DOWN — must succeed (queued in SQL).
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${auth.orgId}/apps`, {
      method: "POST",
      token: auth.token,
      body: {
        app_id: "orch-app",
        name: "orch",
        limits: { http: { request_size: "3mb" } },
      },
    });
  });

  after(async () => {
    await stopControlStack({ controlProc, hostProc });
  });

  it("applies pending policy when host starts after control", async () => {
    const hostLog = path.join(workDir, "host.log");
    const hostConfigPath = writeHostConfig(workDir);
    hostProc = await startHost(hostLog, hostConfigPath);
    await waitForLogMatch(hostLog, /orch: connected to control/);

    const policy = await waitForHostPolicy(
      "orch-app",
      (p) => p?.http?.request_size === "3mb",
      { effective: false },
    );
    assert.equal(policy.http.request_size, "3mb");
  });

  it("restores patch while host was restarted", async () => {
    hostProc?.kill9();
    killPorts([8080]);
    await sleep(500);

    await jsonRequest(`${CONTROL_URL}/v1/orgs/${auth.orgId}/apps/orch-app`, {
      method: "PATCH",
      token: auth.token,
      body: { limits: { http: { request_size: "5mb" } } },
    });

    const hostLog = path.join(workDir, "host-restart.log");
    const hostConfigPath = writeHostConfig(workDir);
    hostProc = await startHost(hostLog, hostConfigPath);
    await waitForLogMatch(hostLog, /orch: connected to control/);

    await waitForHostPolicy(
      "orch-app",
      (p) => p?.http?.request_size === "5mb",
      { effective: false },
    );
  });
});

async function startHost(logPath, hostConfigPath) {
  const hostBin = path.join(HOST_DIR, "target/release/lacho-host");
  const proc = spawnProcess("lacho-host", hostBin, ["--config", hostConfigPath], {
    cwd: HOST_DIR,
    logPath,
  });
  await waitForHttp(`${HOST_URL}/`);
  return proc;
}
