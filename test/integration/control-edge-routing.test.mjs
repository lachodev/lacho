import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { cleanAppDurable, prepareWorkDir, sleep, waitForEdgeHealth } from "../harness/process.mjs";
import {
  EDGE_URL,
  CONTROL_URL,
  deployApp,
  edgePublicHost,
  FIXTURE_APP,
  FIXTURE_NUXT_APP,
  jsonRequest,
  startControlStack,
  stopControlStack,
  waitForEdgeHttps,
} from "../harness/stack.mjs";
import http from "node:http";
import http2 from "node:http2";

function fetchEdge(pathname, hostHeader) {
  return new Promise((resolve, reject) => {
    http.get({
      hostname: "127.0.0.1",
      port: 8443,
      path: pathname,
      headers: { Host: hostHeader },
    }, (res) => {
      let body = "";
      res.on("data", (chunk) => {
        body += chunk;
      });
      res.on("end", () => resolve({ status: res.statusCode, headers: res.headers, body }));
    }).on("error", reject);
  });
}

/** HTTPS HTTP/2 with :authority only — browsers often omit Host. */
function fetchEdgeH2(pathname, authority) {
  return new Promise((resolve, reject) => {
    const client = http2.connect("https://127.0.0.1:9443", {
      rejectUnauthorized: false,
    });
    const fail = (err) => {
      client.close();
      reject(err);
    };
    client.on("error", fail);
    const req = client.request({
      ":method": "GET",
      ":path": pathname,
      ":authority": authority,
    });
    let body = "";
    req.on("response", (headers) => {
      const status = Number(headers[":status"]);
      req.on("data", (chunk) => {
        body += chunk;
      });
      req.on("end", () => {
        client.close();
        resolve({ status, body });
      });
    });
    req.on("error", fail);
    req.end();
  });
}

describe("control ↔ edge routing", { concurrency: false }, () => {
  const appId = "e2e-edge";
  let workDir;
  let stack;
  let waitForPublicHttp;
  let token;
  let orgId;

  before(async () => {
    workDir = prepareWorkDir("control-edge");
    cleanAppDurable(appId);
    stack = await startControlStack({
      workDir,
      edge: true,
      hostLogPath: path.join(workDir, "host.log"),
      controlLogPath: path.join(workDir, "control.log"),
    });
    waitForPublicHttp = stack.waitForPublicHttp;
    token = stack.auth.token;
    orgId = stack.auth.orgId;
  });

  after(async () => {
    await stopControlStack(stack);
  });

  it("create app pushes route to edge", async () => {
    const created = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: appId, name: "Edge routing e2e" },
    });
    assert.equal(created.app.app_id, appId);
    assert.match(created.app.url, new RegExp(`^http://${appId}\\.localhost/`));

    const health = await waitForEdgeHealth(EDGE_URL, (h) => h.routes === 1);
    assert.equal(health.routes, 1);
  });

  it("deploys app and serves traffic via host path", async () => {
    const { deploy } = await deployApp(appId, { token, orgId, path: FIXTURE_APP, addons: ["sqlite"] });
    assert.equal(deploy.status, "live");

    const body = await jsonRequest(`http://127.0.0.1:8080/${appId}/todos`);
    assert.deepEqual(body.todos, []);
  });

  it("serves through edge (public path)", async () => {
    assert.ok(waitForPublicHttp, "edge stack should expose waitForPublicHttp");
    await waitForPublicHttp();

    const res = await fetchEdge("/todos", edgePublicHost(appId));
    assert.equal(res.status, 200);
    const body = JSON.parse(res.body);
    assert.ok(Array.isArray(body.todos));
  });

  it("HTTP/2 :authority without Host header rewrites to the app", async () => {
    await waitForEdgeHttps();
    const res = await fetchEdgeH2("/todos", edgePublicHost(appId));
    assert.equal(res.status, 200, res.body);
    const body = JSON.parse(res.body);
    assert.ok(Array.isArray(body.todos));
  });

  it("unknown Host on edge returns branded missing-app 404", async () => {
    const res = await fetchEdge("/", "no-such-app.localhost");
    assert.equal(res.status, 404);
    assert.match(res.body, /looking for a missing app/i);
    assert.match(res.body, /no-such-app/);
    assert.doesNotMatch(res.body, /Guest mode/i);
    assert.doesNotMatch(res.body, /Pooling:/i);
  });

  it("delete app removes edge route", async () => {
    await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}`, {
      method: "DELETE",
      headers: { Authorization: `Bearer ${token}` },
    }).then((r) => assert.equal(r.status, 204));

    const health = await waitForEdgeHealth(EDGE_URL, (h) => h.routes === 0);
    assert.equal(health.routes, 0);
  });

  it("deploys Nuxt app with static assets", async () => {
    const nuxtAppId = "nuxt-test";
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: nuxtAppId, name: "Nuxt Edge" },
    });

    const { deploy } = await deployApp(nuxtAppId, {
      token,
      orgId,
      path: FIXTURE_NUXT_APP,
    });
    assert.equal(deploy.status, "live");
    await sleep(500);

    const res = await fetchEdge("/robots.txt", edgePublicHost(nuxtAppId));
    assert.equal(res.status, 200);
    assert.match(res.body, /User-Agent|Disallow|Allow|Sitemap|#/i);
    assert.equal(res.headers["x-lacho-wake-micros"], undefined);

    const apiRes = await fetchEdge("/api/health", edgePublicHost(nuxtAppId));
    assert.equal(apiRes.status, 200);
    const body = JSON.parse(apiRes.body);
    assert.equal(body.ok, true);
    assert.ok(apiRes.headers["x-lacho-wake-micros"]);
  });
});
