import { expect, test } from "@playwright/test";

import { DESIGN, LONG, SHORT, history, shownOnOpen } from "./chat-fixtures.mjs";
import { openTabs, settleOn, switchTo, type Visibility } from "./mission-control";
import { NetworkProbe, longTasks } from "./probe";
import { record } from "./results";
import { startRuntime, type Runtime } from "./runtime";

/**
 * Switching from a short chat to a large one, in one tab and among several
 * tabs on the same origin. Chrome gives a host 6 HTTP/1.1 connections shared
 * by every tab, and each tab holds a chat stream open; when they are all
 * held, the switch's requests queue until one frees (~14 s seen in use).
 *
 * Budgets that hold on any machine are asserted exactly (connections held,
 * requests, bytes, history writes); wall time gets a generous limit that only
 * a stall of seconds breaks.
 */

const PORT = Number(process.env.PERF_PORT ?? 7471);
const REPS = Number(process.env.PERF_REPS ?? 3);
const SWITCH_BUDGET_MS = 2000;
/** A request that waited this long for a socket was queued behind others. */
const BLOCKED_BUDGET_MS = 500;
/** Streams held when the switch starts. Over 4 leaves the switch under 2 of 6 sockets. */
const HELD_BUDGET = 4;
/** Selecting a chat persists the choice once. */
const WRITES_BUDGET = 1;

const messageCount = (id: string) => history().conversations.find((chat) => chat.id === id)!.messages.length;
const chatBytes = (id: string) => JSON.stringify(history().conversations.find((chat) => chat.id === id)).length;

const SCENARIOS: { tabs: number; background: Visibility }[] = [
  { tabs: 1, background: "visible" },
  { tabs: 4, background: "hidden" },
  { tabs: 4, background: "visible" },
  { tabs: 6, background: "hidden" },
  { tabs: 6, background: "visible" },
];

let runtime: Runtime;

test.beforeAll(async () => {
  runtime = await startRuntime(PORT);
  // A long-running runtime has opened each chat before; register their OMAR agents
  // now so the first measured switch does not include that one-off cost.
  for (const chat of [DESIGN, LONG, SHORT]) {
    const response = await fetch(`${runtime.origin}/v1/chats/${chat.id}/activate`, { method: "POST", body: "{}" });
    expect(response.status).toBe(200);
  }
});

test.afterAll(async () => {
  await runtime?.close();
});

for (const { tabs, background } of SCENARIOS) {
  test(`switch chats with ${tabs} tab${tabs > 1 ? "s" : ""}, others ${background}`, async ({ browser }) => {
    test.setTimeout(60_000 + REPS * 2 * 45_000);
    // Six visible windows hold six streams, all of Chrome's sockets for the
    // host: no client change short of sharing one stream between tabs (or
    // HTTP/2) frees one. Kept to show if that ever changes.
    test.fail(tabs >= 6 && background === "visible", "six visible tabs hold every socket");
    const label = `${tabs} tab${tabs > 1 ? "s" : ""} (others ${background})`;
    const { context, pages, openMs, loaded } = await openTabs(browser, runtime.origin, tabs, background, SHORT.title);
    const page = pages[0];
    const probe = new NetworkProbe();
    try {
      const opened = record({ metric: "open_tab_ms", scenario: `open tabs one by one, ${label}`, unit: "ms", samples: openMs, budget: 5000 });
      if (!loaded) {
        // The front tab cannot even list its chats: every switch would stall.
        for (const target of [DESIGN, LONG]) {
          record({ metric: "switch_to_transcript_ms", scenario: `switch ${SHORT.title} -> ${target.title}, ${label}`, unit: "ms", samples: [30_000], budget: SWITCH_BUDGET_MS, detail: { stalled: "a tab never listed its chats", openMs } });
        }
        expect(opened.max, `a tab never listed its chats (open ms: ${openMs.join(", ")})`).toBeLessThan(20_000);
        return;
      }
      await probe.attach(pages, context);
      await settleOn(page, SHORT.title, messageCount(SHORT.id));
      for (const target of [DESIGN, LONG]) {
        const scenario = `switch ${SHORT.title} -> ${target.title}, ${label}`;
        const samples = { ms: [] as number[], blocked: [] as number[], held: [] as number[], connections: [] as number[], requests: [] as number[], bytes: [] as number[], writes: [] as number[], longTask: [] as number[], blocking: [] as number[] };
        const runs = [];
        for (let rep = 0; rep < REPS; rep += 1) {
          await settleOn(page, SHORT.title, messageCount(SHORT.id));
          // Let polls and stream replays from getting here finish.
          await page.waitForTimeout(1500);
          runtime.takeWrites();
          const held = await runtime.heldNow();
          runtime.takeConnections();
          const since = await page.evaluate(() => performance.now());
          probe.start();
          const result = await switchTo(page, target.title, shownOnOpen(target.id));
          // Requests the switch started but the frame did not wait for (a
          // program check, a history refresh) still belong to it.
          await page.waitForTimeout(1000);
          const requests = probe.stop();
          const connections = runtime.takeConnections();
          const writes = runtime.takeWrites();
          const tasks = await longTasks(page, since);
          const mine = requests.filter((request) => request.tab === 0);
          samples.ms.push(result.ms);
          samples.blocked.push(Math.max(0, ...mine.map((request) => request.blockedMs)));
          samples.held.push(held);
          samples.connections.push(connections.max);
          samples.requests.push(mine.length);
          samples.bytes.push(mine.reduce((sum, request) => sum + request.bytes, 0));
          samples.writes.push(writes);
          samples.longTask.push(tasks.maxMs);
          samples.blocking.push(tasks.blockingMs);
          runs.push({ ...result, held, connections, writes, longTasks: tasks, requests });
        }
        const detail = { tabs, background, target: target.title, messages: messageCount(target.id), chatBytes: chatBytes(target.id), openMs, runs };
        const rows = [
          record({ metric: "switch_to_transcript_ms", scenario, unit: "ms", samples: samples.ms, budget: SWITCH_BUDGET_MS, detail }),
          record({ metric: "request_blocked_max_ms", scenario, unit: "ms", samples: samples.blocked, budget: BLOCKED_BUDGET_MS }),
          record({ metric: "connections_held_at_click", scenario, unit: "count", samples: samples.held, budget: HELD_BUDGET }),
          record({ metric: "connections_max", scenario, unit: "count", samples: samples.connections, budget: 6 }),
          record({ metric: "requests_per_switch", scenario, unit: "count", samples: samples.requests, budget: 16 }),
          // The chat's own replay, once, plus small JSON and a program check.
          record({ metric: "bytes_per_switch", scenario, unit: "bytes", samples: samples.bytes, budget: Math.round(chatBytes(target.id) * 1.2 + 50_000) }),
          record({ metric: "history_writes_per_switch", scenario, unit: "count", samples: samples.writes, budget: WRITES_BUDGET }),
          record({ metric: "long_task_max_ms", scenario, unit: "ms", samples: samples.longTask, budget: 1000 }),
          record({ metric: "total_blocking_ms", scenario, unit: "ms", samples: samples.blocking, budget: 1500 }),
        ];
        for (const row of rows) {
          expect.soft(row.p50, `${row.metric}: ${scenario} (samples ${row.samples.join(", ")})`).toBeLessThanOrEqual(row.budget);
        }
        expect.soft(samples.ms.every((ms) => ms < 30_000), `${scenario} never showed the transcript`).toBe(true);
      }
    } finally {
      await probe.detach();
      await context.close();
    }
  });
}
