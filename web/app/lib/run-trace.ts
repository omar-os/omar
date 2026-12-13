import type { TimelineStep } from "./runtime-client.ts";
import type { DiagramEvent, DiagramTag, PropertyVerdict } from "./protocol.ts";
import { formatDuration } from "./protocol.ts";

export type TraceRow = { segment: string; elapsed_us: number; failed?: boolean; event: DiagramEvent };
export type TraceSpan = {
  key: string; segment: string; invocation: string; reaction: string; title: string;
  tag: DiagramTag; backend: string; start?: TraceRow; end?: TraceRow;
};

export type TraceProperty = Pick<PropertyVerdict, "name" | "description" | "proved" | "mentions" | "theorem">;
export type TraceVerification = { segments: string[]; properties: TraceProperty[] };

/** A named reaction takes precedence over ports shared with its neighbors. */
export function guaranteesFor(span: TraceSpan, verification?: TraceVerification) {
  if (!verification?.segments.includes(span.segment)) return [];
  const ports = new Set([
    ...Object.keys(span.start?.event.payload.inputs ?? {}),
    ...Object.keys(span.end?.event.payload.writes ?? {}),
  ]);
  return verification.properties.filter(({ proved, mentions }) => proved && (
    mentions.includes(span.reaction) ||
    (!mentions.some(name => /\.reaction\.\d+$/.test(name)) && mentions.some(name => ports.has(name)))
  ));
}

export function tagLabel(tag: DiagramTag) {
  return `${formatDuration(tag.timestamp)}:${tag.microstep}`;
}

/** Time between the scheduler's dispatch and completion, including a tag barrier. */
export function elapsedLabel(span: TraceSpan): string {
  if (!span.start || !span.end) return "";
  const micros = span.end.elapsed_us - span.start.elapsed_us;
  if (micros < 1000) return `${micros} µs`;
  if (micros < 1_000_000) return `${Number((micros / 1000).toFixed(1))} ms`;
  return `${Number((micros / 1_000_000).toFixed(2))} s`;
}

export function buildSpans(rows: TraceRow[]): TraceSpan[] {
  const spans = new Map<string, TraceSpan>();
  for (const row of rows) {
    const { kind, tag, payload } = row.event;
    if (!tag || (kind !== "reaction_started" && kind !== "reaction_completed")) continue;
    const invocation = String(payload.invocation_id);
    const key = row.segment + "/" + invocation;
    const reaction = String(payload.reaction).replace(/^reaction::/, "");
    const span = spans.get(key) ?? { key, segment: row.segment, invocation, reaction, tag, title: reaction, backend: "Unknown" };
    if (kind === "reaction_started") {
      span.start = row;
      span.title = typeof payload.title === "string" ? payload.title : reaction;
      span.backend = typeof payload.backend === "string" ? payload.backend : "Unknown";
    } else span.end = row;
    spans.set(key, span);
  }
  return [...spans.values()];
}

/** A scheduled event: due at `tag`, not yet realized. `projected` repeats a periodic timer past the queue. */
export type FutureEvent = { key: string; tag: DiagramTag; name: string; reactions: string[]; projected: boolean };
type Queued = { tag: DiagramTag; events: { name: string; period?: number | null; reactions?: string[] }[] };

/** How many scheduled events show before the operator scrolls for more. */
export const FUTURE_PAGE = 10;

const before = (a: DiagramTag, b: DiagramTag) =>
  a.timestamp < b.timestamp || (a.timestamp === b.timestamp && a.microstep < b.microstep);

/**
 * The earliest `limit` events the run has scheduled, from its last reported
 * queue. Anything at or before the latest realized tag has happened and is
 * dropped; a periodic timer is projected forward, so the window refills as
 * tags pass. A run that ended has no future.
 */
export function futureEvents(rows: TraceRow[], limit: number): FutureEvent[] {
  let queued: Queued[] = [];
  const segment = rows.at(-1)?.segment;
  let realized: DiagramTag | null = null;
  for (const { event, segment: id } of rows) {
    if (id !== segment) continue;
    if (event.kind === "queue_changed") queued = (event.payload.queued as Queued[] | undefined) ?? [];
    else if (event.kind === "run_completed" || event.kind === "run_failed" || event.kind === "run_hard_stopped") return [];
    if (event.tag && (!realized || before(realized, event.tag))) realized = event.tag;
  }
  const pending: (FutureEvent & { period: number })[] = [];
  for (const { tag, events } of queued) for (const { name, period, reactions = [] } of events) {
    let next = tag, projected = false;
    if (realized && !before(realized, next)) {
      // Already realized: only a periodic timer has a firing still to come.
      if (!period || period <= 0) continue;
      const steps = Math.floor((realized.timestamp - tag.timestamp) / period) + 1;
      next = { timestamp: tag.timestamp + steps * period, microstep: 0 };
      projected = true;
    }
    pending.push({ key: "", tag: next, name, reactions, projected, period: period ?? 0 });
  }
  const out: FutureEvent[] = [];
  while (out.length < limit && pending.length) {
    pending.sort((a, b) => before(a.tag, b.tag) ? -1 : before(b.tag, a.tag) ? 1 : a.name.localeCompare(b.name));
    const { period, ...first } = pending.shift()!;
    out.push({ ...first, key: `${first.name}@${tagLabel(first.tag)}` });
    if (period > 0 && Number.isSafeInteger(first.tag.timestamp + period)) pending.push({ ...first, period, projected: true, tag: { timestamp: first.tag.timestamp + period, microstep: 0 } });
  }
  return out;
}

/** Each replay starts just before a logical tag, after its queue was announced.
 * A resumed segment can have a different program or run the same tag again. */
export function replayPoints(rows: TraceRow[]) {
  const points: { offset: number; tag: DiagramTag }[] = [];
  const segment = rows.at(-1)?.segment;
  rows.forEach(({ event, segment: id }, offset) => {
    if (id !== segment || !event.tag || !["tag_advanced", "reaction_started"].includes(event.kind)) return;
    const last = points.at(-1);
    if (!last || before(last.tag, event.tag)) points.push({ offset, tag: event.tag });
  });
  return points;
}

export type ForecastStep = {
  key: string; tag: DiagramTag; reaction: string; triggers: string[];
  source: "queue" | "timer" | "workflow";
};

export function firingKey(tag: DiagramTag, reaction: string) {
  return tagLabel(tag) + "/" + reaction.replace(/^reaction::/, "");
}

/** Only the prefix visible at the chosen boundary may inform the forecast.
 * A queued trigger is stronger evidence than the same firing in the static
 * plan. Multiple triggers of a reaction at one tag still fire it once. */
export function forecastSteps(prefix: TraceRow[], plan: TimelineStep[], limit: number): ForecastStep[] {
  const segment = prefix.at(-1)?.segment;
  if (prefix.some(row => row.segment === segment && ["run_completed", "run_failed", "run_hard_stopped"].includes(row.event.kind))) return [];
  const latest = prefix.findLast(r => r.segment === segment && r.event.tag)?.event.tag;
  const steps = new Map<string, ForecastStep>();
  for (const step of plan) {
    if (latest && !before(latest, step)) continue;
    for (const id of step.reactions) {
      const reaction = id.replace(/^reaction::/, "");
      const key = firingKey(step, reaction);
      steps.set(key, { key, tag: step, reaction, triggers: [], source: "workflow" });
    }
  }
  for (const item of futureEvents(prefix, limit)) {
    for (const id of item.reactions.length ? item.reactions : [""]) {
      const reaction = id.replace(/^reaction::/, "");
      const key = firingKey(item.tag, reaction || "delivery:" + item.name);
      const step = steps.get(key) ?? { key, tag: item.tag, reaction, triggers: [] as string[], source: "timer" };
      if (!step.triggers.includes(item.name)) step.triggers.push(item.name);
      if (step.source !== "queue") step.source = item.projected ? "timer" : "queue";
      steps.set(key, step);
    }
  }
  return [...steps.values()].sort((a,b) => a.tag.timestamp - b.tag.timestamp || a.tag.microstep - b.tag.microstep);
}

/** Scrolled to the end: show `FUTURE_PAGE` more, but only if the window is full, so there may be more. */
export function extendFutureLimit(limit: number, shown: number): number {
  return shown >= limit ? limit + FUTURE_PAGE : limit;
}

type FiringGraph = {
  reactions: { id: string; name: string; triggers: string[] }[];
  edges: { id: string; kind: string; source: string; target: string }[];
};

/**
 * Diagram ids a recorded event lights: its reaction, the ports and timers
 * that trigger it, and the trigger edges between them. Empty when the
 * diagram has no such reaction (another run's topology), so nothing is
 * dimmed by a guess.
 */
export function firingComponents(graph: FiringGraph, reaction: string, firing?: TraceSpan): Set<string> {
  // The trace names a reaction as the runtime does; the diagram's id may
  // also carry its instance, so the name is looked up, then the id.
  const name = reaction.replace(/^reaction::/, "");
  const found = graph.reactions.find(r => r.name === name) ?? graph.reactions.find(r => r.id === "reaction::" + name);
  if (!found) return new Set();
  const id = found.id;
  const lit = new Set([id, ...found.triggers]);
  for (const edge of graph.edges)
    if (edge.kind === "trigger" && edge.target === id && lit.has(edge.source)) lit.add(edge.id);
  if (firing) {
    const inputs = Object.keys(firing.start?.event.payload.inputs ?? {});
    const outputs = Object.keys(firing.end?.event.payload.writes ?? {});
    for (const edge of graph.edges) {
      if (edge.kind === "trigger" && edge.target === id && inputs.length && !inputs.includes(edge.source.split("::").at(-1)!)) {
        lit.delete(edge.source);
        lit.delete(edge.id);
      }
      if (edge.source === id && outputs.includes(edge.target.split("::").at(-1)!)) {
        lit.add(edge.id);
        lit.add(edge.target);
      }
    }
  }
  return lit;
}

/** The key `delta` rows from `current` in `keys` (display order), held at the ends. */
export function stepSelection(keys: string[], current: string, delta: number): string {
  const at = keys.indexOf(current);
  if (at < 0) return keys[delta < 0 ? keys.length - 1 : 0] ?? current;
  return keys[Math.min(keys.length - 1, Math.max(0, at + delta))];
}
