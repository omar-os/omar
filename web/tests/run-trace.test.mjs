import assert from "node:assert/strict";
import test from "node:test";
import { buildSpans, tagLabel } from "../app/lib/run-trace.ts";

test("interleaved invocations at one tag and resumed IDs retain their own values", () => {
  const row = (segment, id, kind, payload = {}) => ({
    segment, elapsed_us: 1, event: { sequence: 1, kind, tag: { timestamp: 4000000000, microstep: 0 },
      payload: { invocation_id: id, reaction: "reaction::quote.sum", ...payload } }
  });
  const spans = buildSpans([
    row("a","1","reaction_started",{inputs:{n:3}}),row("a","2","reaction_started"),
    row("a","2","reaction_completed",{writes:{fee:5}}),row("a","1","reaction_completed",{writes:{n:24}}),
    row("b","1","reaction_started",{inputs:{n:4}}),row("b","9","tag_advanced")
  ]);
  assert.equal(spans.length,3);
  assert.deepEqual(spans[0].start.event.payload.inputs,{n:3});
  assert.deepEqual(spans[0].end.event.payload.writes,{n:24});
  assert.deepEqual(spans[1].end.event.payload.writes,{fee:5});
  assert.equal(spans[2].end,undefined);
  assert.equal(tagLabel(spans[0].tag),"4s:0");
});
