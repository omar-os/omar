import { normalizeRuntimeUrl } from "./runtime-client.ts";

/**
 * Whether this browser may use the daemon that served the page. With no
 * password set (`omar passwd`) nothing is asked; once one is, every browser
 * signs in as `root`. A daemon from before the login answers `/auth/me` with
 * its Mission Control shell or a 404, which mean "open" too.
 */
export type Gate =
  | { kind: "open" }
  | { kind: "signed-out" }
  | { kind: "signed-in"; user: string };

export async function fetchGate(origin: string): Promise<Gate> {
  const response = await fetch(`${normalizeRuntimeUrl(origin)}/auth/me`, { cache: "no-store" });
  if (!(response.headers.get("content-type") ?? "").includes("application/json")) {
    // Unread, the page would hold the request open.
    await response.body?.cancel();
    return { kind: "open" };
  }
  if (response.status === 404) {
    // A daemon from before the login.
    await response.body?.cancel();
    return { kind: "open" };
  }
  if (response.status === 401) {
    await response.body?.cancel();
    return { kind: "signed-out" };
  }
  if (!response.ok) throw new Error(await readError(response));
  const { user } = (await response.json()) as { user: string | null };
  return user ? { kind: "signed-in", user } : { kind: "open" };
}

export async function signIn(origin: string, user: string, password: string): Promise<void> {
  await post(`${normalizeRuntimeUrl(origin)}/auth/login`, { user, password });
}

export async function signOut(origin: string): Promise<void> {
  await post(`${normalizeRuntimeUrl(origin)}/auth/logout`, {});
}

async function post(url: string, body: unknown): Promise<void> {
  const response = await fetch(url, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  if (!response.ok) throw new Error(await readError(response));
  await response.body?.cancel();
}

async function readError(response: Response): Promise<string> {
  try {
    const body = (await response.json()) as { error?: unknown };
    if (typeof body.error === "string") return body.error;
  } catch {
    // Not JSON: fall through to the status.
  }
  return `HTTP ${response.status}`;
}
