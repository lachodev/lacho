import assert from "node:assert/strict";
import { cpSync, existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import http from "node:http";
import os from "node:os";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { brotliDecompressSync, gunzipSync } from "node:zlib";
import { cleanAppDurable, prepareWorkDir, sleep, waitUntilGone } from "../harness/process.mjs";
import {
  CONTROL_URL,
  deployApp,
  edgePublicHost,
  FIXTURE_NUXT_APP,
  jsonRequest,
  startControlStack,
  stopControlStack,
} from "../harness/stack.mjs";

function fetchHttp({ port, pathname, hostHeader, headers = {} }) {
  return new Promise((resolve, reject) => {
    http.get(
      {
        hostname: "127.0.0.1",
        port,
        path: pathname,
        headers: hostHeader ? { Host: hostHeader, ...headers } : headers,
      },
      (res) => {
        const chunks = [];
        res.on("data", (chunk) => chunks.push(chunk));
        res.on("end", () => {
          const body = Buffer.concat(chunks);
          resolve({
            status: res.statusCode,
            headers: res.headers,
            body,
            text: body.toString("utf8"),
          });
        });
      },
    ).on("error", reject);
  });
}

function fetchEdge(pathname, hostHeader, headers = {}) {
  return fetchHttp({ port: 8443, pathname, hostHeader, headers });
}

function fetchStatic(pathname, headers = {}) {
  return fetchHttp({ port: 9999, pathname, headers });
}

function decodeCompressedBody(res) {
  if (res.headers["content-encoding"] === "br") {
    return brotliDecompressSync(res.body).toString("utf8");
  }
  if (res.headers["content-encoding"] === "gzip") {
    return gunzipSync(res.body).toString("utf8");
  }
  return res.text;
}

function writeStaticFixture(dir, noteText) {
  const publicDir = path.join(dir, "public");
  rmSync(dir, { recursive: true, force: true });
  cpSync(FIXTURE_NUXT_APP, dir, { recursive: true });
  writeFileSync(path.join(publicDir, "notes.txt"), noteText);
}

describe("static assets (SWS + edge)", { concurrency: false }, () => {
  const appId = "static-e2e";
  let workDir;
  let stack;
  let token;
  let orgId;
  let fixtureDir;

  before(async () => {
    workDir = prepareWorkDir("static-assets");
    cleanAppDurable(appId);
    stack = await startControlStack({
      workDir,
      edge: true,
      hostLogPath: path.join(workDir, "host.log"),
      controlLogPath: path.join(workDir, "control.log"),
    });
    token = stack.auth.token;
    orgId = stack.auth.orgId;
    await stack.waitForPublicHttp();
  });

  after(async () => {
    await stopControlStack(stack);
    if (fixtureDir) rmSync(fixtureDir, { recursive: true, force: true });
  });

  it("publishes brotli/gzip sidecars and serves them through SWS and edge, then replaces them on redeploy", async () => {
    fixtureDir = mkdtempSync(path.join(os.tmpdir(), "lacho-static-fixture-"));
    writeStaticFixture(fixtureDir, "version-one ".repeat(200));

    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: appId, name: "Static assets e2e" },
    });

    let deployed = await deployApp(appId, {
      token,
      orgId,
      path: fixtureDir,
    });
    assert.equal(deployed.deploy.status, "live");
    await sleep(500);

    const cdnDir = path.join(workDir, "cdn", appId);
    assert.ok(existsSync(path.join(cdnDir, "notes.txt")));
    assert.ok(existsSync(path.join(cdnDir, "notes.txt.br")));
    assert.ok(existsSync(path.join(cdnDir, "notes.txt.gz")));

    const directBr = await fetchStatic(`/${appId}/notes.txt`, {
      "Accept-Encoding": "br, gzip",
    });
    assert.equal(directBr.status, 200);
    assert.equal(directBr.headers["content-encoding"], "br");
    assert.match(String(directBr.headers.vary || ""), /accept-encoding/i);
    assert.equal(decodeCompressedBody(directBr), "version-one ".repeat(200));

    const directGzip = await fetchStatic(`/${appId}/notes.txt`, {
      "Accept-Encoding": "gzip",
    });
    assert.equal(directGzip.status, 200);
    assert.equal(directGzip.headers["content-encoding"], "gzip");
    assert.equal(decodeCompressedBody(directGzip), "version-one ".repeat(200));

    const directPlain = await fetchStatic(`/${appId}/notes.txt`, {
      "Accept-Encoding": "identity",
    });
    assert.equal(directPlain.status, 200);
    assert.equal(directPlain.headers["content-encoding"], undefined);
    assert.equal(directPlain.text, "version-one ".repeat(200));

    const edgeBr = await fetchEdge("/notes.txt", edgePublicHost(appId), {
      "Accept-Encoding": "br, gzip",
    });
    assert.equal(edgeBr.status, 200);
    assert.equal(edgeBr.headers["content-encoding"], "br");
    assert.match(String(edgeBr.headers.vary || ""), /accept-encoding/i);
    assert.equal(edgeBr.headers["x-lacho-wake-micros"], undefined);
    assert.equal(decodeCompressedBody(edgeBr), "version-one ".repeat(200));

    writeStaticFixture(fixtureDir, "version-two ".repeat(220));
    deployed = await deployApp(appId, {
      token,
      orgId,
      path: fixtureDir,
    });
    assert.equal(deployed.deploy.status, "live");
    await sleep(500);

    const edgeUpdated = await fetchEdge("/notes.txt", edgePublicHost(appId), {
      "Accept-Encoding": "gzip",
    });
    assert.equal(edgeUpdated.status, 200);
    assert.equal(edgeUpdated.headers["content-encoding"], "gzip");
    assert.equal(decodeCompressedBody(edgeUpdated), "version-two ".repeat(220));
  });

  it("delete app removes published static files", async () => {
    const cdnDir = path.join(workDir, "cdn", appId);
    assert.ok(existsSync(cdnDir));
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}`, {
      method: "DELETE",
      token,
    });
    await waitUntilGone(cdnDir);
    assert.ok(!existsSync(cdnDir));
  });
});
