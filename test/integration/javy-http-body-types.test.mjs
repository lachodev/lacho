import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { ensureLachoJsHttpBodyTypesApp } from "../harness/build.mjs";
import { HTTP_BODY_TYPES_APP_DYN_WASM } from "../harness/paths.mjs";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, startJavyHost } from "../harness/stack.mjs";

describe("javy HTTP response body types on lacho-host", () => {
  const appId = "javy-http-body-types";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-http-body-types");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      wasmPath: HTTP_BODY_TYPES_APP_DYN_WASM,
      ensureApp: ensureLachoJsHttpBodyTypesApp,
      addons: [],
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  async function getBytes(p) {
    const res = await fetch(appUrl(appId, p));
    const buf = Buffer.from(await res.arrayBuffer());
    return { status: res.status, buf, text: buf.toString("utf8") };
  }

  it("GET /string returns a string body", async () => {
    const got = await getBytes("/string");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.equal(got.text, "hello-string");
  });

  it("GET /u8 returns Uint8Array bytes", async () => {
    const got = await getBytes("/u8");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.deepEqual([...got.buf], [0, 1, 2, 255]);
  });

  it("GET /view returns a Uint8Array subarray", async () => {
    const got = await getBytes("/view");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.deepEqual([...got.buf], [10, 11, 12]);
  });

  it("GET /dataview returns DataView bytes", async () => {
    const got = await getBytes("/dataview");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.deepEqual([...got.buf], [21, 22]);
  });

  it("GET /clamped returns Uint8ClampedArray bytes", async () => {
    const got = await getBytes("/clamped");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.deepEqual([...got.buf], [1, 2, 3]);
  });

  it("GET /buffer returns a Buffer body", async () => {
    const got = await getBytes("/buffer");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.deepEqual([...got.buf], [7, 8, 9]);
  });

  it("GET /ab returns an ArrayBuffer body", async () => {
    const got = await getBytes("/ab");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.deepEqual([...got.buf], [4, 5, 6]);
  });

  it("GET /empty returns an empty body", async () => {
    const got = await getBytes("/empty");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.equal(got.buf.length, 0);
  });

  it("GET /sendfile returns HTML bytes", async () => {
    const got = await getBytes("/sendfile");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.match(got.text, /body-types/);
  });

  it("plugin write_response accepts ArrayBuffer", async () => {
    const got = await getBytes("/plugin-ab");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.deepEqual([...got.buf], [1, 2, 3, 4]);
  });

  it("plugin write_response accepts Buffer", async () => {
    const got = await getBytes("/plugin-buf");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.deepEqual([...got.buf], [11, 12, 13]);
  });

  it("plugin write_response accepts DataView", async () => {
    const got = await getBytes("/plugin-dataview");
    assert.equal(got.status, 200, got.text.slice(0, 200));
    assert.deepEqual([...got.buf], [21, 22]);
  });

  it("host log has no write_response type failure", async () => {
    const log = readFileSync(path.join(workDir, "host.log"), "utf8");
    assert.doesNotMatch(log, /write_response failed/);
    assert.doesNotMatch(log, /guest returned empty response/);
  });
});
