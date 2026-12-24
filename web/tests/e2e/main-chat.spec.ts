import { expect, test, type Page } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

type FakeServe = { close(): Promise<void> };
let fake: FakeServe;

test.beforeEach(async () => {
  fake = (await startFakeServe({ port: FAKE_SERVE_PORT, mainChat: true })) as FakeServe;
});
test.afterEach(async () => {
  await fake.close();
});

const workflow = (id: string, title: string, updated: number) => ({
  id, title, main: false, created_at: 1, updated_at: updated, message_count: 3, ea_id: null,
  workflow_name: null, busy: false, awaiting_input: false, run: null,
});

/** Workflows the fake lists beside its own chats, newer than the main chat, and how slowly. */
async function serveList(page: Page) {
  const server = { delay: 0 };
  const extra = [workflow("wf-alpha", "Alpha report", Date.now() + 3e6), workflow("wf-beta", "Beta digest", Date.now() + 2e6)];
  await page.route("**/v1/chats", async (route) => {
    if (route.request().method() !== "GET") return route.fallback();
    await new Promise((resolve) => setTimeout(resolve, server.delay));
    try {
      const listing = await (await route.fetch()).json();
      await route.fulfill({ json: { ...listing, conversations: [...extra, ...listing.conversations] } });
    } catch { /* The page went away while the response was held back. */ }
  });
  return server;
}

const sidebar = (page: Page) => page.locator("#chat-history");
const mainRow = (page: Page) => sidebar(page).getByRole("navigation", { name: "Main chat" }).getByRole("button");

/** Brand logo, then the "Workflows" heading, then the main chat's row, above New workflow, search and list. */
async function expectMainOnTop(page: Page, list = "Saved chats") {
  await expect(mainRow(page)).toBeVisible();
  const main = (await mainRow(page).boundingBox())!;
  const heading = sidebar(page).getByRole("heading");
  await expect(heading).toHaveText("Workflows");
  const head = (await heading.boundingBox())!;
  expect(head.y).toBeGreaterThan((await sidebar(page).locator(".brand-lockup").boundingBox())!.y);
  expect(head.y + head.height).toBeLessThanOrEqual(main.y + 1);
  // One gap each, not two stacked margins: heading → row, row → New workflow or search.
  expect(main.y - (head.y + head.height)).toBeLessThanOrEqual(16);
  const firstAction = (await sidebar(page).locator(".history-actions > *").first().boundingBox())!;
  expect(firstAction.y - (main.y + main.height)).toBeLessThanOrEqual(17);
  for (const below of [sidebar(page).getByLabel("Search workflows"), sidebar(page).getByRole("list", { name: list })]) {
    expect((await below.boundingBox())!.y).toBeGreaterThan(main.y + main.height - 1);
  }
  // No icon in the row: the title starts at the row's padding.
  await expect(mainRow(page).locator("img, svg")).toHaveCount(0);
  const title = (await mainRow(page).locator("strong").boundingBox())!;
  expect(title.x - main.x).toBeLessThanOrEqual(13);
}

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

    test("opens on the main chat, pinned above every workflow, with no archive, delete or rename", async ({ page }) => {
      const server = await serveList(page);
      await page.goto("/");
      await expect(page.locator(".conversation-crumb")).toHaveText("OMAR");
      await expect(page.getByText("Ask OMAR what your workflows are doing")).toBeVisible();
      // The runtime's selection follows, so other windows open it too.
      const listing = await (await page.request.get(`http://127.0.0.1:${FAKE_SERVE_PORT}/v1/chats`)).json();
      expect(listing.active_id).toBe(listing.conversations.find((chat: { main: boolean }) => chat.main).id);
      await openList(page);
      await expectMainOnTop(page);
      await expect(mainRow(page)).toHaveAttribute("aria-current", "true");
      // Touch target.
      expect((await mainRow(page).boundingBox())!.height).toBeGreaterThanOrEqual(44);
      // Newer workflows list below it; it is not one of their rows.
      await expect(sidebar(page).getByRole("list", { name: "Saved chats" }).locator(".workflow-title").first()).toHaveText("Alpha report");
      await expect(sidebar(page).locator(".workflow-title", { hasText: "OMAR" })).toHaveCount(0);
      await expect(sidebar(page).getByRole("navigation", { name: "Main chat" }).getByRole("button")).toHaveCount(1);
      await expect(sidebar(page).getByRole("navigation", { name: "Main chat" }).locator(".workflow-archive, .workflow-delete")).toHaveCount(0);

      // Search filters the workflows only.
      await sidebar(page).getByLabel("Search workflows").fill("beta");
      await expect(sidebar(page).getByRole("list", { name: "Saved chats" }).locator(".workflow-title")).toHaveText(["Beta digest"]);
      await expectMainOnTop(page);
      await sidebar(page).getByLabel("Search workflows").fill("");

      // The archive never lists it.
      await sidebar(page).getByRole("button", { name: "Archive", exact: true }).click();
      await expectMainOnTop(page, "Archive");
      await expect(sidebar(page).getByRole("list", { name: "Archive" })).not.toContainText("OMAR");
      await sidebar(page).getByRole("button", { name: "Back to workflows" }).click();

      // Drawn from the cached list while a slow one loads.
      server.delay = 2000;
      await page.reload();
      await openList(page);
      await expect(mainRow(page)).toBeVisible({ timeout: 700 });
      await expectMainOnTop(page);
    });

    test("a runtime whose selected chat has work in it opens that chat, not the main chat", async ({ page }) => {
      await fake.close();
      fake = (await startFakeServe({ port: FAKE_SERVE_PORT, mainChat: true, chatMessages: [{ role: "operator", text: "Summarise the release notes" }] })) as FakeServe;
      await page.goto("/");
      await expect(page.locator(".message.operator")).toContainText("Summarise the release notes");
      await expect(page.locator(".conversation-crumb")).not.toHaveText("OMAR");
      await openList(page);
      await expect(mainRow(page)).not.toHaveAttribute("aria-current", "true");
      await expectMainOnTop(page);
    });

    test("a workflow the main chat starts opens from its link and joins the list", async ({ page }) => {
      await page.goto("/");
      await expect(page.locator(".conversation-crumb")).toHaveText("OMAR");
      await page.getByLabel("Describe a workflow").fill("Start a weekly digest of new issues");
      await page.getByRole("button", { name: "Draft workflow" }).click();
      const link = page.locator(".messages a.chat-link");
      await expect(link).toHaveText("Start a weekly digest of new issues");
      await openList(page);
      await expect(sidebar(page).getByRole("list", { name: "Saved chats" }).locator(".workflow-title", { hasText: "Start a weekly digest" })).toBeVisible();
      await expectMainOnTop(page);
      if (phone) await page.keyboard.press("Escape");

      await link.click();
      await expect(page.locator(".conversation-crumb")).toHaveText("Start a weekly digest of new issues");
      await expect(page.locator(".message.operator")).toContainText("Start a weekly digest of new issues");
      // In place, not a reload.
      expect(new URL(page.url()).search).toBe("");
      await openList(page);
      await expect(sidebar(page).locator('.workflow-select[aria-current="true"]')).toContainText("Start a weekly digest");
      await expect(mainRow(page)).not.toHaveAttribute("aria-current", "true");
    });
  });
}
