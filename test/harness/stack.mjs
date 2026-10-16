import path from "node:path";
import {
  APP_DYN_WASM,
  ADDON_GW_HTTP,
  CONTROL_DIR,
  CONTROL_URL,
  API_URL,
  TEST_API_KEY_SECRET,
  TEST_PLATFORM_ORG_KEY,
  EDGE_DIR,
  EDGE_PUBLIC_BASE,
  EDGE_URL,
  ORCH_TOKEN,
  FIXTURE_APP,
  FIXTURE_PG_APP,
  FIXTURE_PRISMA_PG_APP,
  FIXTURE_NUXT_APP,
  POSTGRES_LISTEN,
  HOST_DIR,
  HOST_URL,
  ROOT,
  WORK_ROOT,
} from "./paths.mjs";
import {
  ensureControlBinary,
  ensureEdgeBinary,
  ensureHostBinary,
  ensureLachoJsApp,
  ensureAddonWasms,
} from "./build.mjs";
import {
  cleanAppDurable,
  killPorts,
  spawnProcess,
  startStaticFileServer,
  waitForLogMatch,
  waitForHttp,
  startDnsStub,
  writeControlConfig,
  writeEdgeConfig,
  writeHostConfig,
  writeOrgPlan,
  waitForTcpHttp,
  installAppDeploy,
} from "./process.mjs";
import { existsSync } from "node:fs";
import { createHmac } from "node:crypto";
import { execFileSync } from "node:child_process";

export async function startJavyHost({
  appId,
  appIds = [],
  logPath,
  hostConfigPath,
  wasmPath,
  ensureApp,
  clean = true,
  addons = ["sqlite"],
  env = {},
  cpuCyclesMonthly,
} = {}) {
  ensureHostBinary();
  ensureAddonWasms();
  if (ensureApp) ensureApp();
  else ensureLachoJsApp();
  killPorts([8080]);
  const ids = [...new Set([...(appId ? [appId] : []), ...appIds])];
  if (clean) {
    for (const id of ids) cleanAppDurable(id);
  }
  for (const id of ids) installAppDeploy(id, wasmPath ?? APP_DYN_WASM, { addons });
  if (cpuCyclesMonthly) {
    writeOrgPlan(undefined, { cpuCyclesMonthly });
  }
  await sleep(500);

  const hostBin = path.join(HOST_DIR, "target/release/lacho-host");
  if (!hostConfigPath) {
    const workDir = path.join(WORK_ROOT, "_default-host");
    hostConfigPath = writeHostConfig(workDir);
  }
  const proc = spawnProcess("lacho-host", hostBin, ["--config", hostConfigPath], {
    cwd: HOST_DIR,
    logPath,
    env,
  });

  await waitForHttp(`${HOST_URL}/`);
  return proc;
}

export async function startControlStack({
  workDir,
  hostLogPath,
  controlLogPath,
  edge = false,
  dnsCnames = null,
  dnsA = null,
  platformApps = false,
  plan = null,
  githubWebhookSecret = "",
} = {}) {
  const controlBin = ensureControlBinary();
  ensureLachoJsApp();
  killPorts([8080, 3001, 55432, 55433, ...(edge ? [9090, 8443, 9443, 9999] : [])]);
  await sleep(500);

  const dnsStub =
    (dnsCnames && Object.keys(dnsCnames).length) ||
    (dnsA && Object.keys(dnsA).length)
      ? await startDnsStub(dnsCnames || {}, dnsA || {})
      : null;
  const cfgPath = writeControlConfig(workDir, {
    edge,
    dnsNameservers: dnsStub ? [`127.0.0.1:${dnsStub.port}`] : [],
    controlAccess: platformApps ? ["api", "dashboard"] : [],
    githubWebhookSecret,
  });
  execFileSync(controlBin, ["migrate", "--config", cfgPath], {
    cwd: CONTROL_DIR,
    stdio: "pipe",
  });
  const hostConfigPath = writeHostConfig(workDir, {
    deployArtifacts: path.join(workDir, "artifacts"),
  });
  const hostProc = await startJavyHost({ logPath: hostLogPath, hostConfigPath });

  let edgeProc;
  let edgeStateDir;
  let staticServer;
  if (edge) {
    const cdnRoot = path.join(workDir, "cdn");
    staticServer = startStaticFileServer(cdnRoot, 9999);
    const edgeStack = await startEdge({ workDir });
    edgeProc = edgeStack.edgeProc;
    edgeStateDir = edgeStack.stateDir;
  }

  const controlProc = spawnProcess("lacho-control", controlBin, ["--config", cfgPath], {
    cwd: CONTROL_DIR,
    logPath: controlLogPath,
  });

  await waitForHttp(`${CONTROL_URL}/health`);
  // Workers may have started before control; wait until orch reconnect can deliver.
  if (hostLogPath) {
    await waitForLogMatch(hostLogPath, /orch: connected to control/, {
      timeoutMs: 30_000,
    });
  }
  await waitForLogMatch(controlLogPath, /orch host registered/, {
    timeoutMs: 30_000,
  });
  if (edge && edgeProc) {
    const edgeLog = path.join(workDir, "edge.log");
    await waitForLogMatch(edgeLog, /orch: connected to control/, {
      timeoutMs: 30_000,
    });
  }

  let platformAuth = null;
  if (platformApps) {
    const firstParty = await jsonRequest(`${CONTROL_URL}/v1/provision`, {
      method: "POST",
      token: TEST_PLATFORM_ORG_KEY,
      body: { name: "lacho", token_name: "operator" },
    });
    const platformOrgId = firstParty.org.id;
    for (const app of [
      { app_id: "api", name: "lacho-api" },
      { app_id: "dashboard", name: "apps/dashboard" },
    ]) {
      await jsonRequest(`${CONTROL_URL}/v1/orgs/${platformOrgId}/apps`, {
        method: "POST",
        token: TEST_PLATFORM_ORG_KEY,
        body: app,
      });
    }
    platformAuth = {
      platformOrgKey: firstParty.token,
      platformKey: TEST_PLATFORM_ORG_KEY,
      platformOrgId,
    };
  }

  // The platform org creates tenant orgs through the control API.
  const provisioned = await jsonRequest(`${CONTROL_URL}/v1/provision`, {
    method: "POST",
    token: TEST_PLATFORM_ORG_KEY,
    body: {
      name: "test",
      token_name: "test",
      ...(plan ? { plan_id: plan } : {}),
    },
  });
  const auth = {
    platformKey: TEST_PLATFORM_ORG_KEY,
    token: provisioned.token,
    orgId: provisioned.org.id,
  };
  const waitForPublicHttp = edgeStateDir
    ? () => waitForEdgeHttp()
    : undefined;
  return {
    hostProc,
    controlProc,
    edgeProc,
    edgeStateDir,
    staticServer,
    auth,
    platformAuth,
    cfgPath,
    waitForPublicHttp,
    dnsStub,
  };
}

/** Start lacho-api (Fastify) pointed at local control. */
export async function startLachoApi({ logPath } = {}) {
  const apiDir = path.join(ROOT, "apps/api");
  const entry = path.join(apiDir, "src/server.js");
  if (!existsSync(entry)) {
    throw new Error(`api missing at ${entry}. Run: cd engine/apps/api && npm install`);
  }
  const nodeModules = path.join(apiDir, "node_modules/fastify");
  if (!existsSync(nodeModules)) {
    throw new Error(
      `api deps missing. Run: cd engine/apps/api && npm install`,
    );
  }
  killPorts([8787]);
  await sleep(200);
  const proc = spawnProcess("lacho-api", process.execPath, ["src/server.js"], {
    cwd: apiDir,
    logPath,
    env: {
      LACHO_CONTROL_URL: CONTROL_URL,
      LACHO_API_KEY_SECRET: TEST_API_KEY_SECRET,
      LACHO_API_HOST: "127.0.0.1",
      LACHO_API_PORT: "8787",
    },
  });
  await waitForHttp(`${API_URL}/health`);
  return proc;
}

export function githubWebhookSignature(secret, body) {
  const mac = createHmac("sha256", secret);
  mac.update(body);
  return `sha256=${mac.digest("hex")}`;
}

/** Tear down everything returned by {@link startControlStack}. */
export async function stopControlStack(stack) {
  if (!stack) return;
  // Close the in-process static server first — leaving it open keeps the
  // Node event loop alive and races the next file on :9999.
  try {
    await stack.staticServer?.close?.();
  } catch {
    // ignore
  }
  try {
    await stack.dnsStub?.close?.();
  } catch {
    // ignore
  }
  stack.controlProc?.kill9();
  stack.hostProc?.kill9();
  stack.edgeProc?.kill9();
  killPorts([8080, 3001, 55432, 55433, 9090, 8443, 9443, 9999]);
  await sleep(300);
}

export async function startEdge({ workDir, logPath } = {}) {
  ensureEdgeBinary();
  killPorts([9090, 8443, 9443]);
  await sleep(200);

  const { cfgPath, stateDir } = writeEdgeConfig(workDir);
  const edgeBin = path.join(EDGE_DIR, "target/release/lacho-edge");
  const edgeProc = spawnProcess("lacho-edge", edgeBin, ["--config", cfgPath], {
    cwd: EDGE_DIR,
    logPath: logPath ?? path.join(workDir, "edge.log"),
  });

  await waitForHttp(`${EDGE_URL}/health`);
  return { edgeProc, stateDir, cfgPath };
}

export async function waitForEdgeHttp() {
  await waitForTcpHttp("http://127.0.0.1:8443/");
}

export async function waitForEdgeHttps() {
  await waitForTcpHttp("https://127.0.0.1:9443/", { timeoutMs: 30_000 });
}

export function edgePublicHost(appId) {
  return `${appId}.${EDGE_PUBLIC_BASE}`;
}

export function edgePublicUrl(appId, pathSuffix = "") {
  return `http://${edgePublicHost(appId)}${pathSuffix}`;
}

export function appUrl(appId, pathSuffix = "") {
  return `${HOST_URL}/${appId}${pathSuffix}`;
}

/** POST /v1/orgs/:org/apps/:id/deploy → 202 queued */
export async function postDeploy(appId, { token, orgId, path, source, timeoutMs = 30_000 } = {}) {
  if (!orgId) throw new Error("orgId required for deploy");
  const headers = { Authorization: `Bearer ${token}`, "content-type": "application/json" };
  const body = { path };
  if (source != null) body.source = source;

  const res = await fetch(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/deploy`, {
    method: "POST",
    headers,
    body: JSON.stringify(body),
    signal: AbortSignal.timeout(timeoutMs),
  });
  const text = await res.text();
  let json;
  try {
    json = text ? JSON.parse(text) : null;
  } catch {
    json = text;
  }
  if (res.status !== 202) {
    throw new Error(`POST deploy ${appId} → ${res.status}: ${text}`);
  }
  return json;
}

/** Poll GET /v1/orgs/:org/deploys/:id until live or failed */
export async function waitForDeploy(deployId, { token, orgId, timeoutMs = 120_000 } = {}) {
  if (!orgId) throw new Error("orgId required for waitForDeploy");
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const { deploy } = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/deploys/${deployId}`, { token });
    if (deploy.status === "live") return deploy;
    if (deploy.status === "failed") {
      throw new Error(deploy.error_message || "deploy failed");
    }
    await sleep(200);
  }
  throw new Error(`deploy ${deployId} timed out after ${timeoutMs}ms`);
}

/** Queue deploy job and wait until live */
export async function deployApp(appId, { token, orgId, path, source, timeoutMs = 120_000, addons = [] } = {}) {
  for (const kind of addons) {
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/addons`, {
      method: "POST",
      token,
      body: { kind },
    });
  }
  const queued = await postDeploy(appId, { token, orgId, path, source, timeoutMs });
  const deploy = await waitForDeploy(queued.deploy_id, { token, orgId, timeoutMs });
  return { ...queued, deploy };
}

/** Queue a one-off shell command (same path as POST …/run) and wait until it finishes. */
export async function runApp(
  appId,
  { token, orgId, command, path, install = true, timeoutMs = 600_000 } = {},
) {
  if (!orgId) throw new Error("orgId required for runApp");
  const queued = await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/run`, {
    method: "POST",
    token,
    body: { command, path, install },
    timeoutMs: 30_000,
  });
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const { run } = await jsonRequest(
      `${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/runs/${queued.run_id}`,
      { token },
    );
    if (run.status === "succeeded") return run;
    if (run.status === "failed") {
      const detail = [run.error_message, run.log].filter(Boolean).join("\n");
      throw new Error(detail || "run failed");
    }
    await sleep(500);
  }
  throw new Error(`run ${queued.run_id} timed out after ${timeoutMs}ms`);
}

export async function jsonRequest(url, { method = "GET", token, body, timeoutMs = 30_000 } = {}) {
  const headers = {};
  if (token) headers.Authorization = `Bearer ${token}`;
  if (body != null) headers["content-type"] = "application/json";

  const res = await fetch(url, {
    method,
    headers,
    body: body != null ? JSON.stringify(body) : undefined,
    signal: AbortSignal.timeout(timeoutMs),
  });
  const text = await res.text();
  let json;
  try {
    json = text ? JSON.parse(text) : null;
  } catch {
    json = text;
  }
  if (!res.ok) {
    const err = new Error(`${method} ${url} → ${res.status}: ${text}`);
    err.status = res.status;
    err.body = json;
    throw err;
  }
  return json;
}

/** Like jsonRequest but returns { status, body } without throwing on HTTP errors. */
export async function jsonRequestRaw(url, { method = "GET", token, body, timeoutMs = 30_000 } = {}) {
  const headers = {};
  if (token) headers.Authorization = `Bearer ${token}`;
  if (body != null) headers["content-type"] = "application/json";

  const res = await fetch(url, {
    method,
    headers,
    body: body != null ? JSON.stringify(body) : undefined,
    signal: AbortSignal.timeout(timeoutMs),
  });
  const text = await res.text();
  let json;
  try {
    json = text ? JSON.parse(text) : null;
  } catch {
    json = text;
  }
  return { status: res.status, body: json, text };
}

export {
  fetchRaw,
  forceCold,
  pushHostPolicy,
  wakeMicros,
  warmHeader,
} from "./http.mjs";
export {
  FIXTURE_APP,
  FIXTURE_PG_APP,
  FIXTURE_PRISMA_PG_APP,
  FIXTURE_NUXT_APP,
  ROOT,
  CONTROL_URL,
  API_URL,
  ADDON_GW_HTTP,
  POSTGRES_LISTEN,
  TEST_API_KEY_SECRET,
  HOST_URL,
  EDGE_URL,
  ORCH_TOKEN,
};

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}
