import { expect, test, type Page } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

type FakeServe = { close(): Promise<void> };
let fake: FakeServe;

// What an assistant reply holds that a phone cannot fit on one line.
const REPLY = [
  "Cleanup candidates under `/home/ubuntu/omar-pr-work/target/debug/incremental/omar-3k2j4h5g6f7d8s9a/storage`:",
  "",
  "清理后根分区从 99%（剩 2.5G）降到 `/home/ubuntu/omar-pr-work` 里 5 个 PR 的 cargo `target`（约 19G）；PR 的 `node_modules`、截图用的两个目录都能重建。",
  "",
  "Cache key `omar_pr_work_target_debug_incremental_3k2j4h5g6f7d8s9a_storage_0123456789abcdef` is stale.",
  "",
  "Logs: https://example.com/a/very/long/path/that/never/breaks/because/it/has/no/spaces/at/all/omar-pr-work/run-1234567890",
  "",
  "```",
  "du -sh /home/ubuntu/omar-pr-work/*/target /home/ubuntu/omar-pr-work/*/web/node_modules | sort -h | tail -n 20",
  "```",
  "",
  "| path | size | rebuildable | note |",
  "| --- | --- | --- | --- |",
  "| /home/ubuntu/omar-pr-work/target | 19G | yes | cargo build artifacts for five PR worktrees |",
].join("\n");

test.beforeEach(async () => {
  fake = (await startFakeServe({
    port: FAKE_SERVE_PORT,
    chatMessages: [
      { role: "operator", text: "What is filling the disk?" },
      { role: "assistant", text: REPLY },
    ],
  })) as FakeServe;
});
test.afterEach(async () => {
  await fake.close();
});

/** How far an element's content reaches past its box, in px. */
const overflow = (page: Page, selector: string) =>
  page.locator(selector).evaluate((element) => element.scrollWidth - element.clientWidth);

test.describe("phone", () => {
  test.use({
    viewport: { width: 390, height: 844 },
    hasTouch: true,
    isMobile: true,
    userAgent: "Mozilla/5.0 (iPhone; CPU iPhone OS 18_0 like Mac OS X) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/18.0 Mobile/15E148 Safari/604.1",
  });

  test("the conversation and composer never pan sideways", async ({ page }) => {
    await page.goto("/");
    await expect(page.locator(".messages")).toContainText("rebuildable");

    expect(await overflow(page, ".messages")).toBeLessThanOrEqual(1);
    expect(await page.evaluate(() => document.documentElement.scrollWidth - document.documentElement.clientWidth)).toBeLessThanOrEqual(1);
    // Long inline code, paths and URLs wrap inside the message.
    const content = (await page.locator(".message.assistant .message-content").boundingBox())!;
    for (const code of await page.locator(".message.assistant p code, .message.assistant p").all()) {
      const box = (await code.boundingBox())!;
      expect(box.x + box.width).toBeLessThanOrEqual(content.x + content.width + 1);
    }
    // Code blocks and tables scroll inside their own box, not the thread.
    for (const wide of ["pre", "table"]) {
      const box = (await page.locator(`.message.assistant ${wide}`).boundingBox())!;
      expect(box.x + box.width, wide).toBeLessThanOrEqual(content.x + content.width + 1);
      expect(await overflow(page, `.message.assistant ${wide}`), wide).toBeGreaterThan(0);
    }

    const composer = page.locator(".prompt-box textarea");
    await composer.fill("/home/ubuntu/omar-pr-work/target/debug/incremental/omar-3k2j4h5g6f7d8s9a/storage/".repeat(3));
    expect(await overflow(page, ".prompt-box textarea")).toBeLessThanOrEqual(1);
    expect(await overflow(page, ".messages")).toBeLessThanOrEqual(1);
  });
});
