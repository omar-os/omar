"use client";

import { useEffect, useRef, useState } from "react";
import { fetchBackends } from "./lib/runtime-client";
import { useT } from "./lib/i18n";

/** What the operator chose for the run, beyond the program itself. */
export type DeployOptions = {
  /** How long an agent may leave a step unanswered before it is reminded, then restarted. */
  retrySeconds: number;
  keepWorkspaces: boolean;
  /** A cadence spec the daemon parses: `off`, `tag`, `1h`, `logical:2h30m`. */
  checkpointPeriod: string;
  /** Run each team instance in a Docker Sandbox. */
  sandbox: boolean;
};

type Cadence = "hour" | "tag" | "custom";
type Clock = "physical" | "logical";
type Parts = { days: number; hours: number; minutes: number; seconds: number };

/** The spec for a custom period, or null when it adds up to nothing. */
export function customSpec(clock: Clock, parts: Parts): string | null {
  const units: [number, string][] = [
    [parts.days, "d"],
    [parts.hours, "h"],
    [parts.minutes, "m"],
    [parts.seconds, "s"],
  ];
  const text = units
    .filter(([n]) => Number.isFinite(n) && n > 0)
    .map(([n, unit]) => `${Math.floor(n)}${unit}`)
    .join("");
  if (!text) return null;
  return clock === "logical" ? `logical:${text}` : text;
}

export function DeployConfirmation({ serveUrl, team, disabled, retry = false, manual = false, onCancel, onConfirm }: {
  /** Where to read the runtime's sandbox default from. */
  serveUrl: string;
  team: string;
  disabled: boolean;
  retry?: boolean;
  manual?: boolean;
  onCancel: () => void;
  onConfirm: (options: DeployOptions) => void;
}) {
  const ref = useRef<HTMLDialogElement>(null);
  const cancel = useRef<HTMLButtonElement>(null);
  const t = useT();
  const [retrySeconds, setRetrySeconds] = useState(300);
  const [keepWorkspaces, setKeepWorkspaces] = useState(false);
  // Off unless asked for: a checkpoint is a snapshot of every instance's
  // files, and not every run wants that kept.
  const [checkpointing, setCheckpointing] = useState(false);
  const [cadence, setCadence] = useState<Cadence>("hour");
  const [clock, setClock] = useState<Clock>("physical");
  const [parts, setParts] = useState<Parts>({ days: 0, hours: 0, minutes: 0, seconds: 0 });
  // Starts as the runtime would run it (`[sandbox] enabled`), unless the
  // operator ticks it first.
  const [sandbox, setSandbox] = useState<boolean | null>(null);
  const [sandboxDefault, setSandboxDefault] = useState(false);
  // Offered only where sbx is installed, or where the config already turns
  // sandboxes on and the operator needs a way to turn them off.
  const [sandboxOffered, setSandboxOffered] = useState(false);
  useEffect(() => {
    let cancelled = false;
    fetchBackends(serveUrl)
      .then((backends) => {
        if (cancelled) return;
        setSandboxDefault(backends.sandboxDefault);
        setSandboxOffered(backends.sandboxInstalled || backends.sandboxDefault);
      })
      .catch(() => {});
    return () => { cancelled = true; };
  }, [serveUrl]);
  const sandboxed = sandbox ?? sandboxDefault;
  useEffect(() => {
    const dialog = ref.current;
    const previous = document.activeElement as HTMLElement | null;
    dialog?.showModal();
    // Opening lands on Cancel, not the first option: Escape and Enter back
    // out until the operator reaches for something.
    cancel.current?.focus();
    return () => {
      dialog?.close();
      previous?.focus();
    };
  }, []);

  const custom = customSpec(clock, parts);
  const checkpointPeriod = !checkpointing
    ? "off"
    : cadence === "tag"
      ? "tag"
      : cadence === "hour"
        ? "1h"
        : custom;
  const invalidCustom = checkpointing && cadence === "custom" && custom === null;
  const setPart = (key: keyof Parts) => (event: React.ChangeEvent<HTMLInputElement>) =>
    setParts((current) => ({ ...current, [key]: Math.max(0, Number(event.target.value) || 0) }));

  return (
    <dialog
      ref={ref}
      className="deploy-confirmation"
      aria-labelledby="deploy-title"
      aria-describedby="deploy-details"
      onCancel={onCancel}
      onClick={(event) => { if (event.target === event.currentTarget) onCancel(); }}
    >
      {/* Only the body scrolls, so Cancel and Confirm stay on screen. */}
      <div className="deploy-confirmation-body">
      <span className="eyebrow">{t("deploy.eyebrow")}</span>
      <h2 id="deploy-title">{retry ? t("deploy.runAgain", { team }) : t("deploy.title", { team })}</h2>
      <div id="deploy-details">
        {retry ? <p>{t("deploy.retryNote")}</p> : null}
        <p>{t("deploy.realAgents")}</p>
      </div>
      <label
        className="deploy-timeout"
        title={t("deploy.retryHint")}
      >
        {t("deploy.retryAfter")}
        <select value={retrySeconds} onChange={(event) => setRetrySeconds(Number(event.target.value))}>
          <option value={60}>{t("deploy.minute1")}</option>
          <option value={300}>{t("deploy.minutes5")}</option>
          <option value={900}>{t("deploy.minutes15")}</option>
          <option value={1800}>{t("deploy.minutes30")}</option>
        </select>
      </label>
      <p className="deploy-hint">{t("deploy.retryExplain")}</p>
      {manual ? <p>{t("deploy.manual")}</p> : null}
      <fieldset className="deploy-options">
        <legend>{t("deploy.workspaces")}</legend>
        <label className="deploy-check">
          <input type="checkbox" checked={keepWorkspaces} onChange={(event) => setKeepWorkspaces(event.target.checked)} />
          {t("deploy.keepWorkspaces")}
        </label>
        <p className="deploy-hint">{t("deploy.workspacesHint")}</p>
      </fieldset>
      <fieldset className="deploy-options">
        <legend>{t("deploy.checkpoints")}</legend>
        <label className="deploy-check">
          <input type="checkbox" checked={checkpointing} onChange={(event) => setCheckpointing(event.target.checked)} />
          {t("deploy.enableCheckpoints")}
        </label>
        {checkpointing ? (
          <label className="deploy-field">
            {t("deploy.cadence")}
            <select aria-label={t("deploy.cadenceLabel")} value={cadence} onChange={(event) => setCadence(event.target.value as Cadence)}>
              <option value="tag">{t("deploy.everyTick")}</option>
              <option value="hour">{t("deploy.everyHour")}</option>
              <option value="custom">{t("deploy.custom")}</option>
            </select>
          </label>
        ) : null}
        {checkpointing && cadence === "custom" ? (
          <div className="deploy-custom" role="group" aria-label={t("deploy.customPeriod")}>
            <label className="deploy-field">
              {t("deploy.clock")}
              <select aria-label={t("deploy.clockLabel")} value={clock} onChange={(event) => setClock(event.target.value as Clock)}>
                <option value="physical">{t("deploy.physical")}</option>
                <option value="logical">{t("deploy.logical")}</option>
              </select>
            </label>
            <div className="deploy-period">
              {(["days", "hours", "minutes", "seconds"] as const).map((unit) => (
                <label key={unit} className="deploy-field">
                  {t(`deploy.unit.${unit}`)}
                  <input type="number" min={0} step={1} inputMode="numeric" aria-label={t("deploy.period", { unit: t(`deploy.unit.${unit}`) })} value={parts[unit]} onChange={setPart(unit)} />
                </label>
              ))}
            </div>
            {invalidCustom ? (
              <p className="deploy-hint deploy-invalid" role="alert">{t("deploy.invalidCustom")}</p>
            ) : (
              <p className="deploy-hint">{t(clock === "logical" ? "deploy.customSummaryLogical" : "deploy.customSummaryPhysical", { period: custom?.replace("logical:", "") ?? "" })}</p>
            )}
          </div>
        ) : null}
        {!checkpointing ? <p className="deploy-hint">{t("deploy.noCheckpoints")}</p> : null}
      </fieldset>
      {sandboxOffered ? <fieldset className="deploy-options">
        <legend>{t("deploy.isolation")}</legend>
        <label className="deploy-check">
          <input type="checkbox" checked={sandboxed} onChange={(event) => setSandbox(event.target.checked)} />
          {t("deploy.sandbox")}
        </label>
        <p className="deploy-hint">
          {sandboxed
            ? t("deploy.sandboxOn")
            : t("deploy.sandboxOff")}
        </p>
      </fieldset> : null}
      </div>
      <div className="deploy-confirmation-actions">
        <button ref={cancel} type="button" className="secondary-button" onClick={onCancel}>{t("common.cancel")}</button>
        <button
          type="button"
          className="primary-button"
          disabled={disabled || invalidCustom}
          onClick={() => { if (checkpointPeriod) onConfirm({ retrySeconds, keepWorkspaces, checkpointPeriod, sandbox: sandboxed }); }}
        >
          {t("deploy.confirm")}
        </button>
      </div>
    </dialog>
  );
}
