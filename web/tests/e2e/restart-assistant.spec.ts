import { expect, test, type Page } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe, UNDELIVERABLE_MARKER } from "../fake-serve.mjs";

type FakeServe = { restarts: number; failRestart(why: string): void; stopAssistant(): void; slowRestart(): void; releaseRestart(): void; loseTurn(): void; say(role: string, text: string): void; close(): Promise<void> };
let fake: FakeServe;

test.beforeEach(async () => {
  fake = (await startFakeServe({ port: FAKE_SERVE_PORT, stepMs: 60_000 })) as FakeServe;
});
test.afterEach(async () => {
  await fake.close();
});

async function send(page: Page, text: string) {
  await page.getByLabel("Describe a workflow").fill(text);
  await page.getByLabel("Draft workflow").click();
}
const ask = (page: Page) => page.getByRole("alertdialog", { name: "Restart assistant" });
async function askFromMenu(page: Page) {
  await page.getByRole("button", { name: /Codex/ }).click();
  await page.getByRole("menuitem", { name: "Restart assistant" }).click();
  await expect(ask(page)).toBeVisible();
}

for (const [name, viewport] of [
  ["desktop", { width: 1280, height: 800 }],
  ["a 390px phone", { width: 390, height: 844 }],
] as const) {
  test.describe(name, () => {
    test.use({ viewport, hasTouch: viewport.width < 760 });

    test("a stuck turn is interrupted only after asking, and the chat is kept", async ({ page }) => {
      await page.goto("/");
      await send(page, "Review the release plan");
      await expect(page.locator(".messages .waiting")).toBeVisible();
      await askFromMenu(page);
      await expect(ask(page)).toContainText("interrupts it");
      // Esc puts the question away and leaves the turn alone.
      await page.keyboard.press("Escape");
      await expect(ask(page)).toHaveCount(0);
      await expect(page.locator(".messages .waiting")).toBeVisible();
      await askFromMenu(page);
      await ask(page).getByRole("button", { name: "Cancel" }).click();
      expect(fake.restarts).toBe(0);

      await askFromMenu(page);
      for (const button of await ask(page).getByRole("button").all()) {
        await expect(button).toBeInViewport({ ratio: 1 });
        if (viewport.width < 760) expect((await button.boundingBox())!.height).toBeGreaterThanOrEqual(44);
      }
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(viewport.width);
      await ask(page).getByRole("button", { name: "Restart", exact: true }).click();
      await expect(page.locator(".turn-interrupted")).toContainText("the assistant was restarted");
      await expect(page.locator(".messages .waiting")).toHaveCount(0);
      await expect(page.locator(".messages")).toContainText("Review the release plan");
      expect(fake.restarts).toBe(1);
    });

    test("a message that finds no assistant says why and offers Restart", async ({ page }) => {
      await page.goto("/");
      await send(page, UNDELIVERABLE_MARKER);
      const error = page.locator(".connection-error");
      await expect(error).toContainText("the disk is full");
      const restart = error.getByRole("button", { name: "Restart assistant" });
      await expect(restart).toBeInViewport({ ratio: 1 });
      if (viewport.width < 760) expect((await restart.boundingBox())!.height).toBeGreaterThanOrEqual(44);
      // Still broken: the new reason, and Restart again.
      fake.failRestart("claude exited (status 1): still full");
      await restart.click();
      await expect(error).toContainText("still full");
      fake.failRestart("");
      await restart.click();
      await expect(error).toHaveCount(0);
      expect(fake.restarts).toBe(1);
    });

    test("a turn whose assistant exits says why and offers Restart", async ({ page }) => {
      await page.goto("/");
      await send(page, "Review the release plan");
      await expect(page.locator(".messages .waiting")).toBeVisible();
      fake.stopAssistant();
      await expect(page.locator(".messages")).toContainText("the sign-in has expired");
      await expect(page.locator(".messages .waiting")).toHaveCount(0);
      const restart = page.locator(".messages").getByRole("button", { name: "Restart assistant" });
      await expect(restart).toBeInViewport({ ratio: 1 });
      if (viewport.width < 760) expect((await restart.boundingBox())!.height).toBeGreaterThanOrEqual(44);
      await restart.click();
      await expect.poll(() => fake.restarts).toBe(1);
      // Once something was sent since, it is not the way on any more.
      await send(page, "Review the release plan again");
      await expect(restart).toHaveCount(0);
    });

    test("a message sent while restarting is still waited on", async ({ page }) => {
      await page.goto("/");
      await send(page, "Review the release plan");
      await askFromMenu(page);
      fake.slowRestart();
      await ask(page).getByRole("button", { name: "Restart", exact: true }).click();
      await expect(page.locator(".turn-interrupted")).toBeVisible();
      await expect(page.locator(".messages .waiting")).toHaveCount(0);
      // Not recorded as busy yet when the restart answers.
      await send(page, "And the budget");
      await expect(page.locator(".messages .waiting")).toBeVisible();
      fake.loseTurn();
      fake.releaseRestart();
      await expect(page.getByText("Restarting the assistant…")).toHaveCount(0);
      await expect(page.locator(".messages .waiting")).toBeVisible();
    });

    test("the key that opens the question does not answer it", async ({ page }) => {
      await page.goto("/");
      await page.getByRole("button", { name: /Codex/ }).click();
      await page.getByRole("menuitem", { name: "Restart assistant" }).focus();
      await page.keyboard.press("Enter");
      await expect(ask(page).getByRole("button", { name: "Cancel" })).toBeFocused();
      await page.keyboard.press("Enter");
      await expect(ask(page)).toHaveCount(0);
      expect(fake.restarts).toBe(0);
    });

    test("a turn lost with the terminal stops waiting once restarted", async ({ page }) => {
      await page.goto("/");
      await send(page, "Review the release plan");
      await expect(page.locator(".messages .waiting")).toBeVisible();
      await send(page, UNDELIVERABLE_MARKER);
      await page.locator(".connection-error").getByRole("button", { name: "Restart assistant" }).click();
      fake.loseTurn();
      await ask(page).getByRole("button", { name: "Restart", exact: true }).click();
      await expect(page.locator(".messages .waiting")).toHaveCount(0);
      await expect(page.locator(".turn-interrupted")).toHaveCount(0);
    });
  });
}
