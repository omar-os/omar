"use client";

import { useEffect, useRef, useState, type CSSProperties } from "react";
import { backendLabel } from "./backend-menu";
import { agentState, formatAge, type ChatAgent } from "./lib/agents";
import { useT } from "./lib/i18n";
import { fetchChatAgents } from "./lib/runtime-client";
import { WorkflowIcon } from "./workflow-icon";

/** How often the list is asked for while the page is shown. */
const POLL_MS = 5000;

/**
 * The worker agents this chat's OMAR agent spawned. They run in tmux, not as
 * the backend's own subagents, so nothing else in the page shows them: this
 * lists each with what it is doing, and Attach opens its terminal. Read-only
 * otherwise; nothing here spawns or stops one.
 */
export function AgentsPanel({
  serveUrl,
  live,
  disabled,
  onAttach,
}: {
  serveUrl: string;
  live: boolean;
  disabled?: boolean;
  onAttach: (agent: string) => void;
}) {
  const t = useT();
  const [agents, setAgents] = useState<ChatAgent[] | null>(null);
  const [open, setOpen] = useState(false);
  const [now, setNow] = useState(() => Date.now());
  // The room above the button, which the popover opens into.
  const [room, setRoom] = useState<number | undefined>(undefined);
  const rootRef = useRef<HTMLDivElement | null>(null);

  // Polled like the blocked notices: only while the runtime answers and the
  // page is shown. A runtime without the endpoint (404) is not asked again.
  useEffect(() => {
    if (!live) return;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const poll = async () => {
      if (document.visibilityState !== "hidden") {
        const next = await fetchChatAgents(serveUrl).catch(() => undefined);
        if (cancelled) return;
        if (next === null) return setAgents(null);
        if (next) {
          setNow(Date.now());
          setAgents((current) => (JSON.stringify(current) === JSON.stringify(next) ? current : next));
        }
      }
      timer = setTimeout(() => void poll(), POLL_MS);
    };
    void poll();
    return () => {
      cancelled = true;
      clearTimeout(timer);
      // Another chat's runtime: its agents are not this one's.
      setAgents(null);
    };
  }, [serveUrl, live]);

  useEffect(() => {
    if (!open) return;
    // Pointer, not mouse: iOS sends no mousedown for a tap on plain text.
    const dismiss = (event: PointerEvent) => {
      if (!rootRef.current?.contains(event.target as Node)) setOpen(false);
    };
    const escape = (event: KeyboardEvent) => {
      if (event.key === "Escape") setOpen(false);
    };
    window.addEventListener("pointerdown", dismiss);
    window.addEventListener("keydown", escape);
    return () => {
      window.removeEventListener("pointerdown", dismiss);
      window.removeEventListener("keydown", escape);
    };
  }, [open]);

  const count = agents?.length ?? 0;
  const waiting = agents?.some((agent) => agentState(agent) === "blocked_on_prompt") ?? false;
  const label = count ? t(waiting ? "agents.labelWaiting" : "agents.label", { count }) : t("agents.title");

  return (
    <div className="agents-menu" ref={rootRef}>
      <button
        type="button"
        className="terminal-button agents-trigger"
        onClick={(event) => {
          // Measured from what the popover hangs off: the button, or on a
          // phone the whole composer.
          const anchor = event.currentTarget.offsetParent ?? event.currentTarget;
          setRoom(anchor.getBoundingClientRect().top - 16);
          setOpen(!open);
        }}
        disabled={disabled || !live}
        aria-haspopup="dialog"
        aria-expanded={open}
        aria-label={label}
        title={label}
      >
        <WorkflowIcon name="agents" size={18} />
        {count ? (
          <span className={`agents-badge${waiting ? " needs-you" : ""}`} aria-hidden="true">
            {count}
          </span>
        ) : null}
      </button>
      {open ? (
        <div className="agents-popover" role="dialog" aria-label={t("agents.title")} style={room ? ({ "--room": `${room}px` } as CSSProperties) : undefined}>
          <header>
            <strong>{t("agents.title")}</strong>
            <span>{t("agents.subtitle")}</span>
            <button type="button" className="agents-close" aria-label={t("agents.close")} title={t("common.close")} onClick={() => setOpen(false)}>
              ×
            </button>
          </header>
          {agents === null ? (
            <p className="agents-empty">{t("agents.unlisted")}</p>
          ) : count === 0 ? (
            <p className="agents-empty">{t("agents.none")}</p>
          ) : (
            <ul>
              {agents.map((agent) => {
                const state = agentState(agent);
                return (
                  <li key={agent.name} className="agent-row" data-state={state} aria-label={agent.name}>
                    <div className="agent-row-head">
                      <i aria-hidden="true" />
                      <strong title={agent.name}>{agent.name}</strong>
                      <span className="agent-state">{t(`agents.state.${state}` as const)}</span>
                      {agent.started ? (
                        <span className="agent-age" title={new Date(agent.started * 1000).toLocaleString()}>
                          {formatAge(now - agent.started * 1000)}
                        </span>
                      ) : null}
                      <button
                        type="button"
                        aria-label={t("common.attachTo", { name: agent.name })}
                        onClick={() => {
                          setOpen(false);
                          onAttach(agent.name);
                        }}
                      >
                        {t("common.attach")}
                      </button>
                    </div>
                    <div className="agent-meta">
                      {[
                        agent.backend ? backendLabel(agent.backend) : null,
                        agent.project ? agent.project.name ?? t("agents.project", { id: agent.project.id }) : null,
                        agent.parent ? t("agents.via", { parent: agent.parent }) : null,
                      ]
                        .filter(Boolean)
                        .join(" · ")}
                    </div>
                    {agent.task ? (
                      <p className="agent-task" title={agent.task}>
                        {agent.task}
                      </p>
                    ) : null}
                    {agent.last_output ? (
                      <code className="agent-output" title={agent.last_output}>
                        {agent.last_output}
                      </code>
                    ) : null}
                  </li>
                );
              })}
            </ul>
          )}
        </div>
      ) : null}
    </div>
  );
}
