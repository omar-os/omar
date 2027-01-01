import { expect, test, type Page } from "@playwright/test";
import { mkdtemp, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

type FakeServe = { url: string; agentToken: string; close(): Promise<void> };
let fake: FakeServe;

test.beforeEach(async ({ page }) => {
  fake = (await startFakeServe({ port: FAKE_SERVE_PORT, chatMessages: [{ role: "operator", text: "Chart it" }] })) as FakeServe;
  await page.goto("/");
  await expect(page.locator(".messages")).toContainText("Chart it");
});
test.afterEach(async () => { await fake.close(); });

/** An image of `type`, drawn by the browser. */
async function draw(page: Page, width: number, height: number, type = "image/png") {
  const url = await page.evaluate(([width, height, type]) => {
    const canvas = Object.assign(document.createElement("canvas"), { width, height });
    const context = canvas.getContext("2d")!;
    context.fillStyle = "#4fa8e8";
    context.fillRect(0, 0, width, height);
    return canvas.toDataURL(type);
  }, [width, height, type] as const);
  expect(url).toContain(type);
  return Buffer.from(url.split(",")[1], "base64");
}

/** The assistant's reply `text` with `files` attached. */
async function reply(page: Page, text: string, files: Record<string, Buffer | string>) {
  const dir = await mkdtemp(join(tmpdir(), "omar-images-"));
  const paths = Object.keys(files).map((name) => join(dir, name));
  await Promise.all(Object.values(files).map((bytes, index) => writeFile(paths[index], bytes)));
  const sent = await page.request.post(`${fake.url}/v1/agent/reply`, { data: { token: fake.agentToken, text, files: paths } });
  expect(sent.status()).toBe(202);
  const message = page.locator(".message.assistant").filter({ hasText: text.split("\n")[0] });
  await expect(message).toBeVisible();
  return message;
}

const GIF = Buffer.from("R0lGODlhAQABAIAAAAAAAP///yH5BAEAAAAALAAAAAABAAEAAAIBRAA7", "base64");

test("images show where the reply places them, other files as banners", async ({ page }) => {
  const chart = await draw(page, 2000, 1000);
  const message = await reply(page, "Results:\n\n![Build times](file:chart.png)\n\nand [the photo](file:photo.jpeg) too.", {
    "chart.png": chart,
    "photo.jpeg": await draw(page, 300, 1500, "image/jpeg"),
    "last.webp": await draw(page, 80, 60, "image/webp"),
    "dot.gif": GIF,
    "logo.svg": "<svg xmlns='http://www.w3.org/2000/svg'/>",
    "plan.pdf": "%PDF-1.4\n",
    "broken.png": "not an image",
  });
  const images = message.locator(".chat-image img");
  await expect(images).toHaveCount(4);
  for (const image of await images.all()) {
    await image.scrollIntoViewIfNeeded();
    await expect.poll(() => image.evaluate((img: HTMLImageElement) => img.naturalWidth)).toBeGreaterThan(0);
  }
  await expect(message.getByRole("group", { name: /^File / })).toHaveCount(3);
  for (const name of ["logo.svg", "plan.pdf", "broken.png"]) await expect(message.getByRole("group", { name: `File ${name}` })).toBeVisible();

  // The caption names the first; the rest go by file name. Placed ones stand in the text.
  expect(await images.evaluateAll((all) => all.map((img) => (img as HTMLImageElement).alt))).toEqual(["Build times", "photo.jpeg", "last.webp", "dot.gif"]);
  await expect(message.locator(".message-body > p").nth(1).locator("img")).toHaveAttribute("alt", "Build times");
  await expect(message.locator(".message-body > p").nth(2).locator("img")).toHaveAttribute("alt", "photo.jpeg");

  // Within the column and a moderate height, in proportion.
  const column = (await message.locator(".message-body").boundingBox())!;
  const wide = (await images.nth(0).boundingBox())!;
  expect(wide.width).toBeLessThanOrEqual(column.width);
  expect(wide.width / wide.height).toBeCloseTo(2, 1);
  const tall = (await images.nth(1).boundingBox())!;
  expect(tall.height).toBeLessThanOrEqual(360);
  expect(tall.height / tall.width).toBeCloseTo(5, 1);
});

test("the pop-up enlarges the image, downloads it, and closes three ways back to it", async ({ page }) => {
  const chart = await draw(page, 2000, 1000);
  const message = await reply(page, "Results:\n\n![Build times](file:chart.png)", { "chart.png": chart });
  const image = message.getByRole("button", { name: "Enlarge Build times" });
  const popup = page.getByRole("dialog", { name: "Build times" });
  const shown = (await image.boundingBox())!;

  await image.click();
  const large = (await popup.getByRole("img").boundingBox())!;
  expect(large.width).toBeGreaterThan(shown.width);
  expect(large.width / large.height).toBeCloseTo(2, 1);
  await expect(popup.getByRole("img")).toBeInViewport({ ratio: 1 });
  const saved = page.waitForEvent("download");
  await popup.getByRole("link", { name: "Download chart.png" }).click();
  const download = await saved;
  expect(download.suggestedFilename()).toBe("chart.png");
  expect(await readFile(await download.path())).toEqual(chart);

  // Another message arriving leaves it open.
  await reply(page, "Anything else?", {});
  await expect(popup).toBeVisible();

  const closings = [
    () => popup.getByRole("button", { name: "Close" }).click(),
    // Esc after a click on the image, which takes the focus off the buttons.
    async () => { await popup.getByRole("img").click(); await page.keyboard.press("Escape"); },
    () => page.mouse.click(3, 3),
  ];
  for (const [index, close] of closings.entries()) {
    if (index > 0) await image.click();
    await expect(popup).toBeVisible();
    await close();
    await expect(popup).toHaveCount(0);
    await expect(image).toBeFocused();
  }
});

test("the second of two images opens by keyboard as itself, and gets the focus back", async ({ page }) => {
  const message = await reply(page, "Two:", { "one.png": await draw(page, 300, 200), "two.png": await draw(page, 200, 300) });
  const second = message.getByRole("button", { name: "Enlarge two.png" });
  await second.focus();
  await page.keyboard.press("Enter");
  const popup = page.getByRole("dialog", { name: "two.png" });
  await expect(popup.getByRole("img")).toHaveAttribute("src", (await second.locator("img").getAttribute("src"))!);
  // Close has the focus.
  await page.keyboard.press("Enter");
  await expect(popup).toHaveCount(0);
  await expect(second).toBeFocused();
});

test("an image inside a chat link enlarges and stays open, and the chat stays", async ({ page }) => {
  const message = await reply(page, "Results:\n\n[![Chart](file:chart.png)](?chat=another)", { "chart.png": await draw(page, 400, 200) });
  const before = page.url();
  const opened: string[] = [];
  page.on("request", (request) => { if (request.url().includes("another")) opened.push(request.url()); });
  await message.getByRole("button", { name: "Enlarge Chart" }).click();
  const popup = page.getByRole("dialog", { name: "Chart" });
  await expect(popup).toBeVisible();
  await reply(page, "Anything else?", {});
  await expect(popup).toBeVisible();
  await expect(message).toBeVisible();
  expect(page.url()).toBe(before);
  expect(opened).toEqual([]);
});

test("a new image does not push the end of the thread out of view", async ({ page }) => {
  const message = await reply(page, `${"Line\n\n".repeat(40)}![Chart](file:chart.png)\n\nThe end.`, { "chart.png": await draw(page, 800, 800) });
  await expect.poll(async () => (await message.locator(".chat-image img").boundingBox())!.height).toBeGreaterThan(300);
  await expect(message.getByText("The end.")).toBeInViewport({ ratio: 1 });
});

test("the pop-up takes Esc, so the assistant is not interrupted", async ({ page }) => {
  const message = await reply(page, "Results:", { "chart.png": await draw(page, 400, 200) });
  await message.getByRole("button", { name: "Enlarge chart.png" }).click();
  await page.evaluate(() => window.addEventListener("keydown", (event) => { document.body.dataset.escTaken = String(event.defaultPrevented); }));
  await page.keyboard.press("Escape");
  await expect(page.locator("body")).toHaveAttribute("data-esc-taken", "true");
  await expect(page.locator(".image-popup")).toHaveCount(0);
});

test("an image the operator sent opens in the same pop-up, not a new tab", async ({ page }) => {
  await page.getByLabel("Attach files").setInputFiles({ name: "shot.png", mimeType: "image/png", buffer: await draw(page, 900, 600) });
  await expect(page.locator(".composer-attachments li.uploading")).toHaveCount(0);
  await page.getByLabel("Describe a workflow").fill("What is this?");
  await page.keyboard.press("Enter");
  const image = page.locator(".message.operator").last().getByRole("button", { name: "Enlarge Attached image" });
  // The frame is as wide as the picture.
  await expect.poll(async () => (await image.locator("img").boundingBox())!.width).toBe(240);
  expect((await image.boundingBox())!.width).toBe(242);
  await image.click();
  const popup = page.getByRole("dialog", { name: "Attached image" });
  await expect(popup.getByRole("img")).toBeInViewport({ ratio: 1 });
  await expect(popup.getByRole("link", { name: /^Download / })).toHaveAttribute("href", /\/v1\/chat\/attachments\/[0-9a-f-]+\.png$/);
  await page.keyboard.press("Escape");
  await expect(image).toBeFocused();
  expect(page.context().pages()).toHaveLength(1);
});

test.describe("phone", () => {
  test.use({ viewport: { width: 390, height: 844 }, hasTouch: true, isMobile: true });

  test("a tap in the thin gap around the pop-up closes it, and presses nothing in it", async ({ page }) => {
    const message = await reply(page, "Results:", { "phone.png": await draw(page, 1170, 2532) });
    const image = message.getByRole("button", { name: "Enlarge phone.png" });
    const popup = page.getByRole("dialog", { name: "phone.png" });
    let downloads = 0;
    page.on("download", () => { downloads += 1; });
    await image.tap();
    const box = (await popup.boundingBox())!;
    const download = (await popup.getByRole("link", { name: "Download phone.png" }).boundingBox())!;
    await popup.getByRole("img").tap();
    await expect(popup).toBeVisible();
    await page.keyboard.press("Escape");
    for (const [x, y] of [[195, 4], [195, 8], [195, 838], [box.x - 5, 400], [box.x + box.width + 5, 400], [download.x + download.width / 2, 8]]) {
      await image.tap();
      await expect(popup).toBeVisible();
      await page.touchscreen.tap(x, y);
      await expect(popup, `tap at ${x},${y}`).toHaveCount(0);
    }
    expect(downloads).toBe(0);
  });

  for (const theme of ["dark", "light"]) {
    test(`image and pop-up fit the screen, in Chinese and ${theme}`, async ({ page }) => {
      await page.evaluate((theme) => { localStorage.setItem("omar.theme", theme); localStorage.setItem("omar.language", "zh"); }, theme);
      await page.reload();
      const name = `${"long-name-".repeat(12)}.png`;
      const message = await reply(page, "Results:", { [name]: await draw(page, 1600, 1200), "tiny.png": await draw(page, 8, 8) });
      const image = message.getByRole("button", { name: `放大 ${name}` });
      await image.scrollIntoViewIfNeeded();
      await expect(image).toBeInViewport({ ratio: 1 });
      const tiny = (await message.getByRole("button", { name: "放大 tiny.png" }).boundingBox())!;
      expect(Math.min(tiny.width, tiny.height)).toBeGreaterThanOrEqual(44);
      await image.tap();
      const popup = page.getByRole("dialog", { name });
      await expect(popup).toBeInViewport({ ratio: 1 });
      await expect(popup.getByRole("img")).toBeInViewport({ ratio: 1 });
      const close = popup.getByRole("button", { name: "关闭" });
      for (const control of [close, popup.getByRole("link", { name: `下载 ${name}` })]) {
        await expect(control).toBeInViewport({ ratio: 1 });
        const box = (await control.boundingBox())!;
        expect(Math.min(box.width, box.height)).toBeGreaterThanOrEqual(44);
      }
      await expect(popup).toHaveCSS("background-color", theme === "dark" ? "rgb(23, 23, 29)" : "rgb(255, 255, 255)");
      expect(await page.evaluate(() => document.documentElement.scrollWidth)).toBe(390);
      await close.tap();
      await expect(popup).toHaveCount(0);
    });
  }
});
