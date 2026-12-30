/**
 * Keep a long-lived stream open only while the page is visible.
 *
 * Over HTTP/1.1 a browser allows 6 connections per host, shared by every tab
 * on it, and each open EventSource holds one for good. With six held, any
 * other request, such as the one that switches chats, waits until a stream
 * closes: a switch took ~14 s. A hidden tab shows nothing, so its stream is
 * closed and reopened on return. The caller's stream must replay on connect.
 *
 * `open` starts the stream and returns what closes it; `onHidden` is told
 * when it was closed for hiding. Returns what stops it for good.
 */
export function whileVisible(
  open: () => () => void,
  onHidden: () => void = () => {},
  page: Pick<Document, "visibilityState" | "addEventListener" | "removeEventListener"> | undefined =
    typeof document === "undefined" ? undefined : document,
): () => void {
  if (!page) return open();
  let close: (() => void) | null = page.visibilityState === "hidden" ? null : open();
  const toggle = () => {
    if (page.visibilityState === "hidden") {
      if (!close) return;
      close();
      close = null;
      onHidden();
    } else if (!close) {
      close = open();
    }
  };
  page.addEventListener("visibilitychange", toggle);
  return () => {
    page.removeEventListener("visibilitychange", toggle);
    close?.();
    close = null;
  };
}
