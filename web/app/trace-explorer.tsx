"use client";

import { useEffect, useMemo, useRef, useState } from "react";
import { type DiagramEvent, type PendingInvocation, type RunRecord } from "./lib/protocol";
import { buildSpans, elapsedLabel, guaranteesFor, type TraceProperty, type TraceVerification, stepSelection, tagLabel, type TraceRow, type TraceSpan } from "./lib/run-trace";
import { SplitInspector } from "./split-inspector";
import { TraceForecast } from "./trace-forecast";
import { LeanCode } from "./properties";
import { WorkflowIcon } from "./workflow-icon";
import { useEvidence, InvocationCalls, ReceiptDetails } from "./invocation-evidence";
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

function GuaranteeBadge({ count }: { count: number }) {
  if (!count) return null;
  return <span className="trace-guarantee">
    <WorkflowIcon name="shield" size={13} /> {count} {count === 1 ? "guarantee" : "guarantees"}
  </span>;
}

function PropertyCard({ property }: { property: TraceProperty }) {
  return <section className="trace-property" data-proved={property.proved}>
    <h4>{property.proved ? <><WorkflowIcon name="shield" size={16} /> Proved by Lean</> : "Not proved"}</h4>
    <p>{property.description || property.name}</p>
    {property.theorem && <details>
      <summary>{property.proved ? "View Lean proof" : "View proof attempt"}</summary>
      <LeanCode source={property.theorem} problems={new Set()} />
    </details>}
  </section>;
}

function Details({ span, guarantees, active, onBack, onRespond, url }: { guarantees: TraceProperty[]; onRespond?: () => void; url: string; span: TraceSpan; active: boolean; onBack: () => void }) {
  const [tab, setTab] = useState<DetailTab>("Overview");
  const raw = [span.start?.event, span.end?.event].filter((e): e is DiagramEvent => Boolean(e));
  const duration = elapsedLabel(span);
  const { data, error } = useEvidence(url, active);
  const failure = data?.receipt?.status === "failed" || data?.receipt?.status === "cancelled";
  const status = failure ? (data.receipt?.status === "failed" ? "Failed" : "Cancelled") : span.end ? "Completed" : active ? "In progress" : "No completion recorded";
  return <article className="trace-detail" aria-label="Reaction detail">
    <button type="button" className="trace-back" onClick={onBack}><WorkflowIcon name="arrow" /> Events</button>
    <header><div className="trace-kicker">{span.backend} reaction <span>·</span> {status}</div>
      <h3>{span.title}</h3><code>{span.reaction}</code></header>
    <div className="trace-subtabs" role="group" aria-label="Reaction details">
      {(["Overview", "Attributes", "Raw events"] as const).map(t =>
        <button type="button" key={t} aria-pressed={tab === t} onClick={() => setTab(t)}>{t}</button>)}
    </div>
    {onRespond && <button type="button" className="primary-button trace-respond" onClick={onRespond}>Open response panel</button>}
    {error && <p role="status">{error}</p>}
    {failure && data?.receipt?.error && <p role="alert" className="trace-failure">{data.receipt.error}</p>}
    {tab === "Overview" ? <>
      {guarantees.map(p => <PropertyCard key={p.name} property={p} />)}
      <Values title="Inputs" values={span.start?.event.payload.inputs} />
      {span.end ? <Values title="Outputs" values={span.end.event.payload.writes} /> : <p>{active ? "Waiting for a recorded output." : "No completion event was recorded."}</p>}
      {data && <InvocationCalls data={data}/>}</>
    : tab === "Attributes" ? <><dl className="trace-attrs">
      <div><dt>Invocation ID</dt><dd><code>{span.invocation}</code> <Copy value={span.invocation} label="invocation ID" /></dd></div>
      <div><dt>Logical tag</dt><dd>{tagLabel(span.tag)}</dd></div>
      <div><dt>Backend</dt><dd>{span.backend}</dd></div>
      <div><dt>Status</dt><dd>{status}</dd></div>
      {duration && <div><dt title="Elapsed monotonic time between the scheduler's dispatch and completion events. Includes waiting at the tag barrier.">Dispatch to completion</dt><dd>{duration}</dd></div>}
      {span.start?.event.payload.contract ? <div><dt>Output contract</dt><dd>{String(span.start.event.payload.contract)}</dd></div> : null}
    </dl><ReceiptDetails receipt={data?.receipt ?? null}/></> : <div className="trace-raw">{raw.map(e => <section key={e.sequence}><header><strong>{e.kind}</strong><Copy value={JSON.stringify(e, null, 2)} label={e.kind} /></header><pre>{JSON.stringify(e, null, 2)}</pre></section>)}</div>}
  </article>;
}

type ResponsePanel = { pending: PendingInvocation[]; onOpen: (agent: string) => void };
/** Told the reaction of the event the operator picked, or null when none is. */
type OnFocus = (reaction: string | null, event?:TraceSpan) => void;
/** Where arrow keys belong to what has focus, not to the event list. */
const typing = (target: EventTarget | null) =>
  target instanceof HTMLElement && (target.isContentEditable || ["INPUT", "TEXTAREA", "SELECT"].includes(target.tagName));
function RunTrace({ base, run, panel, onFocus, nodePick }: { nodePick?: { id: string; revision: number } | null; base: string; run: RunRecord; panel?: ResponsePanel; onFocus?: OnFocus }) {
  const [rows, setRows] = useState<TraceRow[]>([]);
  const [message, setMessage] = useState("Loading trace…");
  const [filter, setFilter] = useState("");
  const [selected, setSelected] = useState("");
  const [compactDetail, setCompactDetail] = useState(false);
  const [display, setDisplay] = useState<"events" | "logs" | "forecast" | "verification">("events");
  const [verification, setVerification] = useState<TraceVerification>();
  const [eventFilter, setEventFilter] = useState("");
  const [collapsed, setCollapsed] = useState<Set<string>>(new Set());
  const live = ["starting", "running", "pausing", "stopping"].includes(run.status);
  const listRef = useRef<HTMLElement | null>(null);
  useEffect(() => {
    const abort = new AbortController();
    let cursor = 0;
    let timer: ReturnType<typeof setTimeout>;
    async function read() {
      let retry = live;
      try {
        const response = await fetch(`${base}/v1/runs/${encodeURIComponent(run.run_id)}/trace/${cursor}`, { signal: abort.signal });
        if (!response.ok) throw new Error(response.status === 404 ? "No trace recorded for this run." : "Could not load the trace.");
        const page: { cursor: number; rows: TraceRow[]; verification?: TraceVerification; truncated: boolean; more: boolean } = await response.json();
        if (abort.signal.aborted) return;
        const first = cursor === 0;
        cursor = page.cursor;
        const checks = page.verification;
        if (first) setVerification(checks);
        else if (checks) setVerification(previous => ({
          ...checks, segments: [...previous?.segments ?? [], ...checks.segments],
        }));
        if (first || page.rows.length) setRows(previous => first ? page.rows : [...previous, ...page.rows]);
        setMessage(page.more ? "Loading trace…" : page.truncated ? "Recording reached its size limit. Earlier events are available." : "");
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
  const guarantees = useMemo(() => new Map(spans.map(span => [span.key, guaranteesFor(span, verification)])), [spans, verification]);
  const properties = verification?.properties ?? [];
  const proved = properties.filter(p => p.proved).length;
  const mode = display === "verification" && !properties.length ? "events" : display;
  const evidenceUrl = `${base}/v1/runs/${encodeURIComponent(run.run_id)}/trace/invocations`;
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
  const current = visible.find(s => s.key === selected) ?? visible.find(s => s.start?.failed) ?? visible.at(-1);
  // Rows in the order they are drawn; a collapsed tag's are not drawn.
  const shownKeys = [...groups].filter(([key]) => !collapsed.has(key)).flatMap(([, group]) => group.map(span => span.key));
  const keysRef = useRef(shownKeys);
  useEffect(() => { keysRef.current = shownKeys; });
  useEffect(() => {
    if (!selected || mode !== "events") return;
    const onKey = (event: KeyboardEvent) => {
      if (event.altKey || event.ctrlKey || event.metaKey || typing(event.target)) return;
      if (event.key === "Escape") { setSelected(""); return; }
      if (event.key !== "ArrowUp" && event.key !== "ArrowDown") return;
      event.preventDefault();
      const next = stepSelection(keysRef.current, selected, event.key === "ArrowUp" ? -1 : 1);
      setSelected(next);
      const row = [...listRef.current?.querySelectorAll<HTMLElement>("[data-span]") ?? []].find(el => el.dataset.span === next);
      row?.focus({ preventScroll: true });
      row?.scrollIntoView({ block: "nearest" });
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [selected, mode]);
  const waiting = panel?.pending.find(item => String(item.task_id) === current?.invocation);
  const failureEvent = rows.findLast(({ event }) => event.kind === "run_failed");
  const errorMessage = run.error || failureEvent?.event.payload.message;
  const logs = () => <div className="trace-event-log">
      <label className="trace-search"><WorkflowIcon name="search" size={15}/><input aria-label="Filter logs" placeholder="Filter logs…" value={eventFilter} onChange={e => setEventFilter(e.target.value)}/></label>
      {visibleEvents.map(row =>
        <details key={row.segment + "/" + row.event.sequence}><summary><code>#{row.event.sequence}</code><strong>{row.event.kind}</strong><span>{row.event.tag ? tagLabel(row.event.tag) : "Run"}</span></summary>
          <Copy label={"event " + row.event.sequence} value={JSON.stringify(row.event,null,2)}/><pre>{JSON.stringify(row.event,null,2)}</pre></details>)}
      {!visibleEvents.length && <p>{eventFilter ? "No matching log entries." : "No log entries."}</p>}
    </div>;
  if (onFocus) return <SplitInspector key={nodePick?.revision} initialNode={nodePick?.id} logs={logs}
    {...{ base, run, rows, spans, onFocus, properties, message, guarantees }}
    error={typeof errorMessage === "string" ? errorMessage : undefined}
    proof={p => <PropertyCard key={p.name} property={p} />}
    detail={span => {
      const pending = panel?.pending.find(item => String(item.task_id) === span.invocation);
      return <Details span={span} active={live} guarantees={[]} onBack={() => {}}
        onRespond={pending && live ? () => panel?.onOpen(pending.agent) : undefined}
        url={evidenceUrl + "/" + encodeURIComponent(span.segment) + "/" + encodeURIComponent(span.invocation)} />;
    }} />;
  return <>
    <div className="trace-tools"><div className="trace-subtabs" role="group" aria-label="Trace display">
      <button type="button" aria-pressed={mode === "events"} onClick={() => setDisplay("events")}>Events</button>
      <button type="button" aria-pressed={mode === "logs"} onClick={() => setDisplay("logs")}>Logs</button>
      <button type="button" aria-pressed={mode === "forecast"} onClick={() => setDisplay("forecast")}>
        <WorkflowIcon name="clock" size={15} /> Look ahead
      </button>
      {properties.length > 0 && <button type="button" aria-pressed={mode === "verification"} onClick={() => setDisplay("verification")}>
        <WorkflowIcon name="shield" size={15} /> Verification {proved}/{properties.length}
      </button>}
    </div><div className="trace-stats"><span>{spans.length} {spans.length === 1 ? "event" : "events"}</span><span>{rows.length} log entries</span><span className={run.status === "completed" ? "is-complete" : undefined}>{run.status}</span></div></div>
    {message && <p className="trace-message" role="status">{message}</p>}
    {run.status === "failed" && <div className="trace-run-error trace-failure" role="alert"><strong>Run failed</strong>
      {typeof errorMessage === "string" && <p>{errorMessage}</p>}</div>}
    {mode === "forecast" ? <TraceForecast base={base} key={rows.at(-1)?.segment} run={run} rows={rows} spans={spans}
      incomplete={Boolean(message)} onInspect={key => { setFilter(""); setCollapsed(new Set()); setSelected(key); setCompactDetail(true); setDisplay("events"); }} />
    : mode === "verification" ? <section className="trace-verification" aria-label="Formal verification">
      <h3>{proved} of {properties.length} {properties.length === 1 ? "property" : "properties"} proved</h3>
      <p>Lean checks rules about the workflow’s structure and data flow. These proofs apply to the checked version only. The accuracy of individual answers is outside their scope.</p>
      {properties.map(p => <PropertyCard key={p.name} property={p} />)}
    </section> : mode === "logs" ? logs() : <div className={'trace-split' + (compactDetail && current ? ' detail-open' : '')}>
      <nav ref={listRef} className="trace-list" aria-label="Events">
        <label className="trace-search"><WorkflowIcon name="search" size={15} /><input aria-label="Filter events" placeholder="Filter events…" value={filter} onChange={e => setFilter(e.target.value)} /></label>
        {[...groups].map(([key, group]) => <section key={key}>
          <button type="button" className="trace-tag" aria-expanded={!collapsed.has(key)} onClick={() => setCollapsed(old => {
            const next = new Set(old); if (next.has(key)) next.delete(key); else next.add(key); return next;
          })}><WorkflowIcon name="chevron" size={12} /><span>Logical tag</span><b>{tagLabel(group[0].tag)}</b><small>{group.length}</small></button>
          {!collapsed.has(key) && <div className="trace-branches">{group.map(span => <button key={span.key} data-span={span.key} type="button" className="trace-row" aria-pressed={current?.key === span.key} onClick={() => { setSelected(span.key); setCompactDetail(true); }}>
            <span className="trace-symbol"><WorkflowIcon name={span.backend.toLowerCase() === "code" ? "command" : "workflow"} size={16}/></span><span><strong>{span.title}</strong><code>{span.reaction}</code>
              <GuaranteeBadge count={guarantees.get(span.key)?.length ?? 0} />
              {span.start?.failed && <small className="trace-failure">Failed</small>}</span>{span.start && span.end && <time title="Dispatch to completion">{elapsedLabel(span)}</time>}
          </button>)}</div>}
        </section>)}
        {!visible.length && <p>{query ? "No matching events." : live ? "Waiting for the first event." : "No recorded events."}</p>}
      </nav>
      <div className="trace-content">{current ? <Details key={current.key} guarantees={guarantees.get(current.key) ?? []} onRespond={waiting && live ? () => panel?.onOpen(waiting.agent) : undefined} url={`${evidenceUrl}/${encodeURIComponent(current.segment)}/${encodeURIComponent(current.invocation)}`} span={current} active={live} onBack={() => setCompactDetail(false)} /> :
        <div className="trace-empty"><WorkflowIcon name="layers" size={24}/><p>{query ? "Clear the filter to see recorded events." : "Select a recorded event to inspect its data."}</p></div>}</div>
    </div>}
  </>;
}

export function TraceExplorer({ base, team, current, panel, onFocus, nodePick }: { nodePick?: { id: string; revision: number } | null; panel: ResponsePanel; base: string; team?: string; current: RunRecord | null; onFocus?: OnFocus }) {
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
    let timer: ReturnType<typeof setTimeout>;
    async function refresh() {
      try {
        const response = await fetch(base + "/v1/traces", { signal: abort.signal });
        if (!response.ok) throw Error();
        const data: { runs: RunRecord[] } = await response.json();
        if (abort.signal.aborted) return;
        const visible = data.runs.filter(r => !team || r.team === team).sort((a,b) => b.started_at - a.started_at);
        setRuns(visible);
        setError("");
        if (visible.some(r => ["running","starting","pausing","stopping"].includes(r.status))) timer = setTimeout(refresh, 1500);
      } catch {
        if (!abort.signal.aborted) setError("Could not load recorded runs.");
      }
    }
    void refresh();
    return () => { abort.abort(); clearTimeout(timer); };
  }, [base, team, current?.run_id, current?.status]);
  const options = current && (!team || current.team === team) ? [current,...runs.filter(r => r.run_id !== current.run_id)] : runs;
  const run = options.find(r => r.run_id === picked) ?? options[0];
  return <div className="trace-explorer">
    <div className="trace-toolbar"><div>{onFocus ? <h3><WorkflowIcon name="layers" size={17}/> Run trace</h3> : <><span className="trace-kicker">Execution</span><h3>Run trace</h3></>}</div>
      {run && <div className="trace-run"><span className="trace-run-picker">
        <select aria-label="Recorded run" value={run.run_id} onChange={e => selectRun(e.target.value)}>
          {options.map(r => <option key={r.run_id} value={r.run_id}>{r.run_id.slice(0,8)} · {r.status}</option>)}
        </select><WorkflowIcon name="chevron" size={14}/>
      </span><Copy key={run.run_id} value={run.run_id} label="run ID" /></div>}
    </div>
    {error && <p role="status">{error}</p>}
    {run ? <RunTrace nodePick={nodePick} key={run.run_id} base={base} run={run} panel={run.run_id === current?.run_id ? panel : undefined} onFocus={onFocus}/> : <p className="trace-message">Run this workflow to record a trace.</p>}
  </div>;
}
