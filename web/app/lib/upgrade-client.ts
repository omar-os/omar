import { normalizeRuntimeUrl } from "./runtime-client.ts";

/**
 * Settings' Upgrade OMAR, the web side of `/v1/upgrade` (src/serve.rs). The
 * daemon starts `omar upgrade` outside its own session and that process
 * reports each stage to a file, so the restarted daemon reports how it ended.
 * Where the machine has an upgrade service, the daemon asks that instead.
 */

export type UpgradeStage =
  | "waiting"
  | "resolving"
  | "downloading"
  | "building"
  | "verifying"
  | "pausing"
  | "installing"
  | "restarting"
  | "done"
  | "failed";

export type UpgradeStatus = {
  id: string;
  /** What was asked for: "latest", "dev" or a version. */
  target: string;
  stage: UpgradeStage;
  pid: number;
  /** The version that started it. */
  from: string;
  /** The build being installed, once it runs: "v0.4.6 (omar 0.4.6)". */
  to: string | null;
  message: string | null;
  error: string | null;
};

export type UpgradeInfo = {
  version: string;
  /** The first 12 hex digits of the running build, which tells main apart from a release. */
  build: string | null;
  /** Why this daemon cannot upgrade itself from here, if it cannot. */
  refusal: string | null;
  status: UpgradeStatus | null;
};

/** A refusal from the daemon, with its status: 409 is an upgrade already running. */
export class UpgradeError extends Error {
  readonly status: number;
  constructor(message: string, status: number) {
    super(message);
    this.status = status;
  }
}

export async function fetchUpgrade(serveUrl: string): Promise<UpgradeInfo> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/upgrade`, {
    cache: "no-store",
    // Past the daemon's own wait for an upgrade service: a lost answer must not end the polling.
    signal: AbortSignal.timeout(10_000),
  });
  const body = (await response.json().catch(() => ({}))) as UpgradeInfo & { error?: string };
  if (!response.ok) throw new UpgradeError(body.error ?? `HTTP ${response.status}`, response.status);
  return body;
}

export async function startUpgrade(serveUrl: string, target: string): Promise<UpgradeStatus> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/upgrade`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ target }),
  });
  const body = (await response.json().catch(() => ({}))) as UpgradeStatus & { error?: string };
  if (!response.ok) throw new UpgradeError(body.error ?? `HTTP ${response.status}`, response.status);
  return body;
}

export type UpgradeChoice = "latest" | "version" | "dev";

/** What to send for the picker's choice; null while a version is still blank. */
export function upgradeTarget(choice: UpgradeChoice, version: string): string | null {
  if (choice !== "version") return choice;
  const trimmed = version.trim();
  return trimmed.length > 0 ? trimmed : null;
}

/**
 * The steps the progress bar walks for a target. `reconnecting` is the
 * page's own: the daemon is down while its session restarts.
 */
export function upgradeSteps(target: string): (UpgradeStage | "reconnecting")[] {
  const fetch: UpgradeStage[] = target === "dev" ? ["building"] : ["resolving", "downloading"];
  return ["waiting", ...fetch, "verifying", "pausing", "installing", "restarting", "reconnecting", "done"];
}

const LABELS: Record<UpgradeStage | "reconnecting", string> = {
  waiting: "Waiting for another upgrade",
  resolving: "Finding the release",
  downloading: "Downloading",
  building: "Building main from source",
  verifying: "Verifying the build",
  pausing: "Pausing running workflows",
  installing: "Installing",
  restarting: "Restarting sessions",
  reconnecting: "Reconnecting",
  done: "Done",
  failed: "Failed",
};

/**
 * Where the bar stands: the step reached, as a fraction of the steps, and
 * what it is doing, in English and as the stage it shows. `offline` while
 * the daemon does not answer.
 */
export function upgradeProgress(
  status: Pick<UpgradeStatus, "target" | "stage">,
  offline: boolean,
): { fraction: number; label: string; stage: UpgradeStage | "reconnecting" } {
  const steps = upgradeSteps(status.target);
  const stage = offline && status.stage !== "done" && status.stage !== "failed" ? "reconnecting" : status.stage;
  if (stage === "failed") return { fraction: 0, label: LABELS.failed, stage };
  const index = Math.max(0, steps.indexOf(stage));
  return { fraction: (index + 1) / steps.length, label: LABELS[stage], stage };
}

export function upgradeFinished(status: Pick<UpgradeStatus, "stage"> | null | undefined): boolean {
  return status?.stage === "done" || status?.stage === "failed";
}

/** "omar 0.4.6", with the build for main, which shares the release's version. */
export function describeBuild(info: Pick<UpgradeInfo, "version" | "build">): string {
  return info.build ? `omar ${info.version} (build ${info.build})` : `omar ${info.version}`;
}
