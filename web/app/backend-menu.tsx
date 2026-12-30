"use client";

import { useEffect, useRef, useState, type ReactNode } from "react";
import {
  fetchBackendStatus,
  fetchBackends,
  switchBackend,
  type BackendStatus,
} from "./lib/runtime-client";
import { WorkflowIcon } from "./workflow-icon";
import { useT, type Translate } from "./lib/i18n";

/** How each backend is written for a human. */
const LABELS: Record<string, string> = {
  claude: "Claude Code",
  codex: "Codex",
  cursor: "Cursor",
  opencode: "opencode",
  agy: "agy",
  pi: "pi",
};

export function backendLabel(backend: string): string {
  return LABELS[backend] ?? backend;
}

/** One line on how a backend is signed in, or what it still needs. */
function note(status: BackendStatus | undefined, t: Translate): ReactNode {
  switch (status?.status) {
    case "connected":
      return status.via ?? t("backend.signedIn");
    case "signed_out":
    case "not_installed": {
      const state =
        status.status === "signed_out" ? t("backend.notSignedIn") : t("backend.notInstalled");
      return status.login ? (
        <>
          {state} · {t("backend.run")} <code>{status.login}</code>
        </>
      ) : (
        state
      );
    }
    default:
      return null;
  }
}

/** Launching one that cannot sign in would only hang. */
function unusable(status: BackendStatus | undefined): boolean {
  return status?.status === "signed_out" || status?.status === "not_installed";
}

/**
 * Which backend the assistant runs on, and a way to change it.
 *
 * It opens upward because it lives at the bottom of the composer, and choosing
 * a different backend restarts the assistant — a backend is picked when the
 * process starts — so the change is confirmed rather than applied on a click.
 */
export function BackendMenu({
  serveUrl,
  live,
  onConnectMore,
  onSwitched,
  onRestart,
}: {
  serveUrl: string;
  live: boolean;
  /** Opens the Backends page, offered while some backend is not connected. */
  onConnectMore?: () => void;
  /** Called once the assistant has moved to another backend. */
  onSwitched?: () => void;
  /** Asks to restart the assistant on the backend it has. */
  onRestart?: () => void;
}) {
  const t = useT();
  const [current, setCurrent] = useState<string | null>(null);
  const [available, setAvailable] = useState<string[]>([]);
  const [open, setOpen] = useState(false);
  // The room above the button, which the menu opens into.
  const [room, setRoom] = useState(0);
  const [pending, setPending] = useState<string | null>(null);
  const [error, setError] = useState("");
  const [statuses, setStatuses] = useState<Record<string, BackendStatus>>({});
  // Nothing switches until status has answered: "unavailable" is a runtime
  // that predates the status endpoint, which still gets to switch; "failed"
  // is any other failure, which blocks switching until a retry answers.
  const [statusState, setStatusState] = useState<
    "loading" | "ready" | "unavailable" | "failed"
  >("loading");
  const [asked, setAsked] = useState(0);
  const rootRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    if (!live) return;
    let cancelled = false;
    fetchBackends(serveUrl)
      .then((backends) => {
        if (cancelled) return;
        setCurrent(backends.backend);
        setAvailable(backends.available);
      })
      // A runtime that predates this endpoint simply offers no choice.
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [serveUrl, live]);

  // Asked on load, so the menu opens on an answer, and again on each open,
  // quietly: the runtime answers from its cache, refreshed in the background,
  // and the menu keeps what it shows until a new answer replaces it.
  useEffect(() => {
    if (!live) return;
    let cancelled = false;
    fetchBackendStatus(serveUrl)
      .then((list) => {
        if (cancelled) return;
        // A runtime that predates this endpoint just shows no status.
        setStatuses(Object.fromEntries((list ?? []).map((s) => [s.name, s])));
        setStatusState(list ? "ready" : "unavailable");
      })
      .catch(() => {
        if (!cancelled) setStatusState("failed");
      });
    return () => {
      cancelled = true;
    };
  }, [serveUrl, live, open, asked]);

  /** Whether `backend` cannot be switched to as status stands. */
  function blocked(backend: string): boolean {
    return (
      statusState === "loading" ||
      statusState === "failed" ||
      unusable(statuses[backend])
    );
  }

  useEffect(() => {
    if (!open) return;
    const dismiss = (event: MouseEvent) => {
      if (!rootRef.current?.contains(event.target as Node)) {
        setOpen(false);
        setPending(null);
      }
    };
    window.addEventListener("mousedown", dismiss);
    return () => window.removeEventListener("mousedown", dismiss);
  }, [open]);

  async function choose(backend: string) {
    setError("");
    // Status may have changed since Restart was offered.
    if (blocked(backend)) {
      setPending(null);
      return;
    }
    try {
      await switchBackend(serveUrl, backend);
      setCurrent(backend);
      onSwitched?.();
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    }
    setPending(null);
    setOpen(false);
  }

  // Nothing to switch between: offline, a demo, or the list still loading.
  if (!live || available.length === 0) return null;

  return (
    <div className="backend-menu" ref={rootRef}>
      <button
        type="button"
        className="backend-trigger"
        aria-haspopup="menu"
        aria-expanded={open}
        aria-label={t("backend.assistantLabel", { name: current ? backendLabel(current) : t("backend.unknown") })}
        title={current ? backendLabel(current) : t("backend.assistant")}
        onClick={(event) => {
          // From what the menu hangs off, as the agents popover's is measured.
          const anchor = event.currentTarget.offsetParent ?? event.currentTarget;
          setRoom(anchor.getBoundingClientRect().top - 16);
          setOpen(!open);
        }}
      >
        <WorkflowIcon name="robot" size={18} />
        <span aria-hidden="true">{open ? "▾" : "▴"}</span>
      </button>

      {open ? (
        <div className="backend-options" role="menu" style={{ maxHeight: room }}>
          {pending ? (
            <div className="backend-confirm">
              {/* Worth saying plainly: the running assistant is discarded. */}
              <p>
                {t("backend.restartQuestion", { name: backendLabel(pending) })}
              </p>
              <span>
                <button
                  type="button"
                  disabled={blocked(pending)}
                  onClick={() => void choose(pending)}
                >
                  {t("backend.restart")}
                </button>
                <button type="button" onClick={() => setPending(null)}>
                  {t("common.cancel")}
                </button>
              </span>
            </div>
          ) : (
            <>
              {statusState === "failed" ? (
                <div className="backend-status-failed" role="alert">
                  {t("backend.checkFailed")}
                  <button
                    type="button"
                    onClick={() => {
                      setStatusState("loading");
                      setAsked((count) => count + 1);
                    }}
                  >
                    {t("common.retry")}
                  </button>
                </div>
              ) : null}
              {/* Only what can run is offered; the rest are connected on the
                  Backends page. Before the first answer only the current one
                  is, so nothing appears and vanishes; a runtime without
                  status lists every backend. */}
              {available
                .filter(
                  (backend) =>
                    backend === current ||
                    statusState === "unavailable" ||
                    statuses[backend]?.status === "connected",
                )
                .map((backend) => {
                  const status = statuses[backend];
                  return (
                    <button
                      key={backend}
                      type="button"
                      role="menuitem"
                      data-status={status?.status}
                      className={backend === current ? "current" : undefined}
                      disabled={blocked(backend) && backend !== current}
                      onClick={() =>
                        backend === current
                          ? setOpen(false)
                          : setPending(backend)
                      }
                    >
                      <span className="backend-name">
                        {backendLabel(backend)}
                        {status && note(status, t) ? (
                          <small className="backend-note">{note(status, t)}</small>
                        ) : null}
                      </span>
                      {backend === current ? (
                        <span aria-hidden="true">✓</span>
                      ) : null}
                    </button>
                  );
                })}
              {onRestart ? (
                <button
                  type="button"
                  role="menuitem"
                  className="backend-action"
                  onClick={() => {
                    setOpen(false);
                    onRestart();
                  }}
                >
                  {t("backend.restartAssistant")}
                </button>
              ) : null}
              {onConnectMore &&
              statusState === "ready" &&
              available.some(
                (backend) => statuses[backend]?.status !== "connected",
              ) ? (
                <button
                  type="button"
                  role="menuitem"
                  className="backend-action"
                  onClick={() => {
                    setOpen(false);
                    onConnectMore();
                  }}
                >
                  {t("backend.connectMore")}
                </button>
              ) : null}
            </>
          )}
        </div>
      ) : null}

      {error ? <span className="backend-error">{error}</span> : null}
    </div>
  );
}

/**
 * Said in the conversation when the assistant's CLI is not installed, so the
 * runtime could not start it: in its place, what to do. Asked again whenever
 * `asked` changes, e.g. once the Backends page closes or the backend changes.
 */
export function MissingBackend({
  serveUrl,
  live,
  asked,
  onOpenBackends,
}: {
  serveUrl: string;
  live: boolean;
  asked: number;
  onOpenBackends?: () => void;
}) {
  const t = useT();
  const [missing, setMissing] = useState<{
    backend: string | null;
    program: string;
  } | null>(null);

  useEffect(() => {
    if (!live) return;
    let cancelled = false;
    fetchBackends(serveUrl)
      .then((backends) => {
        if (cancelled) return;
        setMissing(
          backends.missing
            ? { backend: backends.backend, program: backends.missing }
            : null,
        );
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [serveUrl, live, asked]);

  if (!live || !missing) return null;
  return (
    <div className="backend-missing" role="alert">
      <p>
        <strong>
          {t("backend.missing", {
            name: missing.backend
              ? backendLabel(missing.backend)
              : missing.program,
          })}
        </strong>{" "}
        {t("backend.missingFix")}
      </p>
      {onOpenBackends ? (
        <button type="button" onClick={onOpenBackends}>
          {t("backend.openBackends")}
        </button>
      ) : null}
    </div>
  );
}
