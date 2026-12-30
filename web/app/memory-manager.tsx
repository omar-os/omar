"use client";

import { useEffect, useRef, useState, type FormEvent } from "react";
import { useT } from "./lib/i18n";

type Entry = { id: string; key: string; value: {
  revision: number; status: "candidate" | "confirmed" | "forgotten";
  text: string; source: string; expires_at_ms: number | null;
} };
type Page = { records: Entry[]; review_required: boolean; next_offset: number | null };
type Projects = { projects: Record<string, string>; linked_project: string | null };

/** The assistant's memory, opened from the Settings menu (`open`); `onClose` when it closes. */
export function MemoryManager({ url, open, onClose }: { url: string; open: boolean; onClose: () => void }) {
  const t = useT();
  const dialog = useRef<HTMLDialogElement>(null);
  const [key, setKey] = useState("");
  const [page, setPage] = useState<Page>();
  const [projects, setProjects] = useState<Projects>();
  const [offset, setOffset] = useState(0);
  const [edit, setEdit] = useState<Entry | "new">();
  const [error, setError] = useState("");
  const [busy, setBusy] = useState(false);

  async function request(action: object) {
    const response = await fetch(url.replace(/\/$/, "") + "/v1/memory", {
      method: "POST", redirect: "error", headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ key: key.trim(), request: action }),
    });
    const data = await response.json();
    if (!response.ok) throw new Error(data.error || t("memory.requestFailed"));
    return data;
  }

  async function refresh(action?: object, start = offset) {
    setBusy(true);
    setError("");
    try {
      if (action) await request(action);
      const [records, links] = await Promise.all([request({action:"list", offset:start}), request({action:"project_list"})]);
      setPage(records); setProjects(links); setOffset(start); setEdit(undefined);
    } catch (e) {
      setError(e instanceof Error ? e.message : t("memory.loadFailed"));
    } finally { setBusy(false); }
  }

  function save(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const values = Object.fromEntries(new FormData(event.currentTarget));
    void refresh(edit && edit !== "new"
      ? { action:"edit", id:edit.id, revision:edit.value.revision, expires_at_ms:edit.value.expires_at_ms, ...values }
      : { action:"save", ...values });
  }

  useEffect(() => {
    if (open && !dialog.current?.open) dialog.current?.showModal();
  }, [open]);

  return <>
    <dialog className="memory-manager" ref={dialog} aria-label={t("memory.title")} onCancel={e => { if (busy) e.preventDefault(); }}
      onClose={() => { setKey(""); setPage(undefined); setEdit(undefined); setProjects(undefined); setError(""); setOffset(0); onClose(); }}>
      <header><h2>{t("memory.title")}</h2><button type="button" disabled={busy} onClick={() => dialog.current?.close()}>{t("common.close")}</button></header>
      <fieldset disabled={busy}>
        {!page ? <form onSubmit={e => { e.preventDefault(); void refresh(); }}>
          <label>{t("memory.key")}<input type="password" value={key} onChange={e => setKey(e.target.value)} required autoComplete="off" /></label>
          <p>{t("memory.keyHintBefore")} <code>omar -s &lt;runtime&gt; memory</code> {t("memory.keyHintAfter")}</p>
          <button>{t("memory.unlock")}</button>
        </form> : <>
          <label><input type="checkbox" checked={page.review_required} onChange={e => void refresh({action:"review", enabled:e.target.checked})} /> {t("memory.review")}</label>
          <details><summary>{t("memory.sharing")}</summary>
            <label>{t("memory.linkedProject")}<select value={projects?.linked_project ?? ""} onChange={e => void refresh(e.target.value ? {action:"project_link",id:e.target.value} : {action:"project_unlink"})}>
              <option value="">{t("memory.noProject")}</option>{Object.entries(projects?.projects ?? {}).map(([id,name]) => <option key={id} value={id}>{name}</option>)}
            </select></label>
            <form onSubmit={e => {e.preventDefault(); void refresh({action:"project_create", name:new FormData(e.currentTarget).get("name")});}}>
              <label>{t("memory.newProject")}<input required name="name" maxLength={256} /></label><button>{t("memory.createProject")}</button>
            </form>
          </details>
          <div><button onClick={() => setEdit("new")}>{t("memory.add")}</button> <button onClick={() => void refresh()}>{t("memory.refresh")}</button></div>
          {edit && <form key={edit === "new" ? "new" : edit.id} onSubmit={save}>
            {edit === "new" && <>
              <label>{t("memory.name")}<input required name="key" /></label>
              <label>{t("memory.scope")}<select name="scope"><option value="ea">{t("memory.scopeEa")}</option><option value="project">{t("memory.linkedProject")}</option><option value="user">{t("memory.scopeUser")}</option></select></label>
              <label>{t("memory.kind")}<select name="kind">{["preference","decision","observation","procedure"].map(k => <option key={k}>{k}</option>)}</select></label>
            </>}
            <label>{t("memory.text")}<textarea required name="text" defaultValue={edit === "new" ? "" : edit.value.text}/></label>
            <label>{t("memory.source")}<input required name="source" defaultValue={edit === "new" ? "" : edit.value.source}/></label>
            <div><button>{t("memory.save")}</button> <button type="button" onClick={() => setEdit(undefined)}>{t("common.cancel")}</button></div>
          </form>}
          {page.records.length === 0 && <p>{t("memory.empty")}</p>}
          {page.records.map(entry => <article key={entry.id}>
            <h3>{entry.key}</h3><small>{entry.value.status === "candidate" ? t("memory.awaiting") : entry.value.status}</small>
            {entry.value.status !== "forgotten" && <><p>{entry.value.text}</p><small>Source · {entry.value.source}</small><div>
              {entry.value.status === "candidate" && <button onClick={() => void refresh({action:"confirm",id:entry.id,revision:entry.value.revision})}>{t("memory.accept")}</button>}
              <button onClick={() => setEdit(entry)}>{t("common.edit")}</button>
              <button onClick={() => { if (window.confirm(t("memory.confirmErase"))) void refresh({action:"forget",id:entry.id,revision:entry.value.revision}); }}>{entry.value.status === "candidate" ? t("memory.reject") : t("memory.forget")}</button>
            </div></>}
          </article>)}
          <div>{offset > 0 && <button onClick={() => void refresh(undefined, Math.max(0,offset-32))}>{t("common.previous")}</button>}
          {page.next_offset !== null && <button onClick={() => void refresh(undefined,page.next_offset!)}>{t("common.next")}</button>}</div>
        </>}
      </fieldset>
      {error && <p role="alert">{error}</p>}
    </dialog>
  </>;
}
