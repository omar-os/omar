"use client";

import { type FormEvent, type ReactNode, useEffect, useId, useRef, useState } from "react";
import { parseInputValue, type RunStatus, type RunTriggers, type TriggerAction } from "./lib/protocol";
import { enumValues, hookBase, triggerBlock } from "./lib/triggers";
import { fetchTriggers, pressTrigger } from "./lib/runtime-client";
import { copyText } from "./lib/terminal-clipboard";
import { useT } from "./lib/i18n";

type Dialog = { kind: "press"; action: TriggerAction } | { kind: "setup" };

/**
 * What can trigger a run's physical actions (spec §4.4): its `button(...)`s,
 * and how to reach the rest. Nothing for a program without one.
 */
export function RunTriggersBar({ serveUrl, runId, status, revision, readOnly, offline }: {
  serveUrl: string; runId: string; status: RunStatus;
  /** Changes when a mutation may have changed the program. */
  revision?: string; readOnly: boolean; offline: boolean;
}) {
  const t = useT();
  const [triggers, setTriggers] = useState<RunTriggers | null>(null);
  const [dialog, setDialog] = useState<Dialog | null>(null);
  const [note, setNote] = useState<{ text: string; failed: boolean } | null>(null);
  const [sending, setSending] = useState(false);
  useEffect(() => {
    const abort = new AbortController();
    fetchTriggers(serveUrl, runId, abort.signal).then(setTriggers).catch(() => {});
    return () => abort.abort();
  }, [serveUrl, runId, revision]);
  if (!triggers?.actions.length) return null;

  const block = triggerBlock({ status, readOnly, offline });
  const reason = block ? t(`triggers.${block}`, { status }) : undefined;
  const buttons = triggers.actions.flatMap((action) =>
    action.sources.flatMap((source) => source.kind === "button" ? [{ action, label: source.label }] : []));
  // Two instances of one team show the same label, so each says whose it is.
  const shared = (label: string) => buttons.filter((button) => button.label === label).length > 1;

  async function press(action: TriggerAction, value: unknown) {
    setSending(true);
    setNote(null);
    try {
      await pressTrigger(serveUrl, runId, action.name, value);
      setNote({ text: t("triggers.sent", { action: action.name }), failed: false });
    } finally {
      setSending(false);
    }
  }

  return (
    <section className="run-triggers" aria-label={t("triggers.title")}>
      {buttons.map(({ action, label }) => (
        <button key={action.name} type="button" className="primary-button" disabled={Boolean(block) || sending} title={reason ?? action.name}
          aria-haspopup={action.type === "signal" ? undefined : "dialog"}
          onClick={() => {
            if (action.type !== "signal") return setDialog({ kind: "press", action });
            press(action, null).catch((cause) => setNote({ text: cause instanceof Error ? cause.message : String(cause), failed: true }));
          }}>
          {label}{shared(label) ? <small>{action.name}</small> : null}
        </button>
      ))}
      <button type="button" className="secondary-button" aria-haspopup="dialog" onClick={() => setDialog({ kind: "setup" })}>{t("triggers.setup")}</button>
      <p role="status" className={note?.failed ? "failed" : undefined}>{note?.text ?? (buttons.length ? reason : undefined)}</p>
      {dialog?.kind === "press" ? (
        <Modal title={labelOf(dialog.action)} eyebrow={dialog.action.name} onClose={() => setDialog(null)}>
          <PressForm action={dialog.action} sending={sending} blocked={reason}
            onPress={async (value) => { await press(dialog.action, value); setDialog(null); }} />
        </Modal>
      ) : null}
      {dialog?.kind === "setup" ? (
        <Modal title={t("triggers.setup")} eyebrow={triggers.team} onClose={() => setDialog(null)}>
          {triggers.actions.map((action) => <Setup key={action.name} action={action} triggers={triggers} serveUrl={serveUrl} />)}
        </Modal>
      ) : null}
    </section>
  );
}

function labelOf(action: TriggerAction): string {
  const button = action.sources.find((source) => source.kind === "button");
  return button?.kind === "button" ? button.label : action.name;
}

function Modal({ title, eyebrow, onClose, children }: { title: string; eyebrow: string; onClose: () => void; children: ReactNode }) {
  const t = useT();
  const dialog = useRef<HTMLDialogElement>(null);
  const titleId = useId();
  useEffect(() => {
    const previous = document.activeElement as HTMLElement | null;
    const element = dialog.current;
    element?.showModal();
    return () => { element?.close(); if (previous?.isConnected) previous.focus(); };
  }, []);
  return (
    <dialog ref={dialog} className="port-panel" aria-labelledby={titleId} onCancel={onClose}>
      <header className="port-panel-head">
        <div><span className="eyebrow">{eyebrow}</span><h2 id={titleId}>{title}</h2></div>
        <button type="button" className="port-panel-close" onClick={onClose}>{t("common.close")}</button>
      </header>
      <div className="port-panel-body">{children}</div>
    </dialog>
  );
}

/** One field that fits the action's type, and the button itself. */
function PressForm({ action, sending, blocked, onPress }: {
  action: TriggerAction; sending: boolean; blocked?: string; onPress: (value: unknown) => Promise<void>;
}) {
  const t = useT();
  const choices = enumValues(action.type) ?? (action.type === "bool" ? ["true", "false"] : null);
  const [text, setText] = useState(choices?.[0] ?? "");
  const [error, setError] = useState("");
  const value = parseInputValue(action.type, text);
  const invalid = value === undefined;
  const number = action.type === "int" || action.type === "float";
  async function submit(event: FormEvent) {
    event.preventDefault();
    if (invalid || sending || blocked) return;
    setError("");
    try { await onPress(value); } catch (cause) { setError(cause instanceof Error ? cause.message : String(cause)); }
  }
  const field = { value: text, disabled: sending, autoFocus: true, "aria-invalid": (invalid && text !== "") || undefined };
  return (
    <form className="port-waiting" onSubmit={submit}>
      <label className={`port-field${invalid && text ? " invalid" : ""}`}>
        <span className="port-field-name">{t("triggers.value")}</span>
        <span className="port-field-help">{action.type === "string" ? t("port.textHelp") : t("port.valueHelp", { type: choices ? t("triggers.listed") : action.type })}</span>
        {choices ? <select {...field} onChange={(event) => setText(event.target.value)}>{choices.map((choice) => <option key={choice}>{choice}</option>)}</select>
          : number ? <input {...field} inputMode={action.type === "int" ? "numeric" : "decimal"} onChange={(event) => setText(event.target.value)} />
            : <textarea {...field} rows={4} onChange={(event) => setText(event.target.value)} />}
        {invalid && text ? <span className="port-field-problem" role="alert">{t("port.invalid", { type: action.type })}</span> : null}
      </label>
      <div className="port-response-footer">
        {error || blocked ? <p role="alert" className="port-field-problem">{error || blocked}</p> : null}
        <button type="submit" className="primary-button" disabled={invalid || sending || Boolean(blocked)}>{sending ? t("port.submitting") : labelOf(action)}</button>
      </div>
    </form>
  );
}

/** Every way to trigger one action, with exactly what to enter where. */
function Setup({ action, triggers, serveUrl }: { action: TriggerAction; triggers: RunTriggers; serveUrl: string }) {
  const t = useT();
  const { base, reachable } = hookBase(triggers, serveUrl);
  return (
    <section className="trigger-setup">
      <h3>{action.name} <small>{action.type}</small></h3>
      {action.sources.map((source) => source.kind === "webhook" ? (
        <div key="webhook">
          <h4>{source.sender === "github" ? t("triggers.github") : t("triggers.bearer")}</h4>
          <p>{source.sender === "github" ? t("triggers.githubWhere") : t("triggers.bearerWhere")}</p>
          <dl>
            <Row label={source.sender === "github" ? "Payload URL" : "URL"} value={`${base}${action.webhook_path ?? ""}`} />
            {source.sender === "github" ? <>
              <Row label="Content type" value="application/json" />
              <div><dt>Secret</dt><dd>{t("triggers.secretStored", { secret: source.secret })}</dd></div>
              <div><dt>Events</dt><dd>{t("triggers.events")}</dd></div>
            </> : <div><dt>Header</dt><dd><code>Authorization: Bearer …</code> {t("triggers.secretStored", { secret: source.secret })}</dd></div>}
          </dl>
          {reachable ? null : <p className="trigger-warning">{t("triggers.localOnly")} <code>omar up --url https://…</code></p>}
        </div>
      ) : source.kind === "button" ? (
        <div key="button"><h4>{t("triggers.button")}</h4><p>{t("triggers.buttonWhere", { label: source.label })}</p></div>
      ) : (
        <div key="api"><h4>{t("triggers.api")}</h4><dl>
          <Row label="CLI" value={`omar schedule ${triggers.run_id} ${action.name}${action.type === "signal" ? "" : " VALUE"}`} />
          <Row label="HTTP" value={`POST /v1/runs/${triggers.run_id}/actions/${action.name}`} />
        </dl></div>
      ))}
    </section>
  );
}

function Row({ label, value }: { label: string; value: string }) {
  const t = useT();
  const [copied, setCopied] = useState(false);
  return (
    <div>
      <dt>{label}</dt>
      <dd><code>{value}</code>
        <button type="button" className="secondary-button" aria-label={t("triggers.copy", { label })}
          onClick={() => void copyText(value).then(setCopied)}>{copied ? t("trace.copied") : t("triggers.copyShort")}</button>
      </dd>
    </div>
  );
}
