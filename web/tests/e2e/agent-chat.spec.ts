import { expect, test, type Locator, type Page } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe, STALLED_MARKER } from "../fake-serve.mjs";

type FakeServe = Awaited<ReturnType<typeof startFakeServe>>;
let fake: FakeServe;

const WORKER = "fix-flaky-test";
/** Where screenshots go when asked for (`SHOTS_DIR=… npx playwright test`). */
const SHOTS = process.env.SHOTS_DIR;

const AGENT = {
  name: WORKER,
  backend: "claude",
  health: "running",
  prompt: null,
  status: "running",
  task: "Fix the flaky scheduler test",
  project: { id: 1, name: "Bug fixes" },
  parent: null,
  started: Math.floor(Date.now() / 1000) - 600,
  last_output: "Running cargo test…",
};

const DIFF = [
  "--- a/src/scheduler.rs",
  "+++ b/src/scheduler.rs",
  "@@ -40,3 +40,4 @@ fn tick() {",
  "-    let deadline = now();",
  "+    // Logical time, so the test does not race the wall clock.",
  "+    let deadline = clock.now();",
  "     schedule(deadline);",
].join("\n");

/** A worker's log: older steps past the first page, then a turn with every kind. */
function seedWorker() {
  for (let n = 1; n <= 120; n += 1) {
    fake.pushAgentEvent(WORKER, { kind: "tool_call", id: `old${n}`, name: "Bash", input: { command: `echo step ${n}` } });
  }
  fake.pushAgentEvent(WORKER, { kind: "user", id: "u1", text: "Fix the flaky scheduler test", origin: "operator" });
  fake.pushAgentEvent(WORKER, { kind: "status", state: "busy" });
  fake.pushAgentEvent(WORKER, { kind: "thinking", id: "t1", text: "The test reads the wall clock.", delta: false });
  fake.pushAgentEvent(WORKER, { kind: "message", id: "m1", text: "Fixing the **flaky** test now.", delta: false });
  fake.pushAgentEvent(WORKER, { kind: "tool_call", id: "c1", name: "Bash", input: { command: "cargo test scheduler", description: "Run the test" } });
  fake.pushAgentEvent(WORKER, { kind: "tool_output", id: "c1", text: "running 1 test\n" });
  fake.pushAgentEvent(WORKER, { kind: "tool_result", id: "c1", output: "test tick ... FAILED", exit_code: 101, error: true, truncated: true });
  fake.pushAgentEvent(WORKER, { kind: "tool_call", id: "c2", name: "Edit", input: { file_path: "/home/alice/project/src/scheduler.rs", old_string: "now()", new_string: "clock.now()" } });
  fake.pushAgentEvent(WORKER, { kind: "file_change", id: "c2", path: "src/scheduler.rs", diff: DIFF, truncated: false });
  fake.pushAgentEvent(WORKER, { kind: "tool_result", id: "c2", output: "ok", error: false, truncated: false });
  fake.pushAgentEvent(WORKER, { kind: "usage", model: "claude-opus-5-5", input_tokens: 23_400, output_tokens: 1_250, cost_usd: 0.0832 });
}

async function noHorizontalOverflow(page: Page, scope?: Locator) {
  const width = page.viewportSize()!.width;
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBeLessThanOrEqual(width);
  if (scope) {
    const [scroll, client] = await scope.evaluate((element) => [element.scrollWidth, element.clientWidth]);
    expect(scroll).toBeLessThanOrEqual(client);
  }
}

/** Every visible control in `scope` takes a finger: 44px or more each way. */
async function fingerSized(scope: Locator) {
  for (const control of await scope.locator("button, summary, textarea").all()) {
    if (!(await control.isVisible())) continue;
    const box = (await control.boundingBox())!;
    expect(box.height, await control.evaluate((element) => element.outerHTML.slice(0, 80))).toBeGreaterThanOrEqual(44);
    expect(box.width).toBeGreaterThanOrEqual(44);
  }
}

async function shot(page: Page, name: string) {
  if (SHOTS) await page.screenshot({ path: `${SHOTS}/${name}.png` });
}

async function openWorker(page: Page) {
  const trigger = page.getByRole("button", { name: /^Agents/ });
  await expect(trigger).toHaveAccessibleName(/Agents \(1/, { timeout: 10_000 });
  await trigger.click();
  await page.getByRole("button", { name: `Attach to ${WORKER}` }).click();
  const chat = page.getByRole("dialog", { name: `Chat with ${WORKER}` });
  await expect(chat).toBeVisible();
  return chat;
}

const controls = (agent: string, action: string) => fake.agentControls.filter((control) => control.agent === agent && control.action === action);

for (const [width, height, label] of [[1280, 860, "desktop"], [390, 844, "phone"]] as const) {
  const phone = label === "phone";
  test.describe(label, () => {
    test.use(phone ? { viewport: { width, height }, hasTouch: true, isMobile: true } : { viewport: { width, height } });

    test.beforeEach(async ({ page }) => {
      fake = await startFakeServe({ stepMs: 120, port: FAKE_SERVE_PORT });
      fake.setAgents([AGENT]);
      await page.goto("/");
      await expect(page.locator(".daemon")).toHaveClass(/live/);
    });

    test.afterEach(async () => {
      await fake.close();
    });

    test("an agent opens as a chat: messages, tool cards, diffs, thinking, status and older history", async ({ page }) => {
      seedWorker();
      const chat = await openWorker(page);
      if (phone) {
        // Full screen on a phone.
        const box = (await chat.boundingBox())!;
        expect(box.width).toBe(width);
        expect(box.height).toBe(height);
      }
      await expect(chat.locator(".agent-message")).toContainText("Fixing the flaky test now.");
      await expect(chat.locator(".agent-message strong")).toHaveText("flaky");
      await expect(chat.getByRole("status").first()).toContainText("Working");
      await expect(chat.locator(".agent-usage")).toHaveText("claude-opus-5-5 · 23k in · 1.3k out · $0.083");

      // Thinking is folded away until opened.
      const thinking = chat.locator(".agent-thinking");
      await expect(thinking.getByText("The test reads the wall clock.")).toBeHidden();
      await thinking.locator("summary").click();
      await expect(thinking.getByText("The test reads the wall clock.")).toBeVisible();

      // A tool card says what it ran in one line, and opens to input and output.
      const run = chat.locator(".agent-tool").filter({ hasText: "cargo test scheduler" });
      await expect(run.locator("summary")).toContainText("Bash");
      await expect(run.locator(".agent-badge")).toHaveText("exit 101");
      await expect(run.getByText("test tick ... FAILED")).toBeHidden();
      await run.locator("summary").click();
      await expect(run.locator(".agent-pre").first()).toHaveText("$ cargo test scheduler");
      await expect(run.getByText("test tick ... FAILED")).toBeVisible();
      await expect(run).toContainText("Output truncated");

      // A diff per file, colored by line.
      const diff = chat.locator(".agent-diff");
      await expect(diff.locator("summary")).toContainText("src/scheduler.rs");
      await expect(diff.locator("summary")).toContainText("+2 −1");
      await diff.locator("summary").click();
      await expect(diff.locator(".diff-add").filter({ hasText: "clock.now()" })).toBeVisible();
      await expect(diff.locator(".diff-del").filter({ hasText: "let deadline = now();" })).toBeVisible();
      await noHorizontalOverflow(page, chat.locator(".agent-chat-thread"));
      if (phone) await fingerSized(chat);
      await shot(page, `nested-chat-${label}`);

      // Streaming text arrives piece by piece, and the final replaces it.
      fake.pushAgentEvent(WORKER, { kind: "message", id: "m2", text: "Re-running", delta: true });
      await expect(chat.locator(".agent-message").last()).toHaveText("Re-running");
      fake.pushAgentEvent(WORKER, { kind: "message", id: "m2", text: " the test…", delta: true });
      await expect(chat.locator(".agent-message").last()).toHaveText("Re-running the test…");
      fake.pushAgentEvent(WORKER, { kind: "message", id: "m2", text: "Re-ran the test: it passes.", delta: false });
      await expect(chat.locator(".agent-message").last()).toHaveText("Re-ran the test: it passes.");
      await expect(chat.locator(".agent-message")).toHaveCount(2);

      // History pages in as the thread scrolls up.
      await expect(chat.getByText("echo step 1", { exact: true })).toHaveCount(0);
      const thread = chat.locator(".agent-chat-thread");
      await expect(async () => {
        await thread.evaluate((element) => element.scrollTo(0, 0));
        await expect(chat.getByText("echo step 1", { exact: true })).toBeAttached({ timeout: 500 });
      }).toPass();
      await expect(chat.locator(".agent-tool")).toHaveCount(122);
    });

    test("the composer steers a running turn or queues for the next", async ({ page }) => {
      seedWorker();
      const chat = await openWorker(page);
      const box = chat.getByLabel(`Message ${WORKER}`);
      await box.fill("Use the logical clock");
      await chat.getByRole("button", { name: "Send" }).click();
      await expect(chat.getByRole("status").filter({ hasText: "Steered into the running turn." })).toBeVisible();
      const steer = chat.locator(".agent-user").filter({ hasText: "Use the logical clock" });
      await expect(steer.locator(".agent-badge")).toHaveText("steered");
      await expect(box).toHaveValue("");

      // A backend that cannot steer (cursor, agy) queues, and the note says why.
      fake.setAgentSteers(WORKER, false, "a 2nd `session/prompt` cancels the running turn (cursor-agent 2026.12.15)");
      await box.fill("Then open a PR");
      await box.press("Enter");
      if (phone) {
        // On a touch screen Enter is a new line, and Send sends.
        await expect(box).toHaveValue("Then open a PR\n");
        await expect(box).toHaveAttribute("enterkeyhint", "enter");
        await chat.getByRole("button", { name: "Send" }).tap();
      }
      await expect(
        chat.getByRole("status").filter({
          hasText: "Queued for the next turn: this backend cannot steer (a 2nd `session/prompt` cancels the running turn (cursor-agent 2026.12.15)).",
        }),
      ).toBeVisible();
      await expect(chat.locator(".agent-user").filter({ hasText: "Then open a PR" })).toBeVisible();
      expect(controls(WORKER, "message").map((control) => control.body)).toEqual([
        { text: "Use the logical clock" },
        { text: "Then open a PR" },
      ]);
      await noHorizontalOverflow(page, chat.locator(".agent-chat-thread"));
      if (phone) await fingerSized(chat.locator(".agent-chat-composer"));
    });

    test("approvals are answered inline, and Esc or Stop interrupts the turn", async ({ page }) => {
      seedWorker();
      fake.pushAgentEvent(WORKER, { kind: "approval_request", id: "a1", tool: "Bash", input: { command: "git push --force" }, reason: "Rewrites the remote branch" });
      fake.pushAgentEvent(WORKER, { kind: "approval_request", id: "a2", tool: "Write", input: { file_path: "/etc/hosts", content: "x" } });
      fake.pushAgentEvent(WORKER, { kind: "status", state: "blocked", detail: "waiting on approval" });
      const chat = await openWorker(page);
      const push = chat.getByRole("group", { name: "Approval for Bash" });
      const write = chat.getByRole("group", { name: "Approval for Write" });
      await expect(push).toContainText("Approval needed");
      await expect(push).toContainText("git push --force");
      await expect(push).toContainText("Rewrites the remote branch");
      await expect(chat.getByRole("status").first()).toContainText("Needs you");
      if (phone) await fingerSized(push);
      await shot(page, `approval-${label}`);

      await push.getByRole("button", { name: "Approve" }).click();
      await expect(push).toContainText("Allowed");
      await expect(push.getByRole("button", { name: "Approve" })).toHaveCount(0);
      await write.getByRole("button", { name: "Deny" }).click();
      await expect(write).toContainText("Denied");
      expect(controls(WORKER, "approval").map((control) => control.body)).toEqual([
        { id: "a1", decision: "allow" },
        { id: "a2", decision: "deny" },
      ]);

      // Esc interrupts while it works; once idle, Esc closes.
      fake.pushAgentEvent(WORKER, { kind: "status", state: "busy" });
      await expect(chat.getByRole("button", { name: "Stop" })).toBeVisible();
      await page.keyboard.press("Escape");
      await expect.poll(() => controls(WORKER, "interrupt").length).toBe(1);
      await expect(chat.getByRole("status").first()).toContainText("Idle");
      await expect(chat.getByRole("button", { name: "Stop" })).toHaveCount(0);
      // The Stop button does the same.
      fake.pushAgentEvent(WORKER, { kind: "status", state: "busy" });
      await chat.getByRole("button", { name: "Stop" }).click();
      await expect.poll(() => controls(WORKER, "interrupt").length).toBe(2);
      await expect(chat.getByRole("status").first()).toContainText("Idle");
      await page.keyboard.press("Escape");
      await expect(chat).toBeHidden();
    });

    test("the assistant's own actions show between chat messages, its narration only in Details", async ({ page }) => {
      const ASSISTANT = "";
      fake.say("operator", "Why does CI fail?");
      fake.pushAgentEvent(ASSISTANT, { kind: "user", id: "u1", text: "Why does CI fail?", origin: "operator" });
      fake.pushAgentEvent(ASSISTANT, { kind: "status", state: "busy" });
      fake.pushAgentEvent(ASSISTANT, { kind: "thinking", id: "t1", text: "Check the CI log first.", delta: false });
      fake.pushAgentEvent(ASSISTANT, { kind: "message", id: "m1", text: "Narration for the terminal", delta: false });
      fake.pushAgentEvent(ASSISTANT, { kind: "tool_call", id: "c1", name: "Bash", input: { command: "gh run view --log-failed" } });
      fake.pushAgentEvent(ASSISTANT, { kind: "tool_result", id: "c1", output: "error: test tick failed", exit_code: 0, error: false, truncated: false });
      fake.pushAgentEvent(ASSISTANT, { kind: "file_change", path: "ci.yml", diff: "@@ -1 +1 @@\n-old\n+new", truncated: false });
      fake.pushAgentEvent(ASSISTANT, { kind: "tool_call", id: "c2", name: "mcp__omar__omar_reply", input: { text: "The scheduler test races the clock." } });
      fake.pushAgentEvent(ASSISTANT, { kind: "tool_result", id: "c2", output: "delivered", error: false, truncated: false });
      fake.say("assistant", "The scheduler test races the clock.");
      fake.pushAgentEvent(ASSISTANT, { kind: "status", state: "idle" });
      await page.reload();

      const thread = page.locator(".messages");
      await expect(thread).toContainText("The scheduler test races the clock.");
      const actions = thread.locator(".agent-actions");
      await expect(actions).toHaveCount(1);
      await expect(actions.locator(".agent-tool")).toHaveCount(1);
      await expect(actions.locator(".agent-tool summary")).toContainText("gh run view --log-failed");
      await expect(actions.locator(".agent-diff summary")).toContainText("ci.yml");
      await expect(actions.locator(".agent-thinking")).toHaveCount(1);
      await expect(thread).not.toContainText("Narration for the terminal");
      await expect(thread.locator(".agent-tool").filter({ hasText: "omar_reply" })).toHaveCount(0);
      // Between the question and the answer.
      const order = await thread.locator(".message, .agent-actions").evaluateAll((nodes) => nodes.map((node) => node.classList.contains("agent-actions") ? "actions" : node.classList.contains("operator") ? "operator" : "assistant"));
      expect(order).toEqual(["operator", "actions", "assistant"]);

      // Live: a new action lands after the last message, and an approval waits inline.
      fake.pushAgentEvent(ASSISTANT, { kind: "status", state: "busy" });
      fake.pushAgentEvent(ASSISTANT, { kind: "tool_call", id: "c3", name: "Bash", input: { command: "cargo test" } });
      fake.pushAgentEvent(ASSISTANT, { kind: "approval_request", id: "a1", tool: "Bash", input: { command: "git push" } });
      const approval = thread.getByRole("group", { name: "Approval for Bash" });
      await expect(approval).toBeVisible();
      await expect(thread.locator(".agent-actions").last().locator(".agent-badge")).toHaveText("running");
      await thread.locator(".agent-tool").first().locator("summary").click();
      await expect(thread.locator(".agent-tool").first()).toContainText("error: test tick failed");
      await noHorizontalOverflow(page, thread);
      if (phone) {
        for (const summary of await thread.locator(".agent-actions summary").all()) {
          expect((await summary.boundingBox())!.height).toBeGreaterThanOrEqual(44);
        }
        await fingerSized(approval);
      }
      await shot(page, `main-chat-actions-${label}`);
      await approval.getByRole("button", { name: "Approve" }).click();
      await expect(approval).toContainText("Allowed");
      expect(controls(ASSISTANT, "approval").map((control) => control.body)).toEqual([{ id: "a1", decision: "allow" }]);

      // Details: everything, the narration included, and no composer of its own.
      await page.getByRole("button", { name: "Assistant details" }).click();
      const details = page.getByRole("dialog", { name: "Chat with assistant" });
      await expect(details).toContainText("Narration for the terminal");
      await expect(details.locator(".agent-tool").filter({ hasText: "omar_reply" })).toHaveCount(1);
      await expect(details.locator(".agent-user")).toContainText("Why does CI fail?");
      await expect(details.getByRole("textbox")).toHaveCount(0);
      await noHorizontalOverflow(page, details.locator(".agent-chat-thread"));
      await details.getByRole("button", { name: "Close chat" }).click();
      await expect(details).toBeHidden();
    });

    test("Esc in the main chat stops the assistant's turn through the runtime", async ({ page }) => {
      fake.pushAgentEvent("", { kind: "status", state: "idle" });
      await page.reload();
      await page.getByLabel("Describe a workflow").fill(`Wait on this ${STALLED_MARKER}`);
      await page.getByLabel("Draft workflow").click();
      fake.pushAgentEvent("", { kind: "status", state: "busy" });
      await expect(page.locator(".messages")).toContainText("Wait on this");
      await page.locator(".messages").click({ position: { x: 5, y: 5 } });
      await page.keyboard.press("Escape");
      // /v1/chat/stop: the runtime interrupts through the runner and ends the wait.
      await expect(page.locator(".turn-interrupted")).toContainText("Interrupted");
    });

    test("Settings → Advanced → Show terminal brings the terminals back, and is remembered", async ({ page }) => {
      // Off by default: Attach opens the chat, and there is no terminal button.
      await expect(page.getByRole("button", { name: "Inspect terminal" })).toHaveCount(0);
      const chat = await openWorker(page);
      await chat.getByRole("button", { name: "Close chat" }).click();

      await page.getByRole("button", { name: "Settings" }).click();
      const toggle = page.getByRole("menuitemcheckbox", { name: "Show terminal" });
      await expect(toggle).toHaveAttribute("aria-checked", "false");
      if (phone) expect((await toggle.boundingBox())!.height).toBeGreaterThanOrEqual(44);
      await shot(page, `settings-show-terminal-${label}`);
      await toggle.click();
      await expect(page.getByRole("button", { name: "Inspect terminal" })).toBeVisible();
      await noHorizontalOverflow(page);

      const socket = page.waitForEvent("websocket", (ws) => ws.url().includes(`/v1/agents/${WORKER}/terminal`));
      await page.getByRole("button", { name: /^Agents/ }).click();
      await page.getByRole("button", { name: `Attach to ${WORKER}` }).click();
      await socket;
      await expect(page.getByRole("dialog", { name: `Terminal for ${WORKER}` })).toBeVisible();
      await page.getByRole("button", { name: "Close terminal" }).click();

      await page.reload();
      await expect(page.getByRole("button", { name: "Inspect terminal" })).toBeVisible();
      await page.getByRole("button", { name: "Settings" }).click();
      await expect(page.getByRole("menuitemcheckbox", { name: "Show terminal" })).toHaveAttribute("aria-checked", "true");
      await page.getByRole("menuitemcheckbox", { name: "Show terminal" }).click();
      await expect(page.getByRole("button", { name: "Inspect terminal" })).toHaveCount(0);
    });
  });
}

test("a view port watches an agent's chat without a composer, Stop or approval buttons", async ({ page }) => {
  fake = await startFakeServe({ stepMs: 120, port: 0, viewPort: FAKE_SERVE_PORT });
  try {
    fake.setAgents([AGENT]);
    seedWorker();
    fake.pushAgentEvent(WORKER, { kind: "approval_request", id: "a1", tool: "Bash", input: { command: "git push" } });
    await page.goto("/");
    await expect(page.getByRole("status").filter({ hasText: "View only" })).toBeVisible();
    const chat = await openWorker(page);
    await expect(chat.locator(".agent-message")).toContainText("Fixing the flaky test now.");
    await expect(chat.getByRole("group", { name: "Approval for Bash" })).toContainText("Approval needed");
    await expect(chat.getByRole("button", { name: "Approve" })).toHaveCount(0);
    await expect(chat.getByRole("button", { name: "Stop" })).toHaveCount(0);
    await expect(chat.getByRole("textbox")).toHaveCount(0);
    expect(fake.agentControls).toEqual([]);
  } finally {
    await fake.close();
  }
});
