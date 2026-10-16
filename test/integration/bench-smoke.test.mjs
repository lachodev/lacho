import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { ensureBenchBinary } from "../harness/build.mjs";
import { prepareWorkDir, sleep } from "../harness/process.mjs";
import { startJavyHost } from "../harness/stack.mjs";

describe("bench smoke", () => {
  let workDir;
  let hostProc;
  let benchBin;

  before(async () => {
    workDir = prepareWorkDir("bench-smoke");
    benchBin = ensureBenchBinary();
    hostProc = await startJavyHost({
      appIds: ["app-0", "app-1", "app-2"],
      logPath: path.join(workDir, "host.log"),
    });
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
  });

  it("spread and load complete with lacho errors", () => {
    const spreadOut = execFileSync(benchBin, ["spread", "--apps", "3", "--concurrency", "2"], {
      encoding: "utf8",
    });
    assert.match(spreadOut, /ok=3/);
    assert.match(spreadOut, /err=0/);

    const loadOut = execFileSync(
      benchBin,
      ["load", "--apps", "1", "--requests", "8", "--concurrency", "2", "--path", "/todos"],
      { encoding: "utf8" }
    );
    assert.match(loadOut, /ok=8/);
    assert.match(loadOut, /err=0/);
  });
});
