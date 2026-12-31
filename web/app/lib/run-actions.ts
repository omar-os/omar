/** What decides whether a run's physical actions take events, and what they send. */

import type { RunStatus } from "./protocol-generated.ts";

/** Why no event can be sent now, or null when one can. */
export type ActionBlock = "offline" | "starting" | "paused" | "over";

/**
 * A run takes events only while it executes. Asked of the record's status, the
 * same field the run's other controls read; the daemon has the last word.
 */
export function actionBlock(status: RunStatus, offline: boolean): ActionBlock | null {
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
