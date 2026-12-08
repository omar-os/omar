"use client";

import Markdown from "react-markdown";
import remarkGfm from "remark-gfm";
import type { ChatMessage as ChatMessageModel } from "./lib/protocol";
import { splitQuotes } from "./lib/composer";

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
 */
export function ChatMessage({ message, queued = false }: { message: ChatMessageModel; queued?: boolean }) {
  const { quotes, body } = message.role === "operator" ? splitQuotes(message.text) : { quotes: [], body: message.text };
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
        {quotes.map((quote, index) => <blockquote key={index} className="message-quote">{quote}</blockquote>)}
        <div className="message-body">
          <Markdown remarkPlugins={[remarkGfm]}>{body}</Markdown>
        </div>
      </div>
    </article>
  );
}
