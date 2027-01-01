"use client";

import { type ComponentProps, createContext, useContext, useLayoutEffect, useRef, useState } from "react";
import Markdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import type { ChatFile, ChatMessage as ChatMessageModel } from "./lib/protocol";
import { isImageAttachment, splitAttachments, splitQuotes } from "./lib/composer";
import { FILE_TAG, isShownImage, placeFiles } from "./lib/files";
import { ChatImage } from "./chat-image";
import { FileWidget } from "./file-widget";
import { useT } from "./lib/i18n";

/**
 * A quote in a sent message, cut to a few lines so a message quoting several
 * long passages does not fill the thread. "Show more" opens it in place.
 */
function MessageQuote({ text }: { text: string }) {
  const ref = useRef<HTMLQuoteElement>(null);
  const t = useT();
  const [long, setLong] = useState(false);
  const [open, setOpen] = useState(false);
  // Whether the clamp hides anything, measured again whenever the thread's
  // width changes, as when a side pane opens.
  useLayoutEffect(() => {
    const quote = ref.current;
    if (!quote || open) return;
    const measure = () => setLong(quote.scrollHeight > quote.clientHeight + 1);
    measure();
    const observer = new ResizeObserver(measure);
    observer.observe(quote);
    return () => observer.disconnect();
  }, [text, open]);
  return (
    <>
      <blockquote ref={ref} className={`message-quote${open ? " open" : ""}`}>{text}</blockquote>
      {long ? (
        <button type="button" className="message-quote-more" aria-expanded={open} onClick={() => setOpen(!open)}>
          {open ? t("message.showLess") : t("message.showMore")}
        </button>
      ) : null}
    </>
  );
}

/** The chat a link opens: the main chat links chats as `?chat=<id>`. */
export function chatLink(href: string | undefined): string | null {
  return href?.match(/^\?chat=([\w-]+)$/)?.[1] ?? null;
}

/**
 * A link in a message. The web opens in a new tab, so Mission Control stays;
 * a chat opens in place, a footnote (`#…`) scrolls, and an address opens its
 * app. A link whose target `react-markdown` refused, such as `file:`, opens
 * nothing, so it is its text.
 */
export function MessageLink({ node, onOpenChat, ...link }: ComponentProps<"a"> & { node?: unknown; onOpenChat?: (id: string) => void }) {
  void node; // react-markdown's, not an attribute
  if (!link.href) return <>{link.children}</>;
  const chat = chatLink(link.href);
  if (chat) return <a {...link} className="chat-link" onClick={onOpenChat ? (event) => { event.preventDefault(); onOpenChat(chat); } : undefined} />;
  return <a {...link} {...(/^(#|mailto:|ircs?:|xmpp:)/i.test(link.href) ? {} : { target: "_blank", rel: "noopener noreferrer" })} />;
}

type FileUrl = (id: string, download: boolean) => string;
const ReplyFiles = createContext<{ files: ChatFile[]; fileUrl?: FileUrl }>({ files: [] });

/**
 * A file where the reply places it: an image as itself, any other as a banner.
 * Defined once and fed by context: a component made while rendering would be
 * remounted each time, closing the image's pop-up.
 */
function ReplyFile({ node }: { node?: { properties?: Record<string, unknown> } }) {
  const { files, fileUrl } = useContext(ReplyFiles);
  const file = files.find((f) => f.id === node?.properties?.dataFileId);
  if (!file) return null;
  const href = fileUrl?.(file.id, false);
  const downloadHref = fileUrl?.(file.id, true);
  return href && downloadHref && isShownImage(file.name)
    ? <ChatImage key={href} name={file.name} size={file.size} alt={String(node?.properties?.dataAlt ?? "")} src={href} downloadHref={downloadHref} />
    : <FileWidget name={file.name} size={file.size} href={href} downloadHref={downloadHref} />;
}

/**
 * Chat messages are markdown — participants write bold, inline code, fenced
 * diagrams and lists, and reads as noise unrendered.
 *
 * `react-markdown` does not render raw HTML, which matters here: this is model
 * output relayed from an agent, so it is not trusted enough to inject.
 */
/**
 * `queued`: the operator sent this while the assistant was still answering an
 * earlier message, so it waits behind that turn.
 *
 * `imageUrl`: where to show an attachment from, given the path the
 * message carries for the assistant; null leaves the path as text.
 *
 * `fileUrl`: where to open, or with `download` save, a file the assistant
 * attached; without it the file is listed but offers no actions. A file shows
 * where the reply links it (`[the plan](file:plan.pdf)`), and any it doesn't
 * place follows the text. An image shows as itself, anything else as a banner.
 */
export function ChatMessage({ message, queued = false, imageUrl, fileUrl, onOpenChat, onRestart }: {
  message: ChatMessageModel;
  queued?: boolean;
  imageUrl?: (path: string) => string | null;
  fileUrl?: FileUrl;
  /** Opens a chat a reply links to as `[name](?chat=<id>)`, in place. */
  onOpenChat?: (id: string) => void;
  /** Restarts the assistant, offered under a notice that it stopped. */
  onRestart?: () => void;
}) {
  const t = useT();
  if (message.interrupted) {
    // A status line under the turn, as Claude Code marks one it interrupted.
    const detail = message.text.replace(/^Interrupted/, "");
    return (
      <p className="turn-interrupted">
        <span aria-hidden="true">⎿</span>
        <strong>{t("message.interrupted")}</strong>
        {detail ? <span>{detail}</span> : null}
      </p>
    );
  }
  const operator = message.role === "operator";
  const { body, paths } = operator ? splitAttachments(message.text) : { body: message.text, paths: [] };
  const parts = operator ? splitQuotes(body) : [{ kind: "text" as const, text: body }];
  // Reply files have separate metadata.
  const files = operator ? [] : message.files ?? [];
  const attachments = paths.map((path) => ({ path, url: imageUrl?.(path) ?? null }));
  return (
    <article
      className={`message ${message.role === "operator" ? "operator" : "assistant"}${message.progress ? " progress" : ""}`}
    >
      <span aria-hidden="true">{message.role === "operator" ? t("message.youBadge") : "O"}</span>
      {/* One column for the label and one for everything else. Adding a third
          child put the text in the label's 28px column, which broke it onto a
          line per word. */}
      <div className="message-content">
        <div className="message-author">
          {message.role === "operator" ? t("message.you") : "OMAR"}
          {queued ? <span className="message-queued" title={t("message.queuedHint")}>{t("message.queued")}</span> : null}
        </div>
        {message.selection.length > 0 ? (
          // Kept on the message so the thread still shows what "this one" meant.
          <p className="message-selection">[{message.selection.join(", ")}]</p>
        ) : null}
        <ReplyFiles.Provider value={{ files, fileUrl }}>{parts.map((part, index) => part.kind === "quote"
          ? <MessageQuote key={index} text={part.text} />
          : (
            <div key={index} className="message-body">
              <Markdown
                remarkPlugins={[remarkGfm]}
                rehypePlugins={[placeFiles(files)]}
                components={{ [FILE_TAG]: ReplyFile, a: (props: ComponentProps<"a">) => <MessageLink {...props} onOpenChat={onOpenChat} /> } as Components}
              >{part.text}</Markdown>
            </div>
          ))}</ReplyFiles.Provider>
        {onRestart ? (
          <button type="button" className="restart-button" onClick={onRestart}>{t("backend.restartAssistant")}</button>
        ) : null}
        {attachments.some((image) => image.url) ? (
          <div className="message-images">
            {attachments.map(({ path, url }) => {
              if (!url) return null;
              const name = path.split(/[\\/]/).pop() ?? path;
              // Images enlarge in place. Other files download.
              return isImageAttachment(path)
                ? <ChatImage key={url} name={name} alt={t("message.attachedImage")} src={url} downloadHref={url} />
                : <a key={path} href={url} download target="_blank" rel="noreferrer" title={path}><span>{name}</span></a>;
            })}
          </div>
        ) : null}
        {attachments.filter((image) => !image.url).map(({ path }) => (
          <p key={path} className="message-selection">[Attached file: {path}]</p>
        ))}
      </div>
    </article>
  );
}
