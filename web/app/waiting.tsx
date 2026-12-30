"use client";

import { useEffect, useState } from "react";
import { useT } from "./lib/i18n";

/**
 * The assistant can take a while, and a static line gives no sign anything is
 * still happening. The elapsed clock carries that; the verb is chosen once per
 * wait and held, because a word changing under the operator reads as churn
 * rather than progress. It advances between turns instead, so a new wait is
 * visibly a new wait.
 */
const VERBS = [
  "Drafting",
  "Considering",
  "Sketching",
  "Weighing",
  "Composing",
  "Refining",
  "Reasoning",
  "Working",
] as const;
type Verb = (typeof VERBS)[number];

let cursor = 0;

/** Rotates rather than randomising, so consecutive waits never repeat. */
function takeVerb(): Verb {
  const verb = VERBS[cursor % VERBS.length];
  cursor += 1;
  return verb;
}

/** `12s`, `3m 04s`, `1h 05m 03s` — seconds always, larger units as needed. */
export function formatElapsed(totalSeconds: number): string {
  const seconds = Math.max(0, Math.floor(totalSeconds));
  const pad = (value: number) => String(value).padStart(2, "0");
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m ${pad(seconds % 60)}s`;
  const hours = Math.floor(minutes / 60);
  return `${hours}h ${pad(minutes % 60)}m ${pad(seconds % 60)}s`;
}

/**
 * `onInterrupt`: the wait can be interrupted. Esc does it (the caller listens);
 * the hint is also a button, for a touch screen with no Esc key.
 */
export function Waiting({ label, onInterrupt }: { label?: string; onInterrupt?: () => void }) {
  const t = useT();
  const [elapsed, setElapsed] = useState(0);
  // Chosen on mount and held for this wait; a new wait mounts a new component.
  const [verb] = useState<{ label: string } | Verb>(() => (label === undefined ? takeVerb() : { label }));

  useEffect(() => {
    const started = Date.now();
    const timer = setInterval(
      () => setElapsed(Math.floor((Date.now() - started) / 1000)),
      250,
    );
    return () => clearInterval(timer);
  }, []);

  return (
    <p className="waiting" role="status" aria-live="polite">
      <span className="waiting-verb">{typeof verb === "string" ? t(`waiting.${verb}`) : verb.label}</span>
      <span className="waiting-dots" aria-hidden="true">
        <i />
        <i />
        <i />
      </span>
      <span className="waiting-elapsed">{formatElapsed(elapsed)}</span>
      {onInterrupt ? (
        <button type="button" className="waiting-interrupt" onClick={onInterrupt} aria-keyshortcuts="Escape" aria-label={t("waiting.interrupt")}>
          <span className="waiting-interrupt-key">{t("waiting.escToInterrupt")}</span>
          <span className="waiting-interrupt-tap">{t("waiting.tapToInterrupt")}</span>
        </button>
      ) : null}
    </p>
  );
}
