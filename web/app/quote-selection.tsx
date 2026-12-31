"use client";

import { useCallback, useEffect, useLayoutEffect, useRef, useState, type RefObject } from "react";
import { enterSends, TOUCH_TYPING, type QuoteItem } from "./lib/composer";
import { useMediaQuery } from "./chat-history";
import { useT } from "./lib/i18n";

/** Text the operator highlighted in a message, the range it spans, and whether a finger did it. */
type Highlight = { text: string; range: Range; top: number; left: number; byTouch: boolean };

/** How long a touch selection holds still before the button shows, in ms. */
const SETTLE_MS = 300;
/** Below a touch selection, the room its drag handles take, in px. */
const HANDLES = 28;
const GAP = 8;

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
 * Where a touch selection's button or comment box goes, kept on the part of the
 * screen the keyboard leaves. The button goes below the passage, clear of the
 * handles: the phone draws its own Copy menu above. That menu is gone by the
 * time the comment box opens, which goes above, or below where there is no room.
 */
function placeByTouch(element: HTMLElement, range: Range, thread: HTMLElement, commenting: boolean) {
  const rect = range.getBoundingClientRect();
  const { offsetWidth: width, offsetHeight: height } = element;
  const view = window.visualViewport;
  const minTop = (view?.offsetTop ?? 0) + GAP;
  const maxTop = minTop + (view?.height ?? window.innerHeight) - height - 2 * GAP;
  const minLeft = (view?.offsetLeft ?? 0) + GAP;
  const maxLeft = minLeft + (view?.width ?? window.innerWidth) - width - 2 * GAP;
  let top = Math.min(rect.bottom, thread.getBoundingClientRect().bottom) + HANDLES;
  if (commenting) {
    top = rect.top - height - GAP;
    if (top < minTop) top = rect.bottom + GAP;
  }
  element.style.top = `${Math.max(minTop, Math.min(top, maxTop))}px`;
  element.style.left = `${Math.max(minLeft, Math.min(rect.left + rect.width / 2 - width / 2, maxLeft))}px`;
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
  const buttonRef = useRef<HTMLButtonElement>(null);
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
    // By the last pointer, not the screen: a tablet can have a mouse.
    let byTouch = window.matchMedia(TOUCH_TYPING).matches;
    // A finger is on the button, which may clear the selection before the click.
    let held = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    // Measured once the gesture ends, so the button does not chase a drag.
    const measure = () => {
      if (commentingRef.current) return;
      const selection = window.getSelection();
      const text = selection?.toString().trim();
      if (!selection || selection.isCollapsed || !text || selection.rangeCount === 0) return setHighlight(null);
      const range = selection.getRangeAt(0);
      if (!messageContent(range.startContainer, thread) || !messageContent(range.endContainer, thread)) return setHighlight(null);
      if (byTouch) {
        const rect = range.getBoundingClientRect();
        const shown = thread.getBoundingClientRect();
        if (rect.bottom <= shown.top || rect.top >= shown.bottom) return setHighlight(null);
      }
      setHighlight({ text, range: range.cloneRange(), ...anchor(range), byTouch });
    };
    // A long press and its handles end with no event of their own, so a touch
    // selection is measured once nothing has moved for a moment.
    const settle = () => {
      clearTimeout(timer);
      timer = setTimeout(() => {
        if (!held) measure();
      }, SETTLE_MS);
    };
    const gestureEnded = () => (byTouch ? settle() : measure());
    const selectionChanged = () => {
      if (commentingRef.current) return;
      const collapsed = window.getSelection()?.isCollapsed ?? true;
      if (!byTouch) {
        if (collapsed) setHighlight(null);
        return;
      }
      // Out of the way while the handles move. A cleared selection waits: it may
      // be the tap on the button that cleared it.
      if (!collapsed && !held) setHighlight(null);
      settle();
    };
    // The comment input follows its passage; the bare button just goes, and on
    // a touch screen comes back once the scroll ends.
    const follow = () => {
      if (commentingRef.current) return setHighlight((current) => current && { ...current, ...anchor(current.range) });
      setHighlight(null);
      if (byTouch) settle();
    };
    // The phone's keyboard moves only the visual viewport on iOS.
    const followKeyboard = () => {
      if (byTouch) follow();
    };
    const pointerDown = (event: PointerEvent) => {
      byTouch = event.pointerType !== "mouse";
      // No button left over from a scroll in the middle of a mouse drag.
      if (!byTouch) clearTimeout(timer);
      held = byTouch && !!buttonRef.current?.contains(event.target as Node);
    };
    const pointerEnd = () => {
      if (!held) return;
      held = false;
      settle();
    };
    document.addEventListener("pointerdown", pointerDown, true);
    document.addEventListener("pointerup", pointerEnd);
    document.addEventListener("pointercancel", pointerEnd);
    document.addEventListener("mouseup", gestureEnded);
    document.addEventListener("keyup", gestureEnded);
    document.addEventListener("selectionchange", selectionChanged);
    thread.addEventListener("scroll", follow);
    window.addEventListener("resize", follow);
    window.visualViewport?.addEventListener("resize", followKeyboard);
    window.visualViewport?.addEventListener("scroll", followKeyboard);
    return () => {
      clearTimeout(timer);
      document.removeEventListener("pointerdown", pointerDown, true);
      document.removeEventListener("pointerup", pointerEnd);
      document.removeEventListener("pointercancel", pointerEnd);
      document.removeEventListener("mouseup", gestureEnded);
      document.removeEventListener("keyup", gestureEnded);
      document.removeEventListener("selectionchange", selectionChanged);
      thread.removeEventListener("scroll", follow);
      window.removeEventListener("resize", follow);
      window.visualViewport?.removeEventListener("resize", followKeyboard);
      window.visualViewport?.removeEventListener("scroll", followKeyboard);
    };
  }, [threadRef]);

  // A click anywhere else abandons the comment, as Escape does.
  useEffect(() => {
    if (!commenting) return;
    const outside = (event: MouseEvent) => {
      if (!popoverRef.current?.contains(event.target as Node)) close();
    };
    // iOS sends no mouse events for a tap on plain text. A scroll ends in
    // pointercancel, so it keeps the comment.
    const tappedOutside = (event: PointerEvent) => {
      if (event.pointerType === "touch") outside(event);
    };
    document.addEventListener("mousedown", outside);
    document.addEventListener("pointerup", tappedOutside);
    return () => {
      document.removeEventListener("mousedown", outside);
      document.removeEventListener("pointerup", tappedOutside);
    };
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

  // After the effect above: the box's height decides where it fits.
  useLayoutEffect(() => {
    const element = commenting ? popoverRef.current : buttonRef.current;
    if (highlight?.byTouch && element && threadRef.current) placeByTouch(element, highlight.range, threadRef.current, commenting);
  }, [highlight, comment, commenting, threadRef]);

  if (!highlight) return null;
  const { byTouch } = highlight;
  const floating = (name: string) => ({
    className: byTouch ? `${name} by-touch` : name,
    style: byTouch ? undefined : { top: highlight.top, left: highlight.left },
  });
  const add = () => {
    onQuote({ quote: highlight.text, comment: comment.trim() });
    close();
  };
  if (commenting) {
    return (
      <div ref={popoverRef} {...floating("quote-comment")}>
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
      ref={buttonRef}
      type="button"
      {...floating("quote-selection")}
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
