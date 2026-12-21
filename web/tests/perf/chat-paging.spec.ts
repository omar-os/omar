import { expect, test, type Page } from "@playwright/test";

import { DESIGN, HUGE, OLDER_PAGE as OLDER, OPEN_PAGE as OPEN, SHORT, history } from "./chat-fixtures.mjs";
import { openTabs, settleOn, switchTo } from "./mission-control";
import { setVisibility } from "./probe";
import { record } from "./results";
import { assistantToken, startRuntime, type Runtime } from "./runtime";

/**
 * A long chat opens on its newest 7 messages and pages older ones in, 50 at
 * a time, as the operator scrolls up, as a Slack channel does: switching to
 * it costs a screen, not the whole history. Before paging, switching to this
 * 1,200-message chat replayed ~870 KB and rendered ~19,700 DOM nodes in
 * 0.8-1.3 s; opening on 50 messages, ~37 KB and ~1,200 nodes.
 */

const PORT = Number(process.env.PERF_PAGING_PORT ?? 7474);
const TOTAL = history().conversations.find((chat) => chat.id === HUGE.id)!.messages.length;
/**
 * Exact on any machine: rendering every message was ~19,700 nodes, 50 ~1,200
 * and 7 ~460; the replay of 7 is ~4 KB, of 50 ~37 KB, of the whole chat
 * ~870 KB. Wall time (~0.35 s) only gets the suite's generous limit.
 */
const DOM_BUDGET = 1000;
const REPLAY_BUDGET = 10_000;
const SWITCH_BUDGET_MS = 2000;

const shown = (page: Page) => page.locator(".messages article.message");

/** Bytes of chat messages the page's streams delivered since the last call. */
async function takeStreamBytes(page: Page): Promise<number> {
  return page.evaluate(() => {
    const counter = window as unknown as { streamBytes: number };
    const bytes = counter.streamBytes;
    counter.streamBytes = 0;
    return bytes;
  });
}

let runtime: Runtime;

test.beforeAll(async () => {
  runtime = await startRuntime(PORT);
  for (const chat of [HUGE, SHORT]) {
    const response = await fetch(`${runtime.origin}/v1/chats/${chat.id}/activate`, { method: "POST", body: "{}" });
    expect(response.status).toBe(200);
  }
});

test.afterAll(async () => {
  await runtime?.close();
});

test("a long chat opens on its newest 7 messages and pages older ones in on scroll", async ({ browser }) => {
  test.setTimeout(180_000);
  const { context, pages } = await openTabs(browser, runtime.origin, 1, "visible", SHORT.title);
  const page = pages[0];
  await page.evaluate(() => {
    const counter = window as unknown as { streamBytes: number };
    counter.streamBytes = 0;
    const Native = window.EventSource;
    window.EventSource = class extends Native {
      constructor(url: string | URL, init?: EventSourceInit) {
        super(url, init);
        for (const kind of ["message", "design_proposed", "latest_proposal"]) {
          this.addEventListener(kind, (event) => { counter.streamBytes += (event as MessageEvent<string>).data.length; });
        }
      }
    };
  });
  const pageRequests: string[] = [];
  page.on("request", (request) => {
    const url = new URL(request.url());
    if (url.pathname.endsWith("/v1/chat/messages")) pageRequests.push(url.search);
  });
  try {
    // Opening: the newest 7 only, scrolled to the newest message, and no
    // older page asked for until the operator scrolls up.
    const samples = { ms: [] as number[], dom: [] as number[], bytes: [] as number[] };
    for (let rep = 0; rep < 3; rep += 1) {
      await settleOn(page, SHORT.title, 3);
      await page.waitForTimeout(500);
      await takeStreamBytes(page);
      const { ms, settled } = await switchTo(page, HUGE.title, OPEN);
      expect(settled).toBe(true);
      await page.waitForTimeout(300);
      samples.ms.push(ms);
      samples.dom.push(await page.evaluate(() => document.querySelectorAll("*").length));
      samples.bytes.push(await takeStreamBytes(page));
      await expect(shown(page)).toHaveCount(OPEN);
    }
    const scenario = `switch ${SHORT.title} -> ${HUGE.title} (${TOTAL} messages)`;
    const rows = [
      record({ metric: "switch_to_transcript_ms", scenario, unit: "ms", samples: samples.ms, budget: SWITCH_BUDGET_MS }),
      record({ metric: "dom_nodes_after_switch", scenario, unit: "count", samples: samples.dom, budget: DOM_BUDGET }),
      record({ metric: "replay_bytes_per_switch", scenario, unit: "bytes", samples: samples.bytes, budget: REPLAY_BUDGET }),
    ];
    for (const row of rows) expect.soft(row.p50, `${row.metric} (samples ${row.samples.join(", ")})`).toBeLessThanOrEqual(row.budget);
    expect(pageRequests).toEqual([]);
    const thread = page.locator(".messages");
    const lastText = (await shown(page).last().innerText()).slice(0, 40);
    await expect(shown(page).last()).toBeInViewport();
    expect(await shown(page).last().innerText()).toContain(lastText);

    // Scrolling to the top pages in the next older 50; what was on screen
    // stays where it was.
    const anchored = await thread.evaluate(async (box, count) => {
      const first = box.querySelector("article.message")!;
      box.scrollTop = 0;
      const before = first.getBoundingClientRect().top;
      const start = performance.now();
      while (box.querySelectorAll("article.message").length < count && performance.now() - start < 10_000) {
        await new Promise((done) => requestAnimationFrame(done));
      }
      return { moved: first.getBoundingClientRect().top - before, count: box.querySelectorAll("article.message").length, scrollTop: box.scrollTop };
    }, OPEN + OLDER);
    expect(anchored.count).toBe(OPEN + OLDER);
    expect(Math.abs(anchored.moved)).toBeLessThanOrEqual(1);
    expect(anchored.scrollTop).toBeGreaterThan(0);
    expect(pageRequests).toHaveLength(1);

    // Scrolling up again and again loads the rest, one request a page, and
    // ends at the start of the chat.
    await expect(async () => {
      await thread.evaluate((box) => { box.scrollTop = 0; box.dispatchEvent(new Event("scroll")); });
      await expect(page.locator(".messages .date-divider")).toBeVisible({ timeout: 200 });
    }).toPass({ timeout: 60_000 });
    await expect(shown(page)).toHaveCount(TOTAL);
    // 24 requests for 1,193 older messages, each asked for once.
    expect(pageRequests).toHaveLength(Math.ceil((TOTAL - OPEN) / OLDER));
    expect(new Set(pageRequests).size).toBe(pageRequests.length);
    await thread.evaluate((box) => { box.scrollTop = 0; box.dispatchEvent(new Event("scroll")); });
    await page.waitForTimeout(300);
    expect(pageRequests).toHaveLength(Math.ceil((TOTAL - OPEN) / OLDER));

    // Reading old messages: a new one arrives without pulling the view down,
    // and "Jump to latest" goes to it.
    const top = await thread.evaluate((box) => { box.scrollTop = box.scrollHeight / 2; return box.scrollTop; });
    await expect(page.getByRole("button", { name: "Jump to latest" })).toBeVisible();
    // As the chat's assistant replies, with the token serve gave it.
    const chats = await (await fetch(`${runtime.origin}/v1/chats`)).json();
    const ea = chats.conversations.find((chat: { id: string }) => chat.id === HUGE.id).ea_id;
    await expect.poll(() => assistantToken(runtime, ea), { timeout: 15_000 }).not.toBeNull();
    const reply = async (text: string) => {
      const sent = await fetch(`${runtime.origin}/chats/${HUGE.id}/v1/agent/reply`, {
        method: "POST", headers: { "content-type": "application/json" },
        body: JSON.stringify({ token: assistantToken(runtime, ea), text, progress: false }),
      });
      expect(sent.status).toBe(202);
    };
    await reply("A new message while reading history");
    await expect(shown(page)).toHaveCount(TOTAL + 1);
    expect(await thread.evaluate((box) => box.scrollTop)).toBe(top);
    await page.getByRole("button", { name: "Jump to latest" }).click();
    await expect(shown(page).last()).toContainText("A new message while reading history");
    await expect(shown(page).last()).toBeInViewport();
    await expect(page.getByRole("button", { name: "Jump to latest" })).toBeHidden();

    // A hidden tab gives its stream back; more than the 7 it opens with sent
    // meanwhile leaves a gap, so showing it again opens on the newest 7, and
    // scrolling up reaches what was sent while hidden.
    await setVisibility(page, "hidden");
    await page.waitForTimeout(500);
    for (let n = 1; n <= OPEN + 10; n += 1) await reply(`Sent while hidden ${n}.`);
    await setVisibility(page, "visible");
    await expect(shown(page).last()).toContainText(`Sent while hidden ${OPEN + 10}.`);
    await expect(shown(page)).toHaveCount(OPEN);
    await expect(shown(page).last()).toBeInViewport();
    await thread.evaluate((box) => { box.scrollTop = 0; });
    await expect(shown(page)).toHaveCount(OPEN + OLDER);
    await expect(page.locator(".messages")).toContainText("Sent while hidden 1.");
  } finally {
    await context.close();
  }
});

test("on a screen taller than 7 messages, a chat pages in one older page and stops", async ({ browser }) => {
  const { context, pages } = await openTabs(browser, runtime.origin, 1, "visible", SHORT.title);
  const page = pages[0];
  await page.setViewportSize({ width: 1280, height: 2400 });
  const pageRequests: string[] = [];
  page.on("request", (request) => {
    if (new URL(request.url()).pathname.endsWith("/v1/chat/messages")) pageRequests.push(request.url());
  });
  try {
    await settleOn(page, SHORT.title, 3);
    const { settled } = await switchTo(page, HUGE.title, OPEN);
    expect(settled).toBe(true);
    // 7 messages do not reach 600px from the top, so the next 50 come in at
    // once; then the thread is long enough, and nothing more is asked for.
    await expect(shown(page)).toHaveCount(OPEN + OLDER);
    await page.waitForTimeout(1500);
    expect(pageRequests).toHaveLength(1);
    await expect(shown(page)).toHaveCount(OPEN + OLDER);
    await expect(shown(page).last()).toBeInViewport();
  } finally {
    await context.close();
  }
});

test("a chat whose proposal is older than the 7 shown still restores it", async ({ browser }) => {
  const { context, pages } = await openTabs(browser, runtime.origin, 1, "visible", SHORT.title);
  const page = pages[0];
  try {
    await settleOn(page, SHORT.title, 3);
    // The design is message 2 of 70: sent apart as `latest_proposal`.
    const { settled } = await switchTo(page, DESIGN.title, OPEN);
    expect(settled).toBe(true);
    await expect(shown(page)).toHaveCount(OPEN);
    await expect(page.locator('[aria-label="Deploy design"]')).toBeAttached();
  } finally {
    await context.close();
  }
});
