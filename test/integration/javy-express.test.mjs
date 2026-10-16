import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, jsonRequest, startJavyHost } from "../harness/stack.mjs";

describe("javy express on lacho-host", () => {
  const appId = "javy-express";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-express");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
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
    assert.equal(await res.text(), "lacho express fixture");
  });

  it("todo CRUD over real WASM + LachoSql", async () => {
    const first = await fetch(appUrl(appId, "/todos"));
    assert.equal(first.status, 200);
    const totalFuel = Number(first.headers.get("x-lacho-fuel-used"));
    const addonFuel = Number(first.headers.get("x-lacho-addon-fuel-used"));
    assert.ok(addonFuel > 0, "SQLite sibling must report consumed fuel");
    assert.ok(totalFuel >= addonFuel, "app fuel must include addon fuel");
    const empty = await first.json();
    assert.deepEqual(empty.todos, []);

    await jsonRequest(appUrl(appId, "/todos"), {
      method: "POST",
      body: { title: "Real WASM todo" },
    });

    const list = await jsonRequest(appUrl(appId, "/todos"));
    assert.equal(list.todos.length, 1);
    assert.equal(list.todos[0].title, "Real WASM todo");
  });

  it("POST text/plain body", async () => {
    const res = await fetch(appUrl(appId, "/echo-text"), {
      method: "POST",
      headers: { "content-type": "text/plain" },
      body: "hello raw text",
    });
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.equal(body.kind, "text");
    assert.equal(body.body, "hello raw text");
    assert.equal(body.flag, true);
  });

  it("POST raw binary body", async () => {
    const bytes = Buffer.from([0, 1, 2, 255]);
    const res = await fetch(appUrl(appId, "/echo-raw"), {
      method: "POST",
      headers: { "content-type": "application/octet-stream" },
      body: bytes,
    });
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.equal(body.len, 4);
    assert.equal(body.first, 0);
    assert.equal(body.last, 255);
  });

  it("POST multipart upload", async () => {
    const form = new FormData();
    form.append("title", "from-form");
    form.append("file", new Blob(["file-bytes"], { type: "text/plain" }), "note.txt");

    const res = await fetch(appUrl(appId, "/echo-upload"), { method: "POST", body: form });
    assert.equal(res.status, 200);
    const body = await res.json();
    assert.equal(body.field, "from-form");
    assert.equal(body.file.name, "note.txt");
    assert.equal(body.file.text, "file-bytes");
  });

  it("FK: insert parent then child via run() succeeds", async () => {
    const res = await fetch(appUrl(appId, "/fk-test"), { method: "POST" });
    const bodyStr = await res.text();
    assert.equal(res.status, 200, `FK run() got ${res.status}: ${bodyStr}`);
    const body = JSON.parse(bodyStr);
    assert.ok(body.user?.id, "user should have id");
    assert.ok(body.item?.user_id, "item should have user_id");
    assert.equal(body.item.user_id, body.user.id);
  });

  it("FK: insert parent then child via get() on INSERT RETURNING (drizzle-style) succeeds", async () => {
    const res = await fetch(appUrl(appId, "/fk-returning-test"), { method: "POST" });
    const bodyStr = await res.text();
    assert.equal(res.status, 200, `FK RETURNING got ${res.status}: ${bodyStr}`);
    const body = JSON.parse(bodyStr);
    assert.ok(body.user?.id, "user should have id");
    assert.ok(body.item?.user_id, "item should have user_id");
    assert.equal(body.item.user_id, body.user.id);
  });
});
