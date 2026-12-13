"use client";

import { useEffect, useMemo, useState } from "react";
import type { RunRecord } from "./lib/protocol";
import { fetchRunTimeline, type RunTimeline } from "./lib/runtime-client";
import {
  extendFutureLimit,
  firingKey,
  forecastSteps,
  FUTURE_PAGE,
  replayPoints,
  tagLabel,
  type TraceRow,
  type TraceSpan,
} from "./lib/run-trace";
import { WorkflowIcon } from "./workflow-icon";

export function TraceForecast({
  base,
  run,
  rows,
  spans,
  incomplete,
  onInspect,
}: {
  base: string;
  run: RunRecord;
  rows: TraceRow[];
  spans: TraceSpan[];
  incomplete: boolean;
  onInspect: (key: string) => void;
}) {
  const segment = rows.at(-1)?.segment;
  const resumed = rows[0]?.segment !== segment;
  const changed = run.mutation?.status === "applied";
  const active = ["starting", "running", "pausing", "paused"].includes(run.status);
  const [projection, setProjection] = useState<RunTimeline | null>();
  const [position, setPosition] = useState<number | null>(null);
  const [compare, setCompare] = useState(false);
  const [limit, setLimit] = useState(FUTURE_PAGE);
  const [filter, setFilter] = useState("");

  // The staged timeline starts from admission. A resume or edit can have a
  // different starting queue, so rely on the segment's own evidence there.
  const queueOnly = resumed || changed;
  useEffect(() => {
    if (queueOnly) return;
    const abort = new AbortController();
    fetchRunTimeline(base, run.run_id, abort.signal)
      .then((result) => {
        if (!abort.signal.aborted) setProjection(result);
      })
      .catch(() => {
        if (!abort.signal.aborted) setProjection(null);
      });
    return () => abort.abort();
  }, [base, run.run_id, queueOnly]);

  const points = useMemo(() => replayPoints(rows), [rows]);
  const index = position ?? (active ? -1 : 0);
  const point = points[index];
  const replay = index >= 0;
  const plan = queueOnly ? null : projection;
  const steps = useMemo(() => {
    if (replay && !point) return [];
    if (!replay && (incomplete || (changed && run.status === "paused"))) return [];
    return forecastSteps(point ? rows.slice(0, point.offset) : rows, plan?.steps ?? [], limit + 1);
  }, [rows, point, replay, plan, limit, incomplete, changed, run.status]);

  const titles = new Map<string, string>();
  const observed = new Map<string, TraceSpan>();
  for (const span of spans) {
    if (span.segment !== segment) continue;
    titles.set(span.reaction, span.title);
    if (span.start) observed.set(firingKey(span.tag, span.reaction), span);
  }
  const comparing = replay && compare;
  const query = filter.trim().toLowerCase();
  const predicted = new Set(steps.map((step) => step.key));
  const extras =
    comparing && point
      ? [...observed.values()].filter(
          (span) =>
            (span.tag.timestamp > point.tag.timestamp ||
              (span.tag.timestamp === point.tag.timestamp && span.tag.microstep >= point.tag.microstep)) &&
            !predicted.has(firingKey(span.tag, span.reaction)),
        )
      : [];
  const list = steps
    .slice(0, limit)
    .map((step) => {
      const info = plan?.reactions?.[step.reaction];
      const title = info?.title || titles.get(step.reaction) || step.reaction || step.triggers[0];
      const events =
        plan?.steps.find((s) => s.timestamp === step.tag.timestamp && s.microstep === step.tag.microstep)?.events ?? [];
      const triggers = step.triggers.length
        ? step.triggers
        : (info?.triggers.filter((name) => events.includes(name)) ?? []);
      return { ...step, title, triggers };
    })
    .filter((s) => [s.title, s.reaction, ...s.triggers, tagLabel(s.tag)].some((v) => v.toLowerCase().includes(query)));
  const after = (i: number) => {
    if (!i) return resumed ? "Segment start" : "Run start";
    return "After tag " + tagLabel(points[i - 1].tag);
  };
  const following = active && !replay;
  return (
    <section className="trace-forecast" aria-label="Upcoming steps">
      <h3>{following ? "Upcoming steps" : "Replay the forecast"}</h3>
      <p>
        {following ? "The queue updates as the run advances." : "Reconstructed from the workflow and recorded queue."}{" "}
        The same triggers schedule the same steps at the same logical tags.
      </p>
      <div className="forecast-controls">
        <label>
          From
          <select
            aria-label="Forecast from"
            value={index}
            onChange={(e) => {
              setPosition(Number(e.target.value) < 0 ? null : Number(e.target.value));
              setLimit(FUTURE_PAGE);
              setCompare(false);
            }}
          >
            {active && <option value={-1}>{run.status === "paused" ? "Pause point" : "Live now"}</option>}
            {points.map((p, i) => (
              <option key={p.offset} value={i}>
                {after(i)}
              </option>
            ))}
          </select>
        </label>
        {replay && point && (
          <button type="button" aria-pressed={comparing} onClick={() => setCompare(!compare)}>
            <WorkflowIcon name="columns" size={15} /> {comparing ? "Forecast only" : "Compare with trace"}
          </button>
        )}
      </div>
      <div className="forecast-key">
        <span>
          <b>Queued</b> The scheduler has this trigger.
        </span>
        <span>
          <b>Projected</b> Expected if the required triggers arrive.
        </span>
      </div>
      <p>Branch choices and agent responses can vary. Tags show logical time and microstep.</p>
      {plan === null && (
        <p role="status">
          {queueOnly ? "This run was resumed or edited." : "Workflow projection unavailable."} Showing recorded queue
          information only.
        </p>
      )}
      {plan === undefined && <p role="status">Loading workflow projection…</p>}
      {(steps.length > FUTURE_PAGE || filter) && (
        <label className="trace-search">
          <WorkflowIcon name="search" size={15} />
          <input
            aria-label="Filter forecast"
            placeholder="Filter forecast…"
            value={filter}
            onChange={(e) => setFilter(e.target.value)}
          />
        </label>
      )}
      <ol className="forecast-path">
        {list.map((step) => {
          const actual = observed.get(step.key);
          return (
            <li key={step.key} data-source={step.source}>
              <div className="forecast-node">
                <div className="forecast-meta">
                  <code>Tag {tagLabel(step.tag)}</code>
                  <b>{step.source === "queue" ? "Queued" : "Projected"}</b>
                </div>
                <strong>{step.title}</strong>
                <div className="forecast-cause">
                  {step.source === "timer"
                    ? "Repeating timer"
                    : step.reaction
                      ? step.triggers.length
                        ? "Trigger"
                        : "Reaction"
                      : "Delivery"}{" "}
                  <code>{step.triggers.join(", ") || step.reaction}</code>
                </div>
                {comparing &&
                  step.reaction &&
                  (actual ? (
                    <button type="button" className="forecast-match" onClick={() => onInspect(actual.key)}>
                      Matched at {tagLabel(actual.tag)} <WorkflowIcon name="arrow" size={14} />
                    </button>
                  ) : (
                    <span className="forecast-unseen">No matching start recorded</span>
                  ))}
              </div>
            </li>
          );
        })}
      </ol>
      {!list.length && plan !== undefined && (
        <p role="status">{query ? "No matching steps." : "No upcoming steps available at this point."}</p>
      )}
      {plan?.truncated && <p>The workflow projection is limited to {plan.steps.length} logical tags.</p>}
      {extras.length > 0 && (
        <details className="forecast-extras">
          <summary>
            {extras.length} recorded {extras.length === 1 ? "start" : "starts"} outside this forecast
          </summary>
          {extras.slice(0, limit).map((span) => (
            <button type="button" key={span.key} className="forecast-match" onClick={() => onInspect(span.key)}>
              {tagLabel(span.tag)} · {span.title} <WorkflowIcon name="arrow" size={14} />
            </button>
          ))}
        </details>
      )}
      {Math.max(steps.length, extras.length) > limit && (
        <button
          type="button"
          className="trace-more"
          onClick={() => setLimit(extendFutureLimit(limit, Math.max(steps.length, extras.length)))}
        >
          Show more steps
        </button>
      )}
      {comparing && (
        <p>Matches use the reaction and logical tag. They show when a step started, regardless of its result.</p>
      )}
    </section>
  );
}
