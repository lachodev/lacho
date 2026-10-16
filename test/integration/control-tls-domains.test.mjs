import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { cleanAppDurable, prepareWorkDir, waitForPath, waitUntilGone } from "../harness/process.mjs";
import {
  CONTROL_URL,
  edgePublicHost,
  jsonRequest,
  startControlStack,
  waitForEdgeHttps,
  stopControlStack,
} from "../harness/stack.mjs";

describe("TLS certs on custom domains (self-signed leaf)", { concurrency: false }, () => {
  const appId = "e2e-tls";
  const customHost = "www.tls-e2e.test";
  let workDir;
  let stack;
  let edgeStateDir;
  let token;
  let orgId;

  before(async () => {
    workDir = prepareWorkDir("control-tls-domains");
    cleanAppDurable(appId);
    stack = await startControlStack({
      workDir,
      edge: true,
      dnsCnames: { [customHost]: edgePublicHost(appId) },
      hostLogPath: path.join(workDir, "host.log"),
      controlLogPath: path.join(workDir, "control.log"),
    });
    edgeStateDir = stack.edgeStateDir;
    token = stack.auth.token;
    orgId = stack.auth.orgId;

    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: appId, name: "TLS domains e2e" },
    });
  });

  after(async () => {
    await stopControlStack(stack);
  });

  it("verify issues cert and pushes to edge", async () => {
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains`, {
      method: "POST",
      token,
      body: { hostname: customHost },
    });
    const verified = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains/${encodeURIComponent(customHost)}/verify`,
      { method: "POST", token },
    );
    assert.equal(verified.domain.status, "active");

    const hostCrt = path.join(edgeStateDir, "certs", customHost, "cert.pem");
    const hostKey = path.join(edgeStateDir, "certs", customHost, "key.pem");
    // `_default` already counts as certs >= 1; wait for this hostname's PEM.
    await waitForPath(hostCrt);
    await waitForPath(hostKey);
    const crt = path.join(edgeStateDir, "tls", "server.crt");
    const key = path.join(edgeStateDir, "tls", "server.key");
    assert.ok(await exists(crt), "platform server.crt missing");
    assert.ok(await exists(key), "platform server.key missing");

    const { execFileSync } = await import("node:child_process");
    const san = execFileSync("openssl", ["x509", "-in", hostCrt, "-noout", "-text"], {
      encoding: "utf8",
    });
    assert.match(san, /DNS:www\.tls-e2e\.test/);
    assert.doesNotMatch(san, /DNS:other\.tls-e2e\.test/);
  });

  it("edge HTTPS serves custom Host with SNI", async () => {
    await waitForEdgeHttps();

    // openssl s_client writes status to stderr; accept self-signed.
    const { spawnSync } = await import("node:child_process");
    const r = spawnSync(
      "openssl",
      [
        "s_client",
        "-connect",
        "127.0.0.1:9443",
        "-servername",
        customHost,
        "-brief",
      ],
      { encoding: "utf8", timeout: 10_000, input: "" },
    );
    const out = `${r.stdout || ""}${r.stderr || ""}`;
    assert.match(out, /CONNECTION ESTABLISHED|Protocol version|Peer certificate/i);

    const httpsBody = await fetchHttps("/", customHost);
    assert.ok(httpsBody.status === 200 || httpsBody.status === 404);
    assert.ok(
      !httpsBody.body.includes("Try any app id"),
      "HTTPS Host was not rewritten to app",
    );
  });

  it("second custom domain gets its own cert (SAN isolation)", async () => {
    const other = "other.tls-e2e.test";
    stack.dnsStub.setCname(other, edgePublicHost(appId));
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains`, {
      method: "POST",
      token,
      body: { hostname: other },
    });
    const verified = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/domains/${encodeURIComponent(other)}/verify`,
      { method: "POST", token },
    );
    assert.equal(verified.domain.status, "active");
    const otherCrt = path.join(edgeStateDir, "certs", other, "cert.pem");
    await waitForPath(otherCrt);

    const { execFileSync } = await import("node:child_process");
    const first = execFileSync(
      "openssl",
      ["x509", "-in", path.join(edgeStateDir, "certs", customHost, "cert.pem"), "-noout", "-text"],
      { encoding: "utf8" },
    );
    const second = execFileSync(
      "openssl",
      ["x509", "-in", otherCrt, "-noout", "-text"],
      { encoding: "utf8" },
    );
    assert.match(first, /DNS:www\.tls-e2e\.test/);
    assert.doesNotMatch(first, /DNS:other\.tls-e2e\.test/);
    assert.match(second, /DNS:other\.tls-e2e\.test/);
    assert.doesNotMatch(second, /DNS:www\.tls-e2e\.test/);
  });

  it("delete app drops guest certs and keeps the platform leaf", async () => {
    const hostCrt = path.join(edgeStateDir, "certs", customHost, "cert.pem");
    const otherCrt = path.join(edgeStateDir, "certs", "other.tls-e2e.test", "cert.pem");
    const platformCrt = path.join(edgeStateDir, "tls", "server.crt");
    assert.ok(await exists(hostCrt));
    assert.ok(await exists(otherCrt));
    assert.ok(await exists(platformCrt));

    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}`, {
      method: "DELETE",
      token,
    });
    await waitUntilGone(hostCrt);
    await waitUntilGone(otherCrt);
    assert.ok(await exists(platformCrt), "platform wildcard cert must stay");
  });
});

async function exists(p) {
  try {
    const { access } = await import("node:fs/promises");
    await access(p);
    return true;
  } catch {
    return false;
  }
}

function fetchHttps(reqPath, serverName) {
  return new Promise((resolve, reject) => {
    import("node:https").then(({ default: https }) => {
      const req = https.request(
        {
          hostname: "127.0.0.1",
          port: 9443,
          path: reqPath,
          method: "GET",
          headers: { Host: serverName },
          servername: serverName,
          rejectUnauthorized: false,
        },
        (res) => {
          let body = "";
          res.on("data", (c) => (body += c));
          res.on("end", () => resolve({ status: res.statusCode, body }));
        },
      );
      req.on("error", reject);
      req.end();
    });
  });
}
