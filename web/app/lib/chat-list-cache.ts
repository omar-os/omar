import type { ConversationSummary } from "./protocol";

/** Newest first; older workflows still load from the server. */
const LIMIT = 100;
const memory = new Map<string, ConversationSummary[]>();
const key = (base: string) => `omar:chat-list:${base.replace(/\/$/, "")}`;

/** The last workflow list `base` sent, drawn at once while a fresh one loads.
    Memory first, then localStorage so it survives a reload. */
export function cachedChats(base: string): ConversationSummary[] | null {
  const hit = memory.get(base);
  if (hit) return hit;
  try {
    const saved: unknown = JSON.parse(localStorage.getItem(key(base)) ?? "null");
    if (!Array.isArray(saved) || !saved.every(valid)) return null;
    memory.set(base, saved);
    return saved;
  } catch { return null; }
}

/** Keeps only what a list row renders: no messages, run outputs or state.
    The main chat is kept first, however old. */
export function cacheChats(base: string, chats: ConversationSummary[]) {
  const kept = [...chats].sort((a, b) => Number(!!b.main) - Number(!!a.main) || b.updated_at - a.updated_at).slice(0, LIMIT).map((chat): ConversationSummary => ({
    id: chat.id, title: chat.title, main: !!chat.main, created_at: chat.created_at, updated_at: chat.updated_at,
    message_count: chat.message_count, ea_id: chat.ea_id, workflow_name: chat.workflow_name,
    busy: chat.busy, awaiting_input: chat.awaiting_input,
    run: chat.run && {
      run_id: chat.run.run_id, team: chat.run.team, status: chat.run.status, diagram_address: null,
      started_at: chat.run.started_at, activity_at: chat.run.activity_at, finished_at: chat.run.finished_at, error: null,
    },
  }));
  memory.set(base, kept);
  try { localStorage.setItem(key(base), JSON.stringify(kept)); } catch { /* Memory alone still spares the next open. */ }
}

function valid(chat: unknown): chat is ConversationSummary {
  const value = chat as ConversationSummary | null;
  return typeof value?.id === "string" && typeof value.title === "string" && typeof value.updated_at === "number" && typeof value.message_count === "number";
}
