/**
 * What the composer adds to the operator's words before sending: quotes from
 * the thread ahead of them, attached files' paths after them. Kept as plain
 * text, so every assistant backend reads the same message.
 */

/** A passage quoted from the thread, with what the operator said about it. */
export type QuoteItem = { quote: string; comment: string };

/**
 * Each quote as a markdown blockquote followed by the operator's comment on
 * it, all ahead of the message itself.
 */
export function withQuotes(items: QuoteItem[], request: string): string {
  const blocks = items.map(({ quote, comment }) => {
    const block = quote.split("\n").map((line) => `> ${line}`).join("\n");
    return comment.trim() ? `${block}\n\n${comment.trim()}` : block;
  });
  return [...blocks, request].filter(Boolean).join("\n\n");
}

/** A user message in display order: its blockquotes and the text between them. */
export type MessagePart = { kind: "quote" | "text"; text: string };

/**
 * Splits a user message into quotes and text, for display. Lines inside a
 * fenced code block are never a quote. Fences follow CommonMark: ``` or ~~~,
 * closed only by a run of the same character at least as long.
 */
export function splitQuotes(text: string): MessagePart[] {
  const parts: MessagePart[] = [];
  let fence: string | null = null;
  for (const line of text.split("\n")) {
    const marker = /^ {0,3}(`{3,}|~{3,})/.exec(line)?.[1];
    if (fence === null) {
      if (marker) fence = marker;
    } else if (marker && marker[0] === fence[0] && marker.length >= fence.length && line.trim() === marker) {
      fence = null;
    }
    const kind = fence === null && line.startsWith(">") ? "quote" : "text";
    const content = kind === "quote" ? line.replace(/^> ?/, "") : line;
    const last = parts[parts.length - 1];
    if (last?.kind === kind) last.text += `\n${content}`;
    else parts.push({ kind, text: content });
  }
  return parts
    // Only blank lines go: leading spaces can make the first line code.
    .map((part) => (part.kind === "text" ? { ...part, text: part.text.replace(/^(?:[ \t]*\n)+/, "").trimEnd() } : part))
    .filter((part) => part.text !== "");
}

export function isImageAttachment(path: string): boolean {
  return /\.(png|jpg|gif|webp)$/.test(path);
}

export const MAX_ATTACHMENT_BYTES = 10 * 1024 * 1024;

/** Why a file cannot be attached, if it cannot. */
export function attachmentRefusal(file: { name: string; type: string; size: number }): string | null {
  if (file.size > MAX_ATTACHMENT_BYTES) return `${file.name} is larger than 10 MB.`;
  return null;
}

/**
 * The saved files' paths, after the message. The assistant runs on this
 * machine, so a path is all it needs to open one.
 */
export function withAttachments(text: string, paths: string[]): string {
  if (paths.length === 0) return text;
  return [text, paths.map((path) => `[Attached ${isImageAttachment(path) ? "image" : "file"}: ${path}]`).join("\n")].filter(Boolean).join("\n\n");
}

const ATTACHED = /^\[Attached (?:image|file): (.+)\]$/;

/** Splits the attached files' paths off the end of a user message, for display. */
export function splitAttachments(text: string): { body: string; paths: string[] } {
  const lines = text.split("\n");
  const paths: string[] = [];
  let match;
  while (lines.length > 0 && (match = ATTACHED.exec(lines[lines.length - 1]))) {
    paths.unshift(match[1]);
    lines.pop();
  }
  return { body: lines.join("\n").trimEnd(), paths };
}

/**
 * The file name the runtime serves a saved file under, if `path` is one it
 * saved: `<uuid>.<extension>`, as `POST /v1/chat/attachments` names them.
 */
export function attachmentName(path: string): string | null {
  const name = path.split(/[\\/]/).pop() ?? "";
  return /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.[a-z0-9]{1,20}$/.test(name) ? name : null;
}

/**
 * Screens typed on by touch: no hovering pointer, a coarse one. There Enter
 * writes a new line, since an on-screen keyboard has no Shift+Enter worth
 * reaching for, and the Send button sends. A mouse or trackpad as the primary
 * pointer means a desktop (touchscreen laptops included), where Enter sends.
 * No media query can see a hardware keyboard, so an iPad with one still counts
 * as touch; Cmd+Enter sends there, as Ctrl/Cmd+Enter does everywhere.
 */
export const TOUCH_TYPING = "(hover: none) and (pointer: coarse)";

/**
 * Whether this keydown sends the message (or adds the comment) rather than
 * being left to the textarea. Plain Enter sends except on a touch screen;
 * Ctrl/Cmd+Enter always sends; Shift+Enter never does, nor Enter mid-IME
 * composition, where it picks a candidate.
 */
export function enterSends(
  event: { key: string; shiftKey: boolean; ctrlKey: boolean; metaKey: boolean; isComposing: boolean; keyCode: number },
  touch: boolean,
): boolean {
  if (event.key !== "Enter" || event.isComposing || event.keyCode === 229 || event.shiftKey) return false;
  return event.ctrlKey || event.metaKey || !touch;
}

/**
 * What the composer holds for one chat, kept in the browser so a reload, a
 * discarded tab or a lost sign-in does not lose it. Files are kept once the
 * runtime has saved them (by their path); one still uploading is not, as its
 * bytes lived only in the page.
 */
export type ComposerDraft = {
  text: string;
  quotes: QuoteItem[];
  attachments: { name: string; path: string; isImage: boolean }[];
};

/** Per session (the runtime's address) and chat. */
export function draftKey(session: string, chat: string): string {
  return `omar-draft:${session}:${chat}`;
}

/** The chat's saved draft, if there is a readable one. */
export function loadDraft(storage: Pick<Storage, "getItem"> | null, session: string, chat: string): ComposerDraft | null {
  try {
    const raw = storage?.getItem(draftKey(session, chat));
    if (!raw) return null;
    const value = JSON.parse(raw) as Partial<ComposerDraft>;
    const text = typeof value.text === "string" ? value.text : "";
    const quotes = Array.isArray(value.quotes)
      ? value.quotes.filter((item): item is QuoteItem => typeof item?.quote === "string" && typeof item?.comment === "string")
      : [];
    const attachments = Array.isArray(value.attachments)
      ? value.attachments.filter((item) => typeof item?.name === "string" && typeof item?.path === "string")
        .map((item) => ({ name: item.name, path: item.path, isImage: item.isImage === true }))
      : [];
    return text || quotes.length || attachments.length ? { text, quotes, attachments } : null;
  } catch {
    return null;
  }
}

/** Keeps the draft, or forgets it once empty (as after sending). */
export function saveDraft(storage: Pick<Storage, "setItem" | "removeItem"> | null, session: string, chat: string, draft: ComposerDraft): void {
  try {
    const key = draftKey(session, chat);
    if (draft.text || draft.quotes.length || draft.attachments.length) storage?.setItem(key, JSON.stringify(draft));
    else storage?.removeItem(key);
  } catch {
    // Full, or storage is off (a private window): the draft lives in the page only.
  }
}
