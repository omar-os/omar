/**
 * The chat's worker agents and the notice of those waiting on a prompt.
 */

import assert from "node:assert/strict";
import test from "node:test";

import { agentState, formatAge, parseChatAgents, trackBlocked } from "../app/lib/agents.ts";

test("a prompt outranks a finished task, and a finished task outranks the screen", () => {
  assert.equal(agentState({ health: "blocked_on_prompt", status: "completed" }), "blocked_on_prompt");
  assert.equal(agentState({ health: "idle", status: "completed" }), "finished");
  assert.equal(agentState({ health: "running", status: "failed" }), "failed");
  assert.equal(agentState({ health: "running", status: "cancelled" }), "failed");
  assert.equal(agentState({ health: "idle", status: "running" }), "idle");
  assert.equal(agentState({ health: "running", status: null }), "running");
});

test("an age is as coarse as a list row has room for", () => {
  assert.equal(formatAge(-5), "0s");
  assert.equal(formatAge(42_000), "42s");
  assert.equal(formatAge(12 * 60_000 + 30_000), "12m");
  assert.equal(formatAge(3 * 3_600_000), "3h");
  assert.equal(formatAge(3 * 3_600_000 + 5 * 60_000), "3h 5m");
  assert.equal(formatAge(50 * 3_600_000), "2d");
});

test("the agent list keeps what parses and fills what is missing", () => {
  const agents = parseChatAgents({
    agents: [
      { name: "fix-flake", backend: "claude", health: "running", status: "running", task: "Fix it", project: { id: 1, name: "Bugs" }, parent: null, started: 1700000000, last_output: "ok" },
      { name: "bare" },
      { backend: "claude" },
    ],
  });
  assert.equal(agents.length, 2);
  assert.deepEqual(agents[0].project, { id: 1, name: "Bugs" });
  assert.deepEqual(agents[1], {
    name: "bare", backend: null, health: "running", status: null, task: "",
    project: null, parent: null, started: null, last_output: "",
  });
  assert.deepEqual(parseChatAgents({ error: "nope" }), []);
  assert.deepEqual(parseChatAgents(null), []);
});

test("a dismissal holds while the agent stays blocked and ends with the block", () => {
  let state = trackBlocked({ since: new Map(), dismissed: new Set() }, ["a", "b"], 1000);
  assert.equal(state.since.get("a"), 1000);
  state = { ...state, dismissed: new Set(["a"]) };

  // Still blocked: still dismissed, and its clock keeps its start.
  state = trackBlocked(state, ["a", "b"], 5000);
  assert.ok(state.dismissed.has("a"));
  assert.equal(state.since.get("a"), 1000);

  // Answered, then blocked again: a new block, shown, with a new clock.
  state = trackBlocked(state, ["b"], 6000);
  assert.ok(!state.dismissed.has("a"));
  assert.ok(!state.since.has("a"));
  state = trackBlocked(state, ["a", "b"], 7000);
  assert.ok(!state.dismissed.has("a"));
  assert.equal(state.since.get("a"), 7000);
  assert.equal(state.since.get("b"), 1000);
});
