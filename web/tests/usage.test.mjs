/**
 * How Mission Control words token usage and cost from `/v1/usage`: compact
 * token counts, cents, "~" on estimated cost, tokens only for a model with
 * no price, a chat's and a run's line, and the Usage page's rows, which show
 * credentials by label only.
 */

import assert from "node:assert/strict";
import test from "node:test";

import { translate } from "../app/lib/i18n.ts";
import { ASSISTANT } from "../app/lib/runtime-client.ts";
import { agentUsage, chatBreakdown, chatUsage, costLabel, formatCost, formatTokens, runUsage, usageDetail, usageLine, usageOverview } from "../app/lib/usage.ts";

const totals = (over = {}) => ({
  turns: 3,
  input_tokens: 11_500,
  output_tokens: 800,
  cache_read_tokens: 10_000,
  cache_write_tokens: 300,
  cost_usd: 0.0123,
  estimated_usd: 0,
  unpriced_turns: 0,
  ...over,
});

// A secret-looking value the daemon never sends, slipped in to prove only
// the named fields reach the page.
const LEAK = "sk-ant-FAKE-should-never-render-1234";

const report = {
  since: 0,
  total: totals({ turns: 9, cost_usd: 1.5, estimated_usd: 0.25, unpriced_turns: 1 }),
  groups: {
    credential: [
      { credential: "ANTHROPIC_API_KEY", provided: true, key: LEAK, ...totals({ cost_usd: 1.25 }) },
      { credential: "vault:backends/claude", provided: false, ...totals({ cost_usd: 0.25, estimated_usd: 0.25 }) },
      { credential: "unknown", provided: false, ...totals({ cost_usd: 0, unpriced_turns: 3 }) },
    ],
    conversation: [
      { ea_id: 0, conversation_id: "chat-1", title: "Release notes", secret: LEAK, ...totals() },
      { ea_id: 7, conversation_id: null, title: null, ...totals({ turns: 1 }) },
    ],
    run: [{ run_id: "run-42", team: "Summarize", ea_id: 0, env: { ANTHROPIC_API_KEY: LEAK }, ...totals({ estimated_usd: 0.01 }) }],
    day: [
      { day: "2026-12-22", ...totals() },
      { day: "2026-12-23", ...totals() },
    ],
  },
  prices: { as_of: "2026-11-03", note: "estimated_usd is from OMAR's bundled per-model price table" },
};

test("token counts read compactly", () => {
  assert.equal(formatTokens(0), "0");
  assert.equal(formatTokens(950), "950");
  assert.equal(formatTokens(1000), "1k");
  assert.equal(formatTokens(12_345), "12.3k");
  assert.equal(formatTokens(999_949), "999.9k");
  assert.equal(formatTokens(999_999), "1M");
  assert.equal(formatTokens(1_234_567), "1.2M");
});

test("cost reads in tenths of a cent under a dollar, cents above", () => {
  assert.equal(formatCost(0), "$0");
  assert.equal(formatCost(0.0004), "<$0.001");
  assert.equal(formatCost(0.0123), "$0.012");
  assert.equal(formatCost(1.234), "$1.23");
  assert.equal(formatCost(42), "$42.00");
});

test("an estimated cost is marked, and a model with no price shows tokens only", () => {
  assert.equal(costLabel(totals()), "$0.012");
  assert.equal(costLabel(totals({ estimated_usd: 0.002 })), "~$0.012");
  assert.equal(costLabel(totals({ cost_usd: 0, unpriced_turns: 3 })), null);
  assert.equal(usageLine(totals({ cost_usd: 0, unpriced_turns: 3 })), "12.3k tokens");
  // Some priced turns: their cost still shows, marked as a lower bound.
  assert.equal(costLabel(totals({ unpriced_turns: 1 })), "$0.012+");
  assert.equal(costLabel(totals({ estimated_usd: 0.002, unpriced_turns: 1 })), "~$0.012+");
});

test("a line says tokens and cost, compact for the run's stats, nothing when unused", () => {
  assert.equal(usageLine(totals()), "12.3k tokens · $0.012");
  assert.equal(usageLine(totals({ estimated_usd: 0.01 }), undefined, true), "12.3k · ~$0.012");
  assert.equal(usageLine(totals({ turns: 0 })), null);
  assert.equal(usageLine(undefined), null);
  const zh = (key, vars) => translate("zh", key, vars);
  assert.equal(usageLine(totals(), zh), "12.3k token · $0.012");
});

test("hover text splits the tokens and says what is estimated or unpriced", () => {
  assert.equal(usageDetail(totals(), "2026-11-03"), "3 turns: 11.5k in (10k cache read, 300 cache write), 800 out");
  const detail = usageDetail(totals({ estimated_usd: 0.004, unpriced_turns: 2 }), "2026-11-03");
  assert.match(detail, /~ includes \$0\.004 estimated from the price table as of 2026-11-03/);
  assert.match(detail, /2 turns on a model with no known price: tokens only/);
});

test("a chat finds its usage by id, a run by run id", () => {
  assert.equal(chatUsage(report, "chat-1")?.title, "Release notes");
  assert.equal(chatUsage(report, ""), undefined);
  assert.equal(chatUsage(null, "chat-1"), undefined);
  assert.equal(runUsage(report, "run-42")?.team, "Summarize");
  assert.equal(runUsage(report, undefined), undefined);
  assert.equal(runUsage({ ...report, groups: {} }, "run-42"), undefined);
});

test("a chat breaks down into its assistant, each worker and each run, which add up", () => {
  const chat = { ea_id: 0, conversation_id: "chat-1", title: "Release notes", ...totals({ input_tokens: 10_000, output_tokens: 0, cost_usd: 1, estimated_usd: 0.25 }) };
  const part = (input_tokens, cost_usd, over = {}) => totals({ input_tokens, output_tokens: 0, cost_usd, ...over });
  const split = {
    ...report,
    groups: {
      conversation: [chat],
      agent: [
        { ea_id: 0, agent: "docs", team: null, main: false, ...part(2_000, 0.25, { estimated_usd: 0.25 }) },
        { ea_id: 0, agent: "ea", team: null, main: true, ...part(5_000, 0.5) },
        // Another chat's worker of the same name.
        { ea_id: 7, agent: "docs", team: null, main: false, ...part(900_000, 9) },
      ],
      run: [
        { run_id: "0123456789", team: "Review", ea_id: 0, ...part(3_000, 0.25) },
        { run_id: "other", team: "Review", ea_id: 7, ...part(900_000, 9) },
      ],
    },
  };
  assert.deepEqual(
    chatBreakdown(split, chat).map((row) => [row.label, row.line]),
    [
      ["Main agent", "5k tokens · $0.500"],
      ["docs", "2k tokens · ~$0.250"],
      ["Workflow Review · 01234567", "3k tokens · $0.250"],
    ],
  );
  assert.equal(usageLine(chat), "10k tokens · ~$1.00");
  // Each agent's window reads the same rows.
  assert.equal(agentUsage(split, "chat-1", "docs")?.input_tokens, 2_000);
  assert.equal(agentUsage(split, "chat-1", ASSISTANT)?.input_tokens, 5_000);
  assert.equal(agentUsage(split, "chat-1", "ea"), undefined);
  assert.equal(agentUsage(split, "chat-1", "gone"), undefined);
  assert.equal(agentUsage(split, "chat-1", null), undefined);
  assert.equal(agentUsage(null, "chat-1", "docs"), undefined);
});

test("the Usage page lists credentials, days newest first, chats and runs", () => {
  const page = usageOverview(report);
  assert.deepEqual(page.total, {
    key: "total",
    label: "Total",
    badge: null,
    line: "12.3k tokens · ~$1.50+",
    detail: page.total.detail,
  });
  assert.deepEqual(
    page.credentials.map((row) => [row.label, row.badge, row.line]),
    [
      ["ANTHROPIC_API_KEY", "provided key", "12.3k tokens · $1.25"],
      ["vault:backends/claude", null, "12.3k tokens · ~$0.250"],
      ["unknown", null, "12.3k tokens"],
    ],
  );
  assert.deepEqual(page.days.map((row) => row.label), ["2026-12-23", "2026-12-22"]);
  assert.deepEqual(page.chats.map((row) => row.label), ["Release notes", "No chat (OMAR agent 7)"]);
  assert.deepEqual(page.runs.map((row) => [row.label, row.line]), [["Summarize · run-42", "12.3k tokens · ~$0.012"]]);
  assert.match(page.pricesNote, /^~ marks cost estimated from OMAR's price table as of 2026-11-03, for turns whose backend reported none; \+ marks/);
  assert.match(usageOverview(report, (key, vars) => translate("zh", key, vars)).pricesNote, /2026-11-03 的价格表估算/);
});

test("nothing but labels reaches the page: no field the page does not name", () => {
  const shown = JSON.stringify(usageOverview(report));
  assert.doesNotMatch(shown, /sk-ant-/);
  assert.ok(!shown.includes(LEAK));
});
