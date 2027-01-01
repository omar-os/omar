"use client";

import { FormEvent, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, useSyncExternalStore } from "react";
import { ChatMessage as ChatMessageView } from "./chat-message";
import { QuoteSelection } from "./quote-selection";
import { ComposerQuotes } from "./composer-quotes";
import { attachmentRefusal, enterSends, loadDraft, saveDraft, TOUCH_TYPING, withAttachments, withQuotes, type QuoteItem } from "./lib/composer";
import { ChatHistory, OmarLogo, useHistoryDrawer, useMediaQuery } from "./chat-history";
import { Artifacts } from "./artifacts";
import { DeployConfirmation, type DeployOptions } from "./deploy-confirmation";
import { responseGuide } from "./lib/response-guide";
import { describeRunFailure } from "./lib/run-feedback";
import { AgentTerminal } from "./agent-terminal";
import { AgentChat, AgentItems, useAgentEvents } from "./agent-chat";
import { inMainChat, interleave } from "./lib/agent-events";
import { TraceExplorer } from "./trace-explorer";
import { firingComponents } from "./lib/run-trace";
import { Timeline } from "./timeline";
import { BackendMenu, MissingBackend } from "./backend-menu";
import { BackendsPage } from "./backends-page";
import { SecretsPage } from "./secrets-page";
import { ChatUsageMenu, UsagePage, useUsage } from "./usage-page";
import { agentUsage, chatUsage, runUsage, usageDetail, usageLine } from "./lib/usage";
import { MemoryManager } from "./memory-manager";
import { UpgradeDialog } from "./upgrade-dialog";
import { SettingsMenu, useShowTerminal, type Account } from "./settings-menu";
import { DiagramCanvas } from "./diagram/diagram-canvas";
import { OmarEditor } from "./omar-source";
import { PortPanel } from "./port-panel";
import { RunActions } from "./run-actions";
import { WorkflowDraftStore } from "./lib/workflow-state";
import { coalesce } from "./lib/coalesce";
import { PropertiesPanel } from "./properties";
import { Resizer } from "./resizer";
import { useWorkflowNames } from "./lib/workflow-names";
import { WorkflowIcon } from "./workflow-icon";
import { StepInspector } from "./step-inspector";
import { Waiting } from "./waiting";
import { AgentsPanel } from "./agents-panel";
import { BlockedPrompts } from "./blocked-prompts";
import {
  eaDesignAgent,
  scriptedDesignAgent,
  type DesignAgent,
} from "./lib/design-agent";
import { reviewProgram, reviewWorkflow } from "./lib/fixtures";
import {
  applyDiagramEvent,
  formatDuration,
  isRunFinished,
  openInputs,
  type ChatFile,
  type ChatMessage,
  type ConversationSummary,
  type DiagramEvent,
  type DiagramSnapshot,
  type PendingInvocation,
  type ProposedDesign,
  type RunRecord,
} from "./lib/protocol";
import type { BlockedAgent, TimelineStep } from "./lib/runtime-client";
import { cachedChats } from "./lib/chat-list-cache";
import {
  answerApproval,
  answerPanel,
  ASSISTANT,
  dismissBlocked,
  fetchBlockedAgents,
  sessionAgentName,
  attachmentUrl,
  chatFileUrl,
  checkServeHealth,
  type ServeAccess,
  diagramUrlFor,
  fetchChatFiles,
  fetchDiagram,
  fetchRunSnapshot,
  fetchPanel,
  fetchRun,
  checkProgram,
  fetchCheckpoint,
  fetchCheckpoints,
  fetchRunTimeline,
  mutateRun,
  uploadAttachment,
  fetchRunProgram,
  pauseRun,
  resumeRun,
  rollbackRun,
  type CheckpointDetail,
  type CheckpointSummary,
  startRun,
  stopRun,
  hardStopRun,
  subscribeToDiagram,
  fetchConversations,
  selectConversation,
  fetchBackendStatus,
  checkProperties,
  openProofEditor,
  AssistantUnreachable,
  describeError,
  isUnreachable,
  reconnectNow,
} from "./lib/runtime-client";
import { tr, useT } from "./lib/i18n";

/**
 * The operator's position in the flow. A design is never executed without
 * passing through `review`, which is the confirmation gate.
 */
type Phase =
  | "idle"
  | "drafting"
  | "review"
  | "spawning"
  | "observing"
  | "finished"
  | "failed";

/** Whether `omar serve` is reachable, tracked separately from the flow phase. */
type Daemon =
  | { state: "demo" }
  | { state: "checking" }
  | { state: "live" }
  | { state: "offline"; reason: string };

const HEALTH_POLL_MS = 5000;
/** A chat stream down this long is shown as reconnecting: shorter is a blink. */
const STREAM_DOWN_MS = 1500;
/** Scrolled this close to the top of the thread, older messages are paged in. */
const NEAR_TOP = 600;
/** How long "Jump to latest" glides. */
const JUMP_MS = 420;
const SCROLL_KEYS = new Set(["ArrowUp", "ArrowDown", "PageUp", "PageDown", "Home", "End", " "]);

/**
 * Scrolls `thread` to its end with an iOS-like ease-out: fast, then settling.
 * A far jump starts a screen above the end, so the glide stays short; reduced
 * motion jumps at once. The operator's wheel, touch or scroll key stops it.
 * Returns what stops it.
 */
function glideToEnd(thread: HTMLElement): () => void {
  const end = () => thread.scrollHeight - thread.clientHeight;
  if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
    thread.scrollTop = end();
    return () => {};
  }
  thread.scrollTop = Math.max(thread.scrollTop, end() - thread.clientHeight);
  // Measured from the end, which moves when messages arrive or older ones
  // are added above.
  const distance = end() - thread.scrollTop;
  const start = performance.now();
  let frame = 0;
  const onKey = (event: KeyboardEvent) => { if (SCROLL_KEYS.has(event.key)) stop(); };
  const stop = () => {
    cancelAnimationFrame(frame);
    thread.removeEventListener("wheel", stop);
    thread.removeEventListener("touchstart", stop);
    window.removeEventListener("keydown", onKey);
  };
  const step = (now: number) => {
    const t = Math.min(1, (now - start) / JUMP_MS);
    thread.scrollTop = end() - distance * (1 - t) ** 4;
    if (t < 1) frame = requestAnimationFrame(step);
    else stop();
  };
  thread.addEventListener("wheel", stop, { passive: true });
  thread.addEventListener("touchstart", stop, { passive: true });
  window.addEventListener("keydown", onKey);
  frame = requestAnimationFrame(step);
  return stop;
}
/** How often the runtime is asked which agents wait on a terminal prompt. */
const BLOCKED_POLL_MS = 3000;
/** How often a live run's snapshot and panel are refetched, at most. */
const SNAPSHOT_REFRESH_MS = 1000;
/** Events that change what the run is, not only what it shows: applied and
    refetched at once rather than with the next frame or refresh. */
const CONTROL_EVENTS = new Set<DiagramEvent["kind"]>(["run_started", "run_completed", "run_failed", "run_paused", "run_hard_stopped", "run_checkpointed"]);
/**
 * Column bounds. A panel dragged below its minimum collapses to nothing rather
 * than lingering unusably narrow; its divider becomes the control to bring it
 * back, which is why there are no separate show/hide buttons.
 */
const MIN_BUILDER = 300;
const MIN_INSPECTOR = 260;
const MIN_DIAGRAM = 320;
const DEFAULT_BUILDER = 520;
const DEFAULT_INSPECTOR = 400;
/** Drag past this fraction of a panel's minimum and it collapses. */
const COLLAPSE_AT = 0.6;

function clamp(value: number, min: number, max: number): number {
  return Math.min(max, Math.max(min, value));
}

/** A file attached to the next message, previewed from the browser's copy. */
type Attachment = { key: string; name: string; preview: string; isImage: boolean; path: string | null };

/** `account`: signed in on the login screen. */
type StudioProps = { serveUrl?: string; designAgent?: DesignAgent; account?: Account };

export function Studio({ serveUrl = "", designAgent, account }: StudioProps) {
  const t = useT();
  const [selected, setSelected] = useState<string | null>(null);
  const [restoredUrl, setRestoredUrl] = useState<string | null>(null);
  // Known before the workspace renders, so a view port never flashes controls.
  const [readOnly, setReadOnly] = useState(false);
  // A view that also shows backends, secrets and usage.
  const [credentialed, setCredentialed] = useState(false);
  const setAccess = useCallback((health: { access: ServeAccess; credentialed?: true }) => {
    setReadOnly(health.access === "view");
    setCredentialed(health.access === "view" && health.credentialed === true);
  }, []);
  const select = useCallback((conversation: ConversationSummary) => {
    setSelected(conversation.id);
    const url = new URL(window.location.href);
    if (url.searchParams.get("view") === "traces" && url.searchParams.get("chat") !== conversation.id) {
      if (url.searchParams.has("chat")) url.searchParams.delete("run");
      url.searchParams.set("chat", conversation.id);
      window.history.replaceState(window.history.state, "", url);
    }
    try { sessionStorage.setItem(`omar-chat:${serveUrl}`, conversation.id); localStorage.setItem(`omar-chat:${serveUrl}`, conversation.id); } catch { /* Server also remembers selection. */ }
  }, [serveUrl]);
  useEffect(() => {
    if (!serveUrl) return;
    let saved: string | null = null;
    try { saved = sessionStorage.getItem(`omar-chat:${serveUrl}`) || localStorage.getItem(`omar-chat:${serveUrl}`); } catch { /* Use server selection. */ }
    saved = new URLSearchParams(window.location.search).get("chat") ?? saved;
    const abort = new AbortController();
    const health = checkServeHealth(serveUrl, abort.signal).then((health) => {
      if (!abort.signal.aborted && health.ok) setAccess(health);
      return health.ok && health.access === "view";
    });
    // A workflow the cached list still has opens without waiting for the
    // server's list; that list only corrects it if the workflow is gone.
    const cached = saved && cachedChats(serveUrl)?.some((chat) => chat.id === saved) ? saved : null;
    if (cached) void health.catch(() => {}).then(() => {
      if (abort.signal.aborted) return;
      setSelected((current) => current ?? cached);
      try { sessionStorage.setItem(`omar-chat:${serveUrl}`, cached); } catch { /* Fall back to the server. */ }
      setRestoredUrl(serveUrl);
    });
    void fetchConversations(serveUrl, abort.signal).then(async (history) => {
      const view = await health;
      if (abort.signal.aborted) return;
      // With nothing saved, the runtime's selection opens, unless it is a
      // blank chat: then the main chat does, and becomes the runtime's
      // selection too, as choosing it from the list would.
      const main = history.conversations.find((chat) => chat.main)?.id;
      const active = history.conversations.find((chat) => chat.id === history.active_id);
      const blank = !active || (!active.message_count && !active.workflow_name && !active.run);
      const id = saved && history.conversations.some((chat) => chat.id === saved) ? saved : (blank && main) || history.active_id;
      if (id === main && id !== history.active_id && !view) await selectConversation(serveUrl, id).catch(() => {});
      if (abort.signal.aborted) return;
      if (cached) {
        if (id !== cached) setSelected((current) => current === cached ? id : current);
        return;
      }
      setSelected(id);
      // Pin the initial selection too: another tab can change the shared
      // fallback before this tab has ever explicitly selected a workflow.
      try { sessionStorage.setItem(`omar-chat:${serveUrl}`, id); } catch { /* Fall back to the server. */ }
      setRestoredUrl(serveUrl);
    }).catch(async () => { await health; if (!abort.signal.aborted) setRestoredUrl(serveUrl); });
    return () => abort.abort();
  }, [serveUrl, setAccess]);
  // Resolve the tab's saved selection before subscribing to the daemon's
  // default chat. Otherwise its initial replay can overwrite this tab's choice.
  if (serveUrl && restoredUrl !== serveUrl) return <main className="studio-shell"><p className="workspace-loading" role="status">{t("studio.openingWorkflows")}</p></main>;
  const scopedUrl = selected ? `${serveUrl.replace(/\/$/, "")}/chats/${encodeURIComponent(selected)}` : serveUrl;
  return <StudioWorkspace serveUrl={scopedUrl} historyUrl={serveUrl}
    designAgent={designAgent} selectedId={selected} onSelect={select}
    readOnly={readOnly} credentialed={credentialed} onAccess={setAccess} account={account} />;
}

/** The browser's lasting storage, or null where it is off (some private windows throw). */
function browserStorage(): Storage | null {
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

/** Where Esc already means something: closing a menu, popover or dialog. */
const ESC_OWNERS = 'dialog, [role="dialog"], [role="menu"], [role="listbox"], .quote-popover, .quote-comment';
/** Open overlays that take Esc wherever focus is; a native dialog closes on it. */
const OPEN_OVERLAYS = 'dialog[open], [role="dialog"], [role="menu"], .quote-comment';

function StudioWorkspace({ serveUrl = "", historyUrl, designAgent, selectedId, onSelect, readOnly, credentialed, onAccess, account }: StudioProps & {
  historyUrl: string;
  selectedId: string | null;
  onSelect: (conversation: ConversationSummary) => void;
  /** Served from a view port: watch everything, change nothing. */
  readOnly: boolean;
  /** A view of the daemon's own: backends, secrets and usage are shown too. */
  credentialed: boolean;
  onAccess: (health: { access: ServeAccess; credentialed?: true }) => void;
}) {
  const t = useT();
  const isDemo = serveUrl.trim().length === 0;
  const draftStore = useMemo(() => new WorkflowDraftStore(serveUrl, readOnly), [serveUrl, readOnly]);
  const saveStatus = useSyncExternalStore(draftStore.subscribe, draftStore.snapshot, () => "Saved");
  const proposalSequenceRef = useRef(0);
  // The transcript keeps a discarded proposal; replaying it must not bring it back.
  const discardedProposalRef = useRef(0);
  // Requests from a previous selection must not update the retained workspace.
  const scopeRef = useRef(0);
  useEffect(() => {
    scopeRef.current += 1;
    return () => { scopeRef.current += 1; };
  }, [serveUrl]);
  const [snapshot, setSnapshot] = useState<DiagramSnapshot | null>(
    isDemo ? reviewWorkflow : null,
  );
  const [source, setSource] = useState(isDemo ? reviewProgram : "");
  const sourceRef = useRef(source);
  useEffect(() => { sourceRef.current = source; }, [source]);
  /** What the program is called. Named for the team it declares until the
      operator says otherwise. */
  const [filename, setFilename] = useState(
    isDemo ? `${reviewWorkflow.team}.omar` : "program.omar",
  );
  /** What the compiler said about the source as it stands. */
  const [sourceErrors, setSourceErrors] = useState<string[]>([]);
  const [checking, setChecking] = useState(false);
  const [applyingConfiguration, setApplyingConfiguration] = useState(false);
  // What applying the edited source to the run would change, while the
  // operator decides; and whether an applied change is still landing.
  const [mutationPlan, setMutationPlan] = useState<{ fromAssistant: boolean } | null>(null);
  /** The source the live run executes, which an edit is shown against. */
  const [runningProgram, setRunningProgram] = useState<{ run: string; program: string } | null>(null);
  const [mutating, setMutating] = useState(false);
  /** What the source pane held before the assistant's change replaced it, so
      declining the change puts the running program back. */
  const declinedRef = useRef<{ source: string; design: ProposedDesign | null } | null>(null);
  /** Takes a proposal that arrives while the run is live; set after render
      so the chat subscription always reaches the current one. */
  const proposeChangeRef = useRef<(design: ProposedDesign) => void>(() => {});
  /** Every tag the program passes through, projected or observed. */
  const [steps, setSteps] = useState<TimelineStep[]>([]);
  const [truncated, setTruncated] = useState(false);
  const [stepIndex, setStepIndex] = useState(0);
  const [timelineOpen, setTimelineOpen] = useState(false);
  const [workspaceView, setWorkspaceView] = useState<"traces" | "split" | "topology" | null>(() => {
    const view = typeof window === "undefined" ? null : new URLSearchParams(window.location.search).get("view");
    return view === "traces" || view === "split" ? view : null;
  });
  const traceMode = workspaceView === "traces";
  /** Topology and trace side by side, the trace's picked event lit on the diagram. */
  const splitMode = workspaceView === "split";
  function changeView(view: "traces" | "split" | "topology") {
    setWorkspaceView(view);
    const url = new URL(window.location.href);
    if (view !== "topology") {
      url.searchParams.set("view", view);
      if (selectedId) url.searchParams.set("chat", selectedId);
    }
    else { url.searchParams.delete("view"); url.searchParams.delete("run"); url.searchParams.delete("chat"); }
    window.history.replaceState(window.history.state, "", url);
  }
  /** Following the run rather than being scrubbed by hand. */
  const [following, setFollowing] = useState(true);
  /** Ports the operator has set on the live run. */
  // can flip back and forth once there is.
  const [tab, setTab] = useState<"source" | "events" | "properties">("source");
  /** What the run's web agents are waiting to be given. */
  const [pending, setPending] = useState<PendingInvocation[]>([]);
  const [answering, setAnswering] = useState(false);
  const [builderWidth, setBuilderWidth] = useState(DEFAULT_BUILDER);
  const [inspectorWidth, setInspectorWidth] = useState(0);
  // The first design splits the window down the middle. After that the widths
  // are the operator's, so this only ever fires once.
  const arrangedRef = useRef(isDemo);
  const workspaceRef = useRef<HTMLElement | null>(null);
  const dragOriginRef = useRef({
    builder: DEFAULT_BUILDER,
    inspector: DEFAULT_INSPECTOR,
  });
  // Deploying starts real agents, so the button arms a second, explicit step.
  const [confirming, setConfirming] = useState(false);
  const [daemon, setDaemon] = useState<Daemon>(
    isDemo ? { state: "demo" } : { state: "checking" },
  );
  // Bumped by "Retry now" to probe at once instead of at the next poll.
  const [healthProbe, setHealthProbe] = useState(0);
  const [phase, setPhase] = useState<Phase>("idle");
  const [assistantBusy, setAssistantBusy] = useState(false);
  /** The chat's stream dropped and is reopening in place. */
  const [streamDown, setStreamDown] = useState(false);
  const [selectingChat, setSelectingChat] = useState(false);
  const [hydratedUrl, setHydratedUrl] = useState(isDemo ? serveUrl : null);
  const switchingChat = selectingChat || hydratedUrl !== serveUrl;
  const [design, setDesign] = useState<ProposedDesign | null>(null);
  /** The property whose components the diagram singles out, in the design it
      belongs to: a new design starts with none. */
  const [propertyPick, setPropertyPick] = useState<{ design: ProposedDesign; name: string } | null>(null);
  /** The program a design's verdicts were last checked against, if not its own. */
  const [recheckedProgram, setRecheckedProgram] = useState<{ design: ProposedDesign; program: string } | null>(null);
  const [checkingProperties, setCheckingProperties] = useState(false);
  const [openingProofs, setOpeningProofs] = useState(false);
  const [propertyError, setPropertyError] = useState("");
  const [run, setRun] = useState<RunRecord | null>(null);
  const [error, setError] = useState("");
  // The run's checkpoints, drawn on the timeline; the one a resume would
  // continue from; and the one whose preview is open.
  const [checkpoints, setCheckpoints] = useState<CheckpointSummary[]>([]);
  const [resumePoint, setResumePoint] = useState<string | null>(null);
  // The pick is remembered with the run it was made in, so a new run starts
  // with none without an effect having to clear it.
  const [checkpointPick, setCheckpointPick] = useState<{ run: string; id: string } | null>(null);
  const [checkpointDetail, setCheckpointDetail] = useState<CheckpointDetail | null>(null);
  // Bumped whenever the run says a checkpoint landed, so the listing refetches.
  const [checkpointEpoch, setCheckpointEpoch] = useState(0);
  const [prompt, setPrompt] = useState("");
  /** Message text the operator chose to "Chat about this", each sent as a blockquote and its comment. */
  const [quotes, setQuotes] = useState<QuoteItem[]>([]);
  /** Files for the next message; `path` is set once the runtime has saved one. */
  const [attachments, setAttachments] = useState<Attachment[]>([]);
  /** Files are being dragged over the conversation. */
  const [dropping, setDropping] = useState(false);
  /** Operator messages sent while an earlier one was unanswered. */
  const [queued, setQueued] = useState<number[]>([]);
  /** Whether the last operator message seen is still unanswered, and up to which sequence. */
  const awaitingRef = useRef({ awaiting: false, sequence: 0 });
  /** Diagram components the operator has highlighted for the next message. */
  const [selection, setSelection] = useState<string[]>([]);
  /** The agent whose terminal is open, if any. */
  const [terminalAgent, setTerminalAgent] = useState<string | null>(null);
  /** The agent whose chat is open, if any: `ASSISTANT` for the assistant's own activity. */
  const [chatAgent, setChatAgent] = useState<string | null>(null);
  /** Settings → Advanced → Show terminal: agents open as terminals, not chats. */
  const showTerminal = useShowTerminal();
  /** Open an agent the way this browser shows them. */
  const openAgent = useCallback((agent: string) => (showTerminal ? setTerminalAgent : setChatAgent)(agent), [showTerminal]);
  const [backendsOpen, setBackendsOpen] = useState(false);
  // Bumped when the assistant's backend may have changed, to ask again
  // whether its CLI is installed.
  const [backendAsked, setBackendAsked] = useState(0);
  const [secretsOpen, setSecretsOpen] = useState(false);
  const [usageOpen, setUsageOpen] = useState(false);
  // The assistant's Memory manager, opened from the Settings menu.
  const [memoryOpen, setMemoryOpen] = useState(false);
  /** The demo sidebar's search, over its one workflow. */
  const [demoQuery, setDemoQuery] = useState("");
  const [upgradeOpen, setUpgradeOpen] = useState(false);
  const [historyOpen, setHistoryOpen] = useState(true);
  const [drawerOpen, setDrawerOpen] = useState(false);
  const [historyRevision, setHistoryRevision] = useState(0);
  /** The open chat is the OMAR main chat. */
  const [mainChat, setMainChat] = useState(false);
  const [filesOpen, setFilesOpen] = useState(false);
  const [inspected, setInspected] = useState<string | null>(null);
  const composerRef = useRef<HTMLTextAreaElement>(null);
  const historyButtonRef = useRef<HTMLButtonElement>(null);
  const historyRailButtonRef = useRef<HTMLButtonElement>(null);
  const historyDrawer = useHistoryDrawer();
  // Below desktop width the panes take turns instead of sharing columns: on a
  // tablet the conversation stays beside whichever of topology or source is
  // picked; on a phone one pane fills the screen. A tab bar switches them.
  const compact = useMediaQuery("(max-width: 1100px)");
  const phone = useMediaQuery("(max-width: 760px)");
  const touch = useMediaQuery(TOUCH_TYPING);
  const [pane, setPane] = useState<"chat" | "workflow" | "source">("chat");
  // Errors (a refused deploy, say) are reported in the conversation, so a
  // phone showing another pane brings it forward.
  const [shownError, setShownError] = useState(error);
  if (error !== shownError) {
    setShownError(error);
    if (error && phone) setPane("chat");
  }
  /** Whether the drawer's toggle has seen a chat open, so the next is a switch. */
  const chatShownRef = useRef(false);
  useEffect(() => {
    if (!historyDrawer || switchingChat || serveUrl === historyUrl) return;
    // Not for the chat the page opens on: focus moved before any tap or key
    // draws a focus ring on the toggle.
    const switched = chatShownRef.current;
    chatShownRef.current = true;
    // Not from the composer: the operator may have started typing while the chat loaded.
    if (switched && document.activeElement !== composerRef.current) historyButtonRef.current?.focus();
  }, [historyDrawer, serveUrl, historyUrl, switchingChat]);
  const historyVisible = !isDemo && (historyDrawer ? drawerOpen : historyOpen);
  function closeHistory() {
    if (historyDrawer) setDrawerOpen(false);
    else setHistoryOpen(false);
    historyButtonRef.current?.focus();
  }
  function openHistory() {
    if (historyDrawer) setDrawerOpen(true);
    else setHistoryOpen(true);
  }
  useEffect(() => {
    if (!isDemo && !historyDrawer && !historyOpen) historyRailButtonRef.current?.focus();
  }, [historyDrawer, historyOpen, isDemo]);

  const conversationIdRef = useRef<string | null>(null);
  const [conversationId, setConversationId] = useState("");
  /** The chat a message goes to is settled once it is selected: the composer
      takes input and sends while that chat is still loading. A send is
      addressed to the selected chat's own URL, so it can never reach the chat
      still on screen, and its echo waits in that chat's replay. */
  const composerReady = !selectingChat && (isDemo || selectedId !== null || conversationId !== "");
  /**
   * The chat the composer writes to (it changes at the click, before that
   * chat loads), and the one whose saved draft it has taken up: a draft is
   * kept per chat in the browser, so a reload, a discarded tab or a sign-in
   * does not lose it. Not saved mid-switch, when the composer is being emptied.
   */
  const draftChat = isDemo || readOnly ? null : selectedId ?? (conversationId || null);
  const [draftFor, setDraftFor] = useState<string | null>(null);
  // Taken up as the chat changes, while rendering: an effect would first
  // show the composer without it.
  if (draftChat && draftFor !== draftChat) {
    setDraftFor(draftChat);
    const saved = loadDraft(browserStorage(), historyUrl, draftChat);
    if (saved) {
      // Anything typed since the click is kept over what was saved.
      setPrompt((current) => current || saved.text);
      setQuotes((current) => (current.length ? current : saved.quotes));
      setAttachments((current) => (current.length ? current : saved.attachments.map((file) => ({
        ...file,
        key: `draft:${file.path}`,
        // The browser's copy is gone; the runtime serves the saved one.
        preview: file.isImage ? attachmentUrl(historyUrl, file.path) ?? "" : "",
      }))));
    }
  }
  useEffect(() => {
    if (!draftChat || draftFor !== draftChat || selectingChat) return;
    const files = attachments.flatMap(({ name, path, isImage }) => (path ? [{ name, path, isImage }] : []));
    saveDraft(browserStorage(), historyUrl, draftChat, { text: prompt, quotes, attachments: files });
  }, [draftChat, draftFor, selectingChat, historyUrl, prompt, quotes, attachments]);
  const workflowNames = useWorkflowNames(historyUrl);
  const [conversationTitle, setConversationTitle] = useState("What should the team do?");
  /** The web agent whose port panel is open. A program may declare several,
      each with its own ports and prompts, so this names one rather than
      merging them into a shared view. */
  const [panelAgent, setPanelAgent] = useState<string | null>(null);

  /**
   * Which inputs the projection should treat as arriving.
   *
   * A closed loop has none, and `project` seeds every timer regardless — so a
   * timer-driven program projects correctly from an empty set. What is left
   * here is the dangling case: a port nothing writes would never arrive on its
   * own, and the question the timeline answers is what the program would do if
   * it did.
   */
  const present = useMemo(
    () => (snapshot ? openInputs(snapshot).map((port) => port.name) : []),
    [snapshot],
  );
  /**
   * The same list as a value rather than an identity.
   *
   * `present` is derived from the snapshot, and the projection sets the
   * snapshot — so depending on the array itself means every projection asks
   * for another one, forever. What matters is which ports are in it.
   */
  const presentKey = present.join("\u0000");
  /**
   * Which check is the current one.
   *
   * Aborting a request tells the network to stop; it does not decide whether a
   * reply that already arrived is still wanted. A reply is applied when it is
   * the newest one asked for, which is the actual question.
   */
  const checkTokenRef = useRef(0);
  // Read by the check, which must not re-run every time a run advances.
  const runRef = useRef<RunRecord | null>(null);
  useEffect(() => {
    runRef.current = run;
  }, [run]);

  /**
   * What the tag being shown touches: the ports carrying a value and the
   * reactions firing. Ids, because that is what the drawing is keyed by.
   */
  const highlighted = useMemo(() => {
    const step = steps[stepIndex];
    if (!step || !snapshot) return new Set<string>();
    // Looked up rather than built: an id is not its name with a prefix on it —
    // a reaction's id carries the instance its name may not — and guessing the
    // shape would light nothing while looking like it worked.
    const lit = new Set<string>();
    const mark = (
      entities: { id: string; name: string }[],
      names: string[],
    ) => {
      for (const name of names) {
        const found = entities.find((entity) => entity.name === name);
        if (found) lit.add(found.id);
      }
    };
    mark(snapshot.ports, step.events);
    mark(snapshot.timers, step.events);
    mark(snapshot.reactions, step.reactions);
    return lit;
  }, [steps, stepIndex, snapshot]);
  /** The trace's picked event, beside the diagram: the reaction that fired and what triggered it. */
  const [traceReaction, setTraceReaction] = useState<string | null>(null);
  const traceHighlight = useMemo(() => {
    if (!splitMode || !traceReaction || !snapshot) return undefined;
    const lit = firingComponents(snapshot, traceReaction);
    return lit.size ? lit : undefined;
  }, [splitMode, traceReaction, snapshot]);
  const properties = useMemo(() => design?.properties ?? [], [design]);
  const property = propertyPick && propertyPick.design === design ? propertyPick.name : null;
  const setProperty = (name: string | null) =>
    setPropertyPick(name && design ? { design, name } : null);
  // A new design brings its own verdicts, checked against its own program.
  const checkedProgram =
    recheckedProgram && recheckedProgram.design === design ? recheckedProgram.program : design?.program ?? null;
  // A design without properties has no tab to show them in.
  const shownTab = tab === "properties" && properties.length === 0 ? "source" : tab;
  /**
   * What the selected property is about: the components its statement names,
   * the teams they sit in, and every team those sit in. The diagram dims the
   * rest, so the operator sees which part of the system a guarantee covers.
   */
  const propertyFocus = useMemo(() => {
    const verdict = properties.find((candidate) => candidate.name === property);
    if (!verdict || !snapshot) return undefined;
    const ids = new Set<string>();
    const owners = new Set<string>();
    for (const name of verdict.mentions) {
      for (const entity of [
        ...snapshot.ports.filter((port) => port.name === name),
        ...snapshot.timers.filter((timer) => timer.name === name),
        ...snapshot.reactions.filter((reaction) => reaction.id === `reaction::${name}`),
      ]) {
        ids.add(entity.id);
        owners.add(entity.instance);
      }
    }
    for (let owner of owners) {
      // Instances are named by their full path, so each prefix is a parent.
      while (owner) {
        ids.add(`instance::${owner}`);
        owner = owner.includes(".") ? owner.slice(0, owner.lastIndexOf(".")) : "";
      }
    }
    return ids;
  }, [properties, property, snapshot]);
  const propertiesStale = properties.length > 0 && checkedProgram !== null && source !== checkedProgram;
  async function recheckProperties() {
    if (!design) return;
    setCheckingProperties(true);
    setPropertyError("");
    const program = source;
    try {
      const verdicts = await checkProperties(serveUrl, {
        program,
        files: design.files,
        lemmas: design.lemmas,
        properties: properties.map(({ name, description, statement, proof }) => ({ name, description, statement, proof })),
      });
      const next = { ...design, properties: verdicts };
      setDesign((current) => (current === design ? next : current));
      setRecheckedProgram({ design: next, program });
    } catch (cause) {
      setPropertyError(describeError(cause));
    } finally {
      setCheckingProperties(false);
    }
  }
  async function openProofs() {
    // Opened synchronously from the click, so a popup blocker allows it.
    const tab = window.open("about:blank", "_blank");
    if (tab) tab.opener = null;
    setOpeningProofs(true);
    setPropertyError("");
    try {
      const url = await openProofEditor(serveUrl, properties.map(({ name, source }) => ({ name, source })));
      if (tab) tab.location.replace(url);
      else window.open(url, "_blank", "noopener");
    } catch (cause) {
      tab?.close();
      setPropertyError(describeError(cause));
    } finally {
      setOpeningProofs(false);
    }
  }
  const [messages, setMessages] = useState<ChatMessage[]>([]);
  // Read by the stream and the pager, which outlive a render.
  const messagesRef = useRef(messages);
  useLayoutEffect(() => { messagesRef.current = messages; }, [messages]);
  /** Whether the runtime holds messages older than the first shown. */
  const [older, setOlder] = useState<"more" | "loading" | "done">("done");
  const olderRef = useRef(older);
  /** Bumped when the transcript is replaced, so a page fetched for it is dropped. */
  const pageTokenRef = useRef(0);
  /** Following the newest message, as until the operator scrolls up. */
  const pinnedRef = useRef(true);
  /** A message on screen before older ones were added, and where it was. */
  const anchorRef = useRef<{ element: Element; top: number } | null>(null);
  const [awayFromLatest, setAwayFromLatest] = useState(false);
  /** Stops a "Jump to latest" glide in progress. */
  const stopGlideRef = useRef(() => {});
  useEffect(() => () => stopGlideRef.current(), []);
  /** The newest proposal, which may be older than the messages loaded. */
  const latestDesignRef = useRef<ProposedDesign | null>(null);
  /** Files shared in this chat, including in messages not loaded. */
  const [sharedFiles, setSharedFiles] = useState<ChatFile[]>([]);
  const [events, setEvents] = useState<DiagramEvent[]>([]);
  const disconnectRef = useRef<null | (() => void)>(null);
  /** The last picture of each chat's live or paused run, by chat. */
  const snapshotCacheRef = useRef(new Map<string, { runId: string; snapshot: DiagramSnapshot }>());
  useEffect(() => {
    // Only once the workspace shows this chat, so a switch never files one
    // chat's picture under another.
    if (!snapshot || !run || hydratedUrl !== serveUrl || (isRunFinished(run.status) && run.status !== "paused")) return;
    const cache = snapshotCacheRef.current;
    cache.delete(serveUrl);
    cache.set(serveUrl, { runId: run.run_id, snapshot });
    if (cache.size > 16) cache.delete(cache.keys().next().value!);
  }, [snapshot, run, serveUrl, hydratedUrl]);
  const threadRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => () => disconnectRef.current?.(), []);

  // Poll the daemon so the indicator reflects reality rather than whatever was
  // true when the page loaded.
  useEffect(() => {
    if (isDemo) return;
    let cancelled = false;
    let unreachable = false;
    const probe = async () => {
      const health = await checkServeHealth(serveUrl);
      if (cancelled) return;
      // Back after an outage: dropped streams reopen now, not at their next retry.
      if (health.ok && unreachable) reconnectNow();
      unreachable = !health.ok;
      setDaemon(health.ok ? { state: "live" } : { state: "offline", reason: health.reason });
      if (health.ok) onAccess(health);
    };
    void probe();
    const timer = setInterval(() => void probe(), HEALTH_POLL_MS);
    return () => {
      cancelled = true;
      clearInterval(timer);
    };
  }, [isDemo, serveUrl, onAccess, healthProbe]);

  // Agents stopped on a prompt only the operator can answer. Polled while the
  // runtime is reachable and the page is shown; a runtime without the
  // endpoint (404) is not asked again.
  const [blocked, setBlocked] = useState<BlockedAgent[]>([]);
  useEffect(() => {
    if (isDemo || daemon.state !== "live") return;
    let cancelled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    const poll = async () => {
      let next: BlockedAgent[] | null = [];
      if (document.visibilityState !== "hidden") {
        next = await fetchBlockedAgents(serveUrl).catch(() => []);
      }
      if (cancelled) return;
      if (next === null) return setBlocked([]);
      setBlocked((current) => JSON.stringify(current) === JSON.stringify(next) ? current : next);
      timer = setTimeout(() => void poll(), BLOCKED_POLL_MS);
    };
    void poll();
    return () => {
      cancelled = true;
      clearTimeout(timer);
      // Another chat's runtime, or none reachable: what was said no longer holds.
      setBlocked([]);
    };
  }, [isDemo, serveUrl, daemon.state]);
  const blockedAgents = useMemo(
    () => new Map(blocked.filter((item) => item.agent !== ASSISTANT).map((item) => [item.agent, item.prompt])),
    [blocked],
  );

  // One agent for the lifetime of a mode. Demo mode never reaches the network.
  const agent = useMemo(
    () => designAgent ?? (isDemo ? scriptedDesignAgent() : eaDesignAgent(serveUrl)),
    [designAgent, isDemo, serveUrl],
  );

  // A chat a reply links to opens here, as if picked from the list.
  const openChat = useCallback((id: string) => {
    if (readOnly) return onSelect({ id } as ConversationSummary);
    void selectConversation(historyUrl, id).then(onSelect, () => {});
  }, [historyUrl, onSelect, readOnly]);

  const restoreConversation = useCallback((conversation: ConversationSummary) => {
    setHistoryRevision((current) => current + 1);
    setMainChat(!!conversation.main);
    setConversationTitle(conversation.workflow_name || (conversation.message_count || conversation.main ? conversation.title : "What should the team do?"));
    if (conversationIdRef.current === conversation.id) return;
    conversationIdRef.current = conversation.id;
    proposalSequenceRef.current = 0;
    discardedProposalRef.current = 0;
    setConversationId(conversation.id);
    disconnectRef.current?.();
    disconnectRef.current = null;
    checkTokenRef.current += 1;
    runRef.current = null;
    setMessages([]);
    pageTokenRef.current += 1;
    olderRef.current = "done";
    setOlder("done");
    pinnedRef.current = true;
    stopGlideRef.current();
    setAwayFromLatest(false);
    latestDesignRef.current = null;
    setSharedFiles([]);
    setQueued([]);
    awaitingRef.current = { awaiting: false, sequence: 0 };
    setRun(null);
    setAnswering(false);
    setChecking(false);
    setEvents([]);
    setPending([]);
    setDesign(null);
    setSnapshot(null);
    setSource("");
    setApplyingConfiguration(false);
    setFilename("program.omar");
    setSourceErrors([]);
    setSelection([]);
    setInspected(null);
    setFilesOpen(false);
    setConfirming(false);
    setPhase("idle");
    setError("");
    setTerminalAgent(null);
    setChatAgent(null);
    setPanelAgent(null);
    setSteps([]);
    setStepIndex(0);
    setTimelineOpen(false);
    setTab("source");
    // Keep the operator's split widths when replacing one topology with another.
  }, []);

  /** The composer belongs to the chat it is aimed at, which changes at the
      click, before that chat has loaded: what is typed from then on is kept. */
  function switchingChange(switching: boolean) {
    setSelectingChat(switching);
    if (!switching) return;
    setPrompt("");
    setQuotes([]);
    clearAttachments();
    // Components of the diagram still on screen mean nothing to the next chat.
    setSelection([]);
  }

  /** Pages in the messages before the first shown, once at a time. */
  const loadOlder = useCallback(async () => {
    const first = messagesRef.current[0];
    if (olderRef.current !== "more" || !agent.page || !first) return;
    const token = pageTokenRef.current;
    const id = conversationIdRef.current;
    olderRef.current = "loading";
    setOlder("loading");
    let next: "more" | "done" = "more";
    try {
      const page = await agent.page(first.sequence);
      if (token !== pageTokenRef.current) return;
      if (page.conversation_id === id) {
        // Keep what is on screen where it is as the page goes in above it.
        const thread = threadRef.current;
        const top = thread?.getBoundingClientRect().top ?? 0;
        const element = [...thread?.children ?? []].find((child) => !child.classList.contains("history-older") && child.getBoundingClientRect().bottom > top);
        anchorRef.current = element ? { element, top: element.getBoundingClientRect().top } : null;
        setMessages((current) => {
          const oldest = current[0]?.sequence ?? Infinity;
          return [...page.messages.filter((message) => message.sequence < oldest), ...current];
        });
        next = page.more ? "more" : "done";
      } else {
        // Another chat became active under this stream; its own replay follows.
        next = "done";
      }
    } catch {
      // Tried again on a later scroll, not at once in a loop.
      await new Promise((done) => setTimeout(done, 2000));
      if (token !== pageTokenRef.current) return;
    }
    olderRef.current = next;
    setOlder(next);
  }, [agent]);

  // What the assistant does, as its event log records it: shown between the
  // chat's messages. Empty where it does not run under the protocol runner.
  const assistantEvents = useAgentEvents(serveUrl, ASSISTANT, !isDemo && daemon.state === "live");
  const assistantActions = useMemo(() => assistantEvents.items.filter(inMainChat), [assistantEvents.items]);
  const threadItems = useMemo(() => interleave(messages, assistantActions), [messages, assistantActions]);
  const answerAssistant = useCallback(
    (id: string, decision: "allow" | "deny") => answerApproval(serveUrl, ASSISTANT, id, decision),
    [serveUrl],
  );
  // Older messages loaded: their actions too, while the log has older pages.
  const oldestAgentSeq = messages[0]?.agent_seq;
  const { more: olderActions, loadingOlder: loadingActions, records: assistantRecords, loadOlder: loadOlderActions } = assistantEvents;
  useEffect(() => {
    const first = assistantRecords[0]?.seq;
    if (olderActions && !loadingActions && oldestAgentSeq !== undefined && first !== undefined && oldestAgentSeq < first) void loadOlderActions();
  }, [olderActions, loadingActions, oldestAgentSeq, assistantRecords, loadOlderActions]);

  useLayoutEffect(() => {
    const thread = threadRef.current;
    if (!thread) return;
    const anchor = anchorRef.current;
    anchorRef.current = null;
    if (anchor?.element.isConnected) thread.scrollTop += anchor.element.getBoundingClientRect().top - anchor.top;
    // New messages do not pull an operator reading further up back down.
    else if (pinnedRef.current) thread.scrollTop = thread.scrollHeight;
    // A transcript too short to scroll would never ask for more.
    if (thread.scrollTop < NEAR_TOP) void loadOlder();
  }, [messages, threadItems, phase, older, loadOlder]);

  function followThread() {
    const thread = threadRef.current;
    if (!thread) return;
    const below = thread.scrollHeight - thread.scrollTop - thread.clientHeight;
    pinnedRef.current = below < 80;
    setAwayFromLatest(below > thread.clientHeight);
    if (thread.scrollTop < NEAR_TOP) void loadOlder();
  }

  /** An image has no height until it loads; stay at the newest message when it does. */
  function followImage() {
    const thread = threadRef.current;
    if (thread && pinnedRef.current) thread.scrollTop = thread.scrollHeight;
  }

  // The files panel lists every file shared in the chat, not only those in
  // the messages loaded so far.
  useEffect(() => {
    if (!filesOpen || isDemo || readOnly) return;
    const abort = new AbortController();
    fetchChatFiles(serveUrl, abort.signal).then(setSharedFiles, () => {});
    return () => abort.abort();
  }, [filesOpen, isDemo, readOnly, serveUrl, historyRevision]);

  // Grow with the draft up to the stylesheet's max-height, then scroll; shrink
  // back as it empties. Clearing the inline height first lets the CSS height
  // be the floor.
  useLayoutEffect(() => {
    const box = composerRef.current;
    if (!box) return;
    box.style.height = "";
    if (box.scrollHeight > box.clientHeight) box.style.height = `${box.scrollHeight + box.offsetHeight - box.clientHeight}px`;
  }, [prompt]);

  function clearAttachments() {
    setAttachments((current) => {
      for (const attachment of current) URL.revokeObjectURL(attachment.preview);
      return [];
    });
  }

  function removeAttachment(key: string) {
    setAttachments((current) => current.filter((attachment) => {
      if (attachment.key === key) URL.revokeObjectURL(attachment.preview);
      return attachment.key !== key;
    }));
  }

  const canAttach = !readOnly && !isDemo && !switchingChat && daemon.state === "live";
  // A file dropped anywhere else would make the browser leave Mission Control
  // to show it.
  useEffect(() => {
    const keep = (event: DragEvent) => {
      if (event.dataTransfer?.types.includes("Files")) event.preventDefault();
    };
    window.addEventListener("dragover", keep);
    window.addEventListener("drop", keep);
    return () => {
      window.removeEventListener("dragover", keep);
      window.removeEventListener("drop", keep);
    };
  }, []);

  /** Saves each file on the runtime as soon as it is attached. */
  function attach(files: Iterable<File>) {
    const scope = scopeRef.current;
    for (const file of files) {
      const refusal = attachmentRefusal(file);
      if (refusal) {
        setError(refusal);
        continue;
      }
      const key = crypto.randomUUID();
      setAttachments((current) => [...current, { key, name: file.name || "Pasted file", preview: URL.createObjectURL(file), isImage: /^image\/(png|jpeg|gif|webp)$/.test(file.type), path: null }]);
      // An upload from the previous workflow must not land in this one.
      uploadAttachment(serveUrl, file).then(
        (path) => {
          if (scope === scopeRef.current) setAttachments((current) => current.map((attachment) => attachment.key === key ? { ...attachment, path } : attachment));
        },
        (cause) => {
          if (scope !== scopeRef.current) return;
          setError(describeError(cause));
          removeAttachment(key);
        },
      );
    }
  }

  // How many messages were sent, so a restart knows if one was meanwhile.
  const sendsRef = useRef(0);
  async function submitPrompt(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const request = prompt.trim();
    const uploading = attachments.some((attachment) => !attachment.path);
    if (readOnly || (!request && quotes.length === 0 && attachments.length === 0) || uploading || !composerReady || phase === "spawning") return;
    const selected = selection;
    const quoted = withAttachments(withQuotes(quotes, request), attachments.map((attachment) => attachment.path!));
    const draft = { prompt, quotes, attachments };
    // Sent mid-turn, the message queues behind the reply in progress, which
    // a failed send must not appear to end.
    const wasBusy = assistantBusy;
    // Sending brings the thread back to the newest message.
    pinnedRef.current = true;
    setPrompt("");
    setQuotes([]);
    clearAttachments();
    const scope = scopeRef.current;
    sendsRef.current += 1;
    setError("");
    // The selection belonged to the message just sent. Keeping it would
    // silently attach it to the next one too.
    setSelection([]);
    setAssistantBusy(true);
    if (!run || isRunFinished(run.status)) setPhase("drafting");
    try {
      await agent.send(quoted, selected);
    } catch (cause) {
      if (scope !== scopeRef.current) return;
      setError(describeError(cause));
      if (cause instanceof AssistantUnreachable) setRestartable(describeError(cause));
      // It never reached the runtime: the words go back in the box, unless
      // something new was typed there meanwhile.
      if (isUnreachable(cause)) {
        setPrompt((current) => current || draft.prompt);
        setQuotes((current) => (current.length ? current : draft.quotes));
        setAttachments((current) => (current.length ? current : draft.attachments.map((file) => ({
          ...file,
          preview: file.isImage ? attachmentUrl(historyUrl, file.path!) ?? "" : "",
        }))));
      }
      if (wasBusy) return;
      // Undelivered, so nothing is running for the next message to queue behind.
      awaitingRef.current.awaiting = false;
      setAssistantBusy(false);
      // The proposal may have been run or replaced while this was on its way.
      setPhase((current) => (current === "drafting" ? "idle" : current));
    }
  }

  // One interrupt per wait: a second Esc before the notice lands sends nothing.
  const interruptingRef = useRef(false);
  async function interrupt() {
    if (interruptingRef.current) return;
    interruptingRef.current = true;
    const scope = scopeRef.current;
    try {
      // The runtime stops the turn (through the backend's protocol when the
      // assistant runs under it); its "Interrupted" line, arriving on the
      // stream, ends the wait.
      await agent.stop?.();
    } catch (cause) {
      if (scope === scopeRef.current) setError(describeError(cause));
    } finally {
      interruptingRef.current = false;
    }
  }

  // The chat asked about, so a question never outlives a switch to another;
  // and the error a restart may fix, which offers it only while it shows.
  const [restartAsked, setRestartAsked] = useState<string | null>(null);
  const [restarting, setRestarting] = useState<string | null>(null);
  const [restartable, setRestartable] = useState("");
  const canRestart = !readOnly && !!agent.restart && daemon.state === "live";
  const assistantWorking = assistantBusy || assistantEvents.status?.state === "busy";
  async function restart() {
    const scope = scopeRef.current;
    const chat = conversationId;
    const sends = sendsRef.current;
    setRestartAsked(null);
    setRestarting(chat);
    setError("");
    try {
      // A turn it interrupts ends with a line on the stream, as Esc's does.
      const restarted = await agent.restart?.();
      // A message sent meanwhile has a turn of its own to wait on.
      if (scope !== scopeRef.current || sends !== sendsRef.current) return;
      // A turn already lost with its terminal ends here, with no line to say
      // so; messages that waited behind it may be running now.
      awaitingRef.current.awaiting = !!restarted?.busy;
      setAssistantBusy(!!restarted?.busy);
    } catch (cause) {
      if (scope !== scopeRef.current) return;
      setError(describeError(cause));
      setRestartable(describeError(cause));
    } finally {
      setRestarting((current) => (current === chat ? null : current));
    }
  }
  const canInterrupt = assistantBusy && !readOnly && !!agent.stop;
  const interruptRef = useRef(interrupt);
  interruptRef.current = interrupt;

  // Esc interrupts the waiting turn, as in Claude Code. Not while an IME
  // composes, nor when something else took the key: a popover or menu closing
  // on Esc, or the terminal, where Esc belongs to the agent.
  useEffect(() => {
    if (!canInterrupt) return;
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      if (event.isComposing || event.keyCode === 229) return;
      if (event.ctrlKey || event.metaKey || event.altKey || event.shiftKey) return;
      const target = event.target instanceof Element ? event.target : null;
      if (target?.closest(ESC_OWNERS) || document.querySelector(OPEN_OVERLAYS)) return;
      void interruptRef.current();
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [canInterrupt]);

  /** What the run's web agents are waiting on, as of now. */
  const loadPanel = useCallback(
    async (runId: string, signal?: AbortSignal) => {
      // A view port refuses the panel: what a web agent is owed is not public.
      if (readOnly) return;
      try {
        const next = await fetchPanel(serveUrl, runId, signal);
        if (runRef.current?.run_id === runId && !isRunFinished(runRef.current.status)) setPending(next);
      } catch {
        // A panel that cannot be read is not a run that has failed. The next
        // event asks again.
      }
    },
    [serveUrl, readOnly],
  );

  /** Answer one invocation, as one completion. */
  async function answer(
    invocation: PendingInvocation,
    values: Record<string, unknown>,
  ) {
    if (readOnly) throw new Error(tr("studio.cannotSubmit"));
    if (!run) throw new Error(tr("studio.notWaiting"));
    setAnswering(true);
    const scope = scopeRef.current;
    setError("");
    try {
      await answerPanel(serveUrl, run.run_id, {
        task_id: invocation.task_id,
        agent: invocation.agent,
        values,
      });
      if (scope !== scopeRef.current) return;
      await loadPanel(run.run_id);
    } catch (cause) {
      if (scope !== scopeRef.current) return;
      setError(describeError(cause));
      throw cause;
    } finally {
      if (scope === scopeRef.current) setAnswering(false);
    }
  }

  /** Watch a live run until it reaches a terminal status. */
  const observe = useCallback(
    (record: RunRecord) => {
      const diagramUrl = diagramUrlFor(record, serveUrl);
      setEvents([]);
      disconnectRef.current?.();
      let connected = true;
      // Everything this observer fetches is abandoned with it: a backlog left
      // running after a switch delays the chat the operator switched to.
      const abort = new AbortController();
      const { signal } = abort;

      // Events are applied locally; the snapshot only catches up what they
      // cannot carry, so once a second is plenty.
      const refresh = coalesce(async () => {
        const next = await fetchDiagram(diagramUrl, signal);
        if (connected && !isRunFinished(runRef.current?.status ?? record.status)) setSnapshot(next);
      }, SNAPSHOT_REFRESH_MS);
      refresh.request(true);
      // What the run's web agents already wait on; events keep it current.
      const panel = coalesce(() => loadPanel(record.run_id, signal), SNAPSHOT_REFRESH_MS);
      if (!readOnly) panel.request(true);

      /**
       * The stream is authoritative for *that* the run ended; serve is
       * authoritative for the recorded status, which it writes only once
       * `run_topology` returns. Poll briefly so the two can't disagree.
       */
      const settle = async () => {
        for (let attempt = 0; attempt < 10; attempt += 1) {
          const latest = await fetchRun(serveUrl, record.run_id, signal).catch(() => null);
          if (!connected) return;
          if (latest && isRunFinished(latest.status)) {
            runRef.current = latest;
            setRun(latest);
            // `stopped` is the ending a stop asked for, so it reads as
            // finished; only `failed` is a failure. A still-running record
            // must not undo a terminal event while persistence catches up.
            setPhase(latest.status === "failed" ? "failed" : "finished");
            setPending([]);
            if (latest.status === "failed") setPanelAgent(null);
            if (latest.error) setError(latest.error);
            return;
          }
          await new Promise((resolve) => setTimeout(resolve, 300));
        }
      };

      /** What a run's ending, pause or checkpoint changes beyond the picture. */
      const control = (event: DiagramEvent) => {
        if (event.kind === "run_completed") {
          // Release ownership synchronously: the OMAR agent can propose again before
          // the final run record is persisted or React commits this update.
          runRef.current = { ...record, status: "completed" };
          setRun(runRef.current);
          setPhase("finished");
          // The run's invocation service goes with it, so nothing is owed
          // any more whatever the last fetch saw.
          setPending([]);
          void settle();
        }
        if (event.kind === "run_hard_stopped") {
          // An ending the operator asked for, not a failure.
          runRef.current = { ...record, status: "hard_stopped" };
          setRun(runRef.current);
          setPhase("finished");
          setPending([]);
          void settle();
        }
        if (event.kind === "run_checkpointed" || event.kind === "run_paused") {
          // A new mark for the timeline: refetch the listing it draws.
          setCheckpointEpoch((n) => n + 1);
        }
        if (event.kind === "run_paused") {
          // Checkpointed and parked at a tag boundary: the picture stays,
          // labelled paused, and nothing is owed until `omar resume`.
          setPhase("finished");
          setPending([]);
          void settle();
        }
        if (event.kind === "run_failed") {
          runRef.current = { ...record, status: "failed" };
          setRun(runRef.current);
          setPhase("failed");
          setPending([]);
          setPanelAgent(null);
          const message = (event.payload as { message?: unknown }).message;
          setError(typeof message === "string" ? message : tr("studio.runFailed"));
          void settle();
        }
      };

      // Hundreds of events a second, but one render a frame: buffered and
      // applied together. The timer covers a hidden tab, where frames stop.
      let queue: DiagramEvent[] = [];
      let frame: number | undefined;
      let timer: ReturnType<typeof setTimeout> | undefined;
      const flush = () => {
        if (frame !== undefined) cancelAnimationFrame(frame);
        clearTimeout(timer);
        frame = timer = undefined;
        const batch = queue;
        queue = [];
        if (!connected || batch.length === 0) return;
        setEvents((current) => [...batch.slice(-8).reverse(), ...current].slice(0, 8));
        // A live run walks the same list the projection drew. Matched on the
        // tag rather than counted, so a run that reaches a tag the projection
        // did not expect leaves the strip where it was rather than lying
        // about where the run is.
        const tag = batch.findLast((event) => event.kind === "tag_advanced" && event.tag)?.tag;
        if (tag) {
          setSteps((current) => {
            const at = current.findIndex(
              (step) =>
                step.timestamp === tag.timestamp && step.microstep === tag.microstep,
            );
            if (at >= 0) setStepIndex(at);
            return current;
          });
        }
        // Apply first, then refetch. The diagram server shuts down with the
        // run, so the fetch that follows the closing events often loses and
        // the picture would otherwise keep a reaction painted as running.
        setSnapshot((current) =>
          current ? batch.reduce((next, event) => applyDiagramEvent(next, event), current) : current,
        );
        for (const event of batch) control(event);
      };

      const unsubscribe = subscribeToDiagram(
        diagramUrl,
        (event) => {
          if (!connected) return;
          queue.push(event);
          if (CONTROL_EVENTS.has(event.kind)) flush();
          else if (frame === undefined) {
            frame = requestAnimationFrame(flush);
            timer = setTimeout(flush, 250);
          }
          refresh.request(CONTROL_EVENTS.has(event.kind));
          // A reaction starting is how a client learns a web agent is waiting:
          // the event carries an id, so the detail is fetched rather than
          // pushed. Completion is when to look again -- an answered invocation
          // leaves the queue the same way. A view port is never shown it.
          if (!readOnly && (event.kind === "reaction_started" || event.kind === "reaction_completed")) {
            panel.request();
          }
        },
        // The per-run diagram server dies with the run, so a dropped stream is
        // expected at the end rather than an error. Ask serve what happened.
        () => void settle(),
      );
      disconnectRef.current = () => {
        connected = false;
        abort.abort();
        refresh.cancel();
        panel.cancel();
        if (frame !== undefined) cancelAnimationFrame(frame);
        clearTimeout(timer);
        unsubscribe();
      };
    },
    [serveUrl, loadPanel, readOnly],
  );

  // A chat can be reopened during admission, before its diagram binds.
  useEffect(() => {
    if (switchingChat || !run || run.diagram_address || isRunFinished(run.status)) return;
    const abort = new AbortController();
    const poll = async () => {
      try {
        const latest = await fetchRun(serveUrl, run.run_id, abort.signal);
        if (abort.signal.aborted) return;
        runRef.current = latest;
        setRun(latest);
        if (isRunFinished(latest.status)) {
          setPhase(latest.status === "failed" ? "failed" : "finished");
          if (latest.error) setError(latest.error);
        } else if (latest.diagram_address) {
          observe(latest);
        }
      } catch { /* daemon health reports connectivity */ }
    };
    const timer = setInterval(() => void poll(), 500);
    return () => { abort.abort(); clearInterval(timer); };
  }, [run, serveUrl, observe, switchingChat]);

  // The conversation is owned by the runtime, not this component: the stream
  // replays history on connect, so a reload rejoins rather than starting over.
  useEffect(() => {
    let connected = true;
    let downTimer: ReturnType<typeof setTimeout> | undefined;
    let revision = 0;
    const abort = new AbortController();
    let subscribedId: string | undefined;
    let replaying = false;
    let replayedProposal = false;
    let restoring = false;
    let buffered: ChatMessage[] = [];
    // What this subscription last restored, and the newest message applied:
    // a reconnect to the same chat and run only needs what came after.
    let shownId: string | undefined;
    let shownRun: string | undefined;
    let latest = 0;
    /** The newest proposal, sent apart when it is older than the replay:
        it restores the proposal shown, but is not placed in the thread. */
    const offPage = new WeakSet<ChatMessage>();
    /** The replay does not follow on from the thread shown: more than the
        `CHAT_OPEN` messages it holds arrived while away. It then replaces
        the thread, as on opening. */
    const leavesGap = (replay: ChatMessage[]) => {
      const first = replay.find((message) => !offPage.has(message));
      const shown = messagesRef.current;
      return !!first && shown.length > 0 && first.sequence > shown[shown.length - 1].sequence + 1;
    };
    const startThread = (replay: ChatMessage[]) => {
      const first = replay.find((message) => !offPage.has(message));
      pageTokenRef.current += 1;
      pinnedRef.current = true;
      // Sequences start at 1: a later first message has older ones before it.
      const next = agent.page && first && first.sequence > 1 ? "more" : "done";
      olderRef.current = next;
      setOlder(next);
    };
    const applyMessage = (message: ChatMessage) => {
      latest = Math.max(latest, message.sequence);
      // Replays repeat what was already seen; only a new message moves the wait.
      const awaiting = awaitingRef.current;
      if (message.sequence > awaiting.sequence) {
        awaiting.sequence = message.sequence;
        if (message.role === "operator") {
          if (awaiting.awaiting) setQueued((current) => [...current, message.sequence]);
          awaiting.awaiting = true;
        } else if (message.ends_turn || !message.progress && !message.runtime) {
          // The turn they queued behind has ended; the assistant has them now.
          awaiting.awaiting = false;
          setQueued([]);
        }
      }
      if (message.role === "operator") {
        setAssistantBusy(true);
        setConversationTitle((title) => title === "What should the team do?" ? message.text.replace(/\s+/g, " ").slice(0, 80) : title);
      }
      if (!offPage.has(message)) {
        setMessages((current) =>
          current.some((seen) => seen.sequence === message.sequence)
            ? current
            : [...current, message],
        );
      }
      if (message.role === "assistant" && !message.runtime) setAssistantBusy(message.progress);
      // The runtime ended a turn the assistant cannot finish, e.g. signed out.
      if (message.ends_turn) setAssistantBusy(false);
      if (!message.design) {
        // Only an assistant reply ends the wait — the operator's own message
        // echoes back off the same stream, and commentary while it works is
        // the opposite of finishing. And a reply must not withdraw a pending
        // proposal: assistants routinely comment straight after proposing
        // ("…is in your queue"), which was retracting the gate.
        if (message.ends_turn || message.role === "assistant" && !message.progress && !message.runtime) {
          setPhase((current) => (current === "drafting" ? "idle" : current));
        }
        return;
      }
      proposalSequenceRef.current = message.sequence;
      latestDesignRef.current = message.design;
      if (message.sequence <= discardedProposalRef.current) return;
      if (replaying) replayedProposal = true;
      // A fresh proposal remains in the transcript while this chat's
      // deployed topology continues to own the live diagram and controls.
      // A change to the live run, paused or not: shown as the plan that
      // applies it rather than as a design to deploy.
      if (!replaying && runRef.current && ["running", "paused"].includes(runRef.current.status)) {
        proposeChangeRef.current(message.design);
        return;
      }
      if (!replaying && runRef.current && !isRunFinished(runRef.current.status)) return;
      if (!runRef.current || isRunFinished(runRef.current.status)) {
        // The proposal now owns the view. Disconnecting also invalidates any
        // in-flight refresh/settle responses belonging to the previous run.
        disconnectRef.current?.();
        disconnectRef.current = null;
        runRef.current = null;
        setRun(null);
        setEvents([]);
        setPending([]);
        setPanelAgent(null);
        setSelection([]);
        setTab("source");
        setError("");
      }
      setConfirming(false);
      setDesign(message.design);
      setSource(message.design.program);
      setSourceErrors([]);
      setFilename(`${message.design.preview.team}.omar`);
      // Show the proposed topology, not whatever was on screen before.
      setSnapshot(message.design.preview);
      if (!arrangedRef.current) {
        arrangedRef.current = true;
        const available = workspaceRef.current?.clientWidth ?? 0;
        // Conversation and diagram side by side; the source pane starts
        // collapsed behind its handle rather than crowding the first look.
        if (available) setBuilderWidth(Math.min(DEFAULT_BUILDER, Math.round(available / 2)));
        setInspectorWidth(0);
      }
      setPhase(runRef.current && !isRunFinished(runRef.current.status) ? "observing" : "review");
    };
    const unsubscribe = agent.subscribe(
      (message) => {
        if (!connected) return;
        if (restoring) buffered.push(message);
        else if (!subscribedId || subscribedId === conversationIdRef.current) applyMessage(message);
      },
      (open) => {
        // Daemon health is polled separately; this only says the chat's own
        // stream is reopening, once a drop outlasts a blink.
        clearTimeout(downTimer);
        if (open) setStreamDown(false);
        else downTimer = setTimeout(() => { if (connected) setStreamDown(true); }, STREAM_DOWN_MS);
      },
      (conversation) => {
        revision += 1;
        subscribedId = conversation.id;
        restoring = true;
        buffered = [];
      },
      (conversation) => {
        if (!connected || conversation.id !== subscribedId) return;
        const currentRevision = ++revision;
        const replay = buffered;
        buffered = [];
        if (shownId === conversation.id && shownRun === conversation.run?.run_id) {
          // The stream reconnected to the chat on screen: the tab came back
          // into view, or the connection dropped. The replay repeats what is
          // shown, so apply only what is new; the operator's edits, tab and
          // phase stay as they are.
          const seen = latest;
          restoring = false;
          if (leavesGap(replay)) {
            setMessages([]);
            startThread(replay);
          }
          for (const message of replay) if (message.sequence > seen) applyMessage(message);
          restoreConversation(conversation);
          setAssistantBusy(conversation.busy);
          awaitingRef.current.awaiting = conversation.busy;
          if (!conversation.busy) setQueued([]);
          return;
        }
        const restore = async () => {
          const restoringChat = conversationIdRef.current !== conversation.id;
          const activeRun = conversation.run && !isRunFinished(conversation.run.status);
          // Parked, not over: a paused run keeps its controls and its timeline.
          const parkedRun = conversation.run?.status === "paused";
          // Keep the current chat on screen while its replacement is replayed
          // and its live snapshot is fetched. Commit them in one React batch.
          // A paused run's diagram server is gone; serve kept its last picture.
          const runId = conversation.run?.run_id;
          const liveRun = activeRun && conversation.run?.diagram_address ? conversation.run : null;
          const fetchSnapshot = () => (liveRun
            ? fetchDiagram(diagramUrlFor(liveRun, serveUrl), abort.signal)
            : parkedRun && runId
              ? fetchRunSnapshot(serveUrl, runId, abort.signal)
              : Promise.resolve(null)).catch(() => null);
          // Switching back draws the picture this run last showed at once,
          // rather than waiting on serve; fresh data replaces it below.
          const cachedEntry = snapshotCacheRef.current.get(serveUrl);
          const cached = (liveRun || parkedRun) && cachedEntry && cachedEntry.runId === runId ? cachedEntry.snapshot : null;
          const [saved, liveSnapshot] = await Promise.all([
            restoringChat
              ? draftStore.load().then(
                (workflow) => ({ workflow, error: "" }),
                (cause: unknown) => ({ workflow: null, error: cause instanceof Error ? cause.message : String(cause) }),
              )
              : { workflow: null, error: "" },
            cached ?? fetchSnapshot(),
          ]);
          const savedWorkflow = saved.workflow;
          const saveLoadError = saved.error;
          if (!connected || currentRevision !== revision || conversation.id !== subscribedId) return;
          restoreConversation(conversation);
          if (savedWorkflow) discardedProposalRef.current = savedWorkflow.discarded_proposal ?? 0;
          runRef.current = conversation.run ?? null;
          setRun(conversation.run ?? null);
          replaying = true;
          replayedProposal = false;
          if (!restoringChat && leavesGap(replay)) setMessages([]);
          if (restoringChat || leavesGap(replay)) startThread(replay);
          for (const message of replay) applyMessage(message);
          replaying = false;
          if (savedWorkflow?.draft && savedWorkflow.draft.proposal_sequence >= proposalSequenceRef.current) {
            const draft = savedWorkflow.draft;
            setDesign(draft.design); setSource(draft.design.program); setFilename(draft.filename);
            if (!activeRun && !parkedRun) { setSnapshot(draft.design.preview); replayedProposal = true; }
          }
          if (saveLoadError) setError(saveLoadError);
          if (liveSnapshot) setSnapshot(liveSnapshot);
          setHydratedUrl(serveUrl);
          if (serveUrl === historyUrl) onSelect(conversation);
          if (conversation.run) {
            const record = conversation.run;
            runRef.current = record;
            setRun(record);
            setConfirming(false);
            setPhase(isRunFinished(record.status) ? (record.status === "failed" ? "failed" : "finished") : "observing");
            setTab("events");
            if (!isRunFinished(record.status) && record.diagram_address) {
              observe(record);
            }
          }
          // A live run's observer refetches its snapshot itself; a parked one has none.
          if (cached && parkedRun) {
            void fetchSnapshot().then((next) => {
              if (next && connected && currentRevision === revision && runRef.current?.run_id === runId && runRef.current?.status === "paused") setSnapshot(next);
            });
          }
          setAssistantBusy(conversation.busy);
          // Serve knows whether a turn runs; a replayed message whose delivery
          // failed got no reply, yet is not one to queue behind.
          awaitingRef.current.awaiting = conversation.busy;
          if (!conversation.busy) setQueued([]);
          // A finished run must not override the proposal restored from the
          // transcript. Only a live topology owns the diagram and its controls.
          if (replayedProposal && !activeRun && !parkedRun) {
            runRef.current = null;
            // Keep a failed record visible beside the restored proposal.
            // The proposal owns the source; the record explains the last run.
            setRun(conversation.run?.status === "failed" ? conversation.run : null);
            if (conversation.run?.status === "failed") setError(conversation.run.error ?? tr("studio.runFailed"));
            setTab("source");
            setPhase("review");
          } else if (conversation.busy && !activeRun && !parkedRun) {
            setPhase("drafting");
          }
          // Replies received during the snapshot fetch are newer than the
          // replay's state marker; apply them last so busy/proposals stay fresh.
          const liveMessages = buffered;
          buffered = [];
          restoring = false;
          for (const message of liveMessages) applyMessage(message);
          shownId = conversation.id;
          shownRun = conversation.run?.run_id;
        };
        void restore();
      },
      (message) => {
        if (!connected) return;
        offPage.add(message);
        if (restoring) buffered.push(message);
      },
      // Resumes after the chat on screen, so no more than the tail is missed.
      () => (shownId === undefined ? undefined : latest || undefined),
    );
    return () => {
      connected = false;
      clearTimeout(downTimer);
      setStreamDown(false);
      abort.abort();
      unsubscribe();
      disconnectRef.current?.();
      disconnectRef.current = null;
    };
  }, [agent, restoreConversation, observe, serveUrl, historyUrl, onSelect, draftStore]);

  async function confirmDesign(options: DeployOptions) {
    if (!design || !canConfirm) return;
    setConfirming(false);
    setPhase("spawning");
    const scope = scopeRef.current;
    setError("");
    try {
      if (!isDemo) await draftStore.flush();
      // The source, not the design: the operator may have edited it, and what
      // they are looking at is what they are deploying.
      const record = await startRun(serveUrl, {
        program: source,
        files: design.files,
        inputs: design.inputs,
        retry_seconds: options.retrySeconds,
        conversation_id: conversationIdRef.current ?? undefined,
        keep_workspaces: options.keepWorkspaces,
        checkpoint_period: options.checkpointPeriod,
        // Said either way: unticked overrides a runtime that defaults on.
        sandbox: options.sandbox,
        no_sandbox: !options.sandbox,
      });
      if (scope !== scopeRef.current) return;
      setSnapshot((current) => (current ? { ...current, team: record.team } : current));
      setRun(record);
      setPhase("observing");
      setHistoryRevision(current => current + 1);
      setTab("events");

      observe(record);
    } catch (cause) {
      if (scope !== scopeRef.current) return;
      setError(describeError(cause));
      setPhase("review");
    }
  }

  /**
   * Ask the run to stop, and keep saying so until it has.
   *
   * A graceful stop lands at the next tag boundary rather than immediately, so
   * the button has to hold a *stopping* state — one that just went quiet would
   * read as hung for however long the current invocation takes.
   *
   * That state belongs to the run, not to this component. The daemon records it
   * and answers with the record, so the button reads the same field it already
   * watches for every other status — one source, which cannot disagree with
   * itself the way a remembered click and a polled record can.
   */
  async function requestStop() {
    if (!run || isStopping) return;
    const scope = scopeRef.current;
    setError("");
    try {
      const record = await stopRun(serveUrl, run.run_id);
      if (scope === scopeRef.current) setRun(record);
    } catch (cause) {
      if (scope !== scopeRef.current) return;
      setError(describeError(cause));
    }
  }

  /**
   * End the run now, for one a graceful stop cannot reach: an agent stuck
   * mid-tag never closes the tag. Destructive — the tag in flight is
   * abandoned and its writes dropped — so it asks first.
   */
  async function requestHardStop() {
    if (!run) return;
    if (
      !window.confirm(
        tr("studio.hardStopConfirm"),
      )
    ) {
      return;
    }
    const scope = scopeRef.current;
    setError("");
    try {
      const record = await hardStopRun(serveUrl, run.run_id);
      if (scope === scopeRef.current) setRun(record);
    } catch (cause) {
      if (scope !== scopeRef.current) return;
      setError(describeError(cause));
    }
  }

  function stageDraft(nextSource = source, nextFilename = filename, nextDesign = design) {
    if (readOnly || isDemo || !nextDesign) return;
    draftStore.stage({ design: { ...nextDesign, program: nextSource }, filename: nextFilename, proposal_sequence: proposalSequenceRef.current });
  }
  async function restoreSavedDraft() {
    try {
      const saved = await draftStore.useSaved();
      const next = saved.draft?.design ?? latestDesignRef.current;
      if (next) { setDesign(next); setSource(next.program); setFilename(saved.draft?.filename ?? `${next.preview.team}.omar`); }
    } catch (cause) { setError(cause instanceof Error ? cause.message : String(cause)); }
  }

  async function applyStepConfiguration(nextSource: string) {
    if (applyingConfiguration) throw new Error(tr("studio.configBusy"));
    const scope = scopeRef.current;
    const original = source;
    if (daemon.state !== "live" || (run && !isRunFinished(run.status))) throw new Error(tr("studio.configWait"));
    setApplyingConfiguration(true);
    try {
      const checked = await checkProgram(serveUrl, nextSource, filename, { files: design?.files });
      if (scope !== scopeRef.current || sourceRef.current !== original) throw new Error(tr("studio.configChanged"));
      if (runRef.current && !isRunFinished(runRef.current.status)) throw new Error(tr("studio.configStarted"));
      if (!checked.ok) throw new Error((checked.errors ?? [tr("studio.configNoCompile")]).join("\n"));
      setSource(nextSource);
      setSourceErrors([]);
      if (checked.preview && !runRef.current) setSnapshot(checked.preview);
      stageDraft(nextSource, filename, design && checked.preview ? { ...design, preview: checked.preview } : design);
      if (!isDemo) await draftStore.flush();
    } finally {
      if (scope === scopeRef.current) setApplyingConfiguration(false);
    }
  }

  /** Ask the run to checkpoint and park at its next tag boundary. */
  async function requestPause() {
    if (!run || isStopping || isPausing) return;
    const scope = scopeRef.current;
    setError("");
    try {
      const record = await pauseRun(serveUrl, run.run_id);
      if (scope === scopeRef.current) setRun(record);
    } catch (cause) {
      if (scope !== scopeRef.current) return;
      setError(describeError(cause));
    }
  }

  /**
   * Show what changing the run to `program` would do: the operator's edited
   * source, or a program the assistant proposed for the live run.
   */
  async function previewMutation(program = source, files = design?.files, fromAssistant = false) {
    const current = runRef.current;
    // Even the preview is a POST, which a view port refuses.
    if (readOnly || !current || mutating) return;
    const scope = scopeRef.current;
    setError("");
    try {
      const { changes } = await mutateRun(serveUrl, current.run_id, {
        program,
        filename,
        files,
        dry_run: true,
      });
      if (scope !== scopeRef.current) return;
      if (changes.length === 0) {
        if (fromAssistant) restoreDeclined();
        setError(fromAssistant
          ? tr("studio.proposalMatches")
          : tr("studio.sourceMatches"));
        return;
      }
      setMutationPlan({ fromAssistant });
      // The plan is shown above the source it came from.
      setTab("source");
      setInspectorWidth((width) => width || DEFAULT_INSPECTOR);
    } catch (cause) {
      if (scope !== scopeRef.current) return;
      if (fromAssistant) restoreDeclined();
      const message = cause instanceof Error ? cause.message : String(cause);
      setError(fromAssistant ? tr("studio.proposalRefused", { message }) : message);
    }
  }

  /** Put back what the source pane held before the assistant's change. */
  function restoreDeclined() {
    const declined = declinedRef.current;
    declinedRef.current = null;
    if (!declined) return;
    setSource(declined.source);
    setDesign(declined.design);
  }

  function cancelMutation() {
    if (mutationPlan?.fromAssistant) restoreDeclined();
    declinedRef.current = null;
    setMutationPlan(null);
  }

  useEffect(() => {
    proposeChangeRef.current = (proposed) => {
      if (mutating) return;
      // The first change still pending keeps what the run really executes.
      if (!declinedRef.current) declinedRef.current = { source, design };
      setDesign(proposed);
      setSource(proposed.program);
      setSourceErrors([]);
      void previewMutation(proposed.program, proposed.files, true);
    };
  });

  /**
   * Change the run to the edited source. A running run pauses at its next tag
   * boundary, takes the change and resumes on its own, under a new diagram
   * address; this follows it until it is back, then watches it again.
   */
  async function applyMutation() {
    if (!run || mutating) return;
    const scope = scopeRef.current;
    setMutating(true);
    setError("");
    try {
      let { record } = await mutateRun(serveUrl, run.run_id, {
        program: source,
        filename,
        files: design?.files,
      });
      if (scope !== scopeRef.current) return;
      setMutationPlan(null);
      declinedRef.current = null;
      if (!record) return;
      runRef.current = record;
      setRun(record);
      const wasPaused = record.status === "paused";
      // As long as a pause may take: the tag in progress closes first.
      const deadline = Date.now() + 420_000;
      while (
        Date.now() < deadline &&
        (record.mutation?.status === "pending" ||
          record.status === "pausing" ||
          record.status === "starting" ||
          (!wasPaused && record.status === "paused"))
      ) {
        await new Promise((resolve) => setTimeout(resolve, 500));
        record = await fetchRun(serveUrl, record.run_id);
        if (scope !== scopeRef.current) return;
      }
      runRef.current = record;
      setRun(record);
      setCheckpointEpoch((n) => n + 1);
      if (record.mutation?.status === "failed") {
        setError(tr("studio.changeNotApplied", { reason: record.mutation.error ?? tr("studio.unknownError") }));
      }
      if (record.status === "running" && record.diagram_address) {
        setPhase("observing");
        observe(record);
      }
    } catch (cause) {
      if (scope !== scopeRef.current) return;
      setError(describeError(cause));
    } finally {
      if (scope === scopeRef.current) setMutating(false);
    }
  }

  /** Move the resume point of a paused run back to the checkpoint picked on the timeline. */
  async function requestRollback(checkpoint: string) {
    if (!run || run.status !== "paused" || checkpoint === resumePoint) return;
    const scope = scopeRef.current;
    setError("");
    try {
      const point = await rollbackRun(serveUrl, run.run_id, checkpoint);
      if (scope !== scopeRef.current) return;
      setResumePoint(point);
      setCheckpointEpoch((n) => n + 1);
    } catch (cause) {
      if (scope !== scopeRef.current) return;
      setError(describeError(cause));
    }
  }

  /** Continue a paused run: the daemon restores its files and agents, then the panel watches it again. */
  async function requestResume() {
    if (!run || run.status !== "paused") return;
    const scope = scopeRef.current;
    setError("");
    try {
      const record = await resumeRun(serveUrl, run.run_id);
      if (scope !== scopeRef.current) return;
      runRef.current = record;
      setRun(record);
      setPhase("observing");
      observe(record);
    } catch (cause) {
      if (scope !== scopeRef.current) return;
      setError(describeError(cause));
    }
  }

  /** Click a component to include it in the next message, click it again to drop it. */
  function toggleComponent(component: string) {
    setSelection((current) =>
      current.includes(component)
        ? current.filter((name) => name !== component)
        : [...current, component],
    );
  }

  function discardDesign() {
    disconnectRef.current?.();
    disconnectRef.current = null;
    setTab("source");
    setConfirming(false);
    setDesign(null);
    setRun(null);
    runRef.current = null;
    // The diagram those names pointed at is going away with the design.
    setSelection([]);
    setInspected(null);
    // Discarding puts the studio back where it was before the proposal —
    // leaving the topology on screen implies a design is still in play.
    setSnapshot(isDemo ? reviewWorkflow : null);
    setSource(isDemo ? reviewProgram : "");
    setFilename(isDemo ? `${reviewWorkflow.team}.omar` : "program.omar");
    setSourceErrors([]);
    arrangedRef.current = isDemo;
    setPhase("idle");
    setError("");
    // Tell serve too, or a reload replays the proposal from the transcript.
    const sequence = proposalSequenceRef.current;
    if (isDemo || readOnly || !sequence) return;
    discardedProposalRef.current = sequence;
    draftStore.discard(sequence).catch((cause: unknown) => setError(describeError(cause)));
  }

  // A tag is a time and a microstep, so the time reads as one: `30s:0`, not
  // thirty thousand million and a colon.
  const tag = snapshot?.current_tag
    ? `${formatDuration(snapshot.current_tag.timestamp)}:${snapshot.current_tag.microstep}`
    : "—";
  // How far behind its own schedule the run is. A sequence number counted
  // messages, which told an operator nothing they wanted to know.
  const lag = typeof snapshot?.lag === "number" ? formatDuration(snapshot.lag) : "—";
  // Backends, secrets and usage: not on the public view port.
  const showsPages = !readOnly || credentialed;
  /** The agent whose window is open, its chat or its terminal. */
  const shownAgent = chatAgent ?? terminalAgent;
  // Fetched again for another chat, a new message, a run's status change and an agent's window.
  const usageReport = useUsage(serveUrl, ["conversation", "agent", "run"], daemon.state === "live" && showsPages && !isDemo, `${conversationId}|${messages.length}|${run?.run_id}|${run?.status}|${shownAgent}`);
  const shownChatUsage = chatUsage(usageReport, conversationId);
  const shownAgentUsage = agentUsage(usageReport, conversationId, shownAgent);
  const agentTotal = shownAgentUsage && usageReport ? { line: usageLine(shownAgentUsage, t) ?? "", detail: usageDetail(shownAgentUsage, usageReport.prices.as_of, t) } : undefined;
  const shownRunUsage = runUsage(usageReport, run?.run_id);
  const canRun = daemon.state === "live";
  // With no backend signed in there is nothing for the assistant to run on,
  // so the Backends page comes first. Asked once per runtime.
  useEffect(() => {
    if (!canRun || readOnly || isDemo) return;
    let cancelled = false;
    fetchBackendStatus(serveUrl)
      .then((list) => {
        if (!cancelled && list && !list.some((status) => status.status === "connected")) setBackendsOpen(true);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [canRun, readOnly, isDemo, serveUrl]);
  const retrying = run !== null && isRunFinished(run.status);
  // A follow-up message moves the phase to drafting, then idle, but the
  // proposal on screen is still the operator's to run or discard. A paused run
  // keeps its own controls instead.
  const canConfirm = !readOnly && design !== null &&
    (["review", "finished", "failed"].includes(phase) || (["drafting", "idle"].includes(phase) && run?.status !== "paused"));
  const failedRun = run?.status === "failed";
  const failureDetails = failedRun ? (run.error || error || t("studio.runFailed")) : "";
  const failure = failedRun ? describeRunFailure(failureDetails, snapshot?.agents ?? [], t) : null;
  const waiting = phase === "observing" ? pending : [];
  // The compiler answers on every pause in typing. Debounced because a check
  // compiles a real program on disk, and aborted on the next keystroke so a
  // stale answer cannot land after a newer one.
  useEffect(() => {
    const abort = new AbortController();
    const token = ++checkTokenRef.current;
    if (switchingChat) return;
    const current = () => checkTokenRef.current === token;
    const timer = setTimeout(() => {
      // Nothing to check against, or nothing to check: clear rather than leave
      // an error standing for text that is gone.
      if (!canRun || readOnly || source.trim() === "") {
        setSourceErrors([]);
        return;
      }
      setChecking(true);
      // Checking and projecting are the same question asked twice — is this a
      // program, and what would it do — so they are asked together.
      // The timeline is asked for because the editor draws it. Both answers
      // come off one compile, so they cannot disagree about which text they
      // are describing.
      checkProgram(
        serveUrl,
        source,
        filename,
        {
          timeline: true,
          files: design?.files,
          present: presentKey ? presentKey.split("\u0000") : [],
        },
        abort.signal,
      )
        .then((result) => {
          if (!current()) return;
          setSourceErrors(result.ok ? [] : (result.errors ?? []));
          // The drawing follows the text. Only while the program compiles: a
          // half-typed one has no topology to draw, and blanking the diagram on
          // every transient error would make it flicker for the whole of an
          // edit. And only until a run exists, after which the diagram belongs
          // to what is running rather than to what has since been typed.
          if (result.ok && result.preview && (runRef.current === null || (phase === "review" && isRunFinished(runRef.current.status)))) {
            setSnapshot(result.preview);
          }
          setSteps(result.steps ?? []);
          setTruncated(result.truncated ?? false);
          // A recomputed projection replaces the tail, so a hand-held position
          // past its end would be pointing at nothing.
          setStepIndex((current) => Math.min(current, Math.max(0, (result.steps?.length ?? 1) - 1)));
        })
        .catch((cause) => {
          if (!current() || abort.signal.aborted) return;
          setSourceErrors([cause instanceof Error ? cause.message : String(cause)]);
        })
        .finally(() => {
          if (current()) setChecking(false);
        });
    }, 400);
    return () => {
      clearTimeout(timer);
      abort.abort();
    };
  }, [source, filename, serveUrl, canRun, readOnly, presentKey, switchingChat, phase, design?.files]);

  const isDeployed = run !== null;
  // The daemon's own word for it. Every terminal status replaces it, so the
  // state cannot outlive the run it was asked of.
  const isStopping = run?.status === "stopping";
  const isPausing = run?.status === "pausing";
  const isPaused = run?.status === "paused";

  // The run's checkpoints, for the timeline. Keyed on the run's id rather
  // than the record object, which every poll replaces; refetched when the
  // run reports a new checkpoint, pauses, or rolls back.
  const runId = run?.run_id;
  const selectedCheckpoint =
    checkpointPick && checkpointPick.run === runId ? checkpointPick.id : null;
  useEffect(() => {
    if (!runId) return;
    const scope = scopeRef.current;
    void fetchCheckpoints(serveUrl, runId)
      .then((listing) => {
        if (scope !== scopeRef.current) return;
        setCheckpoints(listing.checkpoints);
        setResumePoint(listing.resume_point);
      })
      .catch(() => {});
  }, [runId, serveUrl, checkpointEpoch]);

  // What the run executes, refetched when a mutation or a rollback changes it.
  const runLive = run ? ["running", "pausing", "paused"].includes(run.status) : false;
  useEffect(() => {
    if (!runId || !runLive) return;
    const scope = scopeRef.current;
    void fetchRunProgram(serveUrl, runId)
      .then(({ program }) => {
        if (scope === scopeRef.current) setRunningProgram({ run: runId, program });
      })
      .catch(() => {});
  }, [runId, runLive, serveUrl, checkpointEpoch]);
  const diffBase = runLive && runningProgram && runningProgram.run === runId ? runningProgram.program : null;

  // A run observed without a draft behind it (admitted over the API, or the
  // page reloaded) still gets its timeline: the daemon projects it from the
  // program it staged, so checkpoints have tags to sit on.
  const stepsMissing = steps.length === 0;
  useEffect(() => {
    if (!runId || !stepsMissing) return;
    const scope = scopeRef.current;
    void fetchRunTimeline(serveUrl, runId)
      .then((projection) => {
        if (scope !== scopeRef.current || projection.steps.length === 0) return;
        setSteps(projection.steps);
        setTruncated(projection.truncated);
      })
      .catch(() => {});
  }, [runId, serveUrl, stepsMissing]);

  // The preview of the checkpoint picked on the timeline. Shown only while
  // it matches the pick, so a stale detail never describes another one.
  useEffect(() => {
    if (!runId || !selectedCheckpoint) return;
    const scope = scopeRef.current;
    void fetchCheckpoint(serveUrl, runId, selectedCheckpoint)
      .then((detail) => {
        if (scope === scopeRef.current) setCheckpointDetail(detail);
      })
      .catch(() => {});
  }, [runId, serveUrl, selectedCheckpoint, checkpointEpoch]);
  const shownDetail =
    selectedCheckpoint && checkpointDetail?.id === selectedCheckpoint ? checkpointDetail : null;

  // Pause, Stop and Resume act on the run's timeline — a pause lands at a tag
  // boundary, a resume continues from a checkpointed tag — so they live with
  // the strip rather than in the heading, and stay reachable when it is folded.
  // Each of these asks the runtime to act, so none can while it is offline.
  const offline = daemon.state === "offline";
  const runControls =
    !readOnly && ((phase === "observing" && run) || (isPaused && run)) ? (
      <span className="run-controls" role="group" aria-label={t("run.controls")}>
        {isPaused && run ? (
          <button
            className="primary-button"
            onClick={() => void requestResume()}
            type="button"
            disabled={offline}
            title={offline ? t("run.offline") : t("run.resumeHint")}
          >
            {t("run.resume")}
          </button>
        ) : null}
        {phase === "observing" && run ? (
          <button
            className="secondary-button"
            onClick={() => void requestPause()}
            type="button"
            disabled={offline || isStopping || isPausing}
            title={
              offline
                ? t("run.offline")
                : isPausing
                ? t("run.tagFirst")
                : t("run.pauseHint")
            }
          >
            {isPausing ? t("run.pausing") : t("run.pause")}
          </button>
        ) : null}
        {((phase === "observing" && run?.status === "running") || isPaused) && run ? (
          <button
            className="secondary-button"
            onClick={() => void previewMutation()}
            type="button"
            disabled={offline || mutating || sourceErrors.length > 0 || run.mutation?.status === "pending"}
            title={offline ? t("run.offline") : t("run.applyHint")}
          >
            {mutating || run.mutation?.status === "pending" ? t("run.applying") : t("run.applyEdits")}
          </button>
        ) : null}
        {(phase === "observing" || isPaused) && run ? (
          <button
            className="secondary-button"
            onClick={() => void requestStop()}
            type="button"
            disabled={offline || isStopping}
            title={
              offline
                ? t("run.offline")
                : isStopping
                ? t("run.tagFirst")
                : isPaused
                  ? t("run.stopPausedHint")
                  : isPausing
                    ? t("run.stopPausingHint")
                    : t("run.stopHint")
            }
          >
            {isStopping ? t("run.stopping") : t("run.stop")}
          </button>
        ) : null}
        {phase === "observing" && run ? (
          <button
            className="secondary-button"
            onClick={() => void requestHardStop()}
            type="button"
            disabled={offline}
            title={
              offline
                ? t("run.offline")
                : t("run.hardStopHint")
            }
          >
            {t("run.hardStop")}
          </button>
        ) : null}
      </span>
    ) : null;

  // Widths are clamped against the workspace so the diagram always keeps a
  // usable column, whichever divider is being dragged. Below a panel's minimum
  // the drag collapses it rather than leaving a sliver.
  const workspaceWidth = () => workspaceRef.current?.clientWidth ?? 0;
  const resolve = (raw: number, min: number, ceiling: number) =>
    raw < min * COLLAPSE_AT ? 0 : clamp(raw, min, Math.max(min, ceiling));

  const setBuilder = (width: number) => {
    const available = workspaceWidth();
    setBuilderWidth(
      resolve(
        width,
        MIN_BUILDER,
        available ? available - MIN_DIAGRAM - inspectorWidth : width,
      ),
    );
  };
  const setInspector = (width: number) => {
    const available = workspaceWidth();
    setInspectorWidth(
      resolve(
        width,
        MIN_INSPECTOR,
        available ? available - MIN_DIAGRAM - builderWidth : width,
      ),
    );
  };

  // Without a topology there is nothing to divide, so the conversation has the
  // window to itself.
  const showWorkflow = Boolean(snapshot || workspaceView);
  const conversationTrack = `min(${builderWidth}px, max(40%, calc(100% - ${MIN_DIAGRAM + (snapshot ? inspectorWidth : 0) + 24}px)))`;
  const columns = showWorkflow
    ? `${conversationTrack} auto minmax(0, 1fr)${snapshot ? ` auto ${inspectorWidth}px` : ""}`
    : "minmax(0, 1fr)";

  // The chat tab exists only on a phone; on a tablet the chat is always shown.
  const shownPane = !showWorkflow ? "chat" : pane === "source" && !snapshot ? "workflow" : pane === "chat" && !phone ? "workflow" : pane;
  const paned = compact && showWorkflow;

  function editSource() {
    setFilesOpen(false);
    setInspected(null);
    setTab("source");
    setInspector(DEFAULT_INSPECTOR);
    setPane("source");
  }

  // With Show terminal on, the assistant's terminal. Its actions are in the chat.
  const assistantTerminal = showTerminal ? (
    <button
      type="button"
      className="terminal-button"
      onClick={() => setTerminalAgent(ASSISTANT)}
      disabled={daemon.state !== "live" || switchingChat || !conversationId}
      aria-haspopup="dialog"
      aria-label={t("studio.inspectTerminal")}
      title={t("studio.inspectTerminal")}
    >
      <WorkflowIcon name="terminal" size={18} />
    </button>
  ) : null;

  // The workers the chat's OMAR agent spawned, each attached like the assistant.
  const agentsPanel = (
    <AgentsPanel
      key={serveUrl}
      serveUrl={serveUrl}
      live={daemon.state === "live"}
      disabled={switchingChat || !conversationId}
      onAttach={openAgent}
    />
  );

  function askAboutStep(request: string) {
    setPrompt(request);
    if (builderWidth === 0) setBuilder(DEFAULT_BUILDER);
    requestAnimationFrame(() => composerRef.current?.focus());
  }

  // The untitled sentinel is kept in English, and shown in this browser's language.
  const shownTitle = conversationTitle === "What should the team do?" ? t("studio.defaultTitle") : conversationTitle;

  const traceExplorer = <TraceExplorer key={serveUrl} base={serveUrl} team={snapshot?.team ?? run?.team} current={run} panel={{pending: readOnly ? [] : pending, onOpen: setPanelAgent}} onFocus={splitMode ? setTraceReaction : undefined}/>;

  return (
    <main className="studio-shell">
      <div className="visually-hidden" aria-live="polite">
        <span className={`daemon ${daemon.state}`} aria-label={t("studio.runtimeMode")}>
          {isDemo ? t("studio.demoTopology") : historyUrl}{daemon.state === "offline" ? t("studio.unreachable") : ""}
        </span>
        <span className="connection" data-phase={phase}>{phase}</span>
      </div>

      <div className="studio-content">
        {isDemo ? <aside className="chat-history demo-history" aria-label={t("studio.workflowNav")}><header><div className="brand-lockup"><OmarLogo /><strong>OMAR</strong></div></header><div className="sidebar-heading"><h2>{t("history.title")}</h2></div><div className="history-actions"><button className="new-workflow" type="button" onClick={() => composerRef.current?.focus()}><span className="new-icon"><WorkflowIcon name="plus" size={15} /></span>{t("history.new")}</button><nav className="main-chat" aria-label={t("history.main")}><button className="main-chat-select" type="button" onClick={() => composerRef.current?.focus()}><span className="main-chat-text"><strong>{t("history.main")}</strong><small>{t("history.mainDescription")}</small></span></button></nav><label className="workflow-search"><WorkflowIcon name="search" size={15} /><input aria-label={t("history.search")} placeholder={t("history.searchPlaceholder")} value={demoQuery} onChange={(event) => setDemoQuery(event.target.value)} /></label></div><div className="history-label">{t("studio.demoHeading")}</div><ul>{t("studio.demoName").toLowerCase().includes(demoQuery.toLowerCase()) ? <li><button type="button" aria-current="true" onClick={() => composerRef.current?.focus()}><span className="workflow-name">{t("studio.demoName")} <WorkflowIcon name="chevron" size={14} /></span><span className="workflow-description">{t("studio.demoDescription")}</span><span className="workflow-meta"><small className="workflow-status status-draft"><i />{t("studio.demo")}</small></span></button></li> : null}</ul></aside> : null}
        {!isDemo && (!historyDrawer || drawerOpen) ? (
          <ChatHistory
            serveUrl={historyUrl}
            activeId={selectedId ?? conversationId}
            onSwitchingChange={switchingChange}
            readOnly={readOnly}
            offline={daemon.state === "offline"}
            mobile={historyDrawer}
            revision={`${historyRevision}:${messages[messages.length - 1]?.sequence ?? 0}`}
            collapsed={!historyDrawer && !historyOpen}
            onClose={closeHistory}
            onSelect={(conversation) => {
              onSelect(conversation);
              if (historyDrawer) setDrawerOpen(false);
            }}
          />
        ) : null}
        {!isDemo && !historyDrawer ? (
          <Resizer
            label={t("studio.workflowList")}
            collapsed={!historyOpen}
            toward="right"
            fixed
            handleRef={historyRailButtonRef}
            onExpand={openHistory}
            onCollapse={closeHistory}
            onDragStart={() => {}}
            onDelta={() => {}}
            onStep={() => {}}
          />
        ) : null}
      <section
        ref={workspaceRef}
        className="workspace"
        inert={!composerReady}
        aria-busy={switchingChat}
        data-pane={paned ? shownPane : undefined}
        style={paned ? undefined : { gridTemplateColumns: columns }}
      >
        <aside
          className={[
            "builder-panel",
            showWorkflow && builderWidth === 0 && !paned ? "collapsed" : "",
            // Alone in the window, so the thread is read as a column rather
            // than stretched across it.
            showWorkflow ? "" : "solo",
            !snapshot && messages.length === 0 ? "opening" : "",
          ]
            .filter(Boolean)
            .join(" ")}
          // Files dragged in from the desktop attach wherever they land in
          // the conversation, thread or composer. Only `types` is readable
          // until the drop.
          onDragEnter={(event) => {
            if (canAttach && event.dataTransfer.types.includes("Files")) setDropping(true);
          }}
          onDragOver={(event) => {
            if (!canAttach || !event.dataTransfer.types.includes("Files")) return;
            event.preventDefault();
            event.dataTransfer.dropEffect = "copy";
          }}
          onDragLeave={(event) => {
            if (!event.currentTarget.contains(event.relatedTarget as Node | null)) setDropping(false);
          }}
          onDrop={(event) => {
            setDropping(false);
            if (!canAttach || event.dataTransfer.files.length === 0) return;
            event.preventDefault();
            attach(event.dataTransfer.files);
          }}
        >
          <h1 className="visually-hidden">{workflowNames[conversationId]?.name ?? shownTitle}</h1>
          <header className="conversation-header" inert={switchingChat}>
            {!isDemo && historyDrawer ? <button type="button" ref={historyButtonRef} className="history-button" onClick={() => setDrawerOpen((open) => !open)} aria-expanded={historyVisible} aria-controls="chat-history" aria-haspopup="dialog" aria-label={t("studio.openHistory")}><WorkflowIcon name="menu" size={21} /></button> : null}
            <div className="conversation-crumb"><strong>{workflowNames[conversationId]?.name ?? snapshot?.team ?? (messages.length || mainChat ? shownTitle : t("history.new"))}</strong>{shownChatUsage && usageReport ? <ChatUsageMenu key={conversationId} report={usageReport} chat={shownChatUsage} /> : null}</div>
            <div className="conversation-actions">{daemon.state === "live" && !readOnly && <MemoryManager key={serveUrl} url={serveUrl} open={memoryOpen} onClose={() => setMemoryOpen(false)} />}{!isDemo && !readOnly && <UpgradeDialog key={serveUrl} url={serveUrl} open={upgradeOpen} onClose={() => setUpgradeOpen(false)} />}<SettingsMenu onOpenBackends={daemon.state === "live" && showsPages ? () => setBackendsOpen(true) : undefined} onOpenSecrets={daemon.state === "live" && showsPages ? () => setSecretsOpen(true) : undefined} onOpenUsage={daemon.state === "live" && showsPages ? () => setUsageOpen(true) : undefined} onOpenMemory={daemon.state === "live" && !readOnly ? () => setMemoryOpen(true) : undefined} onOpenUpgrade={!isDemo && !readOnly ? () => setUpgradeOpen(true) : undefined} account={account} advanced={!isDemo} />{showWorkflow && !paned ? <button type="button" className="conversation-fold" onClick={() => setBuilder(0)} aria-label={t("studio.hideConversation")}><WorkflowIcon name="chevron" size={16} /></button> : null}</div>
          </header>
          {daemon.state === "offline" ? (
            // The one place the outage is reported: the sidebar and composer
            // defer to it. Amber, since it clears by itself once the runtime
            // answers the next health probe.
            <div className="runtime-offline" role="status" title={`${historyUrl}: ${daemon.reason}`}>
              <i aria-hidden="true" />
              <span><strong>{t("studio.offline")}</strong>{t("studio.reconnectingSuffix")}</span>
              <span className="runtime-offline-hint">{t("studio.startWith")} <code>omar up -s &lt;session&gt;</code></span>
              <button type="button" className="link-button" onClick={() => setHealthProbe((n) => n + 1)}>{t("studio.retryNow")}</button>
            </div>
          ) : streamDown && !isDemo ? (
            // The runtime answers but the chat's stream is reopening: the
            // page stays as it is, draft and all, and catches up once it is back.
            <p className="stream-reconnecting" role="status"><i aria-hidden="true" />{t("studio.reconnecting")}</p>
          ) : null}
          <div className="messages" ref={threadRef} inert={switchingChat} onScroll={followThread} onLoadCapture={followImage}>
            {older !== "done" ? (
              <div className="history-older" role="status">{older === "loading" ? t("studio.loadingOlder") : null}</div>
            ) : messages.length > 0 ? <div className="date-divider">{t("studio.conversation")}</div> : null}
            {messages.length === 0 && (snapshot || mainChat) ? (
              <p className="builder-status">
                {mainChat ? t("studio.mainIntro") : t("studio.describeIntro")}
              </p>
            ) : null}
            {threadItems.map((entry) => entry.kind === "actions" ? (
              <div key={`actions:${entry.items[0].seq}`} className="agent-actions" aria-label={t("studio.assistantActions")}>
                <AgentItems items={entry.items} settled={assistantEvents.status?.state === "idle"} onAnswer={readOnly ? undefined : answerAssistant} />
              </div>
            ) : (
              <ChatMessageView
                key={entry.message.sequence}
                message={entry.message}
                queued={queued.includes(entry.message.sequence)}
                imageUrl={isDemo ? undefined : (path) => attachmentUrl(serveUrl, path)}
                fileUrl={isDemo ? undefined : (id, download) => chatFileUrl(serveUrl, id, download)}
                onOpenChat={isDemo ? undefined : openChat}
                // Only while it is the latest word: a later message found it running.
                onRestart={canRestart && !restarting && !assistantBusy && entry.message.restart && entry.message === messages[messages.length - 1] ? () => void restart() : undefined}
              />
            ))}
            <MissingBackend
              serveUrl={hydratedUrl ?? serveUrl}
              live={daemon.state === "live"}
              asked={backendAsked}
              onOpenBackends={readOnly ? undefined : () => setBackendsOpen(true)}
            />
            {assistantBusy ? <Waiting key={run?.status} label={run?.status === "failed" ? t("studio.investigating") : run?.status === "completed" ? t("studio.reviewing") : undefined} onInterrupt={canInterrupt ? () => void interrupt() : undefined} /> : null}
            {phase === "spawning" ? <Waiting label={t("studio.startingRun")} /> : null}
            {awayFromLatest ? (
              <button type="button" className="jump-latest" onClick={() => { const thread = threadRef.current; if (!thread) return; stopGlideRef.current(); stopGlideRef.current = glideToEnd(thread); }}>
                {t("studio.jumpLatest")}
              </button>
            ) : null}
          </div>
          <BlockedPrompts
            blocked={blocked}
            onAttach={readOnly ? undefined : openAgent}
            onDismiss={readOnly ? undefined : (agent) => void dismissBlocked(serveUrl, agent).catch(() => {})}
          />
          {readOnly ? null : <QuoteSelection threadRef={threadRef} onQuote={(item) => { setQuotes((current) => [...current, item]); composerRef.current?.focus(); }} />}

          {canRestart && restartAsked === conversationId ? (
            // Esc puts the question away; it does not also interrupt the turn.
            <div className="restart-ask" role="alertdialog" aria-label={t("backend.restartAssistant")} onKeyDown={(event) => { if (event.key === "Escape") { event.preventDefault(); setRestartAsked(null); } }}>
              <p>{assistantWorking ? t("backend.restartInterrupts") : t("backend.restartAsk")}</p>
              <span>
                <button type="button" className="restart-button" onClick={() => void restart()}>{t("backend.restart")}</button>
                {/* Focused, so the Enter that opened the question cannot also answer it. */}
                <button type="button" className="restart-button" autoFocus onClick={() => setRestartAsked(null)}>{t("common.cancel")}</button>
              </span>
            </div>
          ) : restarting === conversationId && restarting ? (
            <div className="restart-ask" role="status"><p>{t("backend.restarting")}</p></div>
          ) : null}

          {error ? (
            <div className="connection-error" role="alert">
              <span>{error}</span>
              {canRestart && error === restartable ? (
                <button type="button" className="restart-button" onClick={() => (assistantWorking ? setRestartAsked(conversationId) : void restart())}>{t("backend.restartAssistant")}</button>
              ) : null}
              <button type="button" className="error-dismiss" aria-label={t("studio.dismissError")} onClick={() => setError("")}>×</button>
            </div>
          ) : null}

          {selection.length > 0 && !readOnly ? (
            <div className="selection-bar" inert={switchingChat}>
              <span className="selection-label">
                {t("studio.selected", { names: selection.join(", ") })}
              </span>
              <button
                type="button"
                className="selection-clear"
                onClick={() => { setSelection([]); setInspected(null); }}
              >
                {t("studio.clear")}
              </button>
            </div>
          ) : null}

          {readOnly ? (
            // Nothing here writes, so the composer gives way to saying so.
            <div className="prompt-box view-only">
              <div className="composer-tools">
                <span className="composer-status view-only-badge" role="status">{t("studio.viewOnly")}</span>
                {assistantTerminal}
                {agentsPanel}
              </div>
            </div>
          ) : (
          <form
            className={`prompt-box${dropping ? " dropping" : ""}`}
            onSubmit={(event) => void submitPrompt(event)}
          >
            <ComposerQuotes quotes={quotes} onChange={setQuotes} />
            {attachments.length > 0 ? (
              <ul className="composer-attachments" aria-label={t("studio.attachedFiles")}>
                {attachments.map((attachment) => (
                  <li key={attachment.key} className={attachment.path ? undefined : "uploading"} title={attachment.path ?? t("studio.uploading", { name: attachment.name })}>
                    {/* A local object URL: the image never leaves this browser except to the runtime. */}
                    {/* eslint-disable-next-line @next/next/no-img-element */}
                    {attachment.isImage ? <img src={attachment.preview} alt={attachment.name} /> : <span>{attachment.name}</span>}
                    <button type="button" aria-label={t("studio.removeAttachment", { name: attachment.name })} onClick={() => removeAttachment(attachment.key)}>×</button>
                  </li>
                ))}
              </ul>
            ) : null}
            <textarea
              ref={composerRef}
              disabled={!composerReady}
              value={prompt}
              onChange={(event) => setPrompt(event.target.value)}
              onPaste={(event) => {
                if (!canAttach) return;
                const files = [...event.clipboardData.files];
                if (files.length === 0) return;
                event.preventDefault();
                attach(files);
              }}
              onKeyDown={(event) => {
                // On a touch screen Enter is a new line and the Send button sends.
                if (!enterSends(event.nativeEvent, touch)) return;
                event.preventDefault();
                event.currentTarget.form?.requestSubmit();
              }}
              enterKeyHint={touch ? "enter" : "send"}
              placeholder={mainChat ? t("studio.mainPlaceholder") : snapshot ? t("studio.updatePlaceholder") : t("studio.describePlaceholder")}
              title={t("studio.enterHint")}
              aria-label={t("studio.describeLabel")}
            />
            <div>
              <div className="composer-tools" inert={switchingChat}>
                {phase === "review" && !canRun ? (
                  // Why deploying is unavailable, which is about this composer's
                  // reach rather than about the workflow. The run's own state
                  // left with the buttons: the panel says STATUS beside the
                  // control that changes it, and saying it twice invited the two
                  // to disagree.
                  <span className="composer-status">
                    {daemon.state === "demo"
                      ? t("studio.demoNoDeploy")
                      : t("run.offline")}
                  </span>
                ) : (
                  <BackendMenu
                    key={conversationId}
                    serveUrl={hydratedUrl ?? serveUrl}
                    live={daemon.state === "live"}
                    onConnectMore={readOnly ? undefined : () => setBackendsOpen(true)}
                    onSwitched={() => setBackendAsked((n) => n + 1)}
                    onRestart={canRestart && !restarting ? () => setRestartAsked(conversationId) : undefined}
                  />
                )}
                {!isDemo ? assistantTerminal : null}
                {!isDemo ? agentsPanel : null}
                {!isDemo ? (
                  <button
                    type="button"
                    className="terminal-button"
                    onClick={() => setFilesOpen(true)}
                    disabled={switchingChat || daemon.state !== "live"}
                    aria-haspopup="dialog"
                    aria-label={t("studio.files")}
                    title={t("studio.files")}
                  >
                    <WorkflowIcon name="folder" size={18} />
                  </button>
                ) : null}
              </div>
              {/* Deploying and stopping live on the workflow panel, beside the
                  topology they act on. What is left here acts on the message
                  being written. */}
              <div className="composer-actions">
                {!isDemo ? (
                  <label className="attach-button" title={t("studio.attach")} aria-disabled={switchingChat || daemon.state !== "live"}>
                    <input
                      type="file"
                      multiple
                      aria-label={t("studio.attach")}
                      disabled={switchingChat || daemon.state !== "live"}
                      onChange={(event) => {
                        attach([...(event.target.files ?? [])]);
                        event.target.value = "";
                      }}
                    />
                    <WorkflowIcon name="image" size={18} />
                  </label>
                ) : null}
                <button
                  className="send-button"
                  type="submit"
                  // Focus leaves the composer only once the click has landed: on a
                  // phone, blurring it mid-tap closes the keyboard and brings back
                  // the pane tabs, moving the buttons under the finger first.
                  onPointerDown={(event) => event.preventDefault()}
                  onClick={() => composerRef.current?.blur()}
                  aria-label={t("studio.send")}
                  // The draft stays in the box; only sending waits for the
                  // runtime. Sent while the assistant is replying, it queues.
                  disabled={!composerReady || phase === "spawning" || daemon.state === "offline" || attachments.some((attachment) => !attachment.path)}
                  title={daemon.state === "offline" ? t("run.offline") : assistantBusy ? t("studio.queueHint") : t("studio.enterHint")}
                >
                  <WorkflowIcon name="send" size={19} />
                </button>
              </div>
            </div>
          </form>
          )}
          {readOnly ? null : <p className="composer-footnote">{t("studio.footnote")}</p>}
        </aside>

        {showWorkflow ? (
          <Resizer
            label={t("studio.theConversation")}
            collapsed={builderWidth === 0}
            toward="right"
            onExpand={() => setBuilder(DEFAULT_BUILDER)}
            onCollapse={() => setBuilder(0)}
            onDragStart={() => {
              dragOriginRef.current.builder = builderWidth;
            }}
            onDelta={(dx) => setBuilder(dragOriginRef.current.builder + dx)}
            onStep={(dx) => setBuilder(builderWidth + dx)}
          />
        ) : null}

        {showWorkflow ? (
        <section className="diagram-panel" inert={switchingChat}>
          <div className="trace-switch" role="group" aria-label={t("studio.workflowView")}>
            <button type="button" aria-pressed={!traceMode && !splitMode} onClick={() => changeView("topology")}><WorkflowIcon name="workflow" size={15}/> {t("studio.topology")}</button>
            <button type="button" aria-pressed={traceMode} onClick={() => changeView("traces")}><WorkflowIcon name="layers" size={15}/> {t("studio.trace")}</button>
            <button type="button" aria-pressed={splitMode} onClick={() => changeView("split")}><WorkflowIcon name="columns" size={15}/> {t("studio.sideBySide")}</button>
          </div>
          {traceMode ? traceExplorer : <div className={splitMode ? "workspace-split" : "workspace-single"}><div className="workspace-topology">{snapshot ? <>
          <div className="diagram-heading">
            <div>
              {/* The panel draws a proposal before a run and the run after it,
                  so it has to say which one is on screen. */}
              <span className="eyebrow">
                {snapshot.status === "ready" ? t("studio.proposedTopology") : t("studio.workflowTopology")}
              </span>
              <h2>{snapshot?.team}</h2>
            </div>
            <div className="run-stats">
              <span><small>{phase === "review" && failedRun ? t("studio.lastRun") : t("studio.status")}</small>{waiting.length ? t("studio.needsResponse") : run?.status ?? snapshot?.status}</span>
              <span><small>{t("studio.tag")}</small>{tag}</span>
              <span><small>{t("studio.lag")}</small>{lag}</span>
              {shownRunUsage && usageReport ? <span className="usage-stat" title={usageDetail(shownRunUsage, usageReport.prices.as_of, t)}><small>{t("studio.usage")}</small>{usageLine(shownRunUsage, t, true)}</span> : null}
            </div>
            {canConfirm ? (
            <div className="workflow-actions">
              {canConfirm ? (
                <span role="group" aria-label={t("studio.deployDesign")}>
                  <button className="secondary-button" onClick={discardDesign} type="button">
                    {t("studio.discard")}
                  </button>
                  <button
                    className="primary-button"
                    onClick={() => setConfirming(true)}
                    type="button"
                    // Not disabled during the background compiler check: it
                    // runs on a debounce after every proposal, and a button
                    // that blinks off for it drops the click that was already
                    // on its way. The confirmation's own button still waits.
                    disabled={!canRun || applyingConfiguration || switchingChat || sourceErrors.length > 0}
                    aria-haspopup="dialog"
                    aria-label={retrying ? t("studio.runAgain") : t("studio.deploy")}
                    title={daemon.state === "offline" ? t("run.offline") : undefined}
                  >
                    <WorkflowIcon name="arrow" size={14} /> {retrying ? t("studio.runAgain") : t("studio.runWorkflow")}
                  </button>
                </span>
              ) : null}
            </div>
            ) : null}
          </div>
          {!isDemo && !readOnly && run ? (
            <RunActions
              key={`${serveUrl}:${run.run_id}`}
              serveUrl={serveUrl}
              runId={run.run_id}
              status={run.status}
              snapshot={snapshot}
              offline={offline}
            />
          ) : null}
          {failure ? (
            <div className="run-feedback run-failure" role="alert">
              <strong>{t("studio.lastRunFailed")}</strong>
              <p>{failure.summary}</p>
              <p>{failure.guidance}</p>
              <details><summary>{t("studio.errorDetails")}</summary><pre>{failureDetails}</pre></details>
            </div>
          ) : null}
          {!isDemo && design ? <div className="workflow-save" role="status">{saveStatus === "Saved" ? t("save.saved") : saveStatus === "Saving…" ? t("save.saving") : saveStatus === "Saving… Keep this tab open until saved." ? t("save.keepOpen") : saveStatus}
            {saveStatus !== "Saved" && !saveStatus.startsWith("Saving") ? <><button onClick={() => void draftStore.flush().catch(() => {})}>{t("studio.retrySave")}</button><button onClick={() => void restoreSavedDraft()}>{t("studio.useSaved")}</button></> : null}
          </div> : null}
          <div className="topology-body">
          <DiagramCanvas
            snapshot={snapshot}
            selection={selection}
            onToggleComponent={toggleComponent}
            onInspectComponent={(component) => setInspected((current) => current === component ? null : component)}
            // Agents outlive the run that spawned them, so a finished run can
            // still be opened; before a run there is nothing behind the node.
            highlight={traceHighlight ?? (timelineOpen ? highlighted : undefined)}
            focus={shownTab === "properties" ? propertyFocus : undefined}
            onOpenTerminal={canRun && run ? openAgent : undefined}
            blocked={blockedAgents}
            agentKey={sessionAgentName}
            // A web agent has no pane; double-clicking it opens the panel it is
            // answered through instead, which is the only thing there is.
            onOpenPanel={run ? setPanelAgent : undefined}
          />
          {inspected ? <StepInspector key={`${serveUrl}:${inspected}`} component={inspected} snapshot={snapshot} source={source} readOnly={readOnly} editable={canRun && !readOnly && !switchingChat && (!run || isRunFinished(run.status))} onApply={applyStepConfiguration} onClose={() => setInspected(null)} onEdit={editSource} onAsk={askAboutStep} /> : null}
          </div>
          {timelineOpen ? (
            <Timeline
              steps={steps}
              index={stepIndex}
              live={following && phase === "observing"}
              truncated={truncated}
              controls={runControls}
              checkpoints={runId ? checkpoints : []}
              resumePoint={runId ? resumePoint : null}
              selected={selectedCheckpoint}
              detail={shownDetail}
              canRollBack={isPaused}
              rollBackHint={
                run && !isPaused
                  ? t("studio.pauseFirst")
                  : undefined
              }
              onSelectCheckpoint={(id) =>
                setCheckpointPick(id && runId ? { run: runId, id } : null)
              }
              onRollBack={readOnly ? undefined : (id) => void requestRollback(id)}
              onScrub={(next) => {
                // Scrubbing takes the strip off the run: the operator is
                // looking at a tag, not at where execution has reached.
                setFollowing(false);
                setStepIndex(next);
              }}
              onClose={() => setTimelineOpen(false)}
            />
          ) : (
            <div className="timeline-handle-bar">
              <button
                type="button"
                className="timeline-handle"
                onClick={() => setTimelineOpen(true)}
              >
                <span><WorkflowIcon name="chevron" size={13} /> {t("studio.runTimeline")}</span><small>{events.length ? t("studio.events", { count: events.length }) : t("studio.projectedSteps", { count: steps.length })}</small>
              </button>
              {runControls}
            </div>
          )}
          </> : <p className="trace-message">{t("studio.proposeFirst")}</p>}</div>
          {splitMode ? traceExplorer : null}</div>}
        </section>
        ) : null}

        {snapshot ? (
          <Resizer
            label={t("studio.sourcePane")}
            collapsed={inspectorWidth === 0}
            toward="left"
            onExpand={() => setInspector(DEFAULT_INSPECTOR)}
            onCollapse={() => setInspector(0)}
            onDragStart={() => {
              dragOriginRef.current.inspector = inspectorWidth;
            }}
            onDelta={(dx) => setInspector(dragOriginRef.current.inspector - dx)}
            onStep={(dx) => setInspector(inspectorWidth - dx)}
          />
        ) : null}

        {snapshot ? (
        <aside className={`inspector-panel${inspectorWidth === 0 && !paned ? " collapsed" : ""}`} inert={switchingChat}>
          <div className="tabs" role="tablist">
            <button
              role="tab"
              aria-selected={shownTab === "source"}
              className={shownTab === "source" ? "active" : ""}
              onClick={() => setTab("source")}
            >
              {t("studio.source")}
            </button>
            {properties.length ? (
              <button
                role="tab"
                aria-selected={shownTab === "properties"}
                className={shownTab === "properties" ? "active" : ""}
                onClick={() => setTab("properties")}
              >
                {t("studio.properties")} <small className="tab-count">{properties.filter((verdict) => verdict.proved).length}/{properties.length}</small>
              </button>
            ) : null}
            {/* Events only exist once something has been deployed. */}
            {isDeployed ? (
              <button
                role="tab"
                aria-selected={tab === "events"}
                className={tab === "events" ? "active" : ""}
                onClick={() => setTab("events")}
              >
                {t("studio.eventsTab")}
              </button>
            ) : null}
          </div>

          {shownTab === "source" ? (
            <>
            {!readOnly && Object.keys(design?.files ?? {}).length > 0 ? <button className="secondary-button" onClick={() => setFilesOpen(true)}>{t("studio.companionFiles", { count: Object.keys(design?.files ?? {}).length })}</button> : null}
            {mutationPlan && !readOnly ? (
              <section className="mutation-plan" aria-label={t("studio.mutationPlan")}>
                <strong>{mutationPlan.fromAssistant ? t("studio.omarProposes") : t("studio.applyYours")}</strong>
                <span>
                  {t("studio.reviewDiff")}{" "}
                  {run?.status === "paused"
                    ? t("studio.pausedTakes")
                    : t("studio.pausesChanges")}
                </span>
                <div className="mutation-plan-actions">
                  <button className="primary-button" type="button" disabled={mutating} onClick={() => void applyMutation()}>
                    {mutating ? t("run.applying") : t("studio.apply")}
                  </button>
                  <button className="secondary-button" type="button" disabled={mutating} onClick={cancelMutation}>
                    {mutationPlan.fromAssistant ? t("studio.decline") : t("common.cancel")}
                  </button>
                </div>
              </section>
            ) : null}
            <OmarEditor
              source={source}
              base={diffBase}
              filename={filename}
              status={run ? run.status : t("source.draft")}
              errors={sourceErrors}
              checking={checking}
              readOnly={readOnly}
              onSourceChange={(next) => {
                setSource(next);
                stageDraft(next);
                // A plan describes the text it was made from; edited, the
                // text is the operator's own.
                setMutationPlan(null);
                declinedRef.current = null;
              }}
              onFilenameChange={(value) => { setFilename(value); stageDraft(source, value); }}
            />
            </>
          ) : shownTab === "properties" ? (
            <PropertiesPanel
              verdicts={properties}
              selected={property}
              onSelect={setProperty}
              stale={propertiesStale}
              checking={checkingProperties}
              onRecheck={readOnly ? undefined : () => void recheckProperties()}
              onOpenEditor={readOnly ? undefined : () => void openProofs()}
              opening={openingProofs}
              error={propertyError}
            />
          ) : (
            <div className="event-strip" role="tabpanel">
              {events.length ? (
                events.map((event) => (
                  <div key={`${event.sequence}-${event.kind}`}>
                    <span>#{event.sequence}</span>
                    <b>{event.kind.replaceAll("_", " ")}</b>
                  </div>
                ))
              ) : (
                <p>{t("studio.waitingEvent")}</p>
              )}
            </div>
          )}
        </aside>
        ) : null}
        {paned ? (
          <nav className="pane-tabs" aria-label={t("studio.panes")}>
            {phone ? <button type="button" aria-pressed={shownPane === "chat"} onClick={() => setPane("chat")}><WorkflowIcon name="message" size={20} />{t("studio.chat")}</button> : null}
            <button type="button" aria-pressed={shownPane === "workflow"} onClick={() => setPane("workflow")}>
              <WorkflowIcon name="workflow" size={20} />{t("studio.workflow")}
              {/* Deploy lives in this pane, so a waiting proposal is flagged from the others. */}
              {canConfirm && snapshot?.status === "ready" && shownPane !== "workflow" ? <span className="pane-dot"><span className="visually-hidden">{t("studio.readyToRun")}</span></span> : null}
            </button>
            {snapshot ? <button type="button" aria-pressed={shownPane === "source"} onClick={() => setPane("source")}><WorkflowIcon name="code" size={20} />{t("studio.source")}</button> : null}
          </nav>
        ) : null}
      </section>
      </div>

      {confirming && canConfirm ? (
        <DeployConfirmation
          serveUrl={serveUrl}
          team={snapshot?.team ?? t("studio.thisTopology")}
          // The background check does not gate this either: the daemon
          // compiles what it is sent and refuses a bad program itself.
          disabled={!canRun || applyingConfiguration || switchingChat || sourceErrors.length > 0}
          retry={retrying}
          manual={snapshot?.agents.some((agent) => agent.backend.toLowerCase() === "web")}
          onCancel={() => setConfirming(false)}
          onConfirm={(options) => void confirmDesign(options)}
        />
      ) : null}

      {/* Stays on top until every waiting step is answered; each row leaves once handled. */}
      {waiting.length ? (
        <aside className="response-notice" role="status" aria-label={t("studio.responsesNeeded")}>
          <strong>{waiting.length === 1 ? t("studio.oneStepNeeds") : t("studio.stepsNeed", { count: waiting.length })}</strong>
          <ul>
            {waiting.map((item) => (
              <li key={item.task_id}>
                <span>{responseGuide(item, t).title} · {item.agent}</span>
                <button type="button" className="primary-button" onClick={() => setPanelAgent(item.agent)}>{t("studio.review")}</button>
              </li>
            ))}
          </ul>
        </aside>
      ) : null}

      {panelAgent && snapshot ? (
        <PortPanel
          agent={panelAgent}
          snapshot={snapshot}
          pending={pending.filter((item) => item.agent === panelAgent)}
          next={waiting.find((item) => item.agent !== panelAgent)}
          sending={answering}
          onAnswer={answer}
          onOpen={setPanelAgent}
          onClose={() => setPanelAgent(null)}
        />
      ) : null}

      {filesOpen && !readOnly ? <Artifacts key={serveUrl} serveUrl={serveUrl} runId={run?.run_id ?? null} proposal={design ? { ...design, program: source } : null} onWorkflowChange={(workflow) => { setSource(workflow.program); setDesign((current) => current ? { ...current, ...workflow } : current); stageDraft(workflow.program, filename, design ? { ...design, ...workflow } : null); }} onClose={() => setFilesOpen(false)} chatFiles={[...new Map([...sharedFiles, ...messages.flatMap((message) => message.role === "assistant" ? message.files ?? [] : [])].map((file) => [file.id, file])).values()]} chatFileUrl={(id, download) => chatFileUrl(serveUrl, id, download)} /> : null}
      {backendsOpen && showsPages ? (
        <BackendsPage serveUrl={hydratedUrl ?? serveUrl} readOnly={readOnly} onClose={() => { setBackendsOpen(false); setBackendAsked((n) => n + 1); }} />
      ) : null}
      {usageOpen && showsPages ? (
        <UsagePage serveUrl={hydratedUrl ?? serveUrl} onClose={() => setUsageOpen(false)} />
      ) : null}
      {secretsOpen && showsPages ? (
        <SecretsPage serveUrl={hydratedUrl ?? serveUrl} readOnly={readOnly} onClose={() => setSecretsOpen(false)} />
      ) : null}
      {chatAgent ? (
        <AgentChat key={chatAgent} serveUrl={serveUrl} agent={chatAgent} total={agentTotal} readOnly={readOnly} onClose={() => setChatAgent(null)} />
      ) : null}
      {terminalAgent ? (
        <AgentTerminal
          serveUrl={serveUrl}
          agent={terminalAgent}
          total={agentTotal}
          readOnly={readOnly}
          onClose={() => setTerminalAgent(null)}
        />
      ) : null}
    </main>
  );
}
