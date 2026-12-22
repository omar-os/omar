/**
 * An agent's event log folded into its chat: deltas and finals, streamed tool
 * output, approvals and their answers, and the main chat's interleaving.
 */

import assert from "node:assert/strict";
import test from "node:test";

import {
  diffStats,
  foldRecords,
  inMainChat,
  interleave,
  mergeRecords,
  parseRecord,
  toolSummary,
  usageLine,
} from "../app/lib/agent-events.ts";
import { agentEventsBase, ASSISTANT } from "../app/lib/runtime-client.ts";

let seq = 0;
const at = (event) => ({ seq: ++seq, ts: 1_800_000_000_000 + seq, ...event });

test("message deltas append until the final replaces them", () => {
  seq = 0;
  const records = [
    at({ kind: "message", id: "m1", text: "Hel", delta: true }),
    at({ kind: "message", id: "m1", text: "lo", delta: true }),
  ];
  let folded = foldRecords(records);
  assert.deepEqual(folded.items.map((item) => [item.type, item.text, item.streaming]), [["message", "Hello", true]]);

  records.push(at({ kind: "message", id: "m1", text: "Hello, world.", delta: false }));
  folded = foldRecords(records);
  assert.equal(folded.items.length, 1);
  assert.equal(folded.items[0].text, "Hello, world.");
  assert.equal(folded.items[0].streaming, false);
  // The item keeps the place of its first delta.
  assert.equal(folded.items[0].seq, 1);
  // A replayed delta after the final changes nothing.
  records.push({ ...records[0], seq: 99 });
  assert.equal(foldRecords(records).items[0].text, "Hello, world.");
});

test("thinking folds like a message and stays its own item", () => {
  seq = 0;
  const folded = foldRecords([
    at({ kind: "thinking", id: "t", text: "consider ", delta: true }),
    at({ kind: "message", id: "t", text: "answer", delta: false }),
    at({ kind: "thinking", id: "t", text: "options", delta: true }),
  ]);
  assert.deepEqual(folded.items.map((item) => [item.type, item.text]), [["thinking", "consider options"], ["message", "answer"]]);
});

test("tool output appends to its call and the result replaces it", () => {
  seq = 0;
  const records = [
    at({ kind: "tool_call", id: "c1", name: "Bash", input: { command: "cargo test" } }),
    at({ kind: "tool_output", id: "c1", text: "running 3 tests\n" }),
    at({ kind: "tool_output", id: "c1", text: "test a ... ok\n" }),
  ];
  let [tool] = foldRecords(records).items;
  assert.equal(tool.type, "tool");
  assert.equal(tool.output, "running 3 tests\ntest a ... ok\n");
  assert.equal(tool.result, undefined);

  records.push(at({ kind: "tool_result", id: "c1", output: "3 passed", exit_code: 0, error: false, truncated: false }));
  [tool] = foldRecords(records).items;
  assert.equal(tool.output, "3 passed");
  assert.deepEqual(tool.result, { output: "3 passed", exit_code: 0, error: false, truncated: false });
});

test("an approval is answered by its resolution, and status and usage keep the latest", () => {
  seq = 0;
  const folded = foldRecords([
    at({ kind: "status", state: "busy" }),
    at({ kind: "approval_request", id: "a1", tool: "Bash", input: { command: "rm -rf build" }, reason: "deletes files" }),
    at({ kind: "approval_request", id: "a2", tool: "Write", input: { file_path: "x" } }),
    at({ kind: "status", state: "blocked", detail: "waiting on approval" }),
    at({ kind: "approval_resolution", id: "a1", decision: "deny", by: "operator" }),
    at({ kind: "usage", model: "claude-opus-5-5", input_tokens: 12_345, output_tokens: 678, cost_usd: 0.0412 }),
    at({ kind: "error", message: "rate limited" }),
  ]);
  const [first, second, error] = folded.items;
  assert.deepEqual(first.resolution, { decision: "deny", by: "operator" });
  assert.equal(second.resolution, undefined);
  assert.equal(error.type, "error");
  assert.deepEqual(folded.status, { state: "blocked", detail: "waiting on approval" });
  assert.equal(usageLine(folded.usage), "claude-opus-5-5 · 12k in · 678 out · $0.041");
});

test("history and the live tail merge by seq, dropping deltas a final covers", () => {
  seq = 0;
  const d1 = at({ kind: "message", id: "m", text: "a", delta: true });
  const d2 = at({ kind: "message", id: "m", text: "b", delta: true });
  const final = at({ kind: "message", id: "m", text: "ab", delta: false });
  const out = at({ kind: "tool_output", id: "c", text: "x" });
  const result = at({ kind: "tool_result", id: "c", output: "x", error: false, truncated: false });
  const later = at({ kind: "error", message: "boom" });
  // A page of history, then a stream that starts earlier than it ends.
  const merged = mergeRecords([final, result], [d1, d2, final, out, result, later]);
  assert.deepEqual(merged.map((record) => record.seq), [3, 5, 6]);
  // Older history prepended keeps the order.
  const older = { seq: 0, ts: 0, kind: "user", id: "u", text: "hi", origin: "operator" };
  assert.deepEqual(mergeRecords(merged, [older]).map((record) => record.seq), [0, 3, 5, 6]);
});

test("the main chat hides what it already shows, and its narration", () => {
  seq = 0;
  const { items } = foldRecords([
    at({ kind: "user", id: "u", text: "hi", origin: "operator" }),
    at({ kind: "thinking", id: "t", text: "hmm", delta: false }),
    at({ kind: "message", id: "m", text: "Let me look.", delta: false }),
    at({ kind: "tool_call", id: "c1", name: "Bash", input: { command: "ls" } }),
    at({ kind: "tool_call", id: "c2", name: "mcp__omar__omar_reply", input: { text: "Done" } }),
    at({ kind: "tool_result", id: "c2", output: "ok", error: false, truncated: false }),
    at({ kind: "file_change", path: "a.txt", diff: "+x", truncated: false }),
    // A reply that needs the operator's approval waits on it: that shows.
    at({ kind: "tool_call", id: "c3", name: "mcp__omar__omar_reply", input: { text: "Later" } }),
    at({ kind: "approval_request", id: "a1", tool: "mcp__omar__omar_reply", input: { text: "Later" } }),
  ]);
  assert.deepEqual(items.filter(inMainChat).map((item) => item.type), ["thinking", "tool", "file_change", "approval"]);
});

test("items go before the message whose agent_seq covers them, the rest after the last", () => {
  const item = (s) => ({ type: "error", seq: s, message: String(s) });
  const items = [1, 2, 5, 6, 9, 12].map(item);
  const messages = [
    { id: "a", agent_seq: 2 },
    { id: "b", agent_seq: 6 },
    { id: "c" },
    { id: "d", agent_seq: 9 },
  ];
  const thread = interleave(messages, items).map((entry) =>
    entry.kind === "message" ? entry.message.id : entry.items.map((i) => i.seq).join(","),
  );
  // 1 and 2 predate the first message: earlier history, left out.
  assert.deepEqual(thread, ["a", "5,6", "b", "c", "9", "d", "12"]);
  // A runtime without agent_seq puts everything after the last message.
  assert.deepEqual(
    interleave([{ id: "x" }], items).map((entry) => entry.kind),
    ["message", "actions"],
  );
});

test("records off the wire are checked and summaries read like Claude Code's", () => {
  assert.equal(parseRecord({ seq: 1, ts: 0, kind: "nope" }), null);
  assert.equal(parseRecord("x"), null);
  assert.equal(parseRecord({ seq: 1, ts: 0, kind: "error", message: "m" }).kind, "error");
  assert.equal(toolSummary("Bash", { command: "cargo  test\n --all", description: "Run tests" }), "cargo test --all");
  assert.equal(toolSummary("Edit", { file_path: "/src/main.rs", old_string: "a" }), "/src/main.rs");
  assert.equal(toolSummary("shell", { command: ["bash", "-lc", "ls"] }), "bash -lc ls");
  assert.equal(toolSummary("Other", { a: 1 }), '{"a":1}');
  assert.equal(toolSummary("Other", null), "");
  assert.deepEqual(diffStats("--- a/x\n+++ b/x\n@@ -1 +1,2 @@\n-old\n+new\n+more\n ctx"), { added: 2, removed: 1 });
  assert.equal(agentEventsBase("http://h:1/", ASSISTANT), "http://h:1/v1/agent");
  assert.equal(agentEventsBase("http://h:1", "team.a/b"), "http://h:1/v1/agents/team.a%2Fb");
});
