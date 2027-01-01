"use client";

import { useEffect, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { FileWidget } from "./file-widget";
import { useT } from "./lib/i18n";

/**
 * An image in the chat. Clicking it enlarges it in a pop-up; one that fails to
 * load shows as a file banner instead. `alt` is the caption, if it has one.
 */
export function ChatImage({ name, size, alt, src, downloadHref }: {
  name: string;
  size?: number | null;
  alt?: string;
  src: string;
  downloadHref: string;
}) {
  const t = useT();
  const button = useRef<HTMLButtonElement>(null);
  const [failed, setFailed] = useState(false);
  const [open, setOpen] = useState(false);
  if (failed) return <FileWidget name={name} size={size} href={src} downloadHref={downloadHref} />;
  const label = alt || name;
  return (
    <>
      {/* preventDefault: a reply can put the image inside a link. */}
      <button ref={button} type="button" className="chat-image" aria-haspopup="dialog" aria-label={t("image.enlarge", { name: label })} onClick={(event) => { event.preventDefault(); setOpen(true); }}>
        {/* eslint-disable-next-line @next/next/no-img-element */}
        <img src={src} alt={label} loading="lazy" onError={() => setFailed(true)} />
      </button>
      {open ? <ImagePopup name={name} label={label} src={src} downloadHref={downloadHref} onClose={() => { setOpen(false); button.current?.focus(); }} /> : null}
    </>
  );
}

/** The image as large as the window allows. Esc, Close or a click outside closes it. */
function ImagePopup({ name, label, src, downloadHref, onClose }: {
  name: string;
  label: string;
  src: string;
  downloadHref: string;
  onClose: () => void;
}) {
  const t = useT();
  const dialog = useRef<HTMLDialogElement>(null);
  useEffect(() => {
    if (!dialog.current?.open) dialog.current?.showModal();
  }, []);
  const close = () => dialog.current?.close();
  // In the body, as a dialog cannot stand inside a reply's paragraph.
  return createPortal(
    <dialog
      ref={dialog}
      className="image-popup"
      aria-label={label}
      onClose={onClose}
      onClick={(event) => { if (event.target === event.currentTarget) close(); }}
      // Taken here, so Esc does not also interrupt the assistant.
      onKeyDown={(event) => { if (event.key === "Escape") { event.preventDefault(); close(); } }}
    >
      {/* Focusable, so a click on the image keeps Esc in the pop-up. */}
      <div tabIndex={-1}>
        <header>
          <span title={label}>{label}</span>
          {/* An image the operator sent has no download address: where
              `download` is ignored (another origin), it opens in a new tab. */}
          <a href={downloadHref} download={name} target={downloadHref === src ? "_blank" : undefined} rel="noreferrer" aria-label={t("file.downloadName", { name })}>{t("file.download")}</a>
          <button type="button" onClick={close} autoFocus>{t("common.close")}</button>
        </header>
        {/* eslint-disable-next-line @next/next/no-img-element */}
        <img src={src} alt={label} />
      </div>
    </dialog>,
    document.body,
  );
}
