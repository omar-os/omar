"use client";

import { type FormEvent, type ReactNode, useEffect, useId, useMemo, useRef, useState } from "react";
import { formatDuration, parseInputValue, type DiagramSnapshot, type PendingInvocation } from "./lib/protocol";
import { exclusiveOutputs, fieldLabel, prettyValue, responseGuide } from "./lib/response-guide";

type Answer = (invocation: PendingInvocation, values: Record<string, unknown>) => Promise<void>;
export function PortPanel({ agent, snapshot, pending, remaining, nextId, refreshNotice, next, sending, onAnswer, onOpen, onClose }: {
  agent: string; snapshot: DiagramSnapshot; pending: PendingInvocation[];
  remaining: number; nextId?: number; refreshNotice: ReactNode;
  /** Another step still waiting, offered once this one is answered. */
  next?: PendingInvocation; sending: boolean;
  onAnswer: Answer; onOpen: (agent: string) => void; onClose: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const titleId = useId();
  useEffect(() => {
    const previous = document.activeElement as HTMLElement | null;
    const element = dialog.current;
    element?.showModal();
    return () => { element?.close(); if (previous?.isConnected) previous.focus(); };
  }, []);
  const wiring = useMemo(() => {
    const id = snapshot.agents.find(a => a.name === agent)?.id;
    const mine = snapshot.reactions.filter(r => r.agent === id);
    const ports = (ids: string[]) => snapshot.ports.filter(p => ids.includes(p.id));
    return { reads: ports(mine.flatMap(r => r.triggers)), writes: ports(mine.flatMap(r => r.effects)) };
  }, [agent, snapshot]);
  const first = pending[0] ? responseGuide(pending[0]) : null;
  // Focus once on advancement, never on a background refresh or rejected answer.
  const advanced = nextId !== undefined && pending[0]?.task_id === nextId;
  const focused = useRef<number | null>(null);
  useEffect(() => {
    if (!advanced || sending || focused.current === nextId) return;
    focused.current = nextId;
    dialog.current?.querySelector<HTMLElement>(".port-waiting :is(textarea, input):enabled")?.focus();
  }, [advanced, nextId, sending]);
  return (
    <dialog ref={dialog} className="port-panel" aria-labelledby={titleId} onCancel={onClose}>
      <header className="port-panel-head">
        <div>
          <span className="response-progress" role="status">
            {advanced && <span><span aria-hidden="true">✓</span> Response received</span>}
            <span>{first ? `${remaining} ${remaining === 1 ? "response" : "responses"} remaining` : "Step details"}</span>
          </span>
          <h2 id={titleId}>{first?.title || (refreshNotice ? "Workflow responses" : "No response needed")}</h2>
        </div>
        <button type="button" className="port-panel-close" onClick={onClose} autoFocus>Close</button>
      </header>
      <div className="port-panel-body">
        {refreshNotice}
        {pending.map(invocation => <Waiting key={invocation.task_id} invocation={invocation} sending={sending} refreshing={!!refreshNotice} onAnswer={onAnswer} />)}
        {!refreshNotice && !pending.length ? <p className="port-panel-idle">This step is not waiting for a response. You can close this panel.</p> : null}
        {!refreshNotice && !pending.length && next ? <button type="button" className="primary-button port-panel-next" onClick={() => onOpen(next.agent)}>Next response: {responseGuide(next).title} · {next.agent}</button> : null}
        <details className="port-details"><summary>Technical details</summary>
          <p>Step: <code>{agent}</code></p>
          <PortList label="Input values" ports={wiring.reads} /><PortList label="Output values" ports={wiring.writes} />
        </details>
      </div>
    </dialog>
  );
}
function PortList({ label, ports }: { label: string; ports: DiagramSnapshot["ports"] }) {
  if (!ports.length) return null;
  return <div className="port-list"><h3>{label}</h3>{ports.map(port => <div key={port.id} className="port-row">
    <span className="port-row-name">{port.name}</span><span className="port-row-type">{port.type}</span>
    <pre className="port-row-value">{port.value === null ? "—" : prettyValue(port.value)}</pre>
    <span className="port-row-tag">{port.last_tag ? `${formatDuration(port.last_tag.timestamp)}:${port.last_tag.microstep}` : ""}</span>
  </div>)}</div>;
}
function Waiting({ invocation, sending, refreshing, onAnswer }: { invocation: PendingInvocation; sending: boolean; refreshing: boolean; onAnswer: Answer }) {
  const copy = responseGuide(invocation);
  const alternatives = exclusiveOutputs(invocation);
  const [selected, setSelected] = useState(alternatives?.[0] || "");
  const [draft, setDraft] = useState<Record<string, string>>({});
  const [signals, setSignals] = useState<Record<string, boolean>>({});
  const [error, setError] = useState("");
  const [submitted, setSubmitted] = useState(false);
  const effects = Object.entries(invocation.allowed_effects).filter(([port]) => !alternatives || port === selected);
  const bad: string[] = [];
  const values: Record<string, unknown> = {};
  for (const [port, type] of effects) {
    if (type === "signal") { if (signals[port]) values[port] = null; continue; }
    const text = draft[port] ?? "";
    if (!text.trim()) continue;
    const parsed = parseInputValue(type, text);
    if (parsed === undefined) bad.push(port); else values[port] = parsed;
  }
  const valid = !bad.length && (!alternatives || Object.keys(values).length === 1);
  const button = alternatives ? `Submit ${fieldLabel(selected).toLowerCase()} & continue` : "Submit response & continue";
  async function submit(event: FormEvent) {
    event.preventDefault(); if (!valid || sending || refreshing || submitted) return;
    setError("");
    try { await onAnswer(invocation, values); setSubmitted(true); setDraft({}); }
    catch (cause) {
      const message = cause instanceof Error ? cause.message : "Submission failed. Your response has been kept.";
      setError(message.includes("effect contract") && message.includes("not satisfied") ? "This step still needs a required output. Complete the remaining fields and try again. Your response has been kept." : message);
    }
  }
  return <form className="port-waiting" onSubmit={submit}>
    <p className="port-response-summary">{copy.summary}</p>
    <ol className="port-instructions">{copy.instructions.map((line, i) => <li key={i}>{line}</li>)}</ol>
    <details className="port-details"><summary>Full instructions</summary><p className="port-waiting-prompt">{invocation.prompt}</p></details>
    {alternatives ? <fieldset className="port-outcomes"><legend>What are you submitting?</legend>{alternatives.map(port => <label key={port}>
      <input type="radio" name={`outcome-${invocation.task_id}`} value={port} checked={selected === port} disabled={sending} onChange={() => { setSelected(port); setError(""); }} />
      {fieldLabel(port)}
    </label>)}</fieldset> : null}
    {effects.map(([port, type]) => <label className={`port-field${bad.includes(port) ? " invalid" : ""}`} key={port}>
      <span className="port-field-name">{fieldLabel(port)}</span>
      <span className="port-field-help">{type === "signal" ? "Check to send this signal." : `Enter the requested ${type === "string" ? "text" : type} value.`}</span>
      {type === "signal" ? <input type="checkbox" checked={!!signals[port]} onChange={e => setSignals(v => ({ ...v, [port]: e.target.checked }))} disabled={sending} /> :
        <textarea rows={4} value={draft[port] ?? ""} disabled={sending || submitted} onChange={e => { setDraft(v => ({ ...v, [port]: e.target.value })); setError(""); }} aria-invalid={bad.includes(port) || undefined} placeholder="Paste your response here…" />}
      {bad.includes(port) ? <span className="port-field-problem" role="alert">{`Enter a valid ${type} value.`}</span> : null}
    </label>)}
    <div className="port-response-footer"><p>{copy.next}</p>
      {error ? <p role="alert" className="port-field-problem">{error}</p> : null}
      {submitted ? <p role="status">Response accepted.</p> : null}
      <button className="primary-button" type="submit" disabled={sending || refreshing || submitted || !valid}>{sending ? "Submitting…" : button}</button>
    </div>
    <details className="port-details"><summary>Connection rules</summary><p className="port-waiting-contract">{invocation.contract}</p></details>
  </form>;
}
