import assert from "node:assert/strict";
import test from "node:test";
import { buildSpans, compareStarts, extendFutureLimit, firingComponents, futureEvents, stepSelection, tagLabel } from "../app/lib/run-trace.ts";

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

const at = (timestamp, microstep = 0) => ({ timestamp, microstep });
const ev = (kind, tag, payload = {}) => ({ segment: "a", elapsed_us: 1, event: { sequence: 1, kind, tag, payload } });
test("compare exact tags and reaction IDs regardless of order, counting each start once", () => {
  const trace = buildSpans(["b", "a"].map(reaction => ev("reaction_started", at(10, 1), { reaction, invocation_id: reaction })));
  const compare = (reactions, tag = at(10, 1)) => compareStarts(trace, { steps: [{ ...tag, reactions }], truncated: false });
  assert.match(compare(["reaction::a", "b"]), /All starts match/);
  assert.match(compare(["a", "b", "b", "c"]), /4 projected · 2 recorded · 2 matched. First missing start: b at 10ns:1/);
  assert.match(compare(["a", "b"], at(10, 2)), /0 matched.*2 outside the projection/);
  assert.match(compare(["other.a", "b"]), /1 matched.*other.a/);
  assert.match(compare(["a"], at(2 ** 54)), /needs a complete projection/);
});

test("incomplete projections, missing starts and resumed traces cannot claim a match", () => {
  const steps = [{ ...at(10), reactions: ["a"] }];
  const payload = { reaction: "a", invocation_id: "1" };
  const row = ev("reaction_started", at(10), payload);
  const incomplete = ev("reaction_completed", at(10), payload);
  assert.match(compareStarts(buildSpans([row]), { steps, truncated: true }), /needs a complete projection/);
  assert.match(compareStarts(buildSpans([incomplete]), { steps }), /needs a complete projection/);
  assert.match(compareStarts(buildSpans([row, { ...row, segment: "b" }]), { steps }), /needs a complete projection/);
});

const queue = (...queued) => ev("queue_changed", null, { queued });
const tick = timestamp => ({ tag: at(timestamp), events: [{ name: "tick", period: 10, reactions: ["reaction::poll"] }] });

test("an infinite timer is bounded to the window and refills as its tags are realized", () => {
  const rows = [queue(tick(5), { tag: at(7, 1), events: [{ name: "retry", period: null, reactions: [] }] })];
  const first = futureEvents(rows, 10);
  assert.equal(first.length, 10);
  assert.deepEqual(first.slice(0, 3).map(e => [e.name, tagLabel(e.tag), e.projected]),
    [["tick", "5ns:0", false], ["retry", "7ns:1", false], ["tick", "15ns:0", true]]);
  assert.equal(tagLabel(first.at(-1).tag), "85ns:0");
  // Tag 5 happened; the runtime has not reported its re-armed queue yet.
  const after = futureEvents([...rows, ev("tag_advanced", at(5))], 10);
  assert.equal(after.length, 10);
  assert.deepEqual(after.slice(0, 2).map(e => [e.name, tagLabel(e.tag)]), [["retry", "7ns:1"], ["tick", "15ns:0"]]);
  assert.equal(tagLabel(after.at(-1).tag), "95ns:0");
  // Long past the reported queue, the projection still lands on the period.
  assert.equal(tagLabel(futureEvents([...rows, ev("tag_advanced", at(41))], 1)[0].tag), "45ns:0");
});

test("a finite queue shows only what is scheduled, and an ended run has no future", () => {
  const rows = [queue({ tag: at(3), events: [{ name: "go", reactions: [] }] })];
  assert.deepEqual(futureEvents(rows, 10).map(e => e.key), ["go@3ns:0"]);
  assert.deepEqual(futureEvents([...rows, ev("tag_advanced", at(3))], 10), []);
  assert.deepEqual(futureEvents([queue(tick(5)), ev("run_failed", null)], 10), []);
  assert.deepEqual(futureEvents([], 10), []);
});

test("scrolling to the end grows the window by ten only while it is full", () => {
  assert.equal(extendFutureLimit(10, 10), 20);
  assert.equal(extendFutureLimit(20, 20), 30);
  assert.equal(extendFutureLimit(10, 4), 10);
  assert.equal(futureEvents([queue(tick(0))], extendFutureLimit(10, 10)).length, 20);
});

test("a recorded event lights its reaction, its triggers and the trigger edges", () => {
  const graph = {
    reactions: [
      { id: "reaction::flow.respond", name: "flow.respond", triggers: ["timer::flow.beat", "port::flow.request"] },
      { id: "reaction::flow.other", name: "flow.other", triggers: ["port::flow.request"] },
      { id: "reaction::team.task.0", name: "task.0", triggers: [] },
    ],
    edges: [
      { id: "t1", kind: "trigger", source: "timer::flow.beat", target: "reaction::flow.respond" },
      { id: "t2", kind: "trigger", source: "port::flow.request", target: "reaction::flow.respond" },
      { id: "t3", kind: "trigger", source: "port::flow.request", target: "reaction::flow.other" },
      { id: "e1", kind: "effect", source: "reaction::flow.respond", target: "port::flow.out" },
    ],
  };
  assert.deepEqual([...firingComponents(graph, "flow.respond")].sort(),
    ["port::flow.request", "reaction::flow.respond", "t1", "t2", "timer::flow.beat"]);
  // The trace's prefixed name is the same reaction.
  assert.ok(firingComponents(graph, "reaction::flow.other").has("t3"));
  // An id that carries the instance the runtime's name does not.
  assert.deepEqual([...firingComponents(graph, "reaction::task.0")], ["reaction::team.task.0"]);
  // Another topology's reaction lights nothing rather than dimming everything.
  assert.equal(firingComponents(graph, "gone").size, 0);
});

test("arrow traversal steps through displayed events and holds at the ends", () => {
  const keys = ["a", "b", "c"];
  assert.equal(stepSelection(keys, "b", 1), "c");
  assert.equal(stepSelection(keys, "b", -1), "a");
  assert.equal(stepSelection(keys, "c", 1), "c");
  assert.equal(stepSelection(keys, "a", -1), "a");
  // A selection that is no longer shown (filtered or collapsed) re-enters at an end.
  assert.equal(stepSelection(keys, "x", 1), "a");
  assert.equal(stepSelection(keys, "x", -1), "c");
  assert.equal(stepSelection([], "x", 1), "x");
});
