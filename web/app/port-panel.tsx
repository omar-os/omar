"use client";

import { type FormEvent, type ReactNode, useEffect, useId, useMemo, useRef, useState } from "react";
import { formatDuration, parseInputValue, type DiagramSnapshot, type PendingInvocation } from "./lib/protocol";
import { exclusiveOutputs, fieldLabel, prettyValue, responseGuide } from "./lib/response-guide";

type Answer = (invocation: PendingInvocation, values: Record<string, unknown>) => Promise<void>;
export function PortPanel({ agent, snapshot, pending, active, nextId, refreshNotice, sending, onAnswer, onOpen, onClose }: {
  agent?: string; snapshot: DiagramSnapshot; pending: PendingInvocation[];
  active?: PendingInvocation; nextId?: number; refreshNotice: ReactNode; sending: boolean;
  onAnswer: Answer; onOpen: (task: PendingInvocation) => void; onClose: () => void;
}) {
  const dialog = useRef<HTMLDialogElement>(null);
  const titleId = useId();
  const open = agent !== undefined;
  useEffect(() => {
    if (!open) return;
    const previous = document.activeElement as HTMLElement | null;
    const element = dialog.current;
    element?.showModal();
    // The on-screen keyboard can shrink the viewport after focus has moved.
    const reveal = () => element?.querySelector(".port-field :focus")?.scrollIntoView({ block: "center" });
    const viewport = window.visualViewport ?? window;
    viewport.addEventListener("resize", reveal);
    return () => {
      viewport.removeEventListener("resize", reveal);
      element?.close();
      if (previous?.isConnected) previous.focus();
    };
  }, [open]);
  const wiring = useMemo(() => {
    const id = snapshot.agents.find(a => a.name === agent)?.id;
    const mine = snapshot.reactions.filter(r => r.agent === id);
    const ports = (ids: string[]) => snapshot.ports.filter(p => ids.includes(p.id));
    return { reads: ports(mine.flatMap(r => r.triggers)), writes: ports(mine.flatMap(r => r.effects)) };
  }, [agent, snapshot]);
  const remaining = pending.length;
  const next = pending[0];
  const taskId = active?.task_id;
  // A background read of the same task must not steal focus from an edit.
  useEffect(() => {
    if (taskId === undefined || sending) return;
    const field = dialog.current?.querySelector<HTMLElement>(".port-waiting :is(textarea, input):enabled");
    field?.focus();
    if (field instanceof HTMLTextAreaElement) field.setSelectionRange(field.value.length, field.value.length);
  }, [taskId, sending]);
  return (
    <dialog ref={dialog} className="port-panel" aria-labelledby={titleId} onCancel={onClose}>
      <header className="port-panel-head">
        <div>
          <span className="response-progress" role="status">
            {nextId !== undefined && nextId === taskId && <span><span aria-hidden="true">✓</span> Response received</span>}
            <span>{active ? `${remaining} ${remaining === 1 ? "response" : "responses"} remaining` : "Step details"}</span>
          </span>
          <h2 id={titleId}>{active ? responseGuide(active).title : refreshNotice ? "Workflow responses" : "No response needed"}</h2>
        </div>
        <button type="button" className="port-panel-close" onClick={onClose} autoFocus>Close</button>
      </header>
      <div className="port-panel-body">
        {refreshNotice}
        {/* Keep drafts keyed by invocation while pending. Only the selected task renders a form. */}
        {pending.map(invocation => <Waiting key={invocation.task_id} invocation={invocation} active={invocation.task_id === taskId} sending={sending} refreshing={!!refreshNotice} onAnswer={onAnswer} />)}
        {!refreshNotice && !active ? <p className="port-panel-idle">This step is not waiting for a response. You can close this panel.</p> : null}
        {!refreshNotice && !active && next ? <button type="button" className="primary-button port-panel-next" onClick={() => onOpen(next)}>Next response: {responseGuide(next).title} · {next.agent}</button> : null}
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
function Waiting({ invocation, active, sending, refreshing, onAnswer }: { invocation: PendingInvocation; active: boolean; sending: boolean; refreshing: boolean; onAnswer: Answer }) {
  const alternatives = exclusiveOutputs(invocation);
  const [selected, setSelected] = useState(alternatives?.[0] || "");
  const [draft, setDraft] = useState<Record<string, string>>({});
  const [signals, setSignals] = useState<Record<string, boolean>>({});
  const [error, setError] = useState("");
  const [submitted, setSubmitted] = useState(false);
  if (!active) return null;
  const copy = responseGuide(invocation);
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
