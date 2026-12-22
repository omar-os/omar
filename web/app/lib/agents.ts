/** A worker agent the chat's OMAR agent spawned, as `GET /v1/agents` lists it. */
export type ChatAgent = {
  /** As its tmux session spells it: what its terminal is attached by. */
  name: string;
  backend: string | null;
  /** From its screen: `running`, `idle` or `blocked_on_prompt`. */
  health: string;
  /** Its tracked task's status, absent for an untracked agent. */
  status: string | null;
  task: string;
  project: { id: number; name: string | null } | null;
  /** Another agent that spawned it; absent when the OMAR agent did. */
  parent: string | null;
  /** When its session started, in Unix seconds. */
  started: number | null;
  last_output: string;
};

/** What the panel says an agent is doing, most urgent first. */
export type AgentState = "blocked_on_prompt" | "finished" | "failed" | "running" | "idle";

/** A finished task outranks the screen, which only shows an idle prompt. A
 * prompt outranks the task: a finished agent can still be stuck on one. */
export function agentState(agent: Pick<ChatAgent, "health" | "status">): AgentState {
  if (agent.health === "blocked_on_prompt") return "blocked_on_prompt";
  if (agent.status === "completed") return "finished";
  if (agent.status === "failed" || agent.status === "cancelled") return "failed";
  return agent.health === "idle" ? "idle" : "running";
}

export const STATE_LABELS: Record<AgentState, string> = {
  blocked_on_prompt: "Needs you",
  finished: "Finished",
  failed: "Failed",
  running: "Running",
  idle: "Idle",
};

/** A coarse duration, as a list row has room for: "40s", "12m", "3h 5m", "2d". */
export function formatAge(ms: number): string {
  const seconds = Math.max(0, Math.floor(ms / 1000));
  if (seconds < 60) return `${seconds}s`;
  const minutes = Math.floor(seconds / 60);
  if (minutes < 60) return `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  if (hours < 24) return minutes % 60 ? `${hours}h ${minutes % 60}m` : `${hours}h`;
  return `${Math.floor(hours / 24)}d`;
}

/** Keeps what parses; a runtime that answers something else lists nothing. */
export function parseChatAgents(body: unknown): ChatAgent[] {
  const agents = (body as { agents?: unknown })?.agents;
  if (!Array.isArray(agents)) return [];
  return agents
    .filter((item) => typeof item?.name === "string")
    .map((item) => ({
      name: item.name,
      backend: typeof item.backend === "string" ? item.backend : null,
      health: typeof item.health === "string" ? item.health : "running",
      status: typeof item.status === "string" ? item.status : null,
      task: typeof item.task === "string" ? item.task : "",
      project:
        item.project && typeof item.project.id === "number"
          ? { id: item.project.id, name: typeof item.project.name === "string" ? item.project.name : null }
          : null,
      parent: typeof item.parent === "string" ? item.parent : null,
      started: typeof item.started === "number" ? item.started : null,
      last_output: typeof item.last_output === "string" ? item.last_output : "",
    }));
}

/**
 * When each blocked agent started waiting, as this page first saw it, and
 * which dismissals still hold. A dismissal lasts while the agent stays
 * blocked: once it leaves the list, its next block is a new one and shows.
 */
export function trackBlocked(
  previous: { since: Map<string, number>; dismissed: Set<string> },
  blocked: string[],
  now: number,
): { since: Map<string, number>; dismissed: Set<string> } {
  const current = new Set(blocked);
  return {
    since: new Map(blocked.map((agent) => [agent, previous.since.get(agent) ?? now])),
    dismissed: new Set([...previous.dismissed].filter((agent) => current.has(agent))),
  };
}
