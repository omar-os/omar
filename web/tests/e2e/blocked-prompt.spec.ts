import { expect, test } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

type FakeServe = Awaited<ReturnType<typeof startFakeServe>>;

/** A dialog OMAR has no startup gate for, as Claude Code draws it. */
const DIALOG = [
  "Allow external CLAUDE.md file imports?",
  "",
  "❯ 1. Yes, allow external imports",
  "  2. No, disable external imports",
  "",
  "Enter to confirm · Esc to exit",
].join("\n");

let fake: FakeServe;

test.beforeEach(async ({ page }) => {
  fake = await startFakeServe({ stepMs: 120, port: FAKE_SERVE_PORT });
  await page.goto("/");
  await expect(page.locator(".daemon")).toHaveClass(/live/);
});

test.afterEach(async () => {
  await fake.close();
});

test("an assistant waiting on a prompt says what it asks and opens its terminal to answer", async ({ page }) => {
  const notice = page.getByRole("alert", { name: "The assistant is waiting on a prompt" });
  await expect(notice).toBeHidden();

  fake.setBlocked({ assistant: DIALOG });
  await expect(notice).toBeVisible();
  await expect(notice.locator("pre")).toHaveText(DIALOG);

  await notice.getByRole("button", { name: "Attach to answer" }).click();
  const terminal = page.getByRole("dialog", { name: /Terminal/i });
  await expect(terminal).toBeVisible();
  await terminal.getByRole("button", { name: "Close terminal", exact: true }).click();

  // Answered: the runtime stops listing it, and the notice goes.
  fake.setBlocked({});
  await expect(notice).toBeHidden();
});

test("an agent waiting on a prompt is marked on its card and answered from the notice", async ({ page }) => {
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();
  await page.getByRole("button", { name: "Deploy", exact: true }).click();
  await page.getByRole("button", { name: "Confirm deploy" }).click();
  await expect(page.locator(".omar-reaction")).toHaveCount(3);
  await expect(page.locator(".omar-reaction.blocked-on-prompt")).toHaveCount(0);

  // Serve names the agent as its tmux session does: dots flattened.
  fake.setBlocked({ agents: [{ agent: "flow_planner", prompt: DIALOG }] });
  // The planner runs two of the three reactions: both wait on its terminal.
  const card = page.locator(".omar-reaction.blocked-on-prompt");
  await expect(card).toHaveCount(2);
  await expect(card.locator(".omar-prompt-badge")).toHaveText(["Needs answer", "Needs answer"]);
  await expect(card.first().locator("title")).toContainText("Allow external CLAUDE.md file imports?");

  const notice = page.getByRole("alert", { name: "flow_planner is waiting on a prompt" });
  await expect(notice.locator("pre")).toHaveText(DIALOG);
  const socket = page.waitForEvent("websocket", (ws) => ws.url().includes("/v1/agents/"));
  await notice.getByRole("button", { name: "Attach to answer" }).click();
  expect(decodeURIComponent((await socket).url())).toContain("/v1/agents/flow_planner/terminal");
  await expect(page.getByRole("dialog", { name: /Terminal/i })).toBeVisible();

  fake.setBlocked({});
  await expect(card).toHaveCount(0);
  await expect(notice).toBeHidden();
});
