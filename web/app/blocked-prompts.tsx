"use client";

import { useEffect, useState } from "react";
import { formatAge, trackBlocked } from "./lib/agents";
import { useT } from "./lib/i18n";
import { ASSISTANT, type BlockedAgent } from "./lib/runtime-client";

/** How often "waiting 3m" moves on. */
const TICK_MS = 15_000;

/**
 * Agents stopped on a prompt in their terminal, such as a sign-in, update or
 * approval dialog OMAR cannot answer for them. Nothing moves until the
 * operator does, so each says it waits and opens the terminal to answer.
 *
 * It sits above the composer, so it stays small: the assistant, which blocks
 * the chat itself, gets one line; the agents share one more, which expands to
 * a line each. A screen is shown only when asked for, and the whole is capped
 * and scrolls, so the conversation stays in view however many wait.
 */
export function BlockedPrompts({
  blocked,
  onAttach,
  onDismiss,
}: {
  blocked: BlockedAgent[];
  /** Absent on a view-only port, where the terminal takes no keystrokes. */
  onAttach?: (agent: string) => void;
  /** Tells the runtime, so the notice clears for everyone. Absent on a
   * view-only port, where a dismissal is this page's alone. */
  onDismiss?: (agent: string) => void;
}) {
  const t = useT();
  const [now, setNow] = useState(() => Date.now());
  const [tracked, setTracked] = useState(() => ({
    since: new Map<string, number>(),
    dismissed: new Set<string>(),
  }));
  const [open, setOpen] = useState(false);
  const [screens, setScreens] = useState<Set<string>>(() => new Set());

  // A block first seen now starts its clock; one that ended frees its dismissal.
  useEffect(() => {
    const at = Date.now();
    // eslint-disable-next-line react-hooks/set-state-in-effect -- derived from a poll, not from render
    setNow(at);
    setTracked((current) => trackBlocked(current, blocked.map((item) => item.agent), at));
  }, [blocked]);

  useEffect(() => {
    if (blocked.length === 0) return;
    const timer = setInterval(() => setNow(Date.now()), TICK_MS);
    return () => clearInterval(timer);
  }, [blocked.length]);

  const shown = blocked.filter((item) => !tracked.dismissed.has(item.agent));
  const assistant = shown.find((item) => item.agent === ASSISTANT);
  const agents = shown.filter((item) => item.agent !== ASSISTANT);
  // Gone and back is a new notice, which starts collapsed.
  if (open && agents.length === 0) setOpen(false);
  if (!assistant && agents.length === 0) return null;

  const toggleScreen = (agent: string) =>
    setScreens((current) => {
      const next = new Set(current);
      if (!next.delete(agent)) next.add(agent);
      return next;
    });
  const dismiss = (agent: string) => {
    setTracked((current) => ({ ...current, dismissed: new Set(current.dismissed).add(agent) }));
    onDismiss?.(agent);
  };

  const row = ({ agent, prompt }: BlockedAgent) => {
    const name = agent === ASSISTANT ? t("blocked.assistant") : agent;
    const since = tracked.since.get(agent);
    const screen = screens.has(agent);
    return (
      <div className="blocked-row">
        <div className="blocked-line">
          <i aria-hidden="true" />
          {/* The screen on hover too, for a glance without opening it. */}
          <strong title={prompt}>{agent === ASSISTANT ? t("blocked.assistantWaiting") : name}</strong>
          {/* The runtime records no start, so this counts from when the page saw it. */}
          {since !== undefined ? <span className="blocked-since" title={t("blocked.since")}>{formatAge(now - since)}</span> : null}
          <button type="button" aria-expanded={screen} aria-label={t(screen ? "blocked.hideScreen" : "blocked.showScreen", { name })} onClick={() => toggleScreen(agent)}>
            {t("blocked.screen")}
          </button>
          {onAttach ? (
            <button type="button" aria-label={t("common.attachTo", { name })} onClick={() => onAttach(agent)}>{t("common.attach")}</button>
          ) : null}
          <button type="button" className="blocked-dismiss" aria-label={t("blocked.dismissName", { name })} title={t("blocked.dismissHint")} onClick={() => dismiss(agent)}>×</button>
        </div>
        {screen ? <pre>{prompt}</pre> : null}
      </div>
    );
  };

  return (
    <div className="blocked-prompts">
      {assistant ? (
        <section className="blocked-prompt" role="alert" aria-label={t("blocked.assistantWaiting")}>
          {row(assistant)}
        </section>
      ) : null}
      {agents.length > 0 ? (
        <section className="blocked-prompt" role="status" aria-label={t("blocked.agentsWaiting")}>
          <button type="button" className="blocked-toggle" aria-expanded={open} onClick={() => setOpen(!open)}>
            <strong>
              {agents.length === 1 ? t("blocked.oneAgent") : t("blocked.manyAgents", { count: agents.length })}
            </strong>
            <span aria-hidden="true">{open ? "▾" : "▸"}</span>
          </button>
          {open ? (
            <ul className="blocked-list">
              {agents.map((item) => (
                <li key={item.agent} aria-label={t("blocked.agentWaiting", { name: item.agent })}>
                  {row(item)}
                </li>
              ))}
            </ul>
          ) : null}
        </section>
      ) : null}
    </div>
  );
}
