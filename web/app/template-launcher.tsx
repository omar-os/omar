"use client";

import { useEffect, useRef, useState, type MouseEvent } from "react";
import { fetchTemplateStarters, createChatFromStarter, type TemplateStarter } from "./lib/template-client";
import type { ConversationSummary } from "./lib/protocol";
import "./template-library.css";

type Props = {
  url: string;
  onClose: () => void;
  onUse: (chat: ConversationSummary, prompt: string) => void;
};

function isBackdrop(event: MouseEvent<HTMLDialogElement>) {
  if (event.target !== event.currentTarget) return false;
  const { left, right, top, bottom } = event.currentTarget.getBoundingClientRect();
  return event.clientX < left || event.clientX >= right || event.clientY < top || event.clientY >= bottom;
}

export function TemplateLauncher({ url, onClose, onUse }: Props) {
  const dialog = useRef<HTMLDialogElement>(null);
  const pressedBackdrop = useRef(false);
  const pending = useRef<{ starter: string; requestId: string } | null>(null);
  const sending = useRef(false);
  const [starters, setStarters] = useState<TemplateStarter[]>();
  const [filter, setFilter] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState("");
  const [retry, setRetry] = useState(0);

  useEffect(() => {
    const opener = document.activeElement;
    const element = dialog.current;
    element?.showModal();
    return () => {
      element?.close();
      if (opener instanceof HTMLElement) opener.focus();
    };
  }, []);

  useEffect(() => {
    const controller = new AbortController();
    fetchTemplateStarters(url, controller.signal)
      .then(result => { if (!controller.signal.aborted) setStarters(result.starters); })
      .catch(cause => { if (!controller.signal.aborted) setError(String(cause.message)); });
    return () => controller.abort();
  }, [url, retry]);

  async function launch(starter: TemplateStarter) {
    if (sending.current) return;
    sending.current = true;
    setBusy(true);
    setError("");
    try {
      if (pending.current?.starter !== starter.id) {
        pending.current = { starter: starter.id, requestId: crypto.randomUUID() };
      }
      const { conversation, prompt } = await createChatFromStarter(url, starter.id, pending.current.requestId);
      onUse(conversation, prompt);
      onClose();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      sending.current = false;
      setBusy(false);
    }
  }

  const query = filter.trim().toLowerCase();
  const shown = starters?.filter(starter =>
    `${starter.title} ${starter.category} ${starter.description}`.toLowerCase().includes(query));
  return <dialog ref={dialog} className="template-library template-launcher" aria-labelledby="template-launcher-title"
    onPointerDown={event => { pressedBackdrop.current = isBackdrop(event); }}
    onClick={event => {
      if (pressedBackdrop.current && isBackdrop(event) && !sending.current) onClose();
      pressedBackdrop.current = false;
    }}
    onCancel={event => { event.preventDefault(); if (!sending.current) onClose(); }}>
    <header>
      <div>
        <h2 id="template-launcher-title">Browse templates</h2>
        <p>Start a chat with a prompt for the job you want to do.</p>
      </div>
      <button type="button" className="secondary-button" disabled={busy} onClick={onClose}>Close</button>
    </header>
    <div className="template-launcher-body">
      <div className="template-launcher-toolbar">
        <label>Find a template<input type="search" value={filter} onChange={event => setFilter(event.target.value)} placeholder="Search templates" /></label>
      </div>
      {error ? <div className="template-error" role="alert">{error}
        {!starters ? <button type="button" onClick={() => { setError(""); setRetry(n => n + 1); }}>Try again</button> : null}
      </div> : null}
      {!starters && !error ? <p role="status">Loading templates…</p> : null}
      {shown && !shown.length ? <p>No matching templates.</p> : null}
      <div className="template-launcher-grid">
        {shown?.map(starter => <article className="template-launcher-card" key={starter.id} aria-label={starter.title}>
          <h3>{starter.title}</h3>
          <p>{starter.description}</p>
          <div className="template-launcher-actions">
            <button className="secondary-button template-start-button" type="button" aria-label={`Start in chat — ${starter.title}`} disabled={busy}
              onClick={() => void launch(starter)}>Start in chat</button>
            <details><summary>View prompt</summary><p>{starter.prompt}</p></details>
          </div>
        </article>)}
      </div>
    </div>
  </dialog>;
}
