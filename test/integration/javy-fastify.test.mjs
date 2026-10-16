import assert from "node:assert/strict";
import http from "node:http";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { ensureLachoJsFastifyApp } from "../harness/build.mjs";
import { FASTIFY_APP_DYN_WASM } from "../harness/paths.mjs";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, jsonRequest, startJavyHost } from "../harness/stack.mjs";

function postWithHost(host, urlPath, body = "{}") {
  return new Promise((resolve, reject) => {
    const req = http.request(
      {
        hostname: "127.0.0.1",
        port: 8080,
        path: urlPath,
        method: "POST",
        headers: {
          Host: host,
          "content-type": "application/json",
          "content-length": Buffer.byteLength(body),
        },
      },
      (res) => {
        const chunks = [];
        res.on("data", (c) => chunks.push(c));
        res.on("end", () => {
          resolve({ status: res.statusCode, text: Buffer.concat(chunks).toString("utf8") });
        });
      },
    );
    req.on("error", reject);
    req.end(body);
  });
}

describe("javy fastify on lacho-host", () => {
  const appId = "javy-fastify";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-fastify");
    hostProc = await startJavyHost({
      appId,
      appIds: ["api"],
      logPath: path.join(workDir, "host.log"),
      wasmPath: FASTIFY_APP_DYN_WASM,
      ensureApp: ensureLachoJsFastifyApp,
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("GET / returns fixture banner", async () => {
    const res = await fetch(appUrl(appId, "/"));
    assert.equal(res.status, 200);
    assert.equal(await res.text(), "lacho fastify fixture");
  });

  it("GET /api/health returns JSON", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/health"));
    assert.equal(body.ok, true);
    assert.equal(body.fixture, "fastify-app");
    assert.equal(body.framework, "fastify");
  });

  it("GET /api/echo reads query string", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/echo?msg=wasm"));
    assert.equal(body.echo, "wasm");
  });

  it("POST /api/echo parses JSON body", async () => {
    const body = await jsonRequest(appUrl(appId, "/api/echo"), {
      method: "POST",
      body: { title: "from-fastify-wasm" },
    });
    assert.deepEqual(body.received, { title: "from-fastify-wasm" });
  });

  it("GET parametric route exposes :appId", async () => {
    const body = await jsonRequest(appUrl(appId, "/v1/apps/dashboard/echo"));
    assert.equal(body.param, "dashboard", JSON.stringify(body));
    assert.match(String(body.url), /\/v1\/apps\/dashboard\/echo/);
  });

  it("POST sqlite wildcard exposes :appId and *", async () => {
    const res = await fetch(appUrl(appId, "/v1/apps/dashboard/sqlite/v2/pipeline"), {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
    });
    const text = await res.text();
    assert.equal(res.status, 200, text);
    const body = JSON.parse(text);
    assert.equal(body.param, "dashboard", text);
    assert.equal(body.star, "v2/pipeline", text);
  });

  it("edge /{host-app}/ prefix leaves :appId as dashboard", async () => {
    const res = await postWithHost(
      "api.localhost",
      "/api/v1/apps/dashboard/sqlite/v2/pipeline",
    );
    assert.equal(res.status, 200, res.text);
    const body = JSON.parse(res.text);
    assert.equal(body.param, "dashboard", res.text);
    assert.equal(body.star, "v2/pipeline", res.text);
    assert.match(String(body.url), /\/v1\/apps\/dashboard\/sqlite\/v2\/pipeline/);
  });
});
