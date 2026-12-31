import { expect, test, type Locator, type Page } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

// "Chat about this" by touch. Neither engine selects text on an emulated long
// press, so the selection is set by script, as the phone would: it changes with
// no mouse or key event at all. Every tap is a real emulated touch.

const PASSAGES = Array.from({ length: 14 }, (_, at) => `Passage ${at}: the planner hands each draft to a reviewer, who owns the final word on it.`);
const CHINESE = "清理后根分区从 99% 降到 81%，规划者负责最终决定。";

let fake: Awaited<ReturnType<typeof startFakeServe>>;

test.use({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });

test.beforeEach(async ({ page }) => {
  fake = await startFakeServe({
    port: FAKE_SERVE_PORT,
    chatMessages: [{ role: "operator", text: "Who reviews?" }, { role: "assistant", text: [...PASSAGES, CHINESE].join("\n\n") }],
  });
  await page.goto("/");
  await expect(page.locator(".messages")).toContainText(CHINESE);
});
test.afterEach(async () => { await fake.close(); });

const button = (page: Page) => page.getByRole("button", { name: "Chat about this" });
const comment = (page: Page) => page.getByLabel("Comment on the quote");
const passage = (page: Page, at: number) => page.locator(".message.assistant p").nth(at);

/** Scrolls `target` to the top, middle or bottom of the thread. */
async function scrollTo(target: Locator, block: ScrollLogicalPosition) {
  await target.evaluate(async (element, block) => {
    element.scrollIntoView({ block });
    await new Promise((resolve) => requestAnimationFrame(() => requestAnimationFrame(resolve)));
  }, block);
}

/** Selects characters `from` to `to` of `target`, telling the page only what a phone does: selectionchange. */
async function select(target: Locator, from = 0, to?: number) {
  await target.evaluate((element, [from, to]) => {
    const text = document.createTreeWalker(element, NodeFilter.SHOW_TEXT).nextNode() as Text;
    window.getSelection()!.setBaseAndExtent(text, from!, text, to ?? text.length);
  }, [from, to] as const);
}

const selectedBox = (page: Page) => page.evaluate(() => {
  const { top, bottom, left, right } = window.getSelection()!.getRangeAt(0).getBoundingClientRect();
  return { top, bottom, left, right };
});

/** Whether all of `target` is on the screen, with nothing over it. */
async function reachable(target: Locator) {
  await expect(target).toBeInViewport({ ratio: 1 });
  expect(await target.evaluate((element) => {
    const { left, right, top, bottom } = element.getBoundingClientRect();
    return [[left + 4, top + 4], [right - 4, top + 4], [left + 4, bottom - 4], [right - 4, bottom - 4]]
      .every(([x, y]) => element.contains(document.elementFromPoint(x, y)));
  })).toBe(true);
}

test("select, adjust, tap, comment, Add and send", async ({ page }) => {
  await scrollTo(passage(page, 5), "center");
  await select(passage(page, 5), 0, 7);
  await expect(button(page)).toBeVisible();
  // Moving a handle takes the button away until the selection rests.
  await select(passage(page, 5), 0, 9);
  await expect(button(page)).toBeHidden();
  await expect(button(page)).toBeVisible();
  // Below the handles, since the phone's own menu is above; a finger's height.
  const box = (await button(page).boundingBox())!;
  expect(box.y).toBeGreaterThanOrEqual((await selectedBox(page)).bottom + 20);
  expect(box.height).toBeGreaterThanOrEqual(44);

  await button(page).tap();
  await expect(comment(page)).toBeFocused();
  await expect(comment(page)).toHaveCSS("font-size", "16px");
  await comment(page).fill("谁来决定？");
  await page.getByRole("button", { name: "Add", exact: true }).tap();
  await expect(page.locator(".composer-quote blockquote")).toHaveText("Passage 5");

  await scrollTo(passage(page, 14), "center");
  await select(passage(page, 14));
  await button(page).tap();
  await comment(page).fill("Agreed");
  await page.getByRole("button", { name: "Add", exact: true }).tap();
  await expect(page.locator(".composer-quote")).toHaveCount(2);

  const sent = page.waitForRequest((request) => request.method() === "POST" && request.url().endsWith("/v1/chat"));
  await page.getByLabel("Describe a workflow").fill("Go ahead");
  await page.getByLabel("Draft workflow").tap();
  expect((await sent).postDataJSON().text).toBe(`> Passage 5\n\n谁来决定？\n\n> ${CHINESE}\n\nAgreed\n\nGo ahead`);
});

test("the button and the comment box stay on the screen at every edge", async ({ page }) => {
  const text = PASSAGES[5];
  // The first and last words of the first line are at the screen's sides.
  const lineEnd = await passage(page, 5).evaluate((element) => {
    const node = element.firstChild as Text;
    const range = document.createRange();
    const top = (at: number) => { range.setStart(node, at); range.setEnd(node, at + 1); return range.getBoundingClientRect().top; };
    let at = 0;
    while (top(at + 1) === top(0)) at += 1;
    return at;
  });
  for (const block of ["start", "end"] as const) {
    for (const [from, to] of [[0, 2], [lineEnd - 3, lineEnd], [0, text.length]]) {
      await scrollTo(passage(page, 5), block);
      await select(passage(page, 5), from, to);
      await expect(button(page)).toBeVisible();
      await reachable(button(page));
      const passageBox = await selectedBox(page);
      expect((await button(page).boundingBox())!.y).toBeGreaterThan(passageBox.bottom);
      await button(page).tap();
      await expect(comment(page)).toBeFocused();
      await reachable(page.locator(".quote-comment"));
      // The passage stays in view beside its comment.
      const box = (await page.locator(".quote-comment").boundingBox())!;
      expect(box.y + box.height <= passageBox.top || box.y >= passageBox.bottom).toBe(true);
      // A tap elsewhere puts it away.
      await page.locator(".conversation-crumb").tap();
      await expect(comment(page)).toHaveCount(0);
    }
  }
});

test("a tap that clears the selection before its click still opens the comment", async ({ page }) => {
  await scrollTo(passage(page, 5), "center");
  await select(passage(page, 5));
  await expect(button(page)).toBeVisible();
  // As iOS does, between the touch and the click.
  await page.evaluate(() => document.addEventListener("touchend", () => window.getSelection()!.removeAllRanges(), { once: true }));
  await button(page).tap();
  await expect(comment(page)).toBeFocused();
  await page.getByRole("button", { name: "Add", exact: true }).tap();
  await expect(page.locator(".composer-quote blockquote")).toHaveText(PASSAGES[5]);
});

test("the button returns after a scroll, and goes with the selection", async ({ page }) => {
  await scrollTo(passage(page, 5), "center");
  await select(passage(page, 5));
  await expect(button(page)).toBeVisible();
  const before = (await button(page).boundingBox())!.y;
  await page.locator(".messages").evaluate((thread) => { thread.scrollTop += 80; });
  await expect(button(page)).toBeHidden();
  await expect(button(page)).toBeVisible();
  expect(before - (await button(page).boundingBox())!.y).toBeCloseTo(80, 0);

  // Out of view there is nothing to point at.
  await page.locator(".messages").evaluate((thread) => { thread.scrollTop = thread.scrollHeight; });
  await page.waitForTimeout(600);
  await expect(button(page)).toBeHidden();
  await scrollTo(passage(page, 5), "center");
  await expect(button(page)).toBeVisible();

  await page.evaluate(() => window.getSelection()!.removeAllRanges());
  await expect(button(page)).toBeHidden();
  // Text outside a message offers nothing.
  await select(page.locator(".composer-footnote"));
  await page.waitForTimeout(600);
  await expect(button(page)).toBeHidden();
});

test("the comment box stays above the keyboard, and a tap on plain text closes it", async ({ page }) => {
  await scrollTo(passage(page, 5), "end");
  await select(passage(page, 5));
  await button(page).tap();
  await expect(comment(page)).toBeFocused();
  // iOS shrinks only the visual viewport; no emulator raises a keyboard.
  await page.evaluate(() => {
    Object.defineProperty(window.visualViewport!, "height", { configurable: true, value: 440 });
    window.visualViewport!.dispatchEvent(new Event("resize"));
  });
  const bottom = async () => { const box = (await page.locator(".quote-comment").boundingBox())!; return box.y + box.height; };
  await expect.poll(bottom).toBeLessThanOrEqual(440);
  // It grows upward from there as the comment does.
  await comment(page).fill("one\ntwo\nthree\nfour");
  await expect.poll(bottom).toBeLessThanOrEqual(440);

  // iOS sends pointer events, but no mouse events, for a tap on plain text.
  await passage(page, 5).dispatchEvent("pointerup", { pointerType: "touch", bubbles: true });
  await expect(comment(page)).toHaveCount(0);
});

test("a mouse on a touch screen gets the button on release, above the passage", async ({ page }) => {
  await scrollTo(passage(page, 5), "center");
  await passage(page, 5).dispatchEvent("pointerdown", { pointerType: "mouse", bubbles: true });
  await select(passage(page, 5));
  await page.waitForTimeout(600);
  await expect(button(page)).toBeHidden();
  await passage(page, 5).dispatchEvent("mouseup", { bubbles: true });
  await expect(button(page)).toBeVisible();
  const box = (await button(page).boundingBox())!;
  expect(box.y + box.height).toBeLessThan((await selectedBox(page)).top);
});
