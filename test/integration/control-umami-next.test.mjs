import assert from "node:assert/strict";
import path from "node:path";
import { after, before, describe, it } from "node:test";
import { existsSync, readFileSync } from "node:fs";
import {
  appDurableDir,
  cleanAppDurable,
  copyUmamiForDeploy,
  grepLog,
  logTail,
  prepareWorkDir,
  sleep,
} from "../harness/process.mjs";
import {
  CONTROL_URL,
  deployApp,
  edgePublicHost,
  jsonRequest,
  jsonRequestRaw,
  startControlStack,
  stopControlStack,
} from "../harness/stack.mjs";
import {
  fatalBrowserErrors,
  launchHeadlessBrowser,
  openPage,
} from "../harness/browser.mjs";

/**
 * Unmodified Umami (Next.js) through the customer path:
 * lacho-control installs+builds, lacho-host boots. No prebuilt wasm.
 * Chromium must paint a real login/setup form, not a Flight/error shell.
 */
describe("umami next control deploy", { concurrency: false, timeout: 1_800_000 }, () => {
  const appId = "e2e-umami";
  const deployTimeoutMs = 1_200_000;
  const bootTimeoutMs = 300_000;
  let workDir;
  let stack;
  let umamiPath;
  let hostLogPath;
  let controlLogPath;
  let browser;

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
    workDir = prepareWorkDir("control-umami-next");
    umamiPath = copyUmamiForDeploy(workDir);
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
      body: { app_id: appId, name: "Umami Next" },
    });
  });

  after(async () => {
    if (browser) await browser.close();
    await stopControlStack(stack);
  });

  it("control builds Umami and Chromium paints the login form", async () => {
    const { token, orgId } = stack.auth;
    try {
      const { deploy } = await deployApp(appId, {
        token,
        orgId,
        path: umamiPath,
        addons: ["postgres"],
        timeoutMs: deployTimeoutMs,
      });
      assert.equal(deploy.status, "live");
    } catch (err) {
      failWithLogs(err);
    }
    await sleep(500);

    const url = `http://${edgePublicHost(appId)}:8443/`;
    const { page, consoleErrors, pageErrors } = await openPage(browser);
    try {
      try {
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
      const password = page.locator('input[type="password"]').first();
      try {
        await password.waitFor({ state: "visible", timeout: bootTimeoutMs });
      } catch (err) {
        const html = await page.content();
        const text = await page.locator("body").innerText().catch(() => "");
        failWithLogs(
          new Error(
            [
              `Chromium never saw a password field at ${url}`,
              String(err?.message || err),
              `title=${await page.title()}`,
              `bodyText=${text.slice(0, 500)}`,
              `htmlHead=${html.slice(0, 500)}`,
              `pageErrors=${pageErrors.join(" | ") || "(none)"}`,
              `consoleErrors=${consoleErrors.join(" | ") || "(none)"}`,
            ].join("\n"),
          ),
        );
      }

      const userCount = await page
        .locator(
          'input[name="username"], input[name="email"], input[type="email"], input[autocomplete="username"]',
        )
        .count();
      assert.ok(userCount > 0, "login/setup form must include a username or email field");
      assert.equal(await page.locator("template[data-dgst]").count(), 0);
      const fatal = fatalBrowserErrors(consoleErrors, pageErrors);
      assert.equal(fatal.length, 0, fatal.join("\n"));
    } finally {
      await page.close();
    }
  });

  it("POST /api/auth/login with a wrong password is JSON 401, not empty 500", async () => {
    const url = `http://${edgePublicHost(appId)}:8443/api/auth/login`;
    let result;
    try {
      result = await jsonRequestRaw(url, {
        method: "POST",
        body: { username: "admin", password: "definitely-not-umami" },
        timeoutMs: 120_000,
      });
    } catch (err) {
      failWithLogs(err);
    }
    if (result.status === 500 && !result.text) {
      failWithLogs(
        new Error("POST /api/auth/login empty 500 (guest trap); wrong password must be JSON 401"),
      );
    }
    if (result.status !== 401) {
      failWithLogs(
        new Error(
          `wrong password expected 401 JSON, got ${result.status}: ${String(result.text).slice(0, 800)}`,
        ),
      );
    }
    assert.equal(typeof result.body, "object", `body=${String(result.text).slice(0, 200)}`);
    assert.notEqual(result.body, null);
    assert.equal(
      result.body?.error?.code,
      "incorrect-username-password",
      JSON.stringify(result.body),
    );
  });

  it("Chromium logs in with admin/umami", async () => {
    const url = `http://${edgePublicHost(appId)}:8443/`;
    const { page, consoleErrors, pageErrors } = await openPage(browser);
    try {
      try {
        await page.goto(url, { waitUntil: "domcontentloaded", timeout: bootTimeoutMs });
      } catch (err) {
        failWithLogs(err);
      }
      const password = page.locator('input[type="password"]').first();
      try {
        await password.waitFor({ state: "visible", timeout: bootTimeoutMs });
      } catch (err) {
        failWithLogs(err);
      }
      const user = page
        .locator(
          'input[name="username"], input[name="email"], input[type="email"], input[autocomplete="username"]',
        )
        .first();
      await user.fill("admin");
      await password.fill("umami");
      const submit = page
        .locator('button[type="submit"], button:has-text("Login"), button:has-text("Sign in")')
        .first();
      const loginResPromise = page.waitForResponse(
        (res) => res.request().method() === "POST" && /\/api\/auth\/login(?:\?|$)/.test(res.url()),
        { timeout: 120_000 },
      );
      await submit.click();
      let loginRes;
      try {
        loginRes = await loginResPromise;
      } catch (err) {
        const html = await page.content();
        const text = await page.locator("body").innerText().catch(() => "");
        failWithLogs(
          new Error(
            [
              "Chromium never saw POST /api/auth/login after admin/umami",
              String(err?.message || err),
              `title=${await page.title()}`,
              `bodyText=${text.slice(0, 500)}`,
              `htmlHead=${html.slice(0, 500)}`,
            ].join("\n"),
          ),
        );
      }
      const loginStatus = loginRes.status();
      const loginBody = await loginRes.text();
      if (loginStatus !== 200) {
        failWithLogs(
          new Error(
            `POST /api/auth/login returned ${loginStatus}: ${loginBody.slice(0, 800)}`,
          ),
        );
      }
      try {
        await password.waitFor({ state: "hidden", timeout: 60_000 });
      } catch (err) {
        const text = await page.locator("body").innerText().catch(() => "");
        failWithLogs(
          new Error(
            [
              "login succeeded in HTTP but Chromium stayed on the password form",
              String(err?.message || err),
              `title=${await page.title()}`,
              `bodyText=${text.slice(0, 500)}`,
            ].join("\n"),
          ),
        );
      }
      const fatal = fatalBrowserErrors(consoleErrors, pageErrors);
      assert.equal(fatal.length, 0, fatal.join("\n"));
    } finally {
      await page.close();
    }
  });
});
