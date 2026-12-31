"use client";

import { useCallback, useEffect, useRef, useState, useSyncExternalStore } from "react";
import { forgetWorkflowCache, saveWorkflowName, useWorkflowNames } from "./lib/workflow-names";
import { WorkflowIcon } from "./workflow-icon";
import { WorkflowSortMenu, type WorkflowSort } from "./workflow-sort-menu";
import type { ConversationSummary } from "./lib/protocol";
import { cachedChats, cacheChats } from "./lib/chat-list-cache";
import { describeError, fetchConversations, deleteConversation, fetchArchivedConversations, setConversationArchived, selectConversation } from "./lib/runtime-client";
import { isMessageKey, useT, type Translate } from "./lib/i18n";

/** Whether `query` matches now, re-rendering when that changes. False on the server. */
export function useMediaQuery(query: string) {
  const subscribe = useCallback((onChange: () => void) => {
    const list = window.matchMedia(query);
    list.addEventListener("change", onChange);
    return () => list.removeEventListener("change", onChange);
  }, [query]);
  return useSyncExternalStore(subscribe, () => window.matchMedia(query).matches, () => false);
}
export function useHistoryDrawer() {
  return useMediaQuery("(max-width: 900px)");
}

export function OmarLogo() {
  // Static artwork needs no image loader or remote request.
  // eslint-disable-next-line @next/next/no-img-element
  return <img className="brand-mark" src="/omar-logo.png" alt="Omar" width={40} height={40} />;
}

export function ChatHistory({ serveUrl, activeId, mobile, revision, collapsed, readOnly = false, offline = false, onClose, onSelect, onSwitchingChange }: {
  serveUrl: string;
  activeId: string;
  mobile: boolean;
  revision: string;
  collapsed: boolean;
  /** A view port refuses `activate`: selecting stays in this tab. */
  readOnly?: boolean;
  /** The runtime is down, which the studio already says: keep the last list,
      dimmed, rather than a second error. It reloads once the runtime is back. */
  offline?: boolean;
  onClose: () => void;
  onSelect: (conversation: ConversationSummary) => void;
  onSwitchingChange: (switching: boolean) => void;
}) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const contentRef = useRef<HTMLDivElement>(null);
  // Drawn from the last list at once; the server's answer then updates it in place.
  const t = useT();
  const [chats, setChats] = useState<ConversationSummary[]>(() => cachedChats(serveUrl) ?? []);
  const [loading, setLoading] = useState(true);
  useEffect(() => { if (!loading) cacheChats(serveUrl, chats); }, [serveUrl, chats, loading]);
  const [switching, setSwitching] = useState(false);
  const [error, setError] = useState("");
  const [actionError, setActionError] = useState("");
  const [query, setQuery] = useState("");
  const [showArchive, setShowArchive] = useState(false);
  const [archivedChats, setArchivedChats] = useState<ConversationSummary[]>([]);
  const [lastArchived, setLastArchived] = useState<ConversationSummary | null>(null);
  useEffect(() => {
    if (!lastArchived) return;
    const timeout = setTimeout(() => setLastArchived(null), 3000);
    return () => clearTimeout(timeout);
  }, [lastArchived]);
  const [deleteTarget, setDeleteTarget] = useState<ConversationSummary | null>(null);
  const [deleteError, setDeleteError] = useState("");
  const mutation = useRef(0);
  const selectionRef = useRef({activeId, onSelect});
  useEffect(() => { selectionRef.current = {activeId, onSelect}; }, [activeId, onSelect]);
  const [retry, setRetry] = useState(0);
  const [sort, setSort] = useState<WorkflowSort>("recent");
  const names = useWorkflowNames(serveUrl);
  const namesRef = useRef(names);
  useEffect(() => { namesRef.current = names; }, [names]);
  const [editing, setEditing] = useState<string | null>(null);
  const [editedName, setEditedName] = useState("");
  const cancelRename = useRef(false);
  const migratedNames = useRef(new Set<string>());
  const displayName = (chat: ConversationSummary) => chat.workflow_name ?? names[chat.id]?.name ?? chat.title;
  const updatedAt = (chat: ConversationSummary) => Math.max(chat.updated_at, names[chat.id]?.updatedAt ?? 0);
  async function saveName(id: string) {
    if (readOnly || cancelRename.current) return;
    try { await saveWorkflowName(serveUrl, id, editedName); setEditing(null); setError(""); }
    catch (cause) { setError(cause instanceof Error ? cause.message : t("history.saveNameFailed")); }
  }

  // Only the narrow-screen drawer is modal. Desktop history stays beside the
  // conversation and never captures focus from the composer or topology.
  useEffect(() => {
    if (!mobile) return;
    const dialog = dialogRef.current;
    const opener = document.activeElement as HTMLElement | null;
    // `showModal` focuses the first focusable control inside, unless one is
    // marked `autofocus`: with New workflow disabled while the list loads,
    // that was the search box, and on a phone its keyboard covered half the
    // drawer. The drawer's content takes focus instead; Tab goes on from it.
    if (contentRef.current) contentRef.current.autofocus = true;
    dialog?.showModal();
    return () => {
      dialog?.close();
      opener?.focus();
    };
  }, [mobile]);

  // The sidebar stays mounted: update its title, count, ordering and selection
  // after chat-stream changes, including selections made in another tab.
  useEffect(() => {
    const abort = new AbortController();
    const refresh = () => {
      const version = mutation.current;
      void Promise.all([fetchConversations(serveUrl, abort.signal), showArchive ? fetchArchivedConversations(serveUrl, abort.signal) : Promise.resolve(null)]).then(([history, removed]) => {
        if (abort.signal.aborted || version !== mutation.current) return;
        if (removed) setArchivedChats(removed);
        const selection = selectionRef.current;
        if (history.removed_ids?.includes(selection.activeId)) {
          const next = history.conversations.find(chat => chat.id === history.active_id);
          if (next) selection.onSelect(next);
        }
        setChats(history.conversations);
        for (const chat of history.conversations) {
          const local = namesRef.current[chat.id];
          if (!readOnly && local && !chat.workflow_name && !migratedNames.current.has(chat.id)) {
            migratedNames.current.add(chat.id);
            void saveWorkflowName(serveUrl, chat.id, local.name).catch(() => migratedNames.current.delete(chat.id));
          }
        }
        setError("");
        setLoading(false);
      }).catch((cause) => {
        if (abort.signal.aborted) return;
        setError(describeError(cause));
        setLoading(false);
      });
    };
    const timer = setTimeout(refresh, 150);
    const poll = setInterval(refresh, 2000);
    return () => { clearTimeout(timer); clearInterval(poll); abort.abort(); };
  }, [serveUrl, revision, retry, showArchive, readOnly]);

  async function select(id?: string) {
    if (id === activeId) {
      if (mobile) onClose();
      return;
    }
    setError("");
    // A cached row may be for a workflow deleted since: drop it and say so.
    const gone = async () => {
      if (!id) return false;
      const history = await fetchConversations(serveUrl).catch(() => null);
      if (!history || history.conversations.some((chat) => chat.id === id)) return false;
      setChats(history.conversations);
      setLoading(false);
      setActionError(t("history.gone"));
      return true;
    };
    if (readOnly) {
      const conversation = chats.find((chat) => chat.id === id);
      if (conversation && (!loading || !await gone())) onSelect(conversation);
      return;
    }
    setSwitching(true);
    onSwitchingChange(true);
    try {
      const conversation = await selectConversation(serveUrl, id);
      setQuery("");
      setChats((current) => [conversation, ...current.filter((chat) => chat.id !== conversation.id)]);
      onSelect(conversation);
    } catch (cause) {
      if (!await gone()) setError(describeError(cause));
    } finally {
      setSwitching(false);
      onSwitchingChange(false);
    }
  }

  async function archiveOrRestore(chat: ConversationSummary, removed: boolean) {
    if (readOnly) return;
    mutation.current++;
    setSwitching(true);
    setActionError("");
    try {
      const history = await setConversationArchived(serveUrl, chat.id, removed);
      setChats(history.conversations);
      setArchivedChats(current => removed ? [chat, ...current.filter(value => value.id !== chat.id)] : current.filter(value => value.id !== chat.id));
      setLastArchived(removed ? chat : null);
      if (removed && chat.id === activeId) {
        const next = history.conversations.find(value => value.id === history.active_id)!;
        onSelect(next);
      }
      setRetry(current => current + 1);
    } catch (cause) {
      setActionError(cause instanceof Error ? cause.message : String(cause));
    } finally { mutation.current++; setSwitching(false); }
  }

  async function permanentlyDelete(chat: ConversationSummary) {
    if (readOnly) return;
    mutation.current++;
    setSwitching(true);
    setDeleteError("");
    try {
      await deleteConversation(serveUrl, chat.id);
      forgetWorkflowCache(serveUrl, chat.id);
      setArchivedChats(current => current.filter(value => value.id !== chat.id));
      setLastArchived(current => current?.id === chat.id ? null : current);
      setDeleteTarget(null);
      setRetry(current => current + 1);
    } catch (cause) {
      setDeleteError(cause instanceof Error ? cause.message : String(cause));
    } finally { mutation.current++; setSwitching(false); }
  }

  // Pinned above the list: never searched, sorted, archived or renamed.
  const mainChat = chats.find((chat) => chat.main);
  const visible = (showArchive ? archivedChats : chats.filter((chat) => !chat.main)).filter((chat) => `${displayName(chat)} ${chat.run?.team ?? ""}`.toLowerCase().includes(query.toLowerCase())).sort((a, b) => {
    const byName = () => displayName(a).localeCompare(displayName(b), undefined, { sensitivity: "base", numeric: true });
    if (sort === "name") return byName() || updatedAt(b) - updatedAt(a);
    if (sort === "status") {
      const priority = workflowStatusPriority(a) - workflowStatusPriority(b);
      if (priority) return priority;
    }
    return updatedAt(b) - updatedAt(a) || byName();
  });
  // Folded: the divider's handle beside the conversation is the way back.
  if (collapsed) return null;
  const content = <>
    {deleteTarget ? <DeleteWorkflowDialog name={displayName(deleteTarget)} busy={switching} error={deleteError} onCancel={() => setDeleteTarget(null)} onConfirm={() => void permanentlyDelete(deleteTarget)} /> : null}
    <header>
      <div className="brand-lockup"><OmarLogo /><strong>OMAR</strong></div>
    </header>
    <div className="sidebar-heading">
      <h2 id="chat-history-title">{t("history.title")}</h2>
    </div>
    {/* One grid, one gap: New workflow, main chat and search sit equally apart, with or without the main chat. */}
    <div className="history-actions">
      {readOnly ? null : <button className="new-workflow" type="button" disabled={switching} onClick={() => void select()}><span className="new-icon"><WorkflowIcon name="plus" size={15} /></span>{t("history.new")}</button>}
      {mainChat ? <nav className="main-chat" aria-label={t("history.main")}>
        <button className="main-chat-select" type="button" disabled={switching} aria-current={mainChat.id === activeId ? "true" : undefined} onClick={() => void select(mainChat.id)}>
          <span className="main-chat-text"><strong>{t("history.main")}</strong><small>{mainChat.busy ? t("history.thinking") : mainChat.awaiting_input ? t("history.inputNeeded") : t("history.mainDescription")}</small></span>
        </button>
      </nav> : null}
      <label className="workflow-search"><WorkflowIcon name="search" size={15} /><input aria-label={t("history.search")} placeholder={t("history.searchPlaceholder")} value={query} onChange={(event) => setQuery(event.target.value)} /></label>
    </div>
    <div className="history-label"><span>{showArchive ? t("history.archiveHeading") : sort === "recent" ? t("history.recentHeading") : sort === "name" ? t("history.nameHeading") : t("history.statusHeading")}</span><div className="history-view-actions">
      <button type="button" className="history-archive-toggle" aria-label={showArchive ? t("history.back") : t("history.archive")} title={showArchive ? t("history.back") : t("history.archive")} onClick={() => { setShowArchive(value => !value); setQuery(""); setError(""); }}><WorkflowIcon name={showArchive ? "back" : "archive"} size={16} /></button>
      {!showArchive ? <WorkflowSortMenu value={sort} onChange={setSort} /> : null}
    </div></div>
    {lastArchived ? <div className="history-undo" role="status"><span>{t("history.archived")}</span><button type="button" disabled={readOnly || switching} onClick={() => void archiveOrRestore(lastArchived, false)}>{t("history.undo")}</button></div> : null}
    {(error && !offline) || actionError ? <div className="history-error"><p role="alert">{actionError || (error.startsWith("Can't reach") ? t("history.loadFailed") : error)}</p><button type="button" onClick={() => { setActionError(""); setRetry((current) => current + 1); }}>{t("common.retry")}</button></div> : null}
    <ul aria-label={showArchive ? t("history.archive") : t("history.saved")} aria-busy={loading || switching} className={offline ? "stale" : undefined}>
      {visible.map((chat) => (
        <li key={chat.id} className="workflow-row">
          {showArchive ? <div className="archived-workflow"><span className="workflow-title">{displayName(chat)}</span><small>{t("history.savedWorkflow", { count: chat.message_count })}</small><div className="archived-workflow-actions"><button type="button" disabled={readOnly || switching} onClick={() => void archiveOrRestore(chat, false)}>{t("history.restore")}</button><button type="button" className="workflow-delete" aria-label={t("history.deleteLabel")} title={t("history.deleteTitle", { name: displayName(chat) })} disabled={readOnly || switching} onClick={() => { setDeleteError(""); setDeleteTarget(chat); }}><WorkflowIcon name="trash" size={16} /></button></div></div> : <>
          <button className="workflow-select" type="button" disabled={switching} aria-current={chat.id === activeId ? "true" : undefined} aria-keyshortcuts="F2" onKeyDown={(event) => { if (event.key === "F2") { event.preventDefault(); cancelRename.current = false; setEditedName(displayName(chat)); setEditing(chat.id); } }} onClick={() => void select(chat.id)}>
            <span className="workflow-name"><span className="workflow-title" title={t("history.renameHint", { name: displayName(chat) })} onDoubleClick={(event) => { if (readOnly) return; event.preventDefault(); event.stopPropagation(); cancelRename.current = false; setEditedName(displayName(chat)); setEditing(chat.id); }}>{displayName(chat)}</span>{chat.id === activeId ? <WorkflowIcon name="chevron" size={14} /> : null}</span>
            <span className="workflow-description">{chat.run?.team ?? (chat.message_count ? t("history.messageCount", { count: chat.message_count }) : t("history.describe"))}</span>
            <span className="workflow-meta"><small className={`workflow-status status-${workflowStatus(chat).toLowerCase().replace(" ", "-")}`}><i />{workflowStatusLabel(chat, t)}</small><time dateTime={new Date(updatedAt(chat)).toISOString()}>{new Date(updatedAt(chat)).toLocaleDateString(undefined, { month: "short", day: "numeric" })}</time>{chat.busy && chat.run ? <small>{t("history.thinking")}</small> : null}</span>
          </button>
          <button type="button" className="workflow-archive" aria-label={t("history.archiveLabel")} title={archiveReasonLabel(chat, t) || t("history.archiveTitle", { name: displayName(chat) })} disabled={readOnly || switching || !!archiveReasonLabel(chat, t)} onClick={() => void archiveOrRestore(chat, true)}><WorkflowIcon name="archive" size={16} /></button>
          {editing === chat.id ? <input className="workflow-rename" aria-label={t("history.nameLabel")} maxLength={120} value={editedName} autoFocus onFocus={(event) => event.target.select()} onChange={(event) => setEditedName(event.target.value)} onBlur={() => void saveName(chat.id)} onKeyDown={(event) => {
            if (event.key === "Escape") { event.preventDefault(); cancelRename.current = true; setEditing(null); }
            if (event.key === "Enter") { event.preventDefault(); void saveName(chat.id); }
          }} /> : null}
          </>}
        </li>
      ))}
    </ul>
    {loading ? <p role="status" className={visible.length ? "history-updating" : undefined}>{visible.length ? t("history.updating") : t("history.loading")}</p> : visible.length === 0 && !error ? <p>{showArchive ? t("history.noArchived") : t("history.none")}</p> : null}
  </>;
  return mobile ? (
    <dialog id="chat-history" ref={dialogRef} className="chat-history history-drawer" aria-label={t("history.label")} onCancel={onClose} onClick={(event) => { if (event.target === event.currentTarget) onClose(); }}>
      <div ref={contentRef} className="history-content" tabIndex={-1}>{content}</div>
    </dialog>
  ) : (
    <aside id="chat-history" className="chat-history" aria-label={t("history.label")}>{content}</aside>
  );
}

/** The sidebar presents the runtime's actual state, including completed runs. */
function workflowStatus(chat: ConversationSummary): string {
  if (chat.run) return (chat.run.status.charAt(0).toUpperCase() + chat.run.status.slice(1)).replace("_", " ");
  if (chat.busy) return "Thinking";
  return chat.awaiting_input ? "Input needed" : "Draft";
}

/** `workflowStatus` as shown, in this browser's language. */
function workflowStatusLabel(chat: ConversationSummary, t: Translate): string {
  // A status this build has no word for, from a newer runtime, shows as it is.
  if (chat.run) {
    const key = `runStatus.${chat.run.status}`;
    return isMessageKey(key) ? t(key) : workflowStatus(chat);
  }
  if (chat.busy) return t("history.thinking");
  return chat.awaiting_input ? t("history.inputNeeded") : t("history.draft");
}

function workflowStatusPriority(chat: ConversationSummary): number {
  switch (workflowStatus(chat).toLowerCase()) {
    // Active work stays at the top, including startup and assistant activity.
    case "running": case "starting": case "thinking": return 0;
    case "failed": case "input needed": return 1;
    case "draft": return 2;
    case "paused": return 3;
    default: return 4;
  }
}

function archiveReasonLabel(chat: ConversationSummary, t: Translate): string | null {
  if (chat.busy) return t("history.busyArchive");
  if (chat.run && ["starting", "running", "stopping", "pausing", "paused"].includes(chat.run.status)) return t("history.stopArchive");
  return null;
}

function DeleteWorkflowDialog({ name, busy, error, onCancel, onConfirm }: {
  name: string; busy: boolean; error: string; onCancel: () => void; onConfirm: () => void;
}) {
  const t = useT();
  const dialog = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    const element = dialog.current;
    const opener = document.activeElement as HTMLElement | null;
    element?.showModal();
    return () => { element?.close(); opener?.focus(); };
  }, []);
  return <dialog ref={dialog} className="delete-workflow-dialog" aria-labelledby="delete-workflow-title" aria-describedby="delete-workflow-description" onCancel={event => { event.preventDefault(); event.stopPropagation(); if (!busy) onCancel(); }}>
    <h2 id="delete-workflow-title">{t("history.deleteQuestion")}</h2>
    <p id="delete-workflow-description">{t("history.deleteBefore")} <strong>{name}</strong> {t("history.deleteAfter")}</p>
    <p className="delete-workflow-note">{t("history.deleteNote")}</p>
    {error ? <p role="alert">{error}</p> : null}
    <div className="delete-workflow-actions"><button type="button" autoFocus disabled={busy} onClick={onCancel}>{t("common.cancel")}</button><button type="button" className="confirm-workflow-delete" disabled={busy} onClick={onConfirm}>{busy ? t("history.deleting") : t("history.deletePermanently")}</button></div>
  </dialog>;
}
