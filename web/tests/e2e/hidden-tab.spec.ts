import { expect, test, type Page, type Request } from "@playwright/test";
import { FAKE_SERVE_PORT, FAKE_SERVE_URL } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

/**
 * A browser gives a host 6 HTTP/1.1 connections, shared by every tab, and each
 * tab held its chat stream open for good. With six tabs, a chat switch queued
 * behind those streams for ~14 s. A hidden tab now gives its stream back and
 * reconnects when shown, and the reconnect must not disturb what is on screen.
 */

let fake: { close(): Promise<void> };

test.beforeEach(async () => {
  fake = (await startFakeServe({ stepMs: 120, port: FAKE_SERVE_PORT })) as { close(): Promise<void> };
});

test.afterEach(async () => {
  await fake.close();
});

/** Headless pages are always visible; set it as Chrome does for a background tab. */
async function setVisibility(page: Page, state: "visible" | "hidden") {
  await page.evaluate((state) => {
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => state });
    Object.defineProperty(document, "hidden", { configurable: true, get: () => state === "hidden" });
    document.dispatchEvent(new Event("visibilitychange"));
  }, state);
}

test("a hidden tab closes its chat stream, and showing it keeps the transcript and edits", async ({ page }) => {
  const open = new Set<Request>();
  page.on("request", (request) => {
    if (new URL(request.url()).pathname.endsWith("/v1/chat/events")) open.add(request);
  });
  const closed = (request: Request) => open.delete(request);
  page.on("requestfailed", closed);
  page.on("requestfinished", closed);

  await page.goto("/");
  await expect(page.locator(".daemon")).toContainText(FAKE_SERVE_URL);
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeVisible();
  // The proposal's last message lands after the deploy gate; count once it has.
  await expect(page.locator(".messages")).toContainText("It is in your queue for approval.");
  const messages = await page.locator(".messages article.message").count();

  // An unsaved edit to the proposal: a full restore would replace it with
  // the proposed program.
  await page.getByRole("button", { name: "Show the source pane" }).click();
  const editor = page.getByLabel("OMAR program");
  await editor.locator(".cm-line", { hasText: "Find risks and omissions" }).click();
  await editor.press("End");
  await editor.pressSequentially(" Note any gaps.");
  await expect(editor).toContainText("Note any gaps.");
  expect(open.size).toBe(1);

  await setVisibility(page, "hidden");
  await expect.poll(() => open.size).toBe(0);

  const reconnected = page.waitForRequest((request) => new URL(request.url()).pathname.endsWith("/v1/chat/events"));
  await setVisibility(page, "visible");
  await reconnected;
  await expect.poll(() => open.size).toBe(1);
  // Let the replay arrive and apply before checking nothing changed.
  await page.waitForTimeout(500);

  await expect(page.locator(".messages article.message")).toHaveCount(messages);
  await expect(editor).toContainText("Note any gaps.");
  await expect(page.getByRole("group", { name: "Deploy design" })).toBeVisible();
  await expect(page.locator("section.workspace")).toHaveAttribute("aria-busy", "false");
});
