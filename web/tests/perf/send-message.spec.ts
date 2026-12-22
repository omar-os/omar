import { expect, test, type Page } from "@playwright/test";

import { DESIGN, SHORT, history, shownOnOpen } from "./chat-fixtures.mjs";
import { chatRow, openTabs, settleOn, switchTo } from "./mission-control";
import { NetworkProbe } from "./probe";
import { record } from "./results";
import { startRuntime } from "./runtime";

/**
 * Sending a message → the operator's own message on screen. The page shows
 * it only once serve echoes it over the chat stream, and serve publishes it
 * only after (re)starting the chat's assistant when that is due, which it is
 * on a chat's first use after the runtime starts. Each repetition therefore
 * gets a fresh runtime, so every "first" message really is one.
 *
 * "right after switching" clicks the chat, then types and sends as soon as
 * the composer takes it, while the chat may still be loading and the
 * assistant its stream's arrival started may still be starting; "after
 * reading" waits for the chat to be on screen, then a few seconds more.
 */

const PORT = Number(process.env.PERF_PORT ?? 7472);
const REPS = Number(process.env.PERF_REPS ?? 3);
const VISIBLE_BUDGET_MS = 1000;
const messageCount = (id: string) => history().conversations.find((chat) => chat.id === id)!.messages.length;

/** Sends `text` and resolves on the first frame that shows it as the operator's. */
async function sendAndWait(page: Page, text: string, timeoutMs = 30_000): Promise<number> {
  const box = page.getByLabel("Describe a workflow");
  await box.fill(text);
  await expect(page.getByLabel("Draft workflow")).toBeEnabled();
  return page.evaluate(({ text, timeoutMs }) => new Promise<number>((done) => {
    const start = performance.now();
    const shown = () => [...document.querySelectorAll(".messages article.message.operator")].some((article) => article.textContent?.includes(text));
    const frame = () => {
      const ms = Math.round(performance.now() - start);
      if (shown() || ms > timeoutMs) done(ms);
      else requestAnimationFrame(frame);
    };
    document.querySelector<HTMLButtonElement>("button.send-button")!.click();
    requestAnimationFrame(frame);
  }), { text, timeoutMs });
}

const VARIANTS = [
  { name: "first message right after switching", waitMs: 0 },
  { name: "first message after reading for 5 s", waitMs: 5000 },
];

test("send a message on a large chat: own message visible", async ({ browser }) => {
  test.setTimeout(REPS * VARIANTS.length * 90_000);
  const samples: Record<string, number[]> = { first: [], firstAfterRead: [], later: [], postFirst: [], fromSwitch: [] };
  const runs = [];
  for (let rep = 0; rep < REPS; rep += 1) {
    for (const variant of VARIANTS) {
      const runtime = await startRuntime(PORT);
      const { context, pages } = await openTabs(browser, runtime.origin, 1, "visible", SHORT.title);
      const page = pages[0];
      const probe = new NetworkProbe();
      await probe.attach(pages, context);
      try {
        await settleOn(page, SHORT.title, messageCount(SHORT.id));
        await page.waitForTimeout(1500);
        const switched = Date.now();
        if (variant.waitMs) {
          const { settled } = await switchTo(page, DESIGN.title, shownOnOpen(DESIGN.id));
          expect(settled).toBe(true);
          await page.waitForTimeout(variant.waitMs);
        } else {
          await chatRow(page, DESIGN.title).click();
        }
        probe.start();
        const sentAfterSwitchMs = Date.now() - switched;
        runtime.takeWrites();
        const first = await sendAndWait(page, `Perf first ${rep} ${variant.waitMs}`);
        // From the click on the chat, typing and sending as soon as it can.
        if (variant.waitMs === 0) samples.fromSwitch.push(Date.now() - switched);
        await page.waitForTimeout(300);
        const firstWrites = runtime.takeWrites();
        const post = probe.stop().find((request) => request.method === "POST" && request.path.endsWith("/v1/chat"));
        // Later messages in the same chat: the assistant is up by now.
        await page.waitForTimeout(3000);
        const later = await sendAndWait(page, `Perf later ${rep} ${variant.waitMs}`);
        (variant.waitMs ? samples.firstAfterRead : samples.first).push(first);
        if (variant.waitMs === 0) samples.postFirst.push(post?.waitMs ?? first);
        samples.later.push(later);
        runs.push({ variant: variant.name, sentAfterSwitchMs, first, later, firstWrites, post });
      } finally {
        await probe.detach();
        await context.close();
        await runtime.close();
      }
    }
  }
  const scenario = (what: string) => `send on ${DESIGN.title} (${messageCount(DESIGN.id)} msgs, 760 KB history), ${what}`;
  const rows = [
    record({ metric: "send_to_own_message_ms", scenario: scenario(VARIANTS[0].name), unit: "ms", samples: samples.first, budget: VISIBLE_BUDGET_MS, detail: { runs } }),
    record({ metric: "send_to_own_message_ms", scenario: scenario(VARIANTS[1].name), unit: "ms", samples: samples.firstAfterRead, budget: VISIBLE_BUDGET_MS }),
    record({ metric: "send_to_own_message_ms", scenario: scenario("later message"), unit: "ms", samples: samples.later, budget: VISIBLE_BUDGET_MS }),
    record({ metric: "switch_then_send_to_own_message_ms", scenario: scenario("sent as soon as the composer allows"), unit: "ms", samples: samples.fromSwitch, budget: 2000 }),
    record({ metric: "post_chat_response_ms", scenario: scenario(VARIANTS[0].name), unit: "ms", samples: samples.postFirst, budget: VISIBLE_BUDGET_MS }),
  ];
  for (const row of rows) expect.soft(row.p50, `${row.metric}: ${row.scenario} (samples ${row.samples.join(", ")})`).toBeLessThanOrEqual(row.budget);
});
