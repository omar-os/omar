/** Driving Mission Control in the perf suite: tabs, chat rows, and timing to paint. */

import type { Browser, BrowserContext, Page } from "@playwright/test";

import { installLongTaskObserver, setVisibility } from "./probe";

export type Visibility = "hidden" | "visible";

/**
 * `tabs` pages on the same origin in one browser context, which is what
 * shares Chrome's 6 connections per host. Opened one after another; with
 * "hidden", each goes to the background as the next opens, as in a browser
 * window, so the last one opened is in front. Page 0 of the result is that
 * front tab. `openMs` is how long each took to list its chats; a tab that
 * never did reads `timeoutMs`, and `loaded` is false.
 */
export async function openTabs(browser: Browser, origin: string, tabs: number, background: Visibility, chatTitle: string, timeoutMs = 20_000): Promise<{ context: BrowserContext; pages: Page[]; openMs: number[]; loaded: boolean }> {
  const context = await browser.newContext({ viewport: { width: 1440, height: 900 } });
  await context.addInitScript(installLongTaskObserver);
  // A fresh HOME has no signed-in assistant backend, so the Backends dialog
  // would open over the page on every chat. Report one connected.
  await context.route(/\/v1\/agent\/backends$/, (route) => route.fulfill({
    json: { backends: [{ name: "claude", label: "Claude Code", status: "connected" }] },
  }));
  const pages: Page[] = [];
  const openMs: number[] = [];
  let loaded = true;
  for (let index = 0; index < tabs; index += 1) {
    if (background === "hidden" && pages.length) await setVisibility(pages[pages.length - 1], "hidden");
    const page = await context.newPage();
    const start = Date.now();
    await page.goto(origin, { waitUntil: "commit", timeout: timeoutMs }).catch(() => {});
    const listed = await chatRow(page, chatTitle).waitFor({ timeout: Math.max(1, timeoutMs - (Date.now() - start)) }).then(() => true, () => false);
    openMs.push(listed ? Date.now() - start : timeoutMs);
    loaded &&= listed;
    pages.push(page);
  }
  pages.reverse();
  await pages[0].bringToFront();
  return { context, pages, openMs, loaded };
}

export function chatRow(page: Page, title: string) {
  return page.locator("button.workflow-select", { has: page.locator(".workflow-title", { hasText: title }) }).first();
}

/**
 * Clicks a chat and resolves on the first frame where its transcript is on
 * screen (at least `messages` rendered) and the workspace is no longer busy.
 * Timed inside the page, so Playwright's own round trips are not counted.
 * Resolves to `timeoutMs` if that never happens.
 */
export async function switchTo(page: Page, title: string, messages: number, timeoutMs = 30_000): Promise<{ ms: number; settled: boolean }> {
  await chatRow(page, title).waitFor();
  return page.evaluate(({ title, messages, timeoutMs }) => new Promise<{ ms: number; settled: boolean }>((done) => {
    const row = [...document.querySelectorAll<HTMLButtonElement>("button.workflow-select")]
      .find((button) => button.querySelector(".workflow-title")?.textContent?.includes(title));
    if (!row) throw new Error(`no chat named ${title}`);
    const start = performance.now();
    const shown = () => document.querySelector("section.workspace")?.getAttribute("aria-busy") === "false"
      && row.getAttribute("aria-current") === "true"
      && document.querySelectorAll(".messages article.message").length >= messages;
    const frame = () => {
      const ms = performance.now() - start;
      if (shown()) done({ ms: Math.round(ms), settled: true });
      else if (ms > timeoutMs) done({ ms: Math.round(ms), settled: false });
      else requestAnimationFrame(frame);
    };
    row.click();
    requestAnimationFrame(frame);
  }), { title, messages, timeoutMs });
}

/** Waits until a chat is on screen, untimed: getting to a scenario's start. */
export async function settleOn(page: Page, title: string, messages: number): Promise<void> {
  const current = await chatRow(page, title).getAttribute("aria-current");
  if (current !== "true") {
    const { settled } = await switchTo(page, title, messages, 60_000);
    if (!settled) throw new Error(`could not open ${title}`);
  }
  await page.waitForFunction(() => document.querySelector("section.workspace")?.getAttribute("aria-busy") === "false");
}
