import type { DiagramReaction } from "./protocol";

export function quietStepText(attempts: Record<string, unknown>[], reaction: DiagramReaction) {
  if (reaction.status !== "running" || usageWait(attempts, reaction.name)) return null;
  const attempt = attempts.findLast((item) => {
    const served = (item.invocations as { reaction?: string; invocation_id?: number }[] | undefined)?.at(-1);
    return typeof item.quiet_seconds === "number" && served?.reaction === reaction.name
      && String(served.invocation_id) === reaction.invocation_id;
  });
  if (!attempt) return null;
  const seconds = Number(attempt.quiet_seconds);
  return `no activity for ${seconds >= 60 ? `${Math.floor(seconds / 60)} min` : `${seconds} s`}`;
}

export function restartText(count: number) {
  return { headline: `${count} restart${count === 1 ? "" : "s"}`, badge: `restarted ×${count}` };
}

/** Attempts arrive oldest first; updates replace the same attempt in place. */
export function restartRows(attempts: Record<string, unknown>[], reaction: string) {
  const served = (item: Record<string, unknown>) =>
    (item.invocations as { reaction?: string; invocation_id?: number }[] | undefined)?.filter((invocation) => invocation.reaction === reaction) ?? [];
  const task = attempts.flatMap(served).at(-1)?.invocation_id;
  return attempts.filter((item) => served(item).some((invocation) => invocation.invocation_id === task)).map((item, index) => {
    const retry = Number(item.retry) || 0;
    const parts = [`Attempt ${index + 1}`];
    if (retry) {
      parts.push(`retry ${retry} of 2`);
      parts.push(item.conversation_mode === "resumed native conversation" ? "resumed its conversation"
        : item.lifetime ? "new conversation" : "new conversation (earlier context unavailable)");
    }
    parts.push(item.outcome === "open" || item.outcome === "started" ? "in progress" : String(item.outcome));
    const reminded = (item.reminders as { reaction?: string; invocation_id?: number; task_id?: number }[] | undefined)?.some((reminder) => reminder.reaction === reaction && (reminder.invocation_id ?? reminder.task_id) === task) ?? false;
    if (reminded) {
      parts.push("reminded to finish");
    }
    const waits = item.usage_waits as { reaction: string; resets_at?: number; ended_at?: string }[] | undefined;
    const waiting = waits?.findLast((wait) => wait.reaction === reaction && !wait.ended_at);
    if (waiting) parts.push(usageWaitText(waiting));
    else if (waits?.length) parts.push("waited for usage limit");
    const reason = String(item.death_reason ?? "").replace(/^tmux pane exited or process tree gone.*$/, "worker process exited");
    const session = String(item.native_session_id ?? "");
    const timestamp = item.started_at ?? item.timestamp;
    const date = typeof timestamp === "number" ? new Date(timestamp * 1000) : typeof timestamp === "string" ? new Date(timestamp) : null;
    return {
      id: String(item.attempt_id),
      reminded,
      summary: parts.join(" · ") + (reason ? ` — ${reason}` : ""),
      session, time: date && Number.isFinite(date.valueOf()) ? date.toISOString() : null,
    };
  });
}

export function usageWait(attempts: Record<string, unknown>[], reaction: string) {
  const waits = attempts.flatMap((attempt) => (attempt.usage_waits as { reaction: string; resets_at?: number; ended_at?: string }[] | undefined) ?? []);
  return waits.findLast((wait) => wait.reaction === reaction && !wait.ended_at);
}

export function usageWaitText(wait: { resets_at?: number }) {
  return wait.resets_at ? `waiting for usage limit until ${new Date(wait.resets_at * 1000).toLocaleTimeString([], { hour: "2-digit", minute: "2-digit", hour12: false })}` : "waiting for usage limit; checking periodically";
}
