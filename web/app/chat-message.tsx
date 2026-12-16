"use client";

import Markdown from "react-markdown";
import remarkGfm from "remark-gfm";
import type { ChatMessage as ChatMessageModel } from "./lib/protocol";
import { splitAttachments, splitQuotes } from "./lib/composer";
import { formatFileSize } from "./lib/runtime-client";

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
 * `imageUrl`: where to show an attached image from, given the path the
 * message carries for the assistant; null leaves the path as text.
 *
 * `fileUrl`: where to open, or with `download` save, a file the assistant
 * attached; without it the file is listed but offers no actions.
 */
export function ChatMessage({ message, queued = false, imageUrl, fileUrl }: {
  message: ChatMessageModel;
  queued?: boolean;
  imageUrl?: (path: string) => string | null;
  fileUrl?: (id: string, download: boolean) => string;
}) {
  const operator = message.role === "operator";
  const { body, paths } = operator ? splitAttachments(message.text) : { body: message.text, paths: [] };
  const parts = operator ? splitQuotes(body) : [{ kind: "text" as const, text: body }];
  const images = paths.map((path) => ({ path, url: imageUrl?.(path) ?? null }));
  return (
    <article
      className={`message ${message.role === "operator" ? "operator" : "assistant"}${message.progress ? " progress" : ""}`}
    >
      <span aria-hidden="true">{message.role === "operator" ? "YOU" : "O"}</span>
      {/* One column for the label and one for everything else. Adding a third
          child put the text in the label's 28px column, which broke it onto a
          line per word. */}
      <div className="message-content">
        <div className="message-author">
          {message.role === "operator" ? "You" : "OMAR"}
          {queued ? <span className="message-queued" title="Delivered after the assistant's current reply">Queued</span> : null}
        </div>
        {message.selection.length > 0 ? (
          // Kept on the message so the thread still shows what "this one" meant.
          <p className="message-selection">[{message.selection.join(", ")}]</p>
        ) : null}
        {parts.map((part, index) => part.kind === "quote"
          ? <blockquote key={index} className="message-quote">{part.text}</blockquote>
          : (
            <div key={index} className="message-body">
              <Markdown remarkPlugins={[remarkGfm]}>{part.text}</Markdown>
            </div>
          ))}
        {images.some((image) => image.url) ? (
          <div className="message-images">
            {images.map(({ path, url }) => url ? (
              // Opens full size in a new tab.
              <a key={path} href={url} target="_blank" rel="noreferrer" title={path}>
                {/* eslint-disable-next-line @next/next/no-img-element */}
                <img src={url} alt="Attached image" loading="lazy" />
              </a>
            ) : null)}
          </div>
        ) : null}
        {images.filter((image) => !image.url).map(({ path }) => (
          <p key={path} className="message-selection">[Attached image: {path}]</p>
        ))}
        {message.files?.length ? (
          <ul className="message-files" aria-label="Attached files">
            {message.files.map((file) => (
              <li key={file.id}>
                <span className="message-file-name" title={file.name}>{file.name}</span>
                <span className="message-file-size">{formatFileSize(file.size)}</span>
                {fileUrl ? (
                  <span className="message-file-actions">
                    {/* A PDF or image opens in a new tab; anything else is saved. */}
                    <a href={fileUrl(file.id, false)} target="_blank" rel="noreferrer" aria-label={`Open ${file.name}`}>Open</a>
                    <a href={fileUrl(file.id, true)} download={file.name} aria-label={`Download ${file.name}`}>Download</a>
                  </span>
                ) : null}
              </li>
            ))}
          </ul>
        ) : null}
      </div>
    </article>
  );
}
