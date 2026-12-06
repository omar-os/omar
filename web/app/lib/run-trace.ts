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
