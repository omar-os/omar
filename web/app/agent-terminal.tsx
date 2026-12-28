"use client";

import { useEffect, useRef, useState, type ReactNode } from "react";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";
import { ASSISTANT, terminalUrlFor } from "./lib/runtime-client";
import { copyText, isCopyChord, isMac, osc52Text } from "./lib/terminal-clipboard";
import { tr, useT } from "./lib/i18n";
import type { AgentTotal } from "./agent-chat";

/**
 * How long a width change waits for the drag to stop.
 *
 * VS Code uses the same hundred milliseconds for the same half of the problem
 * (`DebounceResizeXDelay`, terminalResizeDebouncer.ts).
 */
const SETTLE_MS = 100;

/** A viewer's text shrinks to fit the agent's window in the panel, this far. */
const MAX_FONT_PX = 15;
const MIN_FONT_PX = 6;

/** A live, fitted terminal. The daemon restores the original geometry after
 * the last web viewer detaches, provided no external client owns the window.
 * A read-only one is shown at the window's own size instead. */
export function AgentTerminal({
  serveUrl,
  agent,
  readOnly = false,
  url: socketUrl,
  title,
  note,
  total,
  onEnded,
  onClose,
}: {
  serveUrl: string;
  agent: string;
  /** A terminal that is not an agent's, such as a backend's sign-in. */
  url?: string;
  /** Its heading, when `url` is given. */
  title?: string;
  /** What the footer says in place of the agent's, when `url` is given. */
  note?: ReactNode;
  /** The agent's usage across its turns, where it is known. */
  total?: AgentTotal;
  /** A view drops whatever is sent, so nothing is; the window keeps its size. */
  readOnly?: boolean;
  /** Its session ended, as a sign-in's does when its command finishes. */
  onEnded?: () => void;
  onClose: () => void;
}) {
  const screenRef = useRef<HTMLDivElement | null>(null);
  const frameRef = useRef<HTMLDivElement | null>(null);
  // Read when the socket closes, so a new callback needs no new socket.
  const endedRef = useRef(onEnded);
  useEffect(() => {
    endedRef.current = onEnded;
  });
  const t = useT();
  const [error, setError] = useState("");
  const [size, setSize] = useState<{ cols: number; rows: number } | null>(null);
  // What the agent last copied, and whether the browser let it through.
  const [copied, setCopied] = useState<{ text: string; ok: boolean } | null>(null);
  // What the operator has selected in xterm.js itself, not through tmux.
  const [selection, setSelection] = useState("");

  useEffect(() => {
    const screen = screenRef.current;
    if (!screen) return;

    const terminal = new Terminal({
      convertEol: false,
      cursorBlink: !readOnly,
      disableStdin: readOnly,
      fontFamily: "ui-monospace, SFMono-Regular, Menlo, monospace",
      fontSize: MAX_FONT_PX,
      ...(readOnly ? { scrollback: 0 } : {}),
      theme: { background: "#0b0b0e", foreground: "#d8d5e0" },
      // tmux's mouse takes a plain drag. Shift-drag selects in xterm.js
      // instead; on a Mac that needs Option, which is off by default.
      macOptionClickForcesSelection: true,
    });
    const fit = new FitAddon();
    terminal.loadAddon(fit);
    terminal.open(screen);
    // An agent copies with OSC 52, which xterm.js ignores unless handled. The
    // daemon's tmux forwards it, and with tmux's mouse on, a drag-select
    // arrives this way too.
    const clipboard = terminal.parser.registerOscHandler(52, (data) => {
      const text = osc52Text(data);
      if (text) void copyText(text).then((ok) => setCopied({ text, ok }));
      return true;
    });
    const selecting = terminal.onSelectionChange(() =>
      setSelection(terminal.getSelection()),
    );
    // Cmd+C on a Mac, Ctrl+Shift+C elsewhere, copies xterm.js's selection.
    // xterm.js sends neither to the agent, and Chrome would take
    // Ctrl+Shift+C for its inspector. Ctrl+C still interrupts the agent.
    terminal.attachCustomKeyEventHandler((event) => {
      if (event.type !== "keydown" || !isCopyChord(event)) return true;
      event.preventDefault();
      const text = terminal.getSelection();
      if (text) void copyText(text).then((ok) => setCopied({ text, ok }));
      return false;
    });

    // Fit before any bytes arrive, and start the PTY at this same geometry.
    // Otherwise the first full redraw wraps in xterm's default 80x24 buffer.
    if (!readOnly) fit.fit();
    const url = new URL(socketUrl ?? terminalUrlFor(serveUrl, agent));
    if (!readOnly) {
      url.searchParams.set("cols", String(terminal.cols));
      url.searchParams.set("rows", String(terminal.rows));
    }
    const socket = new WebSocket(url);
    socket.binaryType = "arraybuffer";

    // The geometry the session was last asked for, so a drag that crosses no
    // character boundary asks for nothing.
    let asked = { cols: terminal.cols, rows: terminal.rows };
    let settle: ReturnType<typeof setTimeout> | null = null;
    let frame = 0;

    const tell = (cols: number, rows: number) => {
      if (socket.readyState !== WebSocket.OPEN) return;
      asked = { cols, rows };
      socket.send(JSON.stringify(asked));
    };

    // The largest text the whole window fits the panel in; below the minimum
    // the frame scrolls.
    const scale = () => {
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(() => {
        const panel = frameRef.current;
        const drawn = screen.querySelector<HTMLElement>(".xterm-screen");
        if (!panel || !drawn?.offsetWidth) return;
        const fits = (px: number) => {
          terminal.options.fontSize = px;
          return drawn.offsetWidth <= panel.clientWidth && drawn.offsetHeight <= panel.clientHeight;
        };
        let px = MAX_FONT_PX;
        while (!fits(px) && px > MIN_FONT_PX) px -= 1;
      });
    };

    // Ask for the shape this panel can hold. The daemon acknowledges PTY
    // dimensions; tmux arbitrates the shared window if other viewers exist.
    const claim = (immediate = false) => {
      if (readOnly) return scale();
      // Measuring inside the observer that reported the change is what makes a
      // browser complain about undelivered notifications; a frame later the
      // layout has settled.
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(() => {
        fit.fit();
        const { cols, rows } = terminal;
        if (cols === asked.cols && rows === asked.rows) return;

        if (immediate) {
          if (settle) clearTimeout(settle);
          tell(cols, rows);
          return;
        }
        // Height alone: cheap for the session, so it happens now and the
        // terminal grows with the panel rather than after it.
        if (cols === asked.cols) {
          tell(cols, rows);
          return;
        }
        // Width: the session has to re-wrap, so wait for the drag to stop.
        if (settle) clearTimeout(settle);
        settle = setTimeout(() => tell(terminal.cols, terminal.rows), SETTLE_MS);
      });
    };

    socket.onopen = () => claim(true);
    socket.onmessage = (event) => {
      // Text acknowledges the PTY geometry; everything else is raw bytes.
      if (typeof event.data === "string") {
        const shape = JSON.parse(event.data) as { cols: number; rows: number };
        setSize(shape);
        if (readOnly) {
          terminal.resize(shape.cols, shape.rows);
          scale();
        }
        return;
      }
      terminal.write(new Uint8Array(event.data as ArrayBuffer));
    };

    // The panel can change under it — the window resizes, a divider moves.
    const observer = new ResizeObserver(() => claim());
    if (frameRef.current) observer.observe(frameRef.current);

    // A window dragged to a display of another density changes what a
    // character measures, and so how many fit, without the panel changing size
    // at all. Nothing else would notice.
    const density = window.matchMedia(
      `(resolution: ${window.devicePixelRatio}dppx)`,
    );
    const onDensityChange = () => claim(true);
    density.addEventListener("change", onDensityChange);
    socket.onerror = () =>
      setError(tr("terminal.attachFailed", { agent }));
    socket.onclose = (event) => {
      // 1000 and 1005 are an ordinary close, including the one we ask for.
      if (event.code !== 1000 && event.code !== 1005) {
        setError(tr("terminal.closed", { code: event.code }));
      } else if (event.reason === "ended") {
        endedRef.current?.();
      }
    };

    // Keystrokes go up the same socket, which is why this is a socket at all.
    const typing = terminal.onData((data) => {
      if (!readOnly && socket.readyState === WebSocket.OPEN) {
        socket.send(new TextEncoder().encode(data));
      }
    });
    terminal.focus();

    return () => {
      observer.disconnect();
      density.removeEventListener("change", onDensityChange);
      cancelAnimationFrame(frame);
      if (settle) clearTimeout(settle);
      typing.dispose();
      clipboard.dispose();
      selecting.dispose();
      // Closing the socket detaches. The last viewer can restore the window;
      // the agent's session carries on.
      socket.close();
      terminal.dispose();
    };
  }, [serveUrl, agent, readOnly, socketUrl]);

  useEffect(() => {
    const close = (event: KeyboardEvent) => {
      if (event.key === "Escape" && event.ctrlKey && event.shiftKey) {
        event.preventDefault();
        event.stopImmediatePropagation();
        onClose();
      }
    };
    // Capture the explicit close chord before xterm can forward it. Plain
    // Escape belongs to the running application (cancel, back, interrupt).
    window.addEventListener("keydown", close, true);
    return () => window.removeEventListener("keydown", close, true);
  }, [onClose]);

  return (
    <div
      className="terminal-overlay"
      role="dialog"
      aria-label={t("terminal.label", { name: title ?? (agent === ASSISTANT ? t("terminal.theAssistant") : agent) })}
      // Clicking the backdrop closes, but a click inside must not.
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div className="terminal-panel">
        <header className="terminal-heading">
          <h2>{title ?? (agent === ASSISTANT ? t("terminal.assistant") : agent)}</h2>
          <span>
            {error
              ? error
              : size
                ? t("terminal.attached", { size: `${size.cols}×${size.rows}` })
                : t("terminal.attaching")}
          </span>
          {selection && (
            <button
              type="button"
              // Keep the selection: a click must not move focus into xterm.
              onMouseDown={(event) => event.preventDefault()}
              onClick={() =>
                void copyText(selection).then((ok) => setCopied({ text: selection, ok }))
              }
            >
              {t("terminal.copySelection")}
            </button>
          )}
          <button
            type="button"
            onClick={onClose}
            aria-label={t("terminal.close")}
            title={t("terminal.closeHint")}
            aria-keyshortcuts="Control+Shift+Escape"
          >
            {t("common.close")}
          </button>
        </header>
        {total?.line ? <p className="terminal-usage" title={total.detail}>{total.line}</p> : null}
        <div className={`terminal-frame${readOnly ? " watched" : ""}`} ref={frameRef}>
          <div className="terminal-screen" ref={screenRef} />
        </div>
        {copied && (
          <p className="terminal-note" role="status">
            {copied.ok ? (
              t("terminal.copied")
            ) : (
              <>
                {t("terminal.blocked")}{" "}
                <button
                  type="button"
                  onClick={() =>
                    void copyText(copied.text).then((ok) => setCopied({ ...copied, ok }))
                  }
                >
                  {t("trace.copy")}
                </button>{" "}
                <input readOnly value={copied.text} aria-label={t("terminal.copiedText")} onFocus={(event) => event.target.select()} />
              </>
            )}
          </p>
        )}
        <p className="terminal-note">
          {note ? <>{note} </> : null}
          <span className="terminal-keys">
            {note || readOnly ? "" : t("terminal.escape")}
            {
              // A plain drag is tmux's, which copies on release; a viewer has
              // no tmux client. The modifier selects in xterm.js.
              `${readOnly ? "" : t("terminal.dragCopies")}${
                isMac() ? t("terminal.selectMac") : t("terminal.selectOther")
              }`
            }{t("terminal.closeWith")}{" "}
          </span>
          {note ? null : readOnly
            ? t("terminal.viewOnly")
            : agent === ASSISTANT
            ? // Worth saying: the chat and this terminal drive one pane, so a
              // half-typed line here collides with the next reply delivered.
              t("terminal.sameSession")
            : t("terminal.straight")}
        </p>
      </div>
    </div>
  );
}
