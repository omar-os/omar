import { expect, test } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

// These drive agents' terminals, which Settings → Advanced → Show terminal turns on.
test.beforeEach(async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("omar.showTerminal", "on"));
});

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

test("an assistant waiting on a prompt takes one line, shows its screen on demand and opens its terminal", async ({ page }) => {
  const notice = page.getByRole("alert", { name: "The assistant is waiting on a prompt" });
  await expect(notice).toBeHidden();

  fake.setBlocked({ assistant: DIALOG });
  await expect(notice).toBeVisible();
  await expect(notice.locator(".blocked-since")).toHaveText(/^\d+s$/);
  // The screen is not shown until asked for, so the notice stays one line.
  await expect(notice.locator("pre")).toHaveCount(0);
  expect((await notice.boundingBox())!.height).toBeLessThan(44);
  await notice.getByRole("button", { name: "Show The assistant's screen" }).click();
  await expect(notice.locator("pre")).toHaveText(DIALOG);

  await notice.getByRole("button", { name: "Attach to The assistant" }).click();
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

  const summary = page.getByRole("status", { name: "Agents waiting on a prompt" });
  await expect(summary).toContainText("1 agent may need you");
  await summary.getByRole("button", { name: /may need you/ }).click();
  const row = summary.getByRole("listitem", { name: "flow_planner is waiting on a prompt" });
  await row.getByRole("button", { name: "Show flow_planner's screen" }).click();
  await expect(row.locator("pre")).toHaveText(DIALOG);
  const socket = page.waitForEvent("websocket", (ws) => ws.url().includes("/v1/agents/"));
  await row.getByRole("button", { name: "Attach to flow_planner" }).click();
  expect(decodeURIComponent((await socket).url())).toContain("/v1/agents/flow_planner/terminal");
  await expect(page.getByRole("dialog", { name: /Terminal/i })).toBeVisible();

  fake.setBlocked({});
  await expect(card).toHaveCount(0);
  await expect(summary).toBeHidden();
});

const many = (count: number) =>
  Array.from({ length: count }, (_, index) => ({ agent: `worker-${index + 1}`, prompt: DIALOG }));

test("many waiting agents share one line, and expanded they scroll instead of covering the chat", async ({ page }) => {
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  fake.setBlocked({ assistant: DIALOG, agents: many(12) });
  const summary = page.getByRole("status", { name: "Agents waiting on a prompt" });
  await expect(summary).toContainText("12 agents may need you");
  // Collapsed: one line, and no row or screen is drawn.
  expect((await summary.boundingBox())!.height).toBeLessThan(44);
  await expect(summary.getByRole("listitem")).toHaveCount(0);

  await summary.getByRole("button", { name: /may need you/ }).click();
  await expect(summary.getByRole("listitem")).toHaveCount(12);
  for (const index of [1, 2, 3]) {
    await summary.getByRole("button", { name: `Show worker-${index}'s screen` }).click();
  }
  // Capped and scrolling: the conversation keeps its room above.
  const notices = page.locator(".blocked-prompts");
  const box = (await notices.boundingBox())!;
  expect(box.height).toBeLessThanOrEqual(Math.min(0.32 * page.viewportSize()!.height, 240) + 1);
  expect(await notices.evaluate((element) => element.scrollHeight > element.clientHeight)).toBe(true);
  await expect(page.getByLabel("Describe a workflow")).toBeInViewport();
  expect((await page.locator(".messages").boundingBox())!.height).toBeGreaterThan(200);
});

test("a dismissed notice stays dismissed until that agent is blocked again", async ({ page }) => {
  fake.setBlocked({ agents: many(2) });
  const summary = page.getByRole("status", { name: "Agents waiting on a prompt" });
  await expect(summary).toContainText("2 agents may need you");
  await summary.getByRole("button", { name: /may need you/ }).click();
  await summary.getByRole("button", { name: "Dismiss worker-1" }).click();
  await expect(summary).toContainText("1 agent may need you");
  await expect(summary.getByRole("listitem")).toHaveCount(1);
  // The runtime is told, so it clears for every page and for the OMAR agent.
  await expect.poll(() => fake.dismissed).toEqual(["worker-1"]);

  // Still blocked across polls: still dismissed.
  await page.waitForTimeout(3500);
  await expect(summary.getByRole("listitem", { name: "worker-1 is waiting on a prompt" })).toHaveCount(0);

  // Dismissing the last one hides the bar.
  await summary.getByRole("button", { name: "Dismiss worker-2" }).click();
  await expect(summary).toBeHidden();

  // worker-1 answers, then blocks again: a new block, shown again.
  fake.setBlocked({ agents: [many(2)[1]] });
  await page.waitForTimeout(3500);
  fake.setBlocked({ agents: many(2) });
  await expect(summary).toContainText("1 agent may need you");
  await summary.getByRole("button", { name: /may need you/ }).click();
  await expect(summary.getByRole("listitem", { name: "worker-1 is waiting on a prompt" })).toBeVisible();

  // The assistant's is dismissed by no name.
  fake.setBlocked({ assistant: DIALOG });
  const notice = page.getByRole("alert", { name: "The assistant is waiting on a prompt" });
  await notice.getByRole("button", { name: "Dismiss The assistant" }).click();
  await expect(notice).toBeHidden();
  await expect.poll(() => fake.dismissed).toEqual(["worker-1", "worker-2", null]);
});

/** A protocol-run agent's screen: log lines far wider than the chat. */
const WIDE = [
  `› Bash cd /home/alice/project && ${"git -c credential.helper= ".repeat(12)}…`,
  `› Read /home/alice/${"a-long-directory-name-".repeat(12)}/lib.rs`,
  "? Bash asks for approval; answer it in Mission Control",
].join("\n");

for (const [label, viewport] of [["desktop", { width: 1280, height: 860 }], ["phone", { width: 390, height: 844 }]] as const) {
  test.describe(label, () => {
    test.use({ viewport, hasTouch: label === "phone", isMobile: label === "phone" });

    test("a wide screen fits the notice, and its buttons stay in reach", async ({ page }, testInfo) => {
      fake.setBlocked({ assistant: WIDE, agents: [{ agent: "worker-with-a-rather-long-name-1", prompt: WIDE }] });
      const notice = page.getByRole("alert", { name: "The assistant is waiting on a prompt" });
      const summary = page.getByRole("status", { name: "Agents waiting on a prompt" });
      await notice.getByRole("button", { name: "Show The assistant's screen" }).click();
      await page.screenshot({ path: testInfo.outputPath("notice.png") });
      await summary.getByRole("button", { name: /may need you/ }).click();
      await summary.getByRole("button", { name: /^Show worker/ }).click();

      // Nothing is wider than the notices, nor the notices than the page.
      const notices = page.locator(".blocked-prompts");
      for (const box of [notices, notice, summary, notice.locator("pre"), summary.locator("pre")]) {
        expect(await box.evaluate((element) => element.scrollWidth - element.clientWidth)).toBeLessThanOrEqual(0);
      }
      const frame = (await notices.boundingBox())!;
      expect(frame.x).toBeGreaterThanOrEqual(0);
      expect(frame.x + frame.width).toBeLessThanOrEqual(viewport.width);
      // The title is whole, and every button is inside the notice and takes a finger on a phone.
      expect(await notice.locator("strong").evaluate((element) => element.scrollWidth - element.clientWidth)).toBeLessThanOrEqual(0);
      for (const button of await notices.getByRole("button").all()) {
        const box = (await button.boundingBox())!;
        expect(box.x + box.width).toBeLessThanOrEqual(frame.x + frame.width);
        if (label === "phone") {
          expect(box.height).toBeGreaterThanOrEqual(44);
          expect(box.width).toBeGreaterThanOrEqual(44);
        }
      }
    });
  });
}
