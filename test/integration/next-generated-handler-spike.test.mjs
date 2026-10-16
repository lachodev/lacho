import assert from "node:assert/strict";
import { existsSync } from "node:fs";
import http from "node:http";
import { createRequire } from "node:module";
import path from "node:path";
import { PassThrough } from "node:stream";
import { after, describe, it } from "node:test";
import { AsyncLocalStorage } from "node:async_hooks";
import { JS_DIR, UMAMI_CACHE_DIR } from "../harness/paths.mjs";

/**
 * Generated Next route modules export handler(req, res, ctx).
 * This proves that contract on Node without NextNodeServer / startServer.
 * Guest/QuickJS packing is a later step; a fail here is a no-go for the compiler.
 */
const heartbeatPath = path.join(
  UMAMI_CACHE_DIR,
  ".next/server/app/api/heartbeat/route.js",
);
const loginPath = path.join(UMAMI_CACHE_DIR, ".next/server/app/login/page.js");
const umamiBuilt = existsSync(heartbeatPath) && existsSync(loginPath);

function mockPair(url, { method = "GET", headers = {} } = {}) {
  const sock = new PassThrough();
  const req = new http.IncomingMessage(sock);
  req.url = url;
  req.method = method;
  req.headers = { host: "localhost:3000", ...headers };
  req.httpVersion = "1.1";
  req.complete = true;
  req.socket = sock;

  const chunks = [];
  const res = new http.ServerResponse(req);
  res.assignSocket(sock);
  const origWrite = res.write.bind(res);
  const origEnd = res.end.bind(res);
  res.write = function write(c, enc, cb) {
    if (c && typeof c !== "function") {
      chunks.push(Buffer.from(c, typeof enc === "string" ? enc : undefined));
    }
    return origWrite(c, enc, cb);
  };
  res.end = function end(c, enc, cb) {
    if (c && typeof c !== "function") {
      chunks.push(Buffer.from(c, typeof enc === "string" ? enc : undefined));
    }
    return origEnd(c, enc, cb);
  };
  return {
    req,
    res,
    body: () => Buffer.concat(chunks).toString("utf8"),
    waitClose: () =>
      new Promise((resolve) => {
        const t = setTimeout(() => resolve("timeout"), 8_000);
        const done = (why) => {
          clearTimeout(t);
          resolve(why);
        };
        res.once("finish", () => done("finish"));
        res.once("close", () => done("close"));
      }),
  };
}

async function invokeHandler(mod, url, opts) {
  const pair = mockPair(url, opts);
  const waiters = [];
  const ctx = {
    waitUntil(p) {
      waiters.push(Promise.resolve(p));
    },
  };
  await mod.handler(pair.req, pair.res, ctx);
  if (!pair.res.writableEnded) {
    await pair.waitClose();
  }
  await Promise.allSettled(waiters);
  return { status: pair.res.statusCode, body: pair.body(), headers: pair.res.getHeaders() };
}

describe("next generated handler spike", { concurrency: false }, () => {
  if (!umamiBuilt) {
    it("skips unless Umami .next is already built in test/.cache/umami", () => {
      assert.ok(true);
    });
    return;
  }

  const prevCwd = process.cwd();
  process.chdir(UMAMI_CACHE_DIR);
  globalThis.AsyncLocalStorage = AsyncLocalStorage;
  const require = createRequire(path.join(UMAMI_CACHE_DIR, "package.json"));

  after(() => {
    process.chdir(prevCwd);
  });

  it("loads an App route handler without NextNodeServer", () => {
    const mod = require(heartbeatPath);
    assert.equal(typeof mod.handler, "function");
    assert.ok(mod.routeModule);
    assert.notEqual(mod.routeModule.constructor?.name, "NextNodeServer");
    assert.equal(mod.routeModule.definition?.kind, "APP_ROUTE");
  });

  it("GET /api/heartbeat returns JSON without NextNodeServer", async () => {
    const mod = require(heartbeatPath);
    const { status, body } = await invokeHandler(mod, "/api/heartbeat");
    assert.equal(status, 200);
    assert.equal(JSON.parse(body).ok, true);
  });

  it("GET /login renders HTML without NextNodeServer", async () => {
    const mod = require(loginPath);
    assert.equal(typeof mod.handler, "function");
    assert.equal(mod.routeModule.definition?.kind, "APP_PAGE");
    const { status, body, headers } = await invokeHandler(mod, "/login", {
      headers: { accept: "text/html" },
    });
    assert.equal(status, 200);
    assert.match(String(headers["content-type"] || ""), /text\/html/i);
    assert.match(body, /login|password|username|umami/i);
    assert.ok(!/NextNodeServer/.test(body));
  });

  it("manifest dispatcher serves heartbeat and login without NextNodeServer", async () => {
    const standaloneDir = path.join(UMAMI_CACHE_DIR, ".next/standalone");
    assert.ok(existsSync(path.join(standaloneDir, "server.js")));
    const { createNextGeneratedHandler } = require(
      path.join(JS_DIR, "lib/next-generated-dispatch.cjs"),
    );
    process.chdir(standaloneDir);
    try {
      const handler = createNextGeneratedHandler({ dir: standaloneDir });

      const hb = mockPair("/api/heartbeat");
      await handler(hb.req, hb.res);
      if (!hb.res.writableEnded) await hb.waitClose();
      assert.equal(hb.res.statusCode, 200);
      assert.equal(JSON.parse(hb.body()).ok, true);

      const login = mockPair("/login", { headers: { accept: "text/html" } });
      await handler(login.req, login.res);
      if (!login.res.writableEnded) await login.waitClose();
      assert.equal(login.res.statusCode, 200);
      assert.match(login.body(), /login|password|username|umami/i);
    } finally {
      process.chdir(UMAMI_CACHE_DIR);
    }
  });
});
