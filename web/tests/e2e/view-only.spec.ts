import { expect, test } from "@playwright/test";
import { APP_URL, FAKE_SERVE_PORT, FAKE_SERVE_URL } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

// These drive agents' terminals, which Settings → Advanced → Show terminal turns on.
test.beforeEach(async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("omar.showTerminal", "on"));
});

type FakeServe = { url: string; viewUrl: string; viewMessages: number; restarts: number; setAgents(agents: object[]): void; setUsage(usage: object): void; stopAssistant(): void; close(): Promise<void> };

let fake: FakeServe;

// The app is launched against the fixed port, so that is the view port here;
// the full port is where the test, standing in for the operator, sets things up.
test.beforeEach(async () => {
  fake = (await startFakeServe({ stepMs: 1500, port: 0, viewPort: FAKE_SERVE_PORT })) as FakeServe;
});

test.afterEach(async () => {
  await fake.close();
});

async function post(path: string, body: object) {
  const response = await fetch(`${fake.url}${path}`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  expect(response.ok).toBe(true);
  return response.json();
}

test("a view port watches conversations and runs without offering a write", async ({ page }) => {
  // One chat with a live run, then a second that becomes the daemon's active one.
  const { active_id: first } = await (await fetch(`${fake.url}/v1/chats`)).json();
  await post(`/chats/${first}/v1/chat`, { text: "Review the release plan" });
  await post(`/chats/${first}/v1/runs`, { program: "main ReviewFlow {}", inputs: {} });
  await post("/v1/chats", {});
  await post("/v1/chat", { text: "Prepare a product launch" });

  const requests: { method: string; url: string }[] = [];
  page.on("request", (request) => requests.push({ method: request.method(), url: request.url() }));
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));

  await page.goto("/");
  await expect(page.locator(".daemon")).toHaveClass(/live/);
  await expect(page.getByRole("status").filter({ hasText: "View only" })).toBeVisible();
  await expect(page.locator(".messages")).toContainText("Prepare a product launch");
  // Nothing that writes is offered.
  await expect(page.getByLabel("Describe a workflow")).toHaveCount(0);
  await expect(page.getByLabel("Draft workflow")).toHaveCount(0);
  await expect(page.getByRole("button", { name: "New workflow" })).toHaveCount(0);
  await expect(page.getByRole("button", { name: "Files & versions" })).toHaveCount(0);
  await expect(page.locator(".backend-menu")).toHaveCount(0);
  await expect(page.getByText("Restart assistant")).toHaveCount(0);
  // Nor what the public port keeps to itself.
  await expect(page.locator(".usage-line")).toHaveCount(0);
  await page.getByRole("button", { name: "Settings" }).click();
  await expect(page.getByRole("menuitem")).toHaveCount(0);
  await page.getByRole("button", { name: "Settings" }).click();

  // Selecting a conversation stays in this tab: no activate.
  const history = page.getByRole("complementary", { name: "Chat history" });
  await history.getByRole("button", { name: /Review the release plan/ }).click();
  await expect(page.locator(".messages")).toContainText("Review the release plan");
  await expect(history.locator('[aria-current="true"]')).toContainText("Review the release plan");

  // The run is drawn and followed through the relay.
  await expect(page.locator(".omar-reaction")).toHaveCount(3);
  await expect(page.locator(".connection")).toHaveText("observing");
  await page.getByRole("button", { name: "Show the source pane" }).click();
  await expect(page.locator(".event-strip")).toContainText("reaction started", { timeout: 15_000 });
  await expect(page.getByRole("group", { name: "Run controls" })).toHaveCount(0);
  await expect(page.getByRole("group", { name: "Deploy design" })).toHaveCount(0);
  await page.getByRole("tab", { name: "Source" }).click();
  await expect(page.getByLabel("OMAR program")).toHaveAttribute("aria-readonly", "true");
  await expect(page.getByLabel("OMAR program")).toHaveAttribute("contenteditable", "false");
  await expect(page.getByRole("button", { name: "Apply edits" })).toHaveCount(0);

  // A terminal is watched at the agent's own size, and nothing is sent to it.
  await page.getByRole("button", { name: "Inspect terminal" }).click();
  const terminal = page.getByRole("dialog", { name: "Terminal for the assistant" });
  await expect(terminal).toContainText("the assistant $");
  await expect(terminal).toContainText("View only");
  const shape = terminal.getByText("96×28 · attached", { exact: true });
  await expect(shape).toBeVisible();
  await terminal.locator(".terminal-screen").click();
  await page.keyboard.type("rm -rf /");
  await page.setViewportSize({ width: 900, height: 600 });
  await page.waitForTimeout(500);
  await expect(shape).toBeVisible();
  // The whole window is shown, in smaller text.
  const frame = terminal.locator(".terminal-frame");
  expect(await frame.evaluate((node) => node.scrollWidth <= node.clientWidth && node.scrollHeight <= node.clientHeight)).toBe(true);
  // On a phone the text stops shrinking, and the frame scrolls.
  await page.setViewportSize({ width: 300, height: 600 });
  await expect.poll(() => frame.evaluate((node) => node.scrollWidth > node.clientWidth)).toBe(true);
  expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
  await page.setViewportSize({ width: 1280, height: 720 });
  expect(fake.viewMessages).toBe(0);
  await page.getByRole("button", { name: "Close terminal" }).click();

  // Every request went to the view port, read only, and the run's loopback
  // diagram server was never asked directly.
  const daemon = requests.filter((request) => request.url.startsWith("http") && !request.url.startsWith(APP_URL));
  expect(daemon.length).toBeGreaterThan(0);
  for (const request of daemon) {
    expect(request.url.startsWith(FAKE_SERVE_URL), request.url).toBe(true);
    expect(request.method, request.url).toBe("GET");
  }
  expect(daemon.some((request) => /\/v1\/runs\/[^/]+\/diagram\/v1\/diagram$/.test(request.url))).toBe(true);
  expect(errors).toEqual([]);
});

test("a credentialed view also shows backends, secrets and usage, with every change disabled", async ({ page }) => {
  await fake.close();
  fake = (await startFakeServe({ stepMs: 1500, port: 0, viewPort: FAKE_SERVE_PORT, credentialed: true })) as FakeServe;
  await post("/v1/chat", { text: "Prepare a product launch" });
  const methods = new Set<string>();
  page.on("request", (request) => {
    if (request.url().startsWith(FAKE_SERVE_URL)) methods.add(request.method());
  });
  const errors: string[] = [];
  page.on("pageerror", (error) => errors.push(error.message));

  for (const viewport of [{ width: 1280, height: 720 }, { width: 390, height: 844 }]) {
    await page.setViewportSize(viewport);
    await page.goto("/");
    await expect(page.getByRole("status").filter({ hasText: "View only" })).toBeVisible();
    await expect(page.locator(".usage-line")).toHaveText("12.3k tokens · $0.012");
    await expect(page.getByLabel("Describe a workflow")).toHaveCount(0);
    await expect(page.getByRole("button", { name: "Files & versions" })).toHaveCount(0);

    const open = async (item: string, title: string) => {
      await page.getByRole("button", { name: "Settings" }).click();
      // Not Memory, nor Upgrade.
      await expect(page.getByRole("menuitem")).toHaveText(["Connect backends…", "Secrets…", "Tokens and cost…"]);
      await page.getByRole("menuitem", { name: item }).click();
      const dialog = page.getByRole("dialog", { name: title });
      await expect(dialog).toBeVisible();
      return dialog;
    };
    /** Everything but Close is there, and disabled. */
    const disabled = async (dialog: ReturnType<typeof page.getByRole>, names: string[], harmless: string[] = []) => {
      for (const name of names) await expect(dialog.getByRole("button", { name, exact: true })).toBeDisabled();
      const controls = dialog.locator("button, input, select");
      expect(await controls.count()).toBeGreaterThan(names.length);
      await expect(dialog.locator("button:enabled, input:enabled, select:enabled")).toHaveText(["Close", ...harmless]);
      // It fits the screen, sideways.
      expect(await dialog.locator(".backends-panel").evaluate((node) => node.scrollWidth <= node.clientWidth)).toBe(true);
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
    };

    const backends = await open("Connect backends…", "Backends");
    await expect(backends.locator("li").filter({ hasText: "Codex" }).locator(".backend-uses")).toHaveText(
      "Chat: using its own sign-in (ChatGPT). Workflows: using its own sign-in (ChatGPT).",
    );
    await expect(backends.locator("li").filter({ hasText: "Claude Code" }).locator(".backend-uses")).toHaveText(
      "Workflows: using saved key …1234.",
    );
    await expect(backends.getByText("My API key …1234")).toBeVisible();
    await expect(backends.getByRole("combobox", { name: "Credential for Claude Code" })).toBeDisabled();
    await disabled(backends, [
      "Disconnect Claude Code",
      "Replace Claude Code's sign-in",
      "Replace Claude Code's API key",
      "Remove Claude Code's API key",
      "Set up Claude Code for sandboxes",
      "Use an API key for Codex",
      "Connect Cursor",
    ]);
    await backends.getByRole("button", { name: "Close" }).click();

    const secrets = await open("Secrets…", "Secrets");
    await expect(secrets.getByText("…9876")).toBeVisible();
    await disabled(secrets, ["Add", "Rotate stripe/api_key", "Delete stripe/api_key", "Generate", "Rotate webhooks/review-button"], ["Copy"]);
    await secrets.getByRole("button", { name: "Close" }).click();

    const usage = await open("Tokens and cost…", "Usage");
    await expect(usage).toContainText("12.3k");
    await usage.getByRole("button", { name: "Close" }).click();
  }
  expect([...methods]).toEqual(["GET"]);
  expect(errors).toEqual([]);
});

for (const credentialed of [false, true]) {
  test(`${credentialed ? "a credentialed" : "the public"} view offers no restart and shows ${credentialed ? "" : "no "}usage in a terminal window`, async ({ page }) => {
    await fake.close();
    fake = (await startFakeServe({ stepMs: 1500, port: 0, viewPort: FAKE_SERVE_PORT, credentialed })) as FakeServe;
    await post("/v1/chat", { text: "Prepare a product launch" });
    const { active_id } = await (await fetch(`${fake.url}/v1/chats`)).json();
    const totals = { turns: 1, input_tokens: 400_000, output_tokens: 0, cache_read_tokens: 0, cache_write_tokens: 0, cost_usd: 0.5, estimated_usd: 0, unpriced_turns: 0 };
    fake.setUsage({
      since: 0,
      total: totals,
      groups: {
        conversation: [{ ea_id: 0, conversation_id: active_id, title: "Chat", ...totals }],
        agent: [{ ea_id: 0, agent: "worker", team: null, main: false, ...totals }],
        run: [],
      },
      prices: { as_of: "2026-11-03", note: "" },
    });
    fake.setAgents([{ name: "worker", backend: "claude", health: "running", prompt: null, status: "running", task: "Fix a test", project: null, parent: null, started: 0, last_output: "" }]);
    // The turn's end offers the operator a restart under its message.
    fake.stopAssistant();
    const methods = new Set<string>();
    page.on("request", (request) => {
      if (request.url().startsWith(FAKE_SERVE_URL)) methods.add(request.method());
    });

    for (const viewport of [{ width: 1280, height: 720 }, { width: 390, height: 844 }]) {
      await page.setViewportSize(viewport);
      await page.goto("/");
      await expect(page.locator(".messages")).toContainText("the sign-in has expired");
      await expect(page.getByText("Restart assistant")).toHaveCount(0);

      await page.getByRole("button", { name: /^Agents/ }).click();
      await page.getByRole("button", { name: "Attach to worker" }).click();
      const terminal = page.getByRole("dialog", { name: "Terminal for worker" });
      await expect(terminal.getByText("96×28 · attached", { exact: true })).toBeVisible();
      await expect(terminal.getByText(/tokens · /)).toHaveText(credentialed ? ["400k tokens · $0.500"] : []);
      await expect(page.locator(".usage-line")).toHaveCount(credentialed ? 1 : 0);
      if (viewport.width > 760) {
        // The usage row takes its height from the frame, which still fits it all.
        const frame = terminal.locator(".terminal-frame");
        await expect.poll(() => frame.evaluate((node) => node.scrollWidth <= node.clientWidth && node.scrollHeight <= node.clientHeight)).toBe(true);
      }
      expect(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth)).toBe(true);
      await terminal.getByRole("button", { name: "Close terminal" }).click();
    }
    expect([...methods]).toEqual(["GET"]);
    expect([fake.restarts, fake.viewMessages]).toEqual([0, 0]);
  });
}

test.describe("on a phone", () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });

  test("a watched terminal's note says view only in full, without keyboard hints", async ({ page }) => {
    await post("/v1/chat", { text: "Prepare a product launch" });
    await page.goto("/");
    await page.getByRole("button", { name: "Inspect terminal" }).click();
    const note = page.getByRole("dialog", { name: "Terminal for the assistant" }).locator(".terminal-note");
    await expect(note).toBeVisible();
    expect((await note.innerText()).trim()).toBe("View only: typing here is not sent. Closing detaches.");
    // Longer notes are cut after two lines.
    expect(await note.evaluate((node) => node.scrollHeight <= node.clientHeight)).toBe(true);
  });

  test("highlighted chat text offers no quote", async ({ page }) => {
    await post("/v1/chat", { text: "Prepare a product launch" });
    await page.goto("/");
    const text = page.locator(".message.operator .message-body").first();
    await expect(text).toBeVisible();
    await text.evaluate((element) => window.getSelection()!.selectAllChildren(element));
    await page.waitForTimeout(600);
    await expect(page.getByRole("button", { name: "Chat about this" })).toHaveCount(0);
  });
});
