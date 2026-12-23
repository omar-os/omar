"use client";

import { useLayoutEffect, useRef, useState, type KeyboardEvent } from "react";
import { enterSends, TOUCH_TYPING, type QuoteItem } from "./lib/composer";
import { useMediaQuery } from "./chat-history";
import { useT } from "./lib/i18n";

function QuoteIcon() {
  return (
    <svg width="14" height="14" viewBox="0 0 24 24" fill="currentColor" aria-hidden="true">
      <path d="M4 18h5l2-4V6H3v8h3zm10 0h5l2-4V6h-8v8h3z" />
    </svg>
  );
}

/**
 * Quotes waiting in the composer, one small chip each, so several long ones
 * leave the thread in view. Hovering or focusing a chip shows the full quote
 * and its comment; clicking it opens the comment for editing.
 */
export function ComposerQuotes({ quotes, onChange }: {
  quotes: QuoteItem[];
  onChange: (quotes: QuoteItem[]) => void;
}) {
  const t = useT();
  const [editing, setEditing] = useState<number | null>(null);
  const touch = useMediaQuery(TOUCH_TYPING);
  const editorRef = useRef<HTMLTextAreaElement>(null);
  const editedComment = editing === null ? null : quotes[editing]?.comment;
  // Grows with the comment up to the stylesheet's max-height, then scrolls.
  useLayoutEffect(() => {
    const box = editorRef.current;
    if (!box) return;
    box.style.height = "";
    if (box.scrollHeight > box.clientHeight) box.style.height = `${box.scrollHeight + box.offsetHeight - box.clientHeight}px`;
  }, [editing, editedComment]);
  if (quotes.length === 0) return null;

  const setComment = (index: number, comment: string) =>
    onChange(quotes.map((item, at) => (at === index ? { ...item, comment } : item)));
  const remove = (index: number) => {
    setEditing(null);
    onChange(quotes.filter((_, at) => at !== index));
  };
  // Enter or Escape closes the editor and returns to the chip; Enter follows
  // the composer's rule, so on a touch screen it is a newline.
  const closeOn = (event: KeyboardEvent<HTMLTextAreaElement>, index: number) => {
    if (event.key !== "Escape" && !enterSends(event.nativeEvent, touch)) return;
    event.preventDefault();
    event.stopPropagation();
    setEditing(null);
    document.getElementById(`composer-quote-${index}`)?.focus();
  };

  return (
    <ul className="composer-quotes" aria-label={t("quotes.label")}>
      {quotes.map(({ quote, comment }, index) => (
        <li
          key={index}
          className={`composer-quote${editing === index ? " editing" : ""}`}
          onBlur={(event) => {
            if (editing === index && !event.currentTarget.contains(event.relatedTarget)) setEditing(null);
          }}
        >
          <button
            type="button"
            id={`composer-quote-${index}`}
            className="quote-chip"
            aria-label={t("quotes.quote", { n: index + 1 })}
            aria-describedby={`composer-quote-${index}-full`}
            aria-expanded={editing === index}
            onClick={() => setEditing(editing === index ? null : index)}
          >
            <QuoteIcon />
            <span>{quote.replace(/\s+/g, " ")}</span>
          </button>
          <button type="button" className="quote-remove" aria-label={t("quotes.remove", { n: index + 1 })} onClick={() => remove(index)}>×</button>
          <div className="quote-popover" role={editing === index ? "group" : "tooltip"} id={`composer-quote-${index}-full`}>
            <div>
              <blockquote>{quote}</blockquote>
              {editing === index ? (
                <textarea
                  ref={editorRef}
                  autoFocus
                  rows={2}
                  aria-label={t("quotes.commentOn", { n: index + 1 })}
                  placeholder={t("quotes.placeholder")}
                  value={comment}
                  onChange={(event) => setComment(index, event.target.value)}
                  onKeyDown={(event) => closeOn(event, index)}
                  enterKeyHint={touch ? "enter" : "done"}
                />
              ) : comment ? <p>{comment}</p> : <p className="quote-no-comment">{t("quotes.noComment")}</p>}
            </div>
          </div>
        </li>
      ))}
    </ul>
  );
}
