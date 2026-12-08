/**
 * What the composer adds to the operator's words before sending: quotes from
 * the thread ahead of them, attached images' paths after them. Kept as plain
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
 * fenced code block are never a quote.
 */
export function splitQuotes(text: string): MessagePart[] {
  const parts: MessagePart[] = [];
  let fenced = false;
  for (const line of text.split("\n")) {
    if (line.trimStart().startsWith("```")) fenced = !fenced;
    const kind = !fenced && line.startsWith(">") ? "quote" : "text";
    const content = kind === "quote" ? line.replace(/^> ?/, "") : line;
    const last = parts[parts.length - 1];
    if (last?.kind === kind) last.text += `\n${content}`;
    else parts.push({ kind, text: content });
  }
  return parts
    .map((part) => (part.kind === "text" ? { ...part, text: part.text.trim() } : part))
    .filter((part) => part.text !== "");
}

/** Image types the runtime accepts, which are those the backends can read. */
export const IMAGE_TYPES = ["image/png", "image/jpeg", "image/gif", "image/webp"];
/** Matches the runtime's own cap. */
export const MAX_IMAGE_BYTES = 10 * 1024 * 1024;

/**
 * An image's type, from its name when the browser gave none, as some file
 * managers' drags do. The runtime judges the bytes anyway.
 */
function imageType(file: { name: string; type: string }): string {
  if (file.type) return file.type;
  const extension = /\.(png|jpe?g|gif|webp)$/i.exec(file.name)?.[1].toLowerCase();
  return extension ? `image/${extension === "jpg" ? "jpeg" : extension}` : "";
}

/** Why an image cannot be attached, if it cannot. */
export function attachmentRefusal(file: { name: string; type: string; size: number }): string | null {
  if (!IMAGE_TYPES.includes(imageType(file))) return `${file.name} is not a PNG, JPEG, GIF or WebP image.`;
  if (file.size > MAX_IMAGE_BYTES) return `${file.name} is larger than 10 MB.`;
  return null;
}

/**
 * The saved images' paths, after the message. The assistant runs on this
 * machine, so a path is all it needs to open one.
 */
export function withAttachments(text: string, paths: string[]): string {
  if (paths.length === 0) return text;
  return `${text}\n\n${paths.map((path) => `[Attached image: ${path}]`).join("\n")}`;
}

const ATTACHED = /^\[Attached image: (.+)\]$/;

/** Splits the attached images' paths off the end of a user message, for display. */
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
 * The file name the runtime serves a saved image under, if `path` is one it
 * saved: `<uuid>.<extension>`, as `POST /v1/chat/attachments` names them.
 */
export function attachmentName(path: string): string | null {
  const name = path.split(/[\\/]/).pop() ?? "";
  return /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\.(png|jpg|gif|webp)$/.test(name) ? name : null;
}
