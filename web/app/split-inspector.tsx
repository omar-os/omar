"use client";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { formatDuration, type RunRecord } from "./lib/protocol";
import { fetchRunTimeline, type RunTimeline } from "./lib/runtime-client";
import {
  elapsedLabel,
  firingKey,
  forecastSteps,
  tagLabel,
  replayPoints,
  type TraceProperty,
  type TraceRow,
  type TraceSpan,
} from "./lib/run-trace";
import { WorkflowIcon } from "./workflow-icon";

type Item = {
  key: string;
  title: string;
  tag: TraceSpan["tag"];
  reaction: string;
  span?: TraceSpan;
  predicted: boolean;
  triggers: string[];
};
function timeLabel(t: number) {
  return t >= 60e9 && t % 60e9 ? Math.floor(t / 60e9) + "m " + formatDuration(t % 60e9) : formatDuration(t);
}
function Data({ label, values }: { label: string; values: unknown }) {
  if (!values || typeof values !== "object") return null;
  return (
    <div className="si-data">
      <span>{label}</span>
      <div>
        {Object.entries(values).map(([name, v]) => (
          <div key={name}>
            <code>{name}</code>
            <b>{JSON.stringify(v)}</b>
          </div>
        ))}
      </div>
    </div>
  );
}

export function SplitInspector({
  base,
  run,
  rows,
  spans,
  onFocus,
  initialNode,
  logs,
  properties,
  guarantees,
  proof,
  detail,
  message,
  error,
}: {
  base: string;
  run: RunRecord;
  rows: TraceRow[];
  spans: TraceSpan[];
  onFocus: (r: string | null, event?: TraceSpan) => void;
  initialNode?: string;
  logs: () => ReactNode;
  properties: TraceProperty[];
  guarantees: Map<string, TraceProperty[]>;
  proof: (p: TraceProperty) => ReactNode;
  detail: (s: TraceSpan) => ReactNode;
  message: string;
  error?: string;
}) {
  const [mode, setMode] = useState<"events" | "compare" | "proofs" | "logs">("events");
  const [plan, setPlan] = useState<RunTimeline | null>();
  const [selected, select] = useState("");
  const [expanded, expand] = useState<Record<string, boolean>>({});
  const [diff, setDiff] = useState(false);
  const [find, setFind] = useState(false);
  const [query, search] = useState("");
  const [node, setNode] = useState(initialNode ?? "");
  const pane = useRef<HTMLDivElement>(null);
  const [forecastOnly, forecast] = useState(false);
  const compare = mode === "compare";
  const complete = run.status === "completed" && !message;
  const resumed = rows[0]?.segment !== rows.at(-1)?.segment;
  const changedProgram = resumed || run.mutation?.status === "applied";
  const canCompare = complete && !changedProgram;

  useEffect(() => {
    if (!compare || !canCompare) return;
    const abort = new AbortController();
    fetchRunTimeline(base, run.run_id, abort.signal)
      .then((p) => {
        if (!abort.signal.aborted) setPlan(p);
      })
      .catch(() => {
        if (!abort.signal.aborted) setPlan(null);
      });
    return () => abort.abort();
  }, [base, run.run_id, compare, canCompare]);
  const items = useMemo<Item[]>(() => {
    if (!compare)
      return spans.map((span) => ({
        key: span.key,
        title: span.title,
        reaction: span.reaction,
        span,
        tag: span.tag,
        predicted: false,
        triggers: [],
      }));
    if (!plan || !canCompare || plan.truncated) return [];
    const byKey = new Map(spans.filter((s) => s.start).map((s) => [firingKey(s.tag, s.reaction), s]));
    const list: Item[] = [];
    const first = replayPoints(rows)[0];
    if (first)
      for (const s of forecastSteps(rows.slice(0, first.offset), plan.steps, plan.steps.length + 1)) {
        if (!s.reaction) continue;
        const span = byKey.get(s.key);
        const meta = plan.reactions?.[s.reaction];
        list.push({
          ...s,
          span,
          title: meta?.title || span?.title || s.reaction,
          predicted: true,
          triggers: meta?.triggers ?? s.triggers,
        });
        byKey.delete(s.key);
      }
    if (!forecastOnly)
      for (const [key, span] of byKey)
        list.push({
          key,
          title: span.title,
          reaction: span.reaction,
          span,
          tag: span.tag,
          predicted: false,
          triggers: [],
        });
    return list.sort((a, b) => a.tag.timestamp - b.tag.timestamp || a.tag.microstep - b.tag.microstep);
  }, [spans, rows, compare, plan, forecastOnly, canCompare]);
  const groupKey = (item: Item) => (compare ? "" : item.span?.segment) + "/" + item.tag.timestamp;
  const groups = new Map<string, Item[]>();
  for (const item of items) {
    const t = groupKey(item);
    if (!groups.has(t)) groups.set(t, []);
    groups.get(t)!.push(item);
  }
  const target = items.find((s) => s.key === selected);
  const viewing = mode === "compare" || mode === "events";
  useEffect(() => {
    onFocus(viewing ? (target?.reaction ?? (node || null)) : null, viewing && !forecastOnly ? target?.span : undefined);
  }, [viewing, node, target?.reaction, target?.span, forecastOnly, onFocus]);
  useEffect(() => () => onFocus(null), [onFocus]);
  function reset() {
    forecast(false);
    setDiff(false);
    setNode("");
    search("");
    setFind(false);
    select("");
    expand({});
    if (pane.current) pane.current.scrollTop = 0;
  }
  function choose(s: Item) {
    select(s.key);
    expand((prev) => ({ ...prev, [groupKey(s)]: true }));
    requestAnimationFrame(() => {
      const el = document.getElementById("si-" + s.key);
      el?.focus({ preventScroll: true });
      el?.parentElement?.scrollIntoView({ block: "nearest" });
    });
  }
  const matched = items.filter((s) => s.span && s.predicted).length;
  const predicted = items.filter((s) => s.predicted).length;
  const isDiff = (s: Item) => !forecastOnly && compare && (!s.span || !s.predicted);
  const differences = items.filter(isDiff);
  const needle = query.trim().toLowerCase();
  // Keep differences clickable when a run has more steps than the strip has room for.
  const meterStride = Math.max(1, Math.ceil(items.length / 48));
  const meter = Array.from({ length: Math.ceil(items.length / meterStride) }, (_, i) => {
    const chunk = items.slice(i * meterStride, (i + 1) * meterStride);
    return chunk.find(isDiff) ?? chunk.find((s) => s.key === selected) ?? chunk[0];
  });
  const visible = [...groups]
    .map(([t, batch], index) => {
      const changed = batch.some(isDiff);
      const filtered = batch.filter(
        (s) =>
          (!node || s.reaction === node) &&
          [s.title, s.reaction, tagLabel(s.tag), timeLabel(batch[0].tag.timestamp)].some((v) =>
            v.toLowerCase().includes(needle),
          ),
      );
      return {
        t,
        batch,
        filtered,
        index,
        changed,
        open: expanded[t] ?? (node !== "" || !!needle || (compare && !forecastOnly ? changed : index === 0)),
      };
    })
    .filter((g) => g.filtered.length && (!diff || g.changed));
  const keys = visible.flatMap((g) => g.filtered);
  const all = visible.every((g) => g.open);
  const proved = properties.filter((p) => p.proved);
  function onKey(e: React.KeyboardEvent, s: Item) {
    const i = keys.indexOf(s);
    if (e.altKey || e.metaKey || e.ctrlKey) return;
    if (e.key === "Escape") select("");
    if (e.key === "ArrowUp" || e.key === "ArrowDown") {
      e.preventDefault();
      const next = keys[i + (e.key === "ArrowDown" ? 1 : -1)];
      if (next) choose(next);
    }
  }
  return (
    <nav className="si" aria-label="Events">
      <div className="si-nav">
        <button
          aria-pressed={mode === "events"}
          onClick={() => {
            reset();
            setMode("events");
          }}
        >
          Events <small>{spans.length}</small>
        </button>
        <button
          aria-pressed={compare}
          onClick={() => {
            reset();
            setMode("compare");
          }}
        >
          <WorkflowIcon name="clock" size={14} /> Compare
        </button>
        {!!properties.length && (
          <button aria-pressed={mode === "proofs"} onClick={() => setMode("proofs")}>
            <WorkflowIcon name="shield" size={15} /> Proofs <small>{proved.length}</small>
          </button>
        )}
        <button aria-pressed={mode === "logs"} onClick={() => setMode("logs")}>
          Logs
        </button>
        {viewing && (
          <button
            className="si-search"
            aria-label="Search events"
            title="Search events"
            aria-pressed={find}
            onClick={() => {
              setFind(!find);
              search("");
            }}
          >
            <WorkflowIcon name="search" size={16} />
          </button>
        )}
      </div>
      {find && viewing && (
        <input
          autoFocus
          className="si-field"
          aria-label="Filter events"
          placeholder="Find a step or logical tag…"
          value={query}
          onChange={(e) => {
            search(e.target.value);
            expand({});
            select("");
          }}
          onKeyDown={(e) => {
            if (e.altKey || e.metaKey || e.ctrlKey) return;
            if (e.key === "Escape") {
              setFind(false);
              search("");
            }
          }}
        />
      )}
      {node && viewing && (
        <button className="si-chip" onClick={reset}>
          {items.find((s) => s.reaction === node)?.title || node} · {keys.length}{" "}
          {keys.length === 1 ? "event" : "events"} <WorkflowIcon name="close" size={14} />
        </button>
      )}
      {run.status === "failed" && (
        <div role="alert" className="trace-run-error trace-failure">
          {error || "Run failed"}
        </div>
      )}
      {message && <p role="status">{message}</p>}
      <div className="si-scroll" ref={pane}>
        {mode === "proofs" ? (
          <>
            <h3>Workflow rules</h3>
            <p>Lean checks rules about the recorded program. Individual outputs can vary.</p>
            {properties.map(proof)}
          </>
        ) : mode === "logs" ? (
          logs()
        ) : compare && !canCompare ? (
          <p role="status">
            {changedProgram
              ? "This run was resumed or edited. Use Trace → Look ahead to inspect its recorded queue."
              : "Compare needs a complete recording. Use Trace → Look ahead for the current queue."}
          </p>
        ) : compare && plan?.truncated ? (
          <p role="status">The projection ends early. Use Trace → Look ahead to inspect the available steps.</p>
        ) : compare && !plan ? (
          <p>{plan === null ? "Projection unavailable. Open Events for the recorded trace." : "Loading projection…"}</p>
        ) : (
          <>
            {compare && (
              <div
                className="si-score"
                title="A match means the same reaction started at the same logical time and microstep."
              >
                {forecastOnly ? (
                  <div>
                    <strong>{predicted} predicted steps</strong>
                    <button
                      onClick={() => {
                        reset();
                      }}
                    >
                      Compare with run <WorkflowIcon name="chevron" size={13} />
                    </button>
                  </div>
                ) : (
                  <>
                    <div>
                      <strong>
                        {matched} of {predicted} matched
                      </strong>
                      <button
                        aria-pressed={diff}
                        disabled={!differences.length}
                        onClick={() => {
                          setDiff(!diff);
                          expand({});
                          select("");
                        }}
                      >
                        {diff
                          ? "Show all"
                          : differences.length + " " + (differences.length === 1 ? "difference" : "differences")}
                        {!!differences.length && <WorkflowIcon name="chevron" size={12} />}
                      </button>
                    </div>
                    <div className="si-meter">
                      {meter.map((s) => (
                        <button
                          type="button"
                          key={s.key}
                          title={tagLabel(s.tag) + " · " + s.title}
                          aria-label={"Inspect " + s.title + " at " + tagLabel(s.tag)}
                          data-diff={isDiff(s)}
                          aria-pressed={selected === s.key}
                          onClick={() => {
                            setDiff(false);
                            search("");
                            choose(s);
                          }}
                        />
                      ))}
                    </div>
                    <div className="si-fine">
                      <small>Same step and logical start tag</small>
                      <button
                        onClick={() => {
                          reset();
                          forecast(true);
                        }}
                      >
                        Forecast only
                      </button>
                    </div>
                  </>
                )}
              </div>
            )}
            <div className="si-listhead">
              <span>
                {visible.length} {visible.length === 1 ? "cycle" : "cycles"}
              </span>
              <button
                disabled={!visible.length}
                onClick={() => {
                  expand(Object.fromEntries(visible.map((g) => [g.t, !all])));
                  select("");
                }}
              >
                {all ? "Collapse all" : "Expand all"}
              </button>
            </div>
            {!keys.length && <p>No events in this selection.</p>}
            {visible.map(({ t, index, batch, filtered, open, changed }) => {
              const hits = batch.filter((s) => s.predicted && s.span).length;
              const missing = batch.filter((s) => s.predicted && !s.span).length;
              const extras = batch.length - hits - missing;
              return (
                <section className="si-group" key={t} data-alert={changed}>
                  <button
                    className="si-head"
                    aria-expanded={open}
                    onClick={() => {
                      expand((prev) => ({ ...prev, [t]: !open }));
                      if (target && groupKey(target) === t) select("");
                    }}
                  >
                    <WorkflowIcon name="chevron" size={15} />
                    <code>{timeLabel(batch[0].tag.timestamp)}</code>
                    <strong>Cycle {index + 1}</strong>
                    <span>
                      {forecastOnly
                        ? batch.length + " predicted"
                        : compare
                          ? changed
                            ? [missing && missing + " skipped", extras && extras + " extra"].filter(Boolean).join(" · ")
                            : hits + " / " + batch.length
                          : filtered.length + (filtered.length === 1 ? " event" : " events")}
                    </span>
                  </button>
                  {open && (
                    <div className="si-batch">
                      {filtered.map((s) => {
                        const event = forecastOnly ? undefined : s.span;
                        const picked = s.key === selected;
                        const skipped = !forecastOnly && !event && s.predicted;
                        const rules = forecastOnly
                          ? []
                          : event
                            ? (guarantees.get(event.key) ?? [])
                            : proved.filter((p) => p.mentions.includes(s.reaction));
                        return (
                          <div key={s.key} className="si-entry" data-selected={picked}>
                            <button
                              type="button"
                              className="si-event"
                              title={s.reaction}
                              aria-label={s.title + " · " + s.reaction + " at " + tagLabel(s.tag)}
                              aria-pressed={picked}
                              data-alert={isDiff(s)}
                              id={"si-" + s.key}
                              aria-expanded={picked}
                              onKeyDown={(e) => onKey(e, s)}
                              onClick={() => (picked ? select("") : choose(s))}
                            >
                              <code>{tagLabel(s.tag)}</code>
                              <span>{s.title}</span>
                              {!!rules.length && (
                                <span title="Proved rule" aria-label="Proved rule" className="si-proof">
                                  <WorkflowIcon name="shield" size={14} />
                                </span>
                              )}
                              <small
                                className={
                                  event?.start?.failed ? "failed" : event && compare && s.predicted ? "ok" : ""
                                }
                              >
                                {event
                                  ? event.start?.failed
                                    ? "Failed"
                                    : compare
                                      ? s.predicted
                                        ? "✓"
                                        : "Extra"
                                      : elapsedLabel(event)
                                  : forecastOnly
                                    ? "Projected"
                                    : skipped
                                      ? "Skipped"
                                      : "No start"}
                              </small>
                            </button>
                            {skipped && !picked && <p className="si-note">No start recorded at {tagLabel(s.tag)}.</p>}
                            {picked && (
                              <div className="si-inline">
                                {event ? (
                                  <>
                                    <Data label="Inputs" values={event.start?.event.payload.inputs} />
                                    <Data label="Outputs" values={event.end?.event.payload.writes} />
                                    {rules.map(proof)}
                                    <details>
                                      <summary>Event details</summary>
                                      {detail(event)}
                                    </details>
                                  </>
                                ) : (
                                  <>
                                    <p>
                                      {forecastOnly ? (
                                        "Trigger · " + (s.triggers.join(", ") || s.reaction)
                                      ) : skipped ? (
                                        <>
                                          No start recorded at {tagLabel(s.tag)}.{" "}
                                          {s.triggers.length > 0 && (
                                            <>
                                              Expected trigger · <code>{s.triggers.join(", ") || s.reaction}</code>
                                            </>
                                          )}
                                        </>
                                      ) : (
                                        "No recorded start at this tag."
                                      )}
                                    </p>
                                    {rules.map(proof)}
                                  </>
                                )}
                              </div>
                            )}
                          </div>
                        );
                      })}
                    </div>
                  )}
                </section>
              );
            })}
          </>
        )}
      </div>
      {viewing && (
        <div className="si-help">
          {target ? (
            <>
              <kbd>↑</kbd>
              <kbd>↓</kbd> Step through events <kbd>Esc</kbd> Clear
            </>
          ) : (
            "Select an event to inspect it on the diagram."
          )}
        </div>
      )}
    </nav>
  );
}
