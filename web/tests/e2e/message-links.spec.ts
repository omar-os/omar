import { expect, test, type Locator, type Page } from "@playwright/test";
import { FAKE_SERVE_PORT } from "../../playwright.config";
import { startFakeServe } from "../fake-serve.mjs";

const WORKER = "release-notes";
const PAGE = "https://example.com/pull/7";
// A footnote is a link within the thread; a `file:` link in an agent's window
// has no target a browser may open.
const TEXT = `Opened [the pull request](${PAGE}), see also ${PAGE}?tab=files for the changes, or ask alice@example.com.[^1]\n\n[^1]: Reviewed yesterday.`;
const FILE_LINK = "\n\nNotes are in [the notes](file:///srv/notes.md).";

let fake: Awaited<ReturnType<typeof startFakeServe>>;

/** Clicks `link` and expects its page in a new tab, with Mission Control left as it was. */
async function opensNewTab(page: Page, link: Locator, url: string) {
  const before = page.url();
  await expect(link).toHaveAttribute("rel", "noopener noreferrer");
  const [opened] = await Promise.all([page.context().waitForEvent("page"), link.click()]);
  await expect(opened).toHaveURL(url);
  expect(await opened.evaluate(() => window.opener)).toBeNull();
  await opened.close();
  expect(page.url()).toBe(before);
  await expect(link).toBeVisible();
}

for (const [width, height, label] of [[1280, 860, "desktop"], [390, 844, "phone"]] as const) {
  test.describe(label, () => {
    test.use(label === "phone" ? { viewport: { width, height }, hasTouch: true, isMobile: true } : { viewport: { width, height } });

    test.beforeEach(async ({ context }) => {
      await context.route("https://example.com/**", (route) => route.fulfill({ contentType: "text/html", body: "<h1>Pull request</h1>" }));
    });
    test.afterEach(async () => { await fake.close(); });

    test("a web link in the chat opens a new tab; a footnote and an address do not", async ({ page }) => {
      fake = await startFakeServe({ port: FAKE_SERVE_PORT, chatMessages: [{ role: "operator", text: "Open it" }, { role: "assistant", text: TEXT }] });
      await page.goto("/");
      const reply = page.locator(".message.assistant");
      await opensNewTab(page, reply.getByRole("link", { name: "the pull request" }), PAGE);
      await opensNewTab(page, reply.getByRole("link", { name: `${PAGE}?tab=files` }), `${PAGE}?tab=files`);
      await expect(reply.getByRole("link", { name: "alice@example.com" })).not.toHaveAttribute("target");
      await reply.getByRole("link", { name: "1", exact: true }).click();
      await expect(page).toHaveURL(/#user-content-fn-1$/);
      expect(page.context().pages()).toHaveLength(1);
    });

    test("a web link in an agent's window opens a new tab; a file link is text", async ({ page }) => {
      fake = await startFakeServe({ port: FAKE_SERVE_PORT });
      fake.setAgents([{ name: WORKER, backend: "claude", health: "running", prompt: null, status: "running", task: "Write the notes", project: null, parent: null, started: 1, last_output: "" }]);
      fake.pushAgentEvent(WORKER, { kind: "message", id: "m1", text: TEXT + FILE_LINK, delta: false });
      await page.goto("/");
      await page.getByRole("button", { name: /^Agents \(1/ }).click();
      await page.getByRole("button", { name: `Attach to ${WORKER}` }).click();
      const chat = page.getByRole("dialog", { name: `Chat with ${WORKER}` });
      await opensNewTab(page, chat.getByRole("link", { name: "the pull request" }), PAGE);
      await expect(chat).toContainText("Notes are in the notes.");
      await expect(chat.getByRole("link", { name: "the notes" })).toHaveCount(0);
    });
  });
}
