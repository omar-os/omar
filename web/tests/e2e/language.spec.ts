import { expect, test } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

type FakeServe = { close(): Promise<void> };
let fake: FakeServe;

test.beforeEach(async () => {
  fake = (await startFakeServe({
    port: FAKE_SERVE_PORT,
    chatMessages: [{ role: "operator", text: "Plan the release" }, { role: "assistant", text: "Here is the plan." }],
  })) as FakeServe;
});
test.afterEach(async () => {
  await fake.close();
});

test("choosing 中文 translates the chrome at once and is remembered across reloads", async ({ page }) => {
  await page.goto("/");
  await expect(page.locator(".messages")).toContainText("Here is the plan.");
  await expect(page.locator("html")).toHaveAttribute("lang", "en");
  await expect(page.getByRole("textbox", { name: "Describe a workflow" })).toBeVisible();

  await page.getByRole("button", { name: "Settings" }).click();
  await expect(page.getByRole("menuitemradio", { name: "English" })).toHaveAttribute("aria-checked", "true");
  await page.getByRole("menuitemradio", { name: "中文" }).click();

  // No reload: the chrome changes in place, and what was said does not.
  await expect(page.getByRole("textbox", { name: "描述工作流" })).toBeVisible();
  await expect(page.getByRole("button", { name: "设置" })).toBeVisible();
  await expect(page.locator(".messages")).toContainText("Here is the plan.");
  await expect(page.locator("html")).toHaveAttribute("lang", "zh-CN");
  expect(await page.evaluate(() => localStorage.getItem("omar.language"))).toBe("zh");

  await page.reload();
  await expect(page.getByRole("textbox", { name: "描述工作流" })).toBeVisible();
  await expect(page.locator("html")).toHaveAttribute("lang", "zh-CN");

  await page.getByRole("button", { name: "设置" }).click();
  await expect(page.getByRole("menuitemradio", { name: "中文" })).toHaveAttribute("aria-checked", "true");
  await page.getByRole("menuitemradio", { name: "English" }).click();
  await expect(page.getByRole("textbox", { name: "Describe a workflow" })).toBeVisible();
  await expect(page.locator("html")).toHaveAttribute("lang", "en");
});

test.describe("a browser that prefers Chinese", () => {
  test.use({ locale: "zh-CN" });

  test("starts in 中文 until English is chosen", async ({ page }) => {
    await page.goto("/");
    await expect(page.getByRole("textbox", { name: "描述工作流" })).toBeVisible();
    await expect(page.locator("html")).toHaveAttribute("lang", "zh-CN");
    await page.getByRole("button", { name: "设置" }).click();
    await page.getByRole("menuitemradio", { name: "English" }).click();
    await page.reload();
    await expect(page.getByRole("textbox", { name: "Describe a workflow" })).toBeVisible();
  });
});
