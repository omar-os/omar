// Generated from the Rust wire types by `cargo test protocol`. Do not edit.
//
// The runtime is the single definition of what the protocol is. Editing this
// file makes the client disagree with the daemon, which is the failure the
// generator exists to make impossible.

/** Every status `omar serve` can report a run in. */
export const RUN_STATUSES = ["starting", "running", "stopping", "completed", "stopped", "pausing", "paused", "failed", "hard_stopped"] as const;
export type RunStatus = (typeof RUN_STATUSES)[number];

/** How a mutation asked of a run went. `pending` waits for the run to pause. */
export const MUTATION_STATUSES = ["pending", "applied", "failed"] as const;
export type MutationStatus = (typeof MUTATION_STATUSES)[number];

/** Where a drawing stands. `ready` is compiled but never run, which is what a proposal's preview is. */
export const DIAGRAM_STATUSES = ["ready", "running", "completed", "failed", "paused", "hard_stopped"] as const;
export type DiagramStatus = (typeof DIAGRAM_STATUSES)[number];

/** Where one reaction stands. */
export const REACTION_STATUSES = ["idle", "running", "completed"] as const;
export type ReactionStatus = (typeof REACTION_STATUSES)[number];

/** What an edge means, which decides how it is drawn. */
export const EDGE_KINDS = ["connection", "trigger", "effect"] as const;
export type EdgeKind = (typeof EDGE_KINDS)[number];

/** What a port is for. */
export const PORT_KINDS = ["input", "output", "action"] as const;
export type PortKind = (typeof PORT_KINDS)[number];

/** What an agent's `per` lifetime counts. */
export const LIFETIME_UNITS = ["task", "tag"] as const;
export type LifetimeUnit = (typeof LIFETIME_UNITS)[number];

/** What happened, as the event stream names it. */
export const DIAGRAM_EVENT_KINDS = ["run_started", "tag_advanced", "reaction_started", "reaction_completed", "run_completed", "run_failed", "run_paused", "run_hard_stopped", "run_checkpointed", "clock_started", "check_completed", "agent_attempt", "sandbox_started", "queue_changed"] as const;
export type DiagramEventKind = (typeof DIAGRAM_EVENT_KINDS)[number];

/** Who spoke. */
export const CHAT_ROLES = ["operator", "assistant"] as const;
export type ChatRole = (typeof CHAT_ROLES)[number];

/** How a webhook delivery proves it knows the secret. */
export const WEBHOOK_SENDERS = ["github", "bearer"] as const;
export type WebhookSender = (typeof WEBHOOK_SENDERS)[number];

export type DiagramTag = { timestamp: number, microstep: number, };

export type DiagramInstance = { id: string, name: string,
/**
 * The team it was instantiated from.
 */
team: string,
/**
 * The container this one is drawn inside, or empty for a top-level one.
 *
 * A team can instantiate another team, so containers nest. The id is
 * given rather than the name so a client never has to re-derive one from
 * the other.
 */
parent: string,
/**
 * The Docker Sandbox it runs in, once that sandbox is up. Absent for a
 * team on the host, and for one whose sandbox is still starting.
 */
sandbox?: string, };

export type Lifetime = { unit: LifetimeUnit, count: number, };

export type EnvVar = { name: string, vault?: string | null, value?: string | null, };

export type DiagramAgent = { id: string, name: string, backend: string,
/**
 * The container it is drawn inside.
 */
instance: string,
/**
 * How long its conversation lives, when it says: `per tag`. Absent for
 * the whole run.
 */
lifetime: Lifetime | null,
/**
 * The model it was told to run, when the program named one.
 */
model: string | null,
/**
 * What its team's `env` lines grant it, by name: a literal's value, or
 * the vault entry's name, never a vault value. Its own backend's
 * sign-in it gets without a line, and no other backend's.
 */
env: Array<EnvVar>,
/**
 * A `per` agent's conversation windows, oldest first, each as of its
 * latest change: `invocations` (each with its `reaction`), `attempt_id`,
 * `native_session_id`, `outcome`, `cleanup_status` and the rest of the
 * record the run keeps in `attempts.jsonl`.
 */
attempts: Record<string, unknown>[], };

export type DiagramPort = { id: string, name: string, kind: PortKind, type: string, delay: number | null, value: unknown | null, last_tag: DiagramTag | null, instance: string, };

export type DiagramTimer = { id: string, name: string, offset: number,
/**
 * `0` fires once; anything else re-arms forever.
 */
period: number, last_tag: DiagramTag | null, instance: string, };

export type DiagramCheck = { passed: boolean,
/**
 * `None` when the check was killed at the deadline.
 */
exit_code: number | null, };

export type DiagramReaction = { id: string, name: string,
/**
 * Human-readable task copy; absent in workflows created before task metadata.
 */
title?: string, description?: string, agent: string, order: number, triggers: Array<string>, effects: Array<string>, contract: string, status: ReactionStatus, invocation_id: string | null, instance: string,
/**
 * Nanoseconds this reaction gave itself, or `None` for one bounded only by
 * the run. Carried so a client can draw the bound rather than leaving the
 * operator to read it out of the source.
 */
within: number | null,
/**
 * The task's prompt, for a one-line summary on its card. `None` for a
 * code reaction.
 */
prompt?: string,
/**
 * The latest completion check run, for a task that has one.
 */
check?: DiagramCheck, };

export type DiagramEdge = { id: string, kind: EdgeKind, source: string, target: string,
/**
 * Null when the hop costs nothing. `0` is `after 0`, which costs a
 * microstep; larger values are nanoseconds. Trigger and effect edges
 * carry no delay of their own and are always null.
 */
delay: number | null, };

export type DiagramSnapshot = { protocol_version: number, team: string, sequence: number, status: DiagramStatus, current_tag: DiagramTag | null,
/**
 * Nanoseconds physical time had run past `current_tag` when it executed.
 * `None` before the first tag. A sequence number says how much has been
 * published; this says whether the run is keeping its promises.
 */
lag: number | null,
/**
 * The unix millisecond the run's logical time zero stands at, so a
 * client can read the run's physical clock off its own wall clock,
 * before the first tag and whenever it connected. A resume moves it
 * back by the time the run had already spent. `None` until the loop
 * starts its clock, which is after the agents are up.
 */
clock_origin?: number,
/**
 * The containers to draw. Empty for a program compiled before instances
 * were carried through, which is how a client tells the difference.
 */
instances: Array<DiagramInstance>, agents: Array<DiagramAgent>, ports: Array<DiagramPort>,
/**
 * Empty for a program with no timer, and for bytecode that predates them.
 */
timers: Array<DiagramTimer>, reactions: Array<DiagramReaction>, edges: Array<DiagramEdge>, };

export type DiagramEvent = { protocol_version: number, sequence: number, team: string, tag: DiagramTag | null, kind: DiagramEventKind, payload: Record<string, unknown>, };

export type ProofProblem = {
/**
 * Counted from the theorem's first line; 0 when it is about the whole.
 */
line: number, column: number, message: string, };

export type PropertyVerdict = { name: string, description: string, proved: boolean,
/**
 * The statement and proof as written, so the property can be checked
 * again against an edited program.
 */
statement: string, proof: string,
/**
 * The theorem as it was checked.
 */
theorem: string,
/**
 * The whole Lean file: the model, the shared lemmas and the theorem.
 */
source: string,
/**
 * The ports, reactions and timers its statement names.
 */
mentions: Array<string>, problems: Array<ProofProblem>, };

export type ProposedDesign = { program: string,
/**
 * Companion files relative to program.omar.
 */
files?: Record<string, string>, inputs: Record<string, unknown>,
/**
 * The compiled topology, so the operator sees what they are approving
 * before any run exists.
 */
preview: DiagramSnapshot,
/**
 * Lean declarations the properties share.
 */
lemmas?: string,
/**
 * What the assistant claims of the program, as Lean judged it.
 */
properties?: Array<PropertyVerdict>, };

export type ChatFile = { id: string, name: string, size: number, };

export type ChatMessage = { sequence: number, role: ChatRole, text: string,
/**
 * Commentary while working, rather than something awaiting an answer.
 */
progress: boolean,
/**
 * Runtime guidance does not finish or interrupt an assistant turn.
 * An optional field keeps saved chats readable by older runtimes.
 */
runtime?: boolean,
/**
 * A runtime notice that ends the assistant's turn: it cannot answer,
 * or the operator stopped waiting. Optional, like `runtime`.
 */
ends_turn?: boolean,
/**
 * The operator interrupted the turn (Esc). Shown as a red status line.
 * Optional, like `runtime`.
 */
interrupted?: boolean,
/**
 * The assistant's process ended with the turn, so restarting it is the
 * way on: Mission Control offers that under the message. Optional, like
 * `runtime`.
 */
restart?: boolean,
/**
 * The assistant asked the operator something and waits on the answer.
 * Optional, like `runtime`, so older saved chats still load.
 */
question?: boolean, design: ProposedDesign | null,
/**
 * Diagram components the operator had selected when they sent this.
 * "this one" is unresolvable in text; a selection says which.
 */
selection: Array<string>,
/**
 * Files the assistant attached to this reply, for the operator to download.
 * Optional, like `runtime`, so older saved chats still load.
 */
files?: Array<ChatFile>,
/**
 * The assistant's last event (`backend::events`) when this message was
 * added, so Mission Control can show the assistant's own actions
 * between the messages they came between. Optional, like `runtime`.
 */
agent_seq?: number,
/**
 * When it was added, in milliseconds like the chat's timestamps; set by
 * `History::append_to`. Messages saved before it existed have none.
 * The admin activity metrics place messages in time by it.
 */
at?: number, };

export type WorkflowDraft = { design: ProposedDesign, filename: string,
/**
 * A later assistant proposal supersedes an older edited draft.
 */
proposal_sequence: number, };

export type WorkflowState = { revision: number, name: string | null, draft: WorkflowDraft | null,
/**
 * Sequence of the last proposal the operator discarded; 0 when none. The
 * transcript keeps the message, so a reload must not show it again.
 */
discarded_proposal: number, };

export type Conversation = { id: string, title: string, ea_id: number | null, created_at: number, updated_at: number, messages: Array<ChatMessage>, workspace: WorkflowState,
/**
 * The OMAR main chat: one per history, always listed first, never
 * archived, deleted or renamed. Its assistant reads the other chats and
 * starts new ones (`serve::agent_chats`).
 */
main: boolean, };

export type ConversationSummary = { id: string, title: string, main: boolean, created_at: number, updated_at: number, message_count: number, ea_id: number | null, workflow_name: string | null, busy: boolean,
/**
 * The assistant's last word was a question the operator has not answered.
 */
awaiting_input: boolean, run: RunRecord | null, };

export type MutationRecord = { status: MutationStatus,
/**
 * One line per instruction of the plan.
 */
changes: Array<string>,
/**
 * Queued events the new program had no port or timer for.
 */
dropped?: Array<string>,
/**
 * The `mutation` checkpoint the run continues from.
 */
checkpoint?: string, error?: string, };

export type RunRecord = { run_id: string, team: string, status: RunStatus, diagram_address: string | null, started_at: number,
/**
 * Last meaningful run activity, in milliseconds like chat timestamps.
 */
activity_at: number, finished_at: number | null, error: string | null,
/**
 * Input ports the run was admitted with, so its timeline can be
 * projected again later from the same starting point.
 */
present?: Array<string>,
/**
 * Output ports a finished run ended with.
 */
outputs?: Record<string, unknown>,
/**
 * State variables a finished run ended with.
 */
state?: Record<string, unknown>,
/**
 * The last mutation asked of the run, and how it went.
 */
mutation?: MutationRecord, };

export type TriggerSource = { "kind": "webhook", sender: WebhookSender, secret: string, } | { "kind": "button", label: string, } | { "kind": "api", };

export type TriggerAction = { name: string, type: string, delay: number | null, sources: Array<TriggerSource>,
/**
 * Its webhook's path on this daemon, when it has one. The same for every
 * run of the workflow.
 */
webhook_path?: string, };

export type RunTriggers = { run_id: string, team: string,
/**
 * `omar up --url`, when it is HTTPS: where a sender on the internet
 * reaches `webhook_path`.
 */
public_url: string | null,
/**
 * This machine's own address for it, for local senders.
 */
local_url: string, actions: Array<TriggerAction>, };
