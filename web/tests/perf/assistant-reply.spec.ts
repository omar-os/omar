import { readdirSync, readFileSync } from "node:fs";
import { resolve } from "node:path";

import { expect, test } from "@playwright/test";

import { DESIGN, SHORT, history } from "./chat-fixtures.mjs";
import { openTabs, settleOn } from "./mission-control";
import { record } from "./results";
import { startRuntime, type Runtime } from "./runtime";

/**
 * The assistant answers (`omar_reply`, i.e. POST /v1/agent/reply with the
 * token serve gave it) → the answer on screen in the operator's tab, on a
 * large chat. The reply is posted from here exactly as the assistant's MCP
 * server would, using the token from the context file serve wrote for it.
 */

const PORT = Number(process.env.PERF_PORT ?? 7473);
const REPS = Number(process.env.PERF_REPS ?? 3);
const messageCount = (id: string) => history().conversations.find((chat) => chat.id === id)!.messages.length;

/** The serve token handed to the assistant of OMAR agent `ea`. */
function assistantToken(runtime: Runtime, ea: number): string | null {
  const walk = (dir: string): string[] => readdirSync(dir, { withFileTypes: true }).flatMap((entry) =>
    entry.isDirectory() ? walk(resolve(dir, entry.name)) : entry.name.endsWith(".json") ? [resolve(dir, entry.name)] : []);
  for (const file of walk(resolve(runtime.state, "mcp"))) {
    try {
      const context = JSON.parse(readFileSync(file, "utf8"));
      if (context.ea_id === ea && context.serve?.token) return context.serve.token;
    } catch { /* not a context file */ }
  }
  return null;
}

let runtime: Runtime;
test.beforeAll(async () => { runtime = await startRuntime(PORT); });
test.afterAll(async () => { await runtime?.close(); });

test("assistant reply on a large chat: visible to the operator", async ({ browser }) => {
  const { context, pages } = await openTabs(browser, runtime.origin, 1, "visible", SHORT.title);
  const page = pages[0];
  try {
    await settleOn(page, DESIGN.title, messageCount(DESIGN.id));
    const chats = await (await fetch(`${runtime.origin}/v1/chats`)).json();
    const ea = chats.conversations.find((chat: { id: string }) => chat.id === DESIGN.id).ea_id;
    // The chat's assistant is (re)started when its stream connects.
    await expect.poll(() => assistantToken(runtime, ea), { timeout: 15_000 }).not.toBeNull();
    const token = assistantToken(runtime, ea)!;
    const samples: number[] = [];
    const posts: number[] = [];
    for (let rep = 0; rep < REPS; rep += 1) {
      const text = `Perf reply ${rep}: the design is ready for review.`;
      const shown = page.evaluate((text) => new Promise<number>((done) => {
        const frame = () => {
          const visible = [...document.querySelectorAll(".messages article.message.assistant")].some((article) => article.textContent?.includes(text));
          if (visible) done(Date.now());
          else requestAnimationFrame(frame);
        };
        frame();
      }), text);
      const sent = Date.now();
      const response = await fetch(`${runtime.origin}/chats/${DESIGN.id}/v1/agent/reply`, {
        method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ token, text, progress: false }),
      });
      posts.push(Date.now() - sent);
      expect(response.status).toBe(202);
      samples.push((await shown) - sent);
      await page.waitForTimeout(500);
    }
    const scenario = `assistant reply on ${DESIGN.title} (${messageCount(DESIGN.id)} msgs, 760 KB history), 1 tab`;
    const rows = [
      record({ metric: "reply_to_visible_ms", scenario, unit: "ms", samples, budget: 500 }),
      record({ metric: "post_reply_response_ms", scenario, unit: "ms", samples: posts, budget: 500 }),
    ];
    for (const row of rows) expect.soft(row.p50, `${row.metric} (samples ${row.samples.join(", ")})`).toBeLessThanOrEqual(row.budget);
  } finally {
    await context.close();
  }
});
