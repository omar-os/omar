import { expect, test } from "@playwright/test";
import { FAKE_SERVE_PORT, FAKE_SERVE_URL } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

type FakeServe = { url: string; agentToken: string; close(): Promise<void> };

let fake: FakeServe;

test.beforeEach(async () => {
  // Slow enough that a second message lands while the first is answered.
  fake = (await startFakeServe({ stepMs: 1500, port: FAKE_SERVE_PORT })) as FakeServe;
});

test.afterEach(async () => {
  await fake.close();
});

async function open(page: import("@playwright/test").Page) {
  await page.goto("/");
  await expect(page.locator(".daemon")).toHaveClass(/live/);
  await expect(page.locator(".daemon")).toContainText(FAKE_SERVE_URL);
}

test("a message sent while the assistant replies is delivered and shown queued", async ({ page }) => {
  await open(page);
  const box = page.getByLabel("Describe a workflow");
  const send = page.getByLabel("Draft workflow");
  await box.fill("Review the release plan");
  await send.click();
  await expect(page.locator(".messages .waiting")).toBeVisible();

  await box.fill("Also check the changelog");
  await expect(send).toBeEnabled();
  const delivered = page.waitForResponse((response) => response.url().endsWith("/v1/chat") && response.request().method() === "POST");
  await send.click();
  expect((await delivered).status()).toBe(202);
  const second = page.locator(".message.operator").filter({ hasText: "Also check the changelog" });
  await expect(second.locator(".message-queued")).toHaveText("Queued");
  await expect(box).toHaveValue("");
  // The first message's turn ends; the assistant has the queued one now.
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  await expect(second.locator(".message-queued")).toHaveCount(0);
  // The first message was never marked.
  await expect(page.locator(".message.operator").first().locator(".message-queued")).toHaveCount(0);
});

test("the composer grows with its text up to a cap, then shrinks when emptied", async ({ page }) => {
  await open(page);
  const box = page.getByLabel("Describe a workflow");
  const height = () => box.evaluate((element) => element.getBoundingClientRect().height);
  const empty = await height();
  await box.fill("one\ntwo\nthree\nfour");
  const four = await height();
  expect(four).toBeGreaterThan(empty);
  await box.fill(Array.from({ length: 40 }, (_, line) => `line ${line}`).join("\n"));
  const capped = await height();
  expect(capped).toBeGreaterThan(four);
  expect(capped).toBeLessThanOrEqual(240);
  // Past the cap it scrolls inside rather than growing.
  expect(await box.evaluate((element) => element.scrollHeight > element.clientHeight)).toBe(true);
  await box.fill("");
  expect(await height()).toBe(empty);
});

test("the opening composer is as wide as the one in a conversation", async ({ page }) => {
  await open(page);
  const prompt = page.locator(".prompt-box");
  await expect(page.locator(".builder-panel")).toHaveClass(/opening/);
  const opening = (await prompt.boundingBox())!.width;
  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".builder-panel")).not.toHaveClass(/opening/);
  expect((await prompt.boundingBox())!.width).toBeCloseTo(opening, 0);
});

test("attached images are uploaded and their saved paths sent with the message", async ({ page }) => {
  await open(page);
  const png = Buffer.from(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
    "base64",
  );
  const picker = page.getByLabel("Attach images");
  await picker.setInputFiles([
    { name: "first.png", mimeType: "image/png", buffer: png },
    { name: "second.png", mimeType: "image/png", buffer: png },
  ]);
  const chips = page.getByRole("list", { name: "Attached images" }).getByRole("listitem");
  await expect(chips).toHaveCount(2);
  await expect(page.locator(".composer-attachments li.uploading")).toHaveCount(0);
  await page.getByRole("button", { name: "Remove second.png" }).click();
  await expect(chips).toHaveCount(1);

  // Not an image: refused before it is uploaded.
  await picker.setInputFiles({ name: "notes.txt", mimeType: "text/plain", buffer: Buffer.from("hi") });
  await expect(page.locator(".connection-error")).toContainText("notes.txt is not a PNG");
  await expect(chips).toHaveCount(1);

  const sent = page.waitForRequest((request) => request.url().endsWith("/v1/chat") && request.method() === "POST");
  await page.getByLabel("Describe a workflow").fill("What is in this screenshot?");
  await page.getByLabel("Draft workflow").click();
  expect((await sent).postDataJSON().text).toMatch(
    /^What is in this screenshot\?\n\n\[Attached image: \/omar\/state\/attachments\/[0-9a-f-]+\.png\]$/,
  );
  await expect(page.getByRole("list", { name: "Attached images" })).toHaveCount(0);
});
