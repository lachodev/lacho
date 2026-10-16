import { execFileSync } from "node:child_process";
import { copyFileSync, cpSync, existsSync, mkdirSync, openSync, closeSync, readSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import dgram from "node:dgram";
import path from "node:path";
import { spawn } from "node:child_process";
import {
  HOST_DIR,
  HOST_URL,
  WORK_ROOT,
  JS_DIR,
  JAVY_BINARY,
  JAVY_RUNTIME_WASM,
  SQLITE_WASM,
  POSTGRES_WASM,
  VALKEY_WASM,
  ORCH_TOKEN,
  EDGE_PUBLIC_BASE,
  TEST_API_KEY_SECRET,
  TEST_PLATFORM_ORG_KEY,
  APP_DYN_WASM,
  UMAMI_CACHE_DIR,
  UMAMI_TAG,
  FORMBRICKS_CACHE_DIR,
  FORMBRICKS_TAG,
} from "./paths.mjs";
import { ensureAddonWasms, ensureStaticWebServerBinary } from "./build.mjs";

export function killPorts(ports) {
  for (const port of ports) {
    try {
      // Only LISTEN sockets — `lsof -ti :port` also matches client
      // connections and would SIGKILL the node test runner itself.
      execFileSync(
        "bash",
        ["-c", `lsof -nP -tiTCP:${port} -sTCP:LISTEN | xargs kill -9 2>/dev/null || true`],
        { stdio: "ignore" },
      );
    } catch {
      // ignore
    }
  }
}

/** Serve `rootDir` on 127.0.0.1:port for edge static prefixes (path = /{app_id}/…). */
export function startStaticFileServer(rootDir, port = 9999) {
  mkdirSync(rootDir, { recursive: true });
  const cfgPath = path.join(rootDir, "..", `static-web-server-${port}.toml`);
  writeFileSync(
    cfgPath,
    `[general]
host = "127.0.0.1"
port = ${port}
root = "${rootDir.replace(/\\/g, "/")}"
compression-static = true
compression = true
compression-level = "fastest"
cache-control-headers = false
directory-listing = false
`,
  );
  const logPath = path.join(rootDir, "..", `static-web-server-${port}.log`);
  const bin = ensureStaticWebServerBinary();
  const proc = spawnProcess(
    "static-web-server",
    bin,
    ["--config-file", cfgPath],
    { logPath },
  );
  return {
    port,
    proc,
    async close() {
      proc.kill9();
      await sleep(300);
    },
  };
}

export function prepareWorkDir(name) {
  const dir = path.join(WORK_ROOT, name);
  rmSync(dir, { recursive: true, force: true });
  mkdirSync(dir, { recursive: true });
  return dir;
}

/** Clone unmodified Umami (Next sample) into gitignored cache. Control builds it. */
export function ensureUmamiCheckout({ tag = UMAMI_TAG } = {}) {
  const dest = UMAMI_CACHE_DIR;
  const pkg = path.join(dest, "package.json");
  if (existsSync(pkg)) return dest;
  mkdirSync(path.dirname(dest), { recursive: true });
  if (existsSync(dest)) rmSync(dest, { recursive: true, force: true });
  execFileSync(
    "git",
    ["clone", "--depth", "1", "--branch", tag, "https://github.com/umami-software/umami.git", dest],
    { stdio: "inherit" },
  );
  return dest;
}

/** Copy Umami source into the test work dir without install/build leftovers. */
export function copyUmamiForDeploy(workDir) {
  const src = ensureUmamiCheckout();
  const dest = path.join(workDir, "umami");
  const skip = new Set(["node_modules", ".next", ".git", "generated", "geo"]);
  cpSync(src, dest, {
    recursive: true,
    filter: (p) => !skip.has(path.basename(p)),
  });
  return dest;
}

/** Clone unmodified Formbricks into gitignored cache. Control builds it. */
export function ensureFormbricksCheckout({ tag = FORMBRICKS_TAG } = {}) {
  const dest = FORMBRICKS_CACHE_DIR;
  const pkg = path.join(dest, "package.json");
  if (existsSync(pkg)) return dest;
  mkdirSync(path.dirname(dest), { recursive: true });
  if (existsSync(dest)) rmSync(dest, { recursive: true, force: true });
  execFileSync(
    "git",
    ["clone", "--depth", "1", "--branch", tag, "https://github.com/formbricks/formbricks.git", dest],
    { stdio: "inherit" },
  );
  return dest;
}

/** Copy Formbricks source into the test work dir without install/build leftovers. */
export function copyFormbricksForDeploy(workDir) {
  const src = ensureFormbricksCheckout();
  const dest = path.join(workDir, "formbricks");
  const skip = new Set(["node_modules", ".next", ".git", ".turbo", "coverage", "dist", "out"]);
  cpSync(src, dest, {
    recursive: true,
    filter: (p) => !skip.has(path.basename(p)),
  });
  return dest;
}

export function grepLog(filePath, pattern, n = 80) {
  if (!existsSync(filePath)) return `(missing ${filePath})`;
  const re = pattern instanceof RegExp ? pattern : new RegExp(pattern);
  const st = statSync(filePath);
  const max = 2 * 1024 * 1024;
  let text;
  if (st.size <= max) {
    text = readFileSync(filePath, "utf8");
  } else {
    const fd = openSync(filePath, "r");
    try {
      const buf = Buffer.alloc(max);
      const nread = readSync(fd, buf, 0, max, st.size - max);
      text = buf.toString("utf8", 0, nread);
    } finally {
      closeSync(fd);
    }
  }
  const lines = text.split("\n").filter((line) => re.test(line));
  return lines.slice(-n).join("\n") || `(no lines matching ${re} in ${filePath})`;
}

export function logTail(filePath, n = 120) {
  if (!existsSync(filePath)) return `(missing ${filePath})`;
  const st = statSync(filePath);
  const max = 64 * 1024;
  let text;
  if (st.size <= max) {
    text = readFileSync(filePath, "utf8");
  } else {
    const fd = openSync(filePath, "r");
    try {
      const buf = Buffer.alloc(max);
      const nread = readSync(fd, buf, 0, max, st.size - max);
      text = buf.toString("utf8", 0, nread);
    } finally {
      closeSync(fd);
    }
  }
  const lines = text.split("\n");
  return lines.slice(-n).join("\n");
}

export const TEST_ORG_ID = "test-org";

export function appDurableDir(appId, orgId = TEST_ORG_ID) {
  return path.join(HOST_DIR, "data/apps", orgId, appId);
}

export function cleanAppDurable(appId, orgId) {
  if (orgId) {
    rmSync(appDurableDir(appId, orgId), { recursive: true, force: true });
  } else {
    const root = path.join(HOST_DIR, "data/apps");
    if (existsSync(root)) {
      for (const name of readdirSync(root)) {
        if (name.startsWith(".") || name.startsWith("_")) continue;
        rmSync(path.join(root, name, appId), { recursive: true, force: true });
      }
    }
  }
  resetAppCpu(appId, orgId || TEST_ORG_ID);
}

function resetAppCpu(appId, orgId) {
  for (const dir of [
    path.join(HOST_DIR, "data/apps", orgId),
    path.join(HOST_DIR, "data/apps/_orgs", orgId),
  ]) {
    const cpuPath = path.join(dir, "cpu.json");
    if (!existsSync(cpuPath)) continue;
    try {
      const cpu = JSON.parse(readFileSync(cpuPath, "utf8"));
      if (cpu.apps && Object.prototype.hasOwnProperty.call(cpu.apps, appId)) {
        cpu.apps[appId] = 0;
        writeFileSync(cpuPath, JSON.stringify(cpu, null, 2));
      }
    } catch {
      /* quota file is best-effort */
    }
  }
}

/** Write `{data_root}/{org}/{app}/manifest.json` + `artifact/app.wasm` like a real deploy. */
export function installAppDeploy(appId, wasmPath = APP_DYN_WASM, { addons = [], orgId = TEST_ORG_ID } = {}) {
  if (!existsSync(wasmPath)) {
    throw new Error(`missing wasm for ${appId}: ${wasmPath}`);
  }
  const dir = appDurableDir(appId, orgId);
  mkdirSync(path.join(dir, "artifact"), { recursive: true });
  copyFileSync(wasmPath, path.join(dir, "artifact/app.wasm"));
  const vfsSrc = path.join(path.dirname(wasmPath), "vfs-chunks");
  let artifactVfsChunks = undefined;
  if (existsSync(path.join(vfsSrc, "index.json"))) {
    const vfsDest = path.join(dir, "artifact/vfs-chunks");
    rmSync(vfsDest, { recursive: true, force: true });
    cpSync(vfsSrc, vfsDest, { recursive: true });
    artifactVfsChunks = "artifact/vfs-chunks";
  }
  writeFileSync(
    path.join(dir, "manifest.json"),
    JSON.stringify({
      version: 1,
      artifact_wasm: "artifact/app.wasm",
      artifact_vfs_chunks: artifactVfsChunks,
      deploy_id: "test",
      deployed_at: new Date().toISOString(),
    }),
  );
  writeFileSync(path.join(dir, "org_id"), orgId);
  const orgDir = path.join(HOST_DIR, "data/apps", orgId);
  mkdirSync(orgDir, { recursive: true });
  if (!existsSync(path.join(orgDir, "plan.json"))) {
    writeFileSync(
      path.join(orgDir, "plan.json"),
      JSON.stringify({
        memory_bytes: 512 * 1024 * 1024,
        cpu_cycles_monthly: 50000000000,
        period_ends_at_unix: Math.floor(Date.now() / 1000) + 30 * 86400,
      }),
    );
  }
  if (addons.length) {
    writeFileSync(
      path.join(dir, "policy.json"),
      JSON.stringify({ addons: addons.map((kind) => ({ kind })) }),
    );
  }
}

export function writeOrgPlan(
  orgId = TEST_ORG_ID,
  { memoryBytes = 512 * 1024 * 1024, cpuCyclesMonthly = 50_000_000_000 } = {},
) {
  const orgDir = path.join(HOST_DIR, "data/apps", orgId);
  mkdirSync(orgDir, { recursive: true });
  const period = Math.floor(Date.now() / 1000) + 30 * 86400;
  writeFileSync(
    path.join(orgDir, "plan.json"),
    JSON.stringify({
      memory_bytes: memoryBytes,
      cpu_cycles_monthly: cpuCyclesMonthly,
      period_ends_at_unix: period,
    }),
  );
  writeFileSync(
    path.join(orgDir, "cpu.json"),
    JSON.stringify({ period_ends_at_unix: period, apps: {} }),
  );
}

export function writeHostConfig(
  workDir,
  {
    warmMax,
    idleBeforeSleep,
    blocklistFiles = [],
    blocklistUrls = [],
    blockedHosts = [],
    controlUrl = "http://127.0.0.1:3001",
    deployArtifacts = path.join(HOST_DIR, "data/artifacts"),
  } = {},
) {
  ensureAddonWasms();
  const cfgPath = path.join(workDir, "lacho-host.toml");
  const dataRoot = path.join(HOST_DIR, "data/apps").replace(/\\/g, "/");
  const formatList = (items) =>
    items.length === 0
      ? "[]"
      : `[\n${items.map((item) => `  "${item}"`).join(",\n")},\n]`;
  const lines = [
    'listen = "127.0.0.1:8080"',
    `data_root = "${dataRoot}"`,
    `deploy_artifacts = "${deployArtifacts.replace(/\\/g, "/")}"`,
    `public_base = "${EDGE_PUBLIC_BASE}"`,
    "",
    "[runtime.javy]",
    `engine = "${JAVY_RUNTIME_WASM.replace(/\\/g, "/")}"`,
    "",
    "[addons]",
    `sqlite = "${SQLITE_WASM.replace(/\\/g, "/")}"`,
    `postgres = "${POSTGRES_WASM.replace(/\\/g, "/")}"`,
    `valkey = "${VALKEY_WASM.replace(/\\/g, "/")}"`,
    "",
    "[host]",
    `warm_max = ${warmMax ?? 2000}`,
    'max_router_body = "64mb"',
    "",
    "[host.internal]",
    "node_request_fuel = 4000000000000",
    "node_boot_fuel = 1000000000000",
    "",
    "[defaults.limits.lifecycle]",
    `idle_before_sleep = "${idleBeforeSleep ?? "15s"}"`,
    "",
    "[host.egress]",
    ...(controlUrl ? [`control_url = "${controlUrl}"`] : []),
    `blocked_hosts = ${formatList(blockedHosts)}`,
    `blocklist_files = ${formatList(blocklistFiles)}`,
    `blocklist_urls = ${formatList(blocklistUrls)}`,
    "",
    "[host.orch]",
    'control_url = "http://127.0.0.1:3001"',
    `token = "${ORCH_TOKEN}"`,
    'host_id = "local"',
    "",
  ];
  mkdirSync(workDir, { recursive: true });
  writeFileSync(cfgPath, lines.join("\n"));
  return cfgPath;
}

export class ManagedProcess {
  #child;

  constructor(_name, child) {
    this.#child = child;
  }

  get pid() {
    return this.#child?.pid ?? null;
  }

  /** SIGKILL the child. Safe to call more than once. */
  kill(signal = "SIGKILL") {
    const child = this.#child;
    this.#child = null;
    if (!child?.pid) return;
    try {
      child.kill(signal);
    } catch {
      // already dead
    }
    try {
      // Belt-and-suspenders for detached children that ignore the handle kill.
      process.kill(child.pid, signal);
    } catch {
      // already dead
    }
  }

  kill9() {
    this.kill("SIGKILL");
  }
}

export function spawnProcess(_name, cmd, args, { cwd, env = {}, logPath } = {}) {
  let stdio = ["ignore", "ignore", "ignore"];
  if (logPath) {
    const fd = openSync(logPath, "w");
    stdio = ["ignore", fd, fd];
  }
  const child = spawn(cmd, args, {
    cwd,
    env: { ...process.env, CARGO_TARGET_DIR: undefined, ...env },
    detached: true,
    stdio,
  });
  // Don't keep the test runner alive waiting on these children — we tear
  // them down explicitly in after() via kill9 + killPorts.
  child.unref();
  return new ManagedProcess(_name, child);
}

export async function waitForHttp(url, { timeoutMs = 30_000, intervalMs = 250 } = {}) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(url);
      if (res.ok || res.status < 500) return res;
    } catch {
      // retry
    }
    await sleep(intervalMs);
  }
  throw new Error(`timed out waiting for ${url}`);
}

export async function waitForPath(filePath, { timeoutMs = 20_000 } = {}) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (existsSync(filePath)) return;
    await sleep(200);
  }
  throw new Error(`timed out waiting for ${filePath}`);
}

export async function waitUntilGone(filePath, { timeoutMs = 20_000 } = {}) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    if (!existsSync(filePath)) return;
    await sleep(200);
  }
  throw new Error(`timed out waiting for ${filePath} to disappear`);
}

export async function waitForEdgeHealth(url, pred, { timeoutMs = 20_000 } = {}) {
  const deadline = Date.now() + timeoutMs;
  let health;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(`${url.replace(/\/$/, "")}/health`);
      if (res.ok) {
        health = await res.json();
        if (pred(health)) return health;
      }
    } catch {
      // retry
    }
    await sleep(200);
  }
  throw new Error(`edge health timeout: ${JSON.stringify(health)}`);
}

/** Wait until a log file contains a matching line/regex. */
export async function waitForLogMatch(logPath, pattern, { timeoutMs = 30_000 } = {}) {
  const re = pattern instanceof RegExp ? pattern : new RegExp(pattern);
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      const text = readFileSync(logPath, "utf8");
      if (re.test(text)) return;
      if (/panic|could not compile/i.test(text) && !/orch/.test(text)) {
        // don't treat orch retry noise as fatal
      }
    } catch (err) {
      if (err.code !== "ENOENT") throw err;
    }
    await sleep(200);
  }
  throw new Error(`timed out waiting for ${re} in ${logPath}`);
}

/** Poll host until app policy/effective matches predicate. */
export async function waitForHostPolicy(
  appId,
  predicate = () => true,
  { timeoutMs = 20_000, effective = true } = {},
) {
  const path = effective
    ? `${HOST_URL}/v1/control/apps/${appId}/policy/effective`
    : `${HOST_URL}/v1/control/apps/${appId}/policy`;
  const deadline = Date.now() + timeoutMs;
  let last = null;
  while (Date.now() < deadline) {
    try {
      const res = await fetch(path);
      if (res.ok) {
        last = await res.json();
        if (predicate(last)) return last;
      }
    } catch {
      // retry
    }
    await sleep(200);
  }
  throw new Error(
    `timed out waiting for host policy ${appId}; last=${JSON.stringify(last)}`,
  );
}

function dnsNormalize(name) {
  return String(name).trim().replace(/\.$/, "").toLowerCase();
}

function encodeDnsName(name) {
  const labels = dnsNormalize(name).split(".").filter(Boolean);
  const parts = [];
  for (const label of labels) {
    const bytes = Buffer.from(label, "ascii");
    parts.push(Buffer.from([bytes.length]));
    parts.push(bytes);
  }
  parts.push(Buffer.from([0]));
  return Buffer.concat(parts);
}

function decodeDnsName(buf, offset) {
  const labels = [];
  const seen = new Set();
  let jumped = false;
  let end = offset;
  while (offset < buf.length) {
    const len = buf[offset];
    if (len === 0) {
      if (!jumped) end = offset + 1;
      break;
    }
    if ((len & 0xc0) === 0xc0) {
      if (offset + 1 >= buf.length) break;
      if (!jumped) end = offset + 2;
      offset = ((len & 0x3f) << 8) | buf[offset + 1];
      if (seen.has(offset)) break;
      seen.add(offset);
      jumped = true;
      continue;
    }
    offset += 1;
    labels.push(buf.toString("ascii", offset, offset + len));
    offset += len;
    if (!jumped) end = offset;
  }
  return { name: labels.join("."), end };
}

/** UDP DNS stub. Tests point control `[dns].nameservers` at this.
 * `cnames`: hostname → CNAME target. `aRecords`: hostname → IPv4 (ALIAS flattening). */
export function startDnsStub(cnames = {}, aRecords = {}) {
  const map = new Map(
    Object.entries(cnames).map(([host, target]) => [
      dnsNormalize(host),
      dnsNormalize(target),
    ]),
  );
  const aMap = new Map(
    Object.entries(aRecords).map(([host, ip]) => [dnsNormalize(host), ip]),
  );
  const socket = dgram.createSocket("udp4");
  socket.on("message", (msg, rinfo) => {
    if (msg.length < 12) return;
    const { name, end } = decodeDnsName(msg, 12);
    if (end + 4 > msg.length) return;
    const qtype = msg.readUInt16BE(end);
    const hostKey = dnsNormalize(name);
    const target = map.get(hostKey);
    const a = aMap.get(hostKey);
    const question = msg.subarray(12, end + 4);
    const header = Buffer.alloc(12);
    msg.copy(header, 0, 0, 2);
    let answer = Buffer.alloc(0);
    let ancount = 0;
    if (target && (qtype === 5 || qtype === 255)) {
      header.writeUInt16BE(0x8400, 2);
      const rdata = encodeDnsName(target);
      const rdlen = Buffer.alloc(2);
      rdlen.writeUInt16BE(rdata.length);
      answer = Buffer.concat([
        encodeDnsName(name),
        Buffer.from([0x00, 0x05, 0x00, 0x01]),
        Buffer.from([0x00, 0x00, 0x00, 0x3c]),
        rdlen,
        rdata,
      ]);
      ancount = 1;
    } else if (a && (qtype === 1 || qtype === 255)) {
      header.writeUInt16BE(0x8400, 2);
      const rdata = Buffer.from(a.split(".").map((n) => Number(n)));
      const rdlen = Buffer.alloc(2);
      rdlen.writeUInt16BE(rdata.length);
      answer = Buffer.concat([
        encodeDnsName(name),
        Buffer.from([0x00, 0x01, 0x00, 0x01]),
        Buffer.from([0x00, 0x00, 0x00, 0x3c]),
        rdlen,
        rdata,
      ]);
      ancount = 1;
    } else {
      header.writeUInt16BE(0x8183, 2);
    }
    header.writeUInt16BE(1, 4);
    header.writeUInt16BE(ancount, 6);
    socket.send(Buffer.concat([header, question, answer]), rinfo.port, rinfo.address);
  });
  return new Promise((resolve, reject) => {
    socket.once("error", reject);
    socket.bind(0, "127.0.0.1", () => {
      socket.removeListener("error", reject);
      resolve({
        port: socket.address().port,
        setCname(host, target) {
          map.set(dnsNormalize(host), dnsNormalize(target));
        },
        setA(host, ip) {
          aMap.set(dnsNormalize(host), ip);
        },
        close() {
          return new Promise((done) => socket.close(done));
        },
      });
    });
  });
}

export function writeControlConfig(
  workDir,
  {
    edge = false,
    dnsNameservers = [],
    controlAccess = [],
    githubWebhookSecret = "",
  } = {},
) {
  const buildSandbox =
    process.env.LACHO_TEST_BUILD_SANDBOX?.trim().toLowerCase() || "direct";
  if (buildSandbox !== "direct" && buildSandbox !== "docker") {
    throw new Error(
      `[test harness] LACHO_TEST_BUILD_SANDBOX must be "direct" or "docker", got: ${buildSandbox}`,
    );
  }
  const cfgPath = path.join(workDir, "lacho-control.toml");
  const dbPath = path.join(workDir, "lacho.db");
  const jsRoot = JS_DIR.replace(/\\/g, "/");
  // `edge` flag kept for call-site compatibility; routing sync is orch-only.
  const edgeBlock = `
public_base = "${EDGE_PUBLIC_BASE}"
public_url_scheme = "http"
control_access = [${controlAccess.map((id) => `"${id}"`).join(", ")}]
`;
  void edge;
  const dnsBlock = dnsNameservers.length
    ? `
[dns]
nameservers = [${dnsNameservers.map((s) => `"${s}"`).join(", ")}]
`
    : "";
  const githubBlock = githubWebhookSecret
    ? `
[github_app]
webhook_secret = ${JSON.stringify(githubWebhookSecret)}
`
    : "";
  writeFileSync(
    cfgPath,
    `listen = "127.0.0.1:3001"
database = "sqlite:${dbPath}?mode=rwc"
max_upload = "64mb"
api_key_secret = "${TEST_API_KEY_SECRET}"
platform_key = "${TEST_PLATFORM_ORG_KEY}"
${edgeBlock}
${dnsBlock}
${githubBlock}
[runtime.javy]
compiler = "${jsRoot}"
binary = "${JAVY_BINARY.replace(/\\/g, "/")}"
engine = "${JAVY_RUNTIME_WASM.replace(/\\/g, "/")}"

[build]
sandbox = "${buildSandbox}"
pkg_cache = "${path.join(workDir, "pkg").replace(/\\/g, "/")}"
fnm_dir = "${path.join(workDir, "fnm").replace(/\\/g, "/")}"

[orch]
shared_token = "${ORCH_TOKEN}"

[addon_gw]
listen_postgres = "127.0.0.1:55432"
listen_http = "127.0.0.1:55433"

[assets]
type = "filesystem"
path = "${path.join(workDir, "cdn").replace(/\\/g, "/")}"

[sources]
default = "filesystem"

[sources.entries.filesystem]
type = "filesystem"
enabled = true
`
  );
  return cfgPath;
}

export function writeEdgeConfig(workDir) {
  const cfgPath = path.join(workDir, "lacho-edge.toml");
  const stateDir = path.join(workDir, "edge-state").replace(/\\/g, "/");
  writeFileSync(
    cfgPath,
    `listen = "127.0.0.1:9090"
http_listen = "127.0.0.1:8443"
https_listen = "127.0.0.1:9443"
public_base = "localhost"
state_dir = "${stateDir}"
control_url = "http://127.0.0.1:3001"

[orch]
token = "${ORCH_TOKEN}"
`
  );
  return { cfgPath, stateDir };
}

export async function waitForTcpHttp(url, { timeoutMs = 30_000, intervalMs = 250 } = {}) {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    try {
      await fetch(url, { signal: AbortSignal.timeout(2000) });
      return;
    } catch (err) {
      const code = err?.cause?.code;
      if (code !== "ECONNREFUSED" && code !== "ETIMEDOUT") {
        return;
      }
    }
    await sleep(intervalMs);
  }
  throw new Error(`timed out waiting for ${url}`);
}

function sleep(ms) {
  return new Promise((r) => setTimeout(r, ms));
}

export { sleep };
