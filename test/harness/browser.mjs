import { chromium } from "playwright";

/**
 * Headless Chromium for e2e gates. Callers must close the returned browser.
 */
export async function launchHeadlessBrowser() {
  return chromium.launch({
    headless: true,
    args: ["--disable-dev-shm-usage"],
  });
}

export async function openPage(browser) {
  const page = await browser.newPage();
  const consoleErrors = [];
  const pageErrors = [];
  page.on("console", (msg) => {
    if (msg.type() === "error") consoleErrors.push(msg.text());
  });
  page.on("pageerror", (err) => {
    pageErrors.push(err && err.stack ? err.stack : String(err));
  });
  return { page, consoleErrors, pageErrors };
}

export function fatalBrowserErrors(consoleErrors, pageErrors) {
  const all = [...pageErrors, ...consoleErrors];
  return all.filter((text) =>
    /#412|Connection closed|reading 'push'|Application error|data-dgst/i.test(
      String(text),
    ),
  );
}
