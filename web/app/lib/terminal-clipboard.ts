/**
 * The text of an OSC 52 clipboard write, as an agent sends it to copy (Claude
 * Code's "c to copy" on its sign-in link). `data` is what follows `52;`: the
 * selection, a semicolon, then base64. A query (`?`), an empty clear and
 * anything that is not base64 copy nothing; a query is never answered, so an
 * agent cannot read the operator's clipboard.
 */
export function osc52Text(data: string): string | null {
  const payload = data.slice(data.indexOf(";") + 1);
  if (!data.includes(";") || !payload || payload === "?") return null;
  try {
    const bytes = Uint8Array.from(atob(payload), (char) => char.charCodeAt(0));
    return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  } catch {
    return null;
  }
}

/** Puts `text` on the clipboard; false when the browser refuses. */
export async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    // Plain http to a remote host is not a secure context, so there is no
    // navigator.clipboard; the older command still works there.
  }
  const area = document.createElement("textarea");
  area.value = text;
  area.style.position = "fixed";
  area.style.opacity = "0";
  const focused = document.activeElement as HTMLElement | null;
  document.body.append(area);
  area.select();
  try {
    return document.execCommand("copy");
  } catch {
    return false;
  } finally {
    area.remove();
    focused?.focus();
  }
}
