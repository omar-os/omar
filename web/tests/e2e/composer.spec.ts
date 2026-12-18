import { expect, test } from "@playwright/test";
import { FAKE_SERVE_PORT, FAKE_SERVE_URL } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";
import { mkdtemp, readFile, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";

type FakeServe = { url: string; agentToken: string; close(): Promise<void> };

let fake: FakeServe;

/** A 1×1 PNG. */
const PNG = Buffer.from(
  "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
  "base64",
);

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

test("a message after one that failed to deliver is not shown queued, live or replayed", async ({ page }) => {
  await open(page);
  const box = page.getByLabel("Describe a workflow");
  const send = page.getByLabel("Draft workflow");
  const sendAndCheck = async (text: string) => {
    await box.fill(text);
    await send.click();
    const message = page.locator(".message.operator").filter({ hasText: text });
    await expect(message).toBeVisible();
    // Checked once, not retried: the reply would clear a wrong tag anyway.
    // The tag renders in the same update as the message.
    expect(await message.locator(".message-queued").count()).toBe(0);
  };
  await box.fill("!!undeliverable!! first");
  await send.click();
  await expect(page.locator(".connection-error")).toContainText("not running");
  await sendAndCheck("Review the release plan");
  await expect(page.locator(".messages")).toContainText("Which agent should own");

  await box.fill("!!undeliverable!! again");
  await send.click();
  await expect(page.locator(".connection-error")).toContainText("not running");
  await page.reload();
  await expect(page.locator(".message.operator").filter({ hasText: "again" })).toBeVisible();
  await sendAndCheck("The planner");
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

test("mixed attachments are uploaded and their saved paths sent with the message", async ({ page }) => {
  await open(page);
  const png = Buffer.from(
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
    "base64",
  );
  const picker = page.getByLabel("Attach files");
  await picker.setInputFiles([
    { name: "first.png", mimeType: "image/png", buffer: png },
    { name: "second.png", mimeType: "image/png", buffer: png },
  ]);
  const chips = page.getByRole("list", { name: "Attached files" }).getByRole("listitem");
  await expect(chips).toHaveCount(2);
  await expect(page.locator(".composer-attachments li.uploading")).toHaveCount(0);
  await page.getByRole("button", { name: "Remove second.png" }).click();
  await expect(chips).toHaveCount(1);

  const pdf = Buffer.from("%PDF-1.4\n%test");
  await picker.setInputFiles({ name: "report.PDF", mimeType: "application/pdf", buffer: pdf });
  await expect(chips.last()).toContainText("report.PDF");
  await expect(page.locator(".composer-attachments li.uploading")).toHaveCount(0);

  const sent = page.waitForRequest((request) => request.url().endsWith("/v1/chat") && request.method() === "POST");
  await page.getByLabel("Describe a workflow").fill("What is in this screenshot?");
  await page.getByLabel("Draft workflow").click();
  expect((await sent).postDataJSON().text).toMatch(
    /^What is in this screenshot\?\n\n\[Attached image: \/omar\/state\/attachments\/[0-9a-f-]+\.png\]\n\[Attached file: \/omar\/state\/attachments\/[0-9a-f-]+\.pdf\]$/,
  );
  await expect(page.getByRole("list", { name: "Attached files" })).toHaveCount(0);

  // The thread shows the image itself, not the path the assistant was given,
  // and still does once the history is replayed.
  for (const replayed of [false, true]) {
    if (replayed) await page.reload();
    const sentMessage = page.locator(".message.operator").filter({ hasText: "What is in this screenshot?" });
    const image = sentMessage.locator(".message-images img");
    await expect(image).toHaveCount(1);
    await expect.poll(() => image.evaluate((img: HTMLImageElement) => img.complete && img.naturalWidth)).toBe(1);
    await expect(sentMessage).not.toContainText("Attached image:");
    const link = sentMessage.locator(".message-images a[download]");
    await expect(link).toHaveAttribute("href", /\.pdf$/);
    expect(await (await page.request.get((await link.getAttribute("href"))!)).body()).toEqual(pdf);
    await expect(sentMessage.locator(".message-images a:has(img)")).toHaveAttribute("href", /\/v1\/chat\/attachments\/[0-9a-f-]+\.png$/);
  }
});

test("a reply places its files in its text as download banners, and the Files dialog lists them", async ({ page }) => {
  await open(page);
  const dir = await mkdtemp(join(tmpdir(), "omar-reply-"));
  const pdf = join(dir, "iOS plan.pdf");
  const csv = join(dir, "results.csv");
  const bytes = Buffer.from("%PDF-1.4\n%fake plan\n");
  await writeFile(pdf, bytes);
  await writeFile(csv, "step,ms\nbuild,1200\n");
  const reply = await page.request.post(`${fake.url}/v1/agent/reply`, {
    data: {
      token: fake.agentToken,
      text: "Here is the plan:\n\n[the plan](<file:iOS plan.pdf>)\n\nThe old one, [old plan](file:old.pdf), is gone. Timings follow.",
      files: [pdf, csv],
    },
  });
  expect(reply.status()).toBe(202);

  const message = page.locator(".message.assistant").last();
  const banners = message.getByRole("group", { name: /^File / });
  await expect(banners).toHaveCount(2);
  // Placed where the reply links it: between the two paragraphs.
  const placed = message.getByRole("group", { name: "File iOS plan.pdf" });
  await expect(placed).toContainText(`PDF · ${bytes.length} B`);
  const order = await message.locator(".message-body > *").evaluateAll((nodes) => nodes.map((node) => node.textContent));
  expect(order[0]).toBe("Here is the plan:");
  expect(order[1]).toContain("iOS plan.pdf");
  expect(order[2]).toBe("The old one, old plan, is gone. Timings follow.");
  // Not placed, so it follows the text; any type gets a banner.
  expect(order[3]).toContain("results.csv");
  await expect(message.getByRole("group", { name: "File results.csv" })).toContainText("CSV · 19 B");
  // A link to a file the reply didn't attach is just its words.
  await expect(message.getByRole("link", { name: "old plan" })).toHaveCount(0);

  // The name opens it in a new tab, where the browser's PDF viewer renders it
  // inline. Headless Chromium has no PDF viewer, so the response is checked.
  const openLink = placed.getByRole("link", { name: "iOS plan.pdf", exact: true });
  await expect(openLink).toHaveAttribute("target", "_blank");
  const shown = await page.request.get((await openLink.getAttribute("href"))!);
  expect(shown.headers()["content-type"]).toBe("application/pdf");
  expect(shown.headers()["content-disposition"]).toMatch(/^inline;/);
  expect(await shown.body()).toEqual(bytes);
  const saved = page.waitForEvent("download");
  await placed.getByRole("link", { name: "Download iOS plan.pdf" }).click();
  const download = await saved;
  expect(download.suggestedFilename()).toBe("iOS plan.pdf");
  expect(await readFile(await download.path())).toEqual(bytes);

  // The Files dialog lists what the chat shared, with the same banner.
  await page.getByRole("button", { name: "Files & versions" }).click();
  const shared = page.getByRole("dialog").getByRole("region", { name: "Shared in chat" });
  await expect(shared.getByRole("group", { name: /^File / })).toHaveCount(2);
  const savedCsv = page.waitForEvent("download");
  await shared.getByRole("link", { name: "Download results.csv" }).click();
  const csvDownload = await savedCsv;
  expect(csvDownload.suggestedFilename()).toBe("results.csv");
  expect(await readFile(await csvDownload.path(), "utf8")).toBe("step,ms\nbuild,1200\n");
});

test("an image can be sent without any words", async ({ page }) => {
  await open(page);
  await page.getByLabel("Attach files").setInputFiles({ name: "only.png", mimeType: "image/png", buffer: PNG });
  await expect(page.locator(".composer-attachments li")).toHaveCount(1);
  await expect(page.locator(".composer-attachments li.uploading")).toHaveCount(0);
  const sent = page.waitForRequest((request) => request.url().endsWith("/v1/chat") && request.method() === "POST");
  await page.getByLabel("Draft workflow").click();
  expect((await sent).postDataJSON().text).toMatch(/^\[Attached image: \/omar\/state\/attachments\/[0-9a-f-]+\.png\]$/);
  await expect(page.locator(".message.operator .message-images img")).toHaveCount(1);
});

test("an upload that fails after switching workflows leaves the new one alone", async ({ page }) => {
  await open(page);
  let release!: () => void;
  const held = new Promise<void>((resolve) => { release = resolve; });
  await page.route("**/v1/chat/attachments", async (route) => {
    await held;
    await route.fulfill({ status: 500, contentType: "application/json", body: JSON.stringify({ error: "disk full" }) });
  });
  await page.getByLabel("Describe a workflow").fill("First workspace");
  await page.getByLabel("Draft workflow").click();
  await page.getByLabel("Attach files").setInputFiles({ name: "slow.png", mimeType: "image/png", buffer: PNG });
  await expect(page.locator(".composer-attachments li.uploading")).toHaveCount(1);
  const history = page.getByRole("complementary", { name: "Chat history" });
  await history.getByRole("button", { name: "New workflow", exact: true }).click();
  await expect(page.locator(".messages")).not.toContainText("First workspace");
  const answered = page.waitForResponse((response) => response.url().endsWith("/v1/chat/attachments"));
  release();
  await answered;
  // Give the rejected upload's callback its chance to run.
  await page.waitForTimeout(300);
  await expect(page.locator(".connection-error")).toHaveCount(0);
  await expect(page.locator(".composer-attachments")).toHaveCount(0);
});

/**
 * Drags PNG files named `names` over `selector`, as a drag from the desktop
 * does, then drops them there. Answers whether the page accepted the drag
 * (cancelled `dragover`) and took the drop (cancelled `drop`).
 */
async function dropImages(page: import("@playwright/test").Page, selector: string, names: string[], whileDragging?: () => Promise<void>) {
  const fire = (type: string) => page.evaluate(async ([selector, names, type]) => {
    const state = window as unknown as { transfer?: DataTransfer };
    if (type === "dragenter") {
      const png = await (await fetch("data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==")).blob();
      state.transfer = new DataTransfer();
      for (const name of names) state.transfer.items.add(new File([png], name, { type: "image/png" }));
    }
    const event = new DragEvent(type, { dataTransfer: state.transfer, bubbles: true, cancelable: true });
    return !document.querySelector(selector)!.dispatchEvent(event);
  }, [selector, names, type] as const);
  await fire("dragenter");
  const accepted = await fire("dragover");
  await whileDragging?.();
  const taken = await fire("drop");
  return { accepted, taken };
}

test("images dragged from the desktop onto the conversation are attached", async ({ page }) => {
  await open(page);
  const prompt = page.locator(".prompt-box");
  const chips = () => page.getByRole("list", { name: "Attached files" }).getByRole("listitem");
  // Onto the opening composer's text box, which lights up while dragged over.
  expect(await dropImages(page, ".prompt-box textarea", ["desk.png"], () => expect(prompt).toHaveClass(/dropping/))).toEqual({ accepted: true, taken: true });
  await expect(prompt).not.toHaveClass(/dropping/);
  await expect(chips()).toHaveCount(1);
  await expect(page.locator(".composer-attachments li.uploading")).toHaveCount(0);

  await page.getByLabel("Describe a workflow").fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".message.operator .message-images img")).toHaveCount(1);
  // Onto the thread, away from the composer: attached all the same.
  expect(await dropImages(page, ".messages", ["one.png", "two.png"], () => expect(prompt).toHaveClass(/dropping/))).toEqual({ accepted: true, taken: true });
  await expect(chips()).toHaveCount(2);
  // Anywhere else in the window, the browser is kept from opening the file.
  expect((await dropImages(page, "body", ["stray.png"])).taken).toBe(true);
  await expect(chips()).toHaveCount(2);
  await expect(page).toHaveURL(/127\.0\.0\.1|localhost/);
});

/** The two chats, after `Review the release plan` and then a new workflow: ids by role. */
async function twoChats(page: import("@playwright/test").Page) {
  const box = page.getByLabel("Describe a workflow");
  await box.fill("Review the release plan");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".messages")).toContainText("Which agent should own");
  const history = page.getByRole("complementary", { name: "Chat history" });
  await history.getByRole("button", { name: "New workflow", exact: true }).click();
  await expect(page.locator(".workspace")).toHaveAttribute("aria-busy", "false");
  await expect(page.locator(".messages .message")).toHaveCount(0);
  const listing = await (await page.request.get(`${fake.url}/v1/chats`)).json() as { conversations: { id: string; message_count: number }[] };
  const first = listing.conversations.find((chat) => chat.message_count > 0)!.id;
  const second = listing.conversations.find((chat) => chat.message_count === 0)!.id;
  const row = (title: string) => page.locator("button.workflow-select", { has: page.locator(".workflow-title", { hasText: title }) });
  const firstRow = row("Review the release plan");
  const secondRow = row("New chat");
  return { first, second, firstRow, secondRow };
}

/** Texts the runtime holds for a chat. */
async function chatTexts(page: import("@playwright/test").Page, id: string): Promise<string[]> {
  const chat = await (await page.request.get(`${fake.url}/chats/${id}/v1/chat`)).json() as { messages: { text: string }[] };
  return chat.messages.map((message) => message.text);
}

/** Holds the given chat's saved-workflow load, which loading it waits for, until released. */
async function slowLoad(page: import("@playwright/test").Page, id: string) {
  let release = () => {};
  const released = new Promise<void>((resolve) => { release = resolve; });
  await page.route(`**/chats/${id}/v1/workflow`, async (route) => {
    await released;
    await route.continue().catch(() => {});
  });
  return release;
}

function chatPosts(page: import("@playwright/test").Page): string[] {
  const posts: string[] = [];
  page.on("request", (request) => {
    if (request.method() === "POST" && request.url().endsWith("/v1/chat")) posts.push(new URL(request.url()).pathname);
  });
  return posts;
}

test("a message sent while the chosen chat loads goes to that chat, not the one on screen", async ({ page }) => {
  await open(page);
  const { first, second, firstRow } = await twoChats(page);
  const box = page.getByLabel("Describe a workflow");
  const send = page.getByLabel("Draft workflow");
  const release = await slowLoad(page, first);
  const posts = chatPosts(page);

  await firstRow.click();
  // Typing and sending wait for nothing but the choice of chat.
  await expect(box).toBeEnabled();
  await expect(page.locator(".workspace")).toHaveAttribute("aria-busy", "true");
  await box.fill("Sent before it loaded");
  await send.click();
  await expect(box).toHaveValue("");
  await expect.poll(() => chatTexts(page, first)).toContain("Sent before it loaded");
  expect(posts).toEqual([`/chats/${first}/v1/chat`]);
  // The second chat is still on screen; the message is not shown in it.
  await expect(page.locator(".workspace")).toHaveAttribute("aria-busy", "true");
  await expect(page.locator(".messages")).not.toContainText("Sent before it loaded");

  release();
  await expect(page.locator(".workspace")).toHaveAttribute("aria-busy", "false");
  await expect(page.locator(".message.operator").filter({ hasText: "Sent before it loaded" })).toHaveCount(1);
  await expect(page.locator(".messages")).toContainText("Review the release plan");
  expect(await chatTexts(page, second)).not.toContain("Sent before it loaded");
});

test("a message sent mid-switch stays with its chat when the operator switches away", async ({ page }) => {
  await open(page);
  const { first, second, firstRow, secondRow } = await twoChats(page);
  const box = page.getByLabel("Describe a workflow");
  await slowLoad(page, first);
  const posts = chatPosts(page);

  await firstRow.click();
  await box.fill("Meant for the first chat");
  await page.getByLabel("Draft workflow").click();
  await expect.poll(() => chatTexts(page, first)).toContain("Meant for the first chat");
  // Back to the second chat before the first has loaded.
  await secondRow.click();
  await expect(page.locator(".workspace")).toHaveAttribute("aria-busy", "false");
  await box.fill("Meant for the second chat");
  await page.getByLabel("Draft workflow").click();
  await expect(page.locator(".message.operator").filter({ hasText: "Meant for the second chat" })).toBeVisible();
  await expect(page.locator(".messages")).not.toContainText("Meant for the first chat");
  expect(posts).toEqual([`/chats/${first}/v1/chat`, `/chats/${second}/v1/chat`]);
  expect(await chatTexts(page, second)).not.toContain("Meant for the first chat");
  expect(await chatTexts(page, first)).not.toContain("Meant for the second chat");
});
