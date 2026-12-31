import { expect, test } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { DRAGGED_TEXT, SIGN_IN_LINK, WRAPPED_LINE, startFakeServe } from "../fake-serve.mjs";

// These drive agents' terminals, which Settings → Advanced → Show terminal turns on.
test.beforeEach(async ({ page }) => {
  await page.addInitScript(() => localStorage.setItem("omar.showTerminal", "on"));
});

let fake: { close(): Promise<void> };

test.beforeEach(async () => {
  fake = (await startFakeServe({ stepMs: 120, port: FAKE_SERVE_PORT })) as typeof fake;
});

test.afterEach(async () => {
  await fake.close();
});

async function openAssistantTerminal(page: import("@playwright/test").Page) {
  await page.goto("/");
  await expect(page.locator(".daemon")).toHaveClass(/live/);
  await page.getByRole("button", { name: "Inspect terminal" }).click();
  const terminal = page.getByRole("dialog", { name: "Terminal for the assistant" });
  await expect(terminal).toContainText(/\d+×\d+ · attached/);
  await terminal.locator(".terminal-screen").click();
  return terminal;
}

test("an agent's OSC 52 copy lands on the operator's clipboard", async ({ page, context }) => {
  await context.grantPermissions(["clipboard-read", "clipboard-write"]);
  const terminal = await openAssistantTerminal(page);

  // The fake answers "c" with the OSC 52 write Claude Code's /login sends.
  await page.keyboard.type("c");
  await expect(terminal.getByRole("status")).toHaveText("Copied to your clipboard.");
  expect(await page.evaluate(() => navigator.clipboard.readText())).toBe(SIGN_IN_LINK);
});

test("a copy the browser blocks is offered to copy by hand", async ({ page }) => {
  // Plain http to a remote host: no clipboard API, and the fallback refused.
  await page.addInitScript(() => {
    Object.defineProperty(navigator, "clipboard", { value: undefined });
    document.execCommand = () => false;
  });
  const terminal = await openAssistantTerminal(page);

  await page.keyboard.type("c");
  const status = terminal.getByRole("status");
  await expect(status).toContainText("The browser blocked the copy.");
  await expect(status.getByRole("textbox", { name: "Copied text" })).toHaveValue(SIGN_IN_LINK);
  await expect(status.getByRole("button", { name: "Copy" })).toBeVisible();
});

test.describe("an operator's own selection", () => {
  // The fake's assistant behaves like tmux with mouse on, as the daemon sets.
  test.beforeEach(async () => {
    await fake.close();
    fake = (await startFakeServe({ stepMs: 120, port: FAKE_SERVE_PORT, terminalMouse: true })) as typeof fake;
  });

  /** Where a cell of the attached terminal is on the page, and its geometry. */
  async function cells(terminal: import("@playwright/test").Locator) {
    const [cols, rows] = ((await terminal.locator("header span").textContent()) ?? "")
      .split(" ")[0]
      .split("×")
      .map(Number);
    const box = (await terminal.locator(".xterm-screen").boundingBox())!;
    const width = box.width / cols;
    const height = box.height / rows;
    return {
      cols,
      at: (col: number, row: number) => ({ x: box.x + (col + 0.5) * width, y: box.y + (row + 0.5) * height }),
    };
  }

  async function drag(
    page: import("@playwright/test").Page,
    from: { x: number; y: number },
    to: { x: number; y: number },
    modifier?: "Shift" | "Alt",
  ) {
    if (modifier) await page.keyboard.down(modifier);
    await page.mouse.move(from.x, from.y);
    await page.mouse.down();
    await page.mouse.move(to.x, to.y, { steps: 8 });
    await page.mouse.up();
    if (modifier) await page.keyboard.up(modifier);
  }

  /** Selects the wrapped line, which starts on the second row, with xterm.js. */
  async function selectWrappedLine(page: import("@playwright/test").Page, terminal: import("@playwright/test").Locator, modifier: "Shift" | "Alt") {
    await expect(terminal.locator(".xterm-rows")).toContainText("wrapped-end");
    const { cols, at } = await cells(terminal);
    const lastRow = 1 + Math.floor((WRAPPED_LINE.length - 1) / cols);
    expect(lastRow, "the line must wrap for this test to mean anything").toBeGreaterThan(1);
    await drag(page, at(0, 1), at(cols - 1, lastRow), modifier);
  }

  async function clipboard(page: import("@playwright/test").Page) {
    return page.evaluate(() => navigator.clipboard.readText());
  }

  test("a drag, which tmux's mouse takes, copies when released", async ({ page, context }) => {
    await context.grantPermissions(["clipboard-read", "clipboard-write"]);
    const terminal = await openAssistantTerminal(page);
    const { at } = await cells(terminal);

    await drag(page, at(0, 0), at(10, 0));
    await expect(terminal.getByRole("status")).toHaveText("Copied to your clipboard.");
    expect(await clipboard(page)).toBe(DRAGGED_TEXT);
  });

  test("Shift-drag selects a wrapped line whole, and Ctrl+Shift+C copies it", async ({ page, context }) => {
    await context.grantPermissions(["clipboard-read", "clipboard-write"]);
    const terminal = await openAssistantTerminal(page);

    await selectWrappedLine(page, terminal, "Shift");
    // The selection is xterm.js's own, so tmux copied nothing.
    await expect(terminal.getByRole("status")).toHaveCount(0);
    await page.keyboard.press("Control+Shift+KeyC");
    await expect(terminal.getByRole("status")).toHaveText("Copied to your clipboard.");
    expect(await clipboard(page)).toBe(WRAPPED_LINE);

    // Ctrl+C still interrupts: the agent gets it, not the clipboard.
    await page.keyboard.press("Control+KeyC");
    await expect(terminal.locator(".xterm-rows")).toContainText("^C");
  });

  test("on a Mac, Option-drag selects and Cmd+C copies, Ctrl+C interrupts", async ({ page, context }) => {
    await page.addInitScript(() => {
      Object.defineProperty(Navigator.prototype, "platform", { get: () => "MacIntel" });
    });
    await context.grantPermissions(["clipboard-read", "clipboard-write"]);
    const terminal = await openAssistantTerminal(page);
    await expect(terminal).toContainText("Option-drag, then ⌘C");

    await selectWrappedLine(page, terminal, "Alt");
    await page.keyboard.press("Meta+KeyC");
    await expect(terminal.getByRole("status")).toHaveText("Copied to your clipboard.");
    expect(await clipboard(page)).toBe(WRAPPED_LINE);
    await expect(terminal.locator(".xterm-rows")).not.toContainText("^C");

    await page.keyboard.press("Control+KeyC");
    await expect(terminal.locator(".xterm-rows")).toContainText("^C");
  });

  test("Copy selection in the header copies what is selected", async ({ page, context }) => {
    await context.grantPermissions(["clipboard-read", "clipboard-write"]);
    const terminal = await openAssistantTerminal(page);
    const copy = terminal.getByRole("button", { name: "Copy selection" });
    await expect(copy).toHaveCount(0);

    await selectWrappedLine(page, terminal, "Shift");
    await copy.click();
    await expect(terminal.getByRole("status")).toHaveText("Copied to your clipboard.");
    expect(await clipboard(page)).toBe(WRAPPED_LINE);
  });

  test("over plain http, with no clipboard API, both kinds of selection still copy", async ({ page, context }) => {
    // Not a secure context: navigator.clipboard is absent, so the copy goes
    // through execCommand. Read the result back from a page that has the API.
    await page.addInitScript(() => {
      Object.defineProperty(navigator, "clipboard", { value: undefined });
      // Counted, so the test knows when each copy has happened.
      const exec = document.execCommand.bind(document);
      Object.assign(window, { copies: 0 });
      document.execCommand = (...args) => {
        const ok = exec(...args);
        if (args[0] === "copy" && ok) Object.assign(window, { copies: (window as unknown as { copies: number }).copies + 1 });
        return ok;
      };
    });
    const copies = () => page.evaluate(() => (window as unknown as { copies: number }).copies);
    await context.grantPermissions(["clipboard-read", "clipboard-write"]);
    const reader = await context.newPage();
    await reader.goto("/");
    const terminal = await openAssistantTerminal(page);

    await selectWrappedLine(page, terminal, "Shift");
    await page.keyboard.press("Control+Shift+KeyC");
    await expect(terminal.getByRole("status")).toHaveText("Copied to your clipboard.");
    expect(await copies()).toBe(1);
    await reader.bringToFront();
    expect(await clipboard(reader)).toBe(WRAPPED_LINE);

    // tmux's copy arrives after the release, still close enough to it that
    // the browser counts it as the operator's.
    await page.bringToFront();
    const { at } = await cells(terminal);
    await drag(page, at(0, 0), at(10, 0));
    await expect.poll(copies).toBe(2);
    await expect(terminal.getByRole("status")).toHaveText("Copied to your clipboard.");
    await reader.bringToFront();
    expect(await clipboard(reader)).toBe(DRAGGED_TEXT);
  });
});
