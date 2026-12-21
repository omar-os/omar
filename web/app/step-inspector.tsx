"use client";

import { useMemo, useRef, useState } from "react";
import { insertStep, locateStep, replacePrompt, replaceStep, type StepSource } from "./lib/step-source";
import type { DiagramSnapshot } from "./lib/protocol";
import { environmentLines, formatDuration, lifetimeLabel } from "./lib/protocol";
import { componentName } from "./diagram/diagram-canvas";
import { taskCopy } from "./lib/task-copy";
import { WorkflowIcon } from "./workflow-icon";

/** Details come from the compiled topology, never from prototype sample data. */
export function StepInspector({ component, snapshot, source, editable, readOnly = false, onApply, onInsert, onClose, onEdit, onAsk }: {
  source: string;
  editable: boolean;
  /** Details only: nothing here may lead to a change. */
  readOnly?: boolean;
  onApply: (source: string) => Promise<void>;
  onInsert?: (source: string) => Promise<void>;
  component: string;
  snapshot: DiagramSnapshot;
  onClose: () => void;
  onEdit: () => void;
  onAsk: (request: string) => void;
}) {
  const reaction = snapshot.reactions.find((item) => componentName(item.id) === component);
  const port = snapshot.ports.find((item) => componentName(item.id) === component);
  const timer = (snapshot.timers ?? []).find((item) => componentName(item.id) === component);
  const agent = snapshot.agents.find((item) => item.id === reaction?.agent);
  const configuration = useMemo(() => reaction ? locateStep(source, snapshot, reaction) : null, [source, snapshot, reaction]);
  const input = snapshot.ports.find(item => item.id === reaction?.triggers[0]);
  const copy = reaction ? taskCopy(reaction, agent, snapshot) : null;
  const name = copy?.title ?? port?.name ?? timer?.name ?? component;
  const label = (id: string) => snapshot.ports.find((item) => item.id === id)?.name ?? (snapshot.timers ?? []).find((item) => item.id === id)?.name ?? componentName(id);
  const connectionNames = (ids: string[]) => ids.length ? ids.map((id) => <span className="step-connection" key={id}><i />{label(id)}</span>) : <span className="step-empty">None declared</span>;

  return (
    <aside className="step-inspector" aria-label="Step details">
      <header><span className="inspector-type">{reaction ? "TASK" : timer ? "TIMER" : port?.kind === "action" ? "ACTION" : "CONNECTION"}</span><button type="button" aria-label="Close step details" onClick={onClose}><WorkflowIcon name="close" size={16} /></button></header>
      <h3>{name}</h3>
      <p className="inspector-description">{copy?.description ?? component}</p>
      {reaction ? <>
        {configuration && !readOnly ? <PromptEditor step={configuration} source={source} enabled={editable} onApply={onApply} /> : null}
        {onInsert && editable && !readOnly && configuration && configuration.triggers.length === 1 &&
          input?.type === "string" && input.instance === reaction.instance && input.name.split(".").at(-1) === configuration.triggers[0] ?
          <InsertStep key={source} step={configuration} source={source} onInsert={onInsert} /> : null}
        {readOnly ? null : <button type="button" className="step-edit" onClick={onEdit}>Open source <WorkflowIcon name="arrow" size={14} /></button>}
        {!configuration ? <>
        <div className="inspector-field"><span>Execution backend</span><div className="step-model"><i>{(agent?.backend ?? "?").slice(0, 1)}</i>{agent?.backend ?? "Not specified"}<span className={`step-status ${reaction.status}`}>{reaction.status}</span></div></div>
        <div className="inspector-field"><span>Output contract</span><div className="step-contract">{reaction.contract || "No contract declared"}</div></div>
        {reaction.within != null ? <div className="inspector-field"><span>Deadline</span><strong>{formatDuration(reaction.within)}</strong></div> : null}
        {reaction.check ? <div className="inspector-field"><span>Check</span><strong>{reaction.check.passed ? "passed" : "failed"}{reaction.check.exit_code != null ? ` (exit ${reaction.check.exit_code})` : " (killed)"}</strong></div> : null}
        <div className="connections-heading"><span>Connections</span>{readOnly ? null : <button type="button" onClick={() => onAsk(`Update the connections for ${component}: `)}><WorkflowIcon name="plus" size={12} /> Edit</button>}</div>
        <div className="inspector-field"><span>Receives</span>{connectionNames(reaction.triggers)}</div>
        <div className="inspector-field"><span>Produces</span>{connectionNames(reaction.effects)}</div>
        </> : null}
        {agent?.lifetime ? <div className="inspector-field"><span>Conversation</span><strong>{`New ${lifetimeLabel(agent.lifetime)}`}</strong>{agent.attempts.filter((item) => (item.invocations as { reaction?: unknown }[] | undefined)?.some((served) => served.reaction === reaction.name)).map((item) => <pre className="step-contract" key={String(item.attempt_id)}>{`attempt ${String(item.attempt_id)}\nsession ${String(item.native_session_id)}\n${String(item.outcome)}, worker ${String(item.cleanup_status)}`}</pre>)}</div> : null}
        {agent && agent.backend.toLowerCase() !== "web" ? <div className="inspector-field"><span>Environment</span><pre className="step-contract" aria-label="Agent environment">{environmentLines(agent).join("\n")}</pre></div> : null}
        {configuration ? <StepEditor key={`${component}:${source}`} source={source} step={configuration} enabled={editable} readOnly={readOnly} onApply={onApply} ports={snapshot.ports.filter((item) => item.instance === reaction.instance && item.kind !== "output").map((item) => item.name.startsWith(`${reaction.instance}.`) ? item.name.slice(reaction.instance.length + 1) : item.name)} /> : <p className="step-empty">Use the source editor for this step’s configuration.</p>}
        {readOnly ? null : <>
        <button type="button" className="step-ask" onClick={() => onAsk(`Update the prompt or execution backend for ${component}: `)}>Edit with OMAR</button>
        </>}
      </> : null}
      {port ? <>
        <div className="inspector-field"><span>Value type</span><strong>{port.type}</strong></div>
        <div className="inspector-field"><span>Current value</span><pre className="step-contract">{port.value === null ? "Waiting for input" : typeof port.value === "string" ? port.value : JSON.stringify(port.value, null, 2)}</pre></div>
        <div className="inspector-field"><span>Connections</span>{snapshot.edges.filter((edge) => edge.source === port.id || edge.target === port.id).map((edge) => <span className="step-connection" key={edge.id}>{label(edge.source)} → {label(edge.target)}</span>)}</div>
      </> : null}
      {timer ? <><div className="inspector-field"><span>Starts after</span><strong>{formatDuration(timer.offset)}</strong></div><div className="inspector-field"><span>Repeats</span><strong>{timer.period ? `Every ${formatDuration(timer.period)}` : "Once"}</strong></div></> : null}
    </aside>
  );
}

function InsertStep({ source, step, onInsert }: {
  source: string; step: StepSource; onInsert: (source: string) => Promise<void>;
}) {
  const [open, setOpen] = useState(false);
  const [output, setOutput] = useState("");
  const [instructions, setInstructions] = useState("");
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  async function save() {
    setBusy(true);
    try { await onInsert(insertStep(source, step, output.trim(), instructions)); }
    catch (cause) { setError(cause instanceof Error ? cause.message : String(cause)); }
    finally { setBusy(false); }
  }
  if (!open) return <button type="button" className="step-edit" onClick={() => setOpen(true)}>Insert step before</button>;
  return <div className="step-editor" role="group" aria-label="Insert step before">
    <p className="step-edit-note">{step.owner} will process {step.triggers[0]} first in every instance of {step.team}. This task will receive the new text output.</p>
    <label className="inspector-field"><span>New output</span><input value={output} disabled={busy} onChange={e => { setOutput(e.target.value); setError(""); }} /></label>
    <label className="inspector-field"><span>Instructions</span><textarea value={instructions} disabled={busy} onChange={e => setInstructions(e.target.value)} /></label>
    {error && <p role="alert">{error}</p>}
    <button type="button" className="step-save" disabled={busy || !output.trim() || !instructions.trim()} onClick={() => void save()}>Insert step</button>
    <button type="button" className="step-ask" disabled={busy} onClick={() => { setOpen(false); setError(""); setOutput(""); setInstructions(""); }}>Cancel</button>
  </div>;
}

function PromptEditor({ source, step, enabled, onApply }: {
  source: string; step: StepSource; enabled: boolean; onApply: (source: string) => Promise<void>;
}) {
  const [draft, setDraft] = useState<{ original: string; prompt: string } | null>(null);
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);
  const entry = useRef<HTMLButtonElement>(null);
  function close() {
    setDraft(null);
    setError("");
    requestAnimationFrame(() => entry.current?.focus());
  }
  async function save() {
    if (!draft || busy || draft.original !== source) return;
    setBusy(true);
    setError("");
    try {
      await onApply(replacePrompt(source, step, draft.prompt));
      close();
    } catch (cause) { setError(cause instanceof Error ? cause.message : String(cause)); }
    finally { setBusy(false); }
  }
  if (!draft) return <button ref={entry} className="step-edit" type="button" disabled={!enabled} onClick={() => setDraft({ original: source, prompt: step.prompt })}>Edit prompt</button>;
  const stale = draft.original !== source;
  return <div className="step-editor" role="group" aria-label="Edit prompt">
    <label className="inspector-field"><span>{step.backend === "Web" ? "Instructions for the reviewer" : "Prompt"}</span>
      <textarea autoFocus aria-label="Step prompt" rows={7} value={draft.prompt} disabled={busy} onChange={event => setDraft({ ...draft, prompt: event.target.value })} />
    </label>
    {step.triggers.length ? <p className="step-edit-note">Available inputs: {step.triggers.map(name => `$(${name})`).join(", ")}</p> : null}
    {stale || error ? <p role="alert">{stale ? "This workflow changed. Copy your edits and reopen the prompt to use the latest version." : error}</p> : null}
    <button type="button" className="step-save" disabled={!enabled || busy || stale || draft.prompt === step.prompt} onClick={() => void save()}>{busy ? "Validating…" : "Save"}</button>
    <button type="button" className="step-ask" disabled={busy} onClick={close}>Cancel</button>
  </div>;
}

function StepEditor({ source, step, ports, enabled, readOnly, onApply }: {
  source: string; step: StepSource; ports: string[]; enabled: boolean; readOnly: boolean; onApply: (source: string) => Promise<void>;
}) {
  const [backend, setBackend] = useState(step.backend);
  const [contract, setContract] = useState(step.contract);
  const [triggers, setTriggers] = useState(step.triggers);
  const [adding, setAdding] = useState(false);
  const [connection, setConnection] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [saved, setSaved] = useState(false);
  const changed = backend !== step.backend || contract !== step.contract || triggers.join(",") !== step.triggers.join(",");
  const backends = Array.from(new Set([step.backend, "ClaudeCode", "Codex", "Cursor", "OpenCode", "Pi", "Agy", "Web"]));
  async function apply() {
    setBusy(true); setError(""); setSaved(false);
    try { await onApply(replaceStep(source, step, { backend, prompt: step.prompt, triggers, contract })); setSaved(true); }
    catch (cause) { setError(cause instanceof Error ? cause.message : String(cause)); }
    finally { setBusy(false); }
  }
  return <div className="step-editor">
    <h4>Configuration</h4>
    {readOnly ? null : <p className="step-edit-note">Changes update the {step.team} definition and all its instances. The workflow still requires confirmation before running.</p>}
    {!enabled && !readOnly ? <p role="status">Configuration is read-only while the workflow is running or the runtime is unavailable.</p> : null}
    <fieldset disabled={!enabled || busy}>
      <label className="inspector-field"><span>Execution agent</span><select aria-label="Step execution agent" value={backend} onChange={(event) => setBackend(event.target.value)}>{backends.map((value) => <option key={value} value={value}>{value === "ClaudeCode" ? "Claude Code" : value === "OpenCode" ? "opencode" : value === "Pi" ? "pi" : value === "Agy" ? "agy" : value}</option>)}</select></label>
      <p className="step-edit-note">Uses the model configured for this agent.</p>
      {readOnly ? <div className="inspector-field"><span>Prompt</span><p>{step.prompt}</p></div> : null}
      <label className="inspector-field"><span>Output connection / contract</span><input aria-label="Step output contract" value={contract} onChange={(event) => setContract(event.target.value)} /></label>
      <div className="inspector-field"><span>Input connections</span>{triggers.length ? triggers.map((name) => <div className="step-input-row" key={name}><span>{name}</span><button type="button" aria-label={`Remove input ${name}`} onClick={() => setTriggers((current) => current.filter((item) => item !== name))}>×</button></div>) : <small>No inputs selected</small>}</div>
      {readOnly ? null : <button className="step-ask" type="button" aria-expanded={adding} onClick={() => setAdding((current) => !current)}>Add connection</button>}
      {adding ? <div className="step-add-connection"><label className="inspector-field"><span>Existing input or task output</span><select aria-label="Input connection" value={connection} onChange={(event) => setConnection(event.target.value)}><option value="">Choose a connection…</option>{ports.filter((port) => !triggers.includes(port)).map((port) => <option key={port}>{port}</option>)}</select></label><button type="button" className="step-ask" disabled={!connection} onClick={() => { setTriggers((current) => [...current, connection]); setConnection(""); setAdding(false); }}>Add selected connection</button></div> : null}
      {readOnly ? null : <button type="button" className="step-save" disabled={!changed || busy} onClick={() => void apply()}>{busy ? "Validating…" : "Apply configuration"}</button>}
    </fieldset>
    {error ? <p className="step-config-error" role="alert">{error}</p> : null}
    {saved ? <p role="status">Configuration applied to the draft.</p> : null}
  </div>;
}
