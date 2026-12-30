import { expect, test, type Page } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

type FakeServe = { close(): Promise<void> };
let fake: FakeServe;

test.beforeEach(async () => {
  fake = (await startFakeServe({ port: FAKE_SERVE_PORT })) as FakeServe;
});
test.afterEach(async () => {
  await fake.close();
});

async function propose(page: Page) {
  await page.goto("/");
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await page.getByLabel("Describe a workflow").fill("The planner");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator('[aria-label="Deploy design"]')).toBeAttached();
}

const panes = (page: Page) => page.getByRole("navigation", { name: "Panes" });

async function noHorizontalScroll(page: Page) {
  const width = page.viewportSize()!.width;
  expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(width);
}

test.describe("phone", () => {
  test.use({ viewport: { width: 375, height: 812 }, hasTouch: true, isMobile: true });

  test("panes switch from a tab bar, each filling the screen", async ({ page }) => {
    await propose(page);
    const nav = panes(page);
    await expect(nav).toBeInViewport();
    // The proposal waits in the workflow pane, so its tab says so.
    await expect(nav.getByRole("button", { name: /^Workflow\W*ready to run$/ })).toBeVisible();
    await expect(page.getByLabel("Draft workflow")).toBeInViewport();
    await expect(page.locator(".diagram-panel")).toBeHidden();
    await noHorizontalScroll(page);

    await nav.getByRole("button", { name: /^Workflow/ }).click();
    await expect(page.getByRole("button", { name: "Deploy", exact: true })).toBeInViewport();
    await expect(page.locator(".builder-panel")).toBeHidden();
    const canvas = await page.locator(".diagram-panel").boundingBox();
    expect(canvas!.height).toBeGreaterThan(500);
    await noHorizontalScroll(page);

    await nav.getByRole("button", { name: "Source" }).click();
    await expect(page.locator(".inspector-panel .cm-content")).toBeInViewport();
    await expect(page.locator(".diagram-panel")).toBeHidden();
    await noHorizontalScroll(page);

    // Fingers need ~44px; iOS zooms into fields set under 16px.
    for (const button of await nav.getByRole("button").all()) {
      expect((await button.boundingBox())!.height).toBeGreaterThanOrEqual(44);
    }
    await nav.getByRole("button", { name: "Chat" }).click();
    await expect(page.getByLabel("Describe a workflow")).toHaveCSS("font-size", "16px");
    await expect(page.getByRole("button", { name: "Draft workflow" })).toHaveCSS("min-height", "44px");
  });

  test("a refused deploy brings the conversation, where the error is, forward", async ({ page }) => {
    await propose(page);
    await panes(page).getByRole("button", { name: /^Workflow/ }).click();
    await page.route("**/v1/runs", (route) =>
      route.request().method() === "POST" ? route.fulfill({ status: 400, json: { error: "missing input 'flow.request'" } }) : route.fallback(),
    );
    await page.getByRole("button", { name: "Deploy", exact: true }).click();
    await page.getByRole("button", { name: "Confirm deploy" }).click();
    await expect(page.getByRole("alert").filter({ hasText: "missing input 'flow.request'" })).toBeInViewport();
    await expect(panes(page).getByRole("button", { name: "Chat" })).toHaveAttribute("aria-pressed", "true");
  });

  test("tapping send sends, without the image picker or a layout shift taking the tap", async ({ page }) => {
    await page.goto("/");
    const composer = page.getByLabel("Describe a workflow");
    await composer.fill("Review the release plan");
    await composer.focus();
    const send = (await page.getByLabel("Draft workflow").boundingBox())!;
    const attach = (await page.locator(".attach-button").boundingBox())!;
    expect(send.x - (attach.x + attach.width)).toBeGreaterThanOrEqual(12);
    // Nothing of the image picker reaches over the send button.
    const hits = await page.evaluate(({ x, y, width, height }) => {
      const owners: string[] = [];
      for (let dx = 1; dx < width; dx += 4) {
        for (let dy = 1; dy < height; dy += 4) {
          owners.push(document.elementFromPoint(x + dx, y + dy)?.closest("button, label")?.className ?? "none");
        }
      }
      return [...new Set(owners)];
    }, send);
    // "none" is the rounded corners.
    expect(hits.filter((owner) => owner !== "none")).toEqual(["send-button"]);
    let chooser = false;
    page.on("filechooser", () => { chooser = true; });
    // The composer keeps focus until the click lands, so the keyboard and pane
    // tabs stay put mid-tap; the send button is still under the finger then.
    await page.evaluate(() => {
      const send = document.querySelector(".send-button")!;
      document.querySelector(".prompt-box textarea")!.addEventListener("blur", () => {
        (window as unknown as { blurOnSend: boolean }).blurOnSend = document.activeElement !== send && !!(window as unknown as { clicked?: boolean }).clicked;
      });
      send.addEventListener("click", () => { (window as unknown as { clicked: boolean }).clicked = true; }, { capture: true });
    });
    await page.touchscreen.tap(send.x + send.width / 2, send.y + send.height / 2);
    await expect(page.locator(".messages")).toContainText("Which agent should own");
    expect(chooser).toBe(false);
    expect(await page.evaluate(() => (window as unknown as { blurOnSend?: boolean }).blurOnSend)).toBe(true);
  });

  test("Enter is a new line on a touch screen; the Send button sends", async ({ page }) => {
    await page.goto("/");
    const composer = page.getByLabel("Describe a workflow");
    await composer.fill("Review the release plan");
    await composer.press("Enter");
    await composer.pressSequentially("for the team");
    await expect(composer).toHaveValue("Review the release plan\nfor the team");
    await expect(page.locator(".message.operator")).toHaveCount(0);
    // The on-screen keyboard shows a return key, not a send key.
    await expect(composer).toHaveAttribute("enterkeyhint", "enter");
    await page.getByLabel("Draft workflow").tap();
    await expect(page.locator(".messages")).toContainText("Which agent should own");
    await expect(composer).toHaveValue("");
  });

  test("opening the workflow drawer leaves the search box alone, so no keyboard pops up", async ({ page }) => {
    await page.goto("/");
    const toggle = page.getByRole("button", { name: "Open chat history" });
    const box = (await toggle.boundingBox())!;
    expect(box.width).toBeGreaterThanOrEqual(44);
    expect(box.height).toBeGreaterThanOrEqual(44);
    await toggle.tap();
    const drawer = page.getByRole("dialog", { name: "Chat history" });
    await expect(drawer.getByRole("list", { name: "Saved chats" })).toBeVisible();
    // Focus is in the drawer, as a modal needs, but on no field.
    await expect.poll(() => page.evaluate(() => document.activeElement?.className)).toBe("history-content");
    await expect(drawer.getByLabel("Search workflows")).not.toBeFocused();
    // Searching is a tap away, and Tab still walks the drawer's controls.
    await expect(drawer.getByRole("button", { name: "New workflow", exact: true })).toBeEnabled();
    await page.keyboard.press("Tab");
    await expect(drawer.getByRole("button", { name: "New workflow", exact: true })).toBeFocused();
    await drawer.getByLabel("Search workflows").tap();
    await expect(drawer.getByLabel("Search workflows")).toBeFocused();
    await page.keyboard.press("Escape");
    await expect(drawer).toBeHidden();
    await expect(toggle).toBeFocused();
  });

  test("two fingers pinch the diagram", async ({ page }) => {
    await propose(page);
    await panes(page).getByRole("button", { name: /^Workflow/ }).click();
    const canvas = page.getByRole("group", { name: /Live topology diagram/ });
    const layer = canvas.locator(":scope > g").first();
    await expect(layer).toHaveAttribute("transform", /scale/);
    const scale = async () => Number((await layer.getAttribute("transform"))!.match(/scale\(([\d.]+)\)/)![1]);
    const before = await scale();
    const box = (await canvas.boundingBox())!;
    const cx = box.x + box.width / 2;
    const cy = box.y + box.height / 2;
    const touch = await page.context().newCDPSession(page);
    const points = (spread: number) => [
      { x: cx - spread, y: cy, id: 0 },
      { x: cx + spread, y: cy, id: 1 },
    ];
    await touch.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: points(30) });
    for (const spread of [45, 60, 75, 90]) {
      await touch.send("Input.dispatchTouchEvent", { type: "touchMove", touchPoints: points(spread) });
    }
    await touch.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
    await expect.poll(scale).toBeGreaterThan(before * 2);
  });
});

// A phone on its side: little height, and less with the keyboard up.
for (const [width, height] of [[844, 390], [667, 375]] as const) {
  test.describe(`phone landscape ${width}x${height}`, () => {
    test.use({ viewport: { width, height }, hasTouch: true, isMobile: true });

    test("the thread, composer and popovers fit, keyboard up or not", async ({ page }) => {
      await propose(page);
      await noHorizontalScroll(page);
      const composer = page.getByLabel("Describe a workflow");
      const send = page.getByLabel("Draft workflow");
      const box = page.locator(".prompt-box");
      const thread = page.locator(".messages");
      // The composer leaves the thread at least half the screen.
      expect((await box.boundingBox())!.height).toBeLessThanOrEqual(height * 0.5);
      expect((await send.boundingBox())!.height).toBeGreaterThanOrEqual(44);

      // Popovers fit the screen and the chat column they open from.
      const column = (await page.locator(".builder-panel").boundingBox())!;
      for (const [trigger, popover] of [
        [page.getByRole("button", { name: /^Agents/ }), page.getByRole("dialog", { name: "Agents" })],
        [page.getByRole("button", { name: /^Assistant:/ }), page.getByRole("menu")],
      ] as const) {
        await trigger.tap();
        const shown = (await popover.boundingBox())!;
        expect(shown.x).toBeGreaterThanOrEqual(column.x);
        expect(shown.x + shown.width).toBeLessThanOrEqual(column.x + column.width);
        expect(shown.y).toBeGreaterThanOrEqual(0);
        await trigger.tap();
        await expect(popover).toBeHidden();
      }

      // The keyboard up, as Android resizes the page for it: about half the
      // height is left, and the thread keeps some of it.
      await composer.tap();
      await composer.fill("one\ntwo\nthree\nfour\nfive\nsix\nseven\neight");
      await page.setViewportSize({ width, height: Math.round(height / 2) });
      await expect.poll(async () => (await box.boundingBox())!.height).toBeLessThanOrEqual(height / 4);
      await expect(send).toBeInViewport();
      await expect(thread).toBeInViewport();
      expect((await thread.boundingBox())!.height).toBeGreaterThanOrEqual(height / 4 - 20);
      await noHorizontalScroll(page);
      await page.setViewportSize({ width, height });
      await composer.blur();

      for (const name of [/^Workflow/, "Source"]) {
        await panes(page).getByRole("button", { name }).tap();
        await noHorizontalScroll(page);
      }
      // The canvas keeps a usable share of the screen.
      await panes(page).getByRole("button", { name: /^Workflow/ }).tap();
      const canvas = (await page.getByRole("group", { name: /Live topology diagram/ }).boundingBox())!;
      expect(canvas.height).toBeGreaterThanOrEqual(height * 0.33);
    });
  });
}

test.describe("tablet", () => {
  test.use({ viewport: { width: 768, height: 1024 }, hasTouch: true, isMobile: true });

  test("the conversation stays beside the source, which was unreachable below 1100px", async ({ page }) => {
    await propose(page);
    const nav = panes(page);
    await expect(nav.getByRole("button", { name: "Chat" })).toHaveCount(0);
    await nav.getByRole("button", { name: "Source" }).click();
    await expect(page.locator(".inspector-panel .cm-content")).toBeInViewport();
    await expect(page.getByLabel("Draft workflow")).toBeInViewport();
    await noHorizontalScroll(page);
  });
});

test("desktop keeps its resizable columns and no tab bar", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await propose(page);
  await expect(panes(page)).toHaveCount(0);
  await expect(page.locator(".workspace")).toHaveAttribute("style", /grid-template-columns/);
  await expect(page.locator(".diagram-panel")).toBeVisible();
});

test("showing the desktop workflow list does not focus its search box", async ({ page }) => {
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto("/");
  const history = page.getByRole("complementary", { name: "Chat history" });
  await expect(history.getByRole("list", { name: "Saved chats" })).toBeVisible();
  await expect(history.getByLabel("Search workflows")).not.toBeFocused();
  const divider = page.getByRole("separator", { name: "the workflow list" });
  await divider.hover();
  await divider.getByRole("button", { name: "Hide the workflow list" }).click();
  await expect(history).toHaveCount(0);
  await page.getByRole("button", { name: "Show the workflow list" }).click();
  await expect(history.getByRole("list", { name: "Saved chats" })).toBeVisible();
  await expect(history.getByLabel("Search workflows")).not.toBeFocused();
});
