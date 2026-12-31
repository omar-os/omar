import { expect, test, type Page } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

type FakeServe = { close(): Promise<void> };
let fake: FakeServe;

test.beforeEach(async () => {
  fake = (await startFakeServe({ port: FAKE_SERVE_PORT })) as FakeServe;
});
test.afterEach(async () => {
  await fake.close();
});

/** Fast enough that only a cache can explain it; the list request takes 2 s. */
const INSTANT = { timeout: 700 };
const DELAY = 2000;

const workflow = (id: string, title: string, updated: number) => ({
  id, title, created_at: 1, updated_at: updated, message_count: 3, ea_id: null,
  workflow_name: null, busy: false, awaiting_input: false, run: null,
});

/** Workflows the fake runtime lists beside its own chat, and how slowly. These
    exist only in the list, so activating one answers 404, like a deleted one. */
async function serveList(page: Page) {
  const server = { delay: 0, extra: [workflow("wf-alpha", "Alpha report", 3), workflow("wf-beta", "Beta digest", 2), workflow("wf-gamma", "Gamma sync", 1)] };
  await page.route("**/v1/chats", async (route) => {
    if (route.request().method() !== "GET") return route.fallback();
    const extra = server.extra;
    await new Promise((resolve) => setTimeout(resolve, server.delay));
    try {
      const listing = await (await route.fetch()).json();
      await route.fulfill({ json: { ...listing, conversations: [...listing.conversations, ...extra] } });
    } catch { /* The page went away while the response was held back. */ }
  });
  return server;
}

/** The fewest rows the list showed since this was called. */
async function watchRows(page: Page) {
  await page.evaluate(() => {
    const state = window as unknown as { fewestRows: number };
    state.fewestRows = Infinity;
    const sample = () => {
      const list = document.querySelector('#chat-history ul[aria-label="Saved chats"]');
      if (list) state.fewestRows = Math.min(state.fewestRows, list.querySelectorAll("li").length);
      requestAnimationFrame(sample);
    };
    sample();
  });
  return () => page.evaluate(() => (window as unknown as { fewestRows: number }).fewestRows);
}

const rows = (page: Page) => page.locator("#chat-history").getByRole("list", { name: "Saved chats" });
const title = (page: Page, name: string) => rows(page).locator(".workflow-title").getByText(name, { exact: true });

for (const device of [
  { name: "phone", viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true },
  { name: "desktop", viewport: { width: 1440, height: 900 } },
]) {
  test.describe(device.name, () => {
    test.use({ viewport: device.viewport, hasTouch: device.hasTouch ?? false, isMobile: device.isMobile ?? false });
    const phone = device.name === "phone";
    const openList = async (page: Page) => {
      if (phone) await page.getByRole("button", { name: "Open chat history" }).click();
    };

    test("a reload shows the cached workflow list before the slow list request answers", async ({ page }) => {
      const server = await serveList(page);
      await page.goto("/");
      await openList(page);
      await expect(title(page, "Gamma sync")).toBeVisible();

      server.delay = DELAY;
      await page.reload();
      await openList(page);
      for (const name of ["Alpha report", "Beta digest", "Gamma sync"]) await expect(title(page, name)).toBeVisible(INSTANT);
      await expect(page.getByRole("button", { name: "New workflow", exact: true })).toBeEnabled();
    });

    test("clicking a workflow deleted since it was cached says so and drops it", async ({ page }) => {
      const server = await serveList(page);
      await page.goto("/");
      await openList(page);
      await expect(title(page, "Gamma sync")).toBeVisible();

      server.extra = server.extra.filter((chat) => chat.id !== "wf-gamma");
      server.delay = DELAY;
      await page.reload();
      await openList(page);
      await title(page, "Gamma sync").click(INSTANT);
      await expect(page.getByRole("alert")).toHaveText("That workflow no longer exists.");
      await expect(title(page, "Gamma sync")).toHaveCount(0);
      await expect(title(page, "Alpha report")).toBeVisible();
      await expect(page.getByLabel("Describe a workflow")).toBeAttached();
    });
  });
}

test.describe("phone drawer", () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });

  test("reopening shows the cached list at once, then applies the server's changes in place", async ({ page }) => {
    const server = await serveList(page);
    await page.goto("/");
    const toggle = page.getByRole("button", { name: "Open chat history" });
    await toggle.tap();
    await expect(title(page, "Gamma sync")).toBeVisible();
    await page.keyboard.press("Escape");
    await expect(page.getByRole("dialog", { name: "Chat history" })).toBeHidden();

    // Since: Beta renamed, Gamma deleted, Delta added, and the list is slow.
    server.extra = [workflow("wf-delta", "Delta plan", 4), workflow("wf-alpha", "Alpha report", 3), workflow("wf-beta", "Beta digest v2", 2)];
    server.delay = DELAY;
    const fewestRows = await watchRows(page);
    await toggle.tap();
    for (const name of ["Alpha report", "Beta digest", "Gamma sync"]) await expect(title(page, name)).toBeVisible(INSTANT);
    await expect(page.getByRole("status").filter({ hasText: "Updating…" })).toBeVisible();
    await expect(page.getByRole("button", { name: "New workflow", exact: true })).toBeEnabled();

    await expect(title(page, "Delta plan")).toBeVisible({ timeout: DELAY * 3 });
    await expect(title(page, "Beta digest v2")).toBeVisible();
    await expect(title(page, "Gamma sync")).toHaveCount(0);
    await expect(page.getByRole("status").filter({ hasText: "Updating…" })).toHaveCount(0);
    expect(await fewestRows()).toBeGreaterThan(0);
  });
});
