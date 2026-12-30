import {
  DIAGRAM_EVENT_KINDS,
  assertChatMessage,
  assertDiagramSnapshot,
  assertRunRecord,
  type ChatFile,
  type ChatMessage,
  type ConversationSummary,
  type DiagramEvent,
  type DiagramSnapshot,
  type PendingInvocation,
  type PropertyVerdict,
  SERVE_PROTOCOL_VERSION,
  type RunRecord,
  type RunRequest,
  type RunTriggers,
} from "./protocol.ts";
import { attachmentName } from "./composer.ts";
import { whileVisible } from "./while-visible.ts";
import { parseChatAgents, type ChatAgent } from "./agents.ts";
import { parseRecord, type AgentRecord } from "./agent-events.ts";

export function normalizeRuntimeUrl(value: string): string {
  const parsed = new URL(value.trim());
  if (parsed.protocol !== "http:" && parsed.protocol !== "https:") {
    throw new Error("Runtime URL must use HTTP or HTTPS.");
  }
  return parsed.toString().replace(/\/$/, "");
}

/**
 * The WebSocket a terminal attaches over.
 *
 * The scheme follows the daemon's: an https page cannot open a ws:// socket,
 * the same rule that already governs the diagram's plain-HTTP calls.
 */
export function terminalUrlFor(serveUrl: string, agent: string): string {
  const base = new URL(normalizeRuntimeUrl(serveUrl));
  base.protocol = base.protocol === "https:" ? "wss:" : "ws:";
  return `${agentRoutes(base.toString(), agent)}/terminal`;
}

/**
 * Where `agent`'s routes live under `root`. The assistant is not one of the
 * agents — its tmux session is named differently — so it has routes of its
 * own; an agent name is instance-qualified, so it has to survive the path.
 */
function agentRoutes(root: string, agent: string): string {
  root = root.replace(/\/$/, "");
  return agent === ASSISTANT ? `${root}/v1/agent` : `${root}/v1/agents/${encodeURIComponent(agent)}`;
}

/** The terminal a backend's sign-in runs in. */
export function connectTerminalUrl(serveUrl: string, backend: string): string {
  const base = new URL(normalizeRuntimeUrl(serveUrl));
  base.protocol = base.protocol === "https:" ? "wss:" : "ws:";
  const root = base.toString().replace(/\/$/, "");
  return `${root}/v1/backends/${encodeURIComponent(backend)}/terminal`;
}

/**
 * Start `omar connect <backend>` (install, then the CLI's own sign-in) on the
 * runtime, for {@link connectTerminalUrl} to attach to.
 */
export async function startConnect(
  serveUrl: string,
  backend: string,
  /** Sign in again, or (`--sandbox`) give sandboxed teams a sign-in. */
  { replace = false, sandbox = false }: { replace?: boolean; sandbox?: boolean } = {},
): Promise<void> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/backends/${encodeURIComponent(backend)}/connect`,
    { method: "POST", body: JSON.stringify({ replace, sandbox }) },
  );
  if (!response.ok) throw new Error(await readError(response));
}

/**
 * Starts `omar disconnect <backend>`, the CLI's own sign-out, in the same
 * terminal a sign-in uses.
 */
export async function startDisconnect(
  serveUrl: string,
  backend: string,
): Promise<void> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/backends/${encodeURIComponent(backend)}/disconnect`,
    { method: "POST", body: "{}" },
  );
  if (!response.ok) throw new Error(await readError(response));
}

/**
 * Has the backend's CLI answer a test prompt, which proves its sign-in works:
 * a stored key its vendor rejects still reads as connected. Throws with the
 * CLI's reason when it fails.
 */
export async function checkSignIn(
  serveUrl: string,
  backend: string,
): Promise<void> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/backends/${encodeURIComponent(backend)}/check`,
    { method: "POST", body: "{}" },
  );
  if (!response.ok) throw new Error(await readError(response));
}

/**
 * Keeps which credential `backend`'s agents run on (in the user's config, as
 * it is no secret) and answers with its credentials as they now stand.
 */
export async function chooseCredential(
  serveUrl: string,
  backend: string,
  choice: CredentialChoice,
): Promise<Credentials> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/backends/${encodeURIComponent(backend)}/credential`,
    { method: "POST", body: JSON.stringify({ choice }) },
  );
  if (!response.ok) throw new Error(await readError(response));
  return (await response.json()) as Credentials;
}

/** Stands for the assistant wherever an agent name is expected. */
export const ASSISTANT = "\u0000assistant";

/** What the assistant runs on, and what else it could run on. */
export type AgentBackends = {
  backend: string | null;
  available: string[];
  /** Whether a run that says nothing runs its teams in sandboxes. */
  sandboxDefault: boolean;
  /** Whether Docker Sandboxes is installed, so there is a sandbox to offer. */
  sandboxInstalled: boolean;
  /** The CLI the assistant runs, when it is not installed; null when it is. */
  missing: string | null;
  /** What it runs on; null from older runtimes and the public view port. */
  credential: ChatCredential | null;
};

/** What the chat's assistant runs on: never a key itself. */
export type ChatCredential = {
  /** Null when nothing says, as for an assistant an older OMAR started. */
  source: CredentialSource | null;
  available: boolean;
  last4: string | null;
  /** It is running on this; false, its next start would. */
  live: boolean;
};

export async function fetchBackends(serveUrl: string): Promise<AgentBackends> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(`${base}/v1/agent`);
  if (!response.ok) throw new Error(await readError(response));
  const body = (await response.json()) as Partial<AgentBackends> & {
    sandbox?: { default?: unknown; installed?: unknown };
  };
  return {
    backend: typeof body.backend === "string" ? body.backend : null,
    available: Array.isArray(body.available) ? body.available : [],
    sandboxDefault: body.sandbox?.default === true,
    sandboxInstalled: body.sandbox?.installed === true,
    missing: typeof body.missing === "string" ? body.missing : null,
    credential: body.credential ?? null,
  };
}

/** Whether a backend is installed and signed in, as its own CLI says. */
export type BackendStatus = Connection & {
  name: string;
  /**
   * Whether its agents can run in sandboxes: a key in Docker Sandboxes'
   * store. `not_installed` means sbx is not. Absent from older runtimes.
   */
  sandbox?: Connection;
  /** Its CLI's release, when installed. Absent from older runtimes. */
  version?: string;
  /** The releases OMAR supports (`min`) and is tested with (`max`). */
  tested?: { min: string; max: string };
  /** Set when `version` is older than supported (error) or newer than tested. */
  version_warning?: { level: "error" | "warning"; message: string };
  /**
   * Its key variables provided where this OMAR runs (`OMAR_PROVIDED_KEYS`),
   * by name; never a value. Absent when none, or from older runtimes.
   */
  provided?: string[];
  /** Which credential its agents run on; absent from older runtimes. */
  credentials?: Credentials;
};

/** What a backend's agents can run on: never a key itself. */
export type CredentialSource = "provided" | "own_key" | "subscription";
export type CredentialChoice = "automatic" | CredentialSource;

/** A backend's credentials, as the user chose and as they stand. */
export type Credentials = {
  choice: CredentialChoice;
  /** Which it has: a key provided by the admin, the user's own key in the vault, their own sign-in. */
  available: { provided: boolean; own_key: boolean; subscription: boolean };
  /** What its next agents run on; null when it has none. */
  active: CredentialSource | null;
  /** The choices this backend offers, `automatic` first. */
  options: CredentialChoice[];
  /**
   * What a workflow run on this host would give its agents, or `locked`: it
   * would not start. Absent from older runtimes and the public view port.
   */
  workflows?: { state: "ready" | "missing" | "locked"; source: CredentialSource; last4: string | null };
};

/** A key provided where this OMAR runs: its variable and whose key it is. */
export type ProvidedKey = { var: string; provider: string };

type Connection = {
  status: "connected" | "signed_out" | "not_installed" | "unknown";
  /** The account or credential it signed in with. */
  via?: string;
  /** Why the status is unknown. */
  reason?: string;
  /** What to run to install and sign it in. */
  login?: string;
};

/** Each backend's status; `null` from a runtime that predates the endpoint. */
export async function fetchBackendStatus(
  serveUrl: string,
  /** Ask each CLI now rather than take the runtime's cached answer. */
  fresh = false,
): Promise<BackendStatus[] | null> {
  return (await fetchBackendListing(serveUrl, fresh))?.backends ?? null;
}

/**
 * [`fetchBackendStatus`], with the keys provided where this OMAR runs;
 * `null` from a runtime that predates the endpoint.
 */
export async function fetchBackendListing(
  serveUrl: string,
  fresh = false,
): Promise<{ backends: BackendStatus[]; provided: ProvidedKey[] } | null> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/agent/backends${fresh ? "?fresh=1" : ""}`,
  );
  if (response.status === 404) return null;
  if (!response.ok) throw new Error(await readError(response));
  const body = (await response.json()) as { backends?: unknown; provided?: unknown };
  return {
    backends: Array.isArray(body.backends) ? (body.backends as BackendStatus[]) : [],
    provided: Array.isArray(body.provided) ? (body.provided as ProvidedKey[]) : [],
  };
}

/**
 * Move the assistant to another backend.
 *
 * A backend is chosen when the process starts, so this restarts it and the
 * assistant's current session does not survive.
 */
export async function switchBackend(
  serveUrl: string,
  backend: string,
): Promise<void> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(`${base}/v1/agent/backend`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ backend }),
  });
  if (!response.ok) throw new Error(await readError(response));
}

/** Browsers word a failed request differently ("Load failed" in Safari,
    "Failed to fetch" in Chrome, "NetworkError…" in Firefox); all mean the
    runtime did not answer. */
const UNREACHABLE = /^(load failed|failed to fetch|networkerror\b|network error)/i;

/** Whether a failed call never reached the runtime. */
export function isUnreachable(cause: unknown): boolean {
  return UNREACHABLE.test(cause instanceof Error ? cause.message : String(cause));
}

/** What to show for a failed call: the runtime's own message, or one plain
    sentence when the request never reached it. */
export function describeError(cause: unknown): string {
  const message = cause instanceof Error ? cause.message : String(cause);
  return UNREACHABLE.test(message) ? "Can't reach the runtime." : message;
}

async function readError(response: Response): Promise<string> {
  // `omar serve` reports compile and validation failures as {"error": "..."};
  // surfacing that beats a bare status code for a rejected design.
  try {
    const body = (await response.json()) as { error?: unknown };
    if (typeof body.error === "string" && body.error.length > 0) {
      return body.error;
    }
  } catch {
    // fall through to the status code
  }
  return `Runtime returned HTTP ${response.status}.`;
}

/** A message the assistant did not get because it could not be started or
 * reached: restarting it may help. The runtime says which failures are. */
export class AssistantUnreachable extends Error {}

/** Send an operator message to the OMAR agent. Replies arrive on the chat stream. */
export async function sendChat(
  serveUrl: string,
  text: string,
  selection: string[] = [],
  signal?: AbortSignal,
  conversationId?: string,
): Promise<void> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(`${base}/v1/chat`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ text, selection, conversation_id: conversationId }),
    signal,
  });
  if (!response.ok) {
    const restart = await response.clone().json().then((body) => body?.restart === true, () => false);
    throw new (restart ? AssistantUnreachable : Error)(await readError(response));
  }
}

/** Restart the chat's assistant in its saved conversation, interrupting a
 * turn in progress. Answers once it is up, with whether it is answering
 * messages that waited behind that turn, or fails with why it is not. */
export async function restartAssistant(serveUrl: string): Promise<{ busy: boolean }> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/agent/restart`, { method: "POST" });
  if (!response.ok) {
    throw new Error(await readError(response));
  }
  return { busy: (await response.json())?.busy === true };
}

/** Stop waiting on the assistant's turn. Its terminal is left as it is. */
export async function stopChat(serveUrl: string): Promise<void> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/chat/stop`, { method: "POST" });
  if (!response.ok) {
    throw new Error(await readError(response));
  }
}

/**
 * Save a file for the assistant to read. A browser never reveals a picked
 * file's real path, so the runtime keeps a copy and answers with its path.
 */
export async function uploadAttachment(serveUrl: string, file: File): Promise<string> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/chat/attachments`, {
    method: "POST",
    headers: {
      "content-type": "application/octet-stream",
      "x-attachment-extension": /\.([a-z0-9]{1,20})$/i.exec(file.name)?.[1].toLowerCase() ?? "bin",
    },
    body: file,
  });
  if (!response.ok) {
    throw new Error(await readError(response));
  }
  const { path } = (await response.json()) as { path: string };
  return path;
}

/**
 * Where the runtime serves a file attached to a message, given the path the
 * message carries; null for a path it did not save.
 */
export function attachmentUrl(serveUrl: string, path: string): string | null {
  const name = attachmentName(path);
  return name ? `${normalizeRuntimeUrl(serveUrl)}/v1/chat/attachments/${name}` : null;
}

/**
 * Where the runtime serves a file the assistant attached to a reply: opened in
 * the browser, or saved with `download`.
 */
export function chatFileUrl(serveUrl: string, id: string, download = false): string {
  return `${normalizeRuntimeUrl(serveUrl)}/v1/chat/files/${encodeURIComponent(id)}${download ? "?download=1" : ""}`;
}

/**
 * Where the runtime serves a whole artifact from a workspace, at `snapshot`
 * or (empty) the current worktree: opened in the browser, or saved with
 * `download`.
 */
export function workspaceFileUrl(serveUrl: string, workspace: string, path: string, snapshot: string, download = false): string {
  const query = new URLSearchParams({ path });
  if (snapshot) query.set("snapshot", snapshot);
  if (download) query.set("download", "1");
  return `${normalizeRuntimeUrl(serveUrl)}/v1/workspaces/${encodeURIComponent(workspace)}/raw?${query}`;
}

/** A file's size as people read it: bytes, KB or MB. */
export function formatFileSize(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 * 1024) return `${(bytes / 1024).toFixed(1)} KB`;
  return `${(bytes / 1024 / 1024).toFixed(1)} MB`;
}

/**
 * Messages a chat opens with: about a screen, so a switch replays ~5 KB and
 * renders only what is in view, against ~870 KB and ~1 s for a
 * 1,200-message chat replayed whole.
 */
export const CHAT_OPEN = 7;

/**
 * Messages each older page adds as the operator scrolls up: a few screens,
 * so scrolling rarely waits and a long chat takes few requests (24 for
 * 1,200 messages, where pages of 7 would take ~170).
 */
export const CHAT_PAGE = 50;

/**
 * Subscribe to the operator/OMAR agent conversation. The stream replays the
 * newest `CHAT_OPEN` messages on connect, so a reload does not lose the
 * thread; `fetchChatPage` pages in older ones. `onProposal` gets the newest
 * proposal when it is older than that replay, to restore without showing.
 */
/**
 * The assistant's event records ride the chat stream, so a tab holds one
 * connection rather than two (a browser allows six per host, shared by every
 * tab). `seq` is the last one seen: a stream reopened after hiding resumes there.
 */
const assistantListeners = new Set<(data: string) => void>();
let assistantSeq: number | undefined;

/** Hears the assistant's records from the chat stream; `after`, the last one already held. */
export function followAssistant(listener: (data: string) => void, after: number | undefined): () => void {
  if (after !== undefined) assistantSeq = Math.max(assistantSeq ?? after, after);
  assistantListeners.add(listener);
  return () => assistantListeners.delete(listener);
}

export function subscribeToChat(
  serveUrl: string,
  onMessage: (message: ChatMessage) => void,
  onConnectionChange: (connected: boolean) => void,
  onConversation?: (conversation: ConversationSummary) => void,
  onState?: (conversation: ConversationSummary) => void,
  onProposal?: (message: ChatMessage) => void,
  /** The newest message already shown, which a reopened stream resumes after. */
  resumeAfter?: () => number | undefined,
): () => void {
  // Every tab holds this stream; a hidden one gives its connection back.
  return whileVisible(() => keepOpen(() => {
    const assistant = assistantSeq === undefined ? "agent=1" : `agent_after=${assistantSeq}`;
    const after = resumeAfter?.();
    return `${normalizeRuntimeUrl(serveUrl)}/v1/chat/events?tail=${CHAT_OPEN}&${assistant}${after ? `&after=${after}` : ""}`;
  }, (stream) => {
    stream.addEventListener("agent_event", (raw) => {
      const data = (raw as MessageEvent<string>).data;
      const seq = Number((raw as MessageEvent<string>).lastEventId);
      if (Number.isFinite(seq) && seq > 0) assistantSeq = Math.max(assistantSeq ?? seq, seq);
      for (const listener of assistantListeners) listener(data);
    });
    stream.addEventListener("latest_proposal", (raw) => {
      onProposal?.(assertChatMessage(JSON.parse((raw as MessageEvent<string>).data)));
    });
    stream.addEventListener("conversation", (raw) => {
      onConversation?.(
        JSON.parse((raw as MessageEvent<string>).data) as ConversationSummary,
      );
    });
    stream.addEventListener("chat_state", (raw) => {
      onState?.(
        JSON.parse((raw as MessageEvent<string>).data) as ConversationSummary,
      );
    });
    for (const kind of ["message", "design_proposed"]) {
      stream.addEventListener(kind, (raw) => {
        onMessage(
          assertChatMessage(JSON.parse((raw as MessageEvent<string>).data)),
        );
      });
    }
  }, onConnectionChange), () => onConnectionChange(false));
}

/** The first wait before reopening a dropped stream, and the longest. */
const RETRY_FIRST_MS = 500;
const RETRY_MAX_MS = 5_000;

/**
 * How long to wait before attempt `attempt` (from 0): doubling up to the cap,
 * then a random point in its upper half, so tabs that lost the runtime
 * together do not all knock at once when it comes back.
 */
export function retryDelay(attempt: number, random: () => number = Math.random): number {
  const ceiling = Math.min(RETRY_MAX_MS, RETRY_FIRST_MS * 2 ** attempt);
  return ceiling / 2 + random() * (ceiling / 2);
}

/** Streams waiting to reopen, so a sign-in, the network's return or the
    runtime answering again reopens them at once. */
const reopening = new Set<() => void>();

/** Reopen every dropped stream now rather than at its next retry. */
export function reconnectNow(): void {
  for (const reopen of [...reopening]) reopen();
}

if (typeof window !== "undefined") window.addEventListener("online", reconnectNow);

/**
 * An EventSource that reopens itself in place when it drops, with backoff.
 *
 * The browser's own retry is not enough: it reconnects to the URL it first
 * opened, so it cannot resume after what was seen since, and it gives up for
 * good on any answer but a stream, such as the 401 a restarted runtime gives
 * until the operator signs in again, or a proxy's 502. Here every reopen
 * asks `url` afresh. `listen` adds the stream's listeners each time it opens.
 */
export function keepOpen(
  url: () => string,
  listen: (stream: EventSource) => void,
  onConnectionChange: (connected: boolean) => void,
): () => void {
  let stream: EventSource | null = null;
  let timer: ReturnType<typeof setTimeout> | undefined;
  let attempt = 0;
  const reopen = () => {
    clearTimeout(timer);
    reopening.delete(now);
    open();
  };
  // Told the runtime is back: at once, and from the shortest wait again.
  const now = () => {
    attempt = 0;
    reopen();
  };
  const open = () => {
    const current = new EventSource(url());
    stream = current;
    listen(current);
    current.onopen = () => {
      attempt = 0;
      onConnectionChange(true);
    };
    current.onerror = () => {
      if (stream !== current) return;
      current.close();
      stream = null;
      onConnectionChange(false);
      reopening.add(now);
      timer = setTimeout(reopen, retryDelay(attempt++));
    };
  };
  open();
  return () => {
    clearTimeout(timer);
    reopening.delete(now);
    stream?.close();
    stream = null;
  };
}

/** Older messages of a chat, oldest first, and whether there are more. */
export type ChatPage = { conversation_id: string; messages: ChatMessage[]; more: boolean };

/** Up to `CHAT_PAGE` messages sent before sequence `before`. */
export async function fetchChatPage(serveUrl: string, before: number, signal?: AbortSignal): Promise<ChatPage> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/chat/messages?before=${before}&limit=${CHAT_PAGE}`, { signal });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  const body = (await response.json()) as { conversation_id: string; messages: unknown[]; more: boolean };
  return { conversation_id: body.conversation_id, messages: body.messages.map(assertChatMessage), more: body.more };
}

/** Every file the assistant attached in this chat, including pages not loaded. */
export async function fetchChatFiles(serveUrl: string, signal?: AbortSignal): Promise<ChatFile[]> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/chat/files`, { signal });
  if (!response.ok) throw new Error(`HTTP ${response.status}`);
  return ((await response.json()) as { files: ChatFile[] }).files;
}

/** A view port serves the same pages but refuses every write. */
export type ServeAccess = "full" | "view";

/**
 * Ask `omar serve` whether it is up and speaking a protocol we understand.
 * A version mismatch is reported rather than discovered later on a failed run.
 */
export async function checkServeHealth(
  serveUrl: string,
  signal?: AbortSignal,
): Promise<{ ok: true; access: ServeAccess; credentialed?: true } | { ok: false; reason: string }> {
  try {
    const base = normalizeRuntimeUrl(serveUrl);
    const response = await fetch(`${base}/health`, { signal });
    if (!response.ok) {
      return { ok: false, reason: `HTTP ${response.status}` };
    }
    const body = (await response.json()) as {
      protocol_version?: unknown;
      access?: unknown;
      credentialed?: unknown;
    };
    if (body.protocol_version !== SERVE_PROTOCOL_VERSION) {
      return {
        ok: false,
        reason: `serve speaks protocol ${String(body.protocol_version)}, this client speaks ${SERVE_PROTOCOL_VERSION}`,
      };
    }
    // A daemon that predates view ports does not say, and is full access.
    const access = body.access === "view" ? "view" : "full";
    // A view asked for with the daemon's own token also shows what the public
    // view port leaves out.
    return body.credentialed === true ? { ok: true, access, credentialed: true } : { ok: true, access };
  } catch (cause) {
    return {
      ok: false,
      reason: cause instanceof Error ? cause.message : String(cause),
    };
  }
}

/**
 * Hand a confirmed design to `omar serve`, which compiles it and starts the
 * run. The returned `diagram_address` is where that run's live topology lives.
 */
/** One logical tag a program would pass through. */
export type TimelineStep = {
  timestamp: number;
  microstep: number;
  /** Ports and timers carrying a value at this tag. */
  events: string[];
  /** Reactions that fire, in the order they would run. */
  reactions: string[];
};

export type ProgramCheck = {
  ok: boolean;
  team?: string;
  /** A diagnostic: a program that closes its loop reports none. */
  open_inputs?: string[];
  /** Only when `timeline` was asked for. */
  steps?: TimelineStep[];
  /** The projection stopped early; the program has not. */
  truncated?: boolean;
  /** The topology as compiled, so the drawing can follow the text. */
  preview?: DiagramSnapshot;
  errors?: string[];
};

/**
 * Compile a program without running it, and optionally say what it would do.
 *
 * The same compiler and verifier a deploy would use, so a program that passes
 * here is not refused a moment later.
 *
 * The timeline is asked for rather than assumed: a caller that only wants to
 * know whether a program holds together should not be handed one to ignore.
 * When it is asked for, it comes off the same compile — the rules that decide a
 * tag belong to the event loop, and a second implementation in this language
 * would drift from it silently.
 */
export async function checkProgram(
  serveUrl: string,
  program: string,
  filename: string,
  options: {
    timeline?: boolean;
    present?: string[];
    /**
     * Files the program imports, by the relative path it imports them under.
     * The daemon stages the program alone, so what it imports has to come
     * with it. The editor has no second file to send yet; a caller that has
     * one passes it here.
     */
    files?: Record<string, string>;
  } = {},
  signal?: AbortSignal,
): Promise<ProgramCheck> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(`${base}/v1/programs/check`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      program,
      filename,
      files: options.files ?? {},
      timeline: options.timeline ?? false,
      present: options.present ?? [],
    }),
    signal,
  });
  if (!response.ok) {
    throw new Error(await readError(response));
  }
  const check = (await response.json()) as ProgramCheck;
  // Normalised like any other snapshot. It arrives straight off the compiler
  // rather than through the diagram endpoint, and a drawing that skipped the
  // defaults would differ from the same program once it is deployed.
  return check.preview
    ? { ...check, preview: assertDiagramSnapshot(check.preview) }
    : check;
}

export async function startRun(
  serveUrl: string,
  request: RunRequest,
  signal?: AbortSignal,
): Promise<RunRecord> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(`${base}/v1/runs`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(request),
    signal,
  });
  if (!response.ok) {
    throw new Error(await readError(response));
  }
  return assertRunRecord(await response.json());
}

/**
 * What the run's web agents are waiting on.
 *
 * The client learns *that* something is waiting from the diagram's
 * `reaction_started`; this is where it learns what. 404 means the program has
 * no `Web` agent, or the run is over — neither is an error worth showing, so
 * callers read an empty list.
 */
export async function fetchPanel(
  serveUrl: string,
  runId: string,
  signal?: AbortSignal,
): Promise<PendingInvocation[]> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/runs/${encodeURIComponent(runId)}/panel`,
    { signal },
  );
  if (response.status === 404) return [];
  if (!response.ok) throw new Error(await readError(response));
  const body = (await response.json()) as { pending?: unknown };
  return Array.isArray(body.pending)
    ? (body.pending as PendingInvocation[])
    : [];
}

/**
 * Answer one invocation. Every value lands as one completion, so a reaction
 * reading several of these ports sees them together rather than firing once
 * per value — which is why the panel has a Send button rather than committing
 * a field at a time.
 */
export async function answerPanel(
  serveUrl: string,
  runId: string,
  answer: { task_id: number; agent: string; values: Record<string, unknown> },
  signal?: AbortSignal,
): Promise<void> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/runs/${encodeURIComponent(runId)}/panel`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(answer),
      signal,
    },
  );
  if (!response.ok) throw new Error(await readError(response));
}

/** What can trigger a run's physical actions. None from a runtime that predates them. */
export async function fetchTriggers(serveUrl: string, runId: string, signal?: AbortSignal): Promise<RunTriggers | null> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(`${base}/v1/runs/${encodeURIComponent(runId)}/triggers`, { signal });
  if (response.status === 404) return null;
  if (!response.ok) throw new Error(await readError(response));
  const body = (await response.json()) as RunTriggers;
  return Array.isArray(body.actions) ? body : null;
}

/** Press a physical action's `button(...)`, with a value of its type. */
export async function pressTrigger(serveUrl: string, runId: string, action: string, value: unknown): Promise<void> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/runs/${encodeURIComponent(runId)}/actions/${encodeURIComponent(action)}/button`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ value }),
    },
  );
  if (!response.ok) throw new Error(await readError(response));
}

/**
 * Ask a run to stop at its next tag boundary.
 *
 * Accepted, not done: a graceful stop closes the current tag before it
 * persists and tears down. Answers with the run record, so the caller learns
 * the run is `stopping` from the same field it already watches — and a record
 * that comes back already finished is a race with it ending, not a failure.
 */
export async function stopRun(
  serveUrl: string,
  runId: string,
  signal?: AbortSignal,
): Promise<RunRecord> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/runs/${encodeURIComponent(runId)}/stop`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
      signal,
    },
  );
  if (!response.ok) throw new Error(await readError(response));
  return assertRunRecord(await response.json());
}

/**
 * End a run now, without waiting for the tag in flight: for a run whose
 * agents are stuck mid-tag. Escalates a pending stop or pause. That tag's
 * writes are dropped; the run ends `hard_stopped`. Answers with the record,
 * `stopping` until the runner has torn it down.
 */
export async function hardStopRun(
  serveUrl: string,
  runId: string,
  signal?: AbortSignal,
): Promise<RunRecord> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/runs/${encodeURIComponent(runId)}/hard-stop`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
      signal,
    },
  );
  if (!response.ok) throw new Error(await readError(response));
  return assertRunRecord(await response.json());
}

/** One runtime checkpoint of a run, as the daemon lists it. */
export interface CheckpointSummary {
  id: string;
  sequence: number;
  parent: string | null;
  trigger: "automatic" | "manual" | "pause" | "mutation";
  completed_tag: [number, number] | null;
  next_tag: [number, number] | null;
  created_at: number;
  /** A mutation checkpoint's plan, one line per instruction. */
  mutation?: string[];
}

export interface CheckpointListing {
  checkpoints: CheckpointSummary[];
  resume_point: string | null;
}

/** A run's checkpoints, oldest first, and which one a resume continues from. */
export async function fetchCheckpoints(
  serveUrl: string,
  runId: string,
  signal?: AbortSignal,
): Promise<CheckpointListing> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/runs/${encodeURIComponent(runId)}/checkpoints`,
    { signal },
  );
  if (!response.ok) throw new Error(await readError(response));
  const body = (await response.json()) as {
    checkpoints?: unknown;
    resume_point?: unknown;
  };
  if (!Array.isArray(body.checkpoints))
    throw new Error("checkpoint listing is not a list");
  return {
    checkpoints: body.checkpoints as CheckpointSummary[],
    resume_point:
      typeof body.resume_point === "string" ? body.resume_point : null,
  };
}

/** The logical timeline of a run the daemon admitted, projected from its program and inputs. */
/**
 * The diagram a paused run left behind. Its own server died with the loop,
 * so this is what a reload shows until the run is resumed.
 */
export async function fetchRunSnapshot(
  serveUrl: string,
  runId: string,
  signal?: AbortSignal,
): Promise<DiagramSnapshot> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/runs/${encodeURIComponent(runId)}/snapshot`,
    { signal },
  );
  if (!response.ok) {
    throw new Error(`Runtime returned HTTP ${response.status}.`);
  }
  return assertDiagramSnapshot(await response.json());
}

export async function fetchRunTimeline(
  serveUrl: string,
  runId: string,
  signal?: AbortSignal,
): Promise<{ steps: TimelineStep[]; truncated: boolean }> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/runs/${encodeURIComponent(runId)}/timeline`,
    { signal },
  );
  if (!response.ok) throw new Error(await readError(response));
  const body = (await response.json()) as {
    steps?: unknown;
    truncated?: unknown;
  };
  return {
    steps: Array.isArray(body.steps) ? (body.steps as TimelineStep[]) : [],
    truncated: body.truncated === true,
  };
}

/** One checkpoint in full: what the run had done, what was queued, and each instance's file version. */
export interface CheckpointDetail extends CheckpointSummary {
  is_resume_point: boolean;
  outputs: Record<string, unknown>;
  state_vars: Record<string, unknown>;
  queue_len: number;
  queued_tags: [number, number][];
  elapsed_ns: number;
  workspaces: Record<
    string,
    { workspace_id: string; snapshot_id: string; commit: string }
  >;
  agents: Record<string, { backend: string; restoration: string }>;
}

export async function fetchCheckpoint(
  serveUrl: string,
  runId: string,
  checkpoint: string,
  signal?: AbortSignal,
): Promise<CheckpointDetail> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/runs/${encodeURIComponent(runId)}/checkpoints/${encodeURIComponent(checkpoint)}`,
    { signal },
  );
  if (!response.ok) throw new Error(await readError(response));
  return (await response.json()) as CheckpointDetail;
}

/** Move a paused run's resume point to an older checkpoint; nothing is deleted. */
export async function rollbackRun(
  serveUrl: string,
  runId: string,
  checkpoint: string,
  signal?: AbortSignal,
): Promise<CheckpointListing["resume_point"]> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/runs/${encodeURIComponent(runId)}/rollback`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ checkpoint }),
      signal,
    },
  );
  if (!response.ok) throw new Error(await readError(response));
  const body = (await response.json()) as { resume_point?: unknown };
  return typeof body.resume_point === "string" ? body.resume_point : null;
}

/**
 * Change a running or paused run's program to `program`. A dry run, or a
 * program that changes nothing, answers with the plan alone; otherwise the
 * run's record, whose `mutation` is `pending` while a running run pauses.
 */
export async function mutateRun(
  serveUrl: string,
  runId: string,
  request: {
    program: string;
    filename?: string;
    files?: Record<string, string>;
    dry_run?: boolean;
  },
  signal?: AbortSignal,
): Promise<{ changes: string[]; record: RunRecord | null }> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/runs/${encodeURIComponent(runId)}/mutate`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(request),
      signal,
    },
  );
  if (!response.ok) throw new Error(await readError(response));
  const body = (await response.json()) as {
    changes?: unknown;
    run_id?: unknown;
  };
  if (typeof body.run_id === "string") {
    const record = assertRunRecord(body);
    return { changes: record.mutation?.changes ?? [], record };
  }
  return {
    changes: Array.isArray(body.changes) ? (body.changes as string[]) : [],
    record: null,
  };
}

/** Ask a run to checkpoint at its next tag boundary and park; answers `pausing`. */
export async function pauseRun(
  serveUrl: string,
  runId: string,
  signal?: AbortSignal,
): Promise<RunRecord> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/runs/${encodeURIComponent(runId)}/pause`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
      signal,
    },
  );
  if (!response.ok) throw new Error(await readError(response));
  return assertRunRecord(await response.json());
}

/**
 * Continue a paused run under the same id. Answers once the resumed run's
 * diagram is up, so the record comes back `running` with a fresh address.
 */
export async function resumeRun(
  serveUrl: string,
  runId: string,
  signal?: AbortSignal,
): Promise<RunRecord> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/runs/${encodeURIComponent(runId)}/resume`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: "{}",
      signal,
    },
  );
  if (!response.ok) throw new Error(await readError(response));
  return assertRunRecord(await response.json());
}

export async function fetchRun(
  serveUrl: string,
  runId: string,
  signal?: AbortSignal,
): Promise<RunRecord> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(`${base}/v1/runs/${encodeURIComponent(runId)}`, {
    signal,
  });
  if (!response.ok) {
    throw new Error(await readError(response));
  }
  return assertRunRecord(await response.json());
}

/** The source a run executes now: what an edit to it is compared against. */
export async function fetchRunProgram(
  serveUrl: string,
  runId: string,
  signal?: AbortSignal,
): Promise<{ filename: string; program: string }> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(
    `${base}/v1/runs/${encodeURIComponent(runId)}/program`,
    { signal },
  );
  if (!response.ok) {
    throw new Error(await readError(response));
  }
  return (await response.json()) as { filename: string; program: string };
}

/** Have Lean check properties again, against the program as it now reads. */
export async function checkProperties(
  serveUrl: string,
  request: {
    program: string;
    files?: Record<string, string>;
    lemmas?: string;
    properties: { name: string; description: string; statement: string; proof: string }[];
  },
  signal?: AbortSignal,
): Promise<PropertyVerdict[]> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(`${base}/v1/properties/check`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(request),
    signal,
  });
  if (!response.ok) {
    throw new Error(await readError(response));
  }
  return ((await response.json()) as { verdicts: PropertyVerdict[] }).verdicts;
}

/** Open properties' Lean files in Web VS Code, returning the editor's URL. */
export async function openProofEditor(
  serveUrl: string,
  properties: { name: string; source: string }[],
): Promise<string> {
  const base = normalizeRuntimeUrl(serveUrl);
  const post = async <T,>(path: string, body: object): Promise<T> => {
    const response = await fetch(`${base}/v1/workspaces${path}`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
    });
    if (!response.ok) throw new Error(await readError(response));
    return (await response.json()) as T;
  };
  const { workspace } = await post<{ workspace: { id: string } }>("/properties", { properties });
  const { url } = await post<{ url: string }>(`/${workspace.id}/editor`, {});
  return url;
}

/**
 * Where to watch a run's diagram: serve relays it under the run. The run's own
 * diagram server is on serve's loopback, which a browser reaches only when it
 * runs on the same machine, not through a tunnel or from another host.
 */
export function diagramUrlFor(record: RunRecord, serveUrl: string): string {
  if (!record.diagram_address) {
    throw new Error(`Run ${record.run_id} has no diagram address yet.`);
  }
  return `${normalizeRuntimeUrl(serveUrl)}/v1/runs/${encodeURIComponent(record.run_id)}/diagram`;
}

export async function fetchDiagram(
  runtimeUrl: string,
  signal?: AbortSignal,
): Promise<DiagramSnapshot> {
  const base = normalizeRuntimeUrl(runtimeUrl);
  const response = await fetch(`${base}/v1/diagram`, { signal });
  if (!response.ok) {
    throw new Error(`Runtime returned HTTP ${response.status}.`);
  }
  return assertDiagramSnapshot(await response.json());
}

export function subscribeToDiagram(
  runtimeUrl: string,
  onEvent: (event: DiagramEvent) => void,
  onConnectionChange: (connected: boolean) => void,
): () => void {
  const stream = new EventSource(
    `${normalizeRuntimeUrl(runtimeUrl)}/v1/events`,
  );
  stream.onopen = () => onConnectionChange(true);
  stream.onerror = () => onConnectionChange(false);

  // Every kind the protocol names: a missing one is silently never delivered.
  for (const kind of DIAGRAM_EVENT_KINDS) {
    stream.addEventListener(kind, (raw) => {
      onEvent(JSON.parse((raw as MessageEvent<string>).data) as DiagramEvent);
    });
  }
  return () => stream.close();
}

/** Conversations are saved by this runtime, shared by its connected tabs. */
export async function fetchConversations(
  serveUrl: string,
  signal?: AbortSignal,
): Promise<{
  active_id: string;
  conversations: ConversationSummary[];
  removed_ids?: string[];
}> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/chats`, {
    signal,
  });
  if (!response.ok) throw new Error(await readError(response));
  return response.json();
}

export async function selectConversation(
  serveUrl: string,
  id?: string,
): Promise<ConversationSummary> {
  const path = id
    ? `/v1/chats/${encodeURIComponent(id)}/activate`
    : "/v1/chats";
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}${path}`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: "{}",
  });
  if (!response.ok) throw new Error(await readError(response));
  return response.json();
}

export async function fetchArchivedConversations(serveUrl: string, signal?: AbortSignal): Promise<ConversationSummary[]> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/chats/archived`, { signal });
  if (!response.ok) throw new Error(await readError(response));
  return (await response.json()).conversations;
}

export async function setConversationArchived(serveUrl: string, id: string, archived: boolean): Promise<Awaited<ReturnType<typeof fetchConversations>>> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/chats/${encodeURIComponent(id)}/${archived ? "archive" : "restore"}`, {
    method: "POST", headers: { "content-type": "application/json" }, body: "{}",
  });
  if (!response.ok) throw new Error(await readError(response));
  return response.json();
}

/** Called only after the operator confirms the named archived workflow. */
export async function deleteConversation(serveUrl: string, id: string): Promise<void> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/chats/${encodeURIComponent(id)}/delete`, {
    method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify({ confirm: true }),
  });
  if (!response.ok) throw new Error(await readError(response));
}

/** An agent waiting on a prompt in its terminal that only the operator can answer. */
export type BlockedAgent = {
  /** `ASSISTANT`, or the agent's name as its tmux session spells it. */
  agent: string;
  /** The bottom of its screen: what the prompt asks. */
  prompt: string;
};

/** Who waits on a prompt; `null` from a runtime that predates the endpoint. */
export async function fetchBlockedAgents(serveUrl: string): Promise<BlockedAgent[] | null> {
  const base = normalizeRuntimeUrl(serveUrl);
  const response = await fetch(`${base}/v1/agents/blocked`);
  if (response.status === 404) return null;
  if (!response.ok) throw new Error(await readError(response));
  const body = (await response.json()) as { assistant?: unknown; agents?: unknown };
  const agents = Array.isArray(body.agents)
    ? body.agents.filter(
        (item): item is BlockedAgent =>
          typeof item?.agent === "string" && typeof item?.prompt === "string",
      )
    : [];
  return typeof body.assistant === "string"
    ? [{ agent: ASSISTANT, prompt: body.assistant }, ...agents]
    : agents;
}

/**
 * The operator dismissed an agent's notice (`ASSISTANT` for the assistant's):
 * the runtime clears it for every viewer and for the OMAR agent, until the
 * agent waits on a prompt again.
 */
export async function dismissBlocked(serveUrl: string, agent: string): Promise<void> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/agents/blocked/dismiss`, {
    method: "POST",
    body: JSON.stringify({ agent: agent === ASSISTANT ? null : agent }),
  });
  if (!response.ok) throw new Error(await readError(response));
}

/** The worker agents this chat's OMAR agent spawned; `null` from a runtime
 * that predates the endpoint. */
export async function fetchChatAgents(serveUrl: string): Promise<ChatAgent[] | null> {
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/agents`);
  if (response.status === 404) return null;
  if (!response.ok) throw new Error(await readError(response));
  return parseChatAgents(await response.json());
}

/** Where `agent`'s event log and controls are served; `ASSISTANT` is the chat's own. */
export function agentEventsBase(serveUrl: string, agent: string): string {
  return agentRoutes(normalizeRuntimeUrl(serveUrl), agent);
}

/** The newest `limit` events of an agent before `before`, oldest first; `null` where the runtime has no event log. */
export async function fetchAgentEvents(
  serveUrl: string,
  agent: string,
  { before, limit = 100 }: { before?: number; limit?: number } = {},
): Promise<{ events: AgentRecord[]; more: boolean } | null> {
  const query = new URLSearchParams({ limit: String(limit) });
  if (before !== undefined) query.set("before", String(before));
  const response = await fetch(`${agentEventsBase(serveUrl, agent)}/events?${query}`);
  if (response.status === 404) return null;
  if (!response.ok) throw new Error(await readError(response));
  const body = (await response.json()) as { events?: unknown[]; more?: unknown };
  const events = (body.events ?? []).map(parseRecord).filter((record): record is AgentRecord => record !== null);
  return { events, more: body.more === true };
}

/** What became of a message sent to a running agent: `unsupported` says why
 * its backend could not take it mid-turn (from the backend's declared
 * capabilities), so it waits for the next turn. */
export type SteerReply = { accepted?: string; steered?: boolean; queued?: boolean; unsupported?: string };

async function postAgent<T>(serveUrl: string, agent: string, action: string, body: object): Promise<T> {
  const response = await fetch(`${agentEventsBase(serveUrl, agent)}/${action}`, {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
  });
  if (!response.ok) throw new Error(await readError(response));
  return (await response.json()) as T;
}

/** Send the operator's message: into the running turn (`steered`) or for the next (`queued`). */
export function steerAgent(serveUrl: string, agent: string, text: string): Promise<SteerReply> {
  return postAgent(serveUrl, agent, "message", { text });
}

/** Stop the agent's running turn; throws when it is idle or not under the protocol runner. */
export async function interruptAgent(serveUrl: string, agent: string): Promise<void> {
  await postAgent(serveUrl, agent, "interrupt", {});
}

/** Answer an approval the agent asked for. */
export async function answerApproval(serveUrl: string, agent: string, id: string, decision: "allow" | "deny"): Promise<void> {
  await postAgent(serveUrl, agent, "approval", { id, decision });
}

/** How an agent's name is spelled in its tmux session, as serve flattens it. */
export function sessionAgentName(agent: string): string {
  return agent.replaceAll(".", "_");
}
