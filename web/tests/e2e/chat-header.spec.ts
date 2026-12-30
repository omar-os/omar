import { expect, test, type Locator, type Page } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

type FakeServe = { close(): Promise<void> };
let fake: FakeServe;

// Long enough for "Jump to latest" to travel several screens.
const PARAGRAPH = "The release checklist covers the build, the changelog, the migration notes and the rollback plan. ".repeat(4);
const MESSAGES = Array.from({ length: 40 }, (_, n) => ({
  role: n % 2 ? "assistant" : "operator",
  text: `Message ${n + 1}. ${PARAGRAPH}\n\n${PARAGRAPH}`,
}));

test.beforeEach(async () => {
  fake = (await startFakeServe({ port: FAKE_SERVE_PORT, chatMessages: MESSAGES })) as FakeServe;
});
test.afterEach(async () => {
  await fake.close();
});

const thread = (page: Page) => page.locator(".messages");
const gapBelow = (page: Page) => thread(page).evaluate((box) => box.scrollHeight - box.scrollTop - box.clientHeight);

/** Opens the chat and scrolls well up from its newest message. */
async function readOlder(page: Page) {
  await page.goto("/");
  await expect(thread(page)).toContainText("Message 40.");
  // Older pages come in as the thread nears its top.
  await expect.poll(async () => {
    await thread(page).evaluate((box) => { box.scrollTop = 0; });
    return thread(page).getByText("Message 1.", { exact: false }).count();
  }, { timeout: 15_000 }).toBe(1);
  await thread(page).evaluate((box) => { box.scrollTop = box.scrollHeight / 3; });
  await expect(page.getByRole("button", { name: "Jump to latest" })).toBeVisible();
}

/** Clicks "Jump to latest" and records the thread's scrollTop on every frame for a second. */
function jumpAndSample(page: Page) {
  return thread(page).evaluate(async (box) => {
    const samples = [box.scrollTop];
    (document.querySelector(".jump-latest") as HTMLButtonElement).click();
    const atClick = box.scrollHeight - box.scrollTop - box.clientHeight;
    const until = performance.now() + 1000;
    while (performance.now() < until) {
      await new Promise(requestAnimationFrame);
      samples.push(box.scrollTop);
    }
    return { atClick, samples };
  });
}

test("Jump to latest glides to the bottom over several frames", async ({ page }) => {
  await readOlder(page);
  const { atClick, samples } = await jumpAndSample(page);
  // Not there in one step: still short of the bottom right after the click…
  expect(atClick).toBeGreaterThan(20);
  // …but moving through several positions, each further down, decelerating.
  const moves = samples.slice(1).filter((top, n) => top !== samples[n]);
  expect(moves.length).toBeGreaterThanOrEqual(5);
  for (let n = 1; n < samples.length; n += 1) expect(samples[n]).toBeGreaterThanOrEqual(samples[n - 1] - 1);
  expect(await gapBelow(page)).toBeLessThan(2);
  await expect(page.getByRole("button", { name: "Jump to latest" })).toBeHidden();
  await expect(thread(page).getByText("Message 40.", { exact: false })).toBeInViewport();
});

test("a far jump starts a screen above the bottom, so the glide stays short", async ({ page }) => {
  await readOlder(page);
  await thread(page).evaluate((box) => { box.scrollTop = 0; });
  await expect(page.getByRole("button", { name: "Jump to latest" })).toBeVisible();
  const { atClick } = await jumpAndSample(page);
  const height = await thread(page).evaluate((box) => box.clientHeight);
  // The click puts the thread a screen above its end; the glide does the rest.
  expect(atClick).toBeLessThanOrEqual(height + 2);
  expect(atClick).toBeGreaterThan(height / 2);
  expect(await gapBelow(page)).toBeLessThan(2);
});

test("with reduced motion, Jump to latest lands at once", async ({ page }) => {
  await page.emulateMedia({ reducedMotion: "reduce" });
  await readOlder(page);
  const { atClick } = await jumpAndSample(page);
  expect(atClick).toBeLessThan(2);
});

test("the operator's wheel stops the glide where it is", async ({ page }) => {
  await readOlder(page);
  const stopped = await thread(page).evaluate(async (box) => {
    (document.querySelector(".jump-latest") as HTMLButtonElement).click();
    await new Promise(requestAnimationFrame);
    await new Promise(requestAnimationFrame);
    box.dispatchEvent(new WheelEvent("wheel", { deltaY: -100 }));
    const top = box.scrollTop;
    await new Promise((resolve) => setTimeout(resolve, 700));
    return { moved: box.scrollTop - top, gap: box.scrollHeight - box.scrollTop - box.clientHeight };
  });
  expect(stopped.moved).toBe(0);
  expect(stopped.gap).toBeGreaterThan(20);
});

/** The colour an element shows: its own background, or the first one behind it. */
const shownBackground = (locator: Locator) => locator.evaluate((element) => {
  for (let node: Element | null = element; node; node = node.parentElement) {
    const color = getComputedStyle(node).backgroundColor;
    if (color !== "rgba(0, 0, 0, 0)" && color !== "transparent") return color;
  }
  return "";
});

const VIEWS = [
  { name: "desktop", use: { viewport: { width: 1280, height: 800 } } },
  {
    name: "phone",
    use: {
      viewport: { width: 390, height: 844 },
      hasTouch: true,
      isMobile: true,
      userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1",
    },
  },
];

for (const view of VIEWS) {
  for (const theme of ["dark", "light"]) {
    test.describe(`${view.name} ${theme}`, () => {
      test.use(view.use);

      test("header icon buttons sit on the bar: no border, the bar's background", async ({ page }) => {
        if (theme === "light") await page.addInitScript(() => localStorage.setItem("omar.theme", "light"));
        await page.goto("/");
        await expect(thread(page)).toContainText("Message 40.");
        const header = page.locator(".conversation-header");
        const buttons = header.locator(".history-button, .settings-trigger, .conversation-fold");
        await expect(buttons.first()).toBeVisible();
        if (view.name === "phone") await expect(header.getByRole("button", { name: "Open chat history" })).toBeVisible();
        const bar = await shownBackground(header);
        for (const button of await buttons.all()) {
          const style = await button.evaluate((element) => {
            const css = getComputedStyle(element);
            return { border: css.borderTopWidth, borderStyle: css.borderTopStyle, focusRing: element.matches(":focus-visible") };
          });
          expect(style.border).toBe("0px");
          expect(style.borderStyle).toBe("none");
          expect(await shownBackground(button)).toBe(bar);
          // No ring on load, or after a tap.
          expect(style.focusRing).toBe(false);
          if (view.name === "phone") {
            const box = (await button.boundingBox())!;
            expect(box.width).toBeGreaterThanOrEqual(44);
            expect(box.height).toBeGreaterThanOrEqual(44);
          }
        }
      });
    });
  }
}

test("a header button tints under the pointer, and rings only for keyboard focus", async ({ page }) => {
  await page.setViewportSize({ width: 1280, height: 800 });
  await page.goto("/");
  await expect(thread(page)).toContainText("Message 40.");
  const settings = page.getByRole("button", { name: "Settings" });
  const look = () => settings.evaluate((element) => {
    const css = getComputedStyle(element);
    return { background: css.backgroundColor, outline: css.outlineStyle };
  });
  expect((await look()).background).toBe("rgba(0, 0, 0, 0)");
  await settings.hover();
  await expect.poll(async () => (await look()).background).not.toBe("rgba(0, 0, 0, 0)");
  // A click opens the menu with no ring; Tab back onto the button draws one.
  await settings.click();
  expect((await look()).outline).toBe("none");
  await page.keyboard.press("Escape");
  await page.keyboard.press("Shift+Tab");
  await page.keyboard.press("Tab");
  await expect(settings).toBeFocused();
  expect((await look()).outline).not.toBe("none");
});
