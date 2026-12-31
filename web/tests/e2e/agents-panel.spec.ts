import { expect, test, type Locator, type Page } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

// These drive agents' terminals, which Settings → Advanced → Show terminal turns on.
test.beforeEach(async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("omar.showTerminal", "on"));
});

type FakeServe = Awaited<ReturnType<typeof startFakeServe>>;

let fake: FakeServe;

const now = () => Math.floor(Date.now() / 1000);

const AGENTS = [
  {
    name: "fix-flaky-test",
    backend: "claude",
    health: "running",
    prompt: null,
    status: "running",
    task: "Fix the flaky scheduler test and open a PR",
    project: { id: 1, name: "Bug fixes" },
    parent: null,
    started: now() - 12 * 60,
    last_output: "Running cargo test scheduler…",
  },
  {
    name: "review-docs",
    backend: "codex",
    health: "blocked_on_prompt",
    prompt: "Allow this command?",
    status: "running",
    task: "Review the docs PR",
    project: { id: 1, name: "Bug fixes" },
    parent: "fix-flaky-test",
    started: now() - 3 * 3600,
    last_output: "Allow this command? (y/n)",
  },
];

test.beforeEach(async ({ page }) => {
  fake = await startFakeServe({ stepMs: 120, port: FAKE_SERVE_PORT });
  await page.goto("/");
  await expect(page.locator(".daemon")).toHaveClass(/live/);
});

test.afterEach(async () => {
  await fake.close();
});

test("the agents button lists the chat's spawned agents and attaches to one", async ({ page }) => {
  const trigger = page.getByRole("button", { name: /^Agents/ });
  await expect(trigger).toHaveAccessibleName("Agents");
  await trigger.click();
  const panel = page.getByRole("dialog", { name: "Agents" });
  await expect(panel).toContainText("None running");
  await trigger.click();
  await expect(panel).toBeHidden();

  fake.setAgents(AGENTS);
  // Polled: the count arrives without a reload, and says one needs the operator.
  await expect(trigger).toHaveAccessibleName("Agents (2, some need you)", { timeout: 10_000 });
  await expect(trigger.locator(".agents-badge")).toHaveText("2");

  await trigger.click();
  // Opens upward into the room above the composer, never past the window's top.
  await expect(panel).toBeInViewport({ ratio: 1 });
  const fixer = panel.getByRole("listitem", { name: "fix-flaky-test" });
  await expect(fixer).toContainText("Running");
  await expect(fixer).toContainText("12m");
  await expect(fixer).toContainText("Claude Code · Bug fixes");
  await expect(fixer).toContainText("Fix the flaky scheduler test and open a PR");
  await expect(fixer).toContainText("Running cargo test scheduler…");
  const reviewer = panel.getByRole("listitem", { name: "review-docs" });
  await expect(reviewer).toContainText("Needs you");
  await expect(reviewer).toContainText("3h");
  await expect(reviewer).toContainText("via fix-flaky-test");

  const socket = page.waitForEvent("websocket", (ws) => ws.url().includes("/v1/agents/"));
  await fixer.getByRole("button", { name: "Attach to fix-flaky-test" }).click();
  expect(decodeURIComponent((await socket).url())).toContain("/v1/agents/fix-flaky-test/terminal");
  await expect(panel).toBeHidden();
  const terminal = page.getByRole("dialog", { name: /Terminal/i });
  await expect(terminal).toBeVisible();
  await expect(terminal.locator(".xterm-rows")).toContainText("fix-flaky-test $");
  await terminal.getByRole("button", { name: "Close terminal", exact: true }).click();
  await expect(terminal).toBeHidden();

  // A finished agent says so until it is retired.
  fake.setAgents([{ ...AGENTS[0], health: "idle", status: "completed" }]);
  await expect(trigger).toHaveAccessibleName("Agents (1)", { timeout: 10_000 });
  await trigger.click();
  await expect(panel.getByRole("listitem", { name: "fix-flaky-test" })).toContainText("Finished");
});

/** Every edge of `box` inside the window, and the page not scrolling sideways. */
async function fitsTheScreen(page: Page, box: Locator) {
  const { width, height } = page.viewportSize()!;
  const rect = (await box.boundingBox())!;
  expect(rect.x).toBeGreaterThanOrEqual(0);
  expect(rect.y).toBeGreaterThanOrEqual(0);
  expect(rect.x + rect.width).toBeLessThanOrEqual(width);
  expect(rect.y + rect.height).toBeLessThanOrEqual(height);
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
}

test.describe("phone", () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });

  test("the agents list and an agent's terminal fit the screen and work by touch", async ({ page }) => {
    const long = (name: string, i: number) => ({
      ...AGENTS[i],
      name,
      task: `${name}: fix a Mission Control web UI bug on mobile where the transcript scrolls sideways, then open a PR with evidence`,
      project: { id: 1, name: "Mobile chat horizontal scroll and paging fixes" },
      last_output: "▸▸ bypass permissions on (shift+tab to cycle) · esc to interrupt · ctrl+t to show todos",
    });
    fake.setAgents([long("chat-hscroll-with-a-long-name", 0), long("chat-paging-with-a-long-name", 1)]);
    const trigger = page.getByRole("button", { name: /^Agents \(2/ });
    await expect(trigger).toBeVisible({ timeout: 10_000 });
    await trigger.tap();
    const panel = page.getByRole("dialog", { name: "Agents" });
    await expect(panel).toBeVisible();
    await fitsTheScreen(page, panel);

    const row = panel.getByRole("listitem", { name: "chat-paging-with-a-long-name" });
    // The state is never pushed off the edge by a long name.
    await expect(row.locator(".agent-state")).toBeInViewport({ ratio: 1 });
    const attach = row.getByRole("button", { name: "Attach to chat-paging-with-a-long-name" });
    await expect(attach).toBeInViewport({ ratio: 1 });
    const close = panel.getByRole("button", { name: "Close agents" });
    for (const target of [attach, close]) {
      expect((await target.boundingBox())!.height).toBeGreaterThanOrEqual(44);
    }

    // A tap outside dismisses it, as the close button does.
    // An empty chat: the space under the composer is blank.
    await page.touchscreen.tap(195, 780);
    await expect(panel).toBeHidden();
    await trigger.tap();
    await close.tap();
    await expect(panel).toBeHidden();

    await trigger.tap();
    await attach.tap();
    const terminal = page.getByRole("dialog", { name: /Terminal/i });
    await expect(terminal.locator(".xterm-rows")).toContainText("chat-paging-with-a-long-name $");
    await fitsTheScreen(page, terminal);
    const closeTerminal = terminal.getByRole("button", { name: "Close terminal", exact: true });
    await expect(closeTerminal).toBeInViewport({ ratio: 1 });
    expect((await closeTerminal.boundingBox())!.height).toBeGreaterThanOrEqual(44);
    await closeTerminal.tap();
    await expect(terminal).toBeHidden();
  });
});
