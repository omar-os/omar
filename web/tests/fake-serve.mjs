/**
 * A stand-in for `omar serve` that speaks the same wire protocol.
 *
 * It exists so CI can drive the whole confirm-then-spawn flow without a model,
 * a Lean toolchain, or tmux. It deliberately serves the admission API *and* the
 * per-run diagram API from one port, because the only thing the client is
 * allowed to assume is that `diagram_address` is where the run can be observed.
 *
 * The golden snapshot it replays was captured from a real `omar serve` run, so
 * drift between this fake and the runtime shows up as a failing contract test.
 */

import { createServer } from "node:http";
import { WebSocketServer } from "ws";

/** What the assistant's terminal copies when "c" is scheduled in it. */
export const SIGN_IN_LINK = "https://omar.example.com/oauth/authorize?code=true&client_id=omar&state=abc123";

/** What tmux copies when a drag in the assistant's terminal is released. */
export const DRAGGED_TEXT = "text tmux selected with the mouse";

/** A line wider than the terminal, so it wraps onto a second row. */
export const WRAPPED_LINE = `wrapped-start-${"w".repeat(300)}-wrapped-end`;
import { readFile } from "node:fs/promises";
import { readFileSync } from "node:fs";
import { basename } from "node:path";
import { randomUUID } from "node:crypto";

/** Mirrors the daemon's cap; the names reach the assistant's pane. */
const MAX_SELECTION = 64;

const CORS = {
  "access-control-allow-origin": "*",
  "access-control-allow-methods": "GET, POST, OPTIONS",
  "access-control-allow-headers": "content-type, x-attachment-extension",
};

/**
 * What `omarc --prove` made of three properties of PROPOSED_PROGRAM: two
 * proved, and one that does not hold (a run cut short leaves a plan
 * unreviewed). Produced by the real compiler, not written by hand.
 */
const PROPERTY_VERDICTS = JSON.parse(
  await readFile(new URL("./fixtures/review-flow-properties.json", import.meta.url), "utf8"),
);

/** Marker a test can put in a program to exercise the compile-failure path. */
const INVALID_MARKER = "!!invalid!!";

/**
 * Marker a test can put in a message to fail its delivery. As serve does, the
 * message is still recorded, and the chat is no busier than before it.
 */
export const UNDELIVERABLE_MARKER = "!!undeliverable!!";
/** Delivered, but the assistant's sign-in has expired: it never replies. */
const SIGNED_OUT_MARKER = "!!signed-out!!";
/** Delivered, and the assistant never replies, for no reason the runtime sees. */
const STALLED_MARKER = "!!stalled!!";

/** What the stand-in OMAR agent proposes. Real source, verified against omarc. */
const PROPOSED_PROGRAM = await readFile(
  new URL("./fixtures/review-flow.omar", import.meta.url),
  "utf8",
);

export async function startFakeServe({
  stepMs = 120,
  liveChatReplayDelayMs = 0,
  host = "127.0.0.1",
  port = 0,
  /** Physical actions added to every run's ports: `{name, type, title, sources}`. */
  actions = /** @type {object[]} */ ([]),
  /** Which captured topology to replay; see tests/fixtures. */
  snapshot: snapshotFile = "diagram-snapshot.v1.json",
  /** Display metadata for exercising new snapshots beside the legacy fixture. */
  taskMetadata = /** @type {Array<{title: string, description: string}>} */ ([]),
  /** The geometry a terminal announces, as the daemon reports the agent's. */
  terminal: terminalSize = { cols: 96, rows: 28 },
  terminalReflow = false,
  /** The assistant's terminal behaves like tmux with mouse on. */
  terminalMouse = false,
  /** Fail a parked Web step without making tests wait for a real deadline. */
  webFailure = /** @type {string | null} */ (null),
  /** Also serve a view-only port over the same state, as `omar serve` can. */
  viewPort = /** @type {number | null} */ (null),
  /** Make that port what a proxy sending `OMAR-View <local token>` shows. */
  credentialed = false,
  /** Extra reaction events a second, as a busy real run streams them. */
  eventFlood = 0,
  /** Hold each relayed diagram snapshot this long, as a flooded serve does. */
  diagramDelayMs = 0,
  /** Messages the active chat starts with, as `{role, text}`. */
  chatMessages = /** @type {Array<{role: string, text: string}>} */ ([]),
  /** List an OMAR main chat, as `omar serve` does. Its fake assistant lists
      the other chats, or starts one when asked to "start" a workflow. */
  mainChat = false,
} = {}) {
  const golden = JSON.parse(
    await readFile(new URL(`./fixtures/${snapshotFile}`, import.meta.url), "utf8"),
  );
  for (const { name, type, title, sources } of actions) {
    golden.ports.push({ id: `port:${name}`, name, kind: "action", type, delay: null, value: null, last_tag: null, instance: "", physical: true, title, sources });
  }
  golden.reactions.forEach((reaction, index) => Object.assign(reaction, taskMetadata[index] ?? {}));

  /** @type {Map<string, {record: object, snapshot: object, subscribers: Set<import("node:http").ServerResponse>, sequence: number}>} */
  const runs = new Map();
  /** Events the page sent to physical actions: `{action, value}`. */
  const scheduled = [];
  /** @type {{assistant: string | null, agents: Array<{agent: string, prompt: string}>}} */
  let blocked = { assistant: null, agents: [] };
  /** Who the page dismissed, by `POST /v1/agents/blocked/dismiss`: null for the assistant. */
  const dismissed = [];
  /** The chat's spawned worker agents, as `GET /v1/agents` lists them. */
  let chatAgents = [];
  let usage = /** @type {object | null} */ (null);
  /** Images attached to messages, by the name the runtime serves them under. */
  const attachments = new Map();
  /** Files the assistant attached to replies, by id. */
  const chatFiles = new Map();
  /**
   * Agents' event logs, as the protocol runner writes them: by agent name, ""
   * for the assistant. A log exists once a test pushes to it.
   * @type {Map<string, {records: object[], subscribers: Set<import("node:http").ServerResponse>, steers: boolean}>}
   */
  const agentLogs = new Map();
  /** The controls the page posted: `{agent, action, body}`. */
  const agentControls = [];
  const agentLog = (agent) => {
    if (!agentLogs.has(agent)) agentLogs.set(agent, { records: [], subscribers: new Set(), steers: true });
    return agentLogs.get(agent);
  };
  const pushAgentEvent = (agent, event) => {
    const log = agentLog(agent);
    const record = { seq: (log.records.at(-1)?.seq ?? 0) + 1, ts: Date.now(), ...event };
    log.records.push(record);
    const frame = `event: agent_event\nid: ${record.seq}\ndata: ${JSON.stringify(record)}\n\n`;
    for (const subscriber of log.subscribers) subscriber.write(frame);
    return record;
  };
  const agentBusy = (log) => log.records.findLast((record) => record.kind === "status")?.state === "busy";

  const handle = async (request, response, publicView = false) => {
    const url = new URL(request.url, `http://${request.headers.host}`);
    const scoped = /^\/chats\/([^/]+)(\/.*)$/.exec(url.pathname);
    const chat = scoped ? chats.get(scoped[1]) : activeChat;
    if (!chat || chat.removed) return json(response, 404, { error: "unknown chat" });
    if (scoped) url.pathname = scoped[2];

    if (request.method === "OPTIONS") {
      response.writeHead(204, CORS).end();
      return;
    }
    if (request.method === "GET" && url.pathname === "/health") {
      return json(response, 200, { status: "ok", protocol_version: 1, access: "full" });
    }
    // Serve relays each run's diagram server, which only its own host can reach.
    const relay = /^\/v1\/runs\/([^/]+)\/diagram(\/v1\/(?:diagram|events))$/.exec(url.pathname);
    if (request.method === "GET" && relay) {
      const entry = runs.get(decodeURIComponent(relay[1]));
      if (!entry) return json(response, 404, { error: "unknown run" });
      if (relay[2] === "/v1/events") return subscribe(response, entry);
      if (diagramDelayMs) await new Promise((resolve) => setTimeout(resolve, diagramDelayMs));
      return json(response, 200, entry.snapshot);
    }
    if (request.method === "POST" && url.pathname === "/v1/programs/check") {
      return readBody(request).then((body) => checkProgram(body, response));
    }
    if (request.method === "POST" && url.pathname === "/v1/runs") {
      return readBody(request).then((body) => admit(body, response, chat));
    }
    if (request.method === "GET" && url.pathname === "/v1/runs") {
      return json(response, 200, {
        runs: [...chat.runs.values()].map((entry) => entry.record),
      });
    }
    // Before the run-record route, which matches any suffix — the same order
    // the daemon's own arms are in, and for the same reason.
    if (
      request.method === "POST" &&
      url.pathname.startsWith("/v1/runs/") &&
      url.pathname.endsWith("/pause")
    ) {
      const id = url.pathname.slice("/v1/runs/".length, -"/pause".length);
      const entry = chat.runs.get(id);
      if (!entry) return json(response, 404, { error: "unknown run" });
      const active = ["starting", "running", "stopping", "pausing"].includes(entry.record.status);
      if (!active) return json(response, 200, entry.record);
      // Accepted, not done: the daemon checkpoints at the next tag boundary
      // and only then parks. Held briefly so the waiting state is observable.
      entry.record.status = "pausing";
      // The walk parks at its next tag boundary, as the runtime does.
      return json(response, 202, entry.record);
    }
    if (
      request.method === "POST" &&
      url.pathname.startsWith("/v1/runs/") &&
      url.pathname.endsWith("/mutate")
    ) {
      const id = url.pathname.slice("/v1/runs/".length, -"/mutate".length);
      const entry = chat.runs.get(id);
      if (!entry) return json(response, 404, { error: "unknown run" });
      if (!["running", "paused"].includes(entry.record.status)) {
        return json(response, 409, { error: `run is ${entry.record.status}; only a running or paused run can mutate` });
      }
      const body = JSON.parse((await readBody(request)) || "{}");
      // The plan the daemon would diff out of the edit: one line per change.
      const changes = body.program === entry.program ? [] : ["update_reaction review.reaction.0 on review.reviewer"];
      if (changes.length === 0 || body.dry_run) return json(response, 200, { changes });
      entry.program = body.program;
      entry.record.mutation = { status: "pending", changes };
      if (entry.record.status === "paused") {
        applyMutation(entry);
        return json(response, 200, entry.record);
      }
      // A running run pauses first; the walk applies it at the boundary.
      entry.record.status = "pausing";
      return json(response, 202, entry.record);
    }
    if (
      request.method === "GET" &&
      url.pathname.startsWith("/v1/runs/") &&
      url.pathname.endsWith("/program")
    ) {
      const id = url.pathname.slice("/v1/runs/".length, -"/program".length);
      const entry = chat.runs.get(id);
      if (!entry) return json(response, 404, { error: "unknown run" });
      return json(response, 200, { filename: entry.filename ?? "program.omar", program: entry.program });
    }
    if (
      request.method === "GET" &&
      url.pathname.startsWith("/v1/runs/") &&
      url.pathname.endsWith("/checkpoints")
    ) {
      const id = url.pathname.slice("/v1/runs/".length, -"/checkpoints".length);
      const entry = chat.runs.get(id);
      if (!entry) return json(response, 404, { error: "unknown run" });
      return json(response, 200, { checkpoints: checkpointsOf(entry), resume_point: entry.resumePoint, unreadable: [] });
    }
    if (
      request.method === "GET" &&
      url.pathname.startsWith("/v1/runs/") &&
      url.pathname.endsWith("/timeline")
    ) {
      const id = url.pathname.slice("/v1/runs/".length, -"/timeline".length);
      const entry = chat.runs.get(id);
      if (!entry) return json(response, 404, { error: "unknown run" });
      // The same strip the check route projects for a draft.
      const steps = entry.snapshot.reactions.map((reaction, index) => ({
        timestamp: 0,
        microstep: index,
        events: [],
        reactions: [reaction.id],
      }));
      return json(response, 200, { steps, truncated: false });
    }
    if (
      request.method === "GET" &&
      url.pathname.startsWith("/v1/runs/") &&
      url.pathname.includes("/checkpoints/")
    ) {
      const [id, checkpoint] = url.pathname.slice("/v1/runs/".length).split("/checkpoints/");
      const entry = chat.runs.get(id);
      if (!entry) return json(response, 404, { error: "unknown run" });
      const found = checkpointsOf(entry).find((c) => c.id === checkpoint);
      if (!found) return json(response, 404, { error: `no checkpoint '${checkpoint}'` });
      return json(response, 200, {
        ...found,
        is_resume_point: entry.resumePoint === found.id,
        outputs: { result: `value at #${found.sequence}` },
        state_vars: { "leader.round": found.sequence },
        queue_len: 1,
        queued_tags: [found.next_tag],
        elapsed_ns: found.sequence * 1_000_000_000,
        workspaces: { leader: { workspace_id: "0123456789abcdef", snapshot_id: `snap-${found.sequence}-0000`, commit: "0".repeat(40) } },
        agents: { "leader.agent": { backend: "stub", restoration: "fresh_conversation" } },
      });
    }
    if (
      request.method === "POST" &&
      url.pathname.startsWith("/v1/runs/") &&
      url.pathname.endsWith("/rollback")
    ) {
      const id = url.pathname.slice("/v1/runs/".length, -"/rollback".length);
      const entry = chat.runs.get(id);
      if (!entry) return json(response, 404, { error: "unknown run" });
      if (entry.record.status !== "paused") {
        return json(response, 409, { error: `run is ${entry.record.status}; only a paused run can roll back` });
      }
      const body = JSON.parse(await readBody(request));
      const target = checkpointsOf(entry).find((c) => c.id === body.checkpoint);
      if (!target) return json(response, 409, { error: `no checkpoint '${body.checkpoint}'` });
      const abandoned = entry.resumePoint;
      entry.resumePoint = target.id;
      return json(response, 200, { resume_point: target.id, abandoned, checkpoint: target });
    }
    if (
      request.method === "POST" &&
      url.pathname.startsWith("/v1/runs/") &&
      url.pathname.endsWith("/resume")
    ) {
      const id = url.pathname.slice("/v1/runs/".length, -"/resume".length);
      const entry = chat.runs.get(id);
      if (!entry) return json(response, 404, { error: "unknown run" });
      if (entry.record.status !== "paused") {
        return json(response, 409, { error: `run is ${entry.record.status}; only a paused run can resume` });
      }
      entry.record.status = "running";
      entry.record.finished_at = null;
      publish(entry, "run_started", {});
      startClock(entry);
      return json(response, 200, entry.record);
    }
    if (
      request.method === "POST" &&
      url.pathname.startsWith("/v1/runs/") &&
      url.pathname.endsWith("/hard-stop")
    ) {
      const id = url.pathname.slice("/v1/runs/".length, -"/hard-stop".length);
      const entry = chat.runs.get(id);
      if (!entry) return json(response, 404, { error: "unknown run" });
      if (!["starting", "running", "stopping", "pausing"].includes(entry.record.status)) {
        return json(response, 200, entry.record);
      }
      // As on the daemon: answered `stopping`, then ended without waiting for
      // the tag in flight.
      entry.record.status = "stopping";
      setTimeout(() => {
        entry.record.status = "hard_stopped";
        entry.record.finished_at = Math.floor(Date.now() / 1000);
        publish(entry, "run_hard_stopped", { outputs: {} });
      }, 100);
      return json(response, 202, entry.record);
    }
    if (
      request.method === "POST" &&
      url.pathname.startsWith("/v1/runs/") &&
      url.pathname.endsWith("/stop")
    ) {
      const id = url.pathname.slice("/v1/runs/".length, -"/stop".length);
      const entry = chat.runs.get(id);
      if (!entry) return json(response, 404, { error: "unknown run" });
      // A stopping run is still active, as on the daemon: it holds its sessions
      // until the tag closes.
      const active = ["starting", "running", "stopping"].includes(entry.record.status);
      if (entry.record.status === "paused") {
        // No runner to ask: the paused run is given up in place.
        entry.record.status = "stopped";
        entry.record.finished_at = Math.floor(Date.now() / 1000);
        return json(response, 200, entry.record);
      }
      if (!active) return json(response, 200, entry.record);
      // Accepted, not done: the daemon answers before the run has ended, and
      // records `stopping` so a client that reloads still sees it. Held briefly
      // so that waiting state is one a test can observe.
      entry.record.status = "stopping";
      setTimeout(() => {
        entry.record.status = "stopped";
        entry.record.finished_at = Math.floor(Date.now() / 1000);
        publish(entry, "run_completed", { status: "stopped" });
      }, 400);
      return json(response, 202, entry.record);
    }
    if (url.pathname.startsWith("/v1/runs/") && url.pathname.endsWith("/panel")) {
      const id = url.pathname.slice("/v1/runs/".length, -"/panel".length);
      const entry = chat.runs.get(id);
      if (!entry) return json(response, 404, { error: "unknown run" });
      if (request.method === "GET") {
        return json(response, 200, {
          run_id: id,
          team: entry.snapshot.team,
          pending: entry.pending ?? [],
        });
      }
      if (request.method === "POST") {
        return readBody(request).then((body) => {
          const answer = JSON.parse(body);
          const owed = (entry.pending ?? []).find(
            (item) => item.task_id === answer.task_id,
          );
          if (!owed) return json(response, 400, { error: "unknown invocation" });
          // The runtime refuses a port outside the invocation's effects, so
          // the fake has to as well or the client's contract goes untested.
          for (const port of Object.keys(answer.values)) {
            if (!(port in owed.allowed_effects)) {
              return json(response, 400, {
                error: `port '${port}' is not an effect of this invocation`,
              });
            }
          }
          entry.pending = (entry.pending ?? []).filter(
            (item) => item.task_id !== answer.task_id,
          );
          entry.answered = { ...answer };
          return json(response, 202, {
            run_id: id,
            task_id: answer.task_id,
            sent: Object.keys(answer.values),
          });
        });
      }
    }
    const action = url.pathname.match(/^\/v1\/runs\/([^/]+)\/actions\/([^/]+)$/);
    if (action) {
      const entry = chat.runs.get(action[1]);
      if (!entry) return json(response, 404, { error: "unknown run" });
      return readBody(request).then((body) => {
        if (entry.record.status !== "running") return json(response, 409, { error: "run is not accepting events now" });
        scheduled.push({ action: action[2], value: JSON.parse(body).value });
        return json(response, 202, { tag: { timestamp: 5, microstep: 0 } });
      });
    }
    if (request.method === "GET" && url.pathname.startsWith("/v1/runs/") && url.pathname.endsWith("/workspaces")) {
      const entry = chat.runs.get(url.pathname.slice("/v1/runs/".length, -"/workspaces".length));
      return entry ? json(response, 200, { workspaces: entry.workspaces }) : json(response, 404, { error: "unknown run" });
    }
    if (request.method === "GET" && url.pathname.startsWith("/v1/runs/") && url.pathname.endsWith("/options")) {
      // Test-only: what the admission carried.
      const entry = chat.runs.get(url.pathname.slice("/v1/runs/".length, -"/options".length));
      return entry ? json(response, 200, entry.options) : json(response, 404, { error: "unknown run" });
    }
    if (request.method === "POST" && url.pathname === "/v1/properties/check") {
      // Lean's verdicts do not depend on anything the fake can change, so a
      // re-check answers with them; what a test checks is that it was asked.
      return readBody(request).then((body) => {
        const asked = JSON.parse(body);
        chat.propertyChecks = (chat.propertyChecks ?? 0) + 1;
        const verdicts = asked.properties.map((property) =>
          structuredClone(PROPERTY_VERDICTS.find((verdict) => verdict.name === property.name)) ?? {
            ...property, proved: false, theorem: "", source: "", mentions: [],
            problems: [{ line: 0, column: 0, message: "unknown to the fake" }],
          });
        return json(response, 200, { verdicts });
      });
    }
    if (request.method === "POST" && url.pathname === "/v1/workspaces/properties") {
      return readBody(request).then((body) => {
        chat.proofWorkspace = JSON.parse(body);
        return json(response, 200, { workspace: { id: "proofs" } });
      });
    }
    if (request.method === "POST" && url.pathname === "/v1/workspaces/proofs/editor") {
      return json(response, 200, { url: `http://${request.headers.host}/fake-editor/proofs` });
    }
    if (request.method === "GET" && url.pathname === "/v1/proofs") {
      // Test-only: what the client asked of the proof surface.
      return json(response, 200, { checks: chat.propertyChecks ?? 0, workspace: chat.proofWorkspace ?? null });
    }
    if (request.method === "GET" && url.pathname === "/fake-editor/proofs") {
      response.writeHead(200, { "content-type": "text/html" }).end("<title>Proofs</title><h1>Proof editor</h1>");
      return;
    }
    if (url.pathname.startsWith("/v1/workspaces/")) {
      // Enough of the workspace surface for the viewer to open on a run.
      const [id, action = ""] = url.pathname.slice("/v1/workspaces/".length).split("/");
      const owner = [...chat.runs.values()].find((entry) => entry.workspaces.some((w) => w.id === id));
      if (!owner) return json(response, 404, { error: "unknown workspace" });
      if (request.method === "GET" && action === "") return json(response, 200, { workspace: owner.workspaces[0], snapshots: [] });
      if (action === "browse") return json(response, 200, { entries: [{ name: "notes.txt", kind: "file", size: 12 }], truncated: false });
      if (action === "preview") return json(response, 200, { kind: "text", text: "Fake notes\n", size: 11 });
      if (request.method === "GET" && action === "raw") return sendFile(response, "notes.txt", Buffer.from("Fake notes\n"), url.searchParams.has("download"));
      return json(response, 404, { error: "unsupported in the fake" });
    }
    // The trace explorer's reads: every reaction fires once, a tag apart.
    if (request.method === "GET" && url.pathname === "/v1/traces") {
      return json(response, 200, { runs: [...chat.runs.values()].map((entry) => entry.record) });
    }
    const trace = /^\/v1\/runs\/([^/]+)\/trace\/(\d+)$/.exec(url.pathname);
    if (request.method === "GET" && trace) {
      const entry = chat.runs.get(decodeURIComponent(trace[1]));
      if (!entry) return json(response, 404, { error: "unknown run" });
      const rows = golden.reactions.flatMap((reaction, index) => {
        const tag = { timestamp: index * 1_000_000_000, microstep: 0 };
        const payload = { reaction: `reaction::${reaction.name}`, invocation_id: String(index + 1) };
        return ["reaction_started", "reaction_completed"].map((kind, step) => ({
          segment: "s0", elapsed_us: index * 1000 + step,
          event: { sequence: index * 2 + step, kind, tag, payload: step ? { ...payload, writes: {} } : { ...payload, title: reaction.title ?? reaction.name, backend: "Code", inputs: {} } },
        }));
      });
      return json(response, 200, { rows: Number(trace[2]) ? [] : rows, cursor: 1, more: false, truncated: false });
    }
    if (request.method === "GET" && /^\/v1\/runs\/[^/]+\/trace\/invocations\//.test(url.pathname)) {
      return json(response, 404, { error: "no evidence recorded" });
    }
    if (request.method === "GET" && url.pathname.startsWith("/v1/runs/") && url.pathname.endsWith("/snapshot")) {
      // The picture a paused run left behind, as serve keeps it.
      const entry = chat.runs.get(url.pathname.slice("/v1/runs/".length, -"/snapshot".length));
      return entry && entry.record.status === "paused"
        ? json(response, 200, entry.snapshot)
        : json(response, 404, { error: "no snapshot kept for this run" });
    }
    if (request.method === "GET" && url.pathname.startsWith("/v1/runs/")) {
      const entry = chat.runs.get(url.pathname.slice("/v1/runs/".length));
      return entry
        ? json(response, 200, entry.record)
        : json(response, 404, { error: "unknown run" });
    }
    // Diagram surface for the single active run, mirroring the per-run server.
    if (request.method === "GET" && url.pathname === "/v1/diagram") {
      const entry = latest(chat);
      return entry
        ? json(response, 200, entry.snapshot)
        : json(response, 404, { error: "no run" });
    }
    if (request.method === "GET" && url.pathname === "/v1/events") {
      return subscribe(response, latest(chat));
    }
    // Agent-only endpoints. The stand-in assistant is internal, so these exist
    // to mirror the real daemon's surface rather than to be used.
    // Which assistant is answering, and moving it to another one. The real
    // daemon relaunches the process; the fake only has to agree on the wire.
    // Who waits on a prompt in their terminal, as the real daemon's prompt
    // watch records it; a test sets it with `setBlocked`.
    if (request.method === "GET" && url.pathname === "/v1/agents/blocked") {
      return json(response, 200, blocked);
    }
    // The real daemon clears the dismissed agent's mark, and its next look
    // stops listing it; the fake only records who was dismissed.
    if (request.method === "POST" && url.pathname === "/v1/agents/blocked/dismiss") {
      return readBody(request).then((body) => {
        dismissed.push(JSON.parse(body).agent);
        json(response, 200, {});
      });
    }
    // Token usage, as a test sets it with `setUsage`; without one, no such route.
    if (request.method === "GET" && url.pathname === "/v1/usage" && usage) {
      return json(response, 200, usage);
    }
    // The workers the chat's OMAR agent spawned; a test sets them with `setAgents`.
    if (request.method === "GET" && url.pathname === "/v1/agents") {
      return json(response, 200, { agents: chatAgents });
    }
    if (request.method === "GET" && url.pathname === "/v1/agent") {
      return json(response, 200, {
        backend,
        available: ["claude", "codex", "cursor", "opencode", "agy"],
        sandbox: { default: sandboxDefault, installed: true },
        ...(publicView
          ? {}
          : { credential: { source: "subscription", available: backendStatus[backend]?.status === "connected", last4: null, live: true } }),
      });
    }
    if (request.method === "GET" && url.pathname === "/v1/agent/backends") {
      return json(response, 200, {
        backends: Object.entries(backendStatus).map(([name, status]) => ({
          name,
          ...status,
          credentials: credentialsOf(name, status, publicView),
          login: `omar connect ${name}`,
          sandbox: { ...sandboxStatus[name], login: `omar connect ${name} --sandbox` },
        })),
      });
    }
    if (!credentialed && !publicView && request.method === "GET" && url.pathname === "/v1/secrets") {
      return json(response, 200, { password: false, unlocked: false, user: null, secrets: [], backends: [], address: { publicUrl: null, localUrl: "http://127.0.0.1:7340", reachable: false } });
    }
    if (credentialed && request.method === "GET" && url.pathname === "/v1/secrets") {
      return json(response, 200, {
        password: true,
        unlocked: true,
        user: "alice",
        secrets: [
          { name: "backends/claude", last4: "1234", changed: 1_750_000_000, workflows: [], managedBy: "backends", hook: null },
          { name: "stripe/api_key", last4: "9876", changed: 1_750_000_000, workflows: [], managedBy: null, hook: null },
          { name: "webhooks/review-button", last4: "abcd", changed: 1_750_000_000, workflows: [], managedBy: null, hook: { path: "/hooks/review-button", repo: null } },
        ],
        backends: [{ backend: "claude", var: "ANTHROPIC_API_KEY" }, { backend: "codex", var: "CODEX_API_KEY" }],
        address: { publicUrl: null, localUrl: "http://127.0.0.1:7340", reachable: false },
      });
    }
    if (credentialed && request.method === "GET" && url.pathname === "/v1/usage") {
      const totals = { turns: 3, input_tokens: 11_500, output_tokens: 800, cache_read_tokens: 0, cache_write_tokens: 0, cost_usd: 0.0123, estimated_usd: 0, unpriced_turns: 0 };
      return json(response, 200, {
        since: 0,
        total: totals,
        groups: {
          credential: [{ credential: "vault:backends/claude", provided: false, ...totals }],
          conversation: [...chats.values()].map((chat) => ({ ea_id: 0, conversation_id: chat.id, title: chat.title, ...totals })),
          run: [],
          day: [],
        },
        prices: { as_of: "2026-11-03", note: "" },
      });
    }
    // The daemon starts `omar connect <name>` in a session; here, pressing
    // Enter in its terminal stands for finishing the sign-in.
    // A replace or sign-out ends its session when done, as `omar connect
    // --replace` and `omar disconnect` do.
    const connect = /^\/v1\/backends\/([^/]+)\/(connect|disconnect)$/.exec(url.pathname);
    if (request.method === "POST" && connect) {
      return readBody(request).then((body) => {
        if (!(connect[1] in backendStatus)) {
          return json(response, 404, { error: `'${connect[1]}' is not an assistant backend` });
        }
        // `--sandbox`: Enter in the terminal stores a key for sandboxes instead.
        const request = JSON.parse(body || "{}");
        signInActions[connect[1]] =
          connect[2] === "disconnect"
            ? "disconnect"
            : request.sandbox
              ? "sandbox"
              : request.replace
                ? "replace"
                : "connect";
        return json(response, 200, { terminal: `/v1/backends/${connect[1]}/terminal` });
      });
    }
    // The test prompt: fails for a key typed as "bad".
    const check = /^\/v1\/backends\/([^/]+)\/check$/.exec(url.pathname);
    if (request.method === "POST" && check) {
      return readBody(request).then(() =>
        !(check[1] in backendStatus)
          ? json(response, 404, { error: `'${check[1]}' is not an assistant backend` })
          : rejectedKeys[check[1]]
            ? json(response, 422, { error: `${check[1]} is signed in, but its test prompt failed: 401 Invalid API Key` })
            : json(response, 200, { ok: true }),
      );
    }
    if (request.method === "POST" && url.pathname === "/v1/agent/restart") {
      if (restartFailure) return json(response, 502, { error: restartFailure });
      restarts += 1;
      if (chat.busy) publishChat("assistant", "Interrupted · the assistant was restarted", null, false, [], chat, true, false, [], true, true);
      const answer = () => json(response, 200, { session: "omar-agent-ea-0", busy: chat.busy });
      if (!holdRestart) return answer();
      restartHeld = answer;
      return;
    }
    if (request.method === "POST" && url.pathname === "/v1/agent/backend") {
      return readBody(request).then((body) => {
        let chosen;
        try {
          chosen = JSON.parse(body).backend;
        } catch {
          return json(response, 400, { error: "invalid request: not JSON" });
        }
        if (!["claude", "codex", "cursor", "opencode", "agy"].includes(chosen)) {
          return json(response, 400, {
            error: `Unknown backend '${chosen}'.`,
          });
        }
        backend = chosen;
        return json(response, 200, { backend });
      });
    }
    // An agent's event log and controls: `/v1/agent/<op>` for the
    // assistant, `/v1/agents/<name>/<op>` for a worker, as serve routes them.
    const agentRoute = /^\/v1\/agent\/(events|events\/stream|interrupt|approval)$/.exec(url.pathname)
      ?? /^\/v1\/agents\/([^/]+)\/(events|events\/stream|message|interrupt|approval)$/.exec(url.pathname);
    if (agentRoute) {
      const [agent, op] = agentRoute.length === 3 ? [decodeURIComponent(agentRoute[1]), agentRoute[2]] : ["", agentRoute[1]];
      const log = agentLogs.get(agent);
      if (request.method === "GET" && op === "events") {
        // The server drops deltas whose final is written.
        const finals = new Set((log?.records ?? []).filter((r) => r.delta === false).map((r) => `${r.kind}:${r.id}`));
        const kept = (log?.records ?? []).filter((r) => !(r.delta === true && finals.has(`${r.kind}:${r.id}`)));
        const before = Number(url.searchParams.get("before") ?? Infinity);
        const limit = Number(url.searchParams.get("limit") ?? 100);
        const older = kept.filter((record) => record.seq < before);
        return json(response, 200, { events: older.slice(-limit), more: older.length > limit });
      }
      if (request.method === "GET" && op === "events/stream") {
        response.writeHead(200, { ...CORS, "content-type": "text/event-stream", "cache-control": "no-cache", connection: "keep-alive" });
        const after = url.searchParams.get("after");
        if (after !== null) {
          for (const record of log?.records ?? []) {
            if (record.seq > Number(after)) response.write(`event: agent_event\nid: ${record.seq}\ndata: ${JSON.stringify(record)}\n\n`);
          }
        }
        response.write(": connected\n\n");
        const target = agentLog(agent);
        target.subscribers.add(response);
        response.on("close", () => target.subscribers.delete(response));
        return;
      }
      if (request.method === "POST") {
        const body = JSON.parse((await readBody(request)) || "{}");
        agentControls.push({ agent, action: op, body });
        if (!log) return json(response, 409, { error: "this agent does not run under OMAR's protocol runner" });
        const busy = agentBusy(log);
        if (op === "message") {
          if (busy && log.steers) {
            pushAgentEvent(agent, { kind: "user", id: randomUUID(), text: body.text, origin: "steer" });
            return json(response, 200, { accepted: "s1", steered: true });
          }
          pushAgentEvent(agent, { kind: "user", id: randomUUID(), text: body.text, origin: "operator" });
          // A busy backend that cannot steer says why, as the runner does.
          const unsupported = busy && log.unsupported ? { unsupported: log.unsupported } : {};
          return json(response, 200, { accepted: "q1", queued: busy, ...unsupported });
        }
        if (op === "interrupt") {
          if (!busy) return json(response, 409, { error: "the agent is idle" });
          pushAgentEvent(agent, { kind: "status", state: "idle", detail: "interrupted" });
          // The assistant's interrupted turn ends the chat's wait, as /v1/chat/stop does.
          if (agent === "" && activeChat.busy) publishChat("assistant", "Interrupted", null, false, [], activeChat, true, false, [], true, true);
          return json(response, 200, { interrupted: true });
        }
        pushAgentEvent(agent, { kind: "approval_resolution", id: body.id, decision: body.decision, by: "operator" });
        return json(response, 200, { answered: body.id });
      }
    }
    if (request.method === "POST" && url.pathname.startsWith("/v1/agent/")) {
      return readBody(request).then((body) => {
        let payload;
        try {
          payload = JSON.parse(body);
        } catch {
          return json(response, 400, { error: "invalid request: not JSON" });
        }
        if (payload.token !== agentToken) {
          return json(response, 403, { error: "forbidden" });
        }
        if (url.pathname === "/v1/agent/reply") {
          // The runtime keeps a copy of each attached file, as here.
          let files;
          try {
            files = (payload.files ?? []).map((path) => {
              const bytes = readFileSync(path);
              const file = { id: randomUUID(), name: basename(path), size: bytes.length };
              chatFiles.set(file.id, { ...file, bytes });
              return file;
            });
          } catch (error) {
            return json(response, 400, { error: `cannot attach: ${error.message}` });
          }
          publishChat("assistant", String(payload.text ?? ""), null, payload.progress === true, [], chat, false, false, files);
        } else if (url.pathname === "/v1/agent/proposals") {
          const preview = structuredClone(golden);
          preview.status = "ready";
          preview.team = String(payload.program ?? "").match(/\bmain\s+([A-Za-z_]\w*)/)?.[1] ?? preview.team;
          publishChat("assistant", String(payload.summary ?? ""), {
            program: String(payload.program ?? ""),
            files: payload.files ?? {},
            inputs: payload.inputs ?? {},
            preview,
          }, false, [], chat);
        } else {
          return json(response, 404, { error: "not found" });
        }
        return json(response, 202, { status: "delivered" });
      });
    }
    if (url.pathname === "/v1/workflow") {
      if (request.method === "GET") return json(response, 200, chat.workspace);
      if (request.method === "POST") {
        const update = JSON.parse(await readBody(request));
        const edits = update.draft != null || update.clear_draft === true || update.discard_proposal != null;
        if (edits && update.revision !== chat.workspace.revision) return json(response, 409, { error: "This workflow changed in another tab. Reload before saving; your local edits have been kept." });
        const sequence = chat.messages.filter(message => message.design).at(-1)?.sequence ?? 0;
        if (update.draft && update.draft.proposal_sequence !== sequence) return json(response, 409, { error: "A newer proposal is available. Reload before saving your edits." });
        if (update.discard_proposal != null && update.discard_proposal !== sequence) return json(response, 409, { error: "A newer proposal is available. Reload before discarding." });
        if (update.name != null) chat.workspace.name = update.name.trim();
        if (update.draft != null) chat.workspace.draft = update.draft;
        if (update.clear_draft) chat.workspace.draft = null;
        if (update.discard_proposal != null) { chat.workspace.draft = null; chat.workspace.discarded_proposal = update.discard_proposal; }
        if (edits) chat.workspace.revision++;
        chat.updated_at = Date.now();
        return json(response, 200, chat.workspace);
      }
    }
    // Operator/OMAR agent conversation.
    if (request.method === "GET" && url.pathname === "/v1/chats") return json(response, 200, historyListing());
    if (request.method === "GET" && ["/v1/chats/removed", "/v1/chats/archived"].includes(url.pathname)) return json(response, 200, {conversations:[...chats.values()].filter(chat => chat.removed && !chat.deleted).map(chatSummary)});
    if (request.method === "POST" && /^\/v1\/chats\/[^/]+\/(remove|archive|restore|delete)$/.test(url.pathname)) {
      const body = JSON.parse(await readBody(request));
      const target = chats.get(url.pathname.split("/")[3]);
      if (!target || target.deleted) return json(response, 404, {error:"unknown chat"});
      if (target.main) return json(response, 409, {error:"The main chat cannot be archived or deleted."});
      if (url.pathname.endsWith("/delete")) {
        if (body.confirm !== true) return json(response, 400, {error:"Confirm permanent deletion."});
        if (!target.removed) return json(response, 409, {error:"Archive this workflow before deleting it."});
        target.deleted = true;
        target.title = "";
        target.messages = [];
        target.workspace = {revision:0,name:null,draft:null};
        return json(response, 200, historyListing());
      }
      const removed = !url.pathname.endsWith("/restore");
      if (removed && (target.busy || ["starting","running","stopping","pausing","paused"].includes(target.run?.status))) return json(response, 409, {error:"Stop this workflow before archiving it."});
      target.removed = removed;
      if (!removed) target.updated_at = Date.now();
      if (activeChat.removed) {
        activeChat = [...chats.values()].filter(chat => !chat.removed).sort((a,b) => b.updated_at-a.updated_at)[0] || newChat();
        chats.set(activeChat.id, activeChat);
      }
      return json(response, 200, historyListing());
    }
    if (request.method === "POST" && (url.pathname === "/v1/chats" || /^\/v1\/chats\/[^/]+\/activate$/.test(url.pathname))) {
      await readBody(request);
      const id = url.pathname === "/v1/chats" ? null : url.pathname.split("/")[3];
      const next = id ? chats.get(id) : newChat();
      if (!next || next.removed) return json(response, 404, { error: "unknown chat" });
      activeChat = next;
      chats.set(next.id, next);
      return json(response, 200, chatSummary(next));
    }
    if (request.method === "GET" && url.pathname === "/v1/chat") {
      return json(response, 200, { ...chatSummary(chat), messages: chat.messages });
    }
    if (request.method === "POST" && url.pathname === "/v1/chat") {
      return readBody(request).then((body) => converse(body, response, chat));
    }
    if (request.method === "POST" && url.pathname === "/v1/chat/stop") {
      // As the daemon does once the assistant's backend took the interrupt.
      if (chat.busy) publishChat("assistant", "Interrupted", null, false, [], chat, true, false, [], true, true);
      return json(response, 200, { busy: false });
    }
    // The real daemon saves the image under the chat's state directory and
    // answers with that path; the fake only needs to answer the same way.
    if (request.method === "POST" && url.pathname === "/v1/chat/attachments") {
      const chunks = [];
      for await (const chunk of request) chunks.push(chunk);
      const bytes = Buffer.concat(chunks);
      const png = bytes.subarray(0, 8).equals(Buffer.from("89504e470d0a1a0a", "hex"));
      const extension = request.headers["x-attachment-extension"] || "bin";
      const name = randomUUID() + "." + (png ? "png" : extension);
      attachments.set(name, bytes);
      return json(response, 201, { path: `/omar/state/attachments/${name}` });
    }
    const attached = /^\/v1\/chat\/attachments\/([^/]+)$/.exec(url.pathname);
    if (request.method === "GET" && attached) {
      const bytes = attachments.get(attached[1]);
      if (!bytes) return json(response, 404, { error: "not found" });
      response.writeHead(200, { "content-type": attached[1].endsWith(".png") ? "image/png" : "application/octet-stream", "content-length": bytes.length, "x-content-type-options": "nosniff" });
      return response.end(bytes);
    }
    if (request.method === "GET" && url.pathname === "/v1/chat/files") {
      return json(response, 200, { files: chat.messages.flatMap((message) => message.role === "assistant" ? message.files ?? [] : []) });
    }
    // Older messages; the fake's stream replays everything, so the studio
    // only asks after a reconnect that skipped some.
    if (request.method === "GET" && url.pathname === "/v1/chat/messages") {
      const before = Number(url.searchParams.get("before") ?? Infinity);
      const limit = Number(url.searchParams.get("limit") ?? 50);
      const older = chat.messages.filter((message) => message.sequence < before);
      return json(response, 200, { conversation_id: chat.id, messages: older.slice(-limit), more: older.length > limit });
    }
    const kept = /^\/v1\/chat\/files\/([^/]+)$/.exec(url.pathname);
    if (request.method === "GET" && kept) {
      const file = chatFiles.get(kept[1]);
      if (!file) return json(response, 404, { error: "not found" });
      return sendFile(response, file.name, file.bytes, url.searchParams.has("download"));
    }
    if (request.method === "GET" && url.pathname === "/v1/chat/events") {
      subscribeChat(response, chat);
      // As the runtime does: asked for, the assistant's records ride the same
      // stream, replayed after `agent_after` when given.
      const after = url.searchParams.get("agent_after");
      if (after !== null || url.searchParams.get("agent") === "1") {
        const log = agentLog("");
        for (const record of after === null ? [] : log.records) {
          if (record.seq > Number(after)) response.write(`event: agent_event\nid: ${record.seq}\ndata: ${JSON.stringify(record)}\n\n`);
        }
        log.subscribers.add(response);
        response.on("close", () => log.subscribers.delete(response));
      }
      return;
    }
    json(response, 404, { error: "not found" });
  };
  const server = createServer(handle);

  /**
   * The view port: the same pages and reads, no writes. Host files and what a
   * web agent is owed stay private, and the loopback diagram server is relayed
   * under its run because a remote viewer cannot reach it.
   */
  const viewServer = viewPort === null ? null : createServer((request, response) => {
    const path = new URL(request.url, "http://view").pathname.replace(/^\/chats\/[^/]+/, "");
    if (request.method === "GET" && path === "/health") {
      return json(response, 200, { status: "ok", protocol_version: 1, access: "view", ...(credentialed ? { credentialed: true } : {}) });
    }
    const refused = (request.method !== "GET" && request.method !== "OPTIONS") ||
      path.startsWith("/v1/workspaces") || /^\/v1\/runs\/[^/]+\/panel$/.test(path) ||
      path === "/v1/workflows" || path === "/v1/memory" ||
      (!credentialed && path === "/v1/usage") ||
      (path.startsWith("/v1/secrets") && !(credentialed && path === "/v1/secrets"));
    if (refused) return json(response, 403, { error: "read-only view" });
    return handle(request, response, !credentialed);
  });
  /** What a client sent up a view port's terminal: it should send nothing. */
  let viewMessages = 0;

  // A stand-in for the agent's tmux session: it announces a size the way the
  // daemon does, then echoes what is typed so a test can prove keystrokes
  // travelled up the same socket the screen comes down.
  const terminals = new WebSocketServer({ noServer: true });
  const upgrade = (view) => (request, socket, head) => {
    const url = new URL(request.url, "http://127.0.0.1");
    url.pathname = url.pathname.replace(/^\/chats\/[^/]+/, "");
    // The assistant has a route of its own: its tmux session is not named
    // like an agent's, so no agent name reaches it.
    const assistant = url.pathname === "/v1/agent/terminal";
    const signIn = /^\/v1\/backends\/([^/]+)\/terminal$/.exec(url.pathname);
    const match = assistant
      ? ["", "the assistant"]
      : signIn ?? /^\/v1\/agents\/(.+)\/terminal$/.exec(url.pathname);
    // CORS never reaches a WebSocket, so the daemon refuses foreign origins at
    // the handshake and the fake has to behave the same way.
    const origin = request.headers.origin;
    const local =
      !origin || /^https?:\/\/(localhost|127\.0\.0\.1|\[::1\])(:\d+)?$/.test(origin);
    if (view && credentialed && signIn) {
      socket.write("HTTP/1.1 403 Refused\r\n\r\n");
      socket.destroy();
      return;
    }
    if (!match || !local) {
      socket.write(`HTTP/1.1 ${match ? 403 : 404} Refused\r\n\r\n`);
      socket.destroy();
      return;
    }
    terminals.handleUpgrade(request, socket, head, (client) => {
      const agent = decodeURIComponent(match[1]);
      // A viewer is shown the window at its own size, whatever it asks for.
      let size = !view && url.searchParams.has("cols")
        ? { cols: Number(url.searchParams.get("cols")), rows: Number(url.searchParams.get("rows")) }
        : terminalSize;
      const draw = () => {
        if (!terminalReflow) return;
        // Full-screen fixture: right/bottom edge sentinels expose clipping,
        // and a cleared redraw exposes duplicate output after a width change.
        client.send(Buffer.from(`\x1b[2J\x1b[HFRAME ${size.cols}x${size.rows}` +
          `\x1b[2;1H${"x".repeat(size.cols - 1)}R` +
          `\x1b[${size.rows};1HBOTTOM`));
      };
      client.send(JSON.stringify(size));
      if (terminalReflow) client.send(Buffer.from("\x1b[?1049h"));
      draw();
      if (!terminalReflow) client.send(Buffer.from(`${agent} $ `));
      // tmux with mouse on asks for button-event tracking in SGR encoding.
      if (assistant && terminalMouse) {
        client.send(Buffer.from(`\x1b[?1002h\x1b[?1006h\r\n${WRAPPED_LINE}\r\n`));
      }
      let typed = "";
      let dragging = false;
      client.on("message", (data, isBinary) => {
        // A view discards all it is sent, and its page sends nothing.
        if (view) {
          viewMessages += 1;
          return;
        }
        // Text is a resize control frame, binary is keystrokes. The daemon
        // reflows the session and answers with the shape it settled on;
        // echoing a control frame back would type it at the shell instead.
        if (!isBinary) {
          size = JSON.parse(data.toString());
          client.send(JSON.stringify(size));
          draw();
          return;
        }
        // What is typed before Enter stands for the key: "bad" signs in
        // with one its vendor rejects, which only the test prompt finds.
        if (signIn) {
          typed += data.toString();
          if (typed.includes("\r")) {
            const action = signInActions[agent];
            if (action === "disconnect") {
              backendStatus[agent] = { status: "signed_out" };
            } else if (action === "sandbox") {
              sandboxStatus[agent] = { status: "connected", via: "anthropic key" };
            } else {
              backendStatus[agent] = { status: "connected", via: typed.startsWith("work") ? "work account" : "fake sign-in" };
              rejectedKeys[agent] = typed.startsWith("bad");
            }
            typed = "";
            if (action !== "connect") {
              client.send(Buffer.from(data));
              client.close(1000, "ended");
              return;
            }
          }
        }
        // "c" on the assistant's sign-in screen copies its link, as Claude
        // Code does: an OSC 52 write, which tmux forwards to the viewer.
        if (assistant && data.toString() === "c") {
          const link = Buffer.from(SIGN_IN_LINK).toString("base64");
          client.send(Buffer.from(`\x1b]52;c;${link}\x07`));
          return;
        }
        if (assistant && terminalMouse) {
          const keys = data.toString();
          // Releasing a drag ends tmux's selection: copy-pipe-and-cancel
          // sends it as OSC 52. A click without motion copies nothing.
          if (keys.startsWith("\x1b[<")) {
            if (/^\x1b\[<32;/.test(keys)) dragging = true;
            if (/^\x1b\[<0;\d+;\d+m$/.test(keys) && dragging) {
              const text = Buffer.from(DRAGGED_TEXT).toString("base64");
              client.send(Buffer.from(`\x1b]52;;${text}\x07`));
            }
            if (keys.endsWith("m")) dragging = false;
            return;
          }
          // Echoed as a terminal echoes it, so a test can see it arrive.
          if (keys === "\x03") {
            client.send(Buffer.from("^C"));
            return;
          }
        }
        client.send(Buffer.from(data));
      });
    });
  };
  server.on("upgrade", upgrade(false));
  viewServer?.on("upgrade", upgrade(true));

  let backend = "codex";
  /** Times the assistant was restarted, and why the next restart fails. */
  let restarts = 0;
  let restartFailure = "";
  /** A restart that takes until `releaseRestart`, and its answer. */
  let holdRestart = false;
  let restartHeld = null;
  /** Whether a run that says nothing runs in sandboxes (`[sandbox] enabled`). */
  const sandboxDefault = process.env.FAKE_SANDBOX_DEFAULT === "1";
  /** Each backend's key for sandboxes. */
  const sandboxStatus = {
    claude: { status: "signed_out" },
    codex: { status: "connected", via: "ChatGPT" },
    cursor: { status: "signed_out" },
    opencode: { status: "signed_out" },
    pi: { status: "signed_out" },
    agy: { status: "signed_out" },
  };
  /** Backends signed in with a key the test prompt finds rejected. */
  const rejectedKeys = {};
  /** What each backend's open terminal does: connect, replace, disconnect or sandbox. */
  const signInActions = {};
  /** Each backend's status; a sign-in in its terminal connects it. */
  const backendStatus = {
    claude: {
      status: "connected",
      via: "Claude Max",
      version: "9.9.9",
      tested: { min: "2.1.274", max: "2.1.310" },
      version_warning: { level: "warning", message: "claude 9.9.9 is newer than 2.1.310, the newest release OMAR is tested with; it may break, report issues at https://github.com/omar-os/omar/issues" },
    },
    codex: {
      status: "connected",
      via: "ChatGPT",
      version: "0.160.0",
      tested: { min: "0.154.0", max: "0.164.0" },
    },
    cursor: { status: "signed_out" },
    opencode: { status: "unknown", reason: "no answer" },
    pi: { status: "not_installed" },
    agy: { status: "not_installed" },
  };
  /**
   * What each backend's agents run on, as the daemon describes it. With
   * `credentialed`, Claude has a saved key beside its sign-in. The public view
   * port is not told what workflow agents use.
   */
  function credentialsOf(name, status, publicView) {
    const available = { provided: false, own_key: credentialed && name === "claude", subscription: status.status === "connected" };
    const active = available.own_key ? "own_key" : available.subscription ? "subscription" : null;
    return {
      choice: "automatic",
      available,
      active,
      options: ["automatic", "provided", "own_key", "subscription"],
      ...(publicView
        ? {}
        : { workflows: { state: active ? "ready" : "missing", source: active ?? "subscription", last4: available.own_key ? "1234" : null } }),
    };
  }
  function newChat() {
    return { id: randomUUID(), title: "New chat", created_at: Date.now(), updated_at: Date.now(), messages: [], subscribers: new Set(), sequence: 0, busy: false, runs: new Map(), workspace: { revision: 0, name: null, draft: null } };
  }
  let activeChat = newChat();
  const chats = new Map([[activeChat.id, activeChat]]);
  if (mainChat) {
    const main = { ...newChat(), title: "OMAR", main: true, updated_at: 0 };
    chats.set(main.id, main);
  }
  for (const { role, text } of chatMessages) publishChat(role, text, null);
  function chatSummary(value = activeChat) {
    return { id: value.id, title: value.title, main: !!value.main, created_at: value.created_at, updated_at: Math.max(value.updated_at, (value.run?.started_at ?? 0) * 1000, value.run?.activity_at ?? 0), workflow_name: value.workspace.name, message_count: value.messages.length, ea_id: [...chats.keys()].indexOf(value.id), busy: value.busy, awaiting_input: awaitingInput(value), run: value.run ?? null };
  }
  function historyListing() { return { active_id: activeChat.id, conversations: [...chats.values()].filter(chat => !chat.removed).map(chatSummary).sort((a, b) => b.updated_at - a.updated_at), removed_ids: [...chats.values()].filter(chat => chat.removed).map(chat => chat.id) }; }
  const agentToken = randomUUID();

  // As the daemon derives it: the last word that ends a turn is an unanswered question.
  function awaitingInput(chat) {
    const last = chat.messages.findLast((message) => !message.progress && !message.runtime);
    return last?.role === "assistant" && last.question === true;
  }

  function publishChat(role, text, design, progress = false, selection = [], chat = activeChat, runtime = false, question = false, files = [], endsTurn = false, interrupted = false, restart = false) {
    chat.sequence += 1;
    const message = {
      sequence: chat.sequence,
      role,
      text,
      progress,
      ...(runtime ? { runtime: true } : {}),
      ...(endsTurn ? { ends_turn: true } : {}),
      ...(interrupted ? { interrupted: true } : {}),
      ...(restart ? { restart: true } : {}),
      ...(question && !progress ? { question: true } : {}),
      design: design ?? null,
      selection,
      ...(files.length ? { files } : {}),
      // The assistant's last event when this was appended, where it keeps a log.
      ...(agentLogs.has("") ? { agent_seq: agentLogs.get("").records.at(-1)?.seq ?? 0 } : {}),
    };
    if (role === "operator" && !chat.main && !chat.messages.some((m) => m.role === "operator")) chat.title = text.slice(0, 80);
    chat.messages.push(message);
    chat.updated_at = Date.now();
    if (role === "operator") chat.busy = true;
    else if (endsTurn || !progress && !runtime) chat.busy = false;
    const kind = design ? "design_proposed" : "message";
    const frame = `id: ${message.sequence}\nevent: ${kind}\ndata: ${JSON.stringify(message)}\n\n`;
    for (const subscriber of chat.subscribers) subscriber.write(frame);
    return message;
  }

  function subscribeChat(response, chat) {
    response.writeHead(200, {
      ...CORS,
      "content-type": "text/event-stream",
      "cache-control": "no-cache",
      connection: "keep-alive",
    });
    response.write(`event: conversation\ndata: ${JSON.stringify(chatSummary(chat))}\n\n`);
    response.write(": connected\n\n");
    // Replay, matching the real server, so a reload rejoins the conversation.
    for (const message of chat.messages) {
      const kind = message.design ? "design_proposed" : "message";
      response.write(
        `id: ${message.sequence}\nevent: ${kind}\ndata: ${JSON.stringify(message)}\n\n`,
      );
    }
    const stateFrame = `event: chat_state\ndata: ${JSON.stringify(chatSummary(chat))}\n\n`;
    if (chat.run && liveChatReplayDelayMs) setTimeout(() => response.write(stateFrame), liveChatReplayDelayMs);
    else response.write(stateFrame);
    const subscribedChat = chat;
    subscribedChat.subscribers.add(response);
    response.on("close", () => subscribedChat.subscribers.delete(response));
  }

  /**
   * Stands in for the OMAR agent. Asks one clarifying question first, so the studio's
   * multi-turn handling is exercised, then proposes on the next message.
   */
  function converse(body, response, chat) {
    let request;
    try {
      request = JSON.parse(body);
    } catch {
      return json(response, 400, { error: "invalid request: not JSON" });
    }
    if (typeof request.text !== "string" || request.text.trim().length === 0) {
      return json(response, 400, { error: "message is empty" });
    }
    const selection = Array.isArray(request.selection) ? request.selection : [];
    if (selection.length > MAX_SELECTION) {
      return json(response, 400, {
        error: `selection names more than ${MAX_SELECTION} components`,
      });
    }
    if (request.conversation_id && request.conversation_id !== chat.id) return json(response, 409, { error: "The active chat changed." });
    const publish = (role, text, design, progress = false, question = false) => publishChat(role, text, design, progress, [], chat, false, question);
    const wasBusy = chat.busy;
    const operator = publishChat("operator", request.text, null, false, selection, chat);
    if (request.text.includes(UNDELIVERABLE_MARKER)) {
      chat.busy = wasBusy;
      return json(response, 502, { error: "could not resume assistant: claude exited (status 1): the disk is full", restart: true });
    }
    json(response, 202, operator);
    if (chat.main) {
      setTimeout(() => {
        if (/\bstart\b/i.test(request.text)) {
          const started = newChat();
          chats.set(started.id, started);
          publishChat("operator", request.text, null, false, [], started);
          started.busy = false;
          publish("assistant", `Started [${started.title}](?chat=${started.id}). Its OMAR agent takes it from there.`, null);
        } else {
          const others = [...chats.values()].filter(other => !other.main && !other.removed);
          publish("assistant", `You have ${others.length} workflows:\n\n${others.map(other => `- [${other.workspace.name ?? other.title}](?chat=${other.id})${awaitingInput(other) ? " — needs you" : ""}`).join("\n")}`, null);
        }
      }, stepMs);
      return;
    }
    if (request.text.includes(STALLED_MARKER)) return;
    if (request.text.includes(SIGNED_OUT_MARKER)) {
      // As the daemon's sign-in watch reports a lost login.
      setTimeout(() => publishChat("assistant", "**The assistant is signed out of claude**, so it cannot answer. Sign it in again: run `omar connect claude --replace`, or open its terminal (Inspect terminal, beside the message box) and sign in there. Or choose another connected assistant from the backend menu. Then send your message again.", null, false, [], chat, true, false, [], true), stepMs);
      return;
    }

    const asked = chat.messages.some(
      (message) => message.role === "assistant" && !message.progress,
    );
    // Real assistants narrate while they work; that must not end the wait.
    setTimeout(
      () => publish("assistant", "Reading the ports and reactions…", null, true),
      Math.max(10, stepMs / 3),
    );
    setTimeout(() => {
      // Asked while the chat's run is live, it changes that run's program,
      // as the envelope tells the real OMAR agent to: same main, edited in place.
      const live = latest(chat);
      if (live && ["running", "paused"].includes(live.record.status)) {
        const preview = structuredClone(golden);
        preview.status = "ready";
        publish("assistant", "Tightened the reviewer's prompt in the running workflow.", {
          program: `${live.program ?? PROPOSED_PROGRAM}\n// tightened by OMAR\n`,
          inputs: {},
          preview,
        });
        return;
      }
      if (!asked) {
        publish(
          "assistant",
          "Which agent should own the final write, the planner or the reviewer?",
          null,
          false,
          true,
        );
        return;
      }
      // The real daemon compiles the proposal and attaches the topology, so
      // the operator sees what they are approving before any run exists.
      const preview = structuredClone(golden);
      preview.status = "ready";
      // Markdown, because that is what the OMAR agent actually writes.
      publish(
        "assistant",
        "Drafted a **three-reaction** review loop.\n\n" +
          "- `planner` drafts the plan\n" +
          "- `reviewer` critiques it\n\n" +
          "```\nrequest -> planner -> reviewer -> result\n```",
        {
          program: PROPOSED_PROGRAM,
          inputs: { "flow.request": chat.messages[0]?.text ?? "" },
          preview,
          // Asked for safety, the real OMAR agent proves properties of what it proposes.
          ...(chat.messages.some((m) => m.role === "operator" && /\bsafe|\bprove/i.test(m.text))
            ? { lemmas: "", properties: structuredClone(PROPERTY_VERDICTS) }
            : {}),
        },
      );
      // Real assistants comment straight after proposing. That must not look
      // like a withdrawal of the proposal.
      setTimeout(
        () => publish("assistant", "It is in your queue for approval."),
        stepMs,
      );
    }, stepMs);
  }

  function latest(chat = activeChat) {
    return [...chat.runs.values()].at(-1);
  }

  /**
   * What the real daemon does with `POST /v1/programs/check`.
   *
   * The real one runs omarc; this recognises the same shapes the browser tests
   * need — a name that is not a program file, and the marker the suite already
   * uses to mean "omarc rejects this".
   */
  function checkProgram(body, response) {
    let request;
    try {
      request = JSON.parse(body);
    } catch {
      return json(response, 400, { error: "invalid request: not JSON" });
    }
    const filename = request.filename ?? "program.omar";
    if (!filename.endsWith(".omar") || filename.includes("/")) {
      return json(response, 200, {
        ok: false,
        errors: [
          `'${filename}' is not a program file name: it must be a plain name ending in .omar`,
        ],
      });
    }
    if (typeof request.program !== "string" || request.program.trim() === "") {
      return json(response, 200, { ok: false, errors: [`${filename}: empty program`] });
    }
    // Not a compiler: two shapes it recognises, so a test can write source that
    // reads like source instead of a marker string. Anything else is accepted,
    // and the conformance suite is what checks the real compiler's verdicts.
    const opens = (request.program.match(/{/g) ?? []).length;
    const closes = (request.program.match(/}/g) ?? []).length;
    if (request.program.includes(INVALID_MARKER) || opens !== closes) {
      return json(response, 200, {
        ok: false,
        errors: [
          `omarc failed: ${filename}: expected identifier, found some (Omar.Token.sym "{")`,
        ],
      });
    }
    // The daemon reports the team the program declares: the name on `main` when
    // it carries one, and the file's own stem otherwise. Not a compiler, but
    // enough of one that the answer depends on the text -- which is the whole
    // of what a drawing following the editor relies on.
    const declared =
      request.program.match(/\bmain\s+([A-Za-z_]\w*)/)?.[1] ??
      filename.replace(/\.omar$/, "");
    const answer = {
      ok: true,
      team: declared,
      open_inputs: openInputsOf(golden).map((port) => port.name),
      preview: { ...structuredClone(golden), team: declared },
    };
    // Only when asked, as the daemon does: a caller that wants validity alone
    // gets no timeline, and a client that reads one it did not ask for would
    // pass here and fail against the real thing.
    if (request.timeline) {
      // A timeline the shape of the real one: one tag per reaction, in the
      // order the captured topology has them. The real scheduling is the
      // runtime's, and the conformance suite is what checks it.
      const steps = golden.reactions.map((reaction, index) => ({
        timestamp: 0,
        microstep: index,
        events: reaction.triggers.map((id) => id.replace(/^(port|timer)::/, "")),
        reactions: [reaction.name],
      }));
      // Nothing set means nothing moves, which is the state the timeline has
      // to be able to show.
      answer.steps = (request.present ?? []).length > 0 ? steps : [];
      answer.truncated = false;
    }
    return json(response, 200, answer);
  }

  /** Inputs nothing in the topology writes to: a diagnostic, as on the daemon. */
  function openInputsOf(snapshot) {
    const fed = new Set(
      snapshot.edges.filter((edge) => edge.kind === "connection").map((edge) => edge.target),
    );
    return snapshot.ports.filter((port) => port.kind === "input" && !fed.has(port.id));
  }

  /** One pending invocation per reaction whose agent is on the `web` backend. */
  let nextTaskId = 1;
  function webPending(snapshot) {
    const web = new Set(
      snapshot.agents
        .filter((agent) => agent.backend.toLowerCase() === "web")
        .map((agent) => agent.id),
    );
    const port = (id) => snapshot.ports.find((p) => p.id === id);
    return snapshot.reactions
      .filter((reaction) => web.has(reaction.agent))
      .map((reaction) => ({
        task_id: nextTaskId++,
        // The name, not the id: that is what the daemon sends, because the
        // invocation protocol addresses an agent by the name the program
        // gave it.
        agent: snapshot.agents.find((a) => a.id === reaction.agent)?.name ?? reaction.agent,
        reaction: reaction.id,
        contract: reaction.contract,
        prompt: `Answer for ${reaction.name}.`,
        trigger_values: Object.fromEntries(
          reaction.triggers.map((id) => [port(id)?.name ?? id, "upstream"]),
        ),
        allowed_effects: Object.fromEntries(
          reaction.effects.map((id) => [port(id)?.name ?? id, port(id)?.type ?? "string"]),
        ),
      }));
  }

  async function admit(body, response, chat) {
    let request;
    try {
      request = JSON.parse(body);
    } catch {
      return json(response, 400, { error: "invalid request: not JSON" });
    }
    if (typeof request.program !== "string" || request.program.length === 0) {
      return json(response, 400, { error: "invalid request: missing program" });
    }
    if (request.program.includes(INVALID_MARKER)) {
      // What the real daemon does with a program omarc rejects.
      return json(response, 400, {
        error: "omarc failed: expected identifier, found some (Omar.Token.sym \"{\")",
      });
    }

    const runId = randomUUID();
    const address = `${host}:${server.address().port}`;
    const snapshot = structuredClone(golden);
    snapshot.status = "running";
    const requested = request.inputs?.["flow.request"];
    for (const port of snapshot.ports) {
      if (port.name === "flow.request" && typeof requested === "string") {
        port.value = requested;
      }
    }
    const entry = {
      record: {
        run_id: runId,
        team: snapshot.team,
        status: "running",
        diagram_address: address,
        started_at: Math.floor(Date.now() / 1000),
        finished_at: null,
        error: null,
      },
      // What the run executes, so a mutation can tell an edit from none.
      program: request.program,
      filename: request.filename,
      // What the operator chose at the confirmation, so a test can read it back.
      options: {
        keep_workspaces: request.keep_workspaces === true,
        checkpoint_period: typeof request.checkpoint_period === "string" ? request.checkpoint_period : null,
        sandbox: request.sandbox === true,
        no_sandbox: request.no_sandbox === true,
      },
      // One workspace per instance, named after the run: the file viewer
      // shows a run's own, never another run's.
      workspaces: [{ id: runId.replaceAll("-", "").slice(0, 32), instance: "leader", deployment_id: runId, restored_from: null }],
      snapshot,
      subscribers: new Set(),
      sequence: 0,
      driving: false,
      // What the run's web agents owe. The real daemon builds this from live
      // invocations; here it is seeded for the reaction whose agent the
      // captured topology puts on the `Web` backend, so a client has something
      // to answer.
      pending: webPending(snapshot),
      answered: null,
    };
    // Each live run has an independent diagram server, just like the runtime.
    const diagramServer = createServer((request, response) => {
      if (request.url === "/v1/diagram") return json(response, 200, entry.snapshot);
      if (request.url === "/v1/events") return subscribe(response, entry);
      return json(response, 404, { error: "not found" });
    });
    await new Promise((resolve) => diagramServer.listen(0, host, resolve));
    entry.record.diagram_address = `${host}:${diagramServer.address().port}`;
    entry.diagramServer = diagramServer;
    runs.set(runId, entry);
    chat.runs.set(runId, entry);
    chat.run = entry.record;
    json(response, 201, entry.record);
  }

  function subscribe(response, entry = latest()) {
    if (!entry) return json(response, 404, { error: "no run" });
    response.writeHead(200, {
      ...CORS,
      "content-type": "text/event-stream",
      "cache-control": "no-cache",
      connection: "keep-alive",
    });
    response.write(": connected\n\n");
    entry.subscribers.add(response);
    response.on("close", () => entry.subscribers.delete(response));

    // The real diagram server does not replay history, and a real run lasts far
    // longer than a subscriber takes to attach. Only start driving once someone
    // is listening, so the test can never lose the race and hang.
    if (!entry.driving) {
      entry.driving = true;
      void driveRun(entry);
    }
  }

  /** Two checkpoints at the fake timeline's first two tags; the newer is the resume point. */
  function checkpointsOf(entry) {
    entry.checkpoints ??= [
      { id: "cp-1", sequence: 1, parent: null, trigger: "manual", completed_tag: [0, 0], next_tag: [0, 1], created_at: 1 },
      { id: "cp-2", sequence: 2, parent: "cp-1", trigger: "pause", completed_tag: [0, 1], next_tag: [0, 2], created_at: 2 },
    ];
    entry.resumePoint ??= "cp-2";
    return entry.checkpoints;
  }

  /** A mutation lands as a checkpoint of its own, the new resume point. */
  function applyMutation(entry) {
    const checkpoints = checkpointsOf(entry);
    const parent = entry.resumePoint;
    const sequence = checkpoints.length + 1;
    const id = `cp-${sequence}`;
    checkpoints.push({
      id,
      sequence,
      parent,
      trigger: "mutation",
      completed_tag: [0, 1],
      next_tag: [0, 2],
      created_at: sequence,
      mutation: entry.record.mutation.changes,
    });
    entry.resumePoint = id;
    entry.record.mutation = { ...entry.record.mutation, status: "applied", checkpoint: id };
  }

  function publish(entry, kind, payload, tag = null) {
    entry.sequence += 1;
    entry.snapshot.sequence = entry.sequence;
    const event = {
      protocol_version: 1,
      sequence: entry.sequence,
      team: entry.snapshot.team,
      tag,
      kind,
      payload,
    };
    const frame = `id: ${event.sequence}\nevent: ${kind}\ndata: ${JSON.stringify(event)}\n\n`;
    for (const subscriber of entry.subscribers) subscriber.write(frame);
  }

  /** The loop's clock starts once the agents are up: a beat after the run. */
  function startClock(entry) {
    entry.snapshot.clock_origin = Date.now();
    publish(entry, "clock_started", { clock_origin: entry.snapshot.clock_origin });
  }

  /** Walk the captured topology the way a real run would. */
  async function driveRun(entry) {
    const wait = () => new Promise((resolve) => setTimeout(resolve, stepMs));
    if (eventFlood) {
      // Noise on the first reaction, ten batches a second, from the first
      // subscriber until the run ends: however slowly the walk itself goes.
      const [noisy] = entry.snapshot.reactions;
      let started = false;
      entry.flood = setInterval(() => {
        if (["completed", "stopped", "failed"].includes(entry.record.status)) return clearInterval(entry.flood);
        if (entry.record.status !== "running") return;
        for (let i = 0; i < eventFlood / 10; i += 1) {
          started = !started;
          publish(entry, started ? "reaction_started" : "reaction_completed", { reaction: noisy.id }, entry.snapshot.current_tag ?? null);
        }
      }, 100);
    }
    await wait();
    publish(entry, "run_started", {});
    // A sandboxed run's teams each come up in a sandbox named the way the
    // runtime names them, after the instance's workspace.
    if (entry.options.sandbox) {
      for (const instance of entry.snapshot.instances ?? []) {
        instance.sandbox = `omar-team-${entry.record.run_id.slice(0, 8)}-${instance.name}`;
        publish(entry, "sandbox_started", { instance: instance.id, sandbox: instance.sandbox });
      }
    }
    startClock(entry);
    // A pause lands at a tag boundary: nothing in flight, a checkpoint
    // announced, and the walk parked until a resume sets the run going.
    const boundary = async () => {
      if (entry.record.status !== "pausing") return;
      // Held briefly, as the stop is, so the pausing state is one a test can
      // observe before the boundary lands.
      await new Promise((resolve) => setTimeout(resolve, 400));
      entry.record.status = "paused";
      entry.record.finished_at = Math.floor(Date.now() / 1000);
      entry.snapshot.status = "paused";
      publish(entry, "run_checkpointed", { checkpoint: "cp-2", trigger: "pause" }, { timestamp: 0, microstep: 1 });
      publish(entry, "run_paused", { checkpoint: "cp-2" });
      // A pause a mutation asked for: apply it, then resume on our own.
      if (entry.record.mutation?.status === "pending") {
        applyMutation(entry);
        entry.record.status = "running";
        entry.record.finished_at = null;
      }
      while (entry.record.status === "paused") await wait();
      entry.snapshot.status = "running";
      publish(entry, "run_started", {});
      startClock(entry);
    };

    for (const [index, reaction] of entry.snapshot.reactions.entries()) {
      await boundary();
      // Nanoseconds, as the runtime sends them: a tag a second apart, each one
      // a fixed 250ms behind its logical time so the readout has something to
      // show that is neither zero nor a round second.
      const tag = { timestamp: (index + 1) * 1_000_000_000, microstep: 0 };
      const lag = 250_000_000;
      entry.snapshot.current_tag = tag;
      entry.snapshot.lag = lag;
      // As the runtime does: a new tag makes every task idle again.
      for (const other of entry.snapshot.reactions) { other.status = "idle"; other.invocation_id = null; }
      publish(entry, "tag_advanced", { lag }, tag);
      await wait();

      reaction.status = "running";
      reaction.invocation_id = `inv-${index}`;
      publish(entry, "reaction_started", { reaction: reaction.id }, tag);
      await wait();

      // A web-backed reaction parks until a client answers it, which is the
      // whole point of the backend. Driving straight past would let the run
      // finish while a panel still showed work outstanding — and would make a
      // test of "answer it and the run moves" test nothing.
      while ((entry.pending ?? []).some((item) => item.reaction === reaction.id)) {
        if (webFailure) {
          entry.record.status = "failed";
          entry.record.error = webFailure;
          entry.record.finished_at = Math.floor(Date.now() / 1000);
          entry.snapshot.status = "failed";
          entry.pending = [];
          publish(entry, "run_failed", { message: webFailure });
          return;
        }
        await wait();
      }

      reaction.status = "completed";
      for (const port of entry.snapshot.ports) {
        if (reaction.effects.includes(port.id)) {
          port.value = `${reaction.contract} value`;
          port.last_tag = tag;
        }
      }
      publish(entry, "reaction_completed", { reaction: reaction.id }, tag);
      await wait();
    }
    await boundary();

    entry.snapshot.status = "completed";
    entry.record.status = "completed";
    entry.record.finished_at = Math.floor(Date.now() / 1000);
    publish(entry, "run_completed", { outputs: { result: "final answer" } });
  }

  await new Promise((resolve) => server.listen(port, host, resolve));
  if (viewServer) await new Promise((resolve) => viewServer.listen(viewPort, host, resolve));
  return {
    url: `http://${host}:${server.address().port}`,
    viewUrl: viewServer ? `http://${host}:${viewServer.address().port}` : null,
    get viewMessages() {
      return viewMessages;
    },
    agentToken,
    /** Who the page dismissed: an agent's name, or null for the assistant. */
    get dismissed() {
      return [...dismissed];
    },
    /** Mark the assistant or agents as waiting on a terminal prompt. */
    setBlocked(next) {
      blocked = { assistant: null, agents: [], ...next };
    },
    /** Answer `/v1/usage` with this report. */
    setUsage(next) {
      usage = next;
    },
    /** List worker agents as the chat's OMAR agent's spawned ones. */
    setAgents(next) {
      chatAgents = next;
    },
    /**
     * Append to an agent's event log (`""` for the assistant) and send it to
     * the page's live tail. `event` is a record without its seq and ts.
     */
    pushAgentEvent,
    /**
     * Whether `agent` takes a message into its running turn; when not,
     * `unsupported` is why its backend cannot, and the message is queued.
     */
    setAgentSteers(agent, steers, unsupported) {
      agentLog(agent).steers = steers;
      agentLog(agent).unsupported = steers ? undefined : unsupported;
    },
    get restarts() {
      return restarts;
    },
    /** The assistant's terminal went away mid-turn, as the daemon records it. */
    loseTurn() {
      activeChat.busy = false;
    },
    /** The assistant's process ended mid-turn, as the daemon reports it. */
    stopAssistant() {
      publishChat("assistant", "**The assistant stopped before it finished:** claude: the sign-in has expired (status 1)", null, false, [], activeChat, true, false, [], true, false, true);
    },
    slowRestart() {
      holdRestart = true;
    },
    releaseRestart() {
      holdRestart = false;
      restartHeld();
    },
    failRestart(why) {
      restartFailure = why;
    },
    /** Events the page sent to physical actions. */
    get scheduled() {
      return [...scheduled];
    },
    /** What the page posted to agents' controls. */
    get agentControls() {
      return [...agentControls];
    },
    /** A chat message, as the runtime appends one: `operator` or `assistant`. */
    say(role, text) {
      return publishChat(role, text, null, false, [], activeChat);
    },
    publishRuntime(text) {
      return publishChat("assistant", text, null, false, [], activeChat, true);
    },
    async close() {
      for (const client of terminals.clients) client.terminate();
      terminals.close();
      for (const entry of runs.values()) {
        clearInterval(entry.flood);
        for (const subscriber of entry.subscribers) subscriber.end();
        entry.diagramServer.closeAllConnections();
        await new Promise((resolve) => entry.diagramServer.close(resolve));
      }
      for (const chat of chats.values()) for (const subscriber of chat.subscribers) subscriber.end();
      for (const log of agentLogs.values()) for (const subscriber of log.subscribers) subscriber.end();
      // Pooled keep-alive sockets would otherwise hold `close` open until they
      // idle out, adding seconds to every test.
      server.closeAllConnections();
      await new Promise((resolve) => server.close(resolve));
      if (viewServer) {
        viewServer.closeAllConnections();
        await new Promise((resolve) => viewServer.close(resolve));
      }
    },
  };
}

function readBody(request) {
  return new Promise((resolve, reject) => {
    let body = "";
    request.on("data", (chunk) => {
      body += chunk;
    });
    request.on("end", () => resolve(body));
    request.on("error", reject);
  });
}

/** A file to open or, with `download`, save; typed by name as the runtime does. */
function sendFile(response, name, bytes, download) {
  const types = { pdf: "application/pdf", txt: "text/plain; charset=utf-8", png: "image/png", jpg: "image/jpeg", jpeg: "image/jpeg", gif: "image/gif", webp: "image/webp" };
  const type = types[name.split(".").pop().toLowerCase()];
  response.writeHead(200, {
    "content-type": type ?? "application/octet-stream",
    "content-disposition": `${type && !download ? "inline" : "attachment"}; filename*=UTF-8''${encodeURIComponent(name)}`,
    "content-length": bytes.length,
    "x-content-type-options": "nosniff",
  });
  response.end(bytes);
}

function json(response, status, body) {
  const payload = JSON.stringify(body);
  response.writeHead(status, {
    ...CORS,
    "content-type": "application/json",
    "content-length": Buffer.byteLength(payload),
  });
  response.end(payload);
}

export { INVALID_MARKER, STALLED_MARKER };

// `node tests/fake-serve.mjs` for manual poking against `npm run dev`.
if (import.meta.url === `file://${process.argv[1]}`) {
  const fake = await startFakeServe();
  console.log(`fake omar serve: ${fake.url}`);
}
