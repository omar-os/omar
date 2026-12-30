import { english, type Translate } from "./i18n.ts";
import { ASSISTANT, normalizeRuntimeUrl } from "./runtime-client.ts";

/**
 * Token usage and cost from `GET /v1/usage` (src/serve_admin.rs), and how
 * Mission Control words it. The daemon only ever names a credential by its
 * label (an env var's name, `vault:<entry>`, a sign-in), never by its key,
 * and only the fields read here are ever shown.
 */

export type UsageTotals = {
  turns: number;
  input_tokens: number;
  output_tokens: number;
  cache_read_tokens: number;
  cache_write_tokens: number;
  /** Reported cost plus `estimated_usd`. */
  cost_usd: number;
  /** Estimated from the price table for turns whose backend reported no cost. */
  estimated_usd: number;
  /** Turns with no cost at all (a model with no known price): tokens only. */
  unpriced_turns: number;
};

export type CredentialUsage = UsageTotals & { credential: string; provided: boolean };
/** An OMAR agent's chat, its workers included; `conversation_id` null once the chat is gone. */
export type ChatUsage = UsageTotals & { ea_id: number; conversation_id: string | null; title: string | null };
/** One of a chat's own agents, by its session's name: the assistant (`main`) or a worker. A run's agents are in the run. */
export type ChatAgentUsage = UsageTotals & { ea_id: number; agent: string; team: string | null; main: boolean };
export type RunUsage = UsageTotals & { run_id: string; team: string | null; ea_id: number };
export type DayUsage = UsageTotals & { day: string };

export type UsageReport = {
  since: number;
  total: UsageTotals;
  groups: {
    credential?: CredentialUsage[];
    conversation?: ChatUsage[];
    agent?: ChatAgentUsage[];
    run?: RunUsage[];
    day?: DayUsage[];
  };
  prices: { as_of: string; note: string };
};

export type UsageGroup = keyof UsageReport["groups"];

/** Refresh shown usage no more often than this while the page stays open. */
export const USAGE_REFRESH_MS = 30_000;
/**
 * How long after a change to refetch: a turn's usage is written as its reply
 * arrives, and a burst of changes (older history loading) is one fetch.
 */
export const USAGE_SETTLE_MS = 1500;

export async function fetchUsage(serveUrl: string, groups: UsageGroup[], signal?: AbortSignal): Promise<UsageReport> {
  const query = new URLSearchParams({ group_by: groups.join(",") });
  const response = await fetch(`${normalizeRuntimeUrl(serveUrl)}/v1/usage?${query}`, { cache: "no-store", signal });
  if (!response.ok) {
    let message = `HTTP ${response.status}`;
    try {
      const body = (await response.json()) as { error?: unknown };
      if (typeof body.error === "string" && body.error) message = body.error;
    } catch {
      // Not JSON: the status will do.
    }
    throw new Error(message);
  }
  return (await response.json()) as UsageReport;
}

/** 950, 12.3k, 1.2M. */
export function formatTokens(n: number): string {
  const one = (value: number) => value.toFixed(1).replace(/\.0$/, "");
  if (n < 1000) return String(Math.round(n));
  if (n < 999_950) return `${one(n / 1000)}k`;
  return `${one(n / 1_000_000)}M`;
}

/** $0.012 under a dollar, $1.23 from one on. */
export function formatCost(usd: number): string {
  if (usd === 0) return "$0";
  if (usd < 0.001) return "<$0.001";
  return `$${usd.toFixed(usd < 1 ? 3 : 2)}`;
}

/** Input counts cache reads and writes already. */
export function totalTokens(totals: UsageTotals): number {
  return totals.input_tokens + totals.output_tokens;
}

/**
 * Cost as shown: "~" in front when part of it is estimated, "+" after when
 * some turns had no price (so it is a lower bound), null when no turn had a
 * price at all, so only tokens are shown.
 */
export function costLabel(totals: UsageTotals): string | null {
  if (totals.cost_usd === 0 && totals.unpriced_turns > 0) return null;
  return `${totals.estimated_usd > 0 ? "~" : ""}${formatCost(totals.cost_usd)}${totals.unpriced_turns > 0 ? "+" : ""}`;
}

/** "12.3k tokens · ~$0.012", or with `compact` "12.3k · ~$0.012"; null for nothing used. */
export function usageLine(totals: UsageTotals | undefined, t: Translate = english, compact = false): string | null {
  if (!totals || totals.turns === 0) return null;
  const tokens = formatTokens(totalTokens(totals));
  const cost = costLabel(totals);
  return [compact ? tokens : t("usage.tokens", { n: tokens }), cost].filter(Boolean).join(" · ");
}

/** The hover text behind a line: the token split, and what in it is estimated or unpriced. */
export function usageDetail(totals: UsageTotals, asOf: string, t: Translate = english): string {
  const parts = [
    t("usage.split", {
      turns: totals.turns,
      input: formatTokens(totals.input_tokens),
      output: formatTokens(totals.output_tokens),
      cacheRead: formatTokens(totals.cache_read_tokens),
      cacheWrite: formatTokens(totals.cache_write_tokens),
    }),
  ];
  if (totals.estimated_usd > 0) parts.push(t("usage.estimatedPart", { cost: formatCost(totals.estimated_usd), date: asOf }));
  if (totals.unpriced_turns > 0) parts.push(t("usage.unpricedPart", { n: totals.unpriced_turns }));
  return parts.join("\n");
}

/** One chat's usage, its workers included, by the chat's id. */
export function chatUsage(report: UsageReport | null, conversationId: string): ChatUsage | undefined {
  if (!conversationId) return undefined;
  return report?.groups.conversation?.find((row) => row.conversation_id === conversationId);
}

export function runUsage(report: UsageReport | null, runId: string | undefined): RunUsage | undefined {
  if (!runId) return undefined;
  return report?.groups.run?.find((row) => row.run_id === runId);
}

/** One agent's usage across its turns: a chat's worker by name, or its assistant (`ASSISTANT`). */
export function agentUsage(report: UsageReport | null, conversationId: string, agent: string | null): ChatAgentUsage | undefined {
  const chat = chatUsage(report, conversationId);
  if (!chat || agent === null) return undefined;
  return report?.groups.agent?.find((row) =>
    row.ea_id === chat.ea_id && row.team === null && (agent === ASSISTANT ? row.main : !row.main && row.agent === agent));
}

/** What a chat's usage is made of: its assistant, each worker, and each workflow run started from it. */
export function chatBreakdown(report: UsageReport, chat: ChatUsage, t: Translate = english): UsageRow[] {
  const row = (key: string, label: string, totals: UsageTotals): UsageRow => ({
    key,
    label,
    badge: null,
    line: usageLine(totals, t) ?? t("usage.tokens", { n: "0" }),
    detail: usageDetail(totals, report.prices.as_of, t),
  });
  const agents = (report.groups.agent ?? []).filter((agent) => agent.ea_id === chat.ea_id);
  const runs = (report.groups.run ?? []).filter((run) => run.ea_id === chat.ea_id);
  return [
    ...agents.filter((agent) => agent.main).map((agent) => row("main", t("usage.mainAgent"), agent)),
    ...agents.filter((agent) => !agent.main).map((agent) => row(`agent:${agent.team ?? ""}:${agent.agent}`, agent.agent, agent)),
    ...runs.map((run) => row(`run:${run.run_id}`, t("usage.runRow", { name: runName(run) }), run)),
  ];
}

/** A run id is a UUID: its first eight characters tell runs apart. */
function runName(run: RunUsage): string {
  const id = run.run_id.slice(0, 8);
  return run.team ? `${run.team} · ${id}` : id;
}

/** A row of the Usage page and of a chat's breakdown: what it is for, and its line and hover text. */
export type UsageRow = { key: string; label: string; badge: string | null; line: string; detail: string };

export type UsageOverview = {
  total: UsageRow;
  credentials: UsageRow[];
  days: UsageRow[];
  chats: UsageRow[];
  runs: UsageRow[];
  /** Says what "~" means and how old the price table is. */
  pricesNote: string;
};

/**
 * Everything the Usage page shows, as text. Built from named fields only, so
 * nothing else a response might carry can reach the page.
 */
export function usageOverview(report: UsageReport, t: Translate = english): UsageOverview {
  const asOf = report.prices.as_of;
  const row = (key: string, label: string, totals: UsageTotals, badge: string | null = null): UsageRow => ({
    key,
    label,
    badge,
    line: usageLine(totals, t) ?? t("usage.tokens", { n: "0" }),
    detail: usageDetail(totals, asOf, t),
  });
  const { credential = [], conversation = [], run = [], day = [] } = report.groups;
  return {
    total: row("total", t("usage.total"), report.total),
    credentials: credential.map((c) => row(c.credential, c.credential, c, c.provided ? t("usage.provided") : null)),
    // Newest day first.
    days: [...day].reverse().map((d) => row(d.day, d.day, d)),
    chats: conversation.map((c) => row(String(c.ea_id), c.title || t("usage.noChat", { id: c.ea_id }), c)),
    runs: run.map((r) => row(r.run_id, runName(r), r)),
    pricesNote: t("usage.pricesNote", { date: asOf }),
  };
}
