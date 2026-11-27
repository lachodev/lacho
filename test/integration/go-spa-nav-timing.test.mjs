import assert from "node:assert/strict";
import { after, before, describe, it } from "node:test";
import {
  launchHeadlessBrowser,
  openPage,
} from "../harness/browser.mjs";

/**
 * Chromium timing for a warm Go guest SPA — the same path Fusion navigation uses.
 * Set LACHO_APP_URL (default: live Fusionaly on this machine).
 * Does not start a second control stack: that would steal :8080.
 */
const appUrl = (process.env.LACHO_APP_URL ?? "http://fusionaly.localhost:8080").replace(
  /\/$/,
  "",
);

describe("go spa navigation timing (playwright)", { timeout: 120_000 }, () => {
  let browser;
  let page;

  before(async () => {
    browser = await launchHeadlessBrowser();
    ({ page } = await openPage(browser));
  });

  after(async () => {
    await browser?.close();
  });

  it("warm document TTFB and in-app XHR stay under 80ms", async () => {
    const first = await timedGoto(page, `${appUrl}/admin/administration/system`);
    const second = await timedGoto(page, `${appUrl}/admin/administration/account`);
    const xhr = await timedClientNav(page, [
      "/admin/administration/ingestion",
      "/admin/administration/agents",
      "/admin/administration/system",
    ]);

    const report = { first, second, xhr };
    const slow = [
      ["second document TTFB", second.ttfbMs],
      ...xhr.map((h) => [`xhr ${h.path}`, h.ms]),
    ].filter(([, ms]) => ms == null || ms >= 80);

    assert.ok(
      slow.length === 0,
      `browser still slow after warm: ${JSON.stringify(report)}`,
    );
  });
});

async function timedGoto(page, url) {
  const started = Date.now();
  const response = await page.goto(url, { waitUntil: "domcontentloaded" });
  const wallMs = Date.now() - started;
  const nav = await page.evaluate(() => {
    const e = performance.getEntriesByType("navigation")[0];
    if (!e) return null;
    return {
      ttfbMs: e.responseStart - e.requestStart,
      responseMs: e.responseEnd - e.requestStart,
      transferSize: e.transferSize,
    };
  });
  return {
    url,
    status: response?.status() ?? 0,
    wallMs,
    ttfbMs: nav?.ttfbMs ?? wallMs,
    responseMs: nav?.responseMs ?? wallMs,
  };
}

async function timedClientNav(page, paths) {
  const hits = [];
  for (const path of paths) {
    const href = path;
    const started = Date.now();
    const resPromise = page.waitForResponse(
      (res) => {
        const u = new URL(res.url());
        const kind = res.request().resourceType();
        return u.pathname === href && (kind === "xhr" || kind === "fetch");
      },
      { timeout: 15_000 },
    ).catch(() => null);
    const clicked = await page
      .locator(`a[href="${href}"], a[href$="${href}"]`)
      .first()
      .click({ timeout: 3_000 })
      .then(() => true)
      .catch(() => false);
    if (!clicked) {
      hits.push({ path, ms: null, skipped: "no link" });
      continue;
    }
    const res = await resPromise;
    const ms = Date.now() - started;
    hits.push({
      path,
      ms,
      status: res?.status() ?? 0,
      fromServiceWorker: false,
    });
  }
  return hits;
}
