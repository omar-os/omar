/**
 * What the composer adds to the operator's words before sending: quotes from
 * the thread ahead of them, attached images' paths after them. Kept as plain
 * text, so every assistant backend reads the same message.
 */

/** The quotes as markdown blockquotes, ahead of the operator's message. */
export function withQuotes(quotes: string[], request: string): string {
  if (quotes.length === 0) return request;
  const blocks = quotes.map((quote) => quote.split("\n").map((line) => `> ${line}`).join("\n"));
  return `${blocks.join("\n\n")}\n\n${request}`;
}

/** Splits the leading markdown blockquotes off a user message, for display. */
export function splitQuotes(text: string): { quotes: string[]; body: string } {
  const lines = text.split("\n");
  const quotes: string[] = [];
  let index = 0;
  for (;;) {
    let end = index;
    while (end < lines.length && lines[end].startsWith(">")) end++;
    if (end === index) break;
    quotes.push(lines.slice(index, end).map((line) => line.replace(/^> ?/, "")).join("\n"));
    index = end;
    // Separate quotes are separated by a blank line; text after one is the body.
    while (index < lines.length && lines[index] === "" && lines[index + 1]?.startsWith(">")) index++;
  }
  return { quotes, body: lines.slice(index).join("\n").trim() };
}

/** Image types the runtime accepts, which are those the backends can read. */
export const IMAGE_TYPES = ["image/png", "image/jpeg", "image/gif", "image/webp"];
/** Matches the runtime's own cap. */
export const MAX_IMAGE_BYTES = 10 * 1024 * 1024;

/** Why an image cannot be attached, if it cannot. */
export function attachmentRefusal(file: { name: string; type: string; size: number }): string | null {
  if (!IMAGE_TYPES.includes(file.type)) return `${file.name} is not a PNG, JPEG, GIF or WebP image.`;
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
