import http from "node:http";
import { readFileSync } from "node:fs";

/**
 * Local HTTP server that serves a blocklist body — exercises host `blocklist_urls`
 * without depending on URLhaus/HaGeZi or env gates.
 */
export function startBlocklistFeedServer(body) {
  return new Promise((resolve, reject) => {
    const server = http.createServer((req, res) => {
      if (req.method !== "GET" || req.url !== "/feed.txt") {
        res.writeHead(404);
        res.end();
        return;
      }
      res.writeHead(200, { "content-type": "text/plain; charset=utf-8" });
      res.end(body);
    });
    server.on("error", reject);
    server.listen(0, "127.0.0.1", () => {
      const { port } = server.address();
      resolve({
        url: `http://127.0.0.1:${port}/feed.txt`,
        close() {
          return new Promise((r) => server.close(() => r()));
        },
      });
    });
  });
}

export function loadBlocklistFixture(path) {
  return readFileSync(path, "utf8");
}

export async function waitUntilHostBlocks(probe, url, { timeoutMs = 15_000, intervalMs = 200 } = {}) {
  const deadline = Date.now() + timeoutMs;
  let last;
  while (Date.now() < deadline) {
    last = await probe(url);
    if (last.status === 502 && /blocked/i.test(String(last.body ?? ""))) {
      return last;
    }
    await new Promise((r) => setTimeout(r, intervalMs));
  }
  throw new Error(
    `timed out waiting for host block on ${url}; last=${JSON.stringify(last)}`,
  );
}
