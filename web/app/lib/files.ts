/**
 * Files in Mission Control: what kind a file is, by its name, and where in a
 * reply the assistant placed the files it attached.
 */

import type { ChatFile } from "./protocol.ts";

export type FileKind = "document" | "image" | "archive" | "code" | "other";

const KINDS: Record<Exclude<FileKind, "other">, string[]> = {
  document: ["pdf", "doc", "docx", "odt", "rtf", "pages", "epub", "ppt", "pptx", "odp", "key", "xls", "xlsx", "ods", "numbers"],
  image: ["png", "jpg", "jpeg", "gif", "webp", "svg", "bmp", "ico", "tif", "tiff", "heic", "avif"],
  archive: ["zip", "tar", "gz", "tgz", "bz2", "xz", "zst", "7z", "rar"],
  code: ["txt", "md", "csv", "tsv", "log", "json", "jsonl", "yaml", "yml", "toml", "xml", "html", "css", "js", "mjs", "ts", "tsx", "jsx", "py", "rs", "go", "java", "kt", "c", "h", "cpp", "hpp", "rb", "sh", "sql", "ini", "omar", "lean"],
};

function extension(name: string): string {
  const base = name.split("/").pop() ?? "";
  const dot = base.lastIndexOf(".");
  return dot > 0 ? base.slice(dot + 1).toLowerCase() : "";
}

/** Which generic icon a file gets. */
export function fileKind(name: string): FileKind {
  const ext = extension(name);
  for (const [kind, extensions] of Object.entries(KINDS)) {
    if (extensions.includes(ext)) return kind as FileKind;
  }
  return "other";
}

/** Whether the chat shows this file as an image: the types the runtime serves for display, so not SVG. */
export function isShownImage(name: string): boolean {
  return ["png", "jpg", "jpeg", "gif", "webp"].includes(extension(name));
}

/** The type as the banner reads it: the extension, such as "PDF", else "File". */
export function fileTypeLabel(name: string): string {
  return extension(name).toUpperCase() || "File";
}

/**
 * The attached file a link names, if any. The assistant places a file with a
 * markdown link whose target is `file:` and the file's name, such as
 * `[the plan](file:plan.pdf)`; a name with spaces is `%20`-encoded or the
 * target wrapped in `<…>`.
 */
export function linkedFile(href: unknown, files: ChatFile[]): ChatFile | null {
  if (typeof href !== "string" || !href.startsWith("file:")) return null;
  let name = href.slice("file:".length);
  try { name = decodeURIComponent(name); } catch { /* not encoded: use as written */ }
  return files.find((file) => file.name === name) ?? null;
}

/** The tag a placed file renders as; `ChatMessage` maps it to the image or banner. */
export const FILE_TAG = "chat-file";

type Node = { type: string; tagName?: string; properties?: Record<string, unknown>; children?: Node[]; value?: string };

/**
 * A rehype plugin: each `file:` link or image that names an attached file
 * becomes that file where it stands. One naming no attached file is left as
 * its text, since its target opens nothing. So is every other image: only an
 * attached file is ever loaded. A link around a placed file is dropped, as the
 * file has controls of its own. Files the text doesn't place follow it, so
 * none is lost.
 */
export function placeFiles(files: ChatFile[]) {
  return () => (tree: Node) => {
    const placed = new Set<string>();
    const place = (file: ChatFile, alt?: unknown): Node => ({ type: "element", tagName: FILE_TAG, properties: { dataFileId: file.id, dataAlt: alt }, children: [] });
    const holdsFile = (node: Node): boolean => node.tagName === FILE_TAG || !!node.children?.some(holdsFile);
    const walk = (node: Node) => {
      if (!node.children) return;
      node.children = node.children.flatMap((child) => {
        const href = child.type === "element" && child.tagName === "a" ? child.properties?.href : undefined;
        if (typeof href === "string" && href.startsWith("file:")) {
          const file = linkedFile(href, files);
          if (!file) {
            walk(child);
            return child.children ?? [];
          }
          placed.add(file.id);
          return [place(file)];
        }
        if (child.type === "element" && child.tagName === "img") {
          const alt = child.properties?.alt;
          const file = linkedFile(child.properties?.src, files);
          if (!file) return [{ type: "text", value: String(alt ?? "") }];
          placed.add(file.id);
          return [place(file, alt)];
        }
        walk(child);
        if (child.tagName === "a" && holdsFile(child)) return child.children ?? [];
        return [child];
      });
    };
    walk(tree);
    tree.children = [...(tree.children ?? []), ...files.filter((file) => !placed.has(file.id)).map((file) => place(file))];
  };
}
