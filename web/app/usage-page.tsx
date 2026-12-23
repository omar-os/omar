"use client";

import { useEffect, useState } from "react";
import { fetchUsage, USAGE_REFRESH_MS, USAGE_SETTLE_MS, usageOverview, type UsageGroup, type UsageReport, type UsageRow } from "./lib/usage";
import { describeError } from "./lib/runtime-client";
import { useT } from "./lib/i18n";

/**
 * `/v1/usage` grouped by `groups`, fetched `USAGE_SETTLE_MS` after
 * `refreshKey` changes (another chat, a reply, a run's status), on return to
 * the tab, and every `USAGE_REFRESH_MS` while it is visible. Null while
 * `enabled` is off, and until the first answer from `serveUrl`.
 */
export function useUsage(serveUrl: string, groups: UsageGroup[], enabled: boolean, refreshKey = ""): UsageReport | null {
  const groupList = groups.join(",");
  const source = `${serveUrl}|${groupList}`;
  const [shown, setShown] = useState<{ source: string; report: UsageReport } | null>(null);
  useEffect(() => {
    if (!enabled) return;
    const abort = new AbortController();
    const load = () => {
      if (document.visibilityState === "hidden") return;
      // A failed refresh keeps the last answer: usage only grows, and a
      // missed refresh is not worth a banner next to a chat.
      fetchUsage(serveUrl, groupList.split(",") as UsageGroup[], abort.signal).then(
        (report) => setShown({ source: `${serveUrl}|${groupList}`, report }),
        () => {},
      );
    };
    const settle = setTimeout(load, USAGE_SETTLE_MS);
    const timer = setInterval(load, USAGE_REFRESH_MS);
    document.addEventListener("visibilitychange", load);
    return () => {
      abort.abort();
      clearTimeout(settle);
      clearInterval(timer);
      document.removeEventListener("visibilitychange", load);
    };
  }, [serveUrl, groupList, enabled, refreshKey]);
  return enabled && shown?.source === source ? shown.report : null;
}

/** Tokens and cost: in total, per credential, per day, per chat and per run. */
export function UsagePage({ serveUrl, onClose }: { serveUrl: string; onClose: () => void }) {
  const t = useT();
  const [report, setReport] = useState<UsageReport | null>(null);
  const [error, setError] = useState("");

  useEffect(() => {
    const abort = new AbortController();
    fetchUsage(serveUrl, ["credential", "day", "conversation", "run"], abort.signal).then(setReport, (cause) => {
      if (!abort.signal.aborted) setError(describeError(cause));
    });
    return () => abort.abort();
  }, [serveUrl]);

  const overview = report ? usageOverview(report, t) : null;

  function section(title: string, rows: UsageRow[]) {
    if (rows.length === 0) return null;
    return (
      <>
        <h3 className="secrets-heading">{title}</h3>
        <ul aria-label={title}>{rows.map(item)}</ul>
      </>
    );
  }

  function item(row: UsageRow) {
    return (
      <li key={row.key} title={row.detail}>
        <span className="usage-label">
          {row.label}
          {row.badge ? <span className="usage-badge" title={t("usage.providedHint")}>{row.badge}</span> : null}
        </span>
        <span className="usage-value">{row.line}</span>
      </li>
    );
  }

  return (
    <div
      className="backends-page"
      role="dialog"
      aria-label={t("usage.title")}
      onMouseDown={(event) => {
        if (event.target === event.currentTarget) onClose();
      }}
    >
      <section className="backends-panel usage-panel">
        <header>
          <h2>{t("usage.title")}</h2>
          <button type="button" onClick={onClose}>{t("common.close")}</button>
        </header>
        <p className="backends-intro">{t("usage.intro")}</p>
        {error ? <p className="backends-error" role="alert">{error}</p> : null}
        {overview === null ? (
          error ? null : <p role="status">{t("usage.opening")}</p>
        ) : report?.total.turns === 0 ? (
          <p className="backends-intro">{t("usage.none")}</p>
        ) : (
          <>
            <ul aria-label={t("usage.total")} className="usage-total">{item(overview.total)}</ul>
            <p className="usage-note">{overview.pricesNote}</p>
            {section(t("usage.byCredential"), overview.credentials)}
            {section(t("usage.byDay"), overview.days)}
            {section(t("usage.byChat"), overview.chats)}
            {section(t("usage.byRun"), overview.runs)}
          </>
        )}
      </section>
    </div>
  );
}
