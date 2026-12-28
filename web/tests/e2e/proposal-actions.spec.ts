import { expect, test, type Page } from "@playwright/test";
import { FAKE_SERVE_PORT, FAKE_SERVE_URL } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

type FakeServe = { url: string; agentToken: string; close(): Promise<void> };
let fake: FakeServe;

test.beforeEach(async () => {
  fake = (await startFakeServe({ stepMs: 120, port: FAKE_SERVE_PORT })) as FakeServe;
});
test.afterEach(async () => {
  await fake.close();
});

const actions = (page: Page) => page.getByRole("group", { name: "Deploy design" });
const discard = (page: Page) => actions(page).getByRole("button", { name: "Discard" });
const run = (page: Page) => actions(page).getByRole("button", { name: "Deploy", exact: true });
const messages = (page: Page) => page.locator(".messages");

/** On a phone each pane fills the screen; on a desktop there is no tab bar. */
async function show(page: Page, pane: "Chat" | "Workflow") {
  const nav = page.getByRole("navigation", { name: "Panes" });
  if (await nav.isVisible()) await nav.getByRole("button", { name: new RegExp(`^${pane}`) }).click();
}

async function send(page: Page, text: string) {
  await show(page, "Chat");
  await page.getByLabel("Describe a workflow").fill(text);
  await page.getByLabel("Draft workflow").click();
}

async function propose(page: Page) {
  await page.goto("/");
  await expect(page.locator(".daemon")).toHaveClass(/live/);
  await send(page, "Review the release plan");
  await expect(messages(page)).toContainText("Which agent should own");
  await send(page, "The planner");
  await expect(messages(page)).toContainText("in your queue for approval");
  await show(page, "Workflow");
  await expect(run(page)).toBeEnabled();
}

/** A follow-up the stand-in assistant leaves to the test to answer. */
async function followUp(page: Page, text = "Why three steps?") {
  await send(page, `${text} !!stalled!!`);
  await expect(messages(page).locator(".waiting")).toBeVisible();
}

/** What the assistant's tools post: `reply` or `proposals`. */
async function assistant(tool: "reply" | "proposals", body: object) {
  const response = await fetch(`${FAKE_SERVE_URL}/v1/agent/${tool}`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ token: fake.agentToken, ...body }),
  });
  expect(response.status).toBe(202);
}
const reply = (text: string, progress = false) => assistant("reply", { text, progress });

async function followUpAnswered(page: Page) {
  await followUp(page);
  await reply("One drafts, one reviews, one decides.");
  await expect(messages(page)).toContainText("one decides");
  await expect(messages(page).locator(".waiting")).toHaveCount(0);
  await show(page, "Workflow");
}

async function expectOffered(page: Page) {
  await show(page, "Workflow");
  await expect(run(page)).toBeEnabled();
  await expect(discard(page)).toBeEnabled();
}

async function expectClosed(page: Page) {
  await expect(actions(page)).toHaveCount(0);
  await expect(page.locator(".diagram-panel")).toHaveCount(0);
}

for (const [name, viewport] of [
  ["desktop", { width: 1280, height: 720 }],
  ["phone", { width: 390, height: 844 }],
] as const) {
  test.describe(name, () => {
    test.use({ viewport });

    test("a proposal can be discarded after a follow-up, and never comes back", async ({ page }) => {
      await propose(page);
      await followUpAnswered(page);
      await expectOffered(page);

      const saved = page.waitForResponse((response) => response.request().method() === "POST" && response.url().endsWith("/v1/workflow"));
      await discard(page).click();
      expect((await saved).ok()).toBe(true);
      await expectClosed(page);

      await page.reload();
      await expect(messages(page)).toContainText("one decides");
      await expectClosed(page);
      await followUp(page, "Thanks");
      await reply("Any time.");
      await expect(messages(page)).toContainText("Any time.");
      await expectClosed(page);
    });

    test("a proposal can be run after a follow-up", async ({ page }) => {
      await propose(page);
      await followUpAnswered(page);
      await expectOffered(page);
      await run(page).click();
      await page.getByRole("button", { name: "Confirm deploy" }).click();
      await expect(page.locator(".run-stats")).toContainText("running");
      // The run owns the panel while it lives.
      await expect(actions(page)).toHaveCount(0);
      await expect(page.locator(".run-stats")).toContainText("completed", { timeout: 30_000 });
    });
  });
}

test("a proposal stays runnable and discardable while the assistant replies", async ({ page }) => {
  await propose(page);
  await followUp(page);
  await expectOffered(page);
  await reply("Reading the plan…", true);
  await expect(messages(page)).toContainText("Reading the plan");
  await expectOffered(page);

  await discard(page).click();
  await expectClosed(page);
  await reply("One drafts, one reviews, one decides.");
  await expect(messages(page)).toContainText("one decides");
  await expectClosed(page);
});

test("a new proposal closes the confirmation opened on the one it replaces", async ({ page }) => {
  await propose(page);
  await followUp(page);
  await run(page).click();
  const confirm = page.getByRole("button", { name: "Confirm deploy" });
  await expect(confirm).toBeVisible();
  await assistant("proposals", { summary: "Revised.", program: "main Revised {}" });
  await expect(page.locator(".diagram-heading h2")).toHaveText("Revised");
  await expect(confirm).toHaveCount(0);
  await expectOffered(page);
});

test("a proposal outlives an interrupted follow-up", async ({ page }) => {
  await propose(page);
  await followUp(page);
  await page.keyboard.press("Escape");
  await expect(messages(page).locator(".turn-interrupted")).toBeVisible();
  await expectOffered(page);
});

test("a proposal outlives a follow-up that could not be sent", async ({ page }) => {
  await propose(page);
  await send(page, "Why three steps? !!undeliverable!!");
  await expect(page.locator(".connection-error")).toContainText("the assistant is not running");
  await expectOffered(page);
  await discard(page).click();
  await expectClosed(page);
});

test("a send that fails after the proposal is run leaves the run its controls", async ({ page }) => {
  // Slow enough that the run is still going when the send fails.
  await fake.close();
  fake = (await startFakeServe({ stepMs: 1000, port: FAKE_SERVE_PORT })) as FakeServe;
  await propose(page);
  let fail = () => {};
  const held = new Promise<void>((resolve) => { fail = resolve; });
  await page.route(/\/v1\/chat$/, async (route) => {
    if (route.request().method() !== "POST") return route.continue();
    await held;
    await route.fulfill({ status: 502, json: { error: "the assistant is not running" }, headers: { "access-control-allow-origin": "*" } });
  });
  await followUp(page);
  await run(page).click();
  await page.getByRole("button", { name: "Confirm deploy" }).click();
  const pause = page.getByRole("button", { name: "Pause", exact: true });
  await expect(pause).toBeVisible();
  fail();
  await expect(page.locator(".connection-error")).toContainText("the assistant is not running");
  await expect(pause).toBeVisible();
  await expect(actions(page)).toHaveCount(0);
});

test("a proposal survives a reload after a follow-up", async ({ page }) => {
  await propose(page);
  await followUpAnswered(page);
  await page.reload();
  await expectOffered(page);
});

test("a finished run can be run again after a follow-up", async ({ page }) => {
  await propose(page);
  await run(page).click();
  await page.getByRole("button", { name: "Confirm deploy" }).click();
  const again = actions(page).getByRole("button", { name: "Run again" });
  await expect(again).toBeEnabled({ timeout: 30_000 });
  await followUpAnswered(page);
  await expect(again).toBeEnabled();
});

test("a follow-up to a paused run offers its controls only", async ({ page }) => {
  await propose(page);
  await run(page).click();
  await page.getByRole("button", { name: "Confirm deploy" }).click();
  await page.getByRole("button", { name: "Pause", exact: true }).click();
  await expect(page.locator(".run-stats")).toContainText("paused", { timeout: 5000 });
  await followUpAnswered(page);
  await expect(page.getByRole("button", { name: "Resume" })).toBeVisible();
  await expect(actions(page)).toHaveCount(0);
});
