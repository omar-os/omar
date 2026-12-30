"use client";

import { useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type FormEvent } from "react";
import Markdown from "react-markdown";
import remarkGfm from "remark-gfm";
import {
  diffStats,
  foldRecords,
  mergeRecords,
  parseRecord,
  toolSummary,
  usageLine,
  type AgentItem,
  type AgentRecord,
  type AgentStatus,
  type AgentUsage,
} from "./lib/agent-events";
import {
  agentEventsBase,
  keepOpen,
  answerApproval,
  ASSISTANT,
  describeError,
  fetchAgentEvents,
  followAssistant,
  interruptAgent,
  steerAgent,
} from "./lib/runtime-client";
import { whileVisible } from "./lib/while-visible";
import { enterSends, TOUCH_TYPING } from "./lib/composer";
import { MessageLink } from "./chat-message";
import { useMediaQuery } from "./chat-history";
import { tr, useT, type MessageKey } from "./lib/i18n";

/** Records the first page of history holds, and each older page. */
const PAGE = 100;
/** Live records are applied together at most this often, so a stream of deltas does not render per fragment. */
const BATCH_MS = 50;

/**
 * An agent's event log, paged and tailed: the newest page of history, then
 * the live stream after it, and older pages on request. `available` is false
 * where the runtime keeps no log for it (an older runtime, or an agent not run
 * under OMAR's protocol runner and so never written one).
 */
export function useAgentEvents(serveUrl: string, agent: string, enabled: boolean) {
  const [records, setRecords] = useState<AgentRecord[]>([]);
  const [more, setMore] = useState(false);
  const [available, setAvailable] = useState<boolean | null>(null);
  const [loadingOlder, setLoadingOlder] = useState(false);
  const recordsRef = useRef(records);
  useEffect(() => {
    recordsRef.current = records;
  });

  useEffect(() => {
    if (!enabled) return;
    let cancelled = false;
    let stop: (() => void) | null = null;
    let timer: ReturnType<typeof setTimeout> | undefined;
    let buffer: AgentRecord[] = [];
    const flush = () => {
      timer = undefined;
      const batch = buffer;
      buffer = [];
      setRecords((current) => mergeRecords(current, batch));
    };
    void (async () => {
      const page = await fetchAgentEvents(serveUrl, agent, { limit: PAGE }).catch(() => undefined);
      if (cancelled) return;
      if (page === null) {
        setAvailable(false);
        return;
      }
      setAvailable(true);
      setRecords(mergeRecords([], page?.events ?? []));
      setMore(page?.more ?? false);
      // Without a page, only what happens from now on: `after=0` would replay
      // the whole log.
      let last = page ? (page.events.at(-1)?.seq ?? 0) : undefined;
      const receive = (data: string) => {
        let record: AgentRecord | null = null;
        try {
          record = parseRecord(JSON.parse(data));
        } catch {
          return;
        }
        if (!record) return;
        last = Math.max(last ?? 0, record.seq);
        buffer.push(record);
        timer ??= setTimeout(flush, BATCH_MS);
      };
      // The assistant's records come on the chat stream the page holds anyway.
      if (agent === ASSISTANT) {
        stop = followAssistant(receive, last);
        return;
      }
      // Like the chat's own stream, a hidden tab gives its connection back;
      // on return it picks up after the last record it saw.
      // A dropped stream reopens in place, after the last record too.
      stop = whileVisible(() => keepOpen(
        () => `${agentEventsBase(serveUrl, agent)}/events/stream${last === undefined ? "" : `?after=${last}`}`,
        (source) => source.addEventListener("agent_event", (event) => receive((event as MessageEvent<string>).data)),
        () => {},
      ));
    })();
    return () => {
      cancelled = true;
      stop?.();
      clearTimeout(timer);
      setRecords([]);
      setMore(false);
      setAvailable(null);
    };
  }, [serveUrl, agent, enabled]);

  const loadingRef = useRef(false);
  const loadOlder = useCallback(async () => {
    const first = recordsRef.current[0]?.seq;
    if (loadingRef.current || first === undefined) return;
    loadingRef.current = true;
    setLoadingOlder(true);
    try {
      const page = await fetchAgentEvents(serveUrl, agent, { before: first, limit: PAGE });
      if (page) {
        setRecords((current) => mergeRecords(current, page.events));
        setMore(page.more);
      }
    } catch {
      // The next scroll asks again.
    } finally {
      loadingRef.current = false;
      setLoadingOlder(false);
    }
  }, [serveUrl, agent]);

  const folded = useMemo(() => foldRecords(records), [records]);
  return { ...folded, records, more, available, loadingOlder, loadOlder };
}

const STATE_LABELS: Record<string, MessageKey> = {
  busy: "agentChat.state.busy",
  idle: "agentChat.state.idle",
  blocked: "agentChat.state.blocked",
  error: "agentChat.state.error",
};

/** An agent's usage across its turns, from the ledger the chat's usage is read from, and its hover text. */
export type AgentTotal = { line: string; detail: string };

/** What the agent is doing, and what it has used: in all (`total`) where that is known, else in its last turn. */
export function AgentStatusLine({ status, usage, total }: { status: AgentStatus | null; usage: AgentUsage | null; total?: AgentTotal }) {
  const t = useT();
  const usageText = total ? [usage?.model, total.line].filter(Boolean).join(" · ") : usageLine(usage);
  if (!status && !usageText) return null;
  return (
    <p className="agent-status" data-state={status?.state ?? "idle"} role="status">
      {status ? (
        <>
          <i aria-hidden="true" />
          <strong>{STATE_LABELS[status.state] ? t(STATE_LABELS[status.state]) : status.state}</strong>
          {status.detail ? <span className="agent-status-detail">{status.detail}</span> : null}
        </>
      ) : null}
      {usageText ? <span className="agent-usage" title={total?.detail}>{usageText}</span> : null}
    </p>
  );
}

function inputText(name: string, input: unknown): string {
  const command = (input as { command?: unknown } | null)?.command;
  if (typeof command === "string") return `$ ${command}`;
  if (Array.isArray(command) && command.every((part) => typeof part === "string")) return `$ ${command.join(" ")}`;
  return typeof input === "string" ? input : JSON.stringify(input, null, 2);
}

function ToolCard({ item, settled }: { item: Extract<AgentItem, { type: "tool" }>; settled: boolean }) {
  const t = useT();
  const summary = toolSummary(item.name, item.input);
  const result = item.result;
  // A call the turn ended without answering (interrupted, say) is not still running.
  const state = !result ? (settled ? "unanswered" : "running") : result.error || (result.exit_code ?? 0) !== 0 ? "failed" : "done";
  const badge = !result
    ? settled ? t("agentChat.noResult") : t("agentChat.running")
    : result.exit_code !== undefined
      ? t("agentChat.exit", { code: result.exit_code })
      : result.error
        ? t("agentChat.error")
        : t("agentChat.done");
  const output = result ? result.output : item.output;
  return (
    <details className="agent-card agent-tool" data-state={state}>
      <summary>
        <span className="agent-tool-name">{item.name}</span>
        {summary ? <code className="agent-tool-summary" title={summary}>{summary}</code> : null}
        <span className={`agent-badge ${state}`}>{badge}</span>
      </summary>
      <div className="agent-card-body">
        <span className="agent-card-label">{t("agentChat.input")}</span>
        <pre className="agent-pre">{inputText(item.name, item.input)}</pre>
        {output || result ? (
          <>
            <span className="agent-card-label">{t("agentChat.output")}</span>
            <pre className="agent-pre">{output || t("agentChat.noOutput")}</pre>
          </>
        ) : null}
        {result?.truncated ? <p className="agent-note">{t("agentChat.outputTruncated")}</p> : null}
      </div>
    </details>
  );
}

function lineClass(line: string): string | undefined {
  if (line.startsWith("+++") || line.startsWith("---")) return "diff-file";
  if (line.startsWith("@@")) return "diff-hunk";
  if (line.startsWith("+")) return "diff-add";
  if (line.startsWith("-")) return "diff-del";
  return undefined;
}

function DiffCard({ item }: { item: Extract<AgentItem, { type: "file_change" }> }) {
  const t = useT();
  const { added, removed } = diffStats(item.diff);
  return (
    <details className="agent-card agent-diff">
      <summary>
        <span className="agent-tool-name">{t("agentChat.edited")}</span>
        <code className="agent-tool-summary" title={item.path}>{item.path}</code>
        <span className="diff-stat">
          <span className="diff-add">+{added}</span> <span className="diff-del">−{removed}</span>
        </span>
      </summary>
      <div className="agent-card-body">
        <pre className="agent-pre diff">
          {item.diff.split("\n").map((line, index) => (
            <span key={index} className={lineClass(line)}>
              {line}
              {"\n"}
            </span>
          ))}
        </pre>
        {item.truncated ? <p className="agent-note">{t("agentChat.diffTruncated")}</p> : null}
      </div>
    </details>
  );
}

function ApprovalCard({
  item,
  onAnswer,
}: {
  item: Extract<AgentItem, { type: "approval" }>;
  onAnswer?: (id: string, decision: "allow" | "deny") => Promise<void>;
}) {
  const t = useT();
  const [sending, setSending] = useState<"allow" | "deny" | null>(null);
  const [error, setError] = useState("");
  const summary = toolSummary(item.tool, item.input);
  const answer = async (decision: "allow" | "deny") => {
    if (!onAnswer) return;
    setSending(decision);
    setError("");
    try {
      await onAnswer(item.id, decision);
    } catch (cause) {
      setError(describeError(cause));
      setSending(null);
    }
  };
  const resolved = item.resolution;
  return (
    <div
      className="agent-card agent-approval"
      data-state={resolved ? resolved.decision : "pending"}
      role="group"
      aria-label={t("agentChat.approvalFor", { tool: item.tool })}
    >
      <div className="agent-approval-head">
        <strong>{resolved ? (resolved.decision === "allow" ? t("agentChat.allowed") : t("agentChat.denied")) : t("agentChat.approvalNeeded")}</strong>
        <span className="agent-tool-name">{item.tool}</span>
        {resolved ? <span className="agent-note">{t("agentChat.by", { who: resolved.by })}</span> : null}
      </div>
      {summary ? <code className="agent-tool-summary block">{summary}</code> : null}
      {item.reason ? <p className="agent-approval-reason">{item.reason}</p> : null}
      <details className="agent-approval-input">
        <summary>{t("agentChat.fullInput")}</summary>
        <pre className="agent-pre">{inputText(item.tool, item.input)}</pre>
      </details>
      {!resolved && onAnswer ? (
        <div className="agent-approval-actions">
          <button type="button" className="approve" disabled={sending !== null} onClick={() => void answer("allow")}>
            {sending === "allow" ? t("agentChat.approving") : t("agentChat.approve")}
          </button>
          <button type="button" className="deny" disabled={sending !== null} onClick={() => void answer("deny")}>
            {sending === "deny" ? t("agentChat.denying") : t("agentChat.deny")}
          </button>
        </div>
      ) : null}
      {error ? <p className="agent-error" role="alert">{error}</p> : null}
    </div>
  );
}

/**
 * An agent's items as its chat shows them: messages as markdown, tools and
 * diffs as cards that open, thinking open (its summary folds it), approvals
 * with their buttons when `onAnswer` is given.
 */
export function AgentItems({
  items,
  settled = false,
  onAnswer,
}: {
  items: readonly AgentItem[];
  /** The agent is not working, so a call without its result will not get one. */
  settled?: boolean;
  onAnswer?: (id: string, decision: "allow" | "deny") => Promise<void>;
}) {
  const t = useT();
  return (
    <>
      {items.map((item) => {
        const key = `${item.type}:${item.seq}`;
        switch (item.type) {
          case "user":
            return (
              <div key={key} className="agent-user" data-origin={item.origin}>
                <span className="agent-user-from">
                  {item.origin === "omar" ? "OMAR" : t("message.you")}
                  {item.origin === "steer" ? <span className="agent-badge">{t("agentChat.steered")}</span> : null}
                </span>
                <p>{item.text}</p>
              </div>
            );
          case "message":
            return (
              <div key={key} className="agent-message message-body" data-streaming={item.streaming || undefined}>
                <Markdown remarkPlugins={[remarkGfm]} components={{ a: MessageLink }}>{item.text}</Markdown>
              </div>
            );
          case "thinking":
            return (
              <details key={key} className="agent-card agent-thinking" open>
                <summary>
                  <span className="agent-tool-name">{item.streaming ? t("agentChat.thinking") : t("agentChat.thought")}</span>
                </summary>
                <div className="agent-card-body">
                  <p className="agent-thinking-text">{item.text}</p>
                </div>
              </details>
            );
          case "tool":
            return <ToolCard key={key} item={item} settled={settled} />;
          case "file_change":
            return <DiffCard key={key} item={item} />;
          case "approval":
            return <ApprovalCard key={key} item={item} onAnswer={onAnswer} />;
          case "error":
            return (
              <p key={key} className="agent-error">
                {item.message}
              </p>
            );
        }
      })}
    </>
  );
}

/** How near the bottom, in pixels, still counts as following the latest. */
const FOLLOW_SLACK = 80;

/**
 * An agent's chat, over the page (full screen on a phone): its event log
 * rendered with history paging on scroll-up, a composer that steers the
 * running turn or queues for the next, Stop and Esc to interrupt, and
 * approvals answered inline. A read-only view only watches.
 */
export function AgentChat({
  serveUrl,
  agent,
  total,
  readOnly = false,
  onClose,
}: {
  serveUrl: string;
  agent: string;
  total?: AgentTotal;
  readOnly?: boolean;
  onClose: () => void;
}) {
  const events = useAgentEvents(serveUrl, agent, true);
  const { items, status, usage, more, available, loadingOlder, loadOlder } = events;
  const busy = status?.state === "busy" || status?.state === "blocked";
  const touch = useMediaQuery(TOUCH_TYPING);
  const t = useT();
  const [text, setText] = useState("");
  const [note, setNote] = useState("");
  const [error, setError] = useState("");
  const [sending, setSending] = useState(false);
  const threadRef = useRef<HTMLDivElement | null>(null);
  const followRef = useRef(true);
  // The thread's height before older history went in above, to keep what is read in place.
  const prependRef = useRef<number | null>(null);

  useLayoutEffect(() => {
    const thread = threadRef.current;
    if (!thread) return;
    if (prependRef.current !== null) {
      thread.scrollTop += thread.scrollHeight - prependRef.current;
      prependRef.current = null;
    } else if (followRef.current) {
      thread.scrollTop = thread.scrollHeight;
    }
  }, [items]);

  const onScroll = () => {
    const thread = threadRef.current;
    if (!thread) return;
    followRef.current = thread.scrollHeight - thread.scrollTop - thread.clientHeight < FOLLOW_SLACK;
    if (thread.scrollTop < FOLLOW_SLACK && more && !loadingOlder) {
      prependRef.current = thread.scrollHeight;
      void loadOlder();
    }
  };

  const interrupt = useCallback(async () => {
    setError("");
    setNote(tr("agentChat.interrupting"));
    try {
      await interruptAgent(serveUrl, agent);
      setNote(tr("agentChat.interrupted"));
    } catch (cause) {
      setNote("");
      setError(describeError(cause));
    }
  }, [serveUrl, agent]);

  // Esc stops a running turn, as in Claude Code; with nothing running it closes.
  const escRef = useRef(() => {});
  useEffect(() => {
    escRef.current = () => {
      if (busy && !readOnly) void interrupt();
      else onClose();
    };
  });
  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented || event.isComposing) return;
      if (event.ctrlKey || event.metaKey || event.altKey || event.shiftKey) return;
      event.preventDefault();
      escRef.current();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, []);

  async function send(event: FormEvent) {
    event.preventDefault();
    const message = text.trim();
    if (!message || sending) return;
    setSending(true);
    setError("");
    try {
      const reply = await steerAgent(serveUrl, agent, message);
      setText("");
      followRef.current = true;
      setNote(
        reply.steered
          ? t("agentChat.steeredNote")
          : reply.unsupported
            ? t("agentChat.queuedUnsupported", { reason: reply.unsupported })
            : reply.queued
              ? t("agentChat.queuedNote")
              : t("agentChat.sent"),
      );
    } catch (cause) {
      setError(describeError(cause));
    } finally {
      setSending(false);
    }
  }

  const answer = useCallback(
    (id: string, decision: "allow" | "deny") => answerApproval(serveUrl, agent, id, decision),
    [serveUrl, agent],
  );

  return (
    <div
      className="agent-chat-overlay"
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <section className="agent-chat" role="dialog" aria-label={t("agentChat.chatWith", { agent })}>
        <header className="agent-chat-head">
          <h2 title={agent}>{agent}</h2>
          {busy && !readOnly ? (
            <button type="button" className="agent-stop" onClick={() => void interrupt()} aria-keyshortcuts="Escape" title={t("agentChat.stopHint")}>
              {t("agentChat.stop")}
            </button>
          ) : null}
          <button type="button" className="agent-close" onClick={onClose} aria-label={t("agentChat.close")} title={t("common.close")}>
            ×
          </button>
        </header>
        <AgentStatusLine status={status} usage={usage} total={total} />
        <div className="agent-chat-thread" ref={threadRef} onScroll={onScroll}>
          {more ? <p className="agent-note history-note">{loadingOlder ? t("agentChat.loadingOlder") : t("agentChat.scrollUp")}</p> : null}
          {available === false ? (
            <p className="agent-note">
              {t("agentChat.unavailable")}
            </p>
          ) : available && items.length === 0 ? (
            <p className="agent-note">{t("agentChat.nothingYet")}</p>
          ) : null}
          <AgentItems items={items} settled={status !== null && !busy} onAnswer={readOnly ? undefined : answer} />
        </div>
        {error ? <p className="agent-error" role="alert">{error}</p> : null}
        {!readOnly ? (
          <form className="agent-chat-composer" onSubmit={(event) => void send(event)}>
            <textarea
              value={text}
              onChange={(event) => setText(event.target.value)}
              onKeyDown={(event) => {
                if (!enterSends(event.nativeEvent, touch)) return;
                event.preventDefault();
                event.currentTarget.form?.requestSubmit();
              }}
              enterKeyHint={touch ? "enter" : "send"}
              placeholder={busy ? t("agentChat.steerPlaceholder") : t("agentChat.messagePlaceholder", { agent })}
              aria-label={t("agentChat.message", { agent })}
              rows={2}
            />
            <button type="submit" className="agent-send" disabled={sending || !text.trim()}>
              {t("agentChat.send")}
            </button>
          </form>
        ) : null}
        {note ? <p className="agent-note agent-chat-note" role="status">{note}</p> : null}
      </section>
    </div>
  );
}
