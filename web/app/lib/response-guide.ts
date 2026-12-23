import { english, type Translate } from "./i18n.ts";
import type { PendingInvocation } from "./protocol";

export function readableValue(value: unknown): unknown {
  // Strings can contain JSON, including a historically double-encoded request.
  // Decode for display only. The exact original is retained by the runtime.
  for (let i = 0; i < 3 && typeof value === "string"; i++) {
    try { value = JSON.parse(value); } catch { break; }
  }
  return value;
}
export function prettyValue(value: unknown): string {
  const decoded = readableValue(value);
  return typeof decoded === "string" ? decoded : JSON.stringify(decoded, null, 2) ?? "—";
}
export function exclusiveOutputs(invocation: PendingInvocation): string[] | null {
  const text = invocation.contract.trim().replace(/^\(\s*([^()]*)\s*\)$/, "$1").trim();
  if (!/^[\w.]+(?:\s*\|\s*[\w.]+)+$/.test(text)) return null;
  const names = text.split("|").map(s => s.trim());
  return names.every(name => Object.hasOwn(invocation.allowed_effects, name)) ? names : null;
}
export function fieldLabel(port: string): string {
  const name = port.split(".").at(-1) || port;
  return name.replace(/[_-]/g, " ").replace(/^./, c => c.toUpperCase());
}
/** Generic copy for a manual step, derived only from the invocation itself. */
export function responseGuide(invocation: PendingInvocation, t: Translate = english) {
  const promptSummary = invocation.prompt.split(/\n|(?<=[.!?])\s/)[0].trim();
  const fields = Object.keys(invocation.allowed_effects);
  return {
    title: fields.length === 1 ? t("guide.provide", { field: fieldLabel(fields[0]).toLowerCase() }) : t("guide.submit"),
    summary: promptSummary.length <= 220 ? promptSummary : t("guide.summary"),
    instructions: [t("guide.step1"), t("guide.step2")],
    next: t("guide.next"),
  };
}
