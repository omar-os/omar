/**
 * An agent's event log (`src/backend/events.rs`), folded into what its chat
 * shows: messages and thinking assembled from their deltas, a tool call with
 * the output it streamed and its result, approvals with their answers, and
 * the latest status and usage.
 *
 * Records arrive from two places that overlap, a page of history and the live
 * tail, so they are kept by `seq` and folded again whenever one arrives:
 * folding is linear and a chat holds hundreds of records, not millions.
 */

export type AgentEvent =
  | { kind: "user"; id: string; text: string; origin: string }
  | { kind: "message"; id: string; text: string; delta: boolean }
  | { kind: "thinking"; id: string; text: string; delta: boolean }
  | { kind: "tool_call"; id: string; name: string; input: unknown }
  | { kind: "tool_output"; id: string; text: string }
  | { kind: "tool_result"; id: string; output: string; exit_code?: number; error: boolean; truncated: boolean }
  | { kind: "file_change"; id?: string; path: string; diff: string; truncated: boolean }
  | { kind: "approval_request"; id: string; tool: string; input: unknown; reason?: string }
  | { kind: "approval_resolution"; id: string; decision: string; by: string }
  | { kind: "status"; state: string; detail?: string }
  | { kind: "usage"; model?: string; input_tokens?: number; output_tokens?: number; cost_usd?: number }
  | { kind: "error"; message: string };

export type AgentRecord = AgentEvent & { seq: number; ts: number };

export type AgentItem =
  | { type: "user"; seq: number; id: string; text: string; origin: string }
  | { type: "message"; seq: number; id: string; text: string; streaming: boolean }
  | { type: "thinking"; seq: number; id: string; text: string; streaming: boolean }
  | {
      type: "tool";
      seq: number;
      id: string;
      name: string;
      input: unknown;
      /** What it streamed while running; replaced by the result's output. */
      output: string;
      result?: { output: string; exit_code?: number; error: boolean; truncated: boolean };
    }
  | { type: "file_change"; seq: number; id?: string; path: string; diff: string; truncated: boolean }
  | {
      type: "approval";
      seq: number;
      id: string;
      tool: string;
      input: unknown;
      reason?: string;
      resolution?: { decision: string; by: string };
    }
  | { type: "error"; seq: number; message: string };

export type AgentStatus = { state: string; detail?: string };
export type AgentUsage = Omit<Extract<AgentEvent, { kind: "usage" }>, "kind">;

export type FoldedEvents = {
  items: AgentItem[];
  status: AgentStatus | null;
  usage: AgentUsage | null;
};

const KINDS = new Set([
  "user", "message", "thinking", "tool_call", "tool_output", "tool_result", "file_change",
  "approval_request", "approval_resolution", "status", "usage", "error",
]);

/** A record off the wire, or null when it is not one this page knows. */
export function parseRecord(value: unknown): AgentRecord | null {
  if (!value || typeof value !== "object") return null;
  const record = value as { seq?: unknown; kind?: unknown };
  if (typeof record.seq !== "number" || typeof record.kind !== "string" || !KINDS.has(record.kind)) return null;
  return value as AgentRecord;
}

function isDelta(record: AgentRecord): boolean {
  return ((record.kind === "message" || record.kind === "thinking") && record.delta) || record.kind === "tool_output";
}

/**
 * `known` and `incoming` as one list, oldest first, each `seq` once. Deltas
 * whose message (or tool) has its final record are dropped, as the server's
 * history drops them, so a long session does not keep every fragment.
 */
export function mergeRecords(known: readonly AgentRecord[], incoming: readonly AgentRecord[]): AgentRecord[] {
  const bySeq = new Map<number, AgentRecord>();
  for (const record of known) bySeq.set(record.seq, record);
  for (const record of incoming) bySeq.set(record.seq, record);
  const all = [...bySeq.values()].sort((a, b) => a.seq - b.seq);
  const finals = new Set<string>();
  for (const record of all) {
    if ((record.kind === "message" || record.kind === "thinking") && !record.delta) finals.add(`${record.kind}:${record.id}`);
    if (record.kind === "tool_result") finals.add(`tool_output:${record.id}`);
  }
  return all.filter((record) => !isDelta(record) || !finals.has(`${record.kind}:${(record as { id: string }).id}`));
}

/** Records, oldest first, as the items a chat renders. */
export function foldRecords(records: readonly AgentRecord[]): FoldedEvents {
  const items: AgentItem[] = [];
  // Where each message, thinking block, tool and approval sits in `items`.
  const at = new Map<string, number>();
  let status: AgentStatus | null = null;
  let usage: AgentUsage | null = null;

  const replace = (key: string, next: AgentItem) => {
    items[at.get(key)!] = next;
  };
  const add = (key: string | null, item: AgentItem) => {
    if (key) at.set(key, items.length);
    items.push(item);
  };

  for (const record of records) {
    switch (record.kind) {
      case "user":
        add(null, { type: "user", seq: record.seq, id: record.id, text: record.text, origin: record.origin });
        break;
      case "message":
      case "thinking": {
        const key = `${record.kind}:${record.id}`;
        const index = at.get(key);
        const current = index === undefined ? null : (items[index] as Extract<AgentItem, { type: "message" | "thinking" }>);
        if (!current) {
          add(key, { type: record.kind, seq: record.seq, id: record.id, text: record.text, streaming: record.delta });
        } else if (record.delta) {
          // A delta after the final is a replay; the final already holds it.
          if (current.streaming) replace(key, { ...current, text: current.text + record.text });
        } else {
          replace(key, { ...current, text: record.text, streaming: false });
        }
        break;
      }
      case "tool_call": {
        const key = `tool:${record.id}`;
        const index = at.get(key);
        if (index === undefined) {
          add(key, { type: "tool", seq: record.seq, id: record.id, name: record.name, input: record.input, output: "" });
        } else {
          // Output that arrived before its call (a backend's order) keeps it.
          replace(key, { ...(items[index] as Extract<AgentItem, { type: "tool" }>), name: record.name, input: record.input });
        }
        break;
      }
      case "tool_output":
      case "tool_result": {
        const key = `tool:${record.id}`;
        if (!at.has(key)) add(key, { type: "tool", seq: record.seq, id: record.id, name: "tool", input: null, output: "" });
        const tool = items[at.get(key)!] as Extract<AgentItem, { type: "tool" }>;
        if (record.kind === "tool_output") {
          if (!tool.result) replace(key, { ...tool, output: tool.output + record.text });
        } else {
          const { output, exit_code, error, truncated } = record;
          replace(key, { ...tool, output, result: { output, exit_code, error, truncated } });
        }
        break;
      }
      case "file_change":
        add(null, { type: "file_change", seq: record.seq, id: record.id, path: record.path, diff: record.diff, truncated: record.truncated });
        break;
      case "approval_request":
        add(`approval:${record.id}`, {
          type: "approval",
          seq: record.seq,
          id: record.id,
          tool: record.tool,
          input: record.input,
          reason: record.reason,
        });
        break;
      case "approval_resolution": {
        const key = `approval:${record.id}`;
        const index = at.get(key);
        if (index !== undefined) {
          replace(key, { ...(items[index] as Extract<AgentItem, { type: "approval" }>), resolution: { decision: record.decision, by: record.by } });
        }
        break;
      }
      case "status":
        status = { state: record.state, detail: record.detail };
        break;
      case "usage": {
        usage = {
          model: record.model,
          input_tokens: record.input_tokens,
          output_tokens: record.output_tokens,
          cost_usd: record.cost_usd,
        };
        break;
      }
      case "error":
        add(null, { type: "error", seq: record.seq, message: record.message });
        break;
    }
  }
  return { items, status, usage };
}

/** The tool that sends the assistant's chat replies: its reply is already a chat message. */
export function isReplyTool(name: string): boolean {
  return name.endsWith("omar_reply");
}

/**
 * Whether the main chat shows an item of the assistant's: its actions, not
 * what the chat shows already (the operator's messages, its replies) nor its
 * terminal narration, which its own view keeps. An approval always shows,
 * even for a reply: until answered, the reply waits on it.
 */
export function inMainChat(item: AgentItem): boolean {
  if (item.type === "user" || item.type === "message") return false;
  if (item.type === "tool" && isReplyTool(item.name)) return false;
  return true;
}

export type Interleaved<M> = { kind: "message"; message: M } | { kind: "actions"; items: AgentItem[] };

/**
 * Chat messages and the assistant's items in one thread. A message carries
 * `agent_seq`, the assistant's last event when it was appended: items up to
 * that seq go before it, later ones after the last message. Items at or
 * before the first message's `agent_seq` belong to earlier history (or an
 * earlier chat on the same agent) and are left out.
 */
export function interleave<M extends object>(messages: readonly M[], items: readonly AgentItem[]): Interleaved<M>[] {
  const out: Interleaved<M>[] = [];
  // Optional on the wire: a runtime that predates it sends none.
  const seqOf = (message: M) => {
    const seq = (message as { agent_seq?: unknown }).agent_seq;
    return typeof seq === "number" ? seq : undefined;
  };
  const first = messages.map(seqOf).find((seq) => seq !== undefined);
  let next = 0;
  if (first !== undefined) while (next < items.length && items[next].seq <= first) next += 1;
  const flush = (upTo: number) => {
    const group: AgentItem[] = [];
    while (next < items.length && items[next].seq <= upTo) group.push(items[next++]);
    if (group.length) out.push({ kind: "actions", items: group });
  };
  for (const message of messages) {
    const seq = seqOf(message);
    if (seq !== undefined) flush(seq);
    out.push({ kind: "message", message });
  }
  flush(Infinity);
  return out;
}

function firstString(value: unknown): string | null {
  if (typeof value === "string") return value;
  if (Array.isArray(value) && value.every((part) => typeof part === "string")) return value.join(" ");
  return null;
}

/** One line saying what a tool call does: the command, the file, the pattern. */
export function toolSummary(name: string, input: unknown): string {
  if (input === null || input === undefined) return "";
  if (typeof input !== "object") return String(input);
  const fields = input as Record<string, unknown>;
  for (const key of ["command", "cmd", "file_path", "path", "pattern", "url", "query", "description", "prompt"]) {
    const value = firstString(fields[key]);
    if (value) return value.replace(/\s+/g, " ").trim();
  }
  const json = JSON.stringify(input);
  return json === "{}" ? "" : json;
}

/** Added and removed line counts of a unified diff. */
export function diffStats(diff: string): { added: number; removed: number } {
  let added = 0;
  let removed = 0;
  for (const line of diff.split("\n")) {
    if (line.startsWith("+++") || line.startsWith("---")) continue;
    if (line.startsWith("+")) added += 1;
    else if (line.startsWith("-")) removed += 1;
  }
  return { added, removed };
}

/** Usage as a short line: model, tokens in and out, cost. */
export function usageLine(usage: AgentUsage | null): string {
  if (!usage) return "";
  const tokens = (n: number) => (n >= 1000 ? `${(n / 1000).toFixed(n >= 10_000 ? 0 : 1)}k` : String(n));
  return [
    usage.model,
    usage.input_tokens !== undefined ? `${tokens(usage.input_tokens)} in` : null,
    usage.output_tokens !== undefined ? `${tokens(usage.output_tokens)} out` : null,
    usage.cost_usd !== undefined ? `$${usage.cost_usd.toFixed(usage.cost_usd < 1 ? 3 : 2)}` : null,
  ]
    .filter(Boolean)
    .join(" · ");
}

/** Where an agent's event routes live: the assistant's own, or a worker's. */
export function agentBase(serveUrl: string, agent: string | null): string {
  const root = serveUrl.replace(/\/$/, "");
  return agent === null ? `${root}/v1/agent` : `${root}/v1/agents/${encodeURIComponent(agent)}`;
}
