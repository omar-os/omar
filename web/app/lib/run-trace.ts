import type { DiagramEvent, DiagramTag } from "./protocol.ts";
import { formatDuration } from "./protocol.ts";

export type TraceRow = { segment: string; elapsed_us: number; failed?: boolean; event: DiagramEvent };
export type TraceSpan = {
  key: string; segment: string; invocation: string; reaction: string; title: string;
  tag: DiagramTag; backend: string; start?: TraceRow; end?: TraceRow;
};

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
  let realized: DiagramTag | null = null;
  for (const { event } of rows) {
    if (event.kind === "queue_changed") queued = (event.payload.queued as Queued[] | undefined) ?? [];
    else if (event.kind === "run_completed" || event.kind === "run_failed") queued = [];
    if (event.tag && (!realized || before(realized, event.tag))) realized = event.tag;
  }
  const pending: (FutureEvent & { period: number })[] = [];
  for (const { tag, events } of queued) for (const { name, period, reactions = [] } of events) {
    let next = tag, projected = false;
    if (realized && !before(realized, next)) {
      // Already realized: only a periodic timer has a firing still to come.
      if (!period) continue;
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
    if (period) pending.push({ ...first, period, projected: true, tag: { timestamp: first.tag.timestamp + period, microstep: 0 } });
  }
  return out;
}

/** Scrolled to the end: show `FUTURE_PAGE` more, but only if the window is full, so there may be more. */
export function extendFutureLimit(limit: number, shown: number): number {
  return shown >= limit ? limit + FUTURE_PAGE : limit;
}
