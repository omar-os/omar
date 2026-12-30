"use client";

import type { ReactNode } from "react";
import { fileKind, fileTypeLabel, type FileKind } from "./lib/files";
import { formatFileSize } from "./lib/runtime-client";
import { useT } from "./lib/i18n";

/** One generic icon per kind of file, drawn inline: no image assets. */
const ICONS: Record<FileKind, ReactNode> = {
  document: <><path d="M6 2h8l5 5v15H6z" /><path d="M14 2v5h5M9 12h7M9 15h7M9 18h5" /></>,
  image: <><rect x="3" y="4" width="18" height="16" rx="2" /><circle cx="9" cy="10" r="2" /><path d="m21 17-5-5-9 8" /></>,
  archive: <><path d="M6 2h8l5 5v15H6z" /><path d="M11 4h2M11 7h2M11 10h2M11 13h2M10.5 16h3v3h-3z" /></>,
  code: <><path d="M6 2h8l5 5v15H6z" /><path d="m10 12-2 2.5 2 2.5M14 12l2 2.5-2 2.5" /></>,
  other: <><path d="M6 2h8l5 5v15H6z" /><path d="M14 2v5h5" /></>,
};

/**
 * A file the operator can save: an icon for its kind, its name, its type and
 * size, and a Download button. The name opens the file in a new tab, where a
 * browser shows a PDF, image or text; the runtime serves anything else as a
 * download. Without `href` the file is listed but offers no actions.
 *
 * Spans throughout, so the banner can stand inside a paragraph of a reply.
 */
export function FileWidget({ name, size, href, downloadHref }: {
  name: string;
  size?: number | null;
  href?: string;
  downloadHref?: string;
}) {
  const t = useT();
  const kind = fileKind(name);
  const base = name.split("/").pop() || name;
  return (
    <span className="file-widget" role="group" aria-label={t("file.label", { name: base })} data-kind={kind}>
      <span className="file-widget-icon" aria-hidden="true">
        <svg viewBox="0 0 24 24" width="22" height="22" fill="none" stroke="currentColor" strokeWidth="1.6" strokeLinecap="round" strokeLinejoin="round">{ICONS[kind]}</svg>
      </span>
      <span className="file-widget-text">
        {href
          ? <a className="file-widget-name" href={href} target="_blank" rel="noreferrer" title={t("file.openInTab", { name })}>{name}</a>
          : <span className="file-widget-name" title={name}>{name}</span>}
        <span className="file-widget-meta">{fileTypeLabel(name)}{size == null ? "" : ` · ${formatFileSize(size)}`}</span>
      </span>
      {downloadHref ? (
        <a className="file-widget-download" href={downloadHref} download={base} aria-label={t("file.downloadName", { name: base })}>
          <svg viewBox="0 0 24 24" width="16" height="16" fill="none" stroke="currentColor" strokeWidth="2" strokeLinecap="round" strokeLinejoin="round" aria-hidden="true"><path d="M12 4v11m-5-5 5 5 5-5M5 20h14" /></svg>
          {t("file.download")}
        </a>
      ) : null}
    </span>
  );
}
