/**
 * What the client does with the protocol. What the protocol *is* now lives in
 * `protocol-generated.ts`, emitted from the Rust wire types by
 * `cargo test protocol`.
 *
 * They used to be one hand-written file per language with nothing holding them
 * together, and they drifted: `stopped` is a status the daemon has answered for
 * as long as `RunEnd::Stopped` has existed, and it appeared in neither the
 * union here nor the check below.
 *
 * Re-exported rather than replaced, so every existing import still resolves
 * from here and the split is invisible to callers.
 */
export type {
  Conversation,
  ConversationSummary,
  ChatFile,
  ChatMessage,
  ChatRole,
  DiagramAgent,
  DiagramEdge,
  DiagramEvent,
  DiagramEventKind,
  DiagramInstance,
  DiagramPort,
  DiagramReaction,
  DiagramSnapshot,
  DiagramStatus,
  DiagramTag,
  DiagramTimer,
  EdgeKind,
  Lifetime,
  PortKind,
  PropertyVerdict,
  ProofProblem,
  ProposedDesign,
  ReactionStatus,
  RunRecord,
  RunStatus,
  RunTriggers,
  TriggerAction,
  TriggerSource,
} from "./protocol-generated.ts";

export {
  CHAT_ROLES,
  DIAGRAM_EVENT_KINDS,
  DIAGRAM_STATUSES,
  EDGE_KINDS,
  PORT_KINDS,
  REACTION_STATUSES,
  RUN_STATUSES,
} from "./protocol-generated.ts";

import { CHAT_ROLES, RUN_STATUSES } from "./protocol-generated.ts";
import type {
  ChatMessage,
  DiagramAgent,
  Lifetime,
  DiagramEvent,
  DiagramPort,
  DiagramSnapshot,
  RunRecord,
  RunStatus,
} from "./protocol-generated.ts";

export const DIAGRAM_PROTOCOL_VERSION = 1;

/** A lifetime as the program spells it: `per tag`, `per 5 tasks`. */
export function lifetimeLabel(lifetime: Lifetime): string {
  return lifetime.count === 1 ? `per ${lifetime.unit}` : `per ${lifetime.count} ${lifetime.unit}s`;
}

/**
 * What OMAR sets in an agent's environment, one line each: its `env` grants
 * by name (a literal's value, a vault entry's name, never a vault value), then
 * its own backend's sign-in, which it gets without a line.
 */
export function environmentLines(agent: Pick<DiagramAgent, "backend" | "env">): string[] {
  // A snapshot from before grants existed has none.
  const grants = (agent.env ?? []).map((grant) =>
    grant.vault != null ? `${grant.name} ← vault ${grant.vault} (secret)` : `${grant.name} = ${JSON.stringify(grant.value ?? "")}`,
  );
  return [...grants, `${agent.backend} sign-in: its own, implicit; no other backend's key`];
}

/** Version of the `omar serve` run-admission API, distinct from the diagram protocol. */
export const SERVE_PROTOCOL_VERSION = 1;

/** Largest unit that still divides a whole number of nanoseconds. */
const DURATION_UNITS: [number, string][] = [
  [3_600_000_000_000, "h"],
  [60_000_000_000, "min"],
  [1_000_000_000, "s"],
  [1_000_000, "ms"],
  [1_000, "us"],
  [1, "ns"],
];

/**
 * A span of nanoseconds, in the largest unit that divides it exactly.
 *
 * `30000000000` is a number nobody can read at a glance and everybody has to
 * count the digits of. `30s` is the same fact. Exact division rather than
 * rounding, because `1500ms` is true where `1.5s` invites a reader to wonder
 * what was dropped — and a diagram that rounds a delay is lying about the
 * program.
 */
export function formatDuration(nanos: number): string {
  if (!Number.isFinite(nanos)) return "—";
  if (nanos === 0) return "0";
  if (nanos < 0) return `-${formatDuration(-nanos)}`;
  const [scale, unit] =
    DURATION_UNITS.find(([size]) => nanos % size === 0) ??
    DURATION_UNITS[DURATION_UNITS.length - 1];
  return `${nanos / scale}${unit}`;
}

/**
 * Time left before something fires, read at a glance.
 *
 * Coarser than `formatDuration` on purpose. A schedule is a fact of the
 * program and is shown exactly; a countdown is a moving reading, so it is
 * shown in the largest units that still say something: `1 m 30 s`, never
 * milliseconds once there is a whole second to show, never seconds left out
 * because a minute happens to divide them. Rounded up, so it reads `1 s`
 * right until the firing and never shows a zero that is not yet true. At or
 * past the firing it reads `due`.
 */
export function formatCountdown(nanos: number): string {
  if (!Number.isFinite(nanos)) return "—";
  if (nanos <= 0) return "due";
  const millis = Math.ceil(nanos / 1_000_000);
  if (millis < 1000) return `${millis} ms`;
  const seconds = Math.ceil(nanos / 1_000_000_000);
  const parts: string[] = [];
  const hours = Math.floor(seconds / 3600);
  const minutes = Math.floor((seconds % 3600) / 60);
  const rest = seconds % 60;
  if (hours > 0) parts.push(`${hours} h`);
  if (minutes > 0) parts.push(`${minutes} m`);
  if (rest > 0) parts.push(`${rest} s`);
  return parts.join(" ");
}

/**
 * The run's physical clock as of `now` (wall milliseconds), in the
 * nanoseconds of run time a tag is stamped in.
 *
 * The runtime says where its logical time zero stands on the wall clock
 * (`clock_origin`, announced when the loop starts its clock, after the agents
 * are up, and set back on a resume by the time already spent), so the clock
 * is simply wall time since then. That is right before the first tag, which
 * is where a timer's offset is counted from, and nothing published within a
 * tag moves it. A timer due two minutes after a tag that was a minute late
 * reads one minute away, since the tag's lag is in that elapsed time too.
 *
 * A runtime that has not announced its origin is read as the current tag
 * plus its lag, carried on from when this client first saw that tag: right
 * unless the client connected mid-tag.
 */
export function runClockAt(
  snapshot: Pick<DiagramSnapshot, "current_tag" | "lag" | "clock_origin">,
  now: number,
  firstSeen: number,
): number {
  if (typeof snapshot.clock_origin === "number") {
    return Math.max(0, now - snapshot.clock_origin) * 1_000_000;
  }
  return (
    (snapshot.current_tag?.timestamp ?? 0) +
    (snapshot.lag ?? 0) +
    Math.max(0, now - firstSeen) * 1_000_000
  );
}

/** One invocation a `Web` agent is waiting on, as the daemon reports it. */
export type PendingInvocation = {
  task_id: number;
  agent: string;
  reaction: string;
  contract: string;
  /** Already interpolated, so this is the instruction an agent would read. */
  prompt: string;
  trigger_values: Record<string, unknown>;
  /** Port name to declared type. Exactly what this invocation may write. */
  allowed_effects: Record<string, string>;
};

/**
 * Inputs nothing inside the topology writes to.
 *
 * A diagnostic, matching the daemon's own. A program that closes its loop has
 * none; one that has some has a port nothing will ever drive. The projection
 * treats them as arriving, because the question it answers is what the program
 * would do if they did.
 */
export function openInputs(snapshot: DiagramSnapshot): DiagramPort[] {
  const fed = new Set(
    snapshot.edges.filter((edge) => edge.kind === "connection").map((edge) => edge.target),
  );
  return snapshot.ports.filter((port) => port.kind === "input" && !fed.has(port.id));
}

/**
 * Turn what an operator typed into a value of the port's type.
 *
 * The runtime checks a value against its port before it reaches the run, and it
 * wants JSON: a number for `int`, a boolean for `bool`, null for a signal.
 * Sending the raw text would fail every port that is not a string, with an
 * error about a type the operator never chose.
 *
 * Returns `undefined` when the text cannot be read as the type, which the panel
 * shows as a problem with that field rather than sending and being refused.
 */
export function parseInputValue(type: string, text: string): unknown | undefined {
  // An enum string (`string in ["a","b"]`) is typed as bare text, like the CLI;
  // whether it is an admitted value is the runtime's answer, not the parser's.
  if (type.startsWith("string in ")) return text;
  const trimmed = text.trim();
  switch (type) {
    case "string":
    case "path":
    case "bytes":
      // Not trimmed: whitespace can be part of what was meant.
      return text;
    case "signal":
      return null;
    case "bool":
      if (trimmed === "true") return true;
      if (trimmed === "false") return false;
      return undefined;
    case "int":
      return /^-?\d+$/.test(trimmed) ? Number(trimmed) : undefined;
    case "float": {
      const value = Number(trimmed);
      return trimmed !== "" && Number.isFinite(value) ? value : undefined;
    }
    default:
      // `list<int>`, `option<string>` and friends are given as JSON.
      try {
        return JSON.parse(trimmed);
      } catch {
        return undefined;
      }
  }
}

/**
 * The agents a client answers for: those the program put on the `web` backend.
 *
 * Read off the snapshot rather than asked for, so a client knows a panel exists
 * from the same drawing everyone else sees.
 */
export function webAgents(snapshot: DiagramSnapshot): Set<string> {
  return new Set(
    snapshot.agents
      .filter((agent) => agent.backend.toLowerCase() === "web")
      .map((agent) => agent.id),
  );
}

export function assertChatMessage(value: unknown): ChatMessage {
  if (!value || typeof value !== "object") {
    throw new Error("Chat message is not an object.");
  }
  const message = value as Partial<ChatMessage>;
  if (typeof message.sequence !== "number" || typeof message.text !== "string") {
    throw new Error("Chat message is missing required fields.");
  }
  if (!CHAT_ROLES.includes(message.role as (typeof CHAT_ROLES)[number])) {
    throw new Error(`Unsupported chat role ${String(message.role)}.`);
  }
  const progress = message.progress === true;
  // Older daemons predate selection; an absent one is simply none.
  const selection = Array.isArray(message.selection)
    ? message.selection.filter((name): name is string => typeof name === "string")
    : [];
  // Keep what the assertion normalises. Calling it only for its throw left the
  // preview without the defaults every other snapshot gets, so a design from a
  // runtime that predates a field reached the renderer missing it.
  let design = message.design ?? null;
  if (design !== null) {
    if (typeof design.program !== "string") {
      throw new Error("Proposed design is missing its program.");
    }
    const files = design.files ?? {};
    if (!files || typeof files !== "object" || Array.isArray(files) || Object.values(files).some((contents) => typeof contents !== "string")) {
      throw new Error("Proposed design files must map relative paths to text.");
    }
    design = { ...design, files, preview: assertDiagramSnapshot(design.preview) };
  }
  // Older daemons predate files, and a malformed entry cannot be offered.
  const files = Array.isArray(message.files)
    ? message.files.filter((file) => file && typeof file.id === "string" && typeof file.name === "string" && typeof file.size === "number")
    : [];
  return { ...message, design, progress, selection, files, runtime: message.runtime === true } as ChatMessage;
}

export type RunRequest = {
  program: string;
  inputs: Record<string, unknown>;
  conversation_id?: string;
  /** Seconds an agent may leave a step unanswered before it is retried; 300 if absent. */
  retry_seconds?: number;
  /**
   * Files the program imports, by the relative path it imports them under.
   * Staged beside the program; absent, the program imports nothing.
   */
  files?: Record<string, string>;
  /** Keep the instances' workspaces when the run ends; off, they go with it. */
  keep_workspaces?: boolean;
  /** `off`, `tag`, `30m` (physical) or `logical:30m`; the daemon's default is an hour. */
  checkpoint_period?: string;
  /** Run each team instance in a Docker Sandbox. */
  sandbox?: boolean;
  /** Run on the host even where the runtime's config turns sandboxes on. */
  no_sandbox?: boolean;
};

/**
 * Whether the run is over, however it ended.
 *
 * `stopped` is an ending like any other — it is what a stop asked for, not a
 * failure. It was missing here for as long as the daemon could answer it.
 */
export function isRunFinished(status: RunStatus): boolean {
  return (
    status === "completed" ||
    status === "stopped" ||
    status === "hard_stopped" ||
    status === "paused" ||
    status === "failed"
  );
}

export function assertRunRecord(value: unknown): RunRecord {
  if (!value || typeof value !== "object") {
    throw new Error("Run response is not an object.");
  }
  const record = value as Partial<RunRecord>;
  if (typeof record.run_id !== "string" || typeof record.team !== "string") {
    throw new Error("Run response is missing required run fields.");
  }
  // Checked against the generated list, so a status the daemon adds cannot be
  // one the client rejects. This is why the generator emits a runtime array and
  // not only a type: a type would have been erased before this ran.
  if (!RUN_STATUSES.includes(record.status as RunStatus)) {
    throw new Error(`Unsupported run status ${String(record.status)}.`);
  }
  return record as RunRecord;
}

export function assertDiagramSnapshot(value: unknown): DiagramSnapshot {
  if (!value || typeof value !== "object") {
    throw new Error("Diagram response is not an object.");
  }
  const snapshot = value as Partial<DiagramSnapshot>;
  if (snapshot.protocol_version !== DIAGRAM_PROTOCOL_VERSION) {
    throw new Error(
      `Unsupported diagram protocol ${String(snapshot.protocol_version)}.`,
    );
  }
  if (
    typeof snapshot.team !== "string" ||
    !Array.isArray(snapshot.ports) ||
    !Array.isArray(snapshot.reactions) ||
    !Array.isArray(snapshot.edges)
  ) {
    throw new Error("Diagram response is missing required topology fields.");
  }
  // Older runtimes send no instances; those programs draw as one container
  // named after the program, which is what they were before.
  return {
    ...snapshot,
    instances: Array.isArray(snapshot.instances) ? snapshot.instances : [],
    // Likewise for timers: a runtime without them sends no field at all.
    timers: Array.isArray(snapshot.timers) ? snapshot.timers : [],
    // A runtime that does not measure lag is not a runtime with no lag, so
    // this stays null and the readout says so rather than claiming zero.
    lag: typeof snapshot.lag === "number" ? snapshot.lag : null,
    // Likewise `within`: a reaction that declares no deadline, and one from a
    // runtime that predates them, both arrive without the field. The type says
    // `number | null`, so make that true rather than leaving `undefined` for
    // every reader to guard against.
    reactions: (snapshot.reactions ?? []).map((reaction) => ({
      ...reaction,
      within: typeof reaction.within === "number" ? reaction.within : null,
    })),
  } as DiagramSnapshot;
}

/**
 * Fold a live event into the snapshot it belongs to.
 *
 * The per-run diagram server dies with the run, so the refetch that follows the
 * last events can lose the race and leave a reaction painted as running for
 * good. Applying the event directly means the picture is right whether or not
 * the server is still there to ask.
 */
export function applyDiagramEvent(
  snapshot: DiagramSnapshot,
  event: DiagramEvent,
): DiagramSnapshot {
  const reactionId = (event.payload as { reaction?: unknown }).reaction;
  const withReaction = (
    id: unknown,
    change: Partial<DiagramSnapshot["reactions"][number]>,
  ) =>
    snapshot.reactions.map((reaction) =>
      reaction.id === id ? { ...reaction, ...change } : reaction,
    );

  switch (event.kind) {
    case "agent_attempt": {
      const { agent, attempt } = event.payload as { agent?: unknown; attempt?: Record<string, unknown> };
      // A window is published as it starts, serves invocations and ends:
      // the latest of each replaces the last.
      const upsert = (attempts: Record<string, unknown>[]) => {
        if (!attempt) return attempts;
        const at = attempts.findIndex((item) => item.attempt_id === attempt.attempt_id);
        return at < 0 ? [...attempts, attempt] : attempts.map((item, index) => index === at ? attempt : item);
      };
      return {
        ...snapshot,
        agents: snapshot.agents.map((item) => item.id === agent ? { ...item, attempts: upsert(item.attempts) } : item),
      };
    }
    case "reaction_started":
      return {
        ...snapshot,
        current_tag: event.tag ?? snapshot.current_tag,
        reactions: withReaction(reactionId, { status: "running" }),
      };
    case "reaction_completed":
      return {
        ...snapshot,
        current_tag: event.tag ?? snapshot.current_tag,
        reactions: withReaction(reactionId, {
          status: "completed",
          invocation_id: null,
        }),
      };
    case "tag_advanced": {
      // A timer arrives in the same map as the ports; it is the one that fired
      // at this tag. Reading it from the event rather than refetching is what
      // keeps the clock moving after the run's server has gone.
      const fired = (event.payload?.ports ?? {}) as Record<string, unknown>;
      const lag = (event.payload as { lag?: unknown }).lag;
      return {
        ...snapshot,
        current_tag: event.tag ?? snapshot.current_tag,
        // Carried on the event as well as the snapshot, so the reading stays
        // right after the run's server has gone and there is nothing to refetch.
        lag: typeof lag === "number" ? lag : snapshot.lag,
        // A new tag: a task reads idle until it fires again, and its last
        // check result belongs to the invocation that is now history.
        reactions: snapshot.reactions.map((reaction) => {
          if (reaction.status === "idle" && !reaction.check) return reaction;
          const next = { ...reaction, status: "idle" as const, invocation_id: null };
          delete next.check;
          return next;
        }),
        // As serve applies it: refetches are throttled, so the picture must
        // not wait on one for the values a tag carries.
        ports: snapshot.ports.map((port) =>
          port.name in fired ? { ...port, value: fired[port.name], last_tag: event.tag } : port,
        ),
        timers: snapshot.timers.map((timer) =>
          timer.name in fired ? { ...timer, last_tag: event.tag } : timer,
        ),
      };
    }
    case "run_completed":
      // The run cannot have completed with a reaction still in flight, so
      // anything left running did finish, whatever the last fetch saw.
      return {
        ...snapshot,
        status: "completed",
        reactions: snapshot.reactions.map((reaction) =>
          reaction.status === "running"
            ? { ...reaction, status: "completed", invocation_id: null }
            : reaction,
        ),
      };
    case "check_completed": {
      // The latest run of a task's completion check, shown on its inspector.
      const { exit_code } = event.payload as { exit_code?: unknown };
      return {
        ...snapshot,
        reactions: withReaction(reactionId, {
          check: {
            passed: (event.payload as { outcome?: unknown }).outcome === "passed",
            exit_code: typeof exit_code === "number" ? exit_code : null,
          },
        }),
      };
    }
    case "run_checkpointed":
      // A checkpoint is a fact about the run's history, not its picture; the
      // timeline draws it from the listing it refetches on this event.
      return snapshot;
    case "clock_started": {
      // Where the run's logical time zero stands on the wall clock; what a
      // countdown measures from.
      const origin = (event.payload as { clock_origin?: unknown }).clock_origin;
      return typeof origin === "number" ? { ...snapshot, clock_origin: origin } : snapshot;
    }
    case "sandbox_started": {
      // The team instance's Docker Sandbox is up; the box says it runs there.
      const { instance, sandbox } = event.payload as { instance?: unknown; sandbox?: unknown };
      if (typeof sandbox !== "string") return snapshot;
      return {
        ...snapshot,
        instances: (snapshot.instances ?? []).map((each) =>
          each.id === instance ? { ...each, sandbox } : each,
        ),
      };
    }
    case "run_paused":
      // A pause lands at a tag boundary, where nothing is in flight: whatever
      // was painted as running has finished, and the run waits for a resume.
      return {
        ...snapshot,
        status: "paused",
        reactions: snapshot.reactions.map((reaction) =>
          reaction.status === "running"
            ? { ...reaction, status: "completed", invocation_id: null }
            : reaction,
        ),
      };
    case "run_hard_stopped":
      // An operator's hard stop abandoned whatever was running: it did not
      // complete, so it goes back to idle as a failure's does.
      return {
        ...snapshot,
        status: "hard_stopped",
        reactions: snapshot.reactions.map((reaction) =>
          reaction.status === "running"
            ? { ...reaction, status: "idle", invocation_id: null }
            : reaction,
        ),
      };
    case "run_failed":
      // A reaction interrupted by the failure did not complete, so it goes back
      // to idle rather than claiming a result it never produced.
      return {
        ...snapshot,
        status: "failed",
        reactions: snapshot.reactions.map((reaction) =>
          reaction.status === "running"
            ? { ...reaction, status: "idle", invocation_id: null }
            : reaction,
        ),
      };
    default:
      return snapshot;
  }
}
