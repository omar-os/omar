import { expect, test } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { SIGN_IN_LINK, startFakeServe } from "../fake-serve.mjs";

let fake: { close(): Promise<void> };

test.beforeEach(async () => {
  fake = (await startFakeServe({ stepMs: 120, port: FAKE_SERVE_PORT })) as typeof fake;
});

test.afterEach(async () => {
  await fake.close();
});

async function openAssistantTerminal(page: import("@playwright/test").Page) {
  await page.goto("/");
  await expect(page.locator(".daemon")).toHaveClass(/live/);
  await page.getByRole("button", { name: "Inspect terminal" }).click();
  const terminal = page.getByRole("dialog", { name: "Terminal for the assistant" });
  await expect(terminal).toContainText(/\d+×\d+ · attached/);
  await terminal.locator(".terminal-screen").click();
  return terminal;
}

test("an agent's OSC 52 copy lands on the operator's clipboard", async ({ page, context }) => {
  await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  const terminal = await openAssistantTerminal(page);

  // The fake answers "c" with the OSC 52 write Claude Code's /login sends.
  await page.keyboard.type("c");
  await expect(terminal.getByRole("status")).toHaveText("Copied to your clipboard.");
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(SIGN_IN_LINK);
});

test("a copy the browser blocks is offered to copy by hand", async ({ page }) => {
  // Plain http to a remote host: no clipboard API, and the fallback refused.
  await page.addInitScript(() => {
    Object.defineProperty(navigator, "clipboard", { value: undefined });
    document.execCommand = () => false;
  });
  const terminal = await openAssistantTerminal(page);

  await page.keyboard.type("c");
  const status = terminal.getByRole("status");
  await expect(status).toContainText("The browser blocked the copy.");
  await expect(status.getByRole("textbox", { name: "Copied text" })).toHaveValue(SIGN_IN_LINK);
  await expect(status.getByRole("button", { name: "Copy" })).toBeVisible();
});
