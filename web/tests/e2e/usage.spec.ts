import { expect, test, type Page } from "@playwright/test";
import { FAKE_SERVE_PORT, FAKE_SERVE_URL } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

type FakeServe = Awaited<ReturnType<typeof startFakeServe>>;
let fake: FakeServe;

/** Where screenshots go when asked for (`SHOTS_DIR=… npx playwright test`). */
const SHOTS = process.env.SHOTS_DIR;

const WORKER = "fix-flaky-test";
const AGENT = {
  name: WORKER,
  backend: "claude",
  health: "running",
  prompt: null,
  status: "running",
  task: "Fix the flaky scheduler test",
  project: null,
  parent: null,
  started: Math.floor(Date.now() / 1000) - 600,
  last_output: "Running cargo test…",
};

type Used = { input_tokens: number; cost_usd: number; estimated_usd: number };
const used = (input_tokens: number, cost_usd: number, estimated_usd = 0): Used => ({ input_tokens, cost_usd, estimated_usd });
const totals = (part: Used) => ({ turns: 1, output_tokens: 0, cache_read_tokens: 0, cache_write_tokens: 0, unpriced_turns: 0, ...part });

/** The chat's usage: its assistant, `workers` by name, and one run. */
async function setUsage(workers: Record<string, Used>) {
  const { active_id } = await (await fetch(`${FAKE_SERVE_URL}/v1/chats`)).json();
  const [main, run] = [used(1_000_000, 2), used(500_000, 1)];
  const sum = [main, run, ...Object.values(workers)].reduce((a, b) =>
    used(a.input_tokens + b.input_tokens, a.cost_usd + b.cost_usd, a.estimated_usd + b.estimated_usd));
  const agent = (name: string, part: Used) => ({ ea_id: 0, agent: name, team: null, main: name === "ea", ...totals(part) });
  fake.setUsage({
    since: 0,
    total: totals(sum),
    groups: {
      conversation: [{ ea_id: 0, conversation_id: active_id, title: "Chat", ...totals(sum) }],
      agent: [agent("ea", main), ...Object.entries(workers).map(([name, part]) => agent(name, part))],
      run: [{ run_id: "0123456789", team: "ReviewFlow", ea_id: 0, ...totals(run) }],
    },
    prices: { as_of: "2026-11-03", note: "" },
  });
}

const line = (page: Page) => page.getByRole("button", { name: /^Usage in this chat/ });
const breakdown = (page: Page) => page.getByRole("dialog", { name: "Usage by agent" });

async function shot(page: Page, name: string) {
  if (SHOTS) await page.screenshot({ path: `${SHOTS}/${name}.png` });
}

for (const phone of [false, true]) {
  test.describe(phone ? "phone" : "desktop", () => {
    test.use(phone ? { viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true } : { viewport: { width: 1280, height: 860 } });

    test.beforeEach(async ({ page }) => {
      fake = await startFakeServe({ port: FAKE_SERVE_PORT });
      fake.setAgents([AGENT]);
      await setUsage({ [WORKER]: used(400_000, 0.5, 0.5) });
      await page.goto("/");
      await expect(line(page)).toHaveText("1.9M tokens · ~$3.50", { timeout: 10_000 });
    });

    test.afterEach(async () => {
      await fake.close();
    });

    test("a worker's window shows its own usage across its turns", async ({ page }) => {
      // The log's latest turn is not the total.
      fake.pushAgentEvent(WORKER, { kind: "usage", model: "claude-opus-5-5", input_tokens: 10, output_tokens: 1 });
      await page.getByRole("button", { name: /^Agents/ }).click();
      await page.getByRole("button", { name: `Attach to ${WORKER}` }).click();
      const chat = page.getByRole("dialog", { name: `Chat with ${WORKER}` });
      await expect(chat.locator(".agent-usage")).toHaveText("claude-opus-5-5 · 400k tokens · ~$0.500");
      // It grows while the window is open, as the chat's does.
      await setUsage({ [WORKER]: used(600_000, 0.75, 0.75) });
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
      await expect(chat.locator(".agent-usage")).toHaveText("claude-opus-5-5 · 600k tokens · ~$0.750");
      await shot(page, `agent-window-${phone ? "phone" : "desktop"}`);
    });

    test("with Show terminal on, a worker's window shows the same usage", async ({ page }) => {
      await page.evaluate(() => localStorage.setItem("omar.showTerminal", "on"));
      await page.reload();
      await expect(line(page)).toBeVisible();
      await page.getByRole("button", { name: /^Agents/ }).click();
      await page.getByRole("button", { name: `Attach to ${WORKER}` }).click();
      const terminal = page.getByRole("dialog", { name: `Terminal for ${WORKER}` });
      const usage = terminal.getByText(/tokens · /);
      await expect(usage).toHaveText("400k tokens · ~$0.500");
      await expect(usage).toHaveAttribute("title", /^1 turns: 400k in/);
      await setUsage({ [WORKER]: used(600_000, 0.75, 0.75) });
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
      await expect(usage).toHaveText("600k tokens · ~$0.750");
      await expect(terminal.getByText(/attached$/)).toBeVisible();
      await expect(usage).toBeInViewport({ ratio: 1 });
      await expect(terminal.getByRole("button", { name: "Close terminal" })).toBeInViewport({ ratio: 1 });
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(page.viewportSize()!.width);
      await shot(page, `terminal-window-${phone ? "phone" : "desktop"}`);
    });

    test("the breakdown lists every agent and run, and scrolls when there are many", async ({ page }) => {
      const many = Object.fromEntries(Array.from({ length: 40 }, (_, n) => [`worker-with-quite-a-long-name-${n}`, used(10_000, 0.01)]));
      await setUsage(many);
      await page.evaluate(() => document.dispatchEvent(new Event("visibilitychange")));
      await expect(line(page)).toHaveText("1.9M tokens · $3.40");
      await line(page).click();
      const rows = breakdown(page).getByRole("listitem");
      await expect(rows).toHaveCount(42);
      const box = (await breakdown(page).boundingBox())!;
      const { width, height } = page.viewportSize()!;
      expect(box.x).toBeGreaterThanOrEqual(0);
      expect(box.x + box.width).toBeLessThanOrEqual(width);
      expect(box.y + box.height).toBeLessThanOrEqual(height);
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
      await rows.last().scrollIntoViewIfNeeded();
      await expect(rows.last()).toBeInViewport();
      await expect(breakdown(page).locator(".usage-sum")).toBeInViewport();
      await shot(page, `many-${phone ? "phone" : "desktop"}`);
    });

    if (phone) {
      test("a tap opens the breakdown, and a tap elsewhere closes it", async ({ page }) => {
        const box = (await line(page).boundingBox())!;
        expect(box.height).toBeGreaterThanOrEqual(44);
        await line(page).tap();
        await expect(breakdown(page).getByRole("listitem")).toHaveCount(3);
        await shot(page, "breakdown-phone");
        await breakdown(page).getByText("Main agent").tap();
        await expect(breakdown(page)).toBeVisible();
        await page.touchscreen.tap(20, 700);
        await expect(breakdown(page)).toHaveCount(0);
        await line(page).tap();
        await expect(breakdown(page)).toBeVisible();
        await line(page).tap();
        await expect(breakdown(page)).toHaveCount(0);
      });
      return;
    }

    test("hovering opens the breakdown: the assistant, each worker, each run, and the line as their total", async ({ page }) => {
      await line(page).hover();
      const rows = breakdown(page).getByRole("listitem");
      await expect(rows).toHaveText([
        "Main agent1M tokens · $2.00",
        `${WORKER}400k tokens · ~$0.500`,
        "Workflow ReviewFlow · 01234567500k tokens · $1.00",
      ]);
      await expect(breakdown(page).locator(".usage-sum")).toHaveText("Total1.9M tokens · ~$3.50");
      // What the line's tooltip said.
      await expect(breakdown(page)).toContainText("1.9M in (0 cache read, 0 cache write), 0 out");
      await expect(breakdown(page)).toContainText("~ includes $0.500 estimated from the price table as of 2026-11-03");
      await shot(page, "breakdown-desktop");
      // The pointer can go into it, and closes it on leaving.
      await rows.nth(1).hover();
      await expect(breakdown(page)).toBeVisible();
      await page.mouse.move(640, 700);
      await expect(breakdown(page)).toHaveCount(0);
      // Escape closes it under the pointer; a click keeps it open without.
      await line(page).hover();
      await page.keyboard.press("Escape");
      await expect(breakdown(page)).toHaveCount(0);
      await line(page).click();
      await page.mouse.move(640, 700);
      await expect(breakdown(page)).toBeVisible();
      await page.mouse.click(640, 700);
      await expect(breakdown(page)).toHaveCount(0);
    });

    test("keyboard focus opens the breakdown, Escape closes it, and leaving it closes it", async ({ page }) => {
      const focusLine = async () => {
        await page.locator(".history-button, .conversation-header button").first().focus();
        for (let n = 0; n < 10 && !(await line(page).evaluate((button) => button === document.activeElement)); n += 1) await page.keyboard.press(n ? "Tab" : "Shift+Tab");
      };
      await focusLine();
      await expect(breakdown(page)).toBeVisible();
      await page.keyboard.press("Tab");
      await expect(breakdown(page).getByRole("list")).toBeFocused();
      await page.keyboard.press("Escape");
      await expect(breakdown(page)).toHaveCount(0);
      await expect(line(page)).toBeFocused();
      await page.keyboard.press("Enter");
      await expect(breakdown(page)).toBeVisible();
      await page.keyboard.press("Tab");
      await page.keyboard.press("Tab");
      await expect(breakdown(page)).toHaveCount(0);
    });
  });
}

test("a view-only visitor is shown no usage, and none is asked for", async ({ page }) => {
  fake = await startFakeServe({ port: 0, viewPort: FAKE_SERVE_PORT });
  try {
    const asked: string[] = [];
    page.on("request", (request) => { if (request.url().includes("/v1/usage")) asked.push(request.url()); });
    await page.goto("/");
    await expect(page.getByRole("status").filter({ hasText: "View only" })).toBeVisible();
    await page.waitForTimeout(2_000);
    await expect(line(page)).toHaveCount(0);
    expect(asked).toEqual([]);
  } finally {
    await fake.close();
  }
});
