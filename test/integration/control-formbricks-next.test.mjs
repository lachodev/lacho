import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { existsSync, readFileSync } from "node:fs";
import {
  appDurableDir,
  cleanAppDurable,
  copyFormbricksForDeploy,
  grepLog,
  logTail,
  prepareWorkDir,
  sleep,
} from "../harness/process.mjs";
import {
  CONTROL_URL,
  deployApp,
  runApp,
  edgePublicHost,
  jsonRequest,
  startControlStack,
  stopControlStack,
} from "../harness/stack.mjs";
import {
  fatalBrowserErrors,
  launchHeadlessBrowser,
  openPage,
} from "../harness/browser.mjs";

/**
 * Unmodified Formbricks (Next.js turbopack monorepo) through the customer path.
 * Chromium must paint a real signup/login form, not a missing-module 500.
 */
describe("formbricks next control deploy", { concurrency: false, timeout: 3_600_000 }, () => {
  const appId = "e2e-formbricks";
  const deployTimeoutMs = 1_800_000;
  const bootTimeoutMs = 300_000;
  let workDir;
  let stack;
  let formbricksPath;
  let hostLogPath;
  let controlLogPath;
  let browser;
  let publicUrl;

  function failWithLogs(err) {
    const orgId = stack?.auth?.orgId;
    const guestLog = orgId
      ? path.join(appDurableDir(appId, orgId), "logs.ndjson")
      : null;
    const guestText =
      guestLog && existsSync(guestLog)
        ? readFileSync(guestLog, "utf8").slice(-8000)
        : "(no guest logs.ndjson)";
    const msg = [
      String(err?.stack || err),
      "--- control.log ---",
      logTail(controlLogPath),
      "--- host.log ([lacho-host]) ---",
      grepLog(hostLogPath, /\[lacho-host\]/),
      "--- guest console ---",
      guestText,
    ].join("\n");
    throw new Error(msg);
  }

  before(async () => {
    workDir = prepareWorkDir("control-formbricks-next");
    formbricksPath = copyFormbricksForDeploy(workDir);
    hostLogPath = path.join(workDir, "host.log");
    controlLogPath = path.join(workDir, "control.log");
    cleanAppDurable(appId);
    stack = await startControlStack({
      workDir,
      edge: true,
      hostLogPath,
      controlLogPath,
      plan: "vibe",
    });
    await stack.waitForPublicHttp();
    browser = await launchHeadlessBrowser();
    const { token, orgId } = stack.auth;
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps`, {
      method: "POST",
      token,
      body: { app_id: appId, name: "Formbricks Next" },
    });
    publicUrl = `http://${edgePublicHost(appId)}:8443`;
    const secret = randomBytes(32).toString("hex");
    await jsonRequest(`${CONTROL_URL}/v1/orgs/${orgId}/apps/${appId}/env`, {
      method: "PUT",
      token,
      body: {
        WEBAPP_URL: publicUrl,
        NEXTAUTH_URL: publicUrl,
        NEXTAUTH_SECRET: secret,
        ENCRYPTION_KEY: secret,
        CRON_SECRET: secret,
        CUBEJS_API_SECRET: secret,
        CUBEJS_API_URL: "http://127.0.0.1:4000",
        HUB_API_URL: "http://127.0.0.1:8788",
        HUB_API_KEY: secret,
        AUTHZED_ENABLED: "true",
        AUTHZED_ENDPOINT: "localhost:50051",
        AUTHZED_TOKEN: secret,
        AUTHZED_SYSTEM_KEY: "formbricks",
        AUTHZED_CONSISTENCY: "fully_consistent",
        AUTHZED_INSECURE: "true",
      },
    });
  });

  after(async () => {
    if (browser) await browser.close();
    await stopControlStack(stack);
  });

  it("control builds Formbricks and Chromium paints signup or login", async () => {
    const { token, orgId } = stack.auth;
    try {
      const { deploy } = await deployApp(appId, {
        token,
        orgId,
        path: formbricksPath,
        addons: ["postgres", "valkey"],
        timeoutMs: deployTimeoutMs,
      });
      assert.equal(deploy.status, "live");
      await runApp(appId, {
        token,
        orgId,
        path: formbricksPath,
        install: false,
        command: "pnpm run db:migrate:deploy",
        timeoutMs: 1_200_000,
      });
    } catch (err) {
      failWithLogs(err);
    }
    await sleep(500);

    const url = `${publicUrl}/`;
    const { page, consoleErrors, pageErrors } = await openPage(browser);
    try {
      try {
        const probe = await page.request.get(url, { timeout: bootTimeoutMs });
        const status = probe.status();
        const body = await probe.text();
        const ctype = probe.headers()["content-type"] || "";
        if (status >= 400 || !/text\/html/i.test(ctype)) {
          failWithLogs(
            new Error(
              `GET ${url} → ${status} ${ctype}: ${body.slice(0, 800)}`,
            ),
          );
        }
        await page.goto(url, { waitUntil: "domcontentloaded", timeout: bootTimeoutMs });
      } catch (err) {
        failWithLogs(err);
      }
      await page.waitForTimeout(2_000);
      const fatalEarly = fatalBrowserErrors(consoleErrors, pageErrors);
      if (fatalEarly.length) {
        const html = await page.content();
        failWithLogs(
          new Error(
            [
              `Chromium page errors at ${url}`,
              ...fatalEarly,
              `title=${await page.title()}`,
              `htmlHead=${html.slice(0, 500)}`,
            ].join("\n"),
          ),
        );
      }
      const authField = page
        .locator(
          'input[type="password"], input[type="email"], input[name="email"], input[name="password"]',
        )
        .first();
      const assetMisses = [];
      page.on("requestfailed", (req) => {
        const u = req.url();
        if (u.includes("/_next/") || u.includes("/setup/")) {
          assetMisses.push(`${u} ${req.failure()?.errorText || "failed"}`);
        }
      });
      page.on("response", (res) => {
        if (res.status() >= 400 && res.url().includes("/_next/")) {
          assetMisses.push(`${res.status()} ${res.url()}`);
        }
      });
      try {
        await page.goto(`${publicUrl}/setup/signup`, {
          waitUntil: "domcontentloaded",
          timeout: bootTimeoutMs,
        });
        const showEmail = page.getByTestId("signup-show-login");
        await showEmail.waitFor({ state: "visible", timeout: bootTimeoutMs });
        await showEmail.click();
        await authField.waitFor({ state: "visible", timeout: 60_000 });
      } catch (err) {
        const html = await page.content();
        const text = await page.locator("body").innerText().catch(() => "");
        failWithLogs(
          new Error(
            [
              `Chromium never saw a signup/login field at ${url}`,
              String(err?.message || err),
              `url=${page.url()}`,
              `title=${await page.title()}`,
              `bodyText=${text.slice(0, 500)}`,
              `htmlHead=${html.slice(0, 500)}`,
              `assetMisses=${assetMisses.slice(0, 20).join(" | ") || "(none)"}`,
              `pageErrors=${pageErrors.join(" | ") || "(none)"}`,
              `consoleErrors=${consoleErrors.join(" | ") || "(none)"}`,
            ].join("\n"),
          ),
        );
      }
      assert.equal(await page.locator("template[data-dgst]").count(), 0);
      const fatal = fatalBrowserErrors(consoleErrors, pageErrors);
      assert.equal(fatal.length, 0, fatal.join("\n"));
    } finally {
      await page.close();
    }
  });
});
