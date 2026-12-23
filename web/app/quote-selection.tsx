"use client";

import { useCallback, useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";
import { enterSends, TOUCH_TYPING, type QuoteItem } from "./lib/composer";
import { useMediaQuery } from "./chat-history";
import { useT } from "./lib/i18n";

/** Text the operator highlighted in a message, and the range it spans. */
type Highlight = { text: string; range: Range; top: number; left: number };

/** The message text a DOM node belongs to, if any. Labels and avatars are not. */
function messageContent(node: Node, thread: HTMLElement): Element | null {
  const element = node instanceof Element ? node : node.parentElement;
  const content = element?.closest(".message-content");
  return content && thread.contains(content) ? content : null;
}

/** Where to float over a range: above its middle. */
function anchor(range: Range) {
  const rect = range.getBoundingClientRect();
  return { top: rect.top, left: rect.left + rect.width / 2 };
}

/**
 * Keeps the quoted passage marked while the operator types about it, since
 * focusing the input takes the selection away. Browsers without the CSS
 * Custom Highlight API just go without the mark.
 */
function mark(range: Range | null) {
  if (typeof CSS === "undefined" || !("highlights" in CSS)) return;
  if (range) CSS.highlights.set("quote-pending", new Highlight(range));
  else CSS.highlights.delete("quote-pending");
}

/**
 * "Chat about this": highlighting text in a message floats a button. Clicking
 * it opens an input at the passage for a comment on it; Enter adds the quote
 * and comment to the composer as one item, Escape drops it. Selections outside
 * message content or a collapsed selection hide the button.
 */
export function QuoteSelection({ threadRef, onQuote }: {
  threadRef: RefObject<HTMLDivElement | null>;
  onQuote: (item: QuoteItem) => void;
}) {
  const t = useT();
  const [highlight, setHighlight] = useState<Highlight | null>(null);
  const [commenting, setCommenting] = useState(false);
  const [comment, setComment] = useState("");
  const touch = useMediaQuery(TOUCH_TYPING);
  const popoverRef = useRef<HTMLDivElement>(null);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  // Read by the listeners below without re-subscribing them.
  const commentingRef = useRef(false);
  useEffect(() => {
    commentingRef.current = commenting;
  }, [commenting]);

  const close = useCallback(() => {
    mark(null);
    setCommenting(false);
    setComment("");
    setHighlight(null);
  }, []);

  useEffect(() => {
    const thread = threadRef.current;
    if (!thread) return;
    // Measured once the gesture ends, so the button does not chase a drag.
    const measure = () => {
      if (commentingRef.current) return;
      const selection = window.getSelection();
      const text = selection?.toString().trim();
      if (!selection || selection.isCollapsed || !text || selection.rangeCount === 0) return setHighlight(null);
      const range = selection.getRangeAt(0);
      if (!messageContent(range.startContainer, thread) || !messageContent(range.endContainer, thread)) return setHighlight(null);
      setHighlight({ text, range: range.cloneRange(), ...anchor(range) });
    };
    const clearIfCollapsed = () => {
      if (!commentingRef.current && (window.getSelection()?.isCollapsed ?? true)) setHighlight(null);
    };
    // The comment input follows its passage; the bare button just goes.
    const follow = () => {
      if (commentingRef.current) setHighlight((current) => current && { ...current, ...anchor(current.range) });
      else setHighlight(null);
    };
    document.addEventListener("mouseup", measure);
    document.addEventListener("keyup", measure);
    document.addEventListener("selectionchange", clearIfCollapsed);
    thread.addEventListener("scroll", follow);
    window.addEventListener("resize", follow);
    return () => {
      document.removeEventListener("mouseup", measure);
      document.removeEventListener("keyup", measure);
      document.removeEventListener("selectionchange", clearIfCollapsed);
      thread.removeEventListener("scroll", follow);
      window.removeEventListener("resize", follow);
    };
  }, [threadRef]);

  // A click anywhere else abandons the comment, as Escape does.
  useEffect(() => {
    if (!commenting) return;
    const outside = (event: MouseEvent) => {
      if (!popoverRef.current?.contains(event.target as Node)) close();
    };
    document.addEventListener("mousedown", outside);
    return () => document.removeEventListener("mousedown", outside);
  }, [commenting, close]);

  useEffect(() => () => mark(null), []);

  // Grows with the comment, wrapping long lines, up to the stylesheet's
  // max-height; then it scrolls.
  useLayoutEffect(() => {
    const box = inputRef.current;
    if (!box) return;
    box.style.height = "";
    if (box.scrollHeight > box.clientHeight) box.style.height = `${box.scrollHeight + box.offsetHeight - box.clientHeight}px`;
  }, [comment, commenting]);

  if (!highlight) return null;
  const add = () => {
    onQuote({ quote: highlight.text, comment: comment.trim() });
    close();
  };
  if (commenting) {
    return (
      <div ref={popoverRef} className="quote-comment" style={{ top: highlight.top, left: highlight.left }}>
        <textarea
          ref={inputRef}
          autoFocus
          rows={1}
          value={comment}
          onChange={(event) => setComment(event.target.value)}
          onKeyDown={(event) => {
            if (event.key === "Escape") {
              event.preventDefault();
              close();
            } else if (enterSends(event.nativeEvent, touch)) {
              // Enter adds it, as Enter sends from the composer; on a touch
              // screen it is a newline there too, and Add adds.
              event.preventDefault();
              add();
            }
          }}
          enterKeyHint={touch ? "enter" : "done"}
          placeholder={t("quote.placeholder")}
          aria-label={t("quote.commentLabel")}
          title={t("quote.commentHint")}
        />
        {touch ? <button type="button" className="quote-comment-add" onClick={add}>{t("quote.add")}</button> : null}
      </div>
    );
  }
  return (
    <button
      type="button"
      className="quote-selection"
      style={{ top: highlight.top, left: highlight.left }}
      // Keep the selection alive until the click lands.
      onMouseDown={(event) => event.preventDefault()}
      onClick={() => {
        mark(highlight.range);
        window.getSelection()?.removeAllRanges();
        setCommenting(true);
      }}
    >
      {t("quote.chatAbout")}
    </button>
  );
}
