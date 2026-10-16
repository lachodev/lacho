import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { CONTROL_URL, FIXTURE_APP } from "../harness/paths.mjs";
import {
  cleanAppDurable,
  prepareWorkDir,
  sleep,
  waitForLogMatch,
} from "../harness/process.mjs";
import {
  appUrl,
  deployApp,
  fetchRaw,
  forceCold,
  jsonRequest,
  jsonRequestRaw,
  startControlStack,
  warmHeader,
} from "../harness/stack.mjs";

const STARTER_CPU = 1_000_000_000_000_000;
const STARTER_MEM = 536_870_912;
const APP_A = "orgplan-a";
const APP_B = "orgplan-b";

describe("org plans, usage, and host quotas", { concurrency: false }, () => {
  let workDir;
  let hostProc;
  let controlProc;
  let token;
  let orgId;
  let hostLogPath;
  let dbPath;

  before(async () => {
    workDir = prepareWorkDir("control-org-plans");
    cleanAppDurable(APP_A);
    cleanAppDurable(APP_B);
    hostLogPath = path.join(workDir, "host.log");
    dbPath = path.join(workDir, "lacho.db");
    const stack = await startControlStack({
      workDir,
      hostLogPath,
      controlLogPath: path.join(workDir, "control.log"),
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

  function insertPlan({ id, name, cpu, memory, maxApps }) {
    execFileSync("sqlite3", [
      dbPath,
      `INSERT INTO plans (id, name, cpu_cycles_monthly, memory_bytes, max_apps) VALUES ('${id}', '${name}', ${cpu}, ${memory}, ${maxApps});`,
    ]);
  }

  async function patchPlan(planId) {
    return jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/plan`, {
      method: "PATCH",
      token,
      body: { plan_id: planId },
    });
  }

  async function waitPlanOnHost({ memory, cpu }) {
    const mem = memory != null ? `memory=${memory}` : "memory=";
    const cpuPart = cpu != null ? `cpu_cap=${cpu}` : "";
    const re = cpuPart
      ? new RegExp(`org plan applied for ${orgId} ${mem} ${cpuPart}`)
      : new RegExp(`org plan applied for ${orgId} ${mem}`);
    await waitForLogMatch(hostLogPath, re);
  }

  it("lists play and reports sleeping usage before deploy", async () => {
    const plans = await jsonRequest(`${CONTROL_URL}/v1/plans`, { token });
    assert.equal(plans.plans.some((p) => p.id === "play"), true);

    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: APP_A, name: "Plan A" },
    });
    await waitPlanOnHost({ memory: STARTER_MEM });

    const usage = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/usage`, { token });
    assert.equal(usage.apps, 1);
    assert.equal(usage.max_apps, 5);
    assert.equal(usage.memory_max_bytes, STARTER_MEM);
    assert.equal(usage.cpu_cycles_max, STARTER_CPU);
    const row = usage.apps_breakdown.find((a) => a.app_id === APP_A);
    assert.deepEqual(row, {
      app_id: APP_A,
      running: false,
      memory_bytes: 0,
      cpu_cycles: 0,
      memory_parts: [],
    });

    const detail = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${APP_A}`, {
      token,
    });
    assert.equal(detail.app.app_id, APP_A);
    assert.equal(detail.usage, undefined);
  });

  it("shows running memory after a request", async () => {
    const { deploy } = await deployApp(APP_A, {
      token,
      orgId,
      path: FIXTURE_APP,
      addons: ["sqlite"],
    });
    assert.equal(deploy.status, "live");

    const created = await jsonRequest(appUrl(APP_A, "/todos"), {
      method: "POST",
      body: { title: "usage" },
    });
    assert.equal(created.title, "usage");

    const usage = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/usage`, { token });
    const row = usage.apps_breakdown.find((a) => a.app_id === APP_A);
    assert.equal(row.running, true);
    assert.ok(row.memory_bytes > 0, `expected live memory, got ${row.memory_bytes}`);
    assert.ok(row.cpu_cycles > 0, `expected cpu cycles, got ${row.cpu_cycles}`);
    assert.equal(usage.memory_bytes, row.memory_bytes);
    const partSum = (row.memory_parts ?? []).reduce((n, p) => n + p.memory_bytes, 0);
    assert.equal(partSum, row.memory_bytes, "memory_parts must sum to memory_bytes");
    assert.ok(
      (row.memory_parts ?? []).some((p) => p.kind === "app" && p.memory_bytes > 0),
      "expected app heap in memory_parts",
    );
    assert.ok(
      (row.memory_parts ?? []).some((p) => p.kind === "sqlite" && p.memory_bytes > 0),
      "expected sqlite heap in memory_parts",
    );

    const detail = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${APP_A}`, {
      token,
    });
    assert.equal(detail.app.app_id, APP_A);
    assert.equal(detail.usage, undefined);
  });

  it("usage still reports live memory while the isolate is busy", async () => {
    const busy = fetch(appUrl(APP_A, "/bcrypt"));
    const polls = Array.from({ length: 8 }, () =>
      jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/usage`, { token }),
    );
    const results = await Promise.all(polls);
    for (const usage of results) {
      const row = usage.apps_breakdown.find((a) => a.app_id === APP_A);
      assert.equal(row?.running, true);
      assert.ok(
        (row?.memory_bytes ?? 0) > 0,
        `busy isolate must not report 0 memory, got ${row?.memory_bytes}`,
      );
    }
    const res = await busy;
    assert.equal(res.status, 200, await res.text());
  });

  it("repeated requests do not grow isolate memory without bound", async () => {
    const warm = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/usage`, { token });
    const before = warm.apps_breakdown.find((a) => a.app_id === APP_A)?.memory_bytes ?? 0;
    assert.ok(before > 0, "need a warm isolate");

    for (let i = 0; i < 40; i++) {
      const res = await fetch(appUrl(APP_A, "/todos"));
      assert.equal(res.status, 200, await res.text());
    }

    const later = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/usage`, { token });
    const row = later.apps_breakdown.find((a) => a.app_id === APP_A);
    assert.equal(row?.running, true);
    const after = row?.memory_bytes ?? 0;
    assert.ok(after > 0, "usage must still see live memory");
    const delta = after - before;
    assert.ok(
      delta < 8 * 1024 * 1024,
      `isolate leaked ${delta} bytes over 40 requests (warm=${before} now=${after})`,
    );
  });

  it("plan PATCH resizes the host pool without evicting a warm slot", async () => {
    insertPlan({
      id: "roomy",
      name: "Roomy",
      cpu: STARTER_CPU,
      memory: STARTER_MEM * 2,
      maxApps: 20,
    });
    await patchPlan("roomy");
    await waitPlanOnHost({ memory: STARTER_MEM * 2 });

    const warm = await fetch(appUrl(APP_A, "/todos"));
    assert.equal(warm.status, 200);
    assert.equal(warmHeader(warm), "hit");

    const usage = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/usage`, { token });
    assert.equal(usage.memory_max_bytes, STARTER_MEM * 2);
  });

  it("LRU-sleeps an idle same-org app when a cold wake cannot fit", async () => {
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: APP_B, name: "Plan B" },
    });
    const { deploy } = await deployApp(APP_B, {
      token,
      orgId,
      path: FIXTURE_APP,
      addons: ["sqlite"],
    });
    assert.equal(deploy.status, "live");

    const usage = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/usage`, { token });
    const used = usage.memory_bytes;
    assert.ok(used > 0, "need a live guest to size the tight plan");

    insertPlan({
      id: "tight",
      name: "Tight",
      cpu: STARTER_CPU,
      memory: used,
      maxApps: 20,
    });
    await patchPlan("tight");
    await waitPlanOnHost({ memory: used });

    await forceCold(APP_B);
    const res = await fetchRaw(appUrl(APP_B, "/todos"));
    assert.equal(res.status, 200, res.text);
    await waitForLogMatch(hostLogPath, /slept \(org memory LRU\)/);

    const a = await fetch(appUrl(APP_A, "/todos"));
    assert.equal(a.status, 200);
    assert.equal(warmHeader(a), "cold");
  });

  it("returns 503 when the org memory pool cannot admit a cold wake", async () => {
    insertPlan({
      id: "tiny-mem",
      name: "Tiny mem",
      cpu: STARTER_CPU,
      memory: 1,
      maxApps: 20,
    });
    await patchPlan("tiny-mem");
    await waitPlanOnHost({ memory: 1 });
    await forceCold(APP_A);
    await forceCold(APP_B);

    const res = await fetchRaw(appUrl(APP_A, "/todos"));
    assert.equal(res.status, 503);
    assert.match(res.text, /<!doctype html/i);
    assert.match(res.text, /out of memory/i);
  });

  it("returns 429 after the org CPU cap is exhausted", async () => {
    insertPlan({
      id: "tiny-cpu",
      name: "Tiny CPU",
      cpu: 1,
      memory: STARTER_MEM,
      maxApps: 20,
    });
    await patchPlan("tiny-cpu");
    await waitPlanOnHost({ memory: STARTER_MEM, cpu: 1 });

    let saw429 = false;
    for (let i = 0; i < 2; i++) {
      const res = await fetchRaw(appUrl(APP_A, "/todos"));
      if (res.status === 429) {
        assert.match(res.text, /<!doctype html/i);
        assert.match(res.text, /CPU for the current period/i);
        saw429 = true;
        break;
      }
      assert.equal(res.status, 200, res.text);
    }
    assert.ok(saw429, "expected 429 org cpu cycle cap reached");
  });

  it("returns 409 when the plan app limit is reached", async () => {
    insertPlan({
      id: "solo",
      name: "Solo",
      cpu: STARTER_CPU,
      memory: STARTER_MEM,
      maxApps: 1,
    });
    await patchPlan("solo");

    const res = await jsonRequestRaw(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: "orgplan-c", name: "Over limit" },
    });
    assert.equal(res.status, 409);
    assert.equal(res.body.error, "plan app limit reached");
  });
});
