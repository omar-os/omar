import { normalizeRuntimeUrl } from "./runtime-client.ts";

/**
 * The Secrets page's side of `/v1/secrets` (src/vault/web.rs). Values only
 * ever go to the daemon: nothing it answers holds one, so nothing here can
 * show one after it is saved.
 */

/** A saved workflow whose `env NAME(...) = vault("id")` line reads a secret. */
export type SecretUse = { name: string; chat: string; chatTitle: string };

export type Secret = {
  name: string;
  /** Its last four characters, or null for a value too short to hint at. */
  last4: string | null;
  /** When it was last set, in Unix seconds, if the vault knows. */
  changed: number | null;
  workflows: SecretUse[];
  /** Where an entry OMAR owns is changed; null for the operator's own. */
  managedBy: "backends" | "slack" | "omar" | null;
};

export type Secrets = {
  /** Whether root has a password, which the vault needs. */
  password: boolean;
  unlocked: boolean;
  secrets: Secret[];
  /** Backends whose API key the vault can hold, and the variable their agents get. */
  backends: { backend: string; var: string }[];
};

/** A refusal from the daemon, with its status: 401 means signed out. */
export class SecretsError extends Error {
  readonly status: number;
  constructor(message: string, status: number) {
    super(message);
    this.status = status;
  }
}

export async function fetchSecrets(serveUrl: string): Promise<Secrets> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/secrets`, { cache: "no-store" });
  if (!response.ok) throw new SecretsError(await readError(response), response.status);
  return (await response.json()) as Secrets;
}

/** Root's first password. Answers with what to sign in with next time. */
export async function setPassword(serveUrl: string, password: string): Promise<string> {
  const body = (await post(serveUrl, "/password", { password })) as { message?: string };
  return body.message ?? "Password set.";
}

/** Add a secret, or with `replace` rotate one: never both by accident. */
export async function saveSecret(serveUrl: string, name: string, value: string, replace: boolean): Promise<void> {
  await post(serveUrl, "", { name, value, replace });
}

export async function removeSecret(serveUrl: string, name: string): Promise<void> {
  await post(serveUrl, "/remove", { name });
}

/**
 * How saving a backend's key went: stored once its test prompt worked, or,
 * with `untested`, stored though the prompt never reached the vendor (why).
 * A key whose prompt failed is refused (422), and not stored.
 */
export type BackendKeySaved = { saved: string; untested?: string };

/** A backend's API key, kept in the vault at `backends/<backend>` once its test prompt works. */
export async function saveBackendKey(serveUrl: string, backend: string, value: string): Promise<BackendKeySaved> {
  return (await post(serveUrl, "/backend", { backend, value })) as BackendKeySaved;
}

/** What the Backends page says once a backend's key is saved. */
export function backendKeyNote(label: string, result: BackendKeySaved): string {
  return result.untested
    ? `Saved ${label}'s API key in the vault, but could not test it: ${result.untested}`
    : `${label}'s API key works: its test prompt answered. Saved in the vault.`;
}

export async function removeBackendKey(serveUrl: string, backend: string): Promise<void> {
  await post(serveUrl, "/backend/remove", { backend });
}

/** Where a secret OMAR owns is changed instead of here. */
export function managedNote(managedBy: Secret["managedBy"]): string | null {
  switch (managedBy) {
    case "backends":
      return "A backend's API key: change it on the Backends page.";
    case "slack":
      return "Slack's: change it with omar messaging slack login.";
    case "omar":
      return "OMAR's own.";
    default:
      return null;
  }
}

/** "…1234", or a word for a value too short to hint at. */
export function hint(secret: Pick<Secret, "last4">): string {
  return secret.last4 === null ? "(short)" : `…${secret.last4}`;
}

/** When a secret was last set, said plainly; `now` in milliseconds. */
export function describeChanged(changed: number | null, now = Date.now()): string {
  if (changed === null) return "—";
  const seconds = Math.max(0, Math.floor(now / 1000) - changed);
  if (seconds < 60) return "just now";
  if (seconds < 3600) return `${Math.floor(seconds / 60)} min ago`;
  if (seconds < 86_400) return `${Math.floor(seconds / 3600)} h ago`;
  return new Date(changed * 1000).toISOString().slice(0, 10);
}

/** What deleting a secret breaks, or null when no saved workflow reads it. */
export function deleteWarning(secret: Pick<Secret, "name" | "workflows">): string | null {
  const names = [...new Set(secret.workflows.map((use) => use.name))];
  if (names.length === 0) return null;
  const list = names.length === 1 ? names[0] : `${names.slice(0, -1).join(", ")} and ${names.at(-1)}`;
  return `${list} ${names.length === 1 ? "reads" : "read"} ${secret.name}: ${names.length === 1 ? "it" : "they"} will not start until it is stored again.`;
}

async function post(serveUrl: string, route: string, body: unknown): Promise<unknown> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/secrets${route}`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  if (!response.ok) throw new SecretsError(await readError(response), response.status);
  return response.json();
}

async function readError(response: Response): Promise<string> {
  try {
    const body = (await response.json()) as { error?: unknown };
    if (typeof body.error === "string" && body.error.length > 0) return body.error;
  } catch {
    // Not JSON: fall through to the status.
  }
  return `HTTP ${response.status}`;
}
