"use client";

import { useCallback, useEffect, useRef, useState, type FormEvent } from "react";
import {
  describeBuild,
  fetchUpgrade,
  startUpgrade,
  upgradeFinished,
  upgradeProgress,
  upgradeTarget,
  UpgradeError,
  type UpgradeChoice,
  type UpgradeInfo,
} from "./lib/upgrade-client";
import { isMessageKey, tr, useT } from "./lib/i18n";

/**
 * The upgrade this page follows, by id. It outlives the reload onto the new
 * build, which then says how the upgrade ended.
 */
const WATCH_KEY = "omar.upgrade";
const POLL_MS = 1500;

function remembered(): string | null {
  try {
    return sessionStorage.getItem(WATCH_KEY);
  } catch {
    return null;
  }
}

function remember(id: string | null) {
  try {
    if (id) sessionStorage.setItem(WATCH_KEY, id);
    else sessionStorage.removeItem(WATCH_KEY);
  } catch {
    // Without storage the page still follows the upgrade; only the note after reload is lost.
  }
}

/**
 * Settings' Upgrade OMAR (`open`, then `onClose`): `omar upgrade` to the
 * latest release, a version or main. It stays mounted while closed, so it
 * follows an upgrade through the daemon's restart and reloads the page onto
 * the new build.
 */
export function UpgradeDialog({ url, open, onClose }: { url: string; open: boolean; onClose: () => void }) {
  const t = useT();
  const dialog = useRef<HTMLDialogElement>(null);
  const [info, setInfo] = useState<UpgradeInfo>();
  const [choice, setChoice] = useState<UpgradeChoice>("latest");
  const [version, setVersion] = useState("");
  const [watching, setWatching] = useState<string | null>(null);
  const [offline, setOffline] = useState(false);
  const [starting, setStarting] = useState(false);
  const [error, setError] = useState("");
  const [note, setNote] = useState("");
  /** Counts what was asked, so an answer that a later one overtook is dropped. */
  const asked = useRef(0);

  function show() {
    if (!dialog.current?.open) dialog.current?.showModal();
  }

  /** The upgrade followed is no longer the last one: say so, and follow the one that is, if it runs. */
  const replaced = useCallback((status: UpgradeInfo["status"]) => {
    const next = status && !upgradeFinished(status) ? status.id : null;
    remember(next);
    setWatching(next);
    setNote(tr("upgrade.replaced"));
    show();
  }, []);

  // On load: an upgrade this page started before reloading either goes on,
  // or ended, and the page says how.
  useEffect(() => {
    const id = remembered();
    // Nothing to follow: the daemon is asked only once the dialog opens.
    if (!id) return;
    const ask = ++asked.current;
    let cancelled = false;
    // Opening the dialog asks again, but only this answer says how `id` went:
    // it counts until the page follows another upgrade.
    const settled = () => cancelled || remembered() !== id;
    void fetchUpgrade(url)
      .then((current) => {
        if (settled()) return;
        if (ask === asked.current) setInfo(current);
        if (current.status?.id !== id) return replaced(current.status);
        if (!upgradeFinished(current.status)) {
          setWatching(id);
        } else {
          remember(null);
          if (current.status?.stage === "done") {
            setNote(tr("upgrade.nowRunning", { message: current.status.message ?? tr("upgrade.upgraded"), build: describeBuild(current) }));
          } else {
            setError(current.status?.error ?? tr("upgrade.failed"));
          }
        }
        show();
      })
      .catch(() => {
        if (settled()) return;
        // Still restarting: keep following it.
        setOffline(true);
        setWatching(id);
        show();
      });
    return () => {
      cancelled = true;
    };
  }, [url, replaced]);

  useEffect(() => {
    if (!open) return;
    show();
    const ask = ++asked.current;
    void fetchUpgrade(url).then(
      (current) => {
        if (ask === asked.current) setInfo(current);
      },
      (e) => {
        if (ask === asked.current) setError(e instanceof Error ? e.message : tr("upgrade.unreachable"));
      },
    );
  }, [open, url]);

  const running = info?.status && !upgradeFinished(info.status) ? info.status : null;

  const following = Boolean(watching || (open && running));

  // Follow the upgrade until it ends: through the restart, the daemon does
  // not answer at all. One question at a time: an answer can take seconds.
  useEffect(() => {
    if (!following) return;
    let cancelled = false;
    let timer = window.setTimeout(poll, POLL_MS);
    async function poll() {
      const ask = ++asked.current;
      const stale = () => cancelled || ask !== asked.current;
      try {
        const current = await fetchUpgrade(url);
        if (!stale()) {
          setOffline(false);
          setInfo(current);
          if (watching) ended(current, watching);
        }
      } catch (e) {
        if (!stale()) {
          // A restarted daemon may want a new sign-in: the reload asks.
          if (e instanceof UpgradeError && e.status === 401) window.location.reload();
          else setOffline(true);
        }
      }
      if (!cancelled) timer = window.setTimeout(poll, POLL_MS);
    }
    function ended(current: UpgradeInfo, id: string) {
      const { status } = current;
      if (status?.id === id && !upgradeFinished(status)) return;
      if (status?.id !== id && !upgradeFinished(status)) return replaced(status);
      if (status?.id !== id || status.stage === "done") {
        // The new build serves a new page; the note waits for it.
        window.location.reload();
        return;
      }
      remember(null);
      setWatching(null);
      setError(status.error ?? tr("upgrade.failed"));
      show();
    }
    return () => {
      cancelled = true;
      window.clearTimeout(timer);
    };
  }, [watching, following, url, replaced]);

  async function start(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const target = upgradeTarget(choice, version);
    if (!target) return;
    setStarting(true);
    setError("");
    setNote("");
    try {
      const status = await startUpgrade(url, target);
      asked.current++;
      remember(status.id);
      setWatching(status.id);
      setInfo((was) => (was ? { ...was, status } : was));
    } catch (e) {
      setError(e instanceof Error ? e.message : t("upgrade.startFailed"));
    } finally {
      setStarting(false);
    }
  }

  // Reloaded while the daemon cannot say yet: still followed, only its stage is unknown.
  const unknown = watching && !info ? { target: "latest", stage: "waiting" as const, to: null } : null;
  const followed = running ?? (watching && info?.status?.id === watching ? info.status : null) ?? unknown;
  const progress = followed ? upgradeProgress(followed, offline) : null;
  // A stage this build has no word for keeps the runtime's English label.
  const stageKey = progress ? `upgrade.stage.${progress.stage}` : "";
  const stageLabel = progress ? (isMessageKey(stageKey) ? t(stageKey) : progress.label) : "";
  const target = upgradeTarget(choice, version);

  return (
    <dialog
      className="memory-manager upgrade-dialog"
      ref={dialog}
      aria-label={t("upgrade.title")}
      onClose={() => {
        setNote("");
        if (!watching) setError("");
        onClose();
      }}
    >
      <header>
        <h2>{t("upgrade.title")}</h2>
        <button type="button" onClick={() => dialog.current?.close()}>
          {t("common.close")}
        </button>
      </header>
      <p>{t("upgrade.running", { build: info ? describeBuild(info) : "…" })}</p>
      {followed && progress ? (
        <div className="upgrade-progress" role="status">
          <progress max={1} value={progress.fraction} aria-label={t("upgrade.progress")} />
          <span>
            {stageLabel}…{followed.to ? ` ${followed.to}` : ""}
          </span>
          <small>
            {t("upgrade.pauseNote")}
          </small>
        </div>
      ) : (
        <form onSubmit={(event) => void start(event)}>
          <fieldset disabled={starting || !info || Boolean(info.refusal)}>
            <label>
              <input type="radio" name="upgrade-target" checked={choice === "latest"} onChange={() => setChoice("latest")} />{" "}
              {t("upgrade.latest")}
            </label>
            <label>
              <input type="radio" name="upgrade-target" checked={choice === "version"} onChange={() => setChoice("version")} />{" "}
              {t("upgrade.release")}{" "}
              <input
                aria-label={t("upgrade.releaseVersion")}
                placeholder="0.4.6"
                value={version}
                onFocus={() => setChoice("version")}
                onChange={(e) => setVersion(e.target.value)}
              />
            </label>
            <label>
              <input type="radio" name="upgrade-target" checked={choice === "dev"} onChange={() => setChoice("dev")} />{" "}
              <span title={t("upgrade.devHint")}>{t("upgrade.dev")}</span>
            </label>
            <button disabled={!target}>{starting ? t("upgrade.starting") : t("upgrade.upgrade")}</button>
          </fieldset>
          {info?.refusal ? <p>{info.refusal}</p> : null}
        </form>
      )}
      {note ? <p role="status">{note}</p> : null}
      {error ? <p role="alert">{error}</p> : null}
    </dialog>
  );
}
