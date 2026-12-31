"use client";

import { useMemo } from "react";
import { tokenizeLean } from "./lib/lean-syntax";
import type { PropertyVerdict } from "./lib/protocol";
import { useT } from "./lib/i18n";

/** A theorem as Lean source, numbered, with the lines Lean objected to marked. */
function LeanCode({ source, problems }: { source: string; problems: Set<number> }) {
  const t = useT();
  const lines = useMemo(() => {
    // Tokenized whole, then split, so a comment spanning lines stays one.
    const rows: { kind: string; text: string }[][] = [[]];
    for (const token of tokenizeLean(source.replace(/\n$/, ""))) {
      const parts = token.text.split("\n");
      parts.forEach((part, index) => {
        if (index > 0) rows.push([]);
        if (part) rows[rows.length - 1].push({ kind: token.kind, text: part });
      });
    }
    return rows;
  }, [source]);
  return (
    <pre className="lean-code" aria-label={t("props.leanProof")}>
      <code>
        {lines.map((tokens, index) => (
          <span key={index} className={`lean-line${problems.has(index + 1) ? " has-problem" : ""}`}>
            <span className="lean-line-number" aria-hidden="true">{index + 1}</span>
            {tokens.map((token, at) => (
              <span key={at} className={`omar-tok-${token.kind}`}>{token.text}</span>
            ))}
            {"\n"}
          </span>
        ))}
      </code>
    </pre>
  );
}

export function PropertiesPanel({
  verdicts,
  selected,
  onSelect,
  stale,
  checking,
  onRecheck,
  onOpenEditor,
  opening,
  error,
}: {
  verdicts: PropertyVerdict[];
  selected: string | null;
  onSelect: (name: string | null) => void;
  /** The source has changed since Lean checked these. */
  stale: boolean;
  checking: boolean;
  onRecheck?: () => void;
  onOpenEditor?: () => void;
  opening: boolean;
  error: string;
}) {
  const t = useT();
  const proved = verdicts.filter((verdict) => verdict.proved).length;
  return (
    <section className="properties" role="tabpanel" aria-label={t("props.label")}>
      <header className="properties-header">
        <strong>{t("props.title")}</strong>
        <span className={proved === verdicts.length ? "all-proved" : ""}>
          {t("props.count", { proved, total: verdicts.length })}
        </span>
      </header>
      <p className="properties-guidance">
        {t("props.guidance")}
      </p>
      {stale ? (
        <div className="properties-stale" role="status">
          <span>{t("props.stale")}</span>
          {onRecheck ? (
            <button type="button" className="secondary-button" disabled={checking} onClick={onRecheck}>
              {checking ? t("props.checking") : t("props.checkAgain")}
            </button>
          ) : null}
        </div>
      ) : null}
      {onOpenEditor ? (
        <button type="button" className="secondary-button properties-editor" disabled={opening} onClick={onOpenEditor}>
          {opening ? t("props.startingEditor") : t("props.openEditor")}
        </button>
      ) : null}
      {error ? <p className="properties-error" role="alert">{error}</p> : null}
      <ol className="property-list">
        {verdicts.map((verdict) => {
          const open = selected === verdict.name;
          const problemLines = new Set(verdict.problems.map((problem) => problem.line));
          return (
            <li key={verdict.name} className={`property${verdict.proved ? " proved" : " unproved"}${open ? " selected" : ""}`}>
              <button
                type="button"
                className="property-summary"
                aria-expanded={open}
                onClick={() => onSelect(open ? null : verdict.name)}
              >
                <span className="property-status">{verdict.proved ? t("props.proved") : t("props.notProved")}</span>
                <span className="property-description">{verdict.description || verdict.name}</span>
                <code className="property-name">{verdict.name}</code>
              </button>
              {open ? (
                <div className="property-detail">
                  {verdict.mentions.length ? (
                    <p className="property-mentions">
                      {t("props.about")} {verdict.mentions.map((name, index) => (
                        <span key={name}>{index ? ", " : ""}<code>{name}</code></span>
                      ))}
                    </p>
                  ) : null}
                  <LeanCode source={verdict.theorem} problems={problemLines} />
                  {verdict.problems.length ? (
                    <ul className="property-problems" aria-label={t("props.objections")}>
                      {verdict.problems.map((problem, index) => (
                        <li key={index}>
                          {problem.line ? <b>{t("props.line", { line: problem.line })} </b> : null}
                          <span>{problem.message}</span>
                        </li>
                      ))}
                    </ul>
                  ) : null}
                </div>
              ) : null}
            </li>
          );
        })}
      </ol>
    </section>
  );
}
