import assert from "node:assert/strict";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { after, before, describe, it } from "node:test";
import {
  loadBlocklistFixture,
  startBlocklistFeedServer,
  waitUntilHostBlocks,
} from "../harness/blocklist-feed.mjs";
import { prepareWorkDir, sleep, writeHostConfig } from "../harness/process.mjs";
import { appUrl, jsonRequest, startJavyHost } from "../harness/stack.mjs";

const FIXTURE_BLOCKLIST = path.join(
  path.dirname(fileURLToPath(import.meta.url)),
  "../fixtures/egress-blocklist.txt",
);

describe("egress blocklist enforcement", () => {
  const appId = "egress-blocklist";
  let workDir;
  let hostProc;
  let feedServer;

  async function probe(url) {
    return jsonRequest(appUrl(appId, `/fetch-probe?url=${encodeURIComponent(url)}`));
  }

  before(async () => {
    workDir = prepareWorkDir("egress-blocklist");
    const feedBody = loadBlocklistFixture(FIXTURE_BLOCKLIST);
    feedServer = await startBlocklistFeedServer(feedBody);
    const hostConfigPath = writeHostConfig(workDir, {
      blocklistUrls: [feedServer.url],
    });
    hostProc = await startJavyHost({
      appId,
      logPath: path.join(workDir, "host.log"),
      hostConfigPath,
    });
    await waitUntilHostBlocks(probe, "http://blocked-miner.test/pool");
  });

  after(async () => {
    hostProc?.kill();
    await sleep(300);
    hostProc?.kill9();
    await feedServer?.close();
  });

  it("blocks cloud metadata IP (SSRF hardening in code)", async () => {
    const body = await probe("http://169.254.169.254/latest/meta-data/");
    assert.equal(body.status, 502);
    assert.match(body.body, /blocked/i);
  });

  it("blocks loopback IP literals", async () => {
    const body = await probe("http://127.0.0.1:8080/");
    assert.equal(body.status, 502);
    assert.match(body.body, /blocked/i);
  });

  it("blocks domains loaded from blocklist_urls", async () => {
    const body = await probe("http://blocked-miner.test/pool");
    assert.equal(body.status, 502);
    assert.match(body.body, /blocked/i);
  });

  it("blocks adblock-format entries from blocklist_urls", async () => {
    const body = await probe("http://sub.evil-feed.test/x");
    assert.equal(body.status, 502);
    assert.match(body.body, /blocked/i);
  });

  it("does not block domains absent from the feed", async () => {
    const body = await probe("http://not-on-this-feed.example/");
    assert.doesNotMatch(String(body.body ?? ""), /egress host blocked/i);
  });
});
