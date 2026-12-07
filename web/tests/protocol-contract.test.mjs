/**
 * Contract tests over a diagram snapshot captured from a real `omar serve` run.
 *
 * The point is drift: the TypeScript protocol and the Rust serialiser are
 * written apart and nothing in either language ties them together. If the
 * runtime renames a field or changes an id convention, the golden file stops
 * matching what the client and renderer require and these fail. Conformance
 * catches the same drift against a live daemon; this catches it in seconds,
 * without a Rust or Lean build.
 */

import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";

import { startFakeServe, INVALID_MARKER } from "./fake-serve.mjs";
import { RUN_STATUSES, applyDiagramEvent, assertRunRecord, isRunFinished, parseInputValue, assertChatMessage } from "../app/lib/protocol.ts";
import { describeRunFailure } from "../app/lib/run-feedback.ts";

const golden = JSON.parse(
  await readFile(new URL("./fixtures/diagram-snapshot.v1.json", import.meta.url), "utf8"),
);

test("the captured snapshot matches diagram protocol v1", () => {
  assert.equal(golden.protocol_version, 1);
  assert.equal(typeof golden.team, "string");
  assert.equal(typeof golden.sequence, "number");
  assert.equal(typeof golden.status, "string");
  for (const field of ["agents", "ports", "reactions", "edges"]) {
    assert.ok(Array.isArray(golden[field]), `${field} is an array`);
    assert.ok(golden[field].length > 0, `${field} is populated`);
  }
});

test("ids follow the conventions the renderer resolves against", () => {
  for (const agent of golden.agents) {
    assert.match(agent.id, /^agent::/);
  }
  for (const port of golden.ports) {
    assert.match(port.id, /^port::/);
    assert.ok(
      ["input", "output", "action"].includes(port.kind),
      `port kind ${port.kind} is known`,
    );
    assert.equal(typeof port.type, "string");
    assert.ok("value" in port && "last_tag" in port && "delay" in port);
  }
  for (const reaction of golden.reactions) {
    assert.match(reaction.id, /^reaction::/);
    assert.equal(typeof reaction.order, "number");
    assert.equal(typeof reaction.contract, "string");
    assert.ok(
      ["idle", "running", "completed"].includes(reaction.status),
      `reaction status ${reaction.status} is known`,
    );
  }
});

test("every edge endpoint resolves to a node the diagram draws", () => {
  const ids = new Set([
    ...golden.ports.map((port) => port.id),
    ...golden.reactions.map((reaction) => reaction.id),
  ]);
  for (const edge of golden.edges) {
    assert.ok(ids.has(edge.source), `edge ${edge.id} source ${edge.source} resolves`);
    assert.ok(ids.has(edge.target), `edge ${edge.id} target ${edge.target} resolves`);
    assert.ok(
      ["connection", "trigger", "effect"].includes(edge.kind),
      `edge kind ${edge.kind} is known`,
    );
    // Null is a plain connection, which costs nothing; a number is what
    // `after` bought, with 0 meaning a microstep.
    assert.ok(edge.delay === null || typeof edge.delay === "number");
  }
  const agentIds = new Set(golden.agents.map((agent) => agent.id));
  for (const reaction of golden.reactions) {
    assert.ok(agentIds.has(reaction.agent), `${reaction.id} names a real agent`);
  }
});

test("the demo fixture is the captured topology, not an invented one", async () => {
  // A hand-written fixture drifting from the runtime is how this repo came to
  // document a CLI that never existed. Keep them pinned together.
  const fixtures = await readFile(new URL("../app/lib/fixtures.ts", import.meta.url), "utf8");
  for (const reaction of golden.reactions) {
    assert.ok(
      fixtures.includes(`id: "${reaction.id}"`),
      `fixture carries ${reaction.id}`,
    );
  }
  for (const port of golden.ports) {
    assert.ok(fixtures.includes(`id: "${port.id}"`), `fixture carries ${port.id}`);
  }
  assert.match(fixtures, /export const reviewProgram = `team ReviewFlow\[/);
});

test("the client accepts every run status the daemon can send", async () => {
  // What the daemon can send is no longer scraped out of its source: the list
  // below is generated from the Rust enum, and `cargo test` fails when the
  // committed copy is stale.
  //
  // Naming the status is still not enough. `stopped` reached the union while
  // the parser kept its own hand-written list, so a stopped run arrived as an
  // unreadable one and the page sat on a run that had already ended.
  const record = {
    run_id: "run-1",
    team: "Cadence",
    diagram_address: null,
    started_at: 0,
    finished_at: null,
    error: null,
  };
  for (const status of RUN_STATUSES) {
    assert.equal(assertRunRecord({ ...record, status }).status, status);
  }

  // A stop is an ending; asking for one is not.
  assert.ok(isRunFinished("stopped"), "a stopped run has ended");
  assert.ok(!isRunFinished("stopping"), "a stopping run has not ended yet");
  assert.ok(isRunFinished("hard_stopped"), "a hard-stopped run has ended");
});

test("run admission accepts a program and reports where to observe it", async () => {
  const fake = await startFakeServe({ stepMs: 5 });
  try {
    const created = await fetch(`${fake.url}/v1/runs`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        program: "team ReviewFlow[planner : Codex] {} main ReviewFlow { flow = ReviewFlow() }",
        inputs: { "flow.request": "Review the release plan" },
      }),
    });
    assert.equal(created.status, 201);
    const record = await created.json();
    assert.equal(record.team, "ReviewFlow");
    assert.equal(record.status, "running");
    assert.match(record.diagram_address, /^127\.0\.0\.1:\d+$/);
    assert.equal(typeof record.run_id, "string");

    // The address is opaque to the client beyond "the run is observable there".
    const snapshot = await fetch(`http://${record.diagram_address}/v1/diagram`);
    assert.equal(snapshot.status, 200);
    const body = await snapshot.json();
    assert.equal(body.protocol_version, 1);
    assert.equal(
      body.ports.find((port) => port.name === "flow.request").value,
      "Review the release plan",
    );

    const listed = await (await fetch(`${fake.url}/v1/runs/${record.run_id}`)).json();
    assert.equal(listed.run_id, record.run_id);
    assert.equal((await fetch(`${fake.url}/v1/runs/nope`)).status, 404);
  } finally {
    await fake.close();
  }
});

test("a rejected program surfaces the compiler diagnostic", async () => {
  const fake = await startFakeServe({ stepMs: 5 });
  try {
    const response = await fetch(`${fake.url}/v1/runs`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ program: `team Broken( ${INVALID_MARKER}`, inputs: {} }),
    });
    assert.equal(response.status, 400);
    const body = await response.json();
    assert.match(body.error, /omarc failed/);
  } finally {
    await fake.close();
  }
});

test("a run drives to completion over the event stream", async () => {
  const fake = await startFakeServe({ stepMs: 5 });
  try {
    const record = await (
      await fetch(`${fake.url}/v1/runs`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({
          program: "team ReviewFlow {} main ReviewFlow { flow = ReviewFlow() }",
          inputs: {},
        }),
      })
    ).json();

    const kinds = await collectEvents(`http://${record.diagram_address}/v1/events`);
    assert.ok(kinds.includes("run_started"), "run_started observed");
    assert.ok(kinds.includes("reaction_started"), "reaction_started observed");
    assert.ok(kinds.includes("reaction_completed"), "reaction_completed observed");
    assert.equal(kinds.at(-1), "run_completed");

    const finished = await (await fetch(`${fake.url}/v1/runs/${record.run_id}`)).json();
    assert.equal(finished.status, "completed");
  } finally {
    await fake.close();
  }
});

/** Read the SSE stream until `run_completed`, returning the event kinds in order. */
async function collectEvents(url, timeoutMs = 15_000) {
  const response = await fetch(url);
  const reader = response.body.getReader();
  const decoder = new TextDecoder();
  const kinds = [];
  let buffer = "";
  const deadline = Date.now() + timeoutMs;
  while (kinds.at(-1) !== "run_completed") {
    if (Date.now() > deadline) {
      await reader.cancel();
      throw new Error(`timed out waiting for run_completed; saw ${kinds.join(", ")}`);
    }
    const { value, done } = await reader.read();
    if (done) break;
    buffer += decoder.decode(value, { stream: true });
    for (const line of buffer.split("\n")) {
      const match = /^event: (.+)$/.exec(line.trim());
      if (match) kinds.push(match[1]);
    }
    buffer = buffer.slice(buffer.lastIndexOf("\n") + 1);
  }
  await reader.cancel();
  return kinds;
}

test("a selection rides with the message and is bounded", async () => {
  const fake = await startFakeServe({ stepMs: 5 });
  try {
    const post = (payload) =>
      fetch(`${fake.url}/v1/chat`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(payload),
      });

    const accepted = await post({
      text: "make this one retry",
      selection: ["flow.plan", "flow.reaction.1"],
    });
    assert.equal(accepted.status, 202);
    const message = await accepted.json();
    // Stored on the message, so the thread still reads later.
    assert.deepEqual(message.selection, ["flow.plan", "flow.reaction.1"]);

    // Omitting it is what every older client does, and must stay valid.
    const plain = await post({ text: "no selection" });
    assert.equal(plain.status, 202);
    assert.deepEqual((await plain.json()).selection, []);

    // The names reach the assistant's pane, so they are bounded input.
    const flood = await post({
      text: "too many",
      selection: Array.from({ length: 65 }, (_, index) => `p${index}`),
    });
    assert.equal(flood.status, 400);
    assert.match((await flood.json()).error, /more than/);
  } finally {
    await fake.close();
  }
});

test("the fake isolates run discovery, controls and diagram fallbacks by chat", async () => {
  const fake = await startFakeServe();
  const post = (body) => ({ method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
  const get = async (path, init) => (await fetch(`${fake.url}${path}`, init)).json();
  try {
    const first = await get("/v1/chat");
    const second = await get("/v1/chats", post({}));
    const bases = [first, second].map((chat) => `/chats/${chat.id}`);
    const records = await Promise.all(bases.map((base, i) => get(`${base}/v1/runs`, post({ program: "fixture", inputs: { "flow.request": `Workspace ${i}` } }))));
    for (const [i, base] of bases.entries()) {
      const own = records[i];
      const other = records[1 - i];
      assert.deepEqual((await get(`${base}/v1/runs`)).runs.map((run) => run.run_id), [own.run_id]);
      for (const suffix of ["", "/panel", "/stop"]) {
        const response = await fetch(`${fake.url}${base}/v1/runs/${other.run_id}${suffix}`, suffix === "/stop" ? post({}) : undefined);
        assert.equal(response.status, 404);
      }
      const snapshot = await get(`${base}/v1/diagram`);
      assert.equal(snapshot.ports.find((port) => port.name === "flow.request").value, `Workspace ${i}`);
    }
  } finally { await fake.close(); }
});


test("scoped agent callbacks stay in their chat after another chat becomes active", async () => {
  const fake = await startFakeServe();
  const post = (body) => ({ method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
  const get = async (path, init) => (await fetch(`${fake.url}${path}`, init)).json();
  try {
    const first = await get("/v1/chat");
    await get("/v1/chats", post({}));
    const base = `/chats/${first.id}`;
    for (const [endpoint, body] of [
      ["reply", { text: "Background reply" }],
      ["proposals", { summary: "Background proposal", program: "fixture" }],
    ]) {
      const response = await fetch(`${fake.url}${base}/v1/agent/${endpoint}`, post({ token: fake.agentToken, ...body }));
      assert.equal(response.status, 202);
    }
    assert.deepEqual((await get(`${base}/v1/chat`)).messages.map((message) => message.text), ["Background reply", "Background proposal"]);
    assert.deepEqual((await get("/v1/chat")).messages, []);
  } finally { await fake.close(); }
});

test("enum string inputs are bare text and nested types stay JSON", () => {
  const decision = 'string in ["approved","needs_revision"]';
  assert.equal(parseInputValue(decision, "approved"), "approved");
  // Membership is the runtime's check; whitespace is kept as for `string`.
  assert.equal(parseInputValue(decision, "  maybe \n"), "  maybe \n");
  assert.equal(parseInputValue("string", "  maybe \n"), "  maybe \n");
  assert.equal(parseInputValue(decision, '"approved"'), '"approved"');
  for (const nested of [`list<${decision}>`, `option<${decision}>`]) {
    assert.deepEqual(parseInputValue(nested, ' ["approved"] '), ["approved"]);
    assert.equal(parseInputValue(nested, "approved"), undefined);
  }
  assert.equal(parseInputValue(`option<${decision}>`, '"approved"'), "approved");
});

test("a manual handoff timeout explains the missing operator response", () => {
  const error = "reaction 'prepare.reaction.0' invocation 'id': 'prepare.chatgpt' did not answer within 300s, and contract '( prepare.packet | prepare.blocked )' requires an effect";
  const agents = [{ name: "prepare.chatgpt", backend: "Web" }];
  const feedback = describeRunFailure(error, agents);
  assert.match(feedback.summary, /No response was submitted for prepare.chatgpt within 5 minutes/);
  assert.match(feedback.guidance, /manual Web step/);
  assert.match(feedback.guidance, /response panel/);
  assert.doesNotMatch(feedback.summary, /invocation|contract/);
});

test("automated and unknown failures do not ask for a manual handoff", () => {
  const automated = describeRunFailure("'video.claude' did not answer within 1800s", [{ name: "video.claude", backend: "ClaudeCode" }]);
  assert.match(automated.summary, /video.claude did not respond within 30 minutes/);
  assert.match(automated.guidance, /terminal/);
  assert.doesNotMatch(automated.guidance, /manual Web/);
  const unknown = describeRunFailure("renderer exited with code 1", []);
  assert.match(unknown.guidance, /investigate and try to repair/);
});


test("builder schema bundles survive chat normalization and old proposals default to no files", () => {
  const message = { sequence: 1, role: "assistant", text: "Schema workflow", progress: false,
    design: { program: 'type Decision from "./schemas/decision.json"', files: { "schemas/decision.json": '{"type":"string","enum":["continue","defer"]}' }, inputs: {}, preview: golden } };
  assert.deepEqual(assertChatMessage(message).design.files, message.design.files);
  const legacy = structuredClone(message);
  delete legacy.design.files;
  assert.deepEqual(assertChatMessage(legacy).design.files, {});
  for (const files of [[], { "schemas/decision.json": 42 }]) {
    assert.throws(() => assertChatMessage({ ...message, design: { ...message.design, files } }), /files must map/);
  }
});

test("an agent attempt lands on the agent it names and no other", () => {
  const [first, ...others] = golden.agents;
  const agent = { ...first, attempts: [] };
  const base = { ...golden, agents: [agent, ...others] };
  const attempt = { reaction: "reaction.0", attempt_id: "a1", native_session_id: "s1", outcome: "completed", cleanup_status: "stopped" };
  const next = applyDiagramEvent(base, {
    protocol_version: 1, sequence: base.sequence + 1, team: base.team, tag: null,
    kind: "agent_attempt", payload: { agent: agent.id, attempt },
  });
  assert.deepEqual(next.agents[0].attempts, [...agent.attempts, attempt]);
  const again = applyDiagramEvent(next, {
    protocol_version: 1, sequence: next.sequence + 1, team: next.team, tag: null,
    kind: "agent_attempt", payload: { agent: agent.id, attempt: { ...attempt, reaction: "reaction.1", attempt_id: "a2" } },
  });
  assert.deepEqual(again.agents[0].attempts.map((item) => item.reaction), ["reaction.0", "reaction.1"]);
  // A window is published as it changes: the latest replaces the last.
  const grown = applyDiagramEvent(again, {
    protocol_version: 1, sequence: again.sequence + 1, team: again.team, tag: null,
    kind: "agent_attempt", payload: { agent: agent.id, attempt: { ...attempt, outcome: "open" } },
  });
  assert.deepEqual(grown.agents[0].attempts.map((item) => item.outcome), ["open", "completed"]);
  for (const [index, other] of others.entries()) {
    assert.equal(next.agents[index + 1], other);
  }
});


test("worker retries update only their step and keep the death reason", () => {
  const agent = { ...golden.agents[0], attempts: [] };
  const base = { ...golden, agents: [agent, ...golden.agents.slice(1)] };
  const reaction = golden.reactions.find((item) => item.agent === agent.id);
  const attempt = { attempt_id: "retry", retry: 2, outcome: "died", death_reason: "pane exited",
    invocations: [{ reaction: reaction.name, invocation_id: 7 }] };
  base.reactions = golden.reactions.map((item) => item.id === reaction.id ? { ...item, invocation_id: "7" } : item);
  const next = applyDiagramEvent(base, { protocol_version: 1, sequence: golden.sequence + 1,
    team: golden.team, tag: null, kind: "agent_attempt", payload: { agent: agent.id, attempt } });
  assert.equal(next.reactions.find((item) => item.id === reaction.id).restarts, 2);
  assert.equal(next.agents[0].attempts.at(-1).death_reason, "pane exited");
  for (const other of golden.reactions.filter((item) => item.id !== reaction.id)) {
    assert.deepEqual(next.reactions.find((item) => item.id === other.id), other);
  }
});


test("an old window cannot put its restart count on a later task of the same step", () => {
  const reaction = golden.reactions[0];
  const base = { ...golden, agents: golden.agents.map((agent) => ({ ...agent, attempts: [] })) };
  const started = applyDiagramEvent(base, { protocol_version: 1, sequence: golden.sequence + 1,
    team: golden.team, tag: null, kind: "reaction_started", payload: { reaction: reaction.id, invocation_id: "8" } });
  const later = applyDiagramEvent(started, { protocol_version: 1, sequence: started.sequence + 1,
    team: golden.team, tag: null, kind: "agent_attempt", payload: { agent: reaction.agent,
      attempt: { attempt_id: "old", retry: 2, invocations: [{ reaction: reaction.name, invocation_id: 7 }] } } });
  assert.equal(later.reactions.find((item) => item.id === reaction.id).restarts, undefined);
});


test("attempt updates accept snapshots from before attempt history was added", () => {
  const agent = { ...golden.agents[0] };
  delete agent.attempts;
  const base = { ...golden, agents: [agent] };
  const attempt = { attempt_id: "first", outcome: "started" };
  const next = applyDiagramEvent(base, { protocol_version: 1, sequence: golden.sequence + 1,
    team: golden.team, tag: null, kind: "agent_attempt", payload: { agent: agent.id, attempt } });
  assert.deepEqual(next.agents[0].attempts, [attempt]);
});


test("a hard stop leaves the abandoned reaction idle, not completed", () => {
  const [first, ...others] = golden.reactions;
  const base = { ...golden, status: "running", reactions: [{ ...first, status: "running", invocation_id: "7" }, ...others] };
  const next = applyDiagramEvent(base, {
    protocol_version: 1, sequence: base.sequence + 1, team: base.team, tag: null,
    kind: "run_hard_stopped", payload: { outputs: {} },
  });
  assert.equal(next.status, "hard_stopped");
  assert.equal(next.reactions[0].status, "idle");
  assert.equal(next.reactions[0].invocation_id, null);
});

test("a tag's port values land on the picture without a refetch", () => {
  const [port, ...others] = golden.ports;
  const base = { ...golden, timers: [] };
  const tag = { timestamp: 7, microstep: 0 };
  const next = applyDiagramEvent(base, {
    protocol_version: 1, sequence: base.sequence + 1, team: base.team, tag,
    kind: "tag_advanced", payload: { ports: { [port.name]: "fresh" }, lag: 0 },
  });
  assert.equal(next.ports[0].value, "fresh");
  assert.deepEqual(next.ports[0].last_tag, tag);
  for (const [index, other] of others.entries()) {
    if (other.name !== port.name) assert.equal(next.ports[index + 1], other);
  }
});
