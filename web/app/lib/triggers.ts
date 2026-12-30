/** What decides whether a run's trigger buttons work, and what they send. */

import type { RunStatus, RunTriggers } from "./protocol-generated.ts";

/** Why a trigger cannot be used now, or null when it can. */
export type TriggerBlock = "viewOnly" | "offline" | "starting" | "paused" | "over";

/**
 * A run takes events only while it executes. Asked of the record's status, the
 * same field the run's other controls read; the daemon has the last word.
 */
export function triggerBlock({ status, readOnly, offline }: { status: RunStatus; readOnly: boolean; offline: boolean }): TriggerBlock | null {
  if (readOnly) return "viewOnly";
  if (offline) return "offline";
  switch (status) {
    case "running": return null;
    case "starting": return "starting";
    case "pausing":
    case "paused": return "paused";
    default: return "over";
  }
}

/** The values of `string in ["a","b"]`, or null for any other type. */
export function enumValues(type: string): string[] | null {
  if (!type.startsWith("string in ")) return null;
  try {
    const values: unknown = JSON.parse(type.slice("string in ".length));
    return Array.isArray(values) && values.every((value) => typeof value === "string") && values.length ? values : null;
  } catch {
    return null;
  }
}

/**
 * Where a webhook sender reaches the daemon: `omar up --url`, else the HTTPS
 * address this page itself came from (a proxy the daemon does not know of),
 * else this machine's own, which a sender on the internet cannot reach.
 */
export function hookBase(triggers: Pick<RunTriggers, "public_url" | "local_url">, serveUrl: string): { base: string; reachable: boolean } {
  if (triggers.public_url) return { base: triggers.public_url, reachable: true };
  if (serveUrl.startsWith("https://")) return { base: new URL(serveUrl).origin, reachable: true };
  return { base: triggers.local_url, reachable: false };
}
