import assert from "node:assert/strict";
import net from "node:net";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { cleanAppDurable, prepareWorkDir, sleep } from "../harness/process.mjs";
import {
  CONTROL_URL,
  FIXTURE_PG_APP,
  HOST_URL,
  POSTGRES_LISTEN,
  deployApp,
  forceCold,
  jsonRequest,
  startControlStack,
} from "../harness/stack.mjs";

const SSL_CODE = 80877103;
const PROTOCOL_3 = 196608;

function encodeQuery(sql) {
  const body = Buffer.from(`${sql.endsWith(";") ? sql : `${sql};`}\0`);
  const out = Buffer.alloc(5 + body.length);
  out[0] = 0x51;
  out.writeUInt32BE(4 + body.length, 1);
  body.copy(out, 5);
  return out;
}

function decodeSimple(bytes) {
  let i = 0;
  const columns = [];
  const rows = [];
  let command = "";
  let error = "";
  while (i + 5 <= bytes.length) {
    const typ = bytes[i];
    const len = bytes.readUInt32BE(i + 1);
    const payload = bytes.subarray(i + 5, i + 1 + len);
    if (typ === 0x54) {
      const n = payload.readUInt16BE(0);
      let p = 2;
      for (let c = 0; c < n; c++) {
        const end = payload.indexOf(0, p);
        columns.push(payload.subarray(p, end).toString());
        p = end + 1 + 18;
      }
    } else if (typ === 0x44) {
      const n = payload.readUInt16BE(0);
      const row = [];
      let p = 2;
      for (let c = 0; c < n; c++) {
        const nlen = payload.readInt32BE(p);
        p += 4;
        row.push(nlen < 0 ? null : payload.subarray(p, p + nlen).toString());
        if (nlen > 0) p += nlen;
      }
      rows.push(row);
    } else if (typ === 0x43) {
      command = payload.subarray(0, payload.indexOf(0)).toString();
    } else if (typ === 0x45) {
      error = payload.toString();
    }
    i += 1 + len;
  }
  return { columns, rows, command, error };
}

async function pgSession({ host, port, user, password, sql }) {
  const sock = net.connect({ host, port });
  const chunks = [];
  await new Promise((resolve, reject) => {
    sock.once("connect", resolve);
    sock.once("error", reject);
  });
  sock.on("data", (c) => chunks.push(c));

  const ssl = Buffer.alloc(8);
  ssl.writeUInt32BE(8, 0);
  ssl.writeUInt32BE(SSL_CODE, 4);
  sock.write(ssl);
  await waitFor(() => Buffer.concat(chunks).includes(0x4e));

  const params = Buffer.from(`user\0${user}\0database\0postgres\0\0`);
  const startup = Buffer.alloc(8 + params.length);
  startup.writeUInt32BE(8 + params.length, 0);
  startup.writeUInt32BE(PROTOCOL_3, 4);
  params.copy(startup, 8);
  sock.write(startup);

  await waitFor(() => {
    const buf = Buffer.concat(chunks);
    return buf.includes(Buffer.from([0x52, 0, 0, 0, 8, 0, 0, 0, 3]));
  });

  const pwd = Buffer.from(`${password}\0`);
  const pmsg = Buffer.alloc(5 + pwd.length);
  pmsg[0] = 0x70;
  pmsg.writeUInt32BE(4 + pwd.length, 1);
  pwd.copy(pmsg, 5);
  sock.write(pmsg);

  await waitFor(() => Buffer.concat(chunks).includes(0x5a));

  const before = Buffer.concat(chunks).length;
  sock.write(encodeQuery(sql));
  await waitFor(() => Buffer.concat(chunks).length > before + 5);
  await sleep(200);
  const all = Buffer.concat(chunks);
  const ready = all.lastIndexOf(0x5a);
  const start = all.indexOf(0x51) >= 0 ? before : before;
  sock.end();
  return decodeSimple(all.subarray(start));
}

function waitFor(pred, timeoutMs = 15_000) {
  const start = Date.now();
  return new Promise((resolve, reject) => {
    const tick = () => {
      if (pred()) return resolve();
      if (Date.now() - start > timeoutMs) return reject(new Error("timeout"));
      setTimeout(tick, 25);
    };
    tick();
  });
}

describe("postgres addon remote + in-app", { concurrency: false }, () => {
  const appId = "e2e-postgres";
  let workDir;
  let hostProc;
  let controlProc;
  let token;
  let orgId;
  let scopedKey;

  before(async () => {
    workDir = prepareWorkDir("control-postgres");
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
      body: { app_id: appId, name: "Postgres E2E" },
    });
    await deployApp(appId, {
      token,
      orgId,
      path: FIXTURE_PG_APP,
      addons: ["postgres"],
      timeoutMs: 180_000,
    });

    scopedKey = token;
  });

  after(async () => {
    controlProc?.kill();
    hostProc?.kill();
    await sleep(300);
    controlProc?.kill9();
    hostProc?.kill9();
  });

  it("rejects execute when asked of a bare app", async () => {
    const bareId = "e2e-pg-none";
    cleanAppDurable(bareId);
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: bareId, name: "No Postgres" },
    });
    const res = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${bareId}/postgres`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({ sql: "SELECT 1" }),
    });
    assert.equal(res.status, 400);
    const body = await res.json();
    assert.match(String(body.error || ""), /postgres addon is not attached/i);
  });

  it("HTTP execute SELECT 1 and persists a row", async () => {
    const res = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/postgres`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({ sql: "SELECT 1 AS n" }),
      signal: AbortSignal.timeout(180_000),
    });
    assert.equal(res.status, 200, await res.clone().text());
    const json = await res.json();
    assert.equal(json.ok, true, JSON.stringify(json));
    assert.equal(json.rows[0][0], 1);

    const insert = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/postgres/execute`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({
        sql: "CREATE TABLE IF NOT EXISTS remote_t (id int); INSERT INTO remote_t VALUES (7); SELECT id FROM remote_t",
      }),
      signal: AbortSignal.timeout(60_000),
    });
    assert.equal(insert.status, 200, await insert.clone().text());
    const inserted = await insert.json();
    assert.equal(inserted.ok, true, JSON.stringify(inserted));
    assert.equal(inserted.rows[0][0], 7);
  });

  it("forceCold then HTTP SELECT sees the row", async () => {
    await forceCold(appId);
    const t0 = performance.now();
    const res = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/postgres`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({ sql: "SELECT id FROM remote_t" }),
      signal: AbortSignal.timeout(180_000),
    });
    assert.equal(res.status, 200, await res.clone().text());
    const json = await res.json();
    assert.equal(json.ok, true, JSON.stringify(json));
    assert.equal(json.rows[0][0], 7);
    const elapsedMs = performance.now() - t0;
    console.log(`forceCold SELECT ${elapsedMs.toFixed(1)}ms`);
    assert.ok(
      elapsedMs < 2500,
      `cold SELECT should skip crash recovery, got ${elapsedMs.toFixed(1)}ms`,
    );
  });

  it("private addon-gw postgres:// wire sees the same rows", async () => {
    const [host, port] = POSTGRES_LISTEN.split(":");
    const result = await pgSession({
      host,
      port: Number(port),
      user: appId,
      password: scopedKey,
      sql: "SELECT id FROM remote_t",
    });
    assert.equal(result.error, "", result.error);
    assert.deepEqual(result.rows, [["7"]]);
  });

  it("addon-gw extended protocol recovers after missing-table error", async () => {
    const [host, portStr] = POSTGRES_LISTEN.split(":");
    const port = Number(portStr);
    const sock = net.connect({ host, port });
    const chunks = [];
    await new Promise((resolve, reject) => {
      sock.once("connect", resolve);
      sock.once("error", reject);
    });
    sock.on("data", (c) => chunks.push(c));

    const ssl = Buffer.alloc(8);
    ssl.writeUInt32BE(8, 0);
    ssl.writeUInt32BE(SSL_CODE, 4);
    sock.write(ssl);
    await waitFor(() => Buffer.concat(chunks).includes(0x4e));

    const params = Buffer.from(`user\0${appId}\0database\0postgres\0\0`);
    const startup = Buffer.alloc(8 + params.length);
    startup.writeUInt32BE(8 + params.length, 0);
    startup.writeUInt32BE(PROTOCOL_3, 4);
    params.copy(startup, 8);
    sock.write(startup);
    await waitFor(() => {
      const buf = Buffer.concat(chunks);
      return buf.includes(Buffer.from([0x52, 0, 0, 0, 8, 0, 0, 0, 3]));
    });

    const pwd = Buffer.from(`${scopedKey}\0`);
    const pmsg = Buffer.alloc(5 + pwd.length);
    pmsg[0] = 0x70;
    pmsg.writeUInt32BE(4 + pwd.length, 1);
    pwd.copy(pmsg, 5);
    sock.write(pmsg);
    await waitFor(() => Buffer.concat(chunks).includes(0x5a));

    function fe(typ, payload) {
      const out = Buffer.alloc(5 + payload.length);
      out[0] = typ;
      out.writeUInt32BE(4 + payload.length, 1);
      payload.copy(out, 5);
      return out;
    }
    function cstr(s) {
      return Buffer.from(`${s}\0`);
    }
    function extBatch(sql) {
      const parse = Buffer.concat([cstr(""), cstr(sql), Buffer.from([0, 0])]);
      const bind = Buffer.concat([
        cstr(""),
        cstr(""),
        Buffer.from([0, 0, 0, 0, 0, 0]),
      ]);
      const describe = Buffer.concat([Buffer.from([0x50]), cstr("")]);
      const exec = Buffer.concat([cstr(""), Buffer.from([0, 0, 0, 0])]);
      return Buffer.concat([
        fe(0x50, parse),
        fe(0x42, bind),
        fe(0x44, describe),
        fe(0x45, exec),
        fe(0x53, Buffer.alloc(0)),
      ]);
    }

    const before = Buffer.concat(chunks).length;
    sock.write(extBatch('SELECT 1 FROM "_no_such_prisma_table" LIMIT 1'));
    await waitFor(() => Buffer.concat(chunks).length > before + 10);
    await sleep(500);
    let all = Buffer.concat(chunks).subarray(before);
    const errText = all.toString("latin1");
    assert.ok(!errText.includes("cannot drop active portal"), errText);
    assert.ok(all.includes(0x5a), "ReadyForQuery after error");

    const before2 = Buffer.concat(chunks).length;
    sock.write(encodeQuery("SELECT id FROM remote_t"));
    await waitFor(() => Buffer.concat(chunks).length > before2 + 5);
    await sleep(300);
    all = Buffer.concat(chunks).subarray(before2);
    const decoded = decodeSimple(all);
    assert.equal(decoded.error, "", decoded.error);
    assert.deepEqual(decoded.rows, [["7"]]);
    sock.end();
  });

  it("in-app pg Client and serialized Pool talk loopback :5432", async () => {
    const clientRes = await fetch(`${HOST_URL}/${appId}/client`, {
      signal: AbortSignal.timeout(60_000),
    });
    const clientText = await clientRes.text();
    assert.equal(clientRes.status, 200, clientText);
    const client = JSON.parse(clientText);
    assert.equal(Number(client.rows[0].n), 1);

    const poolRes = await fetch(`${HOST_URL}/${appId}/pool`, {
      signal: AbortSignal.timeout(60_000),
    });
    const poolText = await poolRes.text();
    assert.equal(poolRes.status, 200, poolText);
    const pool = JSON.parse(poolText);
    assert.equal(Number(pool.a?.[0]?.n), 1, poolText);
    assert.equal(Number(pool.b?.[0]?.n), 2, poolText);
  });

  it("DELETE addon wipes PGDATA; re-attach starts empty", async () => {
    const del = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/addons/postgres`, {
      method: "DELETE",
      headers: { authorization: `Bearer ${token}` },
      signal: AbortSignal.timeout(120_000),
    });
    assert.equal(del.status, 204, await del.clone().text());

    const gone = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/postgres`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({ sql: "SELECT id FROM remote_t" }),
      signal: AbortSignal.timeout(30_000),
    });
    assert.equal(gone.status, 400, await gone.clone().text());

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

    const miss = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/postgres`, {
      method: "POST",
      headers: {
        "content-type": "application/json",
        authorization: `Bearer ${token}`,
      },
      body: JSON.stringify({ sql: "SELECT id FROM remote_t" }),
      signal: AbortSignal.timeout(180_000),
    });
    const missText = await miss.text();
    const json = JSON.parse(missText);
    assert.equal(json.ok, false, missText);
    assert.match(String(json.error || ""), /remote_t|does not exist/i);
  });
});
