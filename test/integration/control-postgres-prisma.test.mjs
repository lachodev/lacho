import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { cleanAppDurable, prepareWorkDir, sleep } from "../harness/process.mjs";
import {
  CONTROL_URL,
  FIXTURE_PRISMA_PG_APP,
  deployApp,
  jsonRequest,
  startControlStack,
} from "../harness/stack.mjs";

/**
 * Real Prisma 7 `migrate deploy` over addon-gw — same path as analytics.
 * Catches portal / unexpected-message wire faults that unit Sync batches miss.
 */
describe("postgres prisma migrate deploy", { concurrency: false }, () => {
  const appId = "e2e-prisma-pg";
  let workDir;
  let hostProc;
  let controlProc;
  let token;
  let orgId;

  before(async () => {
    workDir = prepareWorkDir("control-postgres-prisma");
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

    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: appId, name: "Prisma Postgres E2E" },
    });
  });

  after(async () => {
    controlProc?.kill();
    hostProc?.kill();
    await sleep(300);
    controlProc?.kill9();
    hostProc?.kill9();
  });

  it("deploy runs prisma migrate deploy against addon-gw", async () => {
    await deployApp(appId, {
      token,
      orgId,
      path: FIXTURE_PRISMA_PG_APP,
      addons: ["postgres"],
      timeoutMs: 300_000,
    });

    const res = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/postgres/execute`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({
        sql: "SELECT tablename FROM pg_tables WHERE schemaname = 'public' AND tablename IN ('widgets','events','sessions','accounts','websites','page_stats','referrers','_prisma_migrations') ORDER BY 1",
      }),
      signal: AbortSignal.timeout(60_000),
    });
    assert.equal(res.status, 200, await res.clone().text());
    const json = await res.json();
    assert.equal(json.ok, true, JSON.stringify(json));
    const names = (json.rows || []).map((r) => r[0]);
    assert.deepEqual(
      names,
      [
        "_prisma_migrations",
        "accounts",
        "events",
        "page_stats",
        "referrers",
        "sessions",
        "websites",
        "widgets",
      ],
    );
  });

  it("second deploy migrate deploy is a no-op (no P3009 / portal)", async () => {
    await deployApp(appId, {
      token,
      orgId,
      path: FIXTURE_PRISMA_PG_APP,
      timeoutMs: 300_000,
    });

    const res = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/postgres/execute`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({
        sql: "SELECT COUNT(*)::int FROM _prisma_migrations WHERE finished_at IS NOT NULL",
      }),
      signal: AbortSignal.timeout(60_000),
    });
    assert.equal(res.status, 200, await res.clone().text());
    const json = await res.json();
    assert.equal(json.ok, true, JSON.stringify(json));
    assert.equal(json.rows[0][0], 1);
  });

  it("wipe postgres then migrate deploy applies 01_init again", async () => {
    const del = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/addons/postgres`, {
      method: "DELETE",
      headers: { authorization: `Bearer ${token}` },
      signal: AbortSignal.timeout(120_000),
    });
    assert.equal(del.status, 204, await del.clone().text());

    const attach = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/addons`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({ kind: "postgres" }),
      signal: AbortSignal.timeout(60_000),
    });
    assert.ok(attach.status === 200 || attach.status === 201, await attach.clone().text());

    await deployApp(appId, {
      token,
      orgId,
      path: FIXTURE_PRISMA_PG_APP,
      timeoutMs: 300_000,
    });

    const res = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/postgres/execute`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({
        sql: "SELECT migration_name, finished_at IS NOT NULL AS done FROM _prisma_migrations",
      }),
      signal: AbortSignal.timeout(60_000),
    });
    assert.equal(res.status, 200, await res.clone().text());
    const json = await res.json();
    assert.equal(json.ok, true, JSON.stringify(json));
    assert.equal(json.rows.length, 1);
    assert.equal(json.rows[0][0], "01_init");
    assert.equal(json.rows[0][1], true);
  });
});
