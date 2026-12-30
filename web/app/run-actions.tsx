"use client";

import { type FormEvent, type ReactNode, useEffect, useId, useRef, useState } from "react";
import { type DiagramPort, type DiagramSnapshot, parseInputValue, type RunStatus } from "./lib/protocol";
import { actionBlock, enumValues } from "./lib/run-actions";
import { scheduleAction } from "./lib/runtime-client";
import { fetchSecrets, hookUrl, type HookAddress } from "./lib/secrets-client";
import { Copyable, Unreachable } from "./copyable";
import { useT } from "./lib/i18n";

/**
 * A run's physical actions (spec §4.4). One without `from` has a button that
 * calls the API; one with it is another caller's to press, so it shows its
 * sources and where they deliver. Nothing for a program without one.
 */
export function RunActions({ serveUrl, runId, status, snapshot, offline }: {
  serveUrl: string; runId: string; status: RunStatus; snapshot: DiagramSnapshot | null; offline: boolean;
}) {
  const t = useT();
  const [open, setOpen] = useState<DiagramPort | null>(null);
  const [note, setNote] = useState<{ text: string; failed: boolean } | null>(null);
  const [sending, setSending] = useState(false);
  const [address, setAddress] = useState<HookAddress | null>(null);
  const physical = snapshot?.ports.filter((port) => port.physical) ?? [];
  const actions = physical.filter((port) => !port.sources?.length);
  const sourced = physical.filter((port) => port.sources?.length);
  const needsAddress = sourced.length > 0;
  useEffect(() => {
    if (!needsAddress) return;
    let cancelled = false;
    fetchSecrets(serveUrl).then((secrets) => { if (!cancelled) setAddress(secrets.address); }).catch(() => {});
    return () => { cancelled = true; };
  }, [serveUrl, needsAddress]);
  if (!physical.length) return null;

  const block = actionBlock(status, offline);
  const reason = block ? t(`actions.${block}`, { status }) : undefined;
  // Two instances of one team show the same title, so each says whose it is.
  const shared = (label: string) => physical.filter((action) => labelOf(action) === label).length > 1;

  async function send(action: DiagramPort, value: unknown) {
    setSending(true);
    setNote(null);
    try {
      await scheduleAction(serveUrl, runId, action.name, value);
      setNote({ text: t("actions.sent", { action: labelOf(action) }), failed: false });
    } finally {
      setSending(false);
    }
  }

  return (
    <section className="run-actions" aria-label={t("actions.title")}>
      {actions.map((action) => (
        <button key={action.name} type="button" className="secondary-button" disabled={Boolean(block) || sending} title={reason ?? action.name}
          aria-haspopup={action.type === "signal" ? undefined : "dialog"}
          onClick={() => {
            if (action.type !== "signal") return setOpen(action);
            send(action, null).catch((cause) => setNote({ text: cause instanceof Error ? cause.message : String(cause), failed: true }));
          }}>
          {labelOf(action)}{shared(labelOf(action)) && action.title ? <small>{action.name}</small> : null}
        </button>
      ))}
      {actions.length ? <p role="status" className={note?.failed ? "failed" : undefined}>{reason ?? note?.text}</p> : null}
      {sourced.map((action) => (
        <div key={action.name} className="run-sources" role="group" aria-label={labelOf(action)}>
          <strong>{labelOf(action)}</strong>{shared(labelOf(action)) && action.title ? <small>{action.name}</small> : null}
          <dl className="hook-setup">
            {action.sources?.map((source) => (
              <Copyable key={source.name} label={source.name} value={address ? hookUrl(address, serveUrl, source.path).url : source.path} />
            ))}
          </dl>
        </div>
      ))}
      {address && sourced.length && !hookUrl(address, serveUrl, "").reachable ? <Unreachable /> : null}
      {open ? (
        <Modal title={labelOf(open)} eyebrow={open.name} onClose={() => setOpen(null)}>
          <EventForm action={open} sending={sending} blocked={reason}
            onSend={async (value) => { await send(open, value); setOpen(null); }} />
        </Modal>
      ) : null}
    </section>
  );
}

function labelOf(action: DiagramPort): string {
  return action.title ?? action.name;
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

/** One field that fits the action's type. */
function EventForm({ action, sending, blocked, onSend }: {
  action: DiagramPort; sending: boolean; blocked?: string; onSend: (value: unknown) => Promise<void>;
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
    try { await onSend(value); } catch (cause) { setError(cause instanceof Error ? cause.message : String(cause)); }
  }
  const field = { value: text, disabled: sending, autoFocus: true, "aria-invalid": (invalid && text !== "") || undefined };
  return (
    <form className="port-waiting" onSubmit={submit}>
      <label className={`port-field${invalid && text ? " invalid" : ""}`}>
        <span className="port-field-name">{t("actions.value")}</span>
        <span className="port-field-help">{action.type === "string" ? t("port.textHelp") : t("port.valueHelp", { type: choices ? t("actions.listed") : action.type })}</span>
        {choices ? <select {...field} onChange={(event) => setText(event.target.value)}>{choices.map((choice) => <option key={choice}>{choice}</option>)}</select>
          : number ? <input {...field} inputMode={action.type === "int" ? "numeric" : "decimal"} onChange={(event) => setText(event.target.value)} />
            : <textarea {...field} rows={4} onChange={(event) => setText(event.target.value)} />}
        {invalid && text ? <span className="port-field-problem" role="alert">{t("port.invalid", { type: action.type })}</span> : null}
      </label>
      <div className="port-response-footer">
        {error || blocked ? <p role="alert" className="port-field-problem">{error || blocked}</p> : null}
        <button type="submit" className="primary-button" disabled={invalid || sending || Boolean(blocked)}>{sending ? t("port.submitting") : t("actions.send")}</button>
      </div>
    </form>
  );
}
