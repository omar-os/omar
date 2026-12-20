"use client";

import { useEffect, useRef, useState, type ReactNode } from "react";
import { Terminal } from "@xterm/xterm";
import { FitAddon } from "@xterm/addon-fit";
import "@xterm/xterm/css/xterm.css";
import { ASSISTANT, terminalUrlFor } from "./lib/runtime-client";
import { copyText, isCopyChord, isMac, osc52Text } from "./lib/terminal-clipboard";

/**
 * How long a width change waits for the drag to stop.
 *
 * VS Code uses the same hundred milliseconds for the same half of the problem
 * (`DebounceResizeXDelay`, terminalResizeDebouncer.ts).
 */
const SETTLE_MS = 100;

/** A live, fitted terminal. The daemon restores the original geometry after
 * the last web viewer detaches, provided no external client owns the window. */
export function AgentTerminal({
  serveUrl,
  agent,
  readOnly = false,
  url: socketUrl,
  title,
  note,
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
  /** A view port drops keystrokes, so none are sent; it still fits the screen. */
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
      fontSize: 15,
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
    fit.fit();
    const url = new URL(socketUrl ?? terminalUrlFor(serveUrl, agent));
    url.searchParams.set("cols", String(terminal.cols));
    url.searchParams.set("rows", String(terminal.rows));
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

    // Ask for the shape this panel can hold. The daemon acknowledges PTY
    // dimensions; tmux arbitrates the shared window if other viewers exist.
    const claim = (immediate = false) => {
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
        setSize(JSON.parse(event.data) as { cols: number; rows: number });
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
      setError(`Could not attach to ${agent}. Is the run still going?`);
    socket.onclose = (event) => {
      // 1000 and 1005 are an ordinary close, including the one we ask for.
      if (event.code !== 1000 && event.code !== 1005) {
        setError(`The terminal closed (${event.code}).`);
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
      aria-label={`Terminal for ${title ?? (agent === ASSISTANT ? "the assistant" : agent)}`}
      // Clicking the backdrop closes, but a click inside must not.
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <div className="terminal-panel">
        <header className="terminal-heading">
          <h2>{title ?? (agent === ASSISTANT ? "assistant" : agent)}</h2>
          <span>
            {error
              ? error
              : size
                ? `${size.cols}×${size.rows} · attached`
                : "attaching…"}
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
              Copy selection
            </button>
          )}
          <button
            type="button"
            onClick={onClose}
            aria-label="Close terminal"
            title="Close terminal (Ctrl+Shift+Escape)"
            aria-keyshortcuts="Control+Shift+Escape"
          >
            Close
          </button>
        </header>
        <div className="terminal-frame" ref={frameRef}>
          <div className="terminal-screen" ref={screenRef} />
        </div>
        {copied && (
          <p className="terminal-note" role="status">
            {copied.ok ? (
              "Copied to your clipboard."
            ) : (
              <>
                The browser blocked the copy.{" "}
                <button
                  type="button"
                  onClick={() =>
                    void copyText(copied.text).then((ok) => setCopied({ ...copied, ok }))
                  }
                >
                  Copy
                </button>{" "}
                <input readOnly value={copied.text} aria-label="Copied text" onFocus={(event) => event.target.select()} />
              </>
            )}
          </p>
        )}
        <p className="terminal-note">
          {note ? <>{note} </> : readOnly ? "" : "Escape goes to the agent. "}
          {
            // A plain drag is tmux's, which copies on release; a read-only
            // client's mouse does nothing. The modifier selects in xterm.js.
            `${readOnly ? "" : "A drag copies when released. "}${
              isMac() ? "Option-drag, then ⌘C," : "Shift-drag, then Ctrl+Shift+C,"
            } copies a selection in place. `
          }Close with Ctrl+Shift+Escape or the Close button.{" "}
          {note ? null : readOnly
            ? "View only: typing here is not sent. Closing detaches."
            : agent === ASSISTANT
            ? // Worth saying: the chat and this terminal drive one pane, so a
              // half-typed line here collides with the next reply delivered.
              "This is the same session the chat talks to. Typing here shares the pane with it. Closing detaches; the assistant keeps running."
            : "Typing here goes straight to the agent. Closing detaches; the agent keeps running."}
        </p>
      </div>
    </div>
  );
}
