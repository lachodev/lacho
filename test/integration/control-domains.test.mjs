import assert from "node:assert/strict";
import http from "node:http";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { cleanAppDurable, prepareWorkDir, waitForEdgeHealth } from "../harness/process.mjs";
import {
  CONTROL_URL,
  EDGE_URL,
  edgePublicHost,
  jsonRequest,
  jsonRequestRaw,
  startControlStack,
  stopControlStack,
} from "../harness/stack.mjs";

function fetchEdge(reqPath, hostHeader) {
  return new Promise((resolve, reject) => {
    http
      .get(
        {
          hostname: "127.0.0.1",
          port: 8443,
          path: reqPath,
          headers: { Host: hostHeader },
        },
        (res) => {
          let body = "";
          res.on("data", (chunk) => (body += chunk));
          res.on("end", () =>
            resolve({ status: res.statusCode, headers: res.headers, body }),
          );
        },
      )
      .on("error", reject);
  });
}

describe("custom domains (CNAME verify + edge route)", { concurrency: false }, () => {
  const appId = "e2e-domains";
  const appId2 = "e2e-domains-b";
  const customHost = "pdf.example-e2e.test";
  let workDir;
  let stack;
  let waitForPublicHttp;
  let token;
  let orgId;

  before(async () => {
    workDir = prepareWorkDir("control-domains");
    cleanAppDurable(appId);
    cleanAppDurable(appId2);
    stack = await startControlStack({
      workDir,
      edge: true,
      dnsCnames: { [customHost]: edgePublicHost(appId) },
      hostLogPath: path.join(workDir, "host.log"),
      controlLogPath: path.join(workDir, "control.log"),
    });
    waitForPublicHttp = stack.waitForPublicHttp;
    token = stack.auth.token;
    orgId = stack.auth.orgId;

    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: appId, name: "Domains e2e A" },
    });
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: appId2, name: "Domains e2e B" },
    });
  });

  after(async () => {
    await stopControlStack(stack);
  });

  it("accepts apex hostnames", async () => {
    const created = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains`,
      {
        method: "POST",
        token,
        body: { hostname: "apex-e2e.test" },
      },
    );
    assert.equal(created.domain.hostname, "apex-e2e.test");
    assert.equal(created.domain.status, "pending");
    assert.equal(created.domain.kind, "apex");
    assert.equal(created.domain.dns_records[0].record_type, "ALIAS");
  });

  it("adds pending domain and lists cname_target", async () => {
    const created = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains`,
      {
        method: "POST",
        token,
        body: { hostname: customHost },
      },
    );
    assert.equal(created.domain.hostname, customHost);
    assert.equal(created.domain.status, "pending");
    assert.equal(created.domain.cname_target, edgePublicHost(appId));
    assert.equal(created.domain.kind, "hostname");
    assert.ok(
      created.domain.dns_records.some(
        (r) => r.purpose === "traffic" && r.record_type === "CNAME",
      ),
    );

    const listed = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains`,
      { token },
    );
    assert.equal(listed.cname_target, edgePublicHost(appId));
    assert.ok(listed.domains.some((d) => d.hostname === customHost));
  });

  it("rejects duplicate hostname on same app", async () => {
    const res = await jsonRequestRaw(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains`,
      {
        method: "POST",
        token,
        body: { hostname: customHost },
      },
    );
    assert.equal(res.status, 409);
  });

  it("allows another app to add same hostname while pending", async () => {
    const created = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId2}/domains`,
      {
        method: "POST",
        token,
        body: { hostname: customHost },
      },
    );
    assert.equal(created.domain.status, "pending");
  });

  it("verify activates and pushes edge route", async () => {
    const verified = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains/${encodeURIComponent(customHost)}/verify`,
      { method: "POST", token },
    );
    assert.equal(verified.domain.status, "active");
    assert.ok(verified.domain.verified_at);

    const again = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains/${encodeURIComponent(customHost)}/verify`,
      { method: "POST", token },
    );
    assert.equal(again.domain.status, "active");

    const health = await waitForEdgeHealth(EDGE_URL, (h) => h.routes === 3);
    assert.equal(health.routes, 3);
  });

  it("verify apex via ALIAS (matching A records)", async () => {
    const apex = "apex-e2e.test";
    const appHost = edgePublicHost(appId);
    stack.dnsStub.setA(apex, "127.0.0.1");
    stack.dnsStub.setA(appHost, "127.0.0.1");
    const verified = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains/${encodeURIComponent(apex)}/verify`,
      { method: "POST", token },
    );
    assert.equal(verified.domain.status, "active");
  });

  it("verify wildcard hostname via CNAME", async () => {
    const wildcard = "*.shop-e2e.test";
    stack.dnsStub.setCname(wildcard, edgePublicHost(appId));
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains`, {
      method: "POST",
      token,
      body: { hostname: wildcard },
    });
    const listed = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains`,
      { token },
    );
    const pending = listed.domains.find((d) => d.hostname === wildcard);
    assert.equal(pending.kind, "wildcard");
    const acme = pending.dns_records.find(
      (r) => r.purpose === "acme" && r.record_type === "CNAME",
    );
    assert.ok(acme, "wildcard verify requires an ACME CNAME hint");
    stack.dnsStub.setCname(acme.name, acme.value);
    const verified = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains/${encodeURIComponent(wildcard)}/verify`,
      { method: "POST", token },
    );
    assert.equal(verified.domain.status, "active");
  });

  it("second app cannot activate same hostname (409)", async () => {
    stack.dnsStub.setCname(customHost, edgePublicHost(appId2));
    const res = await jsonRequestRaw(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId2}/domains/${encodeURIComponent(customHost)}/verify`,
      { method: "POST", token },
    );
    assert.equal(res.status, 409);
  });

  it("edge serves custom Host with app rewrite", async () => {
    assert.ok(waitForPublicHttp, "edge stack should expose waitForPublicHttp");
    await waitForPublicHttp();

    const viaCustom = await fetchEdge("/", customHost);
    assert.ok(viaCustom.status === 200 || viaCustom.status === 404);
    // Must be rewritten to /{app_id}/ — not the bare host index docs page.
    assert.ok(
      !viaCustom.body.includes("Try any app id"),
      "custom Host hit host root without rewrite",
    );
    // First DNS label `pdf` is a valid app_id shape — must not become the tenant.
    assert.ok(
      !viaCustom.body.includes("<code>pdf</code>"),
      "custom Host routed as first-label app id",
    );
  });

  it("delete removes active domain and edge route", async () => {
    const res = await jsonRequestRaw(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains/${encodeURIComponent(customHost)}`,
      { method: "DELETE", token },
    );
    assert.equal(res.status, 204);

    const health = await waitForEdgeHealth(EDGE_URL, (h) => h.routes === 4);
    assert.equal(health.routes, 4);
  });
});
