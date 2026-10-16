import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { ensureLachoJsAsyncIoApp } from "../harness/build.mjs";
import { ASYNC_IO_APP_DYN_WASM } from "../harness/paths.mjs";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { appUrl, jsonRequest, startJavyHost } from "../harness/stack.mjs";

describe("javy async I/O on lacho-host", () => {
  const appId = "javy-async-io";
  let workDir;
  let hostProc;

  before(async () => {
    workDir = prepareWorkDir("javy-async-io");
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      wasmPath: ASYNC_IO_APP_DYN_WASM,
      ensureApp: ensureLachoJsAsyncIoApp,
      addons: [],
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("outbound fetch yields so a later microtask runs before the response", async () => {
    const body = await jsonRequest(appUrl(appId, "/async-io"));
    assert.deepEqual(body.events, ["microtask", "fetch-done"], JSON.stringify(body));
    assert.equal(body.yielded, true, JSON.stringify(body));
  });
});
