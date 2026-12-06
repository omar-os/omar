"use client";

import { useEffect, useMemo, useState } from "react";
import { type DiagramEvent, type RunRecord } from "./lib/protocol";
import { buildSpans, elapsedLabel, tagLabel, type TraceRow, type TraceSpan } from "./lib/run-trace";
import { WorkflowIcon } from "./workflow-icon";
import "./trace-explorer.css";

type DetailTab = "Overview" | "Attributes" | "Raw events";

function Copy({ value, label }: { value: string; label: string }) {
  const [feedback, setFeedback] = useState("");
  return <button type="button" className="trace-copy" aria-label={`Copy ${label}`} onClick={async () => {
    try { await navigator.clipboard.writeText(value); setFeedback("Copied"); }
    catch { setFeedback("Copy unavailable"); }
  }}>{feedback || "Copy"}</button>;
}

function Values({ title, values }: { title: string; values: unknown }) {
  const entries = values && typeof values === "object" ? Object.entries(values) : [];
  return <section className="trace-values">
    <h4>{title}<span>{entries.length}</span></h4>
    {entries.length ? <dl>{entries.map(([port, value]) => <div key={port}>
      <dt>{port}</dt><dd><code>{JSON.stringify(value, null, 2)}</code></dd>
    </div>)}</dl> : <p>No {title.toLowerCase()} recorded.</p>}
  </section>;
}

function Details({ span, active, onBack }: { span: TraceSpan; active: boolean; onBack: () => void }) {
  const [tab, setTab] = useState<DetailTab>("Overview");
  const raw = [span.start?.event, span.end?.event].filter((e): e is DiagramEvent => Boolean(e));
  const duration = elapsedLabel(span);
  const status = span.end ? "Completed" : active ? "In progress" : "No completion recorded";
  return <article className="trace-detail" aria-label="Reaction detail">
    <button type="button" className="trace-back" onClick={onBack}><WorkflowIcon name="back" /> Reactions</button>
    <header><div className="trace-kicker">{span.backend} reaction <span>·</span> {status}</div>
      <h3>{span.title}</h3><code>{span.reaction}</code></header>
    <div className="trace-subtabs" role="group" aria-label="Reaction details">
      {(["Overview", "Attributes", "Raw events"] as const).map(t =>
        <button type="button" key={t} aria-pressed={tab === t} onClick={() => setTab(t)}>{t}</button>)}
    </div>
    {tab === "Overview" ? <><Values title="Inputs" values={span.start?.event.payload.inputs} />
      {span.end ? <Values title="Outputs" values={span.end.event.payload.writes} /> : <p>{active ? "Waiting for a recorded output." : "No completion event was recorded."}</p>}</>
    : tab === "Attributes" ? <dl className="trace-attrs">
      <div><dt>Invocation ID</dt><dd><code>{span.invocation}</code> <Copy value={span.invocation} label="invocation ID" /></dd></div>
      <div><dt>Logical tag</dt><dd>{tagLabel(span.tag)}</dd></div>
      <div><dt>Backend</dt><dd>{span.backend}</dd></div>
      <div><dt>Status</dt><dd>{status}</dd></div>
      {duration && <div><dt title="Elapsed monotonic time between the scheduler's dispatch and completion events. Includes waiting at the tag barrier.">Dispatch to completion</dt><dd>{duration}</dd></div>}
      {span.start?.event.payload.contract ? <div><dt>Output contract</dt><dd>{String(span.start.event.payload.contract)}</dd></div> : null}
    </dl> : <div className="trace-raw">{raw.map(e => <section key={e.sequence}><header><strong>{e.kind}</strong><Copy value={JSON.stringify(e, null, 2)} label={e.kind} /></header><pre>{JSON.stringify(e, null, 2)}</pre></section>)}</div>}
  </article>;
}

function RunTrace({ base, run }: { base: string; run: RunRecord }) {
  const [rows, setRows] = useState<TraceRow[]>([]);
  const [message, setMessage] = useState("Loading trace…");
  const [filter, setFilter] = useState("");
  const [selected, setSelected] = useState("");
  const [compactDetail, setCompactDetail] = useState(false);
  const [eventLog, setEventLog] = useState(false);
  const [eventFilter, setEventFilter] = useState("");
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  const live = ["starting", "running", "pausing", "stopping"].includes(run.status);
  useEffect(() => {
    const abort = new AbortController();
    let cursor = 0;
    let timer: ReturnType<typeof setTimeout>;
    async function read() {
      let retry = live;
      try {
        const response = await fetch(`${base}/v1/runs/${encodeURIComponent(run.run_id)}/trace/${cursor}`, { signal: abort.signal });
        if (!response.ok) throw new Error(response.status === 404 ? "No trace recorded for this run." : "Could not load the trace.");
        const page = await response.json();
        if (abort.signal.aborted) return;
        const first = cursor === 0;
        cursor = page.cursor;
        if (first || page.rows.length) setRows(previous => first ? page.rows : [...previous, ...page.rows]);
        setMessage(page.truncated ? "Recording reached its size limit. Earlier events are available." : "");
        if (page.more) { timer = setTimeout(read, 0); return; }
        if (page.truncated) retry = false;
      } catch (cause) {
        if (abort.signal.aborted) return;
        setMessage(cause instanceof Error ? cause.message : "Could not load the trace.");
      }
      if (retry) timer = setTimeout(read, 1200);
    }
    void read();
    return () => { abort.abort(); clearTimeout(timer); };
  }, [base, run.run_id, live]);
  const spans = useMemo(() => buildSpans(rows), [rows]);
  const query = filter.trim().toLowerCase();
  const visible = spans.filter(span => [span.title, span.reaction, span.backend, span.invocation, tagLabel(span.tag)].some(v => v.toLowerCase().includes(query)));
  const groups = new Map<string, TraceSpan[]>();
  for (const span of visible) {
    const key = span.segment + "/" + tagLabel(span.tag);
    const group = groups.get(key) ?? [];
    group.push(span);
    groups.set(key, group);
  }
  const visibleEvents = rows.filter(({ event }) =>
    [event.kind, event.sequence, event.payload.reaction ?? ""].join(" ").toLowerCase().includes(eventFilter.trim().toLowerCase()));
  const current = visible.find(s => s.key === selected) ?? visible.at(-1);
  return <>
    <div className="trace-tools"><div className="trace-subtabs" role="group" aria-label="Trace display">
      <button type="button" aria-pressed={!eventLog} onClick={() => setEventLog(false)}>Reactions</button>
      <button type="button" aria-pressed={eventLog} onClick={() => setEventLog(true)}>Event log</button>
    </div><div className="trace-stats"><span>{spans.length} reactions</span><span>{rows.length} recorded events</span><span className={run.status === "completed" ? "is-complete" : undefined}>{run.status}</span></div></div>
    {message && <p className="trace-message" role="status">{message}</p>}
    {run.error && <p className="trace-message" role="alert">{run.error}</p>}
    {eventLog ? <div className="trace-event-log">
      <label className="trace-search"><WorkflowIcon name="search" size={15}/><input aria-label="Filter events" placeholder="Filter events…" value={eventFilter} onChange={e => setEventFilter(e.target.value)}/></label>
      {visibleEvents.map(row =>
        <details key={row.segment + "/" + row.event.sequence}><summary><code>#{row.event.sequence}</code><strong>{row.event.kind}</strong><span>{row.event.tag ? tagLabel(row.event.tag) : "Run"}</span></summary>
          <Copy label={"event " + row.event.sequence} value={JSON.stringify(row.event,null,2)}/><pre>{JSON.stringify(row.event,null,2)}</pre></details>)}
      {!visibleEvents.length && <p>{eventFilter ? "No matching events." : "No recorded events."}</p>}
    </div> : <div className={'trace-split' + (compactDetail && current ? ' detail-open' : '')}>
      <nav className="trace-list" aria-label="Recorded reactions">
        <label className="trace-search"><WorkflowIcon name="search" size={15} /><input aria-label="Filter reactions" placeholder="Filter reactions…" value={filter} onChange={e => setFilter(e.target.value)} /></label>
        {[...groups].map(([key, group]) => <section key={key}>
          <button type="button" className="trace-tag" aria-expanded={!collapsed.has(key)} onClick={() => setCollapsed(old => {
            const next = new Set(old); if (next.has(key)) next.delete(key); else next.add(key); return next;
          })}><WorkflowIcon name="chevron" size={12} /><span>Logical tag</span><b>{tagLabel(group[0].tag)}</b><small>{group.length}</small></button>
          {!collapsed.has(key) && <div className="trace-branches">{group.map(span => <button key={span.key} type="button" className="trace-row" aria-pressed={current?.key === span.key} onClick={() => { setSelected(span.key); setCompactDetail(true); }}>
            <span className="trace-symbol"><WorkflowIcon name={span.backend.toLowerCase() === "code" ? "command" : "workflow"} size={16}/></span><span><strong>{span.title}</strong><code>{span.reaction}</code></span><time title="Dispatch to completion">{elapsedLabel(span)}</time>
          </button>)}</div>}
        </section>)}
        {!visible.length && <p>{query ? "No matching reactions." : live ? "Waiting for the first reaction." : "No recorded reactions."}</p>}
      </nav>
      <div className="trace-content">{current ? <Details key={current.key} span={current} active={live} onBack={() => setCompactDetail(false)} /> :
        <div className="trace-empty"><WorkflowIcon name="layers" size={24}/><p>{query ? "Clear the filter to see recorded reactions." : "Select a recorded reaction to inspect its data."}</p></div>}</div>
    </div>}
  </>;
}

export function TraceExplorer({ base, team, current }: { base: string; team: string; current: RunRecord | null }) {
  const [runs, setRuns] = useState<RunRecord[]>([]);
  const [picked, setPicked] = useState(() => typeof window === "undefined" ? "" : new URLSearchParams(window.location.search).get("run") ?? "");
  function selectRun(id: string) {
    setPicked(id);
    const url = new URL(window.location.href);
    url.searchParams.set("run", id);
    window.history.replaceState(window.history.state, "", url);
  }
  const [error, setError] = useState("");
  useEffect(() => {
    if (!base) return;
    const abort = new AbortController();
    fetch(base + "/v1/traces", { signal: abort.signal }).then(r => { if (!r.ok) throw Error(); return r.json(); })
      .then(data => { if (!abort.signal.aborted) { setError(""); setRuns(data.runs.filter((r: RunRecord) => r.team === team).sort((a: RunRecord,b: RunRecord) => b.started_at - a.started_at)); } })
      .catch(() => { if (!abort.signal.aborted) setError("Could not load recorded runs."); });
    return () => abort.abort();
  }, [base, team, current?.run_id, current?.status]);
  const options = current && current.team === team ? [current,...runs.filter(r => r.run_id !== current.run_id)] : runs;
  const run = options.find(r => r.run_id === picked) ?? options[0];
  return <div className="trace-explorer">
    <div className="trace-toolbar"><div><span className="trace-kicker">Execution</span><h3>Run trace</h3></div>
      {run && <div className="trace-run"><select aria-label="Recorded run" value={run.run_id} onChange={e => selectRun(e.target.value)}>{options.map(r => <option key={r.run_id} value={r.run_id}>{r.run_id.slice(0,8)} · {r.status}</option>)}</select><Copy key={run.run_id} value={run.run_id} label="run ID" /></div>}
    </div>
    {error && <p role="status">{error}</p>}
    {run ? <RunTrace key={run.run_id} base={base} run={run}/> : <p className="trace-message">Run this workflow to record a trace.</p>}
  </div>;
}
