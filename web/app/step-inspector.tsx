"use client";

import { useMemo, useRef, useState } from "react";
import { locateStep, replacePrompt, replaceStep, type StepSource } from "./lib/step-source";
import type { DiagramSnapshot } from "./lib/protocol";
import { environmentLines, formatDuration, lifetimeLabel } from "./lib/protocol";
import { componentName } from "./diagram/diagram-canvas";
import { taskCopy } from "./lib/task-copy";
import { WorkflowIcon } from "./workflow-icon";
import { useT } from "./lib/i18n";

/** Details come from the compiled topology, never from prototype sample data. */
export function StepInspector({ component, snapshot, source, editable, readOnly = false, onApply, onClose, onEdit, onAsk }: {
  source: string;
  editable: boolean;
  /** Details only: nothing here may lead to a change. */
  readOnly?: boolean;
  onApply: (source: string) => Promise<void>;
  component: string;
  snapshot: DiagramSnapshot;
  onClose: () => void;
  onEdit: () => void;
  onAsk: (request: string) => void;
}) {
  const t = useT();
  const reaction = snapshot.reactions.find((item) => componentName(item.id) === component);
  const port = snapshot.ports.find((item) => componentName(item.id) === component);
  const timer = (snapshot.timers ?? []).find((item) => componentName(item.id) === component);
  const agent = snapshot.agents.find((item) => item.id === reaction?.agent);
  const configuration = useMemo(() => reaction ? locateStep(source, snapshot, reaction) : null, [source, snapshot, reaction]);
  const copy = reaction ? taskCopy(reaction, agent, snapshot) : null;
  const name = copy?.title ?? port?.name ?? timer?.name ?? component;
  const label = (id: string) => snapshot.ports.find((item) => item.id === id)?.name ?? (snapshot.timers ?? []).find((item) => item.id === id)?.name ?? componentName(id);
  const connectionNames = (ids: string[]) => ids.length ? ids.map((id) => <span className="step-connection" key={id}><i />{label(id)}</span>) : <span className="step-empty">{t("step.noneDeclared")}</span>;

  return (
    <aside className="step-inspector" aria-label={t("step.details")}>
      <header><span className="inspector-type">{reaction ? t("step.task") : timer ? t("step.timer") : port?.kind === "action" ? t("step.action") : t("step.connection")}</span><button type="button" aria-label={t("step.close")} onClick={onClose}><WorkflowIcon name="close" size={16} /></button></header>
      <h3>{name}</h3>
      <p className="inspector-description">{copy?.description ?? component}</p>
      {reaction ? <>
        {configuration && !readOnly ? <PromptEditor step={configuration} source={source} enabled={editable} onApply={onApply} /> : null}
        {readOnly ? null : <button type="button" className="step-edit" onClick={onEdit}>{t("step.openSource")} <WorkflowIcon name="arrow" size={14} /></button>}
        {!configuration ? <>
        <div className="inspector-field"><span>{t("step.backend")}</span><div className="step-model"><i>{(agent?.backend ?? "?").slice(0, 1)}</i>{agent?.backend ?? t("step.notSpecified")}<span className={`step-status ${reaction.status}`}>{reaction.status}</span></div></div>
        <div className="inspector-field"><span>{t("step.contract")}</span><div className="step-contract">{reaction.contract || t("step.noContract")}</div></div>
        {reaction.within != null ? <div className="inspector-field"><span>{t("step.deadline")}</span><strong>{formatDuration(reaction.within)}</strong></div> : null}
        {reaction.check ? <div className="inspector-field"><span>{t("step.check")}</span><strong>{reaction.check.passed ? t("step.passed") : t("step.failed")}{reaction.check.exit_code != null ? t("step.exit", { code: reaction.check.exit_code }) : t("step.killed")}</strong></div> : null}
        <div className="connections-heading"><span>{t("step.connections")}</span>{readOnly ? null : <button type="button" onClick={() => onAsk(t("step.askConnections", { component }))}><WorkflowIcon name="plus" size={12} /> {t("common.edit")}</button>}</div>
        <div className="inspector-field"><span>{t("step.receives")}</span>{connectionNames(reaction.triggers)}</div>
        <div className="inspector-field"><span>{t("step.produces")}</span>{connectionNames(reaction.effects)}</div>
        </> : null}
        {agent?.lifetime ? <div className="inspector-field"><span>{t("step.conversation")}</span><strong>{t("step.newPer", { lifetime: lifetimeLabel(agent.lifetime) })}</strong>{agent.attempts.filter((item) => (item.invocations as { reaction?: unknown }[] | undefined)?.some((served) => served.reaction === reaction.name)).map((item) => <pre className="step-contract" key={String(item.attempt_id)}>{`attempt ${String(item.attempt_id)}\nsession ${String(item.native_session_id)}\n${String(item.outcome)}, worker ${String(item.cleanup_status)}`}</pre>)}</div> : null}
        {agent && agent.backend.toLowerCase() !== "web" ? <div className="inspector-field"><span>{t("step.environment")}</span><pre className="step-contract" aria-label={t("step.agentEnvironment")}>{environmentLines(agent).join("\n")}</pre></div> : null}
        {configuration ? <StepEditor key={`${component}:${source}`} source={source} step={configuration} enabled={editable} readOnly={readOnly} onApply={onApply} ports={snapshot.ports.filter((item) => item.instance === reaction.instance && item.kind !== "output").map((item) => item.name.startsWith(`${reaction.instance}.`) ? item.name.slice(reaction.instance.length + 1) : item.name)} /> : <p className="step-empty">{t("step.useSource")}</p>}
        {readOnly ? null : <>
        <button type="button" className="step-ask" onClick={() => onAsk(t("step.askPrompt", { component }))}>{t("step.editWithOmar")}</button>
        </>}
      </> : null}
      {port ? <>
        <div className="inspector-field"><span>{t("step.valueType")}</span><strong>{port.type}</strong></div>
        <div className="inspector-field"><span>{t("step.currentValue")}</span><pre className="step-contract">{port.value === null ? t("step.waitingInput") : typeof port.value === "string" ? port.value : JSON.stringify(port.value, null, 2)}</pre></div>
        <div className="inspector-field"><span>{t("step.connections")}</span>{snapshot.edges.filter((edge) => edge.source === port.id || edge.target === port.id).map((edge) => <span className="step-connection" key={edge.id}>{label(edge.source)} → {label(edge.target)}</span>)}</div>
      </> : null}
      {timer ? <><div className="inspector-field"><span>{t("step.startsAfter")}</span><strong>{formatDuration(timer.offset)}</strong></div><div className="inspector-field"><span>{t("step.repeats")}</span><strong>{timer.period ? t("step.every", { period: formatDuration(timer.period) }) : t("step.once")}</strong></div></> : null}
    </aside>
  );
}

function PromptEditor({ source, step, enabled, onApply }: {
  source: string; step: StepSource; enabled: boolean; onApply: (source: string) => Promise<void>;
}) {
  const t = useT();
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
  if (!draft) return <button ref={entry} className="step-edit" type="button" disabled={!enabled} onClick={() => setDraft({ original: source, prompt: step.prompt })}>{t("step.editPrompt")}</button>;
  const stale = draft.original !== source;
  return <div className="step-editor" role="group" aria-label={t("step.editPrompt")}>
    <label className="inspector-field"><span>{step.backend === "Web" ? t("step.reviewerInstructions") : t("step.prompt")}</span>
      <textarea autoFocus aria-label={t("step.promptLabel")} rows={7} value={draft.prompt} disabled={busy} onChange={event => setDraft({ ...draft, prompt: event.target.value })} />
    </label>
    {step.triggers.length ? <p className="step-edit-note">{t("step.availableInputs")} {step.triggers.map(name => `$(${name})`).join(", ")}</p> : null}
    {stale || error ? <p role="alert">{stale ? t("step.stale") : error}</p> : null}
    <button type="button" className="step-save" disabled={!enabled || busy || stale || draft.prompt === step.prompt} onClick={() => void save()}>{busy ? t("step.validating") : t("common.save")}</button>
    <button type="button" className="step-ask" disabled={busy} onClick={close}>{t("common.cancel")}</button>
  </div>;
}

function StepEditor({ source, step, ports, enabled, readOnly, onApply }: {
  source: string; step: StepSource; ports: string[]; enabled: boolean; readOnly: boolean; onApply: (source: string) => Promise<void>;
}) {
  const t = useT();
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
    <h4>{t("step.configuration")}</h4>
    {readOnly ? null : <p className="step-edit-note">Changes update the {step.team} definition and all its instances. The workflow still requires confirmation before running.</p>}
    {!enabled && !readOnly ? <p role="status">{t("step.configReadOnly")}</p> : null}
    <fieldset disabled={!enabled || busy}>
      <label className="inspector-field"><span>{t("step.agent")}</span><select aria-label={t("step.agentLabel")} value={backend} onChange={(event) => setBackend(event.target.value)}>{backends.map((value) => <option key={value} value={value}>{value === "ClaudeCode" ? "Claude Code" : value === "OpenCode" ? "opencode" : value === "Pi" ? "pi" : value === "Agy" ? "agy" : value}</option>)}</select></label>
      <p className="step-edit-note">{t("step.modelNote")}</p>
      {readOnly ? <div className="inspector-field"><span>{t("step.prompt")}</span><p>{step.prompt}</p></div> : null}
      <label className="inspector-field"><span>{t("step.outputConnection")}</span><input aria-label={t("step.outputContractLabel")} value={contract} onChange={(event) => setContract(event.target.value)} /></label>
      <div className="inspector-field"><span>{t("step.inputConnections")}</span>{triggers.length ? triggers.map((name) => <div className="step-input-row" key={name}><span>{name}</span><button type="button" aria-label={t("step.removeInput", { name })} onClick={() => setTriggers((current) => current.filter((item) => item !== name))}>×</button></div>) : <small>{t("step.noInputs")}</small>}</div>
      {readOnly ? null : <button className="step-ask" type="button" aria-expanded={adding} onClick={() => setAdding((current) => !current)}>{t("step.addConnection")}</button>}
      {adding ? <div className="step-add-connection"><label className="inspector-field"><span>{t("step.existingInput")}</span><select aria-label={t("step.inputConnection")} value={connection} onChange={(event) => setConnection(event.target.value)}><option value="">{t("step.chooseConnection")}</option>{ports.filter((port) => !triggers.includes(port)).map((port) => <option key={port}>{port}</option>)}</select></label><button type="button" className="step-ask" disabled={!connection} onClick={() => { setTriggers((current) => [...current, connection]); setConnection(""); setAdding(false); }}>{t("step.addSelected")}</button></div> : null}
      {readOnly ? null : <button type="button" className="step-save" disabled={!changed || busy} onClick={() => void apply()}>{busy ? t("step.validating") : t("step.applyConfig")}</button>}
    </fieldset>
    {error ? <p className="step-config-error" role="alert">{error}</p> : null}
    {saved ? <p role="status">{t("step.configApplied")}</p> : null}
  </div>;
}
