//! Long-lived HTTP admission surface for OMAR programs.
//!
//! `omar run` binds a per-run diagram server that dies with the run, so it can
//! never be the place programs arrive. This daemon outlives individual runs: it
//! accepts source, compiles it, supervises the run on a worker thread, and
//! reports the per-run diagram address back to the caller.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use ts_rs::TS;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::backend::runner::Left;
use crate::backend::Interrupt;
use crate::chat_history::{ConversationSummary, History};
use crate::config::Config;
use crate::ea::EaId;
use crate::tmux::{DeliveryOptions, TmuxClient};
use crate::topology::{self, PortKind, TopologyRunConfig, VmState};

#[path = "serve_admin.rs"]
mod admin;
#[path = "serve_hooks.rs"]
mod hooks;
#[path = "serve_recovery.rs"]
mod recovery;
use recovery::WorkflowFollowup;

pub const SERVE_PROTOCOL_VERSION: u32 = 1;

/// The diagram server binds early in `run_topology`, so this only covers
/// compilation and process start-up.
const DIAGRAM_READY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long `ea start` waits for the assistant it launched to take messages.
const MANAGER_START_READY_TIMEOUT: Duration = Duration::from_secs(60);
/// How much of a message a notice quotes.
const QUOTED_CHARS: usize = 100;
/// How long a relaunched assistant has to fail before it counts as started.
const RELAUNCH_SETTLE: Duration = Duration::from_secs(1);
const MAX_BODY_BYTES: usize = 512 * 1024;
/// Where the composer uploads a file. Browsers never expose a picked file's
/// real path, so the runtime saves a copy the local assistant can open.
const ATTACHMENT_ROUTE: &str = "/v1/chat/attachments";
/// Per-file limit shared with the composer.
const MAX_ATTACHMENT_BYTES: usize = 10 * 1024 * 1024;
/// Where a file the assistant attached to a reply is served from:
/// `/v1/chat/files/<id>`. The runtime keeps its own copy, so the reply still
/// downloads after the agent's file is moved or deleted.
const CHAT_FILE_ROUTE: &str = "/v1/chat/files";
/// Largest file a reply may attach, or the artifacts panel downloads. Both are
/// read whole into memory to answer.
const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;
/// Relayed diagram routes: `/v1/runs/{id}` + this + the diagram server's path.
const DIAGRAM_RELAY: &str = "/diagram";

/// Which listener a request arrived on. The view listener may be public and
/// is unauthenticated, so it answers reads only. A full-access listener gives
/// `View` too, to a request that asks for no more (`OMAR-View`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum Access {
    Full,
    View,
}

/// What a full-access request came in through. Socket and Https requests are
/// relayed to a loopback listener of their own and taken as HTTPS.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Listener {
    Loopback,
    /// `--http-socket`: a local proxy's.
    Socket,
    /// `--url https://...`: may be any address.
    Https,
}
const TERMINAL_PREFIX: &str = "/v1/agents/";
const TERMINAL_SUFFIX: &str = "/terminal";
/// A backend's sign-in terminal: `/v1/backends/<name>/terminal`.
const CONNECT_PREFIX: &str = "/v1/backends/";
/// How long the relay waits on each side before checking the other.
const TERMINAL_POLL: Duration = Duration::from_millis(25);
/// How often a watched terminal's screen is read.
const WATCH_POLL: Duration = Duration::from_millis(250);
/// A selection names diagram components, and a diagram the operator can click
/// through is far smaller than this. The cap is here because the names are
/// echoed into the OMAR agent's pane, not because a real selection approaches it.
const MAX_SELECTION: usize = 64;
const MAX_SELECTION_NAME: usize = 128;
/// Messages a stalled chat subscriber may fall behind by before it is dropped.
const CHAT_QUEUE: usize = 256;

/// Only an observed Mission Control connection arms automatic shutdown.
/// API-only daemons remain available until explicitly stopped.
const WINDOW_GRACE: Duration = Duration::from_secs(10);
const WINDOW_POLL: Duration = Duration::from_millis(100);

#[derive(Default)]
struct Presence {
    clients: usize,
    seen: bool,
    idle_since: Option<Instant>,
    stopping: bool,
}

impl Presence {
    /// Why a new run cannot be admitted right now, if it cannot.
    fn refusal(&self) -> Option<&'static str> {
        self.stopping.then_some("runtime is shutting down")
    }
}

impl Presence {
    fn connect(&mut self) -> Result<()> {
        anyhow::ensure!(!self.stopping, "runtime is shutting down");
        self.clients += 1;
        self.seen = true;
        self.idle_since = None;
        Ok(())
    }

    fn shutdown_due(&mut self, now: Instant, active_runs: bool) -> bool {
        if !self.seen || self.clients > 0 || active_runs {
            self.idle_since = None;
            return false;
        }
        now.duration_since(*self.idle_since.get_or_insert(now)) >= WINDOW_GRACE
    }
}

/// Removes presence on every exit, including a failed initial replay.
struct WindowConnection(Arc<Workspaces>);
impl Drop for WindowConnection {
    fn drop(&mut self) {
        let mut presence = self.0.presence.lock().expect("presence poisoned");
        presence.clients -= 1;
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct RunRecord {
    pub run_id: String,
    pub team: String,
    pub status: RunStatus,
    pub diagram_address: Option<String>,
    pub started_at: u64,
    /// Last meaningful run activity, in milliseconds like chat timestamps.
    #[serde(default)]
    pub activity_at: u64,
    pub finished_at: Option<u64>,
    pub error: Option<String>,
    /// Input ports the run was admitted with, so its timeline can be
    /// projected again later from the same starting point.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub present: Vec<String>,
    /// Output ports a finished run ended with.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[ts(optional, type = "Record<string, unknown>")]
    pub outputs: BTreeMap<String, Value>,
    /// State variables a finished run ended with.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    #[ts(optional, type = "Record<string, unknown>")]
    pub state: BTreeMap<String, Value>,
    /// The last mutation asked of the run, and how it went.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub mutation: Option<MutationRecord>,
}

/// A mutation as a run's record reports it. A running run is paused first,
/// so a mutation waits `pending` until the run reaches a tag boundary.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct MutationRecord {
    pub status: MutationStatus,
    /// One line per instruction of the plan.
    pub changes: Vec<String>,
    /// Queued events the new program had no port or timer for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, type = "Array<string>")]
    pub dropped: Vec<String>,
    /// The `mutation` checkpoint the run continues from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub checkpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum MutationStatus {
    Pending,
    Applied,
    Failed,
}

#[derive(Debug, Serialize, Deserialize)]
struct StartRunRequest {
    program: String,
    /// The source's file name, which names a program without a named `main`.
    /// Must be a plain name ending in `.omar`; default `program.omar`.
    #[serde(default)]
    filename: Option<String>,
    /// Files the program imports, by the relative path it imports them under:
    /// `{"schemas/decision.json": "{...}"}` for
    /// `type Decision from "schemas/decision.json"`. The compiler resolves an
    /// import beside the source, and the source here is staged on its own.
    #[serde(default)]
    files: BTreeMap<String, String>,
    #[serde(default)]
    conversation_id: Option<String>,
    #[serde(default)]
    inputs: BTreeMap<String, Value>,
    /// `NAME=VALUE` inputs exactly as a CLI received them; the runtime parses
    /// them by port type, so a bare `hello` is the string hello.
    #[serde(default)]
    raw_inputs: Vec<String>,
    /// A daemon re-runs the same team repeatedly, so stale agent sessions are
    /// replaced rather than treated as a conflict.
    #[serde(default = "default_replace")]
    replace: bool,
    /// How long an agent may leave an invocation unanswered before it is
    /// retried.
    #[serde(default = "default_retry_seconds")]
    retry_seconds: u64,
    /// Run the logical clock as fast as the work allows. Per run rather than
    /// per daemon, so one client asking for a quick run does not change what
    /// a delay means for everyone else's.
    #[serde(default)]
    fast: bool,
    /// How often to checkpoint: `off`, `tag`, `30m` (physical), or
    /// `logical:30m`; default every physical hour.
    #[serde(default)]
    checkpoint_period: Option<String>,
    /// Keep the instances' workspaces when the run ends; off, they go with it.
    #[serde(default)]
    keep_workspaces: bool,
    /// Run the teams in Docker Sandboxes, as `omar run --sandbox`.
    #[serde(default)]
    sandbox: bool,
    /// Docker Sandbox template for this run; the runtime's configured one
    /// otherwise.
    #[serde(default)]
    sandbox_template: Option<String>,
    /// Run the teams on the host even where the config enables sandboxes.
    #[serde(default)]
    no_sandbox: bool,
}

fn default_replace() -> bool {
    true
}

fn default_retry_seconds() -> u64 {
    300
}

type Runs = Arc<Mutex<BTreeMap<String, RunRecord>>>;
type Panels = Arc<Mutex<BTreeMap<String, topology::PanelAccess>>>;

/// A run in progress, as events from outside reach it.
struct Live {
    inbox: Arc<topology::Inbox>,
    /// The sources each physical action admits.
    hooks: BTreeMap<String, Vec<crate::webhooks::Hook>>,
}

type LiveRuns = Arc<Mutex<BTreeMap<String, Live>>>;

/// Who spoke. Two parties, and a client draws them differently, so this is a
/// vocabulary rather than free text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    Operator,
    #[serde(alias = "runtime")]
    Assistant,
}

/// Every status a run can be reported in.
///
/// `Starting` is a run admitted but not yet observable, `Stopping` one that has
/// been asked to end and has not reached the boundary yet; the rest are what
/// the loop ended on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Starting,
    Running,
    /// A stop has been requested and the loop has not reached the tag boundary
    /// where it takes effect.
    Stopping,
    Completed,
    /// A run that ended because it was asked to. An ending like any other, not
    /// a failure -- the daemon has answered this since `RunEnd::Stopped`
    /// existed, and no client had it written down.
    Stopped,
    /// A pause has been requested and the loop has not reached the tag
    /// boundary where it checkpoints and parks.
    Pausing,
    Paused,
    Failed,
    /// Ended by an operator's hard stop, mid-tag if need be: the tag in
    /// flight was abandoned and its writes dropped.
    HardStopped,
}

impl RunStatus {
    /// Whether the run still holds its agents. Everything else is an ending.
    ///
    /// A stopping run is still active: it holds its tmux sessions until the
    /// current tag closes, so a second run of the same team would still be
    /// answered by the first one's panes.
    pub fn is_active(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Running | Self::Stopping | Self::Pausing
        )
    }

    /// Whether the run still holds its team: its agents, or, paused, the
    /// deployment record and checkpoints a resume needs. A fresh run of the
    /// team would write over those, so a paused run blocks one until it is
    /// resumed or stopped.
    pub fn holds_team(self) -> bool {
        self.is_active() || self == Self::Paused
    }
}

/// One entry in the operator/OMAR agent conversation. `design` is set only on
/// proposals, and carries a program the operator has *not* yet approved.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct ChatMessage {
    pub sequence: u64,
    pub role: ChatRole,
    pub text: String,
    /// Commentary while working, rather than something awaiting an answer.
    pub progress: bool,
    /// Runtime guidance does not finish or interrupt an assistant turn.
    /// An optional field keeps saved chats readable by older runtimes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, type = "boolean")]
    pub runtime: bool,
    /// A runtime notice that ends the assistant's turn: it cannot answer,
    /// or the operator stopped waiting. Optional, like `runtime`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, type = "boolean")]
    pub ends_turn: bool,
    /// The operator interrupted the turn (Esc). Shown as a red status line.
    /// Optional, like `runtime`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, type = "boolean")]
    pub interrupted: bool,
    /// The assistant's process ended with the turn, so restarting it is the
    /// way on: Mission Control offers that under the message. Optional, like
    /// `runtime`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, type = "boolean")]
    pub restart: bool,
    /// The assistant asked the operator something and waits on the answer.
    /// Optional, like `runtime`, so older saved chats still load.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, type = "boolean")]
    pub question: bool,
    pub design: Option<ProposedDesign>,
    /// Diagram components the operator had selected when they sent this.
    /// "this one" is unresolvable in text; a selection says which.
    #[serde(default)]
    pub selection: Vec<String>,
    /// Files the assistant attached to this reply, for the operator to download.
    /// Optional, like `runtime`, so older saved chats still load.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, type = "Array<ChatFile>")]
    pub files: Vec<ChatFile>,
    /// The assistant's last event (`backend::events`) when this message was
    /// added, so Mission Control can show the assistant's own actions
    /// between the messages they came between. Optional, like `runtime`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub agent_seq: Option<u64>,
    /// When it was added, in milliseconds like the chat's timestamps; set by
    /// `History::append_to`. Messages saved before it existed have none.
    /// The admin activity metrics place messages in time by it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional, type = "number")]
    pub at: Option<u64>,
}

/// A file attached to a reply, served from `CHAT_FILE_ROUTE/<id>`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct ChatFile {
    pub id: String,
    pub name: String,
    #[ts(type = "number")]
    pub size: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct ProposedDesign {
    pub program: String,
    /// Companion files relative to program.omar.
    #[serde(default)]
    #[ts(optional, type = "Record<string, string>")]
    pub files: BTreeMap<String, String>,
    #[serde(default)]
    #[ts(type = "Record<string, unknown>")]
    pub inputs: BTreeMap<String, Value>,
    /// The compiled topology, so the operator sees what they are approving
    /// before any run exists.
    pub preview: crate::diagram::DiagramSnapshot,
    /// Lean declarations the properties share.
    #[serde(default)]
    #[ts(optional, type = "string")]
    pub lemmas: String,
    /// What the assistant claims of the program, as Lean judged it.
    #[serde(default)]
    #[ts(optional, type = "Array<PropertyVerdict>")]
    pub properties: Vec<crate::properties::PropertyVerdict>,
}

#[derive(Debug, Deserialize)]
struct AgentReply {
    token: String,
    text: String,
    #[serde(default)]
    progress: bool,
    #[serde(default)]
    question: bool,
    /// Absolute paths of files to attach.
    #[serde(default)]
    files: Vec<PathBuf>,
    /// These are the words the turn ended with: the answer, if none was sent.
    #[serde(default)]
    closing: bool,
    /// Its agent was asked for these words as `mcp::ANSWER_ASK` does.
    #[serde(default)]
    asked: bool,
}

#[derive(Debug, Deserialize)]
struct AgentProposal {
    token: String,
    program: String,
    #[serde(default)]
    files: BTreeMap<String, String>,
    summary: String,
    #[serde(default)]
    inputs: BTreeMap<String, Value>,
    #[serde(default)]
    lemmas: String,
    #[serde(default)]
    properties: Vec<crate::properties::Property>,
}

/// Properties to check against a program, from the assistant (with its
/// token) or the operator.
#[derive(Debug, Deserialize)]
struct PropertyCheck {
    #[serde(default)]
    token: String,
    program: String,
    #[serde(default)]
    files: BTreeMap<String, String>,
    #[serde(default)]
    lemmas: String,
    properties: Vec<crate::properties::Property>,
}

#[derive(Debug, Deserialize)]
struct ChatRequest {
    #[serde(default)]
    conversation_id: Option<String>,
    text: String,
    #[serde(default)]
    selection: Vec<String>,
}

struct Chat {
    latest_run: Option<String>,
    subscribers: Vec<mpsc::SyncSender<ChatMessage>>,
    busy: bool,
    needs_context: bool,
    needs_relaunch: bool,
    owned: bool,
    pending_followup: Option<WorkflowFollowup>,
    announced: BTreeSet<String>,
    /// A [`TurnWatch`] is watching the assistant's pane for this turn.
    watching: bool,
    /// Messages the assistant could not be given, in the chat unanswered,
    /// since it last took one.
    undelivered: usize,
}

/// A chat owns one OMAR agent; only the durable archive is shared between workspaces.
struct Workspaces {
    history: Arc<Mutex<History>>,
    contexts: Mutex<BTreeMap<String, Arc<Context_>>>,
    settings: Settings,
    selection: Mutex<()>,
    editors: Mutex<crate::editor::Editors>,
    presence: Mutex<Presence>,
    launch_ea: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    /// Who may use this daemon once root has a password: see `crate::login`.
    login: Arc<crate::login::Login>,
    /// Runs a backend API key's test prompt; tests swap in a fake.
    key_check: Mutex<crate::grants::KeyChecker>,
    /// The administrator's policy (`crate::managed`); unset is none.
    managed: std::sync::OnceLock<crate::managed::Managed>,
    /// `omar up --url https://...`: where browsers and webhook senders
    /// elsewhere reach this daemon.
    public_url: std::sync::OnceLock<String>,
    /// When this daemon started, for its uptime.
    started: Instant,
}

/// Session configuration is independent of any OMAR agent's live context.
struct Settings {
    omar_dir: PathBuf,
    session_prefix: String,
    default_workdir: String,
    health_idle_warning: i64,
    command: String,
    address: SocketAddr,
    sandbox: crate::sandbox::Config,
}

struct Context_ {
    history: Arc<Mutex<History>>,
    conversation_id: String,
    /// The main chat's: its assistant gets the tools that read other chats
    /// and start new ones, and only it may call their endpoints.
    main: bool,
    /// The session's `Workspaces::launch_ea`: false under `--no-ea`.
    launch_ea: Arc<AtomicBool>,
    omar_dir: PathBuf,
    ea_id: EaId,
    session_prefix: String,
    default_workdir: String,
    health_idle_warning: i64,
    sandbox: crate::sandbox::Config,
    runs: Runs,
    /// Where each run's web-backed invocations are answered. Absent for a run
    /// whose program has no `Web` agent, which is what makes the panel routes
    /// 404 rather than offer an empty panel.
    panels: Panels,
    /// Where each live run accepts events for its physical actions. Present
    /// for every run while its thread is alive; the inbox itself says
    /// whether it is accepting right now.
    live: LiveRuns,
    /// Mutations waiting for their run to pause: the new program, compiled,
    /// and the directory its source is staged in.
    mutations: Mutex<BTreeMap<String, (topology::Bytecode, PathBuf)>>,
    chat: Arc<Mutex<Chat>>,
    /// Authenticates the OMAR agent's MCP sidecar on the agent-only endpoints.
    agent_token: Mutex<String>,
    /// Serialize sends, replies and backend changes within this OMAR agent.
    chat_operation: Mutex<()>,
    /// Serialize what reaches the assistant's process: relaunches, stops and
    /// deliveries. Taken after `chat_operation` when both are held, never
    /// before. A send publishes and takes its ticket under `chat_operation`,
    /// then releases that lock before waiting its turn, so deliveries keep
    /// publish order while a slow start blocks neither the next publish nor
    /// the assistant's replies.
    assistant: Turns,
    /// The command the assistant runs, and where to reach this server when it
    /// is relaunched on a different backend.
    command: Arc<Mutex<String>>,
    address: SocketAddr,
    shutdown: Arc<AtomicBool>,
    /// What runs read `env` grants and backend keys from.
    vault: Arc<crate::vault::Holder>,
}

/// A lock granted in the order it was asked for, like a ticket lock: a
/// holder of another lock can take its place here, release that lock, and
/// only then wait.
#[derive(Default)]
struct Turns {
    /// Tickets issued, and the ticket being served.
    state: Mutex<(u64, u64)>,
    served: Condvar,
}

/// A place in the queue of `Turns`.
struct Ticket<'a> {
    turns: &'a Turns,
    number: u64,
}

/// Holding the lock; dropping it serves the next ticket.
struct Turn<'a>(&'a Turns);

impl Turns {
    fn ticket(&self) -> Ticket<'_> {
        let mut state = self.state.lock().expect("turns poisoned");
        state.0 += 1;
        Ticket {
            turns: self,
            number: state.0 - 1,
        }
    }

    fn wait(&self) -> Turn<'_> {
        self.ticket().wait()
    }

    fn take(&self, number: u64) -> Turn<'_> {
        let mut state = self.state.lock().expect("turns poisoned");
        while state.1 != number {
            state = self.served.wait(state).expect("turns poisoned");
        }
        Turn(self)
    }
}

impl<'a> Ticket<'a> {
    fn wait(self) -> Turn<'a> {
        let (turns, number) = (self.turns, self.number);
        std::mem::forget(self);
        turns.take(number)
    }
}

/// An unused ticket still takes its turn, or every later one would wait forever.
impl Drop for Ticket<'_> {
    fn drop(&mut self) {
        drop(self.turns.take(self.number));
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        self.0.state.lock().expect("turns poisoned").1 += 1;
        self.0.served.notify_all();
    }
}

impl Context_ {
    /// Hold this while serving the OMAR agent so its deletion waits for the work.
    fn admit(&self) -> Result<crate::ea_lifecycle::Admission> {
        crate::ea_lifecycle::Admission::acquire(&self.omar_dir, self.ea_id)
    }

    fn publish(
        &self,
        role: ChatRole,
        text: String,
        progress: bool,
        design: Option<ProposedDesign>,
    ) -> Result<ChatMessage> {
        self.publish_with_selection(role, text, progress, design, Vec::new())
    }

    fn publish_with_selection(
        &self,
        role: ChatRole,
        text: String,
        progress: bool,
        design: Option<ProposedDesign>,
        selection: Vec<String>,
    ) -> Result<ChatMessage> {
        self.publish_message(ChatMessage {
            sequence: 0,
            role,
            text,
            progress,
            runtime: false,
            ends_turn: false,
            interrupted: false,
            restart: false,
            question: false,
            design,
            selection,
            files: Vec::new(),
            agent_seq: None,
            at: None,
        })
    }

    fn publish_runtime(&self, text: String) -> Result<ChatMessage> {
        self.publish_notice(text, false)
    }

    /// Ends a turn the assistant will not finish, saying why. Says nothing
    /// when no turn is waiting.
    fn end_turn(&self, text: String) -> Result<bool> {
        if !self.chat.lock().expect("serve chat poisoned").busy {
            return Ok(false);
        }
        self.publish_notice(text, true)?;
        Ok(true)
    }

    fn publish_notice(&self, text: String, ends_turn: bool) -> Result<ChatMessage> {
        self.publish_status(text, ends_turn, false)
    }

    /// The assistant's process is gone, and the turn it was on with it. What
    /// waited behind it, its next launch answers.
    fn publish_stopped(&self, why: &Stopped, left: &Left) -> Result<ChatMessage> {
        let why = match why {
            Stopped::Reason(reason) => format!("**The assistant stopped before it finished:** {reason}"),
            // Quoted: among them may be lines of the reply it was writing.
            Stopped::Exited(lines) => format!(
                "**The assistant stopped before it finished.** Its terminal last showed:\n\n```\n{}\n```",
                lines.replace("```", "'''")
            ),
        };
        let next = match (&left.waiting, self.unanswered(left)) {
            (None, _) => {
                "Restart it, then send your message again if you still need an answer.".into()
            }
            (Some(_), None) => {
                "Restart it, and it answers what is still waiting. You do not need to send anything again.".into()
            }
            (Some(_), Some(messages)) => format!(
                "Restart it, and it answers what is still waiting. Send again only what it was working on, if you still need an answer:\n\n{messages}"
            ),
        };
        let mut notice = status_message(format!("{why}\n\n{next}"), true, false);
        notice.restart = true;
        self.publish_message(notice)
    }

    /// The start of each of the operator's messages whose turn was cut short,
    /// but those the chat has an answer to, or was told are over.
    fn unanswered(&self, left: &Left) -> Option<String> {
        let history = self.history.lock().expect("history poisoned");
        let chat = history.conversation(&self.conversation_id);
        let quote = |(delivered, _): &(String, u64)| {
            let Some(message) = chat.delivered_as(delivered) else {
                return "> (a follow-up OMAR sent, or a message typed in the terminal)".into();
            };
            let words: Vec<_> = message.text.split_whitespace().collect();
            let words = words.join(" ");
            match words.char_indices().nth(QUOTED_CHARS) {
                Some((end, _)) => format!("> {}…", &words[..end]),
                None => format!("> {words}"),
            }
        };
        let quotes: Vec<String> = left
            .cut_short
            .iter()
            .filter(|(_, since)| !chat.turn_ended_since(*since))
            .map(quote)
            .collect();
        (!quotes.is_empty()).then(|| quotes.join("\n>\n"))
    }

    /// Whether the turn that now ends owes the chat an answer: since it last
    /// took in a message of the operator, it gave none.
    fn awaits_answer(&self) -> bool {
        let busy = self.chat.lock().expect("serve chat poisoned").busy;
        let took_in = peek_waiting(self).cut_short.last().map(|(_, at)| *at);
        let history = self.history.lock().expect("history poisoned");
        let chat = history.conversation(&self.conversation_id);
        match took_in {
            Some(at) => !chat.turn_ended_since(at),
            // The inbox does not know a turn that Claude Code began by itself.
            None => {
                let last = chat.messages.iter().rfind(|message| !message.progress);
                busy && last.is_some_and(|message| !message.is_answer())
            }
        }
    }

    fn publish_status(
        &self,
        text: String,
        ends_turn: bool,
        interrupted: bool,
    ) -> Result<ChatMessage> {
        self.publish_message(status_message(text, ends_turn, interrupted))
    }

    fn publish_message(&self, mut draft: ChatMessage) -> Result<ChatMessage> {
        let _admission = self.admit()?;
        draft.agent_seq = crate::backend::events::last(&crate::backend::events::log_path(
            &self.omar_dir,
            &crate::ea::ea_manager_session(self.ea_id, &self.session_prefix),
        ));
        // The turn is over, but the assistant goes on to what waited behind it.
        let goes_on = draft.is_answer()
            && peek_waiting(self).waiting.is_some()
            && runs_inbox(&crate::ea::ea_manager_session(
                self.ea_id,
                &self.session_prefix,
            ));
        let mut chat = self.chat.lock().expect("serve chat poisoned");
        let message = self
            .history
            .lock()
            .expect("history poisoned")
            .append_to(&self.conversation_id, draft)?;
        if message.is_answer() || message.ends_turn {
            chat.busy &= goes_on;
        }
        chat.subscribers
            .retain(|subscriber| subscriber.try_send(message.clone()).is_ok());
        Ok(message)
    }
}

impl ChatMessage {
    /// An assistant's answer, which ends its turn.
    pub(crate) fn is_answer(&self) -> bool {
        self.role == ChatRole::Assistant && !self.progress && !self.runtime
    }
}

/// A runtime notice in the chat.
fn status_message(text: String, ends_turn: bool, interrupted: bool) -> ChatMessage {
    ChatMessage {
        sequence: 0,
        role: ChatRole::Assistant,
        text,
        progress: false,
        runtime: true,
        ends_turn,
        interrupted,
        restart: false,
        question: false,
        design: None,
        selection: Vec::new(),
        files: Vec::new(),
        agent_seq: None,
        at: None,
    }
}

pub enum AttachEa {
    Attached(String),
    /// Running, but launched without a serve context, so it has no way to reply
    /// or propose designs.
    AlreadyRunningWithoutServe(String),
    /// Launched, but the context its MCP sidecar will read does not carry this
    /// server. The OMAR agent will follow instructions to use `omar_reply` and find no
    /// such tool, answering into a terminal nobody reads.
    LaunchedWithoutServe {
        session: String,
        reason: String,
    },
    /// Not launched: its CLI is not installed. Mission Control says so, and
    /// the next message, or a switch to an installed backend, launches it.
    NotInstalled(String),
}

pub struct Serve {
    ea_id: EaId,
    address: SocketAddr,
    agent_token: String,
    /// Whether the chat this started with is the main chat.
    main: bool,
    running: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
    /// The state the request handlers share. Kept only so a test can seed a
    /// run the daemon believes is live, which is otherwise reachable only by
    /// starting one for real.
    #[cfg(test)]
    context: Arc<Context_>,
    workspaces: Arc<Workspaces>,
    /// Locked until `omar unlock`; see `crate::vault::Holder`.
    vault: Arc<crate::vault::Holder>,
}

impl Serve {
    pub(crate) fn session_delete_ea(
        &self,
        id: EaId,
        scheduler: &crate::scheduler::Scheduler,
    ) -> Result<Value> {
        let root = &self.workspaces.settings.omar_dir;
        let result = crate::ea_lifecycle::delete(
            root,
            id,
            &self.workspaces.settings.session_prefix,
            scheduler,
            || {
                let contexts = self
                    .workspaces
                    .contexts
                    .lock()
                    .unwrap()
                    .values()
                    .filter(|context| context.ea_id == id)
                    .cloned()
                    .collect::<Vec<_>>();
                for workspace in crate::workspace::list(root, id)? {
                    self.workspaces.editors.lock().unwrap().stop(&workspace.id);
                }
                for context in &contexts {
                    // Mutation continuations must not launch a replacement after a stop.
                    context.mutations.lock().unwrap().clear();
                    let ids = context
                        .runs
                        .lock()
                        .unwrap()
                        .keys()
                        .cloned()
                        .collect::<Vec<_>>();
                    for run in ids {
                        let (status, value) = stop_run(context, &run);
                        anyhow::ensure!(status < 400, "cannot stop run: {}", value["error"]);
                    }
                }
                crate::ea_lifecycle::wait_until(
                    40,
                    "OMAR agent deletion is fenced; waiting for topology termination timed out; retry deletion",
                    || {
                        !contexts.iter().any(|context| {
                            context
                                .runs
                                .lock()
                                .unwrap()
                                .values()
                                .any(|run| run.status.is_active())
                        })
                    },
                )?;
                for context in &contexts {
                    context.agent_token.lock().unwrap().clear();
                    context.chat.lock().unwrap().subscribers.clear();
                    context.panels.lock().unwrap().clear();
                    context.live.lock().unwrap().clear();
                }
                Ok(())
            },
            |survivor| {
                self.workspaces
                    .history
                    .lock()
                    .unwrap()
                    .remove_ea(id, survivor)
            },
        )?;
        self.workspaces
            .contexts
            .lock()
            .unwrap()
            .retain(|_, context| context.ea_id != id);
        Ok(json!(result))
    }

    pub(crate) fn session_runs(&self, ea: Option<EaId>) -> Vec<Value> {
        self.workspaces
            .contexts
            .lock()
            .unwrap()
            .values()
            .filter(|context| ea.is_none_or(|id| id == context.ea_id))
            .flat_map(|context| {
                context
                    .runs
                    .lock()
                    .unwrap()
                    .values()
                    .map(|run| {
                        let mut value = json!(run);
                        value["ea_id"] = json!(context.ea_id);
                        value
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    pub(crate) fn session_start(&self, ea: EaId, body: Value) -> Result<Value> {
        let _ea_admission =
            crate::ea_lifecycle::Admission::acquire(&self.workspaces.settings.omar_dir, ea)?;
        let admission = self.workspaces.presence.lock().unwrap();
        anyhow::ensure!(
            !self.workspaces.shutdown.load(Ordering::SeqCst),
            "runtime is stopping"
        );
        if let Some(refusal) = admission.refusal() {
            bail!("{refusal}");
        }
        let id = self.workspaces.history.lock().unwrap().chat_for_ea(ea)?;
        let context = self.workspaces.get(&id)?;
        let (status, value) = start_run(&context, &serde_json::to_vec(&body)?);
        anyhow::ensure!(status < 400, "{}", value["error"]);
        Ok(value)
    }

    pub(crate) fn session_create_ea(&self, name: &str, command: Option<&str>) -> Result<EaId> {
        // Browser-created chats allocate from this same registry.
        let _selection = self.workspaces.selection.lock().unwrap();
        let root = &self.workspaces.settings.omar_dir;
        let id = crate::ea::register_ea(root, name, None)?;
        if let Some(command) = command {
            crate::manager::write_private_file(
                &crate::ea::ea_state_dir(id, root).join("assistant-command"),
                command.as_bytes(),
            )?;
        }
        Ok(id)
    }

    pub(crate) fn session_start_manager(&self, ea: EaId) -> Result<Value> {
        let _ea_admission =
            crate::ea_lifecycle::Admission::acquire(&self.workspaces.settings.omar_dir, ea)?;
        let _admission = self.workspaces.presence.lock().unwrap();
        anyhow::ensure!(
            !self.workspaces.shutdown.load(Ordering::SeqCst),
            "runtime is stopping"
        );
        let id = self.workspaces.history.lock().unwrap().chat_for_ea(ea)?;
        let context = self.workspaces.get(&id)?;
        let name = crate::ea::ea_manager_session(ea, &context.session_prefix);
        let client = TmuxClient::new("");
        {
            let _operation = context.chat_operation.lock().unwrap();
            let _assistant = context.assistant.wait();
            // A held pane whose process exited is relaunched, like none.
            if !client.session_has_live_pane(&name)? {
                // The OMAR agent's `assistant-command` file is its explicit override
                // (`ea create --agent` writes it); a start honours its current content.
                let command = {
                    let mut current = context.command.lock().unwrap();
                    let chosen = assistant_command(&context.omar_dir, ea, &current);
                    *current = chosen.clone();
                    chosen
                };
                relaunch_ea(&context, &command, false)?;
            }
            context.chat.lock().unwrap().needs_relaunch = false;
        }
        // `ea start` returns once the assistant's delivery socket, if it has
        // one, accepts connections, so a caller can reach it at once. Waited
        // for outside the chat's locks: sends and replies go on.
        client.wait_backend_ready(&name, MANAGER_START_READY_TIMEOUT)?;
        Ok(json!({"session": name, "ea_id":ea}))
    }

    pub(crate) fn session_stop(&self, ea: EaId, selector: &str) -> Result<Value> {
        let contexts = self
            .workspaces
            .contexts
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut matches = Vec::new();
        for context in contexts {
            if context.ea_id != ea {
                continue;
            }
            for run in context.runs.lock().unwrap().values() {
                if run.run_id == selector || (run.team == selector && run.status.holds_team()) {
                    matches.push((context.clone(), run.run_id.clone()));
                }
            }
        }
        anyhow::ensure!(
            matches.len() == 1,
            "run '{selector}' is missing or ambiguous; use its run id"
        );
        let (context, id) = &matches[0];
        let (status, value) = stop_run(context, id);
        anyhow::ensure!(status < 400, "{}", value["error"]);
        Ok(value)
    }

    /// `omar schedule`: an event for a run's physical action.
    pub(crate) fn session_schedule(
        &self,
        ea: EaId,
        selector: &str,
        port: &str,
        text: Option<String>,
    ) -> Result<Value> {
        let (context, id) = self.session_find(ea, selector, |run| run.status.holds_team())?;
        let event = text.map_or(Scheduled::Value(Value::Null), Scheduled::Text);
        let (status, value) = schedule_event(&context, &id, port, event);
        anyhow::ensure!(
            status < 400,
            "{}",
            value["error"].as_str().unwrap_or("refused")
        );
        Ok(value)
    }

    pub(crate) fn session_hard_stop(&self, ea: EaId, selector: &str) -> Result<Value> {
        let (context, id) = self.session_find(ea, selector, |run| run.status.holds_team())?;
        let (status, value) = hard_stop_run(&context, &id);
        anyhow::ensure!(status < 400, "{}", value["error"]);
        Ok(value)
    }

    pub(crate) fn session_pause(&self, ea: EaId, selector: &str) -> Result<Value> {
        let (context, id) = self.session_find(ea, selector, |run| run.status.is_active())?;
        let (status, value) = pause_run(&context, &id);
        anyhow::ensure!(status < 400, "{}", value["error"]);
        Ok(value)
    }

    pub(crate) fn session_resume(&self, ea: EaId, selector: &str) -> Result<Value> {
        let (context, id) =
            self.session_find(ea, selector, |run| run.status == RunStatus::Paused)?;
        if let Some(refusal) = self.workspaces.presence.lock().unwrap().refusal() {
            bail!("{refusal}");
        }
        let (status, value) = resume_run(&context, &id);
        anyhow::ensure!(status < 400, "{}", value["error"]);
        Ok(value)
    }

    pub(crate) fn session_mutate(
        &self,
        ea: EaId,
        selector: &str,
        request: &Value,
    ) -> Result<Value> {
        let (context, id) = self.session_find(ea, selector, |run| {
            matches!(run.status, RunStatus::Running | RunStatus::Paused)
        })?;
        let (status, value) = mutate_run(&context, &id, &serde_json::to_vec(request)?);
        anyhow::ensure!(status < 400, "{}", value["error"]);
        Ok(value)
    }

    pub(crate) fn session_rollback(
        &self,
        ea: EaId,
        selector: &str,
        checkpoint: &str,
    ) -> Result<Value> {
        let (context, id) =
            self.session_find(ea, selector, |run| run.status == RunStatus::Paused)?;
        let body = serde_json::to_vec(&json!({ "checkpoint": checkpoint }))?;
        let (status, value) = rollback_run(&context, &id, &body);
        anyhow::ensure!(status < 400, "{}", value["error"]);
        Ok(value)
    }

    /// The one run a selector names: its id, or a team name when exactly one
    /// of that team's runs is in the state the operation acts on.
    fn session_find(
        &self,
        ea: EaId,
        selector: &str,
        eligible: impl Fn(&RunRecord) -> bool,
    ) -> Result<(Arc<Context_>, String)> {
        let _admission =
            crate::ea_lifecycle::Admission::acquire(&self.workspaces.settings.omar_dir, ea)?;
        // The OMAR agent's chat context is where its parked runs are offered again
        // after a restart; it exists once something asks for the OMAR agent.
        let id = self.workspaces.history.lock().unwrap().chat_for_ea(ea)?;
        self.workspaces.get(&id)?;
        let contexts = self
            .workspaces
            .contexts
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        let mut matches = Vec::new();
        for context in contexts {
            if context.ea_id != ea {
                continue;
            }
            for run in context.runs.lock().unwrap().values() {
                if run.run_id == selector || (run.team == selector && eligible(run)) {
                    matches.push((context.clone(), run.run_id.clone()));
                }
            }
        }
        anyhow::ensure!(
            matches.len() == 1,
            "run '{selector}' is missing or ambiguous; use its run id"
        );
        Ok(matches.remove(0))
    }

    /// Refuse new admissions without touching the admission mutex, which an
    /// in-flight start may hold for tens of seconds; a forced shutdown must
    /// never wait behind it.
    pub(crate) fn session_shutdown_now(&self) {
        self.workspaces.shutdown.store(true, Ordering::SeqCst);
    }

    /// A graceful shutdown parks the session's work rather than ending it:
    /// every active run pauses at its next tag boundary, so the session
    /// restarts later with the runs where they were. A run that cannot pause
    /// (it has not started executing yet) is stopped instead.
    pub(crate) fn session_stopping(&self) -> Result<()> {
        // Admission uses this same mutex when checking shutdown and inserting a run.
        let mut presence = self.workspaces.presence.lock().unwrap();
        presence.stopping = true;
        self.workspaces.shutdown.store(true, Ordering::SeqCst);
        let contexts = self
            .workspaces
            .contexts
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for context in contexts {
            let runs: Vec<RunRecord> = context.runs.lock().unwrap().values().cloned().collect();
            // A pausing run is about to park on its own; asking again would
            // be refused while its pause request waits.
            for run in runs
                .iter()
                .filter(|r| r.status.is_active() && r.status != RunStatus::Pausing)
            {
                let (status, value) = pause_run(&context, &run.run_id);
                if status >= 400 {
                    eprintln!(
                        "run {} ({}) cannot pause for shutdown ({}); stopping it",
                        run.run_id, run.team, value["error"]
                    );
                    crate::deploy::request_stop(&crate::deploy::dir_for(
                        &context.omar_dir,
                        context.ea_id,
                        &run.team,
                    ))?;
                    if let Some(record) = context.runs.lock().unwrap().get_mut(&run.run_id) {
                        if record.status.is_active() {
                            acknowledge_stop(&context, record);
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub(crate) fn session_has_work(&self) -> bool {
        self.session_runs(None).iter().any(|r| {
            matches!(
                r["status"].as_str(),
                Some("starting" | "running" | "stopping" | "pausing")
            )
        })
    }

    pub fn start(
        address: SocketAddr,
        config: &Config,
        omar_dir: &Path,
        ea_id: EaId,
    ) -> Result<Self> {
        // This surface executes arbitrary OMAR programs, so it stays loopback
        // only, matching the diagram server it supervises.
        anyhow::ensure!(
            address.ip().is_loopback(),
            "serve must bind to a loopback address"
        );
        let listener = TcpListener::bind(address)
            .with_context(|| format!("failed to bind serve at {address}"))?;
        let address = listener.local_addr()?;
        let agent_token = Uuid::new_v4().to_string();
        let mut history = History::load_session(omar_dir)?;
        let mut legacy = Vec::new();
        let mut roots = vec![omar_dir.join("ea")];
        if crate::sessions::is_managed() {
            roots.push(crate::sessions::home_root().join("ea"));
        }
        for root in roots {
            if let Ok(entries) = fs::read_dir(root) {
                legacy.extend(
                    entries
                        .flatten()
                        .map(|e| e.path().join("chats.json"))
                        .filter(|p| p.exists()),
                );
            }
        }
        legacy.sort();
        history.import_histories(&legacy)?;
        history.ensure_main()?;
        let has_history = history.active().has_saved_context();
        let conversation_id = history.active_id.clone();
        let main = history.active().main;
        let workspace_ea = match history.active().ea_id {
            Some(id) => id,
            None if !history
                .conversations
                .iter()
                .any(|chat| chat.ea_id == Some(ea_id)) =>
            {
                ea_id
            }
            None => {
                crate::ea::ensure_default_ea(omar_dir)?;
                crate::ea::register_ea(
                    omar_dir,
                    &format!("chat-{conversation_id}"),
                    Some("Mission Control chat"),
                )?
            }
        };
        history.assign_ea(&conversation_id, workspace_ea)?;
        let history = Arc::new(Mutex::new(history));
        let shutdown = Arc::new(AtomicBool::new(false));
        let parked = paused_runs(omar_dir, workspace_ea);
        let latest_parked = parked
            .values()
            .max_by_key(|run| (run.status.holds_team(), run.started_at))
            .map(|run| run.run_id.clone());
        let vault = Arc::new(crate::vault::Holder::new(crate::vault::Vault::at(
            &vault_home(omar_dir),
        )));
        // Where the agents this process starts get the user's own keys.
        crate::credential::use_vault(vault.clone());
        let launch_ea = Arc::new(AtomicBool::new(false));
        let context = Arc::new(Context_ {
            history: history.clone(),
            conversation_id: conversation_id.clone(),
            main,
            launch_ea: launch_ea.clone(),
            omar_dir: omar_dir.to_path_buf(),
            ea_id: workspace_ea,
            session_prefix: config.dashboard.session_prefix.clone(),
            default_workdir: config.agent.default_workdir.clone(),
            health_idle_warning: config.health.idle_warning,
            sandbox: config.sandbox.clone(),
            runs: Arc::new(Mutex::new(parked)),
            panels: Panels::default(),
            live: LiveRuns::default(),
            mutations: Mutex::default(),
            chat: Arc::new(Mutex::new(Chat {
                latest_run: latest_parked,
                subscribers: Vec::new(),
                busy: false,
                needs_context: has_history,
                needs_relaunch: has_history,
                owned: false,
                pending_followup: None,
                announced: BTreeSet::new(),
                watching: false,
                undelivered: 0,
            })),
            agent_token: Mutex::new(agent_token.clone()),
            chat_operation: Mutex::new(()),
            assistant: Turns::default(),
            command: Arc::new(Mutex::new(assistant_command(
                omar_dir,
                workspace_ea,
                &config.agent.default_command,
            ))),
            address,
            shutdown: shutdown.clone(),
            vault: vault.clone(),
        });
        let workspaces = Arc::new(Workspaces {
            history,
            contexts: Mutex::new(BTreeMap::from([(conversation_id, context.clone())])),
            settings: Settings {
                omar_dir: omar_dir.to_path_buf(),
                session_prefix: config.dashboard.session_prefix.clone(),
                default_workdir: config.agent.default_workdir.clone(),
                health_idle_warning: config.health.idle_warning,
                command: config.agent.default_command.clone(),
                address,
                sandbox: config.sandbox.clone(),
            },
            selection: Mutex::new(()),
            editors: Mutex::new(crate::editor::Editors::default()),
            presence: Mutex::new(Presence::default()),
            launch_ea,
            shutdown,
            login: Arc::new(crate::login::Login::new(vault, omar_dir)?),
            key_check: Mutex::new(crate::backend::connection::check_key),
            managed: std::sync::OnceLock::new(),
            public_url: std::sync::OnceLock::new(),
            started: Instant::now(),
        });
        let shared_workspaces = workspaces.clone();
        let vault = workspaces.login.vault().clone();
        listener.set_nonblocking(true)?;
        let running = Arc::new(AtomicBool::new(true));
        let thread_running = running.clone();
        #[cfg(test)]
        let shared = context.clone();
        let thread = thread::spawn(move || {
            while thread_running.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let workspaces = workspaces.clone();
                        thread::spawn(move || {
                            let _ =
                                handle_client(stream, workspaces, Access::Full, Listener::Loopback);
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        if workspaces.shutdown_if_idle() {
                            thread_running.store(false, Ordering::Relaxed);
                            break;
                        }
                        thread::sleep(WINDOW_POLL);
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        let server = Self {
            ea_id: workspace_ea,
            address,
            agent_token,
            main,
            running,
            thread: Some(thread),
            #[cfg(test)]
            context: shared,
            workspaces: shared_workspaces,
            vault,
        };
        // Before this returns, so that everything downstream of "the server
        // started" can rely on the context being there. It names this server,
        // and `attach_ea` — which used to write it — runs after the address is
        // announced, so anything that took the announcement as readiness could
        // read the path before it existed.
        server.write_mcp_context(config, omar_dir, workspace_ea);
        Ok(server)
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub(crate) fn vault(&self) -> &crate::vault::Holder {
        &self.vault
    }

    /// Serve Mission Control read-only on a second address. It may be public:
    /// it answers reads only, so nothing on it needs a credential. It stops
    /// with this server.
    pub fn start_viewer(&self, address: SocketAddr) -> Result<SocketAddr> {
        let listener = TcpListener::bind(address)
            .map_err(|e| crate::tls::bind_error(address, e).context("the view port"))?;
        let address = listener.local_addr()?;
        self.accept(listener, Access::View, Listener::Loopback)?;
        Ok(address)
    }

    /// Serve Mission Control over HTTPS on `listen`, which may be any
    /// address. TLS ends in this process; each connection is handed on,
    /// decrypted, to a loopback listener of its own, whose requests are taken
    /// as HTTPS ones (same-origin means `https://<Host>`). From then on every
    /// request needs a sign-in or the local token, even if the vault goes.
    /// Stops with this server.
    pub fn serve_https(&self, listen: SocketAddr, tls: crate::tls::Source) -> Result<SocketAddr> {
        self.workspaces.login.set_public();
        let inner = TcpListener::bind("127.0.0.1:0")?;
        let inner_address = inner.local_addr()?;
        self.accept(inner, Access::Full, Listener::Https)?;
        crate::tls::serve(listen, inner_address, tls, self.running.clone())
    }

    /// The HTTPS address [`Self::serve_https`] answers at. Once only.
    pub fn set_public_url(&self, url: &str) {
        let _ = self
            .workspaces
            .public_url
            .set(url.trim_end_matches('/').to_string());
    }

    /// Serve Mission Control on the Unix socket `path` (`crate::http_socket`)
    /// until this stops or the returned guard drops.
    ///
    /// Taken like `serve_https`: relayed to a loopback listener of its own, as
    /// HTTPS, since the proxy in front terminates it. Same-origin is then
    /// `https://<Host>` (the proxy passes Host on), so the CSRF and WebSocket
    /// Origin checks hold a page to the proxy's origin and the cookie's
    /// `Secure` holds. Sign-in always: reaching the socket (the proxy's
    /// group) is not being this user.
    pub fn serve_unix(
        &self,
        path: &Path,
        group: Option<&str>,
    ) -> Result<crate::http_socket::HttpSocket> {
        self.workspaces.login.set_public();
        let (listener, socket) = crate::http_socket::HttpSocket::bind(path, group)?;
        let inner = TcpListener::bind("127.0.0.1:0")?;
        let inner_address = inner.local_addr()?;
        self.accept(inner, Access::Full, Listener::Socket)?;
        listener.set_nonblocking(true)?;
        let running = self.running.clone();
        thread::spawn(move || {
            while running.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((client, _)) => {
                        thread::spawn(move || crate::http_socket::relay(client, inner_address));
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        thread::sleep(WINDOW_POLL)
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(socket)
    }

    /// Apply the administrator's policy (`crate::managed`). Once only.
    pub fn manage(&self, managed: crate::managed::Managed) {
        if managed.require_password {
            self.workspaces.login.set_public();
        }
        let _ = self.workspaces.managed.set(managed);
    }

    /// Answer `listener`'s connections, each on a thread, until this stops.
    fn accept(&self, listener: TcpListener, access: Access, kind: Listener) -> Result<()> {
        listener.set_nonblocking(true)?;
        let running = self.running.clone();
        let workspaces = self.workspaces.clone();
        thread::spawn(move || {
            while running.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let workspaces = workspaces.clone();
                        thread::spawn(move || {
                            let _ = handle_client(stream, workspaces, access, kind);
                        });
                    }
                    Err(error)
                        if matches!(
                            error.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                        ) =>
                    {
                        thread::sleep(WINDOW_POLL)
                    }
                    Err(_) => break,
                }
            }
        });
        Ok(())
    }

    /// Record this server in the OMAR agent's MCP context.
    ///
    /// Written whether or not an assistant is launched: it names this server,
    /// so a harness can act as the assistant without an agent process existing.
    fn write_mcp_context(&self, config: &Config, omar_dir: &Path, ea_id: EaId) {
        let context = crate::manager::McpLaunchContext {
            omar_dir: omar_dir.to_path_buf(),
            ea_id,
            session_prefix: config.dashboard.session_prefix.clone(),
            default_command: config.agent.default_command.clone(),
            default_workdir: config.agent.default_workdir.clone(),
            health_idle_warning: config.health.idle_warning,
            agent_name: None,
            tmux_server: std::env::var("OMAR_TMUX_SERVER").ok(),
            topology: None,
            serve: Some(crate::manager::ServeMcpContext {
                endpoint: self.address.to_string(),
                token: self.agent_token.clone(),
                main: self.main,
            }),
        };
        crate::manager::materialize_mcp_context_file(&context);
    }

    /// Launch the OMAR agent with a serve context, so it can converse
    /// with the operator and propose designs.
    ///
    /// The context is baked into the OMAR agent's MCP config at launch, so an already
    /// running OMAR agent cannot gain these tools without being restarted. A saved
    /// Mission Control chat resumes its native conversation with the new MCP
    /// context. An unrelated terminal OMAR agent still requires explicit replacement.
    pub fn attach_ea(
        &self,
        config: &Config,
        omar_dir: &Path,
        _ea_id: EaId,
        restart: bool,
        launch: bool,
    ) -> Result<AttachEa> {
        let _admission = crate::ea_lifecycle::Admission::acquire(omar_dir, self.ea_id)?;
        self.workspaces.launch_ea.store(launch, Ordering::Relaxed);
        let id = self
            .workspaces
            .history
            .lock()
            .unwrap()
            .chat_for_ea(self.ea_id)?;
        let context = &self.workspaces.get(&id)?;
        let _operation = context
            .chat_operation
            .lock()
            .expect("chat operation poisoned");
        let _assistant = context.assistant.wait();
        let ea_id = self.ea_id;
        let name = crate::ea::load_registry(omar_dir)
            .into_iter()
            .find(|ea| ea.id == ea_id)
            .map(|ea| ea.name)
            .unwrap_or_else(|| format!("ea-{ea_id}"));
        let client = TmuxClient::new(crate::ea::ea_prefix(
            ea_id,
            &config.dashboard.session_prefix,
        ));
        // The context was written by `start`, before the address was announced,
        // so an assistant launched here reads one that already names us.
        if !launch {
            return Ok(AttachEa::Attached("(not launched)".to_string()));
        }

        let existing = crate::ea::ea_manager_session(ea_id, &config.dashboard.session_prefix);
        let running = client.has_session(&existing)?;
        if running && !restart && !context.chat.lock().expect("chat poisoned").needs_context {
            return Ok(AttachEa::AlreadyRunningWithoutServe(existing));
        }
        // Checked before a running assistant is stopped for a CLI not there.
        let command = context.command.lock().expect("command poisoned").clone();
        if let Some(reason) = crate::backend::not_installed(&command) {
            context.chat.lock().expect("chat poisoned").needs_relaunch = true;
            return Ok(AttachEa::NotInstalled(reason));
        }
        if running {
            // Not `ensure_session_not_attached`: that resolves through the
            // prefix-filtered session list, and the manager session is named
            // `<prefix>ea-<id>`, which never matches the agent prefix. Kill it
            // directly, as `ensure_manager_session` itself does.
            stop_assistant(context)?;
        }
        context.chat.lock().expect("chat poisoned").owned = true;
        let left = left_waiting(context, false);
        let (session, _) = crate::manager::ensure_manager_session(
            &client,
            &command,
            ea_id,
            &name,
            omar_dir,
            &config.dashboard.session_prefix,
            &crate::manager::ManagerRuntimeOptions {
                default_workdir: config.agent.default_workdir.clone(),
                health_idle_warning: config.health.idle_warning,
                serve: Some(crate::manager::ServeMcpContext {
                    endpoint: self.address.to_string(),
                    token: self.agent_token.clone(),
                    main: context.main,
                }),
            },
        )?;
        // `omar up` fails with the reason if the assistant dies at startup.
        // No client can connect yet, so holding the chat's locks costs none.
        if let Err(error) = client.wait_backend_ready(&session, MANAGER_START_READY_TIMEOUT) {
            // It took them up all the same, so the next launch will not know.
            report_dropped(context, left.1);
            return Err(error);
        }
        {
            let mut chat = context.chat.lock().expect("chat poisoned");
            chat.needs_relaunch = false;
        }
        took_up(context, &session, left);
        match self.verify_ea_context(omar_dir, ea_id) {
            Ok(()) => {
                recovery::revisit(context);
                Ok(AttachEa::Attached(session))
            }
            Err(reason) => Ok(AttachEa::LaunchedWithoutServe {
                session,
                reason: reason.to_string(),
            }),
        }
    }

    /// Read back what the OMAR agent's MCP sidecar will actually load.
    ///
    /// A stale `omar` on PATH writes a context without this field and exposes
    /// no operator tools, and nothing downstream notices: the OMAR agent simply answers
    /// where no one is looking. Catch it at startup instead.
    fn verify_ea_context(&self, omar_dir: &Path, ea_id: EaId) -> Result<()> {
        let path = crate::manager::ea_mcp_context_path(omar_dir, ea_id);
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("no MCP context at {}", path.display()))?;
        let context: Value = serde_json::from_str(&raw).context("MCP context is not valid JSON")?;
        match context.get("serve").and_then(|serve| serve.get("token")) {
            Some(Value::String(token)) if *token == self.agent_token => Ok(()),
            Some(_) => anyhow::bail!("{} carries a different server's token", path.display()),
            None => anyhow::bail!(
                "{} has no serve context; the `omar` that launched the agent is \
                 older than this one",
                path.display()
            ),
        }
    }
}

impl Drop for Serve {
    fn drop(&mut self) {
        self.workspaces.shutdown.store(true, Ordering::SeqCst);
        self.workspaces
            .editors
            .lock()
            .expect("editors poisoned")
            .stop_all();
        self.running.store(false, Ordering::Relaxed);
        let _ = TcpStream::connect(self.address);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Reopening the launcher should reuse a live runtime, not replace its runs.
#[cfg(test)]
pub fn is_running(address: SocketAddr) -> bool {
    let Ok(mut stream) = TcpStream::connect_timeout(&address, Duration::from_millis(300)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_secs(1)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    if write!(
        stream,
        "GET /health HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )
    .is_err()
    {
        return false;
    }
    let mut response = String::new();
    if stream.take(8192).read_to_string(&mut response).is_err() {
        return false;
    }
    response
        .split_once("\r\n\r\n")
        .and_then(|(_, body)| serde_json::from_str::<Value>(body).ok())
        .is_some_and(|body| {
            body["status"] == "ok" && body["protocol_version"] == SERVE_PROTOCOL_VERSION
        })
}

/// An artifact's name and bytes, for `GET /v1/workspaces/<id>/raw?path=…`
/// (`&snapshot=<id>` for a saved version). Only this chat's workspaces.
fn workspace_file(context: &Context_, id: &str, query: &str) -> Result<(String, Vec<u8>)> {
    let root = &context.omar_dir;
    let ws = crate::workspace::Workspace::load(root, id)?;
    anyhow::ensure!(
        ws.ea_id == context.ea_id,
        "workspace belongs to another chat"
    );
    let selection = crate::artifacts::Selection {
        path: query_value(query, "path").unwrap_or_default(),
        snapshot: query_value(query, "snapshot").filter(|snapshot| !snapshot.is_empty()),
    };
    let bytes = crate::artifacts::raw(&ws, root, &selection, MAX_FILE_BYTES)?;
    let name = Path::new(&selection.path)
        .file_name()
        .context("select a file")?
        .to_string_lossy()
        .into_owned();
    Ok((name, bytes))
}

fn workspace_request(
    workspaces: &Workspaces,
    context: &Context_,
    method: &str,
    path: &str,
    body: &[u8],
) -> Result<Value> {
    let root = &context.omar_dir;
    if method == "GET" && path == "/v1/workspaces" {
        return Ok(json!({"workspaces": crate::workspace::list(root, context.ea_id)?}));
    }
    if method == "POST" && path == "/v1/workspaces/workflow" {
        let _operation = context
            .chat_operation
            .lock()
            .expect("chat operation poisoned");
        let request: CheckRequest = serde_json::from_slice(body)?;
        let key = format!(
            "workflow:{}",
            crate::checkpoint::sha256(&serde_json::to_vec(
                &json!({"program": request.program, "files": request.files})
            )?)
        );
        if let Some(ws) = crate::workspace::list(root, context.ea_id)?
            .into_iter()
            .find(|ws| ws.deployment_id == key)
        {
            return Ok(json!({"workspace": ws}));
        }
        let staged = stage_program(&request.program, None, &request.files)
            .map_err(|(_, error)| anyhow::anyhow!("{error}"))?;
        let ws = crate::workspace::Workspace::create(root, context.ea_id, &key, "Workflow", None)?;
        let result = (|| -> Result<()> {
            fs::write(ws.worktree(root).join("program.omar"), &request.program)?;
            stage_files(&ws.worktree(root), "program.omar", &request.files)
                .map_err(anyhow::Error::msg)?;
            ws.snapshot(root, "Workflow files")?;
            Ok(())
        })();
        let _ = staged.finish(Ok(()));
        if let Err(error) = result {
            let _ = ws.remove(root);
            return Err(error);
        }
        return Ok(json!({"workspace": ws}));
    }
    // A program's proved properties as Lean files, to open in the editor and
    // work on interactively. Only Lean's own files go in; nothing here runs.
    if method == "POST" && path == "/v1/workspaces/properties" {
        #[derive(Deserialize)]
        struct ProofFile {
            name: String,
            source: String,
        }
        #[derive(Deserialize)]
        struct ProofWorkspace {
            properties: Vec<ProofFile>,
        }
        let request: ProofWorkspace = serde_json::from_slice(body)?;
        anyhow::ensure!(!request.properties.is_empty(), "no properties to open");
        for file in &request.properties {
            anyhow::ensure!(
                !file.name.is_empty()
                    && file
                        .name
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '_'),
                "'{}' is not a property name",
                file.name
            );
        }
        let key = format!("properties:{}", crate::checkpoint::sha256(body));
        if let Some(ws) = crate::workspace::list(root, context.ea_id)?
            .into_iter()
            .find(|ws| ws.deployment_id == key)
        {
            return Ok(json!({"workspace": ws}));
        }
        let ws =
            crate::workspace::Workspace::create(root, context.ea_id, &key, "Properties", None)?;
        let result = (|| -> Result<()> {
            let tree = ws.worktree(root);
            fs::write(
                tree.join("lean-toolchain"),
                crate::properties::LEAN_TOOLCHAIN,
            )?;
            for file in &request.properties {
                fs::write(tree.join(format!("{}.lean", file.name)), &file.source)?;
            }
            ws.snapshot(root, "Properties as proved")?;
            Ok(())
        })();
        if let Err(error) = result {
            let _ = ws.remove(root);
            return Err(error);
        }
        return Ok(json!({"workspace": ws}));
    }
    let rest = path
        .strip_prefix("/v1/workspaces/")
        .context("unknown workspace route")?;
    let (id, action) = rest.split_once('/').unwrap_or((rest, ""));
    let ws = crate::workspace::Workspace::load(root, id)?;
    anyhow::ensure!(
        ws.ea_id == context.ea_id,
        "workspace belongs to another chat"
    );
    if method == "GET" && action == "workflow" {
        anyhow::ensure!(
            ws.deployment_id.starts_with("workflow:"),
            "not a workflow workspace"
        );
        let mut files = BTreeMap::new();
        let mut pending = vec![String::new()];
        let mut bytes = 0usize;
        let mut entries_seen = 0usize;
        while let Some(path) = pending.pop() {
            let listing = crate::artifacts::browse(
                &ws,
                root,
                &crate::artifacts::Selection {
                    path: path.clone(),
                    snapshot: None,
                },
            )?;
            anyhow::ensure!(listing["truncated"] != true, "too many workflow files");
            for entry in listing["entries"].as_array().context("invalid listing")? {
                let name = entry["name"].as_str().context("invalid file name")?;
                let file = if path.is_empty() {
                    name.to_string()
                } else {
                    format!("{path}/{name}")
                };
                entries_seen += 1;
                anyhow::ensure!(entries_seen <= 2000, "too many workflow files");
                match entry["kind"].as_str() {
                    Some("directory") => pending.push(file),
                    Some("file") => {
                        let preview = crate::artifacts::preview(
                            &ws,
                            root,
                            &crate::artifacts::Selection {
                                path: file.clone(),
                                snapshot: None,
                            },
                        )?;
                        anyhow::ensure!(
                            preview["kind"] == "text",
                            "workflow file {file} must be text under 512 KiB"
                        );
                        let text = preview["text"]
                            .as_str()
                            .context("invalid file contents")?
                            .to_string();
                        bytes += text.len();
                        anyhow::ensure!(bytes <= 4 * 1024 * 1024, "workflow exceeds 4 MiB");
                        files.insert(file, text);
                    }
                    _ => bail!("workflow contains unsupported file {file}"),
                }
            }
        }
        let program = files
            .remove("program.omar")
            .context("program.omar is missing")?;
        return Ok(json!({"program": program, "files": files}));
    }
    if method == "GET" && action.is_empty() {
        return Ok(
            json!({"workspace":ws, "worktree":ws.worktree(root), "snapshots":ws.snapshots(root)?}),
        );
    }
    anyhow::ensure!(method == "POST", "unsupported workspace operation");
    match action {
        "browse" | "preview" => {
            let selection = serde_json::from_slice::<crate::artifacts::Selection>(body)?;
            if action == "browse" {
                crate::artifacts::browse(&ws, root, &selection)
            } else {
                crate::artifacts::preview(&ws, root, &selection)
            }
        }
        "restore" => {
            let selection = serde_json::from_slice::<crate::artifacts::Selection>(body)?;
            let restored = ws.restore(
                root,
                selection
                    .snapshot
                    .as_deref()
                    .context("select a snapshot to restore")?,
            )?;
            Ok(json!({"workspace":restored}))
        }
        "editor" => {
            let presence = workspaces.presence.lock().expect("presence poisoned");
            anyhow::ensure!(!presence.stopping, "runtime is shutting down");
            let url = workspaces
                .editors
                .lock()
                .expect("editors poisoned")
                .open(root, &ws)?;
            Ok(json!({"url":url}))
        }
        "editor/stop" => {
            workspaces
                .editors
                .lock()
                .expect("editors poisoned")
                .stop(id);
            Ok(json!({"stopped":true}))
        }
        _ => bail!("unknown workspace operation"),
    }
}

/// Where the vault lives: `~/.omar`, shared by every session. Unit tests keep
/// theirs in the test's own directory, so a developer's vault never turns on
/// the login for them.
fn vault_home(omar_dir: &Path) -> PathBuf {
    if cfg!(test) {
        omar_dir.to_path_buf()
    } else {
        crate::sessions::home_root()
    }
}

fn handle_client(
    mut stream: TcpStream,
    workspaces: Arc<Workspaces>,
    access: Access,
    listener: Listener,
) -> Result<()> {
    let mut access = access;
    let https = listener != Listener::Loopback;
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let mut path = parts.next().unwrap_or("").to_string();

    let mut content_length = 0usize;
    let mut attachment_extension = String::new();
    let mut host = None;
    let mut origin = None;
    let mut origin_header = None;
    let mut websocket_key = None;
    let mut if_none_match = None;
    // Credentials: the login cookie, or the local token. Taken from the
    // original line, as they are case-sensitive.
    let mut cookie = None;
    let mut bearer = None;
    // `Authorization: OMAR-View <local token>`: the read-only view, with what
    // the public view port leaves out. A scheme of its own, so a build that
    // predates it finds no credential rather than full access.
    let mut view_token = None;
    let cookie_name = format!("{COOKIE}_{}", workspaces.settings.address.port());
    let hook = access == Access::Full && path.starts_with(crate::webhooks::PATH);
    let mut hook_headers = hooks::Headers::default();
    let mut hook_length = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if hook {
            hook_headers.push(&line);
        }
        let lower = line.to_ascii_lowercase();
        if let Some(value) = lower.strip_prefix("x-attachment-extension:") {
            attachment_extension = value.trim().to_owned();
        }
        if let Some(value) = lower.strip_prefix("host:") {
            host = Some(value.trim().to_owned());
        }
        if let Some(value) = line
            .split_once(':')
            .filter(|(name, _)| name.eq_ignore_ascii_case("if-none-match"))
        {
            if_none_match = Some(value.1.trim().to_owned());
        }
        if let Some(value) = lower.strip_prefix("content-length:") {
            content_length = value.trim().parse().unwrap_or(0);
            hook_length = value.trim().parse().ok();
        }
        // Loopback binding does not stop a page the operator visits from
        // calling this, so only loopback origins are granted CORS.
        if let Some(value) = lower.strip_prefix("origin:") {
            origin_header = Some(value.trim().to_string());
            origin = crate::diagram::allowed_origin(Some(value));
        }
        // Header names are case-insensitive but the key's base64 is not, so it
        // is taken from the original line rather than the lowercased copy.
        if lower.starts_with("sec-websocket-key:") {
            websocket_key = line
                .split_once(':')
                .map(|(_, value)| value.trim().to_string());
        }
        if lower.starts_with("cookie:") {
            cookie = line.split_once(':').and_then(|(_, value)| {
                value.split(';').find_map(|pair| {
                    let (key, value) = pair.trim().split_once('=')?;
                    (key == cookie_name).then(|| Zeroizing::new(value.to_string()))
                })
            });
        }
        if lower.starts_with("authorization: bearer ") {
            bearer = Some(Zeroizing::new(
                line["authorization: bearer ".len()..].trim().to_string(),
            ));
        }
        if let Some((_, value)) = line
            .split_once(':')
            .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
        {
            let value = value.trim();
            let (scheme, token) = value
                .split_once(|c: char| c.is_ascii_whitespace())
                .unwrap_or((value, ""));
            if scheme.eq_ignore_ascii_case("omar-view") {
                view_token = Some(Zeroizing::new(token.trim().to_string()));
            }
        }
    }
    // Before anything a sign-in or a body gets: a delivery is let in by its
    // own secret, and gets nothing but its answer.
    if hook {
        let (status, answer) = hooks::deliver(
            &workspaces,
            &method,
            &path,
            &hook_headers,
            hook_length,
            &mut reader,
        )?;
        return write_json(&mut stream, status, &answer, None);
    }
    // Over HTTPS the page's own origin is the one it was served from; the
    // certificate already ties that name to this server.
    if https {
        origin = origin_header.clone().filter(|value| {
            host.as_ref()
                .is_some_and(|host| *value == format!("https://{host}"))
        });
    }
    let origin = origin.as_deref();
    // A browser always sends Origin on a POST: it must be this page's (or,
    // on loopback, another loopback page's, as for CORS).
    let same_origin = origin_header.is_none() || origin.is_some();

    let limit = if path.ends_with(ATTACHMENT_ROUTE) {
        MAX_ATTACHMENT_BYTES
    } else {
        MAX_BODY_BYTES
    };
    if content_length > limit {
        return write_json(
            &mut stream,
            413,
            &json!({"error": "request too large"}),
            origin,
        );
    }
    let mut raw_body = vec![0; content_length];
    reader.read_exact(&mut raw_body)?;
    // Before anything that grants access: whatever else the request carries,
    // it gets the view or nothing.
    let mut credentialed = false;
    if let Some(token) = view_token.filter(|_| access == Access::Full) {
        if !workspaces.login.is_local(&token) {
            return write_json(&mut stream, 401, &json!({"error": "sign in"}), origin);
        }
        access = Access::View;
        credentialed = true;
    }
    let admin_route = path.split('?').next().unwrap_or("");
    if admin::is_admin(admin_route) {
        let login = &workspaces.login;
        let signed_in = bearer.as_deref().is_some_and(|token| login.is_local(token))
            || cookie.as_deref().is_some_and(|token| login.resolve(token));
        return admin::handle(
            &mut stream,
            &workspaces,
            access,
            listener,
            &method,
            &path,
            signed_in,
        );
    }
    if access == Access::Full {
        if let Some(route) = path.strip_prefix("/auth/") {
            // May hold the password: wiped on drop.
            let body = Zeroizing::new(raw_body);
            return auth(
                &mut stream,
                &workspaces.login,
                workspaces.managed().notice.as_deref(),
                &method,
                route,
                &body,
                cookie.as_deref().map(String::as_str),
                &cookie_name,
                same_origin,
            );
        }
        let login = &workspaces.login;
        let route = path.split('?').next().unwrap_or("");
        // Open to all: the page itself (which shows the login screen), the
        // health check, CORS preflight, and the assistant's own endpoints,
        // which check its token in the body.
        let open = method == "OPTIONS"
            || route == "/health"
            || (method == "GET"
                && !route.starts_with("/v1/")
                && !route.starts_with("/chats/")
                && crate::web_assets::lookup(route).is_some())
            || is_agent_route(route);
        if !open
            && login.required()
            && !bearer.as_deref().is_some_and(|token| login.is_local(token))
            && !cookie.as_deref().is_some_and(|token| login.resolve(token))
        {
            return write_json(&mut stream, 401, &json!({"error": "sign in"}), origin);
        }
        // The vault is the session's, not a chat's: a chat-scoped page
        // (`/chats/<id>/v1/secrets`) reaches the same one.
        let unscoped = route
            .strip_prefix("/chats/")
            .and_then(|rest| rest.find('/').map(|at| &rest[at..]))
            .unwrap_or(route);
        if let Some(rest) = unscoped
            .strip_prefix("/v1/secrets")
            .filter(|rest| rest.is_empty() || rest.starts_with('/'))
        {
            if method == "POST" && !same_origin {
                return write_json(&mut stream, 403, &json!({"error": "origin rejected"}), None);
            }
            // Holds values and passwords: wiped on drop.
            let body = Zeroizing::new(raw_body);
            let check = *workspaces.key_check.lock().unwrap();
            return match crate::vault::web::handle(
                login,
                &method,
                rest,
                &body,
                || saved_workflows(&workspaces),
                &workspaces.address(),
                check,
            ) {
                crate::vault::web::Reply::Json(status, value) => {
                    write_json(&mut stream, status, &value, origin)
                }
                crate::vault::web::Reply::SignedIn(value, token) => write_json_with(
                    &mut stream,
                    200,
                    &value,
                    origin,
                    &login_cookie(&cookie_name, &token),
                ),
            };
        }
    }
    let scoped_id = if let Some(rest) = path.strip_prefix("/chats/") {
        let Some((id, route)) = rest.split_once('/') else {
            return write_json(&mut stream, 404, &json!({"error": "not found"}), origin);
        };
        let id = id.to_string();
        path = format!("/{route}");
        Some(id)
    } else {
        None
    };
    if access == Access::View {
        if let Some(reason) = view_refusal(&method, &path, credentialed) {
            return write_json(&mut stream, 403, &json!({"error": reason}), None);
        }
        // Only the credentialed view gets here with it, and only to list.
        if path.split('?').next() == Some("/v1/secrets") {
            let check = *workspaces.key_check.lock().unwrap();
            let crate::vault::web::Reply::Json(status, value) = crate::vault::web::handle(
                &workspaces.login,
                "GET",
                "",
                &[],
                || saved_workflows(&workspaces),
                &workspaces.address(),
                check,
            ) else {
                unreachable!("listing signs nobody in");
            };
            return write_json(&mut stream, status, &value, origin);
        }
    }
    let context = if is_agent_route(&path) {
        let body: Value = match serde_json::from_slice(&raw_body) {
            Ok(body) => body,
            Err(error) => {
                return write_json(
                    &mut stream,
                    400,
                    &json!({"error": error.to_string()}),
                    origin,
                )
            }
        };
        let contexts = workspaces.contexts.lock().expect("workspaces poisoned");
        let found = contexts
            .values()
            .find(|context| {
                body.get("token").and_then(Value::as_str)
                    == Some(context.agent_token.lock().expect("token poisoned").as_str())
            })
            .cloned();
        match found {
            Some(context)
                if scoped_id
                    .as_ref()
                    .is_none_or(|id| id == &context.conversation_id) =>
            {
                context
            }
            _ => return write_json(&mut stream, 403, &json!({"error": "forbidden"}), origin),
        }
    } else {
        let id = scoped_id.unwrap_or_else(|| {
            workspaces
                .history
                .lock()
                .expect("history poisoned")
                .active_id
                .clone()
        });
        let context = match access {
            Access::Full => workspaces.get(&id),
            Access::View => workspaces.get_for_view(&id),
        };
        match context {
            Ok(context) => context,
            Err(error) => {
                return write_json(
                    &mut stream,
                    404,
                    &json!({"error": error.to_string()}),
                    origin,
                )
            }
        }
    };

    let admission = match context.admit() {
        Ok(admission) => admission,
        Err(error) => {
            return write_json(
                &mut stream,
                410,
                &json!({"error":error.to_string()}),
                origin,
            )
        }
    };

    // History mutations and uploads apply the same origin checks as
    // workspace editing before accepting a simple cross-site POST.
    if method == "POST"
        && (path == ATTACHMENT_ROUTE
            || path.starts_with("/v1/chats/")
                && ["/remove", "/archive", "/restore", "/delete"]
                    .iter()
                    .any(|action| path.ends_with(action)))
    {
        let local_hosts = [
            context.address.to_string(),
            format!("localhost:{}", context.address.port()),
        ];
        if !(https || host.as_ref().is_some_and(|h| local_hosts.contains(h))) || !same_origin {
            return write_json(&mut stream, 403, &json!({"error":"origin rejected"}), None);
        }
    }

    if path == "/v1/memory"
        || path == "/v1/workflow"
        || path == "/v1/workspaces"
        || path.starts_with("/v1/workspaces/")
    {
        // Workspace reads expose host files; editor launch grants shell access.
        // Reject cross-site requests, including simple POSTs, rather than only
        // withholding CORS headers after executing the operation. The view
        // port is public by design and answers its own Host; it gets here
        // only to read the workflow (`view_refusal` already turned the rest away).
        let local_hosts = [
            context.address.to_string(),
            format!("localhost:{}", context.address.port()),
        ];
        if access == Access::Full
            && (!(https || host.as_ref().is_some_and(|h| local_hosts.contains(h))) || !same_origin)
        {
            return write_json(&mut stream, 403, &json!({"error":"origin rejected"}), None);
        }
        if method == "OPTIONS" {
            return write_json(&mut stream, 204, &Value::Null, origin);
        }
        if path == "/v1/memory" {
            if access != Access::Full || method != "POST" {
                return write_json(
                    &mut stream,
                    403,
                    &json!({"error":"full operator access required"}),
                    origin,
                );
            }
            let Ok(body) = serde_json::from_slice::<Value>(&raw_body) else {
                return write_json(
                    &mut stream,
                    400,
                    &json!({"error":"invalid memory request"}),
                    origin,
                );
            };
            if crate::knowledge::authenticated(
                &context.omar_dir,
                body["key"].as_str().unwrap_or(""),
            )
            .is_err()
            {
                return write_json(
                    &mut stream,
                    403,
                    &json!({"error":"operator key required"}),
                    origin,
                );
            }
            let result = serde_json::from_value(body["request"].clone())
                .map_err(anyhow::Error::from)
                .and_then(|action| {
                    crate::knowledge::operator(&context.omar_dir, context.ea_id, action)
                });
            let (status, value) = match result {
                Ok(value) => (200, value),
                Err(error) => (400, json!({"error":error.to_string()})),
            };
            return write_json(&mut stream, status, &value, origin);
        }
        if path == "/v1/workflow" {
            let _operation = (method == "POST").then(|| {
                context
                    .chat_operation
                    .lock()
                    .expect("chat operation poisoned")
            });
            let mut history = context.history.lock().expect("history poisoned");
            let (status, body) = match method.as_str() {
                "GET" => (
                    200,
                    json!(history.conversation(&context.conversation_id).workspace),
                ),
                "POST" => {
                    match serde_json::from_slice::<crate::chat_history::WorkflowUpdate>(&raw_body) {
                        Ok(update) => {
                            match history.save_workspace(&context.conversation_id, update) {
                                Ok(saved) => (200, json!(saved)),
                                Err(error) => (409, json!({"error": error.to_string()})),
                            }
                        }
                        Err(error) => (400, json!({"error": error.to_string()})),
                    }
                }
                _ => (405, json!({"error": "method not allowed"})),
            };
            drop(history);
            if method == "POST" && status == 200 {
                context.chat.lock().expect("chat poisoned").needs_context = true;
            }
            return write_json(&mut stream, status, &body, origin);
        }
        // A whole artifact, to save or open, answered as bytes.
        if let Some((id, query)) = (method == "GET")
            .then(|| path.strip_prefix("/v1/workspaces/")?.split_once("/raw?"))
            .flatten()
        {
            return match workspace_file(&context, id, query) {
                Ok((name, bytes)) => write_file(
                    &mut stream,
                    &name,
                    query_value(query, "download").is_some(),
                    "no-store",
                    &bytes,
                    origin,
                ),
                Err(error) => write_json(
                    &mut stream,
                    400,
                    &json!({"error":format!("{error:#}")}),
                    origin,
                ),
            };
        }
        let response = workspace_request(&workspaces, &context, &method, &path, &raw_body);
        let (status, body) = match response {
            Ok(body) => (200, body),
            Err(error) => (400, json!({"error":format!("{error:#}")})),
        };
        return write_json(&mut stream, status, &body, origin);
    }

    // Geometry is only a terminal handshake parameter; leave other API paths
    // and their routing unchanged.
    let (terminal_path, terminal_query) = path.split_once('?').unwrap_or((&path, ""));
    // A terminal is the one endpoint where a wrong answer hands an attacker a
    // shell, and CORS does not apply to WebSockets: the browser opens the
    // socket regardless and only the server can refuse it.
    if method == "GET"
        && terminal_path.starts_with(TERMINAL_PREFIX)
        && terminal_path.ends_with(TERMINAL_SUFFIX)
    {
        let agent = terminal_path
            .trim_start_matches(TERMINAL_PREFIX)
            .trim_end_matches(TERMINAL_SUFFIX)
            .to_string();
        let session = format!(
            "{}{}",
            crate::ea::ea_prefix(context.ea_id, &context.session_prefix),
            crate::tmux::flatten_agent_name(&agent)
        );
        drop(admission);
        return attach_terminal(
            stream,
            &session,
            websocket_key.as_deref(),
            same_origin,
            terminal_query,
            access,
            credentialed,
        );
    }
    // A backend's sign-in, started by `POST /v1/backends/<name>/connect`.
    if method == "GET"
        && terminal_path.starts_with(CONNECT_PREFIX)
        && terminal_path.ends_with(TERMINAL_SUFFIX)
    {
        let name = terminal_path
            .trim_start_matches(CONNECT_PREFIX)
            .trim_end_matches(TERMINAL_SUFFIX);
        let Some(backend) = connectable(name) else {
            return write_json(
                &mut stream,
                404,
                &json!({"error": format!("'{name}' is not an assistant backend")}),
                origin_header.as_deref(),
            );
        };
        let session = connect_session(&context, backend);
        drop(admission);
        return attach_terminal(
            stream,
            &session,
            websocket_key.as_deref(),
            same_origin,
            terminal_query,
            access,
            credentialed,
        );
    }
    // The assistant is not one of the agents: its session is named
    // `<base>ea-<id>` rather than `<base><id>-<name>`, so no agent name
    // reaches it and it needs a route of its own.
    if method == "GET" && terminal_path == "/v1/agent/terminal" {
        if context
            .chat
            .lock()
            .expect("serve chat poisoned")
            .needs_relaunch
        {
            return write_json(
                &mut stream,
                409,
                &json!({"error": "Send a message to resume this chat's assistant terminal."}),
                origin_header.as_deref(),
            );
        }
        let session = crate::ea::ea_manager_session(context.ea_id, &context.session_prefix);
        drop(admission);
        return attach_terminal(
            stream,
            &session,
            websocket_key.as_deref(),
            same_origin,
            terminal_query,
            access,
            credentialed,
        );
    }

    if method == "OPTIONS" {
        return write_json(&mut stream, 204, &Value::Null, origin);
    }

    // Anything that is not the API is Mission Control, when this binary was
    // built with it. Matched after every `/v1` route, so the bundle can never
    // shadow one, and only for GET: the API owns the verbs.
    if method == "GET" && !path.starts_with("/v1/") && path != "/health" {
        if let Some(asset) = crate::web_assets::lookup(&path) {
            return write_asset(&mut stream, asset, if_none_match.as_deref());
        }
    }

    // A viewer watches without counting as an operator window, and without
    // waking the assistant the way an operator's arrival does.
    let (route, query) = path.split_once('?').unwrap_or((path.as_str(), ""));
    // `?tail=N` replays only the newest N messages; older ones are paged in
    // from `/v1/chat/messages` as the operator scrolls up.
    let tail = query_value(query, "tail").and_then(|tail| tail.parse::<usize>().ok());
    // `?after=<sequence>`: a reconnect, which replays every message after the
    // last one it holds rather than only the tail.
    let after = query_value(query, "after").and_then(|after| after.parse::<u64>().ok());
    // `agent=1`, or `agent_after=<seq>` to resume: the stream carries the
    // assistant's own events too, so a tab holds one connection, not two.
    let follow = match query_value(query, "agent_after").and_then(|after| after.parse().ok()) {
        Some(after) => Some(Some(after)),
        None => query_value(query, "agent")
            .filter(|v| v == "1")
            .map(|_| None),
    };
    if access == Access::View && method == "GET" && route == "/v1/chat/events" {
        return stream_chat(stream, &context, None, admission, tail, after, follow);
    }
    // Streams for as long as the operator keeps Mission Control open.
    if method == "GET" && route == "/v1/chat/events" {
        {
            workspaces
                .presence
                .lock()
                .expect("presence poisoned")
                .connect()?;
        }
        let _connection = WindowConnection(workspaces.clone());
        if workspaces.launch_ea.load(Ordering::Relaxed) {
            let context = context.clone();
            thread::spawn(move || {
                // Not the operation lock: a send published meanwhile is shown
                // at once and delivered once this start is done.
                let _assistant = context.assistant.wait();
                let Ok(_admission) = context.admit() else {
                    return;
                };
                if context.chat.lock().expect("chat poisoned").needs_relaunch {
                    let command = context.command.lock().expect("command poisoned").clone();
                    match relaunch_ea(&context, &command, false) {
                        Ok(_) => {
                            context.chat.lock().expect("chat poisoned").needs_relaunch = false;
                            recovery::revisit(&context);
                        }
                        Err(error) => eprintln!("Could not resume assistant: {error:#}"),
                    }
                }
            });
        }
        return stream_chat(stream, &context, origin, admission, tail, after, follow);
    }

    if method == "GET" {
        if let Some((run_id, upstream)) = path
            .strip_prefix("/v1/runs/")
            .and_then(|rest| rest.split_once(DIAGRAM_RELAY))
            .filter(|(_, upstream)| matches!(*upstream, "/v1/diagram" | "/v1/events"))
        {
            let address = context
                .runs
                .lock()
                .expect("serve runs poisoned")
                .get(run_id)
                .and_then(|record| record.diagram_address.clone());
            return match address {
                Some(address) => relay_diagram(stream, &address, upstream),
                None => write_json(
                    &mut stream,
                    404,
                    &json!({"error": "no live diagram"}),
                    origin,
                ),
            };
        }
    }

    // A file attached earlier, shown in the transcript. Answered here
    // because it is bytes, not JSON.
    if method == "GET" {
        if let Some(name) = path
            .split_once('?')
            .map_or(path.as_str(), |(route, _)| route)
            .strip_prefix(ATTACHMENT_ROUTE)
            .and_then(|rest| rest.strip_prefix('/'))
        {
            return match attachment_file(&context, name) {
                Some((file, content_type)) => match fs::read(file) {
                    Ok(bytes) => write_attachment(&mut stream, content_type, &bytes, origin),
                    Err(_) => write_json(&mut stream, 404, &json!({"error": "not found"}), origin),
                },
                None => write_json(&mut stream, 404, &json!({"error": "not found"}), origin),
            };
        }
    }

    // A file the assistant attached to a reply; `?download=1` saves it rather
    // than opening it. Held to the Host and origin rules of workspace reads.
    if method == "GET" {
        let (route, query) = path.split_once('?').unwrap_or((path.as_str(), ""));
        if let Some(id) = route
            .strip_prefix(CHAT_FILE_ROUTE)
            .and_then(|rest| rest.strip_prefix('/'))
        {
            let local_hosts = [
                context.address.to_string(),
                format!("localhost:{}", context.address.port()),
            ];
            if access == Access::Full
                && (!(https || host.as_ref().is_some_and(|h| local_hosts.contains(h)))
                    || !same_origin)
            {
                return write_json(&mut stream, 403, &json!({"error":"origin rejected"}), None);
            }
            return match chat_file(&context, id)
                .and_then(|(file, name)| Some((fs::read(file).ok()?, name)))
            {
                Some((bytes, name)) => write_file(
                    &mut stream,
                    &name,
                    query_value(query, "download").is_some(),
                    "private, max-age=31536000, immutable",
                    &bytes,
                    origin,
                ),
                None => write_json(&mut stream, 404, &json!({"error": "not found"}), origin),
            };
        }
    }

    let read_body = |_length: usize| -> Result<Vec<u8>> { Ok(raw_body.clone()) };

    if content_length > MAX_BODY_BYTES && (path.starts_with("/v1/chats") || is_agent_route(&path)) {
        return write_json(
            &mut stream,
            413,
            &json!({"error": "request too large"}),
            origin,
        );
    }

    // An agent's event log and its controls: `/v1/agent/<op>` for the
    // chat's assistant, `/v1/agents/<name>/<op>` for an agent the terminal
    // route reaches the same way.
    if let Some((agent, op)) = agent_route(route) {
        let session = agent_session(&context, agent);
        match (method.as_str(), op) {
            ("GET", "events") => {
                let log = crate::backend::events::log_path(&context.omar_dir, &session);
                return write_json(
                    &mut stream,
                    200,
                    &crate::agent_stream::history(&log, query),
                    origin,
                );
            }
            ("GET", "events/stream") => {
                let log = crate::backend::events::log_path(&context.omar_dir, &session);
                let after = query_value(query, "after").and_then(|after| after.parse().ok());
                drop(admission);
                return crate::agent_stream::stream(
                    stream,
                    &log,
                    after,
                    &crate::diagram::cors_origin_header(origin),
                );
            }
            ("POST", "message" | "interrupt" | "approval") => {
                if !same_origin {
                    return write_json(
                        &mut stream,
                        403,
                        &json!({"error": "origin refused"}),
                        origin,
                    );
                }
                let body: Value = serde_json::from_slice(&raw_body).unwrap_or(Value::Null);
                let reply = crate::agent_stream::request(op, &body).and_then(|request| {
                    let socket = agent_socket(&context, &session)
                        .context("this agent does not run under OMAR's protocol runner")?;
                    crate::backend::managed::request(&socket, &request)
                });
                let (status, body) = match reply {
                    Ok(reply) if reply.get("error").is_some() => (409, reply),
                    Ok(reply) => (200, reply),
                    Err(error) => (409, json!({"error": format!("{error:#}")})),
                };
                return write_json(&mut stream, status, &body, origin);
            }
            _ => {}
        }
    }

    // Which credentials agents use, beyond what the public view port says.
    let shows_credentials = access == Access::Full || credentialed;
    let (status, body) = match (method.as_str(), path.as_str()) {
        ("GET", "/health") => {
            let mut health = json!({
                "status": "ok",
                "protocol_version": SERVE_PROTOCOL_VERSION,
                "access": match access {
                    Access::Full => "full",
                    Access::View => "view",
                },
            });
            if credentialed {
                health["credentialed"] = json!(true);
            }
            (200, health)
        }
        ("POST", "/v1/runs") => {
            if content_length > MAX_BODY_BYTES {
                (413, json!({"error": "program too large"}))
            } else {
                // The idle check and run admission must be indivisible: a
                // closing window cannot stop a deployment being admitted.
                let presence = workspaces.presence.lock().expect("presence poisoned");
                if let Some(refusal) = presence.refusal() {
                    (503, json!({"error": refusal}))
                } else {
                    start_run(&context, &read_body(content_length)?)
                }
            }
        }
        ("GET", "/v1/chat") => {
            let history = context.history.lock().expect("history poisoned");
            (200, json!(history.conversation(&context.conversation_id)))
        }
        ("GET", route) if route.split('?').next() == Some("/v1/chat/messages") => chat_page(
            &context,
            route.split_once('?').map_or("", |(_, query)| query),
        ),
        ("GET", "/v1/chat/files") => {
            let history = context.history.lock().expect("history poisoned");
            let files: Vec<_> = history
                .conversation(&context.conversation_id)
                .messages
                .iter()
                .filter(|message| message.role == ChatRole::Assistant)
                .flat_map(|message| &message.files)
                .collect();
            (200, json!({ "files": files }))
        }
        ("POST", "/v1/chat/approve") => {
            let presence = workspaces.presence.lock().expect("presence poisoned");
            if let Some(refusal) = presence.refusal() {
                (503, json!({"error":refusal}))
            } else {
                approve_chat_proposal(&context, &read_body(content_length)?)
            }
        }
        ("POST", "/v1/chat/stop") => stop_waiting(&context),
        ("POST", ATTACHMENT_ROUTE) => {
            save_attachment(&context, &read_body(content_length)?, &attachment_extension)
        }
        ("POST", "/v1/chat") => {
            if content_length > MAX_BODY_BYTES {
                (413, json!({"error": "message too large"}))
            } else if let Some(reason) = workspaces
                .launch_ea
                .load(Ordering::Relaxed)
                .then(|| assistant_not_installed(&context))
                .flatten()
            {
                // Refused before it is shown: it could reach no assistant.
                // Without one (`--no-ea`) a message is kept, as before.
                (409, json!({"error": reason}))
            } else {
                send_to_ea(&context, &read_body(content_length)?)
            }
        }
        ("GET", "/v1/chats") => (200, workspaces.list()),
        ("GET", route) if route.split('?').next() == Some("/v1/usage") => {
            admin::usage(&workspaces, query)
        }
        ("GET", "/v1/workflows") => (200, approved_workflows(&workspaces)),
        ("POST", "/v1/chats/messaging") => messaging_chat(&workspaces, &read_body(content_length)?),
        ("GET", "/v1/chats/removed" | "/v1/chats/archived") => (
            200,
            json!({"conversations": workspaces.history.lock().expect("history poisoned").removed()}),
        ),
        ("POST", rest)
            if rest.starts_with("/v1/chats/")
                && ["/remove", "/archive", "/restore", "/delete"]
                    .iter()
                    .any(|action| rest.ends_with(action)) =>
        {
            let action = rest.rsplit('/').next().unwrap();
            let id = rest
                .trim_start_matches("/v1/chats/")
                .strip_suffix(&format!("/{action}"))
                .unwrap();
            if action == "delete" {
                if content_length > MAX_BODY_BYTES {
                    (413, json!({"error": "request too large"}))
                } else {
                    let body: Value =
                        serde_json::from_slice(&read_body(content_length)?).unwrap_or(Value::Null);
                    if body["confirm"] != true {
                        (
                            400,
                            json!({"error": "Confirm permanent deletion of this archived workflow."}),
                        )
                    } else {
                        delete_archived_chat(&workspaces, id)
                    }
                }
            } else {
                remove_or_restore_chat(&workspaces, id, action != "restore")
            }
        }
        ("POST", "/v1/chats") => {
            let _ = read_body(content_length)?;
            select_chat(&workspaces, None)
        }
        ("POST", rest) if rest.starts_with("/v1/chats/") && rest.ends_with("/activate") => {
            let _ = read_body(content_length)?;
            let id = rest
                .trim_start_matches("/v1/chats/")
                .trim_end_matches("/activate");
            select_chat(&workspaces, Some(id))
        }
        ("GET", "/v1/upgrade") => {
            let mut info = upgrade_info(&crate::sessions::home_root());
            if let Err(refusal) = workspaces.managed().check_upgrade() {
                info["refusal"] = json!(refusal.to_string());
            }
            (200, info)
        }
        ("POST", "/v1/upgrade") => {
            let body = read_body(content_length)?;
            match workspaces.managed().check_upgrade() {
                Ok(()) => start_upgrade(&crate::sessions::home_root(), &body),
                Err(refusal) => (403, json!({"error": refusal.to_string()})),
            }
        }
        ("GET", "/v1/agent") => {
            let mut agent = describe_agent(&context);
            if shows_credentials {
                agent["credential"] = chat_credential(&context, agent["backend"].as_str());
            }
            (200, agent)
        }
        ("GET", "/v1/agents/blocked") => (200, blocked_agents(&context)),
        ("POST", "/v1/agents/blocked/dismiss") => {
            dismiss_blocked(&context, &read_body(content_length)?)
        }
        ("GET", "/v1/agents") => (200, chat_agents(&context)),
        ("GET", "/v1/agent/backends" | "/v1/agent/backends?fresh=1") => (
            200,
            backend_connections(
                path.ends_with("?fresh=1"),
                shows_credentials.then_some(&*context.vault),
            ),
        ),
        ("POST", "/v1/agent/restart") if !same_origin => (403, json!({"error": "origin rejected"})),
        ("POST", "/v1/agent/restart") => restart_assistant(&context),
        ("POST", "/v1/agent/backend") => switch_backend(&context, &read_body(content_length)?),
        ("POST", rest) if rest.starts_with(CONNECT_PREFIX) && rest.ends_with("/connect") => {
            #[derive(Deserialize, Default)]
            struct Request {
                #[serde(default)]
                replace: bool,
                #[serde(default)]
                sandbox: bool,
            }
            let request: Request =
                serde_json::from_slice(&read_body(content_length)?).unwrap_or_default();
            let name = rest
                .trim_start_matches(CONNECT_PREFIX)
                .trim_end_matches("/connect");
            let flags = [
                (request.replace, "--replace"),
                (request.sandbox, "--sandbox"),
            ]
            .iter()
            .filter_map(|(on, flag)| on.then_some(*flag))
            .collect::<Vec<_>>()
            .join(" ");
            start_connect(&context, name, "connect", &flags)
        }
        ("POST", rest) if rest.starts_with(CONNECT_PREFIX) && rest.ends_with("/disconnect") => {
            #[derive(Deserialize, Default)]
            struct Request {
                #[serde(default)]
                sandbox: bool,
            }
            let request: Request =
                serde_json::from_slice(&read_body(content_length)?).unwrap_or_default();
            let name = rest
                .trim_start_matches(CONNECT_PREFIX)
                .trim_end_matches("/disconnect");
            start_connect(
                &context,
                name,
                "disconnect",
                if request.sandbox { "--sandbox" } else { "" },
            )
        }
        ("POST", rest) if rest.starts_with(CONNECT_PREFIX) && rest.ends_with("/credential") => {
            let body = read_body(content_length)?;
            let name = rest
                .trim_start_matches(CONNECT_PREFIX)
                .trim_end_matches("/credential");
            choose_credential(&context.vault, name, &body)
        }
        ("POST", rest) if rest.starts_with(CONNECT_PREFIX) && rest.ends_with("/check") => {
            let _ = read_body(content_length)?;
            let name = rest
                .trim_start_matches(CONNECT_PREFIX)
                .trim_end_matches("/check");
            check_backend(name)
        }
        // OMAR-agent-only, authenticated with the token handed to its MCP sidecar.
        ("POST", "/v1/agent/reply") => agent_reply(&context, &read_body(content_length)?),
        ("POST", AGENT_CHATS_ROUTE | AGENT_CHAT_READ_ROUTE | AGENT_CHAT_START_ROUTE) => {
            agent_chats(&workspaces, &context, &path, &read_body(content_length)?)
        }
        ("POST", "/v1/agent/proposals") => {
            if content_length > MAX_BODY_BYTES {
                (413, json!({"error": "program too large"}))
            } else {
                agent_proposal(&context, &read_body(content_length)?)
            }
        }
        ("POST", "/v1/agent/properties") | ("POST", "/v1/properties/check") => {
            if content_length > MAX_BODY_BYTES {
                (413, json!({"error": "program too large"}))
            } else {
                check_properties(
                    &context,
                    &read_body(content_length)?,
                    path == "/v1/agent/properties",
                )
            }
        }
        ("POST", "/v1/programs/check") => {
            if content_length > MAX_BODY_BYTES {
                (413, json!({"error": "program too large"}))
            } else {
                check_program(&read_body(content_length)?)
            }
        }
        ("GET", "/v1/traces") => (200, json!({"runs": trace_runs(&context)})),
        ("GET", route) if route.starts_with("/v1/runs/") && route.contains("/trace/") => {
            let (id, cursor) = route
                .trim_start_matches("/v1/runs/")
                .split_once("/trace/")
                .unwrap();
            if Uuid::parse_str(id).is_err() {
                (404, json!({"error": "Unknown run"}))
            } else {
                let status = context
                    .runs
                    .lock()
                    .expect("serve runs poisoned")
                    .get(id)
                    .map(|record| record.status)
                    .or_else(|| {
                        fs::read(run_record_path(&context, id))
                            .ok()
                            .and_then(|bytes| serde_json::from_slice::<RunRecord>(&bytes).ok())
                            .map(|record| record.status)
                    });
                crate::trace::read(
                    &trace_path(&context, id),
                    cursor,
                    status == Some(RunStatus::Failed),
                )
            }
        }
        ("GET", "/v1/runs") => {
            let runs = context.runs.lock().expect("serve runs poisoned");
            (200, json!({"runs": runs.values().collect::<Vec<_>>()}))
        }
        // Before the run-record route, which would otherwise swallow the
        // suffix and answer with a record for a run id that has "/panel" on it.
        ("GET", rest) if rest.starts_with("/v1/runs/") && rest.ends_with("/panel") => {
            let id = rest
                .trim_start_matches("/v1/runs/")
                .trim_end_matches("/panel");
            panel_status(&context, id)
        }
        // Before the run-record route, which would otherwise take the suffix
        // for part of the id.
        ("GET", rest) if rest.starts_with("/v1/runs/") && rest.ends_with("/snapshot") => {
            let id = rest
                .trim_start_matches("/v1/runs/")
                .trim_end_matches("/snapshot");
            run_snapshot(&context, id)
        }
        ("GET", rest) if rest.starts_with("/v1/runs/") && rest.ends_with("/program") => {
            let id = rest
                .trim_start_matches("/v1/runs/")
                .trim_end_matches("/program");
            run_program(&context, id)
        }
        ("GET", rest) if rest.starts_with("/v1/runs/") && rest.ends_with("/workspaces") => {
            let id = rest
                .trim_start_matches("/v1/runs/")
                .trim_end_matches("/workspaces");
            run_workspaces(&context, id)
        }
        ("GET", rest) if rest.starts_with("/v1/runs/") && rest.ends_with("/timeline") => {
            let id = rest
                .trim_start_matches("/v1/runs/")
                .trim_end_matches("/timeline")
                .to_string();
            run_timeline(&context, &id)
        }
        ("GET", rest) if rest.starts_with("/v1/runs/") && rest.contains("/checkpoints/") => {
            let rest = rest.trim_start_matches("/v1/runs/");
            let (id, checkpoint) = rest.split_once("/checkpoints/").unwrap_or((rest, ""));
            show_checkpoint(&context, id, checkpoint)
        }
        ("GET", rest) if rest.starts_with("/v1/runs/") && rest.ends_with("/checkpoints") => {
            let id = rest
                .trim_start_matches("/v1/runs/")
                .trim_end_matches("/checkpoints")
                .to_string();
            list_checkpoints(&context, &id)
        }
        ("POST", rest) if rest.starts_with("/v1/runs/") && rest.ends_with("/rollback") => {
            let id = rest
                .trim_start_matches("/v1/runs/")
                .trim_end_matches("/rollback")
                .to_string();
            if content_length > MAX_BODY_BYTES {
                (413, json!({"error": "body too large"}))
            } else {
                rollback_run(&context, &id, &read_body(content_length)?)
            }
        }
        ("POST", rest) if rest.starts_with("/v1/runs/") && rest.ends_with("/mutate") => {
            let id = rest
                .trim_start_matches("/v1/runs/")
                .trim_end_matches("/mutate")
                .to_string();
            if content_length > MAX_BODY_BYTES {
                (413, json!({"error": "body too large"}))
            } else {
                mutate_run(&context, &id, &read_body(content_length)?)
            }
        }
        ("POST", rest) if rest.starts_with("/v1/runs/") && rest.ends_with("/pause") => {
            let id = rest
                .trim_start_matches("/v1/runs/")
                .trim_end_matches("/pause")
                .to_string();
            if content_length > MAX_BODY_BYTES {
                (413, json!({"error": "body too large"}))
            } else {
                let _ = read_body(content_length)?;
                pause_run(&context, &id)
            }
        }
        ("POST", rest) if rest.starts_with("/v1/runs/") && rest.ends_with("/resume") => {
            let id = rest
                .trim_start_matches("/v1/runs/")
                .trim_end_matches("/resume")
                .to_string();
            if content_length > MAX_BODY_BYTES {
                (413, json!({"error": "body too large"}))
            } else {
                let _ = read_body(content_length)?;
                let presence = workspaces.presence.lock().expect("presence poisoned");
                if let Some(refusal) = presence.refusal() {
                    (503, json!({"error": refusal}))
                } else {
                    resume_run(&context, &id)
                }
            }
        }
        ("POST", rest) if rest.starts_with("/v1/runs/") && rest.ends_with("/hard-stop") => {
            let id = rest
                .trim_start_matches("/v1/runs/")
                .trim_end_matches("/hard-stop")
                .to_string();
            if content_length > MAX_BODY_BYTES {
                (413, json!({"error": "body too large"}))
            } else {
                let _ = read_body(content_length)?;
                hard_stop_run(&context, &id)
            }
        }
        ("POST", rest) if rest.starts_with("/v1/runs/") && rest.ends_with("/stop") => {
            let id = rest
                .trim_start_matches("/v1/runs/")
                .trim_end_matches("/stop")
                .to_string();
            // Drained even though the route takes no arguments. Closing a
            // socket with unread bytes still in it sends RST rather than FIN,
            // and the client reads that as the connection being reset instead
            // of as the answer -- which is what a `{}` body from a caller that
            // sends one would have done.
            if content_length > MAX_BODY_BYTES {
                (413, json!({"error": "body too large"}))
            } else {
                let _ = read_body(content_length)?;
                stop_run(&context, &id)
            }
        }
        ("POST", rest) if rest.starts_with("/v1/runs/") && rest.contains("/actions/") => {
            let (id, port) = rest
                .trim_start_matches("/v1/runs/")
                .split_once("/actions/")
                .expect("route has /actions/");
            // A page the operator visits must not send events for them.
            if !same_origin {
                (403, json!({"error": "origin rejected"}))
            } else if content_length > MAX_BODY_BYTES {
                (413, json!({"error": "event too large"}))
            } else {
                schedule_physical(&context, id, port, &read_body(content_length)?)
            }
        }
        ("POST", rest) if rest.starts_with("/v1/runs/") && rest.ends_with("/panel") => {
            let id = rest
                .trim_start_matches("/v1/runs/")
                .trim_end_matches("/panel")
                .to_string();
            if content_length > MAX_BODY_BYTES {
                (413, json!({"error": "answer too large"}))
            } else {
                panel_answer(&context, &id, &read_body(content_length)?)
            }
        }
        ("GET", rest) if rest.starts_with("/v1/runs/") => {
            let id = rest.trim_start_matches("/v1/runs/");
            let runs = context.runs.lock().expect("serve runs poisoned");
            match runs.get(id) {
                Some(record) => (200, json!(record)),
                None => (404, json!({"error": "unknown run"})),
            }
        }
        _ => (404, json!({"error": "not found"})),
    };
    write_json(&mut stream, status, &body, origin)
}

/// Relay an operator message into the OMAR agent's tmux session.
/// Attach a WebSocket to an agent's tmux session.
///
/// Steering an agent means typing into it, which is why this is a socket and
/// not a stream: keystrokes and screen output share one connection, and closing
/// it is the detach.
/// `/v1/agent/<op>` (the assistant: `None`) or `/v1/agents/<name>/<op>`,
/// for the event-log and control operations.
fn agent_route(route: &str) -> Option<(Option<&str>, &str)> {
    const OPS: [&str; 5] = [
        "events",
        "events/stream",
        "message",
        "interrupt",
        "approval",
    ];
    if let Some(op) = route.strip_prefix("/v1/agent/") {
        return OPS.contains(&op).then_some((None, op));
    }
    let rest = route.strip_prefix(TERMINAL_PREFIX)?;
    let (name, op) = rest.split_once('/')?;
    (!name.is_empty() && OPS.contains(&op)).then_some((Some(name), op))
}

/// The tmux session of the chat's assistant (`None`) or of one of its agents.
fn agent_session(context: &Context_, agent: Option<&str>) -> String {
    match agent {
        None => crate::ea::ea_manager_session(context.ea_id, &context.session_prefix),
        Some(agent) => format!(
            "{}{}",
            crate::ea::ea_prefix(context.ea_id, &context.session_prefix),
            crate::tmux::flatten_agent_name(agent)
        ),
    }
}

/// The inbox socket of the protocol runner in `session`, from the delivery
/// stamp its launch left.
fn agent_socket(context: &Context_, session: &str) -> Option<std::path::PathBuf> {
    let client = TmuxClient::new(crate::ea::ea_prefix(context.ea_id, &context.session_prefix));
    crate::backend::managed::from_stamp(&client.session_delivery(session)?)
}

fn attach_terminal(
    mut stream: TcpStream,
    session: &str,
    websocket_key: Option<&str>,
    same_origin: bool,
    query: &str,
    access: Access,
    credentialed: bool,
) -> Result<()> {
    // Same-origin policy does not cover WebSockets. Without this check any page
    // the operator happens to visit could open a terminal into their agents and
    // type into it, loopback binding notwithstanding. A missing Origin is not a
    // browser, which cannot suppress it. A view terminal takes no input and
    // shows what the view port already shows anyone, so any origin may watch;
    // not the credentialed one, whose credential a proxy may add to whatever
    // a browser sends it.
    if (access == Access::Full || credentialed) && !same_origin {
        return write_json(&mut stream, 403, &json!({"error": "origin refused"}), None);
    }
    let Some(key) = websocket_key else {
        return write_json(
            &mut stream,
            400,
            &json!({"error": "terminal requires a WebSocket upgrade"}),
            None,
        );
    };

    let dimensions = match terminal_dimensions(query) {
        Ok(dimensions) => dimensions,
        Err(error) => {
            return write_json(&mut stream, 400, &json!({"error": error.to_string()}), None)
        }
    };
    // A viewer watches the window at its own size, whatever it asked for.
    let terminal = match access {
        Access::View => crate::terminal::screen(session).map(Terminal::Watched),
        Access::Full => match dimensions {
            Some(size) => crate::terminal::Attachment::open_session_sized(session, Some(size)),
            None => crate::terminal::Attachment::open_session(session),
        }
        .map(Terminal::Attached),
    };
    let terminal = match terminal {
        Ok(terminal) => terminal,
        // The socket has not been upgraded yet, so this can still be an
        // ordinary HTTP error the client can read.
        Err(error) => {
            return write_json(
                &mut stream,
                404,
                &json!({"error": format!("{error:#}")}),
                None,
            )
        }
    };

    let response = format!(
        "HTTP/1.1 101 Switching Protocols\r\n\
         Upgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Accept: {}\r\n\r\n",
        tungstenite::handshake::derive_accept_key(key.as_bytes())
    );
    stream.write_all(response.as_bytes())?;
    stream.flush()?;

    match terminal {
        Terminal::Watched(screen) => watch_terminal(stream, session, screen),
        Terminal::Attached(attachment) => relay_terminal(stream, attachment),
    }
}

/// A terminal ready to be served: a viewer's, or an operator's.
enum Terminal {
    Watched(crate::terminal::Screen),
    Attached(crate::terminal::Attachment),
}

/// The login cookie's name, with the daemon's port appended: cookies are
/// per host, not per port, so each session on this machine needs its own.
const COOKIE: &str = "omar_login";

/// `/auth/*`, for the login screen: whether this browser is signed in (or
/// needs to be), sign-in and sign-out. See `crate::login`. Also the
/// administrator's notice (`crate::managed`), meant to be read before
/// signing in.
#[allow(clippy::too_many_arguments)]
fn auth(
    stream: &mut TcpStream,
    login: &crate::login::Login,
    notice: Option<&str>,
    method: &str,
    route: &str,
    body: &[u8],
    cookie: Option<&str>,
    cookie_name: &str,
    same_origin: bool,
) -> Result<()> {
    use crate::login::SignIn;
    if method == "POST" && !same_origin {
        return write_json(stream, 403, &json!({"error": "origin rejected"}), None);
    }
    match (method, route) {
        ("GET", "me") if !login.required() => {
            write_json(stream, 200, &json!({"user": null, "password": false}), None)
        }
        ("GET", "me") if cookie.is_some_and(|token| login.resolve(token)) => write_json(
            stream,
            200,
            &json!({"user": crate::login::user(), "password": true}),
            None,
        ),
        // The name to sign in with, for the login screen to fill in: the
        // Linux account running this daemon, which its address often shows.
        ("GET", "me") => write_json(
            stream,
            401,
            &json!({"error": "sign in", "user": crate::login::user()}),
            None,
        ),
        ("GET", "notice") => write_json(stream, 200, &json!({"notice": notice}), None),
        ("POST", "login") => {
            /// Borrowed from the wiped body where JSON needs no unescaping.
            #[derive(Default, Deserialize)]
            struct Form<'a> {
                #[serde(borrow, default)]
                user: std::borrow::Cow<'a, str>,
                #[serde(borrow, default)]
                password: std::borrow::Cow<'a, str>,
            }
            let Form { user, password } = serde_json::from_slice(body).unwrap_or_default();
            let password = Zeroizing::new(password.into_owned());
            match login.sign_in(&user, &password) {
                Ok(SignIn::Token(token)) => write_json_with(
                    stream,
                    200,
                    &json!({"user": crate::login::user()}),
                    None,
                    &login_cookie(cookie_name, &token),
                ),
                Ok(SignIn::WrongPassword) => write_json(
                    stream,
                    401,
                    &json!({"error": "wrong username or password"}),
                    None,
                ),
                Ok(SignIn::LockedOut(wait)) => write_json(
                    stream,
                    429,
                    &json!({"error": format!("too many attempts; try again in {}s", wait.as_secs().max(1))}),
                    None,
                ),
                Err(error) => {
                    write_json(stream, 500, &json!({"error": format!("{error:#}")}), None)
                }
            }
        }
        ("POST", "logout") => {
            if let Some(token) = cookie {
                login.end(token)?;
            }
            let cookie = format!(
                "Set-Cookie: {cookie_name}=; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age=0\r\n"
            );
            write_json_with(stream, 200, &json!({"ok": true}), None, &cookie)
        }
        _ => write_json(stream, 404, &json!({"error": "not found"}), None),
    }
}

/// The header lines that keep a sign-in in this browser.
fn login_cookie(cookie_name: &str, token: &str) -> Zeroizing<String> {
    Zeroizing::new(format!(
        "Set-Cookie: {cookie_name}={token}; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age={}\r\nCache-Control: no-store\r\n",
        crate::login::LOGIN_SECONDS
    ))
}

impl Workspaces {
    /// Where webhook deliveries reach this daemon.
    fn address(&self) -> crate::webhooks::Address {
        crate::webhooks::Address {
            public: self.public_url.get().cloned(),
            local: format!("http://{}", self.settings.address),
        }
    }
}

/// Every saved workflow's program, for the Secrets page: each chat's own
/// workflow and those it approved, in chats that are not removed.
fn saved_workflows(workspaces: &Workspaces) -> Vec<crate::vault::web::Workflow> {
    let history = workspaces.history.lock().expect("history poisoned");
    let mut workflows = Vec::new();
    for chat in &history.conversations {
        if history.is_removed(&chat.id) || history.is_deleted(&chat.id) {
            continue;
        }
        let workflow = |name: &str, program: &str| crate::vault::web::Workflow {
            name: name.to_string(),
            chat: chat.id.clone(),
            chat_title: chat.title.clone(),
            program: program.to_string(),
        };
        if let Some(draft) = &chat.workspace.draft {
            let name = chat.workspace.name.as_deref().unwrap_or(&chat.title);
            workflows.push(workflow(name, &draft.design.program));
        }
        for (team, request) in &chat.approved_workflows {
            if let Some(program) = request.get("program").and_then(Value::as_str) {
                workflows.push(workflow(team, program));
            }
        }
    }
    workflows
}

/// The session runtime this server is, which an upgrade restarts. A bare
/// `omar serve` is not restarted by one, so it cannot follow one through.
fn upgrade_session() -> Result<crate::sessions::Session> {
    anyhow::ensure!(
        crate::sessions::is_managed(),
        "only a session runtime can be upgraded from Mission Control; run omar upgrade in a terminal"
    );
    crate::sessions::resolve(&std::env::var("OMAR_SESSION_ID")?)
}

/// `GET /v1/upgrade`: the build this server runs, why it cannot be upgraded
/// from here if it cannot, and the last upgrade, which may still be running.
fn upgrade_info(home: &Path) -> Value {
    let session = upgrade_session();
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "build": session
            .as_ref()
            .ok()
            .map(|session| session.build_id.chars().take(12).collect::<String>()),
        "refusal": match &session {
            Ok(session) => crate::upgrade::detached_refusal(&session.source_executable),
            Err(error) => Some(format!("{error:#}")),
        },
        "status": crate::upgrade::status(home),
    })
}

/// `POST /v1/upgrade {"target": "latest" | "dev" | "0.4.6"}`: start
/// `omar upgrade` with the omar this session was started from.
fn start_upgrade(home: &Path, body: &[u8]) -> (u16, Value) {
    match upgrade_session() {
        Ok(session) => start_upgrade_with(home, &session.source_executable, body),
        Err(error) => (409, json!({"error": format!("{error:#}")})),
    }
}

fn start_upgrade_with(home: &Path, executable: &Path, body: &[u8]) -> (u16, Value) {
    let body: Value = serde_json::from_slice(body).unwrap_or_default();
    let target = body["target"].as_str().unwrap_or("latest").trim();
    match crate::upgrade::start_detached(home, executable, target) {
        Ok(status) => (202, json!(status)),
        Err(crate::upgrade::Refused::Busy(status)) => (
            409,
            json!({"error": "an upgrade is already in progress", "status": status}),
        ),
        Err(crate::upgrade::Refused::Invalid(error)) => (400, json!({"error": error})),
    }
}

/// Why a view refuses a request, if it does. Anything that is not a read,
/// plus reads that hand out more than the view shows: host files and editors
/// under `/v1/workspaces`, operator memory, and a run's web-agent panel
/// credentials. A `credentialed` view also reads usage and the list of
/// secrets, which the public view port does not; it has no use for a
/// backend's sign-in terminal.
fn view_refusal(method: &str, path: &str, credentialed: bool) -> Option<&'static str> {
    let route = path.split_once('?').map_or(path, |(route, _)| route);
    let panel = route.starts_with("/v1/runs/") && route.ends_with("/panel");
    let workspaces = route == "/v1/workspaces" || route.starts_with("/v1/workspaces/");
    (method != "GET"
        || panel
        || workspaces
        || route == "/v1/workflows"
        || route == "/v1/memory"
        || admin::is_admin(route)
        || (route == "/v1/usage" && !credentialed)
        || (route.starts_with("/v1/secrets") && !(credentialed && route == "/v1/secrets"))
        || (credentialed && route.starts_with(CONNECT_PREFIX) && route.ends_with(TERMINAL_SUFFIX)))
    .then_some("read-only view")
}

/// Forward one read to a run's diagram server, which binds loopback only, and
/// copy its response back, an event stream included, until either side ends.
fn relay_diagram(mut client: TcpStream, address: &str, path: &str) -> Result<()> {
    let mut upstream = match TcpStream::connect(address) {
        Ok(upstream) => upstream,
        Err(_) => {
            return write_json(
                &mut client,
                502,
                &json!({"error": "diagram unavailable"}),
                None,
            )
        }
    };
    write!(
        upstream,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
    )?;
    upstream.flush()?;
    std::io::copy(&mut upstream, &mut client)?;
    Ok(())
}

/// Optional initial geometry, in client cells including tmux's status lines.
/// Reject partial/duplicate/out-of-range dimensions before creating a PTY.
fn terminal_dimensions(query: &str) -> Result<Option<(u16, u16)>> {
    if query.is_empty() {
        return Ok(None);
    }
    let mut cols = None;
    let mut rows = None;
    for field in query.split('&') {
        let (key, value) = field.split_once('=').context("invalid terminal geometry")?;
        let slot = match key {
            "cols" => &mut cols,
            "rows" => &mut rows,
            _ => bail!("unknown terminal geometry parameter"),
        };
        if slot.is_some() {
            bail!("duplicate terminal geometry parameter");
        }
        let value: u16 = value.parse().context("invalid terminal dimension")?;
        if !(2..=1000).contains(&value) {
            bail!("implausible terminal dimension");
        }
        *slot = Some(value);
    }
    match (cols, rows) {
        (Some(cols), Some(rows)) => Ok(Some((cols, rows))),
        _ => bail!("both cols and rows are required"),
    }
}

/// What the viewer can fit, in characters.
#[derive(Deserialize)]
struct Resize {
    cols: u16,
    rows: u16,
}

/// Tell the page its terminal is over because the session is.
fn close_ended(socket: &mut tungstenite::WebSocket<TcpStream>) {
    let _ = socket.close(Some(tungstenite::protocol::CloseFrame {
        code: tungstenite::protocol::frame::coding::CloseCode::Normal,
        reason: "ended".into(),
    }));
    let _ = socket.flush();
}

/// Show a viewer the session's screen as it changes, until either ends. The
/// screen is read on its own clock, never sooner for what the viewer sends,
/// all of which is dropped.
fn watch_terminal(
    stream: TcpStream,
    session: &str,
    mut screen: crate::terminal::Screen,
) -> Result<()> {
    use tungstenite::{Message, WebSocket};

    stream.set_read_timeout(Some(TERMINAL_POLL))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut socket = WebSocket::from_raw_socket(stream, tungstenite::protocol::Role::Server, None);

    let mut size = None;
    let mut frame = None;
    loop {
        let shown = Instant::now();
        if size != Some((screen.cols, screen.rows)) {
            size = Some((screen.cols, screen.rows));
            let message = json!({"cols": screen.cols, "rows": screen.rows}).to_string();
            if socket.send(Message::Text(message)).is_err() {
                return Ok(());
            }
        }
        if frame.as_ref() != Some(&screen.frame) {
            if socket.send(Message::Binary(screen.frame.clone())).is_err() {
                return Ok(());
            }
            frame = Some(screen.frame);
        }
        while shown.elapsed() < WATCH_POLL {
            match socket.read() {
                Ok(Message::Close(_)) => return Ok(()),
                Ok(_) => {}
                Err(tungstenite::Error::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                    ) => {}
                Err(_) => return Ok(()),
            }
        }
        screen = match crate::terminal::screen(session) {
            Ok(screen) => screen,
            Err(_) => {
                close_ended(&mut socket);
                return Ok(());
            }
        };
    }
}

/// Pump bytes between the socket and the pseudo-terminal until either ends.
fn relay_terminal(stream: TcpStream, mut attachment: crate::terminal::Attachment) -> Result<()> {
    use tungstenite::{Message, WebSocket};

    // Reads have to give up regularly so the other direction gets a turn; this
    // is one thread serving a full-duplex connection.
    stream.set_read_timeout(Some(TERMINAL_POLL))?;
    stream.set_write_timeout(Some(Duration::from_secs(10)))?;
    let mut socket = WebSocket::from_raw_socket(stream, tungstenite::protocol::Role::Server, None);

    // Report PTY client dimensions, including status rows, before output.
    // With multiple viewers this is not necessarily the shared window size.
    let size = attachment.size;
    let _ = socket.send(Message::Text(
        json!({"cols": size.cols, "rows": size.client_rows()}).to_string(),
    ));

    loop {
        // Keystrokes travelling to the agent.
        match socket.read() {
            Ok(Message::Binary(bytes)) => attachment.write(&bytes)?,
            // Text is the control channel: the viewer says what shape it is and
            // the session reflows to match, the way a terminal does when its
            // window changes. Keystrokes are binary.
            Ok(Message::Text(text)) => match serde_json::from_str::<Resize>(&text) {
                Ok(resize) => {
                    attachment.resize(resize.cols, resize.rows)?;
                    let size = attachment.size;
                    let _ = socket.send(Message::Text(
                        json!({"cols": size.cols, "rows": size.client_rows()}).to_string(),
                    ));
                }
                Err(_) => attachment.write(text.as_bytes())?,
            },
            Ok(Message::Close(_)) => break,
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            // Anything else is the viewer going away, which is a detach.
            Err(_) => break,
        }

        // Screen output travelling back.
        let ended = attachment.ended();
        while let Some(bytes) = attachment.read(Duration::from_millis(1)) {
            if socket.send(Message::Binary(bytes)).is_err() {
                return Ok(());
            }
        }
        // The session is gone, with all it drew sent: say so, so a page
        // waiting on a sign-in knows it finished.
        if ended {
            close_ended(&mut socket);
            break;
        }
        if socket.flush().is_err() {
            break;
        }
    }
    // Dropping the attachment kills `tmux attach`, which detaches the viewer
    // and leaves the agent's session running.
    Ok(())
}

/// What the assistant is running on, and what else it could run on.
fn describe_agent(context: &Arc<Context_>) -> Value {
    let command = context
        .command
        .lock()
        .expect("serve command poisoned")
        .clone();
    json!({
        "backend": crate::backend::ASSISTANT
            .iter()
            .copied()
            .find(|kind| crate::backend::of(*kind).default_command() == command)
            .map(crate::backend::Kind::name),
        "available": crate::backend::assistant_names(),
        // The CLI the assistant runs, when it is not installed: Mission
        // Control says so instead of showing an assistant that never answers.
        "missing": crate::backend::missing_program(&command),
        // What a run that says nothing does, so Mission Control's deploy
        // dialog starts from it, and whether sbx is here to offer at all.
        "sandbox": {
            "default": context.sandbox.on_by_default(),
            "installed": crate::sandbox::installed(),
        },
    })
}

/// The chat's assistant and agents that wait on a prompt in their terminal,
/// which only the operator can answer, each with the screen it shows.
/// `tmux::prompt::PromptWatch` records them; this only reads.
fn blocked_agents(context: &Context_) -> Value {
    let prefix = crate::ea::ea_prefix(context.ea_id, &context.session_prefix);
    let client = TmuxClient::new(&prefix);
    let assistant = crate::ea::ea_manager_session(context.ea_id, &context.session_prefix);
    let agents: Vec<Value> = client
        .list_sessions()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|session| {
            let prompt = client.blocked_on_prompt(&session.name)?;
            let agent = session.name.strip_prefix(&prefix)?;
            Some(json!({"agent": agent, "prompt": prompt}))
        })
        .collect();
    json!({"assistant": client.blocked_on_prompt(&assistant), "agents": agents})
}

/// The operator dismissed an agent's notice, or the assistant's (`agent`
/// null): it waits on nobody until its backend says so again, for every
/// viewer and for the OMAR agent's `list_agents` alike. The prompt watch
/// clears its record at its next look.
fn dismiss_blocked(context: &Context_, body: &[u8]) -> (u16, Value) {
    #[derive(Deserialize)]
    struct Request {
        agent: Option<String>,
    }
    let request: Request = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(error) => return (400, json!({"error": format!("invalid request: {error}")})),
    };
    let prefix = crate::ea::ea_prefix(context.ea_id, &context.session_prefix);
    let session = match &request.agent {
        Some(agent) => format!("{prefix}{agent}"),
        None => crate::ea::ea_manager_session(context.ea_id, &context.session_prefix),
    };
    let client = TmuxClient::new(&prefix);
    if !client.has_session(&session).unwrap_or(false) {
        return (404, json!({"error": "no such agent"}));
    }
    match client.operator_saw(&session) {
        Ok(()) => (200, json!({})),
        Err(error) => (500, json!({"error": error.to_string()})),
    }
}

/// The agents this chat's OMAR agent spawned, as `list_agents` and
/// `get_agent_summary` describe them to it. Only its own sessions: another
/// OMAR agent's never carry this prefix, and a workflow run's agents have no
/// spawned task. Each is attached through `/v1/agents/<name>/terminal`.
fn chat_agents(context: &Context_) -> Value {
    let prefix = crate::ea::ea_prefix(context.ea_id, &context.session_prefix);
    let client = TmuxClient::new(&prefix);
    let state_dir = crate::ea::ea_state_dir(context.ea_id, &context.omar_dir);
    let assignments = crate::memory::load_worker_tasks_from(&state_dir);
    let projects = crate::memory::load_agent_projects_from(&state_dir);
    let project_names: BTreeMap<usize, String> = crate::projects::load_projects_from(&state_dir)
        .into_iter()
        .map(|project| (project.id, project.name))
        .collect();
    let parents = crate::memory::load_agent_parents_from(&state_dir);
    let tasks = crate::supervision::tasks_of(&context.omar_dir, context.ea_id).unwrap_or_default();
    let agents: Vec<Value> = client
        .list_sessions()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|session| {
            let assignment = assignments.get(&session.name)?;
            let name = session.name.strip_prefix(&prefix)?;
            // A name reused after a kill keeps its old, finished task too.
            let task = tasks
                .iter()
                .filter(|task| task.session == session.name)
                .min_by_key(|task| task.status.terminal());
            let output = crate::mcp::clean_human_output(
                &client
                    .capture_pane_plain(&session.name, 50)
                    .unwrap_or_default(),
            );
            let (health, prompt) =
                crate::mcp::agent_health(&client, &session.name, context.health_idle_warning);
            let project = projects
                .get(&session.name)
                .map(|id| json!({"id": id, "name": project_names.get(id)}));
            // Absent when the OMAR agent itself spawned it.
            let parent = parents
                .get(&session.name)
                .and_then(|parent| parent.strip_prefix(&prefix));
            Some(json!({
                "name": name,
                "backend": client.session_backend(&session.name),
                "health": health,
                "prompt": prompt,
                "status": task.map(|task| &task.status),
                "task": assignment,
                "project": project,
                "parent": parent,
                "started": client.session_created(&session.name),
                "last_output": crate::mcp::last_output_line(&output),
            }))
        })
        .collect();
    json!({ "agents": agents })
}

/// Backend status as last asked of each CLI. Asking takes seconds (every
/// CLI, some reaching their vendor), so the composer's menu reads this and
/// opens at once; it is machine-wide, so one copy serves every chat.
struct BackendStatus {
    asked: Instant,
    listing: Value,
    connections: BTreeMap<&'static str, crate::backend::connection::Connection>,
}

static BACKEND_STATUS: Mutex<Option<BackendStatus>> = Mutex::new(None);
static BACKEND_STATUS_REFRESHING: AtomicBool = AtomicBool::new(false);
/// Past this a cached status is refreshed, and a switch asks again.
const BACKEND_STATUS_FRESH: Duration = Duration::from_secs(30);

/// Whether each backend is installed and signed in. Cached unless `fresh`:
/// the menu gets the last answer at once, and a stale one is refreshed in
/// the background for its next open. The Backends page asks `fresh`, to see
/// a sign-in land. With the `vault`, it says what workflow agents use.
fn backend_connections(fresh: bool, vault: Option<&crate::vault::Holder>) -> Value {
    let cached = (!fresh)
        .then(|| {
            let cached = BACKEND_STATUS.lock().expect("backend status poisoned");
            let cached = cached.as_ref()?;
            if cached.asked.elapsed() >= BACKEND_STATUS_FRESH {
                refresh_backend_status_in_background();
            }
            Some(cached.listing.clone())
        })
        .flatten();
    with_credentials(cached.unwrap_or_else(ask_backend_status), vault)
}

/// Each backend in `listing` with its credentials (`crate::credential`),
/// read now: a choice just made shows at once, without asking every CLI.
fn with_credentials(mut listing: Value, vault: Option<&crate::vault::Holder>) -> Value {
    if let Some(backends) = listing["backends"].as_array_mut() {
        for item in backends {
            let Some(backend) = item["name"].as_str().and_then(crate::backend::by_name) else {
                continue;
            };
            let signed_in = item["status"] == "connected";
            item["credentials"] = describe_credentials(backend, signed_in, vault);
        }
    }
    listing
}

/// `backend`'s credentials as the Backends page shows them, with what a
/// workflow run on this host would give its agents. A run needs the vault
/// open once it holds the backend's key, whatever is chosen
/// (`grants::vault_reads`).
fn describe_credentials(
    backend: &dyn crate::backend::Backend,
    signed_in: bool,
    vault: Option<&crate::vault::Holder>,
) -> Value {
    let mut credentials = crate::credential::describe(backend, signed_in);
    let Some(vault) = vault else {
        return credentials;
    };
    // Before asking whether the vault is open: reading a key finds out that
    // its password changed.
    let next = crate::credential::next(backend, signed_in);
    let entry = crate::grants::backend_vault_id(backend.kind().name());
    let locked = !vault.is_unlocked() && vault.names().is_ok_and(|names| names.contains(&entry));
    credentials["workflows"] = if locked {
        json!({"state": "locked", "source": crate::credential::Source::OwnKey, "last4": null})
    } else {
        json!({
            "state": if next.available { "ready" } else { "missing" },
            "source": next.source,
            "last4": next.last4,
        })
    };
    credentials
}

/// What the chat's assistant runs on: what it was launched with while it is
/// `live`, else what its next start would use. The source is null when
/// nothing says, as for one an older build launched.
fn chat_credential(context: &Context_, backend: Option<&str>) -> Value {
    let client = TmuxClient::new("");
    let session = crate::ea::ea_manager_session(context.ea_id, &context.session_prefix);
    let live = client.session_has_live_pane(&session).unwrap_or(false);
    let backend = backend.and_then(crate::backend::by_name);
    let signed_in = backend.is_some_and(|backend| {
        // However old: asking its CLI now would hold the page up.
        let known = BACKEND_STATUS.lock().expect("backend status poisoned");
        matches!(
            known
                .as_ref()
                .and_then(|known| known.connections.get(backend.kind().name())),
            Some(crate::backend::connection::Connection::Connected { .. })
        )
    });
    let credential = if live {
        client.session_credential(&session)
    } else {
        backend.map(|backend| crate::credential::next(backend, signed_in))
    };
    let Some(mut credential) = credential else {
        return json!({"source": null, "available": false, "last4": null, "live": live});
    };
    if credential.source == crate::credential::Source::Subscription {
        credential.available = signed_in;
    }
    // As the vault itself: no hint of a key while it is locked. Reading
    // nothing finds out that its password changed; `is_unlocked` would not.
    if credential.last4.is_some() && context.vault.read(&[]).is_err() {
        credential.last4 = None;
    }
    json!({
        "source": credential.source,
        "available": credential.available,
        "last4": credential.last4,
        "live": live,
    })
}

/// Keep which credential `name`'s agents run on, and answer with its
/// credentials as the Backends page shows them.
fn choose_credential(vault: &crate::vault::Holder, name: &str, body: &[u8]) -> (u16, Value) {
    #[derive(Deserialize)]
    struct Request {
        choice: crate::credential::Choice,
    }
    let Some(backend) = connectable(name) else {
        return (
            404,
            json!({"error": format!("'{name}' is not an assistant backend")}),
        );
    };
    let request: Request = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(error) => return (400, json!({"error": format!("invalid request: {error}")})),
    };
    if let Err(error) = crate::credential::set_choice(backend, request.choice) {
        return (500, json!({"error": format!("{error:#}")}));
    }
    let signed_in = matches!(
        cached_connection(backend),
        Some(crate::backend::connection::Connection::Connected { .. })
    );
    (200, describe_credentials(backend, signed_in, Some(vault)))
}

/// Ask every backend now, and keep the answer.
fn ask_backend_status() -> Value {
    use crate::backend::connection;
    let (statuses, sandboxes) = connection::assistants_and_sandboxes();
    let backends: Vec<Value> = statuses
        .iter()
        .zip(&sandboxes)
        .map(|((backend, status), sandbox)| {
            connection::describe_with_sandbox(*backend, status, sandbox)
        })
        .collect();
    // Keys provided where this OMAR runs, by name, for Mission Control to
    // list at a glance.
    let listing = json!({ "backends": backends, "provided": crate::provided::describe() });
    *BACKEND_STATUS.lock().expect("backend status poisoned") = Some(BackendStatus {
        asked: Instant::now(),
        listing: listing.clone(),
        connections: statuses
            .into_iter()
            .map(|(backend, status)| (backend.kind().name(), status))
            .collect(),
    });
    listing
}

/// One refresh at a time; a caller never waits for it.
pub(crate) fn refresh_backend_status_in_background() {
    if BACKEND_STATUS_REFRESHING.swap(true, Ordering::SeqCst) {
        return;
    }
    thread::spawn(|| {
        ask_backend_status();
        BACKEND_STATUS_REFRESHING.store(false, Ordering::SeqCst);
    });
}

/// `backend`'s cached status, while still fresh.
fn cached_connection(
    backend: &dyn crate::backend::Backend,
) -> Option<crate::backend::connection::Connection> {
    BACKEND_STATUS
        .lock()
        .expect("backend status poisoned")
        .as_ref()
        .filter(|cached| cached.asked.elapsed() < BACKEND_STATUS_FRESH)
        .and_then(|cached| cached.connections.get(backend.kind().name()).cloned())
}

/// Relaunch the assistant on a different backend.
///
/// A backend is chosen when the process starts, so changing it means a new
/// process. Each backend resumes its own saved conversation when available;
/// the durable OMAR transcript supplies context across backend changes.
fn switch_backend(context: &Arc<Context_>, body: &[u8]) -> (u16, Value) {
    #[derive(Deserialize)]
    struct Request {
        backend: String,
    }
    let request: Request = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(error) => return (400, json!({"error": format!("invalid request: {error}")})),
    };
    let backend = match crate::backend::resolve(&request.backend) {
        Ok(backend) => backend,
        Err(reason) => return (400, json!({"error": reason})),
    };
    if !crate::backend::ASSISTANT.contains(&backend.kind()) {
        return (
            400,
            json!({"error": format!("'{}' is not an assistant backend", request.backend)}),
        );
    }
    // Asked before the running assistant is touched, and before the chat
    // lock: a status check can take seconds. A fresh "connected" from the
    // cache is trusted; anything else is asked again.
    let status = cached_connection(backend)
        .filter(|status| {
            matches!(
                status,
                crate::backend::connection::Connection::Connected { .. }
            )
        })
        .unwrap_or_else(|| crate::backend::connection::connection(backend));
    if let Some(reason) = unusable(backend, &status) {
        return (409, json!({"error": reason, "status": status}));
    }
    // Taken once: `chat_operation` is not reentrant, and taking it twice
    // here hung every switch, and every chat send after it.
    let _operation = context
        .chat_operation
        .lock()
        .expect("chat operation poisoned");
    if context
        .history
        .lock()
        .expect("history poisoned")
        .is_removed(&context.conversation_id)
    {
        return (
            409,
            json!({"error": "Restore this workflow before continuing."}),
        );
    }
    let _assistant = context.assistant.wait();
    let command = backend.default_command().to_string();

    match relaunch_ea(context, &command, false) {
        Ok(session) => {
            *context.command.lock().expect("serve command poisoned") = command;
            context
                .chat
                .lock()
                .expect("serve chat poisoned")
                .needs_relaunch = false;
            (200, json!({"backend": request.backend, "session": session}))
        }
        Err(error) => (502, json!({"error": format!("{error:#}")})),
    }
}

/// An assistant backend by name; anything else has no sign-in to run here.
fn connectable(name: &str) -> Option<&'static dyn crate::backend::Backend> {
    crate::backend::by_name(name)
        .filter(|backend| crate::backend::ASSISTANT.contains(&backend.kind()))
}

/// The tmux session a backend's sign-in runs in. Named apart from agents
/// (`<base><ea>-<agent>`) and the assistant (`<base>ea-<ea>`).
fn connect_session(context: &Context_, backend: &dyn crate::backend::Backend) -> String {
    format!(
        "{}connect-{}-{}",
        context.session_prefix,
        context.ea_id,
        backend.kind().name()
    )
}

/// Run `omar connect <backend>` (install, then the CLI's own sign-in), with
/// `--replace` to sign in again or `--sandbox` for sandboxes, or `omar
/// disconnect <backend>`, in a session Mission Control attaches a terminal
/// to. One already running is reused, so a second click shows the same
/// sign-in.
fn start_connect(context: &Context_, name: &str, verb: &str, flags: &str) -> (u16, Value) {
    let Some(backend) = connectable(name) else {
        return (
            404,
            json!({"error": format!("'{name}' is not an assistant backend")}),
        );
    };
    let Some(omar) = crate::manager::omar_server_exe() else {
        return (500, json!({"error": "cannot find the omar executable"}));
    };
    let client = TmuxClient::new(crate::ea::ea_prefix(context.ea_id, &context.session_prefix));
    let session = connect_session(context, backend);
    let name = backend.kind().name();
    // A failed connect leaves its message on screen until a key is pressed;
    // a successful one ends the session, and the page sees it connected.
    let command = format!(
        "{} {verb} {name} {flags} || {{ printf '\\nPress Enter to close.'; read _; }}",
        crate::manager::shell_single_quote(&omar.display().to_string())
    );
    match sign_in_session(
        &client,
        &session,
        backend,
        format!("{verb} {flags}").trim(),
        &command,
    ) {
        Ok(()) => (
            200,
            json!({"session": session, "terminal": format!("{CONNECT_PREFIX}{name}{TERMINAL_SUFFIX}")}),
        ),
        Err(error) => (502, json!({"error": format!("{error:#}")})),
    }
}

/// Names, in a sign-in session's environment, what it was started to do.
const SIGN_IN_ACTION_VAR: &str = "OMAR_SIGN_IN_ACTION";

/// Start `command` in `session`, or leave the one there running: reopening
/// the page reattaches to a sign-in under way. One started for another
/// action, say a replace closed midway before a disconnect, is ended first;
/// its terminal would otherwise stand in for the new one. It runs without
/// `backend`'s credential variables, so the sign-in it makes, checks or
/// ends is the CLI's own, never a key provided where this OMAR runs.
fn sign_in_session(
    client: &TmuxClient,
    session: &str,
    backend: &dyn crate::backend::Backend,
    action: &str,
    command: &str,
) -> Result<()> {
    if client.has_session(session).unwrap_or(false) {
        if client.session_env(session, SIGN_IN_ACTION_VAR).as_deref() == Some(action) {
            return Ok(());
        }
        client.kill_session_tree(session)?;
    }
    client.new_session_with_backend_env(
        session,
        command,
        None,
        None,
        &[(SIGN_IN_ACTION_VAR.to_string(), action.to_string())],
        &crate::tmux::Granted {
            set: Vec::new(),
            remove: backend.credential_vars().to_vec(),
        },
    )
}

/// Whether `name`'s sign-in works, by its CLI answering a test prompt: what
/// Mission Control asks before calling a sign-in done. 422 carries the CLI's
/// own reason.
fn check_backend(name: &str) -> (u16, Value) {
    let Some(backend) = connectable(name) else {
        return (
            404,
            json!({"error": format!("'{name}' is not an assistant backend")}),
        );
    };
    match crate::backend::connection::check_sign_in(backend) {
        Ok(()) => (200, json!({"ok": true})),
        Err(error) => (
            422,
            json!({"error": format!("{} is signed in, but its test prompt failed: {error}", backend.kind().name())}),
        ),
    }
}

/// Why the assistant cannot move to `backend`, if it cannot: launching one that
/// is missing or signed out would stop the working assistant for one that hangs.
/// An unreadable status is let through, as Mission Control does.
fn unusable(
    backend: &dyn crate::backend::Backend,
    status: &crate::backend::connection::Connection,
) -> Option<String> {
    use crate::backend::connection::Connection;
    let name = backend.kind().name();
    let state = match status {
        Connection::NotInstalled => "not installed",
        // Its agents can still run on a key provided where OMAR runs, or the
        // user's own from the vault (`crate::credential`).
        Connection::SignedOut if crate::credential::usable(backend, false) => return None,
        Connection::SignedOut => "not signed in",
        Connection::Connected { .. } | Connection::Unknown { .. } => return None,
    };
    Some(format!("{name} is {state}; run `omar connect {name}`"))
}

fn assistant_command(root: &Path, ea_id: EaId, fallback: &str) -> String {
    fs::read_to_string(crate::ea::ea_state_dir(ea_id, root).join("assistant-command"))
        .ok()
        .filter(|command| !command.trim().is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

fn remember_assistant(context: &Context_) -> Result<()> {
    let client = TmuxClient::new(crate::ea::ea_prefix(context.ea_id, &context.session_prefix));
    let session = crate::ea::ea_manager_session(context.ea_id, &context.session_prefix);
    let command = context.command.lock().expect("command poisoned").clone();
    crate::manager::write_private_file(
        &crate::ea::ea_state_dir(context.ea_id, &context.omar_dir).join("assistant-command"),
        command.as_bytes(),
    )?;
    if client.has_session(&session)? {
        let backend_name = client.session_backend(&session);
        if let Some(backend) = backend_name
            .as_deref()
            .and_then(crate::backend::by_name)
            .or_else(|| crate::backend::detect(&command))
        {
            let stamp = client.session_delivery(&session);
            let target = crate::backend::Target {
                name: &session,
                pane_pid: client.get_pane_pid(&session)?,
                stamp: stamp.as_deref(),
            };
            if let Some(id) = backend.conversation_id(&target) {
                crate::manager::write_private_file(
                    &crate::backend::conversation_path(
                        &context.omar_dir,
                        context.ea_id,
                        backend.kind().name(),
                    ),
                    id.as_bytes(),
                )?;
            }
        }
    }
    Ok(())
}

fn stop_assistant(context: &Context_) -> Result<()> {
    remember_assistant(context)?;
    let client = TmuxClient::new(crate::ea::ea_prefix(context.ea_id, &context.session_prefix));
    client.kill_session_tree(&crate::ea::ea_manager_session(
        context.ea_id,
        &context.session_prefix,
    ))
}

/// `interrupts`: the caller says that the turn in progress ended.
fn relaunch_ea(context: &Arc<Context_>, command: &str, interrupts: bool) -> Result<String> {
    anyhow::ensure!(
        !context.shutdown.load(Ordering::SeqCst),
        "runtime is shutting down"
    );
    // Checked first: a CLI that is not there would only exit at once, after
    // the working assistant was stopped for it.
    if let Some(reason) = crate::backend::not_installed(command) {
        bail!(reason);
    }
    let client = TmuxClient::new(crate::ea::ea_prefix(context.ea_id, &context.session_prefix));
    let existing = crate::ea::ea_manager_session(context.ea_id, &context.session_prefix);
    if client.has_session(&existing)? {
        stop_assistant(context)?;
    }
    let name = crate::ea::load_registry(&context.omar_dir)
        .into_iter()
        .find(|ea| ea.id == context.ea_id)
        .map(|ea| ea.name)
        .unwrap_or_else(|| format!("ea-{}", context.ea_id));
    context.chat.lock().expect("chat poisoned").owned = true;
    let left = left_waiting(context, interrupts);
    let (session, _) = crate::manager::ensure_manager_session(
        &client,
        command,
        context.ea_id,
        &name,
        &context.omar_dir,
        &context.session_prefix,
        &crate::manager::ManagerRuntimeOptions {
            default_workdir: context.default_workdir.clone(),
            health_idle_warning: context.health_idle_warning,
            // Without this the new process has no way to answer the operator.
            serve: Some(crate::manager::ServeMcpContext {
                endpoint: context.address.to_string(),
                token: context
                    .agent_token
                    .lock()
                    .expect("agent token poisoned")
                    .clone(),
                main: context.main,
            }),
        },
    )?;
    // Its native conversation may be gone or behind, so the next message
    // brings the saved one.
    context.chat.lock().expect("chat poisoned").needs_context = true;
    took_up(context, &session, left);
    Ok(session)
}

/// What the assistant's next launch would find in its inbox.
fn peek_waiting(context: &Context_) -> Left {
    crate::backend::runner::left_waiting(&crate::manager::assistant_inbox(
        &context.omar_dir,
        context.ea_id,
    ))
}

/// For the launch about to happen, asked while none runs, since it marks what
/// it begins: whether the operator's messages wait for it, and what to tell the
/// chat it will not run. `interrupts`: the caller says so of the turn in
/// progress. Its conversation may lack the chat (another backend's does), so
/// the first message waiting brings that, as a sent one would.
fn left_waiting(context: &Context_, interrupts: bool) -> (bool, Vec<String>) {
    let left = peek_waiting(context);
    if let Some(waiting) = &left.waiting {
        let history = {
            let history = context.history.lock().expect("history poisoned");
            let sent = history
                .conversation(&context.conversation_id)
                .delivered_as(waiting)
                .map_or(u64::MAX, |message| message.sequence);
            history.resume_before(&context.conversation_id, sent)
        };
        let inbox = crate::manager::assistant_inbox(&context.omar_dir, context.ea_id);
        if let Err(error) =
            history.and_then(|history| crate::backend::runner::give_history(&inbox, history))
        {
            eprintln!("Could not give a waiting message the saved chat: {error:#}");
        }
    }
    let cut_short = context.unanswered(&left).filter(|_| !interrupts).map(|messages| {
        format!("**The assistant stopped while it was working on this.** Send it again if you still need an answer:\n\n{messages}")
    });
    let given_up = left.given_up.iter().map(|event| {
        format!("The assistant stopped each time it handled this event, so it will not be tried again:\n\n{event}")
    });
    let dropped = cut_short.into_iter().chain(given_up).collect();
    (left.waiting.is_some(), dropped)
}

/// Whether the assistant in `session` runs under the protocol runner, and so
/// has an inbox.
fn runs_inbox(session: &str) -> bool {
    TmuxClient::new("")
        .session_delivery(session)
        .is_some_and(|stamp| crate::backend::managed::from_stamp(&stamp).is_some())
}

/// The assistant launched in `session` has what the last one left: the chat
/// waits on it if that includes the operator's messages, and is told of what it
/// will not get.
fn took_up(context: &Arc<Context_>, session: &str, (asked, dropped): (bool, Vec<String>)) {
    // The terminal fallback has no inbox: what waits stays for a runner.
    if !runs_inbox(session) {
        context.chat.lock().expect("chat poisoned").busy = false;
        return;
    }
    context.chat.lock().expect("chat poisoned").busy = asked;
    if asked {
        if let Some(watch) = TurnWatch::start(context) {
            watch.spawn(context.clone());
        }
    }
    report_dropped(context, dropped);
}

fn report_dropped(context: &Context_, dropped: Vec<String>) {
    for text in dropped {
        if let Err(error) = context.publish_notice(text, false) {
            eprintln!("Could not report what the assistant dropped: {error:#}");
        }
    }
}

/// Wait until a relaunched assistant takes messages, or fail with what its
/// terminal showed. A runner opens its inbox before its CLI has got anywhere,
/// and a message put there dies with a CLI that cannot start, so one gets a
/// moment to fail first. One that fails later is found by the turn's
/// `TurnWatch`, so its pane is still held here, to be read.
fn wait_relaunched(session: &str) -> Result<()> {
    thread::sleep(RELAUNCH_SETTLE);
    TmuxClient::new("").wait_backend_ready_held(session, MANAGER_START_READY_TIMEOUT)
}

/// Whether this chat's assistant is the daemon's to start: always, except
/// under `--no-ea`, where only `ea start` or a reopened chat starts one.
fn launches_assistant(context: &Context_) -> bool {
    context.launch_ea.load(Ordering::Relaxed) || context.chat.lock().expect("chat poisoned").owned
}

/// Whether the assistant must be launched before a message can reach it:
/// flagged so, or its terminal went away while this daemon ran (session
/// closed, tmux server gone, or a pane held after its process exited).
fn assistant_lost(context: &Context_) -> Result<bool> {
    if context.chat.lock().expect("chat poisoned").needs_relaunch {
        return Ok(true);
    }
    Ok(launches_assistant(context) && !assistant_live(context)?)
}

fn assistant_live(context: &Context_) -> Result<bool> {
    TmuxClient::new("").session_has_live_pane(&crate::ea::ea_manager_session(
        context.ea_id,
        &context.session_prefix,
    ))
}

/// The operator restarts the chat's assistant, gone or stuck, in its saved
/// conversation. A turn in progress ends as interrupted; Mission Control asks
/// first. The chat, its runs and its other agents are left as they are.
fn restart_assistant(context: &Arc<Context_>) -> (u16, Value) {
    let session = {
        let _operation = context
            .chat_operation
            .lock()
            .expect("chat operation poisoned");
        if context
            .history
            .lock()
            .expect("history poisoned")
            .is_removed(&context.conversation_id)
        {
            return (
                409,
                json!({"error": "Restore this workflow before continuing."}),
            );
        }
        if !launches_assistant(context) {
            return (409, json!({"error": no_assistant(context)}));
        }
        let _assistant = context.assistant.wait();
        let command = context.command.lock().expect("command poisoned").clone();
        let interrupts = context.chat.lock().expect("chat poisoned").busy;
        let relaunched = relaunch_ea(context, &command, interrupts);
        // A refused restart leaves the assistant, and its turn, running.
        if interrupts && (relaunched.is_ok() || matches!(assistant_live(context), Ok(false))) {
            // Messages that waited behind the turn are being answered now.
            let waits = relaunched.is_ok() && context.chat.lock().expect("chat poisoned").busy;
            let text = "Interrupted · the assistant was restarted".into();
            if let Err(error) = context.publish_status(text, true, true) {
                eprintln!("Could not end the interrupted turn: {error:#}");
            }
            context.chat.lock().expect("chat poisoned").busy = waits;
        }
        match relaunched {
            Ok(session) => {
                // Launched, so a send meanwhile must not launch it again; one
                // that fails to start is found gone by the next.
                context.chat.lock().expect("chat poisoned").needs_relaunch = false;
                session
            }
            Err(error) => return (502, json!({"error": launch_failure(&error)})),
        }
    };
    // Outside the chat's locks, as for `ea start`: sends and replies go on.
    match wait_relaunched(&session) {
        Ok(()) => {
            let (busy, undelivered) = {
                let mut chat = context.chat.lock().expect("chat poisoned");
                // A turn's watch holds the pane itself, and lets it go.
                if !chat.watching {
                    TmuxClient::new("").hold_on_exit(&session, false);
                }
                (chat.busy, std::mem::take(&mut chat.undelivered))
            };
            // Said rather than sent: one may have been sent again since.
            let told = match undelivered {
                0 => None,
                1 => Some("The assistant is back, but it did not get your last message. Send it again if you still need an answer.".into()),
                n => Some(format!("The assistant is back, but it did not get your last {n} messages. Send them again if you still need an answer.")),
            };
            if let Some(Err(error)) = told.map(|text| context.publish_notice(text, false)) {
                eprintln!("Could not report an undelivered message: {error:#}");
            }
            recovery::kick(context);
            (200, json!({"session": session, "busy": busy}))
        }
        Err(error) => (502, json!({"error": launch_failure(&error)})),
    }
}

/// Why a message reaches nobody in a session started with `--no-ea`.
fn no_assistant(context: &Context_) -> String {
    format!(
        "this session was started without an assistant; start one with `omar ea start {}`",
        context.ea_id
    )
}

impl Workspaces {
    fn managed(&self) -> crate::managed::Managed {
        self.managed.get().cloned().unwrap_or_default()
    }

    fn shutdown_if_idle(&self) -> bool {
        if crate::sessions::is_managed() {
            return false;
        }
        let mut presence = self.presence.lock().expect("presence poisoned");
        let contexts: Vec<_> = self
            .contexts
            .lock()
            .expect("workspaces poisoned")
            .values()
            .cloned()
            .collect();
        let active = contexts.iter().any(|context| {
            context
                .runs
                .lock()
                .expect("runs poisoned")
                .values()
                .any(|run| run.status.is_active())
        });
        if !presence.shutdown_due(
            Instant::now(),
            active || self.editors.lock().expect("editors poisoned").connected(),
        ) {
            return false;
        }
        presence.stopping = true;
        self.shutdown.store(true, Ordering::SeqCst);
        for context in contexts {
            let _operation = context
                .chat_operation
                .lock()
                .expect("chat operation poisoned");
            let _assistant = context.assistant.wait();
            if !context.chat.lock().expect("chat poisoned").owned {
                continue;
            }
            if let Err(error) = stop_assistant(&context) {
                eprintln!("Could not stop assistant: {error:#}");
                presence.stopping = false;
                self.shutdown.store(false, Ordering::SeqCst);
                return false;
            }
            let mut chat = context.chat.lock().expect("chat poisoned");
            chat.busy = false;
            chat.needs_context = true;
            chat.needs_relaunch = true;
            chat.owned = false;
        }
        self.editors.lock().expect("editors poisoned").stop_all();
        eprintln!("Mission Control closed; no active topologies. Runtime stopped.");
        true
    }

    fn get(&self, id: &str) -> Result<Arc<Context_>> {
        let mut contexts = self.contexts.lock().expect("workspaces poisoned");
        anyhow::ensure!(
            !self
                .history
                .lock()
                .expect("history poisoned")
                .is_removed(id),
            "This workflow is archived or deleted. Restore archived workflows from Archive."
        );
        if let Some(context) = contexts.get(id) {
            let _admission = context.admit()?;
            return Ok(context.clone());
        }
        let mut history = self.history.lock().expect("history poisoned");
        let saved = history
            .conversations
            .iter()
            .find(|chat| chat.id == id)
            .context("unknown chat")?;
        let has_history = saved.has_saved_context();
        let main = saved.main;
        let ea_id = match saved.ea_id {
            Some(ea_id) => ea_id,
            None => {
                crate::ea::ensure_default_ea(&self.settings.omar_dir)?;
                let ea_id = crate::ea::register_ea(
                    &self.settings.omar_dir,
                    &format!("chat-{id}"),
                    Some("Mission Control chat"),
                )?;
                history.assign_ea(id, ea_id)?;
                ea_id
            }
        };
        let _admission = crate::ea_lifecycle::Admission::acquire(&self.settings.omar_dir, ea_id)?;
        // The OMAR agent's parked runs, unless a chat already offers them.
        let mut parked = paused_runs(&self.settings.omar_dir, ea_id);
        for other in contexts.values() {
            let held = other.runs.lock().expect("runs poisoned");
            parked.retain(|run_id, _| !held.contains_key(run_id));
        }
        let latest_parked = parked
            .values()
            .max_by_key(|run| (run.status.holds_team(), run.started_at))
            .map(|run| run.run_id.clone());
        let context = Arc::new(Context_ {
            history: self.history.clone(),
            conversation_id: id.to_string(),
            main,
            launch_ea: self.launch_ea.clone(),
            omar_dir: self.settings.omar_dir.clone(),
            ea_id,
            session_prefix: self.settings.session_prefix.clone(),
            default_workdir: self.settings.default_workdir.clone(),
            health_idle_warning: self.settings.health_idle_warning,
            sandbox: self.settings.sandbox.clone(),
            runs: Arc::new(Mutex::new(parked)),
            panels: Panels::default(),
            live: LiveRuns::default(),
            mutations: Mutex::default(),
            chat: Arc::new(Mutex::new(Chat {
                latest_run: latest_parked,
                subscribers: Vec::new(),
                busy: false,
                needs_context: has_history,
                needs_relaunch: true,
                owned: false,
                pending_followup: None,
                announced: BTreeSet::new(),
                watching: false,
                undelivered: 0,
            })),
            agent_token: Mutex::new(Uuid::new_v4().to_string()),
            chat_operation: Mutex::new(()),
            assistant: Turns::default(),
            command: Arc::new(Mutex::new(assistant_command(
                &self.settings.omar_dir,
                ea_id,
                &self.settings.command,
            ))),
            address: self.settings.address,
            shutdown: self.shutdown.clone(),
            vault: self.login.vault().clone(),
        });
        contexts.insert(id.to_string(), context.clone());
        Ok(context)
    }

    /// `get` for the view port, which must not change what it shows: a chat
    /// that has never had an assistant would be given one, so it is refused.
    fn get_for_view(&self, id: &str) -> Result<Arc<Context_>> {
        let started = self
            .history
            .lock()
            .expect("history poisoned")
            .conversations
            .iter()
            .any(|chat| chat.id == id && chat.ea_id.is_some());
        anyhow::ensure!(
            started
                || self
                    .contexts
                    .lock()
                    .expect("workspaces poisoned")
                    .contains_key(id),
            "unknown chat"
        );
        self.get(id)
    }

    fn list(&self) -> Value {
        let contexts = self.contexts.lock().expect("workspaces poisoned").clone();
        let (active_id, mut conversations, removed_ids) = {
            let mut history = self.history.lock().expect("history poisoned");
            // Added here too, so a main chat lost with its OMAR agent returns.
            if let Err(error) = history.ensure_main() {
                eprintln!("Could not add the main chat: {error:#}");
            }
            (
                history.active_id.clone(),
                history.list(),
                history.hidden_ids(),
            )
        };
        let stored = stored_runs(&self.settings.omar_dir);
        for conversation in &mut conversations {
            conversation.run = stored
                .iter()
                .filter(|v| v["ea_id"].as_u64() == conversation.ea_id.map(|id| id as u64))
                .filter_map(|v| serde_json::from_value::<RunRecord>(v.clone()).ok())
                .max_by_key(|r| r.activity_at.max(r.started_at * 1000));
            if let Some(context) = contexts.get(&conversation.id) {
                context.live_summary(conversation);
            }
            update_recency(conversation);
        }
        crate::chat_history::sort_chats(&mut conversations);
        json!({"active_id": active_id, "conversations": conversations, "removed_ids": removed_ids})
    }
}

impl Context_ {
    fn live_summary(&self, summary: &mut ConversationSummary) {
        let chat = self.chat.lock().expect("chat poisoned");
        summary.busy = chat.busy;
        let runs = self.runs.lock().expect("runs poisoned");
        summary.run = chat
            .latest_run
            .as_ref()
            .and_then(|id| runs.get(id))
            .cloned()
            .or_else(|| {
                runs.values()
                    .max_by_key(|run| (run.status.is_active(), run.started_at))
                    .cloned()
            });
        update_recency(summary);
    }
}

fn activity_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}
fn update_recency(summary: &mut ConversationSummary) {
    if let Some(run) = &summary.run {
        summary.updated_at = summary
            .updated_at
            .max(run.activity_at)
            .max(run.started_at * 1000)
            .max(run.finished_at.unwrap_or(0) * 1000);
    }
}

/// Selection and removal share a lock; removal and deployment share the chat
/// operation lock. A stale tab cannot admit a run after its workflow is hidden.
fn remove_or_restore_chat(workspaces: &Arc<Workspaces>, id: &str, removed: bool) -> (u16, Value) {
    let _selection = workspaces.selection.lock().expect("selection poisoned");
    if workspaces
        .history
        .lock()
        .expect("history poisoned")
        .is_main(id)
    {
        return (
            409,
            json!({"error": "The main chat cannot be archived or deleted."}),
        );
    }
    if !workspaces
        .history
        .lock()
        .expect("history poisoned")
        .conversations
        .iter()
        .any(|chat| chat.id == id)
    {
        return (404, json!({"error": "unknown chat"}));
    }
    if workspaces
        .history
        .lock()
        .expect("history poisoned")
        .is_deleted(id)
    {
        return (
            404,
            json!({"error": "This workflow was permanently deleted."}),
        );
    }
    let result = if removed {
        let context = match workspaces.get(id) {
            Ok(context) => context,
            Err(error) => return (404, json!({"error": error.to_string()})),
        };
        let _operation = context
            .chat_operation
            .lock()
            .expect("chat operation poisoned");
        // A send still delivering is not yet `busy`; wait for it.
        let _assistant = context.assistant.wait();
        if context.chat.lock().expect("chat poisoned").busy {
            return (
                409,
                json!({"error": "Wait for the assistant to finish before archiving this workflow."}),
            );
        }
        if context
            .runs
            .lock()
            .expect("runs poisoned")
            .values()
            .any(|run| run.status.holds_team())
        {
            return (
                409,
                json!({"error": "Stop this workflow before archiving it."}),
            );
        }
        workspaces
            .history
            .lock()
            .expect("history poisoned")
            .set_removed(id, true)
    } else {
        workspaces
            .history
            .lock()
            .expect("history poisoned")
            .set_removed(id, false)
    };
    match result {
        Ok(()) => (200, workspaces.list()),
        Err(error) => (500, json!({"error": error.to_string()})),
    }
}

/// Only archived, inactive workflows can be permanently deleted. Holding the
/// selection lock prevents a concurrent restore; the operation lock fences stale
/// chat/deploy requests that already obtained a cached context.
fn delete_archived_chat(workspaces: &Arc<Workspaces>, id: &str) -> (u16, Value) {
    let _selection = workspaces.selection.lock().expect("selection poisoned");
    {
        let history = workspaces.history.lock().expect("history poisoned");
        if !history.conversations.iter().any(|chat| chat.id == id) {
            return (404, json!({"error": "unknown chat"}));
        }
        if history.is_main(id) {
            return (
                409,
                json!({"error": "The main chat cannot be archived or deleted."}),
            );
        }
        if !history.is_removed(id) {
            return (
                409,
                json!({"error": "Archive this workflow before deleting it."}),
            );
        }
    }
    let context = workspaces
        .contexts
        .lock()
        .expect("workspaces poisoned")
        .get(id)
        .cloned();
    let _operation = context.as_ref().map(|context| {
        context
            .chat_operation
            .lock()
            .expect("chat operation poisoned")
    });
    if let Some(context) = &context {
        if context.chat.lock().expect("chat poisoned").busy
            || context
                .runs
                .lock()
                .expect("runs poisoned")
                .values()
                .any(|run| run.status.holds_team())
        {
            return (
                409,
                json!({"error": "Finish or stop active work before deleting this workflow."}),
            );
        }
    }
    let result = workspaces
        .history
        .lock()
        .expect("history poisoned")
        .delete_archived(id);
    match result {
        Ok(()) => (200, workspaces.list()),
        Err(error) => (500, json!({"error": error.to_string()})),
    }
}

/// Runtime-owned source of truth for approved builder workflows, shared by
/// messaging adapters. Names remain stable across connector/runtime restarts.
fn approved_workflows(workspaces: &Arc<Workspaces>) -> Value {
    let history = workspaces.history.lock().expect("history poisoned");
    let mut entries = Vec::new();
    for chat in &history.conversations {
        if history.is_removed(&chat.id) || history.is_deleted(&chat.id) {
            continue;
        }
        let Some(ea) = chat.ea_id else {
            continue;
        };
        if crate::ea_lifecycle::fenced(&workspaces.settings.omar_dir, ea) {
            continue;
        }
        for (team, request) in &chat.approved_workflows {
            let mut request = request.clone();
            request["conversation_id"] = json!(chat.id);
            entries.push(json!({
                "name":format!("web-{team}-{ea}"),
                "request":request,
                "outputPort":""
            }));
        }
    }
    json!(entries)
}

/// Selection remembers where to open next, without touching another OMAR agent.
fn messaging_chat(workspaces: &Arc<Workspaces>, body: &[u8]) -> (u16, Value) {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    struct Request {
        platform: String,
        account_id: String,
        #[serde(default)]
        fresh: bool,
    }
    let request: Request = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return (400, json!({"error":"Expected platform and accountId"})),
    };
    if !matches!(request.platform.as_str(), "slack" | "discord")
        || request.account_id.is_empty()
        || request.account_id.len() > 128
        || !request
            .account_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
    {
        return (400, json!({"error":"Invalid messaging identity"}));
    }
    // Serialize find/create with browser chat creation and OMAR agent allocation.
    let _selection = workspaces.selection.lock().expect("selection poisoned");
    let key = format!("{}:{}", request.platform, request.account_id);
    let title = if request.platform == "slack" {
        "Slack"
    } else {
        "Discord"
    };
    let id = match workspaces
        .history
        .lock()
        .expect("history poisoned")
        .select_messaging_chat(&key, title, request.fresh)
    {
        Ok(id) => id,
        Err(error) => return (500, json!({"error":error.to_string()})),
    };
    if let Err(error) = workspaces.get(&id) {
        return (500, json!({"error":error.to_string()}));
    }
    (200, json!({"id":id}))
}

fn select_chat(workspaces: &Arc<Workspaces>, id: Option<&str>) -> (u16, Value) {
    let _selection = workspaces.selection.lock().expect("selection poisoned");
    let selected = {
        let mut history = workspaces.history.lock().expect("history poisoned");
        if let Some(id) = id {
            let Some(chat) = history.conversations.iter().find(|chat| chat.id == id) else {
                return (404, json!({"error": "unknown chat"}));
            };
            if history.is_removed(id) {
                return (404, json!({"error": "unknown chat"}));
            }
            let omar_dir = &workspaces.settings.omar_dir;
            if chat
                .ea_id
                .is_some_and(|ea| crate::ea_lifecycle::fenced(omar_dir, ea))
            {
                return (410, json!({"error":"OMAR agent is deleting or deleted"}));
            }
        }
        if let Err(error) = history.select(id) {
            return (500, json!({"error": error.to_string()}));
        }
        history.active_id.clone()
    };
    let context = match workspaces.get(&selected) {
        Ok(context) => context,
        Err(error) => return (500, json!({"error": error.to_string()})),
    };
    let mut summary = workspaces
        .history
        .lock()
        .expect("history poisoned")
        .conversation(&selected)
        .summary();
    context.live_summary(&mut summary);
    (200, json!(summary))
}

/// Why the assistant, not running, cannot be launched for a message: its
/// CLI is not installed.
fn assistant_not_installed(context: &Context_) -> Option<String> {
    // tmux not answering is reported by the send itself.
    if !assistant_lost(context).unwrap_or(false) {
        return None;
    }
    crate::backend::not_installed(&context.command.lock().expect("command poisoned"))
}

fn send_to_ea(context: &Arc<Context_>, body: &[u8]) -> (u16, Value) {
    let operation = context
        .chat_operation
        .lock()
        .expect("chat operation poisoned");
    if context
        .history
        .lock()
        .expect("history poisoned")
        .is_removed(&context.conversation_id)
    {
        return (
            409,
            json!({"error": "Restore this workflow before continuing."}),
        );
    }
    if context.shutdown.load(Ordering::SeqCst) {
        return (503, json!({"error": "runtime is shutting down"}));
    }
    let request: ChatRequest = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(error) => return (400, json!({"error": format!("invalid request: {error}")})),
    };
    if request.text.trim().is_empty() {
        return (400, json!({"error": "message is empty"}));
    }
    // The selection is echoed into the OMAR agent's pane, so it is untrusted input of
    // unbounded size unless bounded here.
    if request.selection.len() > MAX_SELECTION {
        return (
            400,
            json!({"error": format!("selection names more than {MAX_SELECTION} components")}),
        );
    }
    if let Some(name) = request
        .selection
        .iter()
        .find(|name| name.is_empty() || name.len() > MAX_SELECTION_NAME)
    {
        return (
            400,
            json!({"error": format!("selected component name is empty or too long: '{name}'")}),
        );
    }
    if request
        .conversation_id
        .as_ref()
        .is_some_and(|id| id != &context.conversation_id)
    {
        return (
            409,
            json!({"error": "The active chat changed. Reopen it before sending."}),
        );
    }
    // A message sent mid-turn is delivered anyway: every backend's
    // delivery channel queues it behind the running turn.
    // Shown to the operator before the assistant is started or reached:
    // only delivery waits for it.
    let message = match context.publish_with_selection(
        ChatRole::Operator,
        request.text.clone(),
        false,
        None,
        request.selection.clone(),
    ) {
        Ok(message) => message,
        Err(error) => return (500, json!({"error": format!("{error:#}")})),
    };
    // Taken before the operation lock is released, so an earlier send is
    // delivered first, and archiving, approval and backend changes, which
    // take both locks, wait for this delivery as they waited for the send.
    let ticket = context.assistant.ticket();
    drop(operation);
    let _assistant = ticket.wait();
    // Asked now, not at publish: an earlier send or the chat's opening may
    // have relaunched the assistant or given it the context meanwhile.
    let ready = assistant_lost(context).and_then(|lost| {
        if lost {
            // A turn it was on ended with it, whether or not it comes back.
            context.chat.lock().expect("chat poisoned").busy = false;
            let command = context.command.lock().expect("command poisoned").clone();
            wait_relaunched(&relaunch_ea(context, &command, false)?)?;
            context.chat.lock().expect("chat poisoned").needs_relaunch = false;
        }
        Ok(())
    });
    if let Err(error) = ready {
        context.chat.lock().expect("chat poisoned").undelivered += 1;
        let why = launch_failure(&error);
        return (
            502,
            json!({"error": format!("could not resume assistant: {why}"), "restart": true}),
        );
    }
    let (needs_context, was_busy) = {
        let chat = context.chat.lock().expect("serve chat poisoned");
        (chat.needs_context, chat.busy)
    };
    let resume = if needs_context {
        let history = context.history.lock().expect("history poisoned");
        match history.resume_before(&context.conversation_id, message.sequence) {
            Ok(resume) => resume,
            Err(error) => return (500, json!({"error": error.to_string()})),
        }
    } else {
        String::new()
    };
    context.chat.lock().expect("serve chat poisoned").busy = true;
    // Counted before delivery: the sign-in can fail as soon as it arrives.
    let watch = TurnWatch::start(context);
    match deliver_to_ea(
        context,
        &format!("{resume}{}", request.text),
        &request.selection,
    ) {
        Ok(()) => {
            {
                let mut chat = context.chat.lock().expect("serve chat poisoned");
                chat.needs_context = false;
                chat.undelivered = 0;
            }
            if let Some(watch) = watch {
                watch.spawn(context.clone());
            }
            (202, json!(message))
        }
        Err(error) => {
            // A failed queued message leaves the turn it queued behind running.
            let watching = {
                let mut chat = context.chat.lock().expect("serve chat poisoned");
                chat.busy = was_busy;
                chat.undelivered += 1;
                chat.watching
            };
            let client = TmuxClient::new("");
            let session = crate::ea::ea_manager_session(context.ea_id, &context.session_prefix);
            // It may have stopped just now, and then its pane says why.
            let why = match client.check_launch_alive(&session) {
                Err(stopped) if launches_assistant(context) => launch_failure(&stopped),
                _ => format!("{error:#}"),
            };
            if !watching {
                client.hold_on_exit(&session, false);
            }
            (
                502,
                json!({"error": why, "restart": launches_assistant(context)}),
            )
        }
    }
}

/// An image's extension, judged by its leading bytes rather than a header the
/// sender chose. Only recognized images get inline previews.
fn image_extension(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

/// Save a file the operator attached into this chat's state directory and
/// answer with its absolute path, which the composer appends to the message.
/// The name is random, so an upload never overwrites anything.
fn save_attachment(
    context: &Arc<Context_>,
    body: &[u8],
    requested_extension: &str,
) -> (u16, Value) {
    let extension = image_extension(body).unwrap_or_else(|| {
        if valid_attachment_extension(requested_extension)
            && !matches!(requested_extension, "png" | "jpg" | "gif" | "webp")
        {
            requested_extension
        } else {
            "bin"
        }
    });
    let dir = crate::ea::ea_state_dir(context.ea_id, &context.omar_dir).join("attachments");
    let path = dir.join(format!("{}.{extension}", Uuid::new_v4()));
    match fs::create_dir_all(&dir)
        .and_then(|()| fs::write(&path, body))
        .and_then(|()| std::path::absolute(&path))
    {
        Ok(path) => (201, json!({ "path": path })),
        Err(error) => (
            500,
            json!({"error": format!("could not save file: {error}")}),
        ),
    }
}

fn valid_attachment_extension(extension: &str) -> bool {
    !extension.is_empty()
        && extension.len() <= 20
        && extension
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// Where a saved attachment lives, and its type, for a name exactly as
/// `save_attachment` makes them: `<uuid>.<extension>`. Any other name,
/// a path or `..` included, names nothing, so only that directory is served.
fn attachment_file(context: &Context_, name: &str) -> Option<(PathBuf, &'static str)> {
    let (stem, extension) = name.split_once('.')?;
    let content_type = match extension {
        "png" => "image/png",
        "jpg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ if valid_attachment_extension(extension) => "application/octet-stream",
        _ => return None,
    };
    let uuid = Uuid::parse_str(stem).ok()?;
    (uuid.hyphenated().to_string() == stem).then(|| {
        (
            crate::ea::ea_state_dir(context.ea_id, &context.omar_dir)
                .join("attachments")
                .join(name),
            content_type,
        )
    })
}

/// Copy the files a reply attaches into this chat's state directory, each as
/// `files/<uuid>/<name>`, so the operator downloads what was sent even after the
/// agent moves or edits the original. Only regular files up to
/// `MAX_FILE_BYTES` are taken; on any refusal nothing is kept.
fn keep_files(context: &Context_, paths: &[PathBuf]) -> Result<Vec<ChatFile>> {
    let dir = crate::ea::ea_state_dir(context.ea_id, &context.omar_dir).join("files");
    let mut kept: Vec<ChatFile> = Vec::new();
    let result = paths.iter().try_for_each(|path| {
        let file =
            keep_file(&dir, path).with_context(|| format!("cannot attach {}", path.display()))?;
        kept.push(file);
        Ok(())
    });
    if let Err(error) = result {
        for file in &kept {
            let _ = fs::remove_dir_all(dir.join(&file.id));
        }
        return Err(error);
    }
    Ok(kept)
}

fn keep_file(dir: &Path, path: &Path) -> Result<ChatFile> {
    use std::os::unix::fs::OpenOptionsExt;
    anyhow::ensure!(path.is_absolute(), "give an absolute path");
    let name = path
        .file_name()
        .context("the path names no file")?
        .to_string_lossy()
        .into_owned();
    // NONBLOCK: a FIFO in the file's place must not hang the reply.
    let source = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(path)?;
    let metadata = source.metadata()?;
    anyhow::ensure!(metadata.is_file(), "not a regular file");
    anyhow::ensure!(
        metadata.len() <= MAX_FILE_BYTES,
        "{} bytes is over the {MAX_FILE_BYTES}-byte limit",
        metadata.len()
    );
    let id = Uuid::new_v4().hyphenated().to_string();
    let target = dir.join(&id);
    fs::create_dir_all(&target)?;
    let copied = fs::File::create_new(target.join(&name))
        .and_then(|mut copy| std::io::copy(&mut source.take(MAX_FILE_BYTES + 1), &mut copy));
    match copied {
        Ok(size) if size <= MAX_FILE_BYTES => Ok(ChatFile { id, name, size }),
        Ok(_) => {
            let _ = fs::remove_dir_all(&target);
            bail!("the file grew past the {MAX_FILE_BYTES}-byte limit")
        }
        Err(error) => {
            let _ = fs::remove_dir_all(&target);
            Err(error.into())
        }
    }
}

/// A kept reply file, by the id `keep_files` gave it. Any other id, a path or
/// `..` included, names nothing, so only that directory is served.
fn chat_file(context: &Context_, id: &str) -> Option<(PathBuf, String)> {
    let uuid = Uuid::parse_str(id).ok()?;
    if uuid.hyphenated().to_string() != id {
        return None;
    }
    let dir = crate::ea::ea_state_dir(context.ea_id, &context.omar_dir)
        .join("files")
        .join(id);
    let entry = fs::read_dir(&dir).ok()?.next()?.ok()?;
    entry.file_type().ok()?.is_file().then(|| {
        (
            entry.path(),
            entry.file_name().to_string_lossy().into_owned(),
        )
    })
}

/// The type a downloaded file is served as, judged by its name, and whether a
/// browser may show it in place. Only types that cannot run script on this
/// origin are shown inline; everything else, HTML and SVG included, is
/// `application/octet-stream` and only ever saved.
fn download_type(name: &str) -> (&'static str, bool) {
    let extension = Path::new(name)
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    match extension.as_str() {
        "pdf" => ("application/pdf", true),
        "png" => ("image/png", true),
        "jpg" | "jpeg" => ("image/jpeg", true),
        "gif" => ("image/gif", true),
        "webp" => ("image/webp", true),
        "txt" | "md" | "csv" | "log" | "json" => ("text/plain; charset=utf-8", true),
        _ => ("application/octet-stream", false),
    }
}

/// `Content-Disposition` for `name`: inline to open in the browser, else
/// attachment to save. RFC 6266: an ASCII fallback, and the exact name as
/// UTF-8 in `filename*`.
fn content_disposition(name: &str, inline: bool) -> String {
    let fallback: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_graphic() && c != '"' && c != '\\' || c == ' ' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let encoded: String = name
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    format!(
        "{}; filename=\"{fallback}\"; filename*=UTF-8''{encoded}",
        if inline { "inline" } else { "attachment" }
    )
}

/// Percent-decode one query value (`+` is a space, as forms send it).
fn query_value(query: &str, key: &str) -> Option<String> {
    let raw = query
        .split('&')
        .find_map(|field| field.strip_prefix(key)?.strip_prefix('='))?;
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        match bytes[at] {
            b'%' => {
                let hex = std::str::from_utf8(bytes.get(at + 1..at + 3)?).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                at += 3;
            }
            b'+' => {
                out.push(b' ');
                at += 1;
            }
            byte => {
                out.push(byte);
                at += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

/// Mark the message so the OMAR agent knows where it came from and how to answer.
///
/// The system prompt alone is not enough: delivered into a pane, an operator
/// message is indistinguishable from any other, and the OMAR agent answers in the
/// terminal where nobody is looking. Topology agents get an `OMAR INVOCATION`
/// envelope for the same reason.
///
/// `by_reply` is whether the reply that ends its turn is its answer.
fn mission_control_envelope(
    text: &str,
    selection: &[String],
    live: Option<&LiveRun>,
    by_reply: bool,
) -> String {
    // Named on their own line so the OMAR agent can tell the operator's words from the
    // components they had highlighted while writing them.
    let selected = if selection.is_empty() {
        String::new()
    } else {
        format!(
            "The operator has selected these components in the diagram: {}. \
             When they say \"this\" or \"these\", that is what they mean.\n\n",
            selection.join(", ")
        )
    };
    let (answer, also, ask) = if by_reply {
        (
            "Your final message is your answer, and goes to the chat by itself. For a note on the \
             way, or a question you cannot go on without, call the MCP tool `omar_reply` on the \
             MCP server named \"omar\". ",
            "",
            format!("\n\n{}", crate::mcp::ANSWER_ASK),
        )
    } else {
        (
            "Answer by CALLING THE MCP TOOL `omar_reply` on the MCP server named \"omar\". ",
            "Every question, status update, and answer must also go through `omar_reply`. ",
            String::new(),
        )
    };
    format!(
        "OMAR MISSION CONTROL\n\
         {answer}\
         Your backend may list it as `omar__omar_reply` or `mcp__omar__omar_reply`. \
         It is an MCP tool call, NOT a shell command: there is no `omar_reply` \
         executable, and the `omar` CLI cannot send it. Do not search your PATH for it.\n\
         The operator is in Mission Control and can inspect this terminal. {also}\
         Be proactive: explain the next action, expected output and manual handoffs. \
         For a runtime failure, announce that you are trying to solve it, inspect \
         the evidence, attempt safe repairs, and report verified results and next steps. \
         For setup guidance, distinguish what is verified fixed from the current blocker. \
         Give one primary action, its exact location, and the check that proves it worked. \
         Use only available controls; do not invent setup buttons or ask for secrets in chat. \
         If terminal setup is necessary, identify the actual shell and runtime session, \
         give concrete instructions, and explain persistence and restart effects.\n\
         To offer a workflow, call the MCP tool `omar_propose_design` with a complete \
         OMAR program. Include companion files in `files`, keyed by their relative paths \
         (for example schemas/decision.json), so imported types compile. The entry \
         source is program.omar. Prefer optional // @title and // @desc comments directly above each task or reaction. The operator approves and runs it; you do not.\n\n\
         When asked how to get started, invite the operator to describe a workflow \
         they want to automate, from development to marketing and beyond. Lead with \
         concrete developer examples: a GitHub issue into a tested pull request, \
         fixing failing CI builds; then a product release into launch emails and \
         social posts. Explain that you will work out the steps and agents and \
         propose an implementation to review and run. Ask focused questions only \
         where needed; do not require a full workflow checklist up front.\n\n\
         {live}{selected}{text}{ask}",
        live = live.map(ToString::to_string).unwrap_or_default(),
    )
}

/// The run an operator's message may be about, while it still has a program
/// to change.
struct LiveRun {
    team: String,
    status: String,
    program: PathBuf,
}

impl std::fmt::Display for LiveRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "The workflow `{team}` is {status}; the program it runs is {program}. \
             To change it, edit that program and propose the complete result with \
             `omar_propose_design`, keeping `main {team}`. The operator applies it to \
             the live run, which keeps its state and files.\n\n",
            team = self.team,
            status = self.status,
            program = self.program.display(),
        )
    }
}

/// This chat's run, if it is running or paused.
fn live_run(context: &Context_) -> Option<LiveRun> {
    let id = context
        .chat
        .lock()
        .expect("serve chat poisoned")
        .latest_run
        .clone()?;
    let record = context
        .runs
        .lock()
        .expect("serve runs poisoned")
        .get(&id)?
        .clone();
    if !matches!(
        record.status,
        RunStatus::Starting | RunStatus::Running | RunStatus::Pausing | RunStatus::Paused
    ) {
        return None;
    }
    let run_dir = crate::ea::ea_state_dir(context.ea_id, &context.omar_dir)
        .join("serve")
        .join(&id);
    Some(LiveRun {
        team: record.team,
        status: crate::diagram::wire_name(&record.status).unwrap_or_default(),
        program: staged_program(&run_dir)?,
    })
}

/// How much of the assistant's pane a [`TurnWatch`] reads.
const SIGN_IN_SCROLLBACK: i32 = 500;
/// How often a [`TurnWatch`] looks at it.
const TURN_POLL: Duration = Duration::from_secs(2);

/// Watches a waiting turn for an assistant that can no longer answer, which
/// the chat would otherwise wait on forever: its process ended (its terminal
/// closed, or its CLI could not start after all), or its CLI lost its sign-in
/// and sits on its login prompt. Of signed-out lines only those that appear
/// after delivery count: an old error still on screen says nothing about
/// this turn.
struct TurnWatch {
    client: TmuxClient,
    session: String,
    /// The backend, if it reports a lost sign-in.
    backend: Option<&'static dyn crate::backend::Backend>,
    /// How many signed-out lines the pane showed when last read.
    seen: usize,
}

impl TurnWatch {
    /// `None` when the assistant is not running.
    pub(super) fn start(context: &Context_) -> Option<Self> {
        let client = TmuxClient::new(crate::ea::ea_prefix(context.ea_id, &context.session_prefix));
        let session = crate::ea::ea_manager_session(context.ea_id, &context.session_prefix);
        let command = context.command.lock().expect("command poisoned").clone();
        let backend = client
            .session_backend(&session)
            .as_deref()
            .and_then(crate::backend::by_name)
            .or_else(|| crate::backend::detect(&command))
            .filter(|backend| backend.reports_signed_out());
        let mut watch = Self {
            client,
            session,
            backend,
            seen: 0,
        };
        watch.seen = watch.count()?;
        Some(watch)
    }

    /// Signed-out lines on the pane now; `None` once the pane is gone.
    fn count(&self) -> Option<usize> {
        let screen = self
            .client
            .capture_pane_plain(&self.session, SIGN_IN_SCROLLBACK)
            .ok()?;
        let signed_out = |line: &&str| self.backend.is_some_and(|b| b.signed_out_line(line));
        Some(screen.lines().filter(signed_out).count())
    }

    /// The backend whose signed-out line appeared since the last read. Fewer
    /// than before means old ones scrolled out of reach; the count restarts
    /// there.
    fn signed_out(&mut self) -> Option<&'static dyn crate::backend::Backend> {
        let now = self.count()?;
        let appeared = now > self.seen;
        self.seen = now;
        self.backend.filter(|_| appeared)
    }

    /// Ends the turn if the assistant's process has ended.
    fn end_if_stopped(&self, context: &Context_) -> Result<()> {
        if !matches!(assistant_live(context), Ok(false)) {
            return Ok(());
        }
        // Asked again once nobody is starting or stopping it.
        let _assistant = context.assistant.wait();
        if !context.chat.lock().expect("chat poisoned").busy || assistant_live(context)? {
            return Ok(());
        }
        let why = match self.client.check_launch_alive(&self.session) {
            Err(error) => stopped(&error),
            // tmux answers for a session that is gone as for a running one.
            Ok(()) => Stopped::Reason("its terminal closed".into()),
        };
        context
            .publish_stopped(&why, &peek_waiting(context))
            .map(drop)
    }

    /// Watches the pane until the turn ends, ending it if the assistant
    /// cannot. One watch per chat: a message sent mid-turn joins the running
    /// one.
    pub(super) fn spawn(mut self, context: Arc<Context_>) {
        {
            let mut chat = context.chat.lock().expect("chat poisoned");
            if chat.watching {
                return;
            }
            chat.watching = true;
        }
        thread::spawn(move || {
            loop {
                // Each time: a relaunch meanwhile has a pane of its own.
                self.client.hold_on_exit(&self.session, true);
                thread::sleep(TURN_POLL);
                {
                    // Under the lock a send marks the chat busy with, so its
                    // turn is watched by this watch or by a new one.
                    let mut chat = context.chat.lock().expect("chat poisoned");
                    if context.shutdown.load(Ordering::SeqCst) || !chat.busy {
                        chat.watching = false;
                        break;
                    }
                }
                let ended = match self.signed_out() {
                    Some(backend) => context.end_turn(signed_out_notice(backend)).map(drop),
                    None => self.end_if_stopped(&context),
                };
                if let Err(error) = ended {
                    eprintln!("Could not end a turn the assistant cannot: {error:#}");
                }
            }
            self.client.hold_on_exit(&self.session, false);
        });
    }
}

/// Lines of a stopped assistant's terminal shown as why it stopped.
const FAILURE_LINES: usize = 5;

/// Why an assistant is not running.
enum Stopped {
    /// What it reported, or how it could not be launched.
    Reason(String),
    /// Its CLI exited, saying at most this, which its terminal last showed.
    Exited(String),
}

/// Why the assistant is not running. A turn or launch that failed ends the
/// protocol runner with the reason; when that is only that the CLI exited, the
/// CLI's own last lines say more.
fn stopped(error: &anyhow::Error) -> Stopped {
    let Some(exited) = error.downcast_ref::<crate::tmux::Exited>() else {
        return Stopped::Reason(format!("{error:#}"));
    };
    let Some((status, output)) = &exited.held else {
        return Stopped::Reason("its terminal closed".into());
    };
    const ENDED: &str = " protocol session ended: ";
    let lines: Vec<_> = output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    let ended = lines
        .iter()
        .position(|line| line.starts_with("OMAR ") && line.contains(ENDED));
    let reason = ended
        .and_then(|at| lines[at].split_once(ENDED))
        .map(|e| e.1);
    let exited = |reason: &str| reason.contains(" exited") || reason.contains("stream closed");
    // Since the last turn that ended well. The CLI may speak before the
    // runner says it is ready.
    let said = &lines[..ended.unwrap_or(lines.len())];
    let turns = said
        .iter()
        .rposition(|line| line.starts_with("[OMAR turn complete"));
    let said: Vec<_> = said[turns.map_or(0, |at| at + 1)..]
        .iter()
        .copied()
        .filter(|line| !(line.starts_with("OMAR ") && line.contains(" protocol session ready")))
        .collect();
    match reason {
        Some(reason) if said.is_empty() || !exited(reason) => {
            return Stopped::Reason(reason.into())
        }
        None if said.is_empty() => {
            return Stopped::Reason(format!("it exited (status {status}) without a word"))
        }
        _ => {}
    }
    let last = said[said.len().saturating_sub(FAILURE_LINES)..].join("\n");
    Stopped::Exited(format!("{last} (status {status})"))
}

/// `stopped` as one text, cause first.
fn launch_failure(error: &anyhow::Error) -> String {
    match stopped(error) {
        Stopped::Reason(text) | Stopped::Exited(text) => text,
    }
}

/// What the operator is told when the assistant's sign-in is lost mid-turn.
fn signed_out_notice(backend: &dyn crate::backend::Backend) -> String {
    let name = backend.kind().name();
    format!(
        "**The assistant is signed out of {name}**, so it cannot answer. \
         Sign it in again: run `omar connect {name} --replace`, or open its \
         terminal (Inspect terminal, beside the message box) and sign in there. Or choose another \
         connected assistant from the backend menu. Then send your message again."
    )
}

/// The operator pressed Esc on a waiting turn: interrupt the assistant, as
/// Esc does in Claude Code, so it stops working instead of replying later,
/// and end the turn with an "Interrupted" line. Quiet when no turn waits.
fn stop_waiting(context: &Arc<Context_>) -> (u16, Value) {
    let _operation = context
        .chat_operation
        .lock()
        .expect("chat operation poisoned");
    if !context.chat.lock().expect("serve chat poisoned").busy {
        return (200, json!({"busy": false}));
    }
    let text = match interrupt_assistant(context) {
        Ok((_, Interrupt::Stopped | Interrupt::Keys(_) | Interrupt::Idle)) => "Interrupted".into(),
        Ok((name, Interrupt::Unsupported)) => {
            format!("Interrupted · {name} has no interrupt OMAR can send, so it may still reply")
        }
        Err(error) => {
            eprintln!("Could not interrupt the assistant: {error:#}");
            format!("Interrupted · could not stop the assistant ({error:#}), so it may still reply")
        }
    };
    match context.publish_status(text, true, true) {
        Ok(_) => (200, json!({"busy": false})),
        Err(error) => (500, json!({"error": format!("{error:#}")})),
    }
}

/// Interrupt the assistant's running turn through its backend: a key its
/// pane offers, or the backend's own channel. Says which backend it was.
fn interrupt_assistant(context: &Context_) -> Result<(&'static str, Interrupt)> {
    let client = TmuxClient::new(crate::ea::ea_prefix(context.ea_id, &context.session_prefix));
    let session = crate::ea::ea_manager_session(context.ea_id, &context.session_prefix);
    if !client.has_session(&session)? {
        return Ok(("the assistant", Interrupt::Idle));
    }
    let command = context.command.lock().expect("command poisoned").clone();
    let Some(backend) = client
        .session_backend(&session)
        .as_deref()
        .and_then(crate::backend::by_name)
        .or_else(|| crate::backend::detect(&command))
    else {
        return Ok(("the assistant", Interrupt::Unsupported));
    };
    let stamp = client.session_delivery(&session);
    let target = crate::backend::Target {
        name: &session,
        pane_pid: client.get_pane_pid(&session)?,
        stamp: stamp.as_deref(),
    };
    let screen = client.capture_viewport(&session).unwrap_or_default();
    let interrupt = backend.interrupt(&target, &screen)?;
    if let Interrupt::Keys(keys) = interrupt {
        client.send_keys(&session, keys)?;
    }
    Ok((backend.kind().name(), interrupt))
}

fn deliver_to_ea(context: &Arc<Context_>, text: &str, selection: &[String]) -> Result<()> {
    let client = TmuxClient::new(crate::ea::ea_prefix(context.ea_id, &context.session_prefix));
    let session = crate::ea::ea_manager_session(context.ea_id, &context.session_prefix);
    if !client.has_session(&session)? {
        if launches_assistant(context) {
            bail!("the assistant's terminal closed before it got the message");
        }
        bail!(no_assistant(context));
    }
    let live = live_run(context);
    let envelope = |by_reply| mission_control_envelope(text, selection, live.as_ref(), by_reply);
    // Under the protocol runner the operator's message is marked as theirs,
    // and joins a running turn when the backend can take it mid-turn.
    if let Some(socket) = client
        .session_delivery(&session)
        .and_then(|stamp| crate::backend::managed::from_stamp(&stamp))
        .filter(|socket| socket.exists())
    {
        // A tool's answer goes back to the model, which reads the whole
        // conversation again just to end its turn, and the runner gives the
        // chat the last message. Claude Code's turn ends at the tool.
        let by_reply = client.session_backend(&session).as_deref() != Some("claude");
        return crate::backend::managed::deliver(&socket, &envelope(by_reply), true);
    }
    client.deliver_prompt(&session, &envelope(false), &DeliveryOptions::default())?;
    Ok(())
}

/// The main chat's assistant's view of the other chats, and how it starts
/// new ones (`omar_list_chats`, `omar_read_chat`, `omar_start_chat`). Only
/// the main chat's token reaches these; nothing here sends to, runs or
/// stops an existing chat.
fn agent_chats(
    workspaces: &Arc<Workspaces>,
    context: &Arc<Context_>,
    route: &str,
    body: &[u8],
) -> (u16, Value) {
    if !context.main {
        return (
            403,
            json!({"error": "Only the main chat can read or start other chats."}),
        );
    }
    let body: Value = serde_json::from_slice(body).unwrap_or(Value::Null);
    match route {
        AGENT_CHATS_ROUTE => {
            let listing = workspaces.list();
            let contexts = workspaces
                .contexts
                .lock()
                .expect("workspaces poisoned")
                .clone();
            let chats: Vec<Value> = listing["conversations"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|chat| chat["main"] != true)
                .map(|chat| {
                    let id = chat["id"].as_str().unwrap_or_default();
                    let blocked = contexts.get(id).map_or(0, |context| blocked_count(context));
                    agent_chat_summary(chat, blocked)
                })
                .collect();
            (200, json!({"chats": chats}))
        }
        AGENT_CHAT_READ_ROUTE => {
            let Some(id) = body["id"].as_str() else {
                return (400, json!({"error": "id is required"}));
            };
            let limit = body["limit"].as_u64().unwrap_or(20).clamp(1, 50) as usize;
            let history = workspaces.history.lock().expect("history poisoned");
            let Some(chat) = history
                .conversations
                .iter()
                .find(|chat| chat.id == id && !chat.main)
                .filter(|chat| !history.is_removed(&chat.id) && !history.is_deleted(&chat.id))
            else {
                return (
                    404,
                    json!({"error": "unknown chat; list chats for their ids"}),
                );
            };
            let (page, more) = chat.page(None, limit);
            let messages: Vec<Value> = page
                .iter()
                .map(|message| {
                    let text: String = message.text.chars().take(4000).collect();
                    json!({
                        "role": message.role,
                        "text": text,
                        "progress": message.progress,
                        "question": message.question,
                        "proposed_design": message.design.is_some(),
                    })
                })
                .collect();
            let mut summary = chat.summary();
            drop(history);
            if let Some(context) = workspaces
                .contexts
                .lock()
                .expect("workspaces poisoned")
                .get(id)
            {
                context.live_summary(&mut summary);
            }
            let blocked = workspaces
                .contexts
                .lock()
                .expect("workspaces poisoned")
                .get(id)
                .cloned()
                .map_or(0, |context| blocked_count(&context));
            let mut answer = agent_chat_summary(&json!(summary), blocked);
            answer["messages"] = json!(messages);
            answer["older_messages"] = json!(more);
            (200, answer)
        }
        AGENT_CHAT_START_ROUTE => {
            let Some(request) = body["request"]
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
            else {
                return (400, json!({"error": "request is required"}));
            };
            let name = body["name"]
                .as_str()
                .map(str::trim)
                .filter(|n| !n.is_empty());
            if name.is_some_and(|name| name.chars().count() > 120) {
                return (400, json!({"error": "Enter a name of 1–120 characters."}));
            }
            if context.shutdown.load(Ordering::SeqCst) {
                return (503, json!({"error": "runtime is shutting down"}));
            }
            let id = {
                let _selection = workspaces.selection.lock().expect("selection poisoned");
                let mut history = workspaces.history.lock().expect("history poisoned");
                match history.create(name) {
                    Ok(id) => id,
                    Err(error) => return (500, json!({"error": format!("{error:#}")})),
                }
            };
            let link = chat_link(&id);
            let chat = match workspaces.get(&id) {
                Ok(chat) => chat,
                Err(error) => return (500, json!({"error": format!("{error:#}")})),
            };
            // The request is the new chat's first message, as if the operator
            // had sent it there, and starts that chat's own assistant.
            let message = json!({"text": request}).to_string();
            match send_to_ea(&chat, message.as_bytes()) {
                (status, _) if status < 400 => (
                    200,
                    json!({"id": id, "name": name.unwrap_or(request), "link": link}),
                ),
                (status, answer) => (
                    status,
                    json!({"error": format!(
                        "Created chat {link}, but its assistant did not get the request: {}. \
                         The operator can open it and send the request again.",
                        answer["error"].as_str().unwrap_or("unknown error")
                    ), "id": id, "link": link}),
                ),
            }
        }
        _ => (404, json!({"error": "not found"})),
    }
}

const AGENT_CHATS_ROUTE: &str = "/v1/agent/chats";
const AGENT_CHAT_READ_ROUTE: &str = "/v1/agent/chats/read";
const AGENT_CHAT_START_ROUTE: &str = "/v1/agent/chats/start";

/// Routes only an OMAR agent calls, authenticated by the token in the body.
fn is_agent_route(route: &str) -> bool {
    matches!(
        route,
        "/v1/agent/reply"
            | "/v1/agent/proposals"
            | "/v1/agent/properties"
            | AGENT_CHATS_ROUTE
            | AGENT_CHAT_READ_ROUTE
            | AGENT_CHAT_START_ROUTE
    )
}

/// How many of a chat's agents, its assistant included, wait on a prompt.
fn blocked_count(context: &Context_) -> usize {
    let blocked = blocked_agents(context);
    blocked["agents"].as_array().map_or(0, Vec::len) + usize::from(!blocked["assistant"].is_null())
}

/// Where Mission Control opens a chat: a link relative to the page.
fn chat_link(id: &str) -> String {
    format!("?chat={id}")
}

/// One chat as the main chat's assistant sees it: what it is, how it stands,
/// and whether it waits on the operator.
fn agent_chat_summary(chat: &Value, blocked: usize) -> Value {
    let id = chat["id"].as_str().unwrap_or_default();
    let run = &chat["run"];
    let status = if !run.is_null() {
        run["status"].as_str().unwrap_or("unknown").to_string()
    } else if chat["busy"] == true {
        "thinking".into()
    } else if chat["awaiting_input"] == true {
        "input_needed".into()
    } else {
        "draft".into()
    };
    let needs_operator = chat["awaiting_input"] == true || status == "failed" || blocked > 0;
    json!({
        "id": id,
        "name": chat["workflow_name"].as_str().or(chat["title"].as_str()),
        "status": status,
        "needs_operator": needs_operator,
        "awaiting_answer": chat["awaiting_input"],
        "blocked_prompts": blocked,
        "run": if run.is_null() { Value::Null } else {
            json!({"team": run["team"], "status": run["status"], "error": run["error"]})
        },
        "last_activity_ms": chat["updated_at"],
        "message_count": chat["message_count"],
        "link": chat_link(id),
    })
}

fn agent_reply(context: &Arc<Context_>, body: &[u8]) -> (u16, Value) {
    let _operation = context
        .chat_operation
        .lock()
        .expect("chat operation poisoned");
    let mut reply: AgentReply = match serde_json::from_slice(body) {
        Ok(reply) => reply,
        Err(error) => return (400, json!({"error": format!("invalid request: {error}")})),
    };
    if reply.token != *context.agent_token.lock().expect("agent token poisoned") {
        return (403, json!({"error": "forbidden"}));
    }
    if reply.closing && !context.awaits_answer() {
        return (200, json!({"status": "answered"}));
    }
    let answer = if reply.progress || reply.question || (reply.closing && !reply.asked) {
        // Notes, questions and unprompted closing words can quote any JSON.
        Ok(None)
    } else {
        crate::mcp::answer_in(&reply.text, reply.closing)
    };
    match answer {
        Ok(None) => {}
        Ok(Some((text, files))) => {
            reply.text = text;
            reply.files.extend(files);
        }
        Err(error) => {
            return (
                400,
                json!({"error": format!("cannot read your answer: {error}")}),
            );
        }
    }
    // A tool call or a requested final answer can still supply a missing file.
    let can_retry = !reply.closing || reply.asked;
    let links_a_file = reply.text.contains("](file:") || reply.text.contains("](<file:");
    if links_a_file && reply.files.is_empty() && !reply.progress && can_retry {
        let error =
            "the text links a file, but none is attached: give its absolute path in `files`";
        return (400, json!({ "error": error }));
    }
    let files = match keep_files(context, &reply.files) {
        Ok(files) => files,
        Err(error) => return (400, json!({"error": format!("{error:#}")})),
    };
    // A question ends the turn: it is never a note in passing.
    let question = reply.question && !reply.progress;
    match context.publish_message(ChatMessage {
        sequence: 0,
        role: ChatRole::Assistant,
        text: reply.text,
        progress: reply.progress,
        runtime: false,
        ends_turn: false,
        interrupted: false,
        restart: false,
        question,
        design: None,
        selection: Vec::new(),
        files,
        agent_seq: None,
        at: None,
    }) {
        Ok(_) => {
            if !reply.progress {
                recovery::kick(context);
            }
            (202, json!({"status": "delivered"}))
        }
        Err(error) => (500, json!({"error": format!("{error:#}")})),
    }
}

/// A proposal is a program the operator has not approved. It is published to
/// the conversation and nothing more — only the operator can start a run.
fn agent_proposal(context: &Arc<Context_>, body: &[u8]) -> (u16, Value) {
    let _operation = context
        .chat_operation
        .lock()
        .expect("chat operation poisoned");
    let proposal: AgentProposal = match serde_json::from_slice(body) {
        Ok(proposal) => proposal,
        Err(error) => return (400, json!({"error": format!("invalid request: {error}")})),
    };
    if proposal.token != *context.agent_token.lock().expect("agent token poisoned") {
        return (403, json!({"error": "forbidden"}));
    }
    // Compile before publishing. The operator never sees an unbuildable
    // program, and the OMAR agent gets the compiler's diagnostic back as its tool
    // result, so it can correct the program itself.
    let state = match compile_preview(&proposal.program, &proposal.files) {
        Ok(state) => state,
        Err(error) => return (400, json!({"error": format!("{error:#}")})),
    };
    // The same for inputs a run would be refused for. A change to a live run
    // needs none: that run has its inputs.
    let live = find_active_run(
        &context.runs.lock().expect("serve runs poisoned"),
        &state.team,
    )
    .is_some();
    if !live {
        if let Err(error) = encode_inputs(&state, &proposal.inputs)
            .and_then(|inputs| topology::parse_inputs(&state, &inputs))
            .and_then(|inputs| topology::check_tasks_start(&state, &inputs))
        {
            return (400, json!({"error": format!("{error:#}")}));
        }
    }
    // Proved here rather than taken on trust: the operator is shown Lean's
    // verdict on this program, whatever the assistant believed.
    let properties = if proposal.properties.is_empty() {
        Vec::new()
    } else {
        match prove_properties(
            &proposal.program,
            &proposal.files,
            &proposal.lemmas,
            &proposal.properties,
        ) {
            Ok(verdicts) => verdicts,
            Err(error) => return (400, json!({"error": error})),
        }
    };
    if let Err(error) = context.publish(
        ChatRole::Assistant,
        proposal.summary,
        false,
        Some(ProposedDesign {
            program: proposal.program,
            files: proposal.files,
            inputs: proposal.inputs,
            preview: crate::diagram::DiagramSnapshot::from_vm_state(&state),
            lemmas: proposal.lemmas,
            properties,
        }),
    ) {
        return (500, json!({"error": format!("{error:#}")}));
    }
    recovery::kick(context);
    (202, json!({"status": "proposed"}))
}

/// Lean's verdict on each property of `program`.
fn prove_properties(
    program: &str,
    files: &BTreeMap<String, String>,
    lemmas: &str,
    properties: &[crate::properties::Property],
) -> std::result::Result<Vec<crate::properties::PropertyVerdict>, String> {
    let staged = stage_program(program, None, files).map_err(|(_, problem)| {
        problem["errors"][0]
            .as_str()
            .or(problem["error"].as_str())
            .unwrap_or("the program could not be staged")
            .to_string()
    })?;
    let outcome = crate::properties::prove(&staged.path, lemmas, properties);
    staged.finish(outcome)
}

/// Check properties without proposing anything: how the assistant works a
/// proof out, and how the operator re-checks after editing the program.
fn check_properties(context: &Arc<Context_>, body: &[u8], agent: bool) -> (u16, Value) {
    let request: PropertyCheck = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(error) => return (400, json!({"error": format!("invalid request: {error}")})),
    };
    if agent && request.token != *context.agent_token.lock().expect("agent token poisoned") {
        return (403, json!({"error": "forbidden"}));
    }
    match prove_properties(
        &request.program,
        &request.files,
        &request.lemmas,
        &request.properties,
    ) {
        Ok(verdicts) => (200, json!({"verdicts": verdicts})),
        Err(error) => (400, json!({"error": error})),
    }
}

fn compile_preview(program: &str, files: &BTreeMap<String, String>) -> Result<VmState> {
    let staged =
        stage_program(program, None, files).map_err(|(_, problem)| anyhow::anyhow!("{problem}"))?;
    let outcome = topology::load_staged_program(&staged.path)
        .and_then(|bytecode| topology::verify(&bytecode));
    staged.finish(outcome).map_err(anyhow::Error::msg)
}

/// The most messages a reconnecting stream replays to catch up.
const CHAT_RESUME: usize = 200;

fn stream_chat(
    mut stream: TcpStream,
    context: &Arc<Context_>,
    origin: Option<&str>,
    admission: crate::ea_lifecycle::Admission,
    tail: Option<usize>,
    after: Option<u64>,
    // The assistant's events: from now on (`Some(None)`), or after a seq.
    follow: Option<Option<u64>>,
) -> Result<()> {
    // Where the live tail starts, before anything is sent: a record written
    // while the opening is on its way is then sent, not lost.
    let mut assistant = follow.map(|after| {
        let log = crate::backend::events::log_path(
            &context.omar_dir,
            &crate::ea::ea_manager_session(context.ea_id, &context.session_prefix),
        );
        let tail = crate::agent_stream::Tail::at_end(&log);
        (log, tail, after)
    });
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n{}Vary: Origin\r\n\r\n",
        crate::diagram::cors_origin_header(origin)
    )?;
    let (sender, receiver) = mpsc::sync_channel(CHAT_QUEUE);
    let (mut conversation, backlog) = {
        let mut chat = context.chat.lock().expect("serve chat poisoned");
        chat.subscribers.push(sender);
        let history = context.history.lock().expect("history poisoned");
        let saved = history.conversation(&context.conversation_id);
        let mut tail = tail.unwrap_or(usize::MAX);
        if let Some(after) = after {
            let all = saved.page(None, usize::MAX).0;
            let since = all.len() - all.partition_point(|message| message.sequence <= after);
            // Beyond that the client opens on the tail and pages in, as on opening.
            if since <= CHAT_RESUME {
                tail = tail.max(since);
            }
        }
        let proposal = saved.proposal_before_tail(tail).cloned();
        (
            saved.summary(),
            (proposal, saved.page(None, tail).0.to_vec()),
        )
    };
    let (proposal, backlog) = backlog;
    context.live_summary(&mut conversation);
    drop(admission);
    writeln!(
        stream,
        "event: conversation\ndata: {}\n",
        serde_json::to_string(&conversation)?
    )?;
    // Replay so a reload does not lose the conversation.
    stream.write_all(b": connected\n\n")?;
    // Restores the proposal on screen without its place in the transcript,
    // which the client pages in like any other message.
    if let Some(message) = proposal {
        writeln!(
            stream,
            "event: latest_proposal\ndata: {}\n",
            crate::redact::text(&serde_json::to_string(&message)?)
        )?;
    }
    for message in backlog {
        write_chat_event(&mut stream, &message)?;
    }
    writeln!(
        stream,
        "event: chat_state\ndata: {}\n",
        serde_json::to_string(&conversation)?
    )?;
    if let Some((log, _, Some(after))) = &assistant {
        for record in crate::backend::events::after(log, *after) {
            crate::agent_stream::send(&mut stream, &record)?;
        }
    }
    stream.flush()?;
    // A read-side EOF notices a browser close immediately; write-side
    // keepalives alone can miss the FIN until a subsequent write.
    stream.set_read_timeout(Some(Duration::from_millis(1)))?;
    let mut heartbeat = Instant::now();
    loop {
        match stream.peek(&mut [0; 1]) {
            Ok(0) => break,
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => break,
            Ok(_) => {}
        }
        if let Some((_, tail, _)) = &mut assistant {
            let records = tail.read();
            if !records.is_empty() {
                if records
                    .iter()
                    .try_for_each(|record| crate::agent_stream::send(&mut stream, record))
                    .and_then(|_| stream.flush().map_err(Into::into))
                    .is_err()
                {
                    break;
                }
                heartbeat = Instant::now();
            }
        }
        match receiver.recv_timeout(WINDOW_POLL) {
            Ok(message) => {
                if write_chat_event(&mut stream, &message)
                    .and_then(|_| stream.flush().map_err(Into::into))
                    .is_err()
                {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if heartbeat.elapsed() < Duration::from_secs(15) {
                    continue;
                }
                heartbeat = Instant::now();
                if stream
                    .write_all(b": keepalive\n\n")
                    .and_then(|_| stream.flush())
                    .is_err()
                {
                    break;
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
    Ok(())
}

/// Messages a client pages in as the operator scrolls up the transcript.
const CHAT_PAGE: usize = 50;
const CHAT_PAGE_MAX: usize = 500;

/// `GET /v1/chat/messages?before=<sequence>&limit=<n>`: the newest `limit`
/// messages before `before`, oldest first, redacted as the stream is.
fn chat_page(context: &Context_, query: &str) -> (u16, Value) {
    let number = |key| {
        query_value(query, key)
            .map(|v| v.parse::<u64>())
            .transpose()
    };
    let (Ok(before), Ok(limit)) = (number("before"), number("limit")) else {
        return (400, json!({"error": "before and limit must be numbers"}));
    };
    let limit = limit.map_or(CHAT_PAGE, |limit| (limit as usize).clamp(1, CHAT_PAGE_MAX));
    let history = context.history.lock().expect("history poisoned");
    let (messages, more) = history
        .conversation(&context.conversation_id)
        .page(before, limit);
    let body = json!({
        "conversation_id": context.conversation_id,
        "messages": messages,
        "more": more,
    });
    match serde_json::from_str(&crate::redact::text(&body.to_string())) {
        Ok(body) => (200, body),
        Err(_) => (500, json!({"error": "could not redact the page"})),
    }
}

fn write_chat_event(stream: &mut TcpStream, message: &ChatMessage) -> Result<()> {
    let kind = if message.design.is_some() {
        "design_proposed"
    } else {
        "message"
    };
    writeln!(
        stream,
        "id: {}\nevent: {}\ndata: {}\n",
        message.sequence,
        kind,
        crate::redact::text(&serde_json::to_string(message)?)
    )?;
    Ok(())
}

/// Approve the exact saved version, never source supplied by a button/client.
fn approve_chat_proposal(context: &Arc<Context_>, body: &[u8]) -> (u16, Value) {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Approval {
        sequence: u64,
    }
    let approval: Approval = match serde_json::from_slice(body) {
        Ok(value) => value,
        Err(_) => return (400, json!({"error":"Expected proposal sequence"})),
    };
    let _admission = match context.admit() {
        Ok(lease) => lease,
        Err(error) => return (410, json!({"error":error.to_string()})),
    };
    let _operation = context
        .chat_operation
        .lock()
        .expect("chat operation poisoned");
    // A send still delivering is not yet `busy`; wait for it.
    let _assistant = context.assistant.wait();
    if context.chat.lock().expect("chat poisoned").busy {
        return (
            409,
            json!({"error":"The assistant is still replying; wait for the updated proposal"}),
        );
    }
    let design = {
        let mut history = context.history.lock().expect("history poisoned");
        let chat = history.conversation(&context.conversation_id);
        let Some(message) = chat
            .messages
            .iter()
            .find(|m| m.sequence == approval.sequence && m.design.is_some())
        else {
            return (409, json!({"error":"Proposal is unavailable"}));
        };
        if chat.messages.iter().any(|m| {
            m.sequence > approval.sequence && (m.role == ChatRole::Operator || m.design.is_some())
        }) {
            return (
                409,
                json!({"error":"Proposal has changed; review the latest version"}),
            );
        }
        let design = message.design.clone().unwrap();
        if let Err(error) = history.consume_proposal(&context.conversation_id, approval.sequence) {
            return (409, json!({"error":error.to_string()}));
        }
        design
    };
    let body = json!({"program":design.program,"files":design.files,"inputs":design.inputs,"conversation_id":context.conversation_id});
    start_run_locked(
        context,
        &serde_json::to_vec(&body).expect("serializable proposal"),
    )
}

fn start_run(context: &Arc<Context_>, body: &[u8]) -> (u16, Value) {
    let _admission = match context.admit() {
        Ok(admission) => admission,
        Err(error) => return (410, json!({"error":error.to_string()})),
    };
    let _operation = context
        .chat_operation
        .lock()
        .expect("chat operation poisoned");
    start_run_locked(context, body)
}

/// Caller holds chat_operation and an OMAR agent admission lease.
fn start_run_locked(context: &Arc<Context_>, body: &[u8]) -> (u16, Value) {
    if context
        .history
        .lock()
        .expect("history poisoned")
        .is_removed(&context.conversation_id)
    {
        return (
            409,
            json!({"error": "Restore this workflow before continuing."}),
        );
    }
    let mut request: StartRunRequest = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(error) => return (400, json!({"error": format!("invalid request: {error}")})),
    };

    if request
        .conversation_id
        .as_ref()
        .is_some_and(|id| id != &context.conversation_id)
    {
        return (
            409,
            json!({"error": "The request belongs to another chat."}),
        );
    }
    let run_id = Uuid::new_v4().to_string();
    let run_dir = crate::ea::ea_state_dir(context.ea_id, &context.omar_dir)
        .join("serve")
        .join(&run_id);
    let filename = request.filename.as_deref().unwrap_or("program.omar");
    if !filename.ends_with(".omar") || filename.contains('/') || filename.contains('\\') {
        return (
            400,
            json!({"error": format!("'{filename}' is not a program file name: it must be a plain name ending in .omar")}),
        );
    }
    let program_path = run_dir.join(filename);
    if let Err(error) =
        fs::create_dir_all(&run_dir).and_then(|_| fs::write(&program_path, &request.program))
    {
        return (
            500,
            json!({"error": format!("failed to stage program: {error}")}),
        );
    }
    if let Err(message) = stage_files(&run_dir, filename, &request.files) {
        return (400, json!({"error": message}));
    }

    // Compile and validate synchronously so a bad program is a 400 rather than
    // a 201 followed by an asynchronous failure the caller has to poll for.
    let bytecode = match topology::load_staged_program(&program_path) {
        Ok(bytecode) => bytecode,
        Err(error) => return (400, json!({"error": format!("{error:#}")})),
    };
    let state = match topology::verify(&bytecode) {
        Ok(state) => state,
        Err(error) => return (400, json!({"error": format!("{error:#}")})),
    };
    let mut inputs = match encode_inputs(&state, &request.inputs) {
        Ok(inputs) => inputs,
        Err(error) => return (400, json!({"error": format!("{error:#}")})),
    };
    inputs.extend(request.raw_inputs.iter().cloned());
    if let Err(error) = topology::parse_inputs(&state, &inputs) {
        return (400, json!({"error": format!("{error:#}")}));
    }
    if let Err(error) = request
        .checkpoint_period
        .as_deref()
        .map(crate::checkpoint::parse_policy)
        .transpose()
    {
        return (400, json!({"error": format!("{error:#}")}));
    }

    // Agent sessions are named `prefix + agent`, so two concurrent runs of one
    // team would fight over the same tmux sessions. Serialise per team.
    {
        let runs = context.runs.lock().expect("serve runs poisoned");
        if let Some(active) = find_active_run(&runs, &state.team) {
            return (409, team_held_error(active));
        }
        if let Err(error) = clear_stale_hard_stop(context, &state.team) {
            return (500, json!({"error": format!("{error:#}")}));
        }
    }
    let backends: Vec<&str> = state.agents.values().map(|a| a.backend.as_str()).collect();
    let notes;
    (request.sandbox_template, notes) = match crate::sandbox::select(
        request.sandbox,
        request.sandbox_template.as_deref(),
        request.no_sandbox,
        &context.sandbox,
        &backends,
    ) {
        Ok(template) => template,
        Err(error) => return (400, json!({"error": format!("{error:#}")})),
    };
    // What the program reads from the vault, read now: a locked vault or a
    // missing entry refuses the run before anything starts.
    let secrets = Arc::new(crate::grants::Secrets::default());
    if let Err(error) = secrets.resolve(&context.vault, &state, request.sandbox_template.is_some())
    {
        return (409, json!({"error": format!("{error:#}")}));
    }

    // Only a submitted design is published to messaging: catalog runs and
    // unapproved drafts must not create or replace builder entries.
    {
        let mut history = context.history.lock().expect("history poisoned");
        let proposed = history
            .conversation(&context.conversation_id)
            .messages
            .iter()
            .any(|m| {
                m.design
                    .as_ref()
                    .is_some_and(|d| d.program == request.program && d.files == request.files)
            });
        if proposed {
            let bundle = match serde_json::to_value(&request) {
                Ok(bundle) => bundle,
                Err(error) => return (500, json!({"error":error.to_string()})),
            };
            if let Err(error) =
                history.approve_workflow(&context.conversation_id, &state.team, bundle)
            {
                return (
                    500,
                    json!({"error":format!("could not save approved workflow: {error}")}),
                );
            }
        }
    }

    // The verified bytecode beside the source: a later timeline projection
    // or resume reads it back without a compiler.
    let _ = fs::write(
        run_dir.join("program.json"),
        serde_json::to_vec(&bytecode).unwrap_or_default(),
    );
    let record = RunRecord {
        run_id: run_id.clone(),
        team: state.team.clone(),
        status: RunStatus::Starting,
        diagram_address: None,
        started_at: now_unix(),
        activity_at: activity_now(),
        finished_at: None,
        error: None,
        // From the combined list: a CLI start names its inputs in `raw_inputs`.
        present: inputs
            .iter()
            .filter_map(|input| input.split_once('=').map(|(name, _)| name.to_string()))
            .collect(),
        outputs: BTreeMap::new(),
        state: BTreeMap::new(),
        mutation: None,
    };
    persist_run(context, &record);
    context
        .runs
        .lock()
        .expect("serve runs poisoned")
        .insert(run_id.clone(), record);

    context.chat.lock().expect("chat poisoned").latest_run = Some(run_id.clone());
    let (ready_sender, ready_receiver) = mpsc::channel();
    let inbox = register_live(context, &run_id, &state);
    spawn_run_thread(
        context,
        &run_id,
        bytecode,
        program_path,
        inputs,
        &request,
        secrets,
        inbox,
        ready_sender,
    );

    match ready_receiver.recv_timeout(DIAGRAM_READY_TIMEOUT) {
        Ok(diagram_address) => {
            let mut runs = context.runs.lock().expect("serve runs poisoned");
            if let Some(record) = runs.get_mut(&run_id) {
                record.diagram_address = Some(diagram_address.to_string());
                if record.status == RunStatus::Starting {
                    record.status = RunStatus::Running;
                    record.activity_at = activity_now();
                    persist_run(context, record);
                }
                // What getting sandboxes ready did, for the caller to say.
                let mut started = json!(record);
                if !notes.is_empty() {
                    started["notes"] = json!(notes);
                }
                return (201, started);
            }
            (500, json!({"error": "run vanished"}))
        }
        Err(_) => {
            // The readiness channel closes when the runner gives up, a moment
            // before the run thread records why; wait for that reason.
            let deadline = Instant::now() + Duration::from_secs(2);
            let message = loop {
                let runs = context.runs.lock().expect("serve runs poisoned");
                let record = runs.get(&run_id);
                if let Some(error) = record.and_then(|record| record.error.clone()) {
                    break error;
                }
                if record.is_none_or(|record| !record.status.is_active())
                    || Instant::now() >= deadline
                {
                    break "run did not start".to_string();
                }
                drop(runs);
                thread::sleep(Duration::from_millis(50));
            };
            (500, json!({"error": message, "run_id": run_id}))
        }
    }
}

/// How many tags a timeline will show before it gives up.
///
/// A periodic timer has no end, so a preview has to have one. Large enough that
/// no terminating program reaches it, small enough to draw.
const MAX_TIMELINE_STEPS: usize = 128;

/// A program to check, and how much to say about it.
#[derive(Debug, Deserialize)]
struct CheckRequest {
    program: String,
    /// Shown in errors, so a message names the file the operator is editing.
    /// Must end in `.omar`, which is the compiler's own rule.
    #[serde(default)]
    filename: Option<String>,
    /// Files the program imports, by the relative path it imports them under.
    /// The compiler reads an import beside the source, and the source is
    /// staged alone, so what it imports has to come with it.
    #[serde(default)]
    files: BTreeMap<String, String>,
    /// Whether to work out the tags the program would pass through.
    ///
    /// Off by default: a caller that only wants to know whether a program holds
    /// together should not be handed a timeline to ignore. The editor asks for
    /// one, because it draws it.
    #[serde(default)]
    timeline: bool,
    /// Ports to treat as carrying a value at the first tag: the inputs a run
    /// would be admitted with. Timers are seeded regardless — they are what
    /// starts a program that starts itself. Only read when `timeline` is set.
    #[serde(default)]
    present: Vec<String>,
}

/// Compile a program and say whether it holds together, without running it.
///
/// The runtime's own compiler and verifier, so a program this calls valid is one
/// the daemon accepts — there is no second opinion to keep in step.
///
/// With `timeline`, it also says what the program would do. That is a second
/// question, which is why it is asked for rather than assumed — but it is asked
/// of the same compile, because an editor wants both on the same keystroke and
/// two round trips would let the answers disagree about which text they are
/// about.
fn check_program(body: &[u8]) -> (u16, Value) {
    let request: CheckRequest = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(error) => return (400, json!({"error": format!("invalid request: {error}")})),
    };

    let staged = match stage_program(
        &request.program,
        request.filename.as_deref(),
        &request.files,
    ) {
        Ok(staged) => staged,
        Err(problem) => return problem,
    };
    let outcome = topology::load_staged_program(&staged.path)
        .and_then(|bytecode| topology::verify(&bytecode));

    match staged.finish(outcome) {
        Ok(state) => {
            let mut answer = json!({
                "ok": true,
                "team": state.team,
                // A diagnostic: a program that closes its loop has none.
                "open_inputs": topology::open_inputs(&state),
                // The topology as edited. An editor whose diagram lags the text
                // is showing a program that no longer exists, and the client has
                // no compiler of its own to build one with.
                "preview": crate::diagram::DiagramSnapshot::from_vm_state(&state),
            });
            if request.timeline {
                let present = request.present.into_iter().collect();
                let (steps, truncated) = topology::timeline(&state, &present, MAX_TIMELINE_STEPS);
                answer["steps"] = json!(steps);
                // Said rather than implied: a timeline that stops is not the
                // same as a program that does.
                answer["truncated"] = json!(truncated);
            }
            (200, answer)
        }
        Err(message) => (200, json!({"ok": false, "errors": [message]})),
    }
}

/// A program written where the compiler can be pointed at it.
///
/// Its own directory per request, so the file can carry the operator's name
/// without two of them colliding over it.
struct StagedProgram {
    directory: PathBuf,
    path: PathBuf,
}

impl StagedProgram {
    /// Clean up, and say what went wrong in terms of the operator's file.
    ///
    /// The compiler names the path it was given, which is a scratch directory
    /// nobody asked about.
    fn finish<T>(self, outcome: Result<T>) -> Result<T, String> {
        let _ = fs::remove_dir_all(&self.directory);
        outcome.map_err(|error| {
            format!("{error:#}").replace(&format!("{}/", self.directory.display()), "")
        })
    }
}

/// Write the files a program imports beside it, under the paths it uses.
///
/// A path is the program's own relative reference -- `schemas/decision.json`
/// -- so it has to stay inside the program's directory: nothing absolute,
/// nothing climbing out of it. And it is not the program: `program_name` is
/// what the request's text was written to, and a file under that name would
/// replace what the request said it was compiling.
fn stage_files(
    directory: &Path,
    program_name: &str,
    files: &BTreeMap<String, String>,
) -> std::result::Result<(), String> {
    use std::path::Component;
    for (relative, contents) in files {
        let path = Path::new(relative);
        let inside = !relative.is_empty()
            && !relative.contains('\\')
            && path.components().all(|part| match part {
                Component::Normal(name) => !name.to_string_lossy().eq_ignore_ascii_case(".git"),
                Component::CurDir => true,
                _ => false,
            });
        if !inside {
            return Err(format!(
                "'{relative}' is not a file a program can import: \
                 it must be a relative path inside the program's own directory"
            ));
        }
        let plain: PathBuf = path
            .components()
            .filter(|part| !matches!(part, Component::CurDir))
            .collect();
        if plain == Path::new(program_name) {
            return Err(format!(
                "'{relative}' is the program itself, not a file it imports"
            ));
        }
        let target = directory.join(path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)
                .map_err(|error| format!("failed to stage '{relative}': {error}"))?;
        }
        fs::write(&target, contents)
            .map_err(|error| format!("failed to stage '{relative}': {error}"))?;
    }
    Ok(())
}

/// Write a program out under the name the operator gave it, with the files it
/// imports beside it.
fn stage_program(
    program: &str,
    filename: Option<&str>,
    files: &BTreeMap<String, String>,
) -> std::result::Result<StagedProgram, (u16, Value)> {
    let name = filename.unwrap_or("program.omar");
    // The compiler rejects any other extension, and saying so here names the
    // problem as the file name rather than as a compile failure.
    if !name.ends_with(".omar") || name.contains('/') || name.contains('\\') {
        return Err((
            200,
            json!({"ok": false, "errors": [format!(
                "'{name}' is not a program file name: it must be a plain name ending in .omar"
            )]}),
        ));
    }

    let directory = match crate::paths::private_temp_dir()
        .map(|root| root.join(format!("omar-check-{}", Uuid::new_v4())))
        .and_then(|directory| fs::create_dir_all(&directory).map(|_| directory))
    {
        Ok(directory) => directory,
        Err(error) => return Err((500, json!({"error": format!("{error}")}))),
    };
    let path = directory.join(name);
    if let Err(error) = fs::write(&path, program) {
        let _ = fs::remove_dir_all(&directory);
        return Err((500, json!({"error": format!("{error}")})));
    }
    if let Err(message) = stage_files(&directory, name, files) {
        let _ = fs::remove_dir_all(&directory);
        return Err((200, json!({"ok": false, "errors": [message]})));
    }
    Ok(StagedProgram { directory, path })
}

#[derive(Debug, Deserialize)]
struct PanelAnswer {
    task_id: u64,
    agent: String,
    #[serde(flatten)]
    answer: topology::PanelValues,
}

/// A run's panel and the team it belongs to, or the reason there is neither.
fn panel_for(
    context: &Arc<Context_>,
    run_id: &str,
) -> Result<(topology::PanelAccess, String), (u16, Value)> {
    let team = {
        let runs = context.runs.lock().expect("serve runs poisoned");
        match runs.get(run_id) {
            None => return Err((404, json!({"error": "unknown run"}))),
            Some(record) => record.team.clone(),
        }
    };
    let panels = context.panels.lock().expect("serve panels poisoned");
    match panels.get(run_id) {
        // Either the program declares no `Web` agent, or the run is over and
        // its invocation service went with it. Both mean there is nothing to
        // answer, which is a different thing from an empty queue.
        None => Err((404, json!({"error": "run has no panel"}))),
        Some(access) => Ok((access.clone(), team)),
    }
}

/// What the run's web agents are waiting on.
///
/// The client learns *that* something is waiting from the diagram's
/// `reaction_started`; this is where it learns what, because an event carries
/// an id and a panel needs the prompt, the trigger values, and the ports it is
/// allowed to set.
fn panel_status(context: &Arc<Context_>, run_id: &str) -> (u16, Value) {
    let (access, team) = match panel_for(context, run_id) {
        Ok(found) => found,
        Err(response) => return response,
    };
    match topology::panel_pending(&access, &team) {
        Ok(pending) => {
            recovery::manual_steps(context, run_id, &pending);
            (
                200,
                json!({"run_id": run_id, "team": team, "pending": pending}),
            )
        }
        Err(error) => (502, json!({"error": format!("{error:#}")})),
    }
}

/// Answer one invocation on a web agent's behalf.
///
/// The daemon holds the run's token rather than handing it to the page: it
/// authorises writing any effect of any invocation in the run, which is not a
/// capability a browser tab should carry. What a client can do here is bounded
/// by what the program wired, because the runtime still refuses a port outside
/// the invocation's effects.
fn panel_answer(context: &Arc<Context_>, run_id: &str, body: &[u8]) -> (u16, Value) {
    let answer: PanelAnswer = match serde_json::from_slice(body) {
        Ok(answer) => answer,
        Err(error) => return (400, json!({"error": format!("invalid request: {error}")})),
    };
    let (access, team) = match panel_for(context, run_id) {
        Ok(found) => found,
        Err(response) => return response,
    };
    if !access.agents.contains(&answer.agent) {
        return (
            400,
            json!({"error": format!("'{}' is not a web agent of this run", answer.agent)}),
        );
    }
    match topology::panel_submit(
        &access,
        &team,
        &answer.agent,
        &answer.task_id,
        &answer.answer,
    ) {
        Ok(()) => {
            if let Err(error) = context
                .history
                .lock()
                .expect("history poisoned")
                .touch(&context.conversation_id)
            {
                eprintln!("Response accepted, but activity time could not be saved: {error:#}");
            }
            (
                202,
                json!({
                    "run_id": run_id,
                    "task_id": answer.task_id,
                    "sent": answer.answer.values.keys().collect::<Vec<_>>()
                }),
            )
        }
        // The runtime's own refusal — a port outside the invocation's effects,
        // a value of the wrong type, a contract left unsatisfied — reported as
        // the caller's error rather than the daemon's.
        Err(error) => (400, json!({"error": format!("{error:#}")})),
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_run_thread(
    context: &Arc<Context_>,
    run_id: &str,
    bytecode: topology::Bytecode,
    program_path: std::path::PathBuf,
    inputs: Vec<String>,
    request: &StartRunRequest,
    secrets: Arc<crate::grants::Secrets>,
    inbox: Arc<topology::Inbox>,
    ready_sender: mpsc::Sender<SocketAddr>,
) {
    // The panel's credentials arrive on their own channel, and only for a run
    // that has a web agent. Stored as they come rather than waited for: a run
    // with none would otherwise hold up admission for nothing.
    let (panel_sender, panel_receiver) = mpsc::channel::<topology::PanelAccess>();
    {
        let panels = context.panels.clone();
        let context = context.clone();
        let id = run_id.to_string();
        thread::spawn(move || {
            if let Ok(access) = panel_receiver.recv() {
                panels
                    .lock()
                    .expect("serve panels poisoned")
                    .insert(id.clone(), access.clone());
                recovery::watch_panel(context, id, access);
            }
        });
    }
    let context = context.clone();
    let run_id = run_id.to_string();
    let replace = request.replace;
    let retry = Duration::from_secs(request.retry_seconds.max(1));
    let pace = if request.fast {
        topology::Pace::Fast
    } else {
        topology::Pace::RealTime
    };
    // Validated at admission, so a bad cadence was already a 400.
    let checkpoint_policy = request
        .checkpoint_period
        .as_deref()
        .and_then(|period| crate::checkpoint::parse_policy(period).ok());
    let keep_workspaces = request.keep_workspaces;
    let sandbox_template = request.sandbox_template.clone();
    thread::spawn(move || {
        let diagram_address: SocketAddr = "127.0.0.1:0".parse().expect("loopback address");
        let outcome = topology::run_topology(
            &bytecode,
            TopologyRunConfig {
                ea_id: context.ea_id,
                omar_dir: &context.omar_dir,
                generated: &topology::generated_dir(&program_path),
                base_prefix: &context.session_prefix,
                health_idle_warning: context.health_idle_warning,
                sandbox_template: sandbox_template.as_deref(),
                inputs: &inputs,
                replace,
                retry,
                pace,
                diagram_address: Some(diagram_address),
                diagram_ready: Some(ready_sender),
                trace_path: Some(trace_path(&context, &run_id)),
                panel_ready: Some(panel_sender),
                checkpoint_policy,
                keep_workspaces,
                program_path: Some(&program_path),
                inbox: Some(inbox),
                secrets,
                run_id: Some(run_id.clone()),
            },
        );
        finish_run(&context, &run_id, outcome);
    });
}

/// `parse_inputs` takes `NAME=VALUE`, where a `path` port wants a bare
/// filesystem path and every other type wants JSON. Mirror that asymmetry.
fn encode_inputs(state: &VmState, inputs: &BTreeMap<String, Value>) -> Result<Vec<String>> {
    let mut encoded = Vec::with_capacity(inputs.len());
    for (name, value) in inputs {
        let port = state
            .ports
            .get(name)
            .with_context(|| format!("unknown input port '{name}'"))?;
        anyhow::ensure!(
            port.kind == PortKind::Input,
            "port '{name}' is not an input"
        );
        let raw = match (port.ty.as_str(), value) {
            ("path", Value::String(path)) => path.clone(),
            // An enum string is typed bare on the command line and taken as
            // it comes, so quoting it here would make the quotes part of the
            // value and no value the port admits.
            (ty, Value::String(text)) if topology::string_enum(ty).is_some() => text.clone(),
            _ => serde_json::to_string(value)?,
        };
        encoded.push(format!("{name}={raw}"));
    }
    Ok(encoded)
}

fn find_active_run<'a>(runs: &'a BTreeMap<String, RunRecord>, team: &str) -> Option<&'a RunRecord> {
    runs.values()
        .find(|record| record.team == team && record.status.holds_team())
}

/// Why a team cannot take a new run while this one holds it.
fn team_held_error(active: &RunRecord) -> Value {
    let error = if active.status == RunStatus::Paused {
        format!(
            "team '{}' has a paused run; resume it, or stop it to discard it",
            active.team
        )
    } else {
        format!("team '{}' already has an active run", active.team)
    };
    json!({ "error": error, "run_id": active.run_id })
}

/// Remove a hard stop left from an earlier run of `team`, before a new run
/// (or a resume) of it is published. Called under the runs lock, with the
/// team free: `hard_stop_run` writes under that lock and only for a run
/// still holding the team, so whatever is on disk now belongs to no run that
/// is still going, and a request for the new run can only come after it.
/// The runner itself never clears one at start: one it finds was asked of it
/// while it was starting.
fn clear_stale_hard_stop(context: &Context_, team: &str) -> Result<()> {
    crate::deploy::clear_hard_stop(&crate::deploy::dir_for(
        &context.omar_dir,
        context.ea_id,
        team,
    ))
}

/// Ask a run to stop at its next tag boundary.
///
/// The same request `omar stop` makes: a control file the running loop reads
/// between tags, so no invocation is cut mid-contract and teardown persists
/// state, logs and outputs before the sessions go.
///
/// Graceful only. A run whose tag will never close -- an agent out of credits
/// or hung mid-invocation -- never reaches that boundary; `hard_stop_run` is
/// for that, and the UI puts it behind a confirmation.
///
/// Answers with the run record, like every other run route: 202 that the stop
/// was accepted, 200 that the run had already ended -- a race with it
/// finishing, and the outcome is the same either way.
///
/// The answer also ends the run's hearing from outside: see
/// `acknowledge_stop`.
fn stop_run(context: &Arc<Context_>, id: &str) -> (u16, Value) {
    let team = {
        let mut runs = context.runs.lock().expect("serve runs poisoned");
        match runs.get_mut(id) {
            Some(record) if record.status.is_active() => record.team.clone(),
            // Paused: no runner to ask. The run is given up, which frees the
            // team; its checkpoints stay on disk for inspection.
            Some(record) if record.status == RunStatus::Paused => {
                record.status = RunStatus::Stopped;
                record.activity_at = activity_now();
                record.finished_at = Some(now_unix());
                persist_run(context, record);
                return (200, json!(record));
            }
            Some(record) => return (200, json!(record)),
            None => return (404, json!({"error": "unknown run"})),
        }
    };

    let dir = crate::deploy::dir_for(&context.omar_dir, context.ea_id, &team);
    // Outranks a pause still waiting for its boundary: the operator asked for
    // the run to end, and a held capture has no other way out.
    if let Err(error) = crate::deploy::override_with_stop(&dir) {
        return (500, json!({"error": format!("{error:#}")}));
    }

    // Recorded, not just answered. The record is this API's account of the run
    // -- `GET /v1/runs` would otherwise keep calling a stopping run `running`,
    // to every client except the one that happened to ask. `RunEnd` overwrites
    // it when the loop reaches the boundary.
    let mut runs = context.runs.lock().expect("serve runs poisoned");
    match runs.get_mut(id) {
        // Re-checked because the run may have ended while the request was being
        // written, and a finished status must not be walked back to stopping.
        Some(record) if record.status.is_active() => {
            acknowledge_stop(context, record);
            (202, json!(record))
        }
        Some(record) => (200, json!(record)),
        None => (404, json!({"error": "unknown run"})),
    }
}

/// Record that an active run was asked to stop, and refuse it events from
/// here: one accepted before it reaches its boundary would be dropped. Called
/// under the runs lock with the request written, so a run that has yet to
/// register its inbox finds itself stopping (`register_live`).
fn acknowledge_stop(context: &Context_, record: &mut RunRecord) {
    if let Some(live) = context
        .live
        .lock()
        .expect("serve live runs poisoned")
        .get(&record.run_id)
    {
        live.inbox.stop();
    }
    record.status = RunStatus::Stopping;
    record.activity_at = activity_now();
    persist_run(context, record);
}

/// End a run now, without waiting for the tag in flight: `omar stop --hard`.
///
/// For a run a graceful stop cannot reach, because the tag in flight will
/// never close. It escalates a pending stop or pause. The runner abandons
/// every waiting invocation, kills running bodies and the agents' sessions
/// (their panes kept as logs), drops the cut tag's port and state writes so
/// the run ends as of its last completed tag, and records it `hard_stopped`.
/// Files agents already wrote in their workspaces are not rolled back; they
/// are kept or removed with the workspace as for any other ending.
///
/// 202 with the record marked stopping until the runner answers; a paused run
/// has nothing in flight, so it is given up as `stop_run` gives it up.
fn hard_stop_run(context: &Arc<Context_>, id: &str) -> (u16, Value) {
    // The request names no run, only the team's directory, so it is written
    // under the runs lock while this run still holds the team: it cannot end
    // and a later run of the team cannot be admitted in between, and a stale
    // one is cleared at that admission (`clear_stale_hard_stop`).
    let mut runs = context.runs.lock().expect("serve runs poisoned");
    match runs.get_mut(id) {
        Some(record) if record.status.is_active() => {
            let dir = crate::deploy::dir_for(&context.omar_dir, context.ea_id, &record.team);
            if let Err(error) = crate::deploy::request_hard_stop(&dir) {
                return (500, json!({"error": format!("{error:#}")}));
            }
            acknowledge_stop(context, record);
            (202, json!(record))
        }
        Some(record) if record.status == RunStatus::Paused => {
            drop(runs);
            stop_run(context, id)
        }
        Some(record) => (200, json!(record)),
        None => (404, json!({"error": "unknown run"})),
    }
}

/// Ask a run to pause: checkpoint at its next tag boundary, then park. The
/// same request `omar pause` makes, answered with the record marked pausing.
fn pause_run(context: &Arc<Context_>, id: &str) -> (u16, Value) {
    let team = {
        let runs = context.runs.lock().expect("serve runs poisoned");
        match runs.get(id) {
            Some(record) if record.status.is_active() => record.team.clone(),
            Some(record) => return (200, json!(record)),
            None => return (404, json!({"error": "unknown run"})),
        }
    };
    let dir = crate::deploy::dir_for(&context.omar_dir, context.ea_id, &team);
    if let Err(error) = crate::deploy::request(&dir, crate::deploy::ControlOp::Pause) {
        return (409, json!({"error": format!("{error:#}")}));
    }
    let mut runs = context.runs.lock().expect("serve runs poisoned");
    match runs.get_mut(id) {
        Some(record) if record.status.is_active() => {
            record.status = RunStatus::Pausing;
            record.activity_at = activity_now();
            persist_run(context, record);
            (202, json!(record))
        }
        Some(record) => (200, json!(record)),
        None => (404, json!({"error": "unknown run"})),
    }
}

/// One checkpoint as Mission Control lists it.
fn checkpoint_summary(manifest: &crate::checkpoint::Manifest) -> Value {
    let mut summary = json!({
        "id": manifest.id,
        "sequence": manifest.sequence,
        "parent": manifest.parent,
        "trigger": manifest.trigger,
        "completed_tag": manifest.completed_tag,
        "next_tag": manifest.next_tag,
        "created_at": manifest.created_at,
    });
    if !manifest.mutation.is_empty() {
        summary["mutation"] = json!(manifest
            .mutation
            .iter()
            .map(crate::mutation::describe)
            .collect::<Vec<_>>());
    }
    summary
}

/// The team whose live checkpoint directory is this run's, or why it is not:
/// a later run of the team started a new lineage and archived this one.
fn lineage_team(context: &Arc<Context_>, id: &str) -> Result<String, (u16, Value)> {
    let runs = context.runs.lock().expect("serve runs poisoned");
    let Some(record) = runs.get(id) else {
        return Err((404, json!({"error": "unknown run"})));
    };
    if let Some(later) = superseded_by(&runs, id) {
        return Err((
            409,
            json!({
                "error": format!(
                    "run {} of team '{}' started after this one; this run's checkpoints are archived beside the team's checkpoints directory",
                    later.run_id, record.team
                ),
                "run_id": later.run_id,
            }),
        ));
    }
    Ok(record.team.clone())
}

/// The workspaces one run owns, for the file viewer: its instances' current
/// ones, the ones its checkpoints keep, and copies restored from any of them.
/// Not the whole OMAR agent's history.
fn run_workspaces(context: &Arc<Context_>, id: &str) -> (u16, Value) {
    let team = match lineage_team(context, id) {
        Ok(team) => team,
        Err(response) => return response,
    };
    let dir = crate::deploy::dir_for(&context.omar_dir, context.ea_id, &team);
    let record = match crate::deploy::DeploymentRecord::load(&dir) {
        Ok(Some(record)) => record,
        Ok(None) => return (200, json!({"workspaces": []})),
        Err(error) => return (500, json!({"error": format!("{error:#}")})),
    };
    let manifests = crate::checkpoint::Store::new(&dir)
        .list()
        .map(|(manifests, _)| manifests)
        .unwrap_or_default();
    match crate::workspace::lineage(&context.omar_dir, context.ea_id, &record, &manifests, true) {
        Ok(workspaces) => (200, json!({"workspaces": workspaces})),
        Err(error) => (500, json!({"error": format!("{error:#}")})),
    }
}

/// A run's checkpoints, oldest first, and which one a resume continues from.
fn list_checkpoints(context: &Arc<Context_>, id: &str) -> (u16, Value) {
    let team = match lineage_team(context, id) {
        Ok(team) => team,
        Err(response) => return response,
    };
    let store = crate::checkpoint::Store::new(&crate::deploy::dir_for(
        &context.omar_dir,
        context.ea_id,
        &team,
    ));
    let (manifests, problems) = match store.list() {
        Ok(listed) => listed,
        Err(error) => return (500, json!({"error": format!("{error:#}")})),
    };
    let resume_point = match store.resume_point() {
        Ok(point) => point.map(|m| m.id),
        Err(error) => return (500, json!({"error": format!("{error:#}")})),
    };
    (
        200,
        json!({
            "checkpoints": manifests.iter().map(checkpoint_summary).collect::<Vec<_>>(),
            "resume_point": resume_point,
            "unreadable": problems,
        }),
    )
}

/// The logical timeline of a run the daemon admitted, projected from the
/// bytecode staged with it and the inputs it started with. The same strip
/// the editor draws for a draft, available to a client that reloaded or
/// never saw the draft.
fn run_timeline(context: &Arc<Context_>, id: &str) -> (u16, Value) {
    let present: std::collections::BTreeSet<String> = {
        let runs = context.runs.lock().expect("serve runs poisoned");
        match runs.get(id) {
            Some(record) => record.present.iter().cloned().collect(),
            None => return (404, json!({"error": "unknown run"})),
        }
    };
    let staged = crate::ea::ea_state_dir(context.ea_id, &context.omar_dir)
        .join("serve")
        .join(id)
        .join("program.json");
    let bytecode = match fs::read(&staged)
        .map_err(anyhow::Error::from)
        .and_then(|bytes| serde_json::from_slice::<topology::Bytecode>(&bytes).map_err(Into::into))
    {
        Ok(bytecode) => bytecode,
        Err(error) => {
            return (
                409,
                json!({"error": format!("the run's program is no longer staged: {error:#}")}),
            )
        }
    };
    match topology::verify(&bytecode) {
        Ok(state) => {
            let (steps, truncated) = topology::timeline(&state, &present, MAX_TIMELINE_STEPS);
            (200, json!({"steps": steps, "truncated": truncated}))
        }
        Err(error) => (409, json!({"error": format!("{error:#}")})),
    }
}

/// What a checkpoint holds, for the timeline's preview: where the run was,
/// what it had produced, what was still queued, and which file version each
/// instance was at.
fn show_checkpoint(context: &Arc<Context_>, id: &str, checkpoint: &str) -> (u16, Value) {
    let team = match lineage_team(context, id) {
        Ok(team) => team,
        Err(response) => return response,
    };
    let store = crate::checkpoint::Store::new(&crate::deploy::dir_for(
        &context.omar_dir,
        context.ea_id,
        &team,
    ));
    let (manifest, state, _) = match store.load(checkpoint) {
        Ok(loaded) => loaded,
        Err(error) => return (404, json!({"error": format!("{error:#}")})),
    };
    let resume_point = store.resume_point().ok().flatten().map(|m| m.id);
    let mut summary = checkpoint_summary(&manifest);
    summary["is_resume_point"] = json!(resume_point.as_deref() == Some(manifest.id.as_str()));
    summary["outputs"] = json!(state.outputs);
    summary["state_vars"] = json!(state.state_vars);
    summary["queue_len"] = json!(state.queue.len());
    summary["queued_tags"] = json!(state
        .queue
        .iter()
        .take(8)
        .map(|tag| (tag.timestamp, tag.microstep))
        .collect::<Vec<_>>());
    summary["elapsed_ns"] = json!(manifest.elapsed_ns);
    summary["workspaces"] = json!(manifest.workspaces);
    summary["agents"] = json!(manifest.agents);
    (200, summary)
}

#[derive(Debug, Deserialize)]
struct RollbackRequest {
    checkpoint: String,
}

/// Move a paused run's resume point to an older checkpoint. Nothing is
/// deleted; the next resume continues from there with that checkpoint's
/// files restored into new workspaces.
fn rollback_run(context: &Arc<Context_>, id: &str, body: &[u8]) -> (u16, Value) {
    // Serialised with admission and resume: a head change must not land
    // after a resume has already read the old one.
    let _operation = context
        .chat_operation
        .lock()
        .expect("chat operation poisoned");
    let request: RollbackRequest = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(error) => return (400, json!({"error": format!("invalid request: {error}")})),
    };
    let team = {
        let runs = context.runs.lock().expect("serve runs poisoned");
        match runs.get(id) {
            Some(record) if record.status == RunStatus::Paused => record.team.clone(),
            Some(record) => {
                return (
                    409,
                    json!({"error": format!("run is {}; only a paused run can roll back", crate::diagram::wire_name(&record.status).unwrap_or_default())}),
                )
            }
            None => return (404, json!({"error": "unknown run"})),
        }
    };
    let store = crate::checkpoint::Store::new(&crate::deploy::dir_for(
        &context.omar_dir,
        context.ea_id,
        &team,
    ));
    let manifest = match store.verify(&context.omar_dir, &request.checkpoint) {
        Ok(manifest) => manifest,
        Err(error) => return (409, json!({"error": format!("{error:#}")})),
    };
    let head = match store.set_head(&manifest.id) {
        Ok(head) => head,
        Err(error) => return (500, json!({"error": format!("{error:#}")})),
    };
    // A rollback across a mutation goes back to the program it had then:
    // its bytecode, and its source where the checkpoint kept it.
    let run_dir = crate::ea::ea_state_dir(context.ea_id, &context.omar_dir)
        .join("serve")
        .join(id);
    let restored = store.load(&manifest.id).and_then(|(_, _, bytecode)| {
        fs::write(run_dir.join("program.json"), serde_json::to_vec(&bytecode)?)?;
        if let Some(program) = store.source(&manifest.id)? {
            let source = crate::checkpoint::Source::read(&program)?;
            if let Some(old) = staged_program(&run_dir) {
                fs::remove_file(old)?;
            }
            source.write(&run_dir)?;
        }
        Ok(())
    });
    if let Err(error) = restored {
        return (500, json!({"error": format!("{error:#}")}));
    }
    (
        200,
        json!({
            "resume_point": head.checkpoint_id,
            "abandoned": head.abandoned,
            "checkpoint": checkpoint_summary(&manifest),
        }),
    )
}

#[derive(Debug, Deserialize)]
struct MutateRequest {
    program: String,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    files: BTreeMap<String, String>,
    /// Answer with the plan and change nothing.
    #[serde(default)]
    dry_run: bool,
}

/// Change a run's program to the one sent. A paused run is changed where it
/// stands and stays paused. A running run is asked to pause; when it parks the
/// mutation is applied and the run resumed (see `finish_run`), so a mutation
/// sits on the timeline between the pause checkpoint and the resumed run. A
/// program that does not compile, renames `main`, or changes nothing is
/// answered at once and the run is not touched.
fn mutate_run(context: &Arc<Context_>, id: &str, body: &[u8]) -> (u16, Value) {
    let _operation = context
        .chat_operation
        .lock()
        .expect("chat operation poisoned");
    let request: MutateRequest = match serde_json::from_slice(body) {
        Ok(request) => request,
        Err(error) => return (400, json!({"error": format!("invalid request: {error}")})),
    };
    let (team, status) = {
        let runs = context.runs.lock().expect("serve runs poisoned");
        match runs.get(id) {
            Some(record) => (record.team.clone(), record.status),
            None => return (404, json!({"error": "unknown run"})),
        }
    };
    if !matches!(status, RunStatus::Running | RunStatus::Paused) {
        return (
            409,
            json!({"error": format!("run is {}; only a running or paused run can mutate", crate::diagram::wire_name(&status).unwrap_or_default())}),
        );
    }
    if context
        .mutations
        .lock()
        .expect("serve mutations poisoned")
        .contains_key(id)
    {
        return (
            409,
            json!({"error": "a mutation is already waiting for this run to pause"}),
        );
    }
    let run_dir = crate::ea::ea_state_dir(context.ea_id, &context.omar_dir)
        .join("serve")
        .join(id);
    let filename = request.filename.as_deref().unwrap_or("program.omar");
    if !filename.ends_with(".omar") || filename.contains('/') || filename.contains('\\') {
        return (
            400,
            json!({"error": format!("'{filename}' is not a program file name: it must be a plain name ending in .omar")}),
        );
    }
    let staged = run_dir.join("mutation");
    let _ = fs::remove_dir_all(&staged);
    if let Err(error) =
        fs::create_dir_all(&staged).and_then(|_| fs::write(staged.join(filename), &request.program))
    {
        return (
            500,
            json!({"error": format!("failed to stage program: {error}")}),
        );
    }
    if let Err(message) = stage_files(&staged, filename, &request.files) {
        return (400, json!({"error": message}));
    }
    let bytecode = match topology::load_staged_program(&staged.join(filename))
        .and_then(|bytecode| topology::verify(&bytecode).map(|_| bytecode))
    {
        Ok(bytecode) => bytecode,
        Err(error) => return (400, json!({"error": format!("{error:#}")})),
    };
    // A grant the vault cannot answer would leave the run paused: refused
    // before it pauses. The values are read when it resumes.
    if !request.dry_run {
        let sandboxed = crate::deploy::DeploymentRecord::load(&crate::deploy::dir_for(
            &context.omar_dir,
            context.ea_id,
            &team,
        ))
        .ok()
        .flatten()
        .is_some_and(|record| record.sandbox_template.is_some());
        if let Err(error) = topology::verify(&bytecode)
            .and_then(|state| crate::grants::check(&context.vault, &state, sandboxed))
        {
            let _ = fs::remove_dir_all(&staged);
            return (409, json!({"error": format!("{error:#}")}));
        }
    }
    // The program the run would continue with: a paused run's resume point
    // holds its source, a running one is executing what was last staged.
    // The compiler plans the change from it.
    let plan = if status == RunStatus::Paused {
        crate::mutation::paused_source(&crate::deploy::dir_for(
            &context.omar_dir,
            context.ea_id,
            &team,
        ))
    } else {
        staged_program(&run_dir).context("the run's program is no longer staged")
    }
    .and_then(|from| topology::compile_mutation(&from, &staged.join(filename)));
    let plan = match plan {
        Ok(plan) => plan,
        Err(error) => return (400, json!({"error": format!("{error:#}")})),
    };
    let changes: Vec<String> = crate::mutation::changes(&plan)
        .iter()
        .map(crate::mutation::describe)
        .collect();
    if changes.is_empty() || request.dry_run {
        let _ = fs::remove_dir_all(&staged);
        return (200, json!({"changes": changes}));
    }
    if status == RunStatus::Paused {
        let mutation = apply_staged(context, id, &bytecode, &staged);
        let code = if mutation.status == MutationStatus::Applied {
            200
        } else {
            409
        };
        let runs = context.runs.lock().expect("serve runs poisoned");
        return (code, json!(runs.get(id)));
    }
    context
        .mutations
        .lock()
        .expect("serve mutations poisoned")
        .insert(id.to_string(), (bytecode, staged));
    let (code, value) = pause_run(context, id);
    if code >= 400 {
        context
            .mutations
            .lock()
            .expect("serve mutations poisoned")
            .remove(id);
        return (code, value);
    }
    let mut runs = context.runs.lock().expect("serve runs poisoned");
    match runs.get_mut(id) {
        Some(record) => {
            record.mutation = Some(MutationRecord {
                status: MutationStatus::Pending,
                changes,
                dropped: Vec::new(),
                checkpoint: None,
                error: None,
            });
            persist_run(context, record);
            (202, json!(record))
        }
        None => (404, json!({"error": "unknown run"})),
    }
}

/// Apply a staged mutation to a paused run and record how it went. On success
/// the staged source replaces the run's, so a resume, a restart and the
/// timeline all read the new program.
fn apply_staged(
    context: &Arc<Context_>,
    id: &str,
    bytecode: &topology::Bytecode,
    staged: &Path,
) -> MutationRecord {
    let run_dir = crate::ea::ea_state_dir(context.ea_id, &context.omar_dir)
        .join("serve")
        .join(id);
    let outcome = staged_program(staged)
        .context("the mutation's program is no longer staged")
        .and_then(|source| {
            crate::mutation::apply(&context.omar_dir, context.ea_id, bytecode, &source)
        })
        .and_then(|applied| {
            if let Some(old) = staged_program(&run_dir) {
                fs::remove_file(old)?;
            }
            promote(staged, &run_dir)?;
            fs::write(run_dir.join("program.json"), serde_json::to_vec(bytecode)?)?;
            Ok(applied)
        });
    let _ = fs::remove_dir_all(staged);
    let mutation = match outcome {
        Ok(Some(applied)) => MutationRecord {
            status: MutationStatus::Applied,
            changes: applied.changes,
            dropped: applied.dropped,
            checkpoint: Some(applied.checkpoint),
            error: None,
        },
        Ok(None) => MutationRecord {
            status: MutationStatus::Applied,
            changes: Vec::new(),
            dropped: Vec::new(),
            checkpoint: None,
            error: None,
        },
        Err(error) => MutationRecord {
            status: MutationStatus::Failed,
            changes: Vec::new(),
            dropped: Vec::new(),
            checkpoint: None,
            error: Some(format!("{error:#}")),
        },
    };
    let mut runs = context.runs.lock().expect("serve runs poisoned");
    if let Some(record) = runs.get_mut(id) {
        record.mutation = Some(mutation.clone());
        persist_run(context, record);
    }
    mutation
}

/// Move everything staged in `from` into `to`, replacing what is there.
fn promote(from: &Path, to: &Path) -> Result<()> {
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let target = to.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            fs::create_dir_all(&target)?;
            promote(&entry.path(), &target)?;
        } else {
            fs::rename(entry.path(), target)?;
        }
    }
    Ok(())
}

/// A run that parked with a mutation waiting: apply it, then resume. Resumed
/// even when the mutation failed, as the program it had, since the pause was
/// the mutation's and not the operator's; not resumed while the runtime is
/// shutting down, which wanted the run paused anyway.
fn complete_mutation(context: &Arc<Context_>, run_id: &str) {
    let Ok(_admission) = context.admit() else {
        return;
    };
    let Some((bytecode, staged)) = context
        .mutations
        .lock()
        .expect("serve mutations poisoned")
        .remove(run_id)
    else {
        return;
    };
    let paused = context
        .runs
        .lock()
        .expect("serve runs poisoned")
        .get(run_id)
        .is_some_and(|record| record.status == RunStatus::Paused);
    if !paused {
        let _ = fs::remove_dir_all(&staged);
        let mut runs = context.runs.lock().expect("serve runs poisoned");
        if let Some(record) = runs.get_mut(run_id) {
            if let Some(mutation) = record.mutation.as_mut() {
                mutation.status = MutationStatus::Failed;
                mutation.error = Some("the run ended before it paused".to_string());
            }
            persist_run(context, record);
        }
        return;
    }
    let _ = apply_staged(context, run_id, &bytecode, &staged);
    if context.shutdown.load(Ordering::SeqCst) {
        return;
    }
    let (code, value) = resume_run(context, run_id);
    if code >= 400 {
        eprintln!(
            "run {run_id} did not resume after its mutation: {}",
            value["error"]
        );
    }
}

/// Continue a paused run from its resume point, in this daemon, under the
/// same run id. The program it was admitted with is still staged beside the
/// run, so generated code lands where the original run put it.
fn resume_run(context: &Arc<Context_>, id: &str) -> (u16, Value) {
    let _admission = match context.admit() {
        Ok(admission) => admission,
        Err(error) => return (410, json!({"error":error.to_string()})),
    };
    // Serialised with admission: a fresh start's team check and this run's
    // return to `Starting` must not interleave, or both would launch.
    let _operation = context
        .chat_operation
        .lock()
        .expect("chat operation poisoned");
    if context
        .history
        .lock()
        .expect("history poisoned")
        .is_removed(&context.conversation_id)
    {
        return (
            409,
            json!({"error": "Restore this workflow before continuing."}),
        );
    }
    let team = {
        let runs = context.runs.lock().expect("serve runs poisoned");
        match runs.get(id) {
            Some(record) if record.status == RunStatus::Paused => record.team.clone(),
            Some(record) => {
                return (
                    409,
                    json!({"error": format!("run is {}; only a paused run can resume", crate::diagram::wire_name(&record.status).unwrap_or_default())}),
                )
            }
            None => return (404, json!({"error": "unknown run"})),
        }
    };
    let run_dir = crate::ea::ea_state_dir(context.ea_id, &context.omar_dir)
        .join("serve")
        .join(id);
    let Some(program_path) = staged_program(&run_dir) else {
        return (
            409,
            json!({"error": format!("the run's program is no longer staged in {}", run_dir.display())}),
        );
    };
    // Read again: a paused run let go of its values. Refused here, the run
    // stays paused, to resume once the vault is unlocked.
    let secrets = Arc::new(crate::grants::Secrets::default());
    let resolved = topology::paused_program(&context.omar_dir, context.ea_id, &team).and_then(
        |(state, sandboxed)| {
            secrets.resolve(&context.vault, &state, sandboxed)?;
            Ok(state)
        },
    );
    let state = match resolved {
        Ok(state) => state,
        Err(error) => return (409, json!({"error": format!("{error:#}")})),
    };
    {
        let mut runs = context.runs.lock().expect("serve runs poisoned");
        if let Some(active) = find_active_run(&runs, &team).filter(|other| other.run_id != id) {
            return (409, team_held_error(active));
        }
        let Some(record) = runs.get_mut(id) else {
            return (404, json!({"error": "unknown run"}));
        };
        // See `clear_stale_hard_stop`.
        if let Err(error) = clear_stale_hard_stop(context, &team) {
            return (500, json!({"error": format!("{error:#}")}));
        }
        record.status = RunStatus::Starting;
        record.activity_at = activity_now();
        record.diagram_address = None;
        record.finished_at = None;
        record.error = None;
        persist_run(context, record);
    }
    context.chat.lock().expect("chat poisoned").latest_run = Some(id.to_string());
    let (ready_sender, ready_receiver) = mpsc::channel();
    let inbox = register_live(context, id, &state);
    spawn_resume_thread(
        context,
        id,
        &team,
        program_path,
        secrets,
        inbox,
        ready_sender,
    );
    match ready_receiver.recv_timeout(DIAGRAM_READY_TIMEOUT) {
        Ok(diagram_address) => {
            let mut runs = context.runs.lock().expect("serve runs poisoned");
            if let Some(record) = runs.get_mut(id) {
                record.diagram_address = Some(diagram_address.to_string());
                if record.status == RunStatus::Starting {
                    record.status = RunStatus::Running;
                    record.activity_at = activity_now();
                    persist_run(context, record);
                }
                return (200, json!(record));
            }
            (500, json!({"error": "run vanished"}))
        }
        Err(_) => {
            let runs = context.runs.lock().expect("serve runs poisoned");
            let message = runs
                .get(id)
                .and_then(|record| record.error.clone())
                .unwrap_or_else(|| "the resumed run did not come up in time".to_string());
            (502, json!({"error": message}))
        }
    }
}

/// A run's source, staged under the name it was started with. Imports are
/// schemas, never `.omar`, so it is the only one there.
fn staged_program(run_dir: &Path) -> Option<std::path::PathBuf> {
    fs::read_dir(run_dir)
        .ok()?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .find(|path| path.is_file() && path.extension().is_some_and(|ext| ext == "omar"))
}

fn trace_dir(context: &Context_) -> std::path::PathBuf {
    crate::ea::ea_state_dir(context.ea_id, &context.omar_dir).join("traces")
}

fn trace_path(context: &Context_, run_id: &str) -> std::path::PathBuf {
    trace_dir(context).join(format!("{run_id}.jsonl"))
}

/// Recovery restores only the latest controllable run per team. Older recordings
/// are still inspectable without putting those runs back into the control plane.
fn trace_runs(context: &Context_) -> Vec<RunRecord> {
    let mut runs = context.runs.lock().expect("serve runs poisoned").clone();
    if let Ok(files) = fs::read_dir(trace_dir(context)) {
        for file in files.flatten() {
            let path = file.path();
            let Some(id) = path.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            if path.extension().is_none_or(|ext| ext != "jsonl")
                || Uuid::parse_str(id).is_err()
                || runs.contains_key(id)
            {
                continue;
            }
            if let Some(mut record) = fs::read(run_record_path(context, id))
                .ok()
                .and_then(|bytes| serde_json::from_slice::<RunRecord>(&bytes).ok())
            {
                record.diagram_address = None;
                runs.insert(id.to_owned(), record);
            }
        }
    }
    runs.into_values().collect()
}

/// A run's record on disk, beside its staged program. Written whenever the
/// run parks or ends, so a paused run outlives the daemon that paused it.
fn run_record_path(context: &Context_, run_id: &str) -> std::path::PathBuf {
    crate::ea::ea_state_dir(context.ea_id, &context.omar_dir)
        .join("serve")
        .join(run_id)
        .join("run.json")
}

fn persist_run(context: &Context_, record: &RunRecord) {
    let path = run_record_path(context, &record.run_id);
    // Replaced atomically: a torn record would strand the run at the next
    // start. A failure is reported, since the run itself cannot stop for it.
    if let Err(error) = topology::write_json_atomic(&path, record) {
        eprintln!(
            "warning: run {} record not saved at {}: {error:#}",
            record.run_id,
            path.display()
        );
    }
}

/// The runs a stopped session's state holds, as `omar ls` reports them
/// without starting it: each team's latest run, read-only. A run whose
/// runtime exited while it was executing is reported under its last recorded
/// status; a restart settles it (see `paused_runs`).
pub fn stored_runs(omar_dir: &Path) -> Vec<Value> {
    let mut found = Vec::new();
    // Every OMAR agent directory, registered or not: a session started with
    // `--no-ea` still runs topologies under OMAR agent 0.
    let ea_ids: Vec<EaId> = fs::read_dir(omar_dir.join("ea"))
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
                .collect()
        })
        .unwrap_or_default();
    for ea_id in ea_ids {
        let staged = crate::ea::ea_state_dir(ea_id, omar_dir).join("serve");
        let Ok(entries) = fs::read_dir(staged) else {
            continue;
        };
        let mut latest: BTreeMap<String, RunRecord> = BTreeMap::new();
        for record in entries
            .flatten()
            .filter_map(|entry| fs::read(entry.path().join("run.json")).ok())
            .filter_map(|bytes| serde_json::from_slice::<RunRecord>(&bytes).ok())
        {
            let newer = latest
                .get(&record.team)
                .is_none_or(|held| record.started_at >= held.started_at);
            if newer {
                latest.insert(record.team.clone(), record);
            }
        }
        for mut record in latest.into_values() {
            let dir = crate::deploy::dir_for(omar_dir, ea_id, &record.team);
            let state = crate::deploy::DeploymentRecord::load(&dir)
                .ok()
                .flatten()
                .map(|d| d.state);
            if record.status.is_active() && state == Some(crate::deploy::DeploymentState::Paused) {
                record.status = RunStatus::Paused;
            }
            let mut value = json!(record);
            value["ea_id"] = json!(ea_id);
            found.push(value);
        }
    }
    found
}

/// The runs an OMAR agent's staging holds that a daemon starting over must offer
/// again under their own ids. Each team's latest run is the one that can
/// hold it. It counts as paused when its record says so, or when the daemon
/// died between the deployment parking and the record saying so, which the
/// deployment record settles. A run the daemon was still executing is
/// interrupted: with a checkpoint it is paused there, resumable at the cost
/// of the tags since; without one it has failed.
fn paused_runs(omar_dir: &Path, ea_id: EaId) -> BTreeMap<String, RunRecord> {
    let staged = crate::ea::ea_state_dir(ea_id, omar_dir).join("serve");
    let Ok(entries) = fs::read_dir(staged) else {
        return BTreeMap::new();
    };
    let mut latest: BTreeMap<String, RunRecord> = BTreeMap::new();
    for record in entries
        .flatten()
        .filter_map(|entry| fs::read(entry.path().join("run.json")).ok())
        .filter_map(|bytes| serde_json::from_slice::<RunRecord>(&bytes).ok())
    {
        let newer = latest
            .get(&record.team)
            .is_none_or(|held| record.started_at >= held.started_at);
        if newer {
            latest.insert(record.team.clone(), record);
        }
    }
    latest
        .into_values()
        .filter_map(|mut record| {
            let dir = crate::deploy::dir_for(omar_dir, ea_id, &record.team);
            let deployment = crate::deploy::DeploymentRecord::load(&dir).ok().flatten();
            let state = deployment.as_ref().map(|d| d.state);
            let parked = state == Some(crate::deploy::DeploymentState::Paused);
            match record.status {
                RunStatus::Failed | RunStatus::Completed => {
                    // Finished runs can still owe their assistant a result handoff.
                    record.diagram_address = None;
                }
                RunStatus::Paused if deployment.is_none() || parked => {}
                RunStatus::Starting | RunStatus::Running | RunStatus::Pausing if parked => {
                    record.status = RunStatus::Paused;
                    record.finished_at = Some(now_unix());
                }
                // Unfinished, or ended (hard stopped, say) just before the
                // daemon could record it: the deployment says how.
                status if status.is_active() => {
                    let mut deployment = deployment?;
                    if deployment.started_at < record.started_at {
                        // The deployment predates this run: it never got as
                        // far as one, so there is nothing to continue.
                        return None;
                    }
                    let (status, error) = recovered_status(&mut deployment, &dir);
                    eprintln!(
                        "Recovered run {} ({}): {}",
                        record.run_id,
                        record.team,
                        crate::diagram::wire_name(&status).unwrap_or_default()
                    );
                    record.status = status;
                    record.error = error;
                    record.finished_at = deployment.finished_at;
                    record.state = deployment.state_vars.clone();
                    record.diagram_address = None;
                    let path = crate::ea::ea_state_dir(ea_id, omar_dir)
                        .join("serve")
                        .join(&record.run_id)
                        .join("run.json");
                    let _ = topology::write_json_atomic(&path, &record);
                }
                _ => return None,
            }
            Some((record.run_id.clone(), record))
        })
        .collect()
}

/// A later run of the same team, if one has started since this one: the
/// team's checkpoint directory then belongs to it, and this run's lineage
/// sits archived beside it.
fn superseded_by<'a>(runs: &'a BTreeMap<String, RunRecord>, id: &str) -> Option<&'a RunRecord> {
    let this = runs.get(id)?;
    runs.values()
        .filter(|other| other.team == this.team && other.run_id != this.run_id)
        .filter(|other| other.started_at >= this.started_at)
        .max_by_key(|other| other.started_at)
}

/// Where a paused run's last diagram is kept: its server died with the loop,
/// and a reload still has to show what was parked.
fn snapshot_path(context: &Context_, run_id: &str) -> std::path::PathBuf {
    crate::ea::ea_state_dir(context.ea_id, &context.omar_dir)
        .join("serve")
        .join(run_id)
        .join("snapshot.json")
}

/// The diagram a paused run left behind, exactly as its server last served it.
fn run_snapshot(context: &Arc<Context_>, id: &str) -> (u16, Value) {
    {
        let runs = context.runs.lock().expect("serve runs poisoned");
        if !runs.contains_key(id) {
            return (404, json!({"error": "unknown run"}));
        }
    }
    match fs::read(snapshot_path(context, id))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    {
        Some(snapshot) => (200, snapshot),
        None => (404, json!({"error": "no snapshot kept for this run"})),
    }
}

/// The source a run executes now: what it was started with, or what a
/// mutation or a rollback last made it. What an edit is compared against.
fn run_program(context: &Arc<Context_>, id: &str) -> (u16, Value) {
    if !context
        .runs
        .lock()
        .expect("serve runs poisoned")
        .contains_key(id)
    {
        return (404, json!({"error": "unknown run"}));
    }
    let run_dir = crate::ea::ea_state_dir(context.ea_id, &context.omar_dir)
        .join("serve")
        .join(id);
    let Some(path) = staged_program(&run_dir) else {
        return (
            404,
            json!({"error": "the run's program is no longer staged"}),
        );
    };
    match fs::read_to_string(&path) {
        Ok(program) => (
            200,
            json!({
                "filename": path.file_name().map(|name| name.to_string_lossy()),
                "program": program,
            }),
        ),
        Err(error) => (500, json!({"error": format!("{error:#}")})),
    }
}

/// Make a run that is about to start or resume reachable from outside. Its
/// loop opens the inbox once its clock starts; until then events are refused.
/// Never, for a run already asked to stop.
fn register_live(context: &Arc<Context_>, run_id: &str, state: &VmState) -> Arc<topology::Inbox> {
    let inbox = Arc::new(topology::Inbox::default());
    let live = Live {
        inbox: inbox.clone(),
        hooks: state
            .ports
            .iter()
            .filter(|(_, port)| !port.sources.is_empty())
            .map(|(name, port)| (name.clone(), port.hooks().collect()))
            .collect(),
    };
    // Held, so that a stop lands before this, and shows, or after it.
    let runs = context.runs.lock().expect("serve runs poisoned");
    if runs
        .get(run_id)
        .is_some_and(|record| record.status == RunStatus::Stopping)
    {
        inbox.stop();
    }
    context
        .live
        .lock()
        .expect("serve live runs poisoned")
        .insert(run_id.to_string(), live);
    inbox
}

/// `POST /v1/runs/<id>/actions/<port>`: an event for a physical action, tagged
/// at its arrival (spec §4.4). The body is `{"value": ...}`.
fn schedule_physical(
    context: &Arc<Context_>,
    run_id: &str,
    port: &str,
    body: &[u8],
) -> (u16, Value) {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Event {
        #[serde(default)]
        value: Value,
    }
    let event: Event = match serde_json::from_slice(body) {
        Ok(event) => event,
        Err(error) => return (400, json!({"error": format!("invalid request: {error}")})),
    };
    schedule_event(context, run_id, port, Scheduled::Value(event.value))
}

/// What an event carries: a JSON value (HTTP), or text read by the port's
/// type (the CLI, as `--input` is read).
enum Scheduled {
    Value(Value),
    Text(String),
}

fn schedule_event(
    context: &Arc<Context_>,
    run_id: &str,
    port: &str,
    event: Scheduled,
) -> (u16, Value) {
    let inbox = context
        .live
        .lock()
        .expect("serve live runs poisoned")
        .get(run_id)
        .map(|live| live.inbox.clone());
    let Some(inbox) = inbox else {
        return match context
            .runs
            .lock()
            .expect("serve runs poisoned")
            .contains_key(run_id)
        {
            true => (409, json!({"error": "run is not running"})),
            false => (404, json!({"error": "unknown run"})),
        };
    };
    let accepted = match event {
        Scheduled::Value(value) => inbox.accept(port, value),
        Scheduled::Text(text) => inbox.accept_text(port, &text),
    };
    match accepted {
        Ok((timestamp, microstep)) => (
            202,
            json!({"run_id": run_id, "port": port, "tag": {"timestamp": timestamp, "microstep": microstep}}),
        ),
        Err(topology::Refusal::NotRunning) => {
            (409, json!({"error": "run is not accepting events now"}))
        }
        Err(topology::Refusal::UnknownPort) => (
            404,
            json!({"error": format!("'{port}' is not a physical action of this run")}),
        ),
        Err(topology::Refusal::Invalid(error)) => (400, json!({"error": error})),
        Err(topology::Refusal::Full) => (
            429,
            json!({"error": format!(
                "the run holds as many accepted events as it may before running them ({} events, \
                 or {} MiB); send this one again later",
                topology::MAX_HELD_EVENTS,
                topology::MAX_HELD_BYTES >> 20
            )}),
        ),
    }
}

/// What the daemon records once a run's loop returns, however it returned.
fn finish_run(context: &Arc<Context_>, run_id: &str, outcome: Result<topology::RunOutcome>) {
    // The run is over, so its invocation service is gone with it. Leaving
    // the entry would let a panel offer work nothing can accept.
    context
        .panels
        .lock()
        .expect("serve panels poisoned")
        .remove(run_id);
    context
        .live
        .lock()
        .expect("serve live runs poisoned")
        .remove(run_id);
    let mut runs = context.runs.lock().expect("serve runs poisoned");
    if let Some(record) = runs.get_mut(run_id) {
        record.activity_at = activity_now();
        record.finished_at = Some(now_unix());
        match outcome {
            Ok(outcome) => {
                let stopping = record.status == RunStatus::Stopping;
                record.status = match outcome.end {
                    topology::RunEnd::Completed => RunStatus::Completed,
                    topology::RunEnd::Stopped => RunStatus::Stopped,
                    topology::RunEnd::Paused => RunStatus::Paused,
                    topology::RunEnd::HardStopped => RunStatus::HardStopped,
                };
                // A stop accepted after the runner settled on pausing:
                // the run is given up, as one asked of a paused run is.
                let dir = crate::deploy::dir_for(&context.omar_dir, context.ea_id, &record.team);
                if record.status == RunStatus::Paused
                    && (stopping || crate::deploy::hard_stop_requested(&dir))
                {
                    record.status = RunStatus::Stopped;
                    let _ = crate::deploy::clear_hard_stop(&dir);
                }
                record.outputs = outcome.outputs;
                record.state = outcome.state;
                if let (topology::RunEnd::Paused, Some(diagram)) = (outcome.end, &outcome.diagram) {
                    let path = snapshot_path(context, run_id);
                    let _ = fs::create_dir_all(path.parent().expect("run dir"));
                    let _ = fs::write(path, serde_json::to_vec(diagram).unwrap_or_default());
                }
            }
            Err(error) => {
                record.status = RunStatus::Failed;
                record.error = Some(format!("{error:#}"));
            }
        }
        persist_run(context, record);
    }
    let finished = runs.get(run_id).cloned();
    drop(runs);
    complete_mutation(context, run_id);
    if let Some(record) = finished {
        // A mutation owns its pause and immediately resumes it; do not tell
        // the operator to resume a run that is already continuing.
        if record.status == RunStatus::Paused
            && context
                .runs
                .lock()
                .expect("serve runs poisoned")
                .get(run_id)
                .is_some_and(|current| current.status != RunStatus::Paused)
        {
            return;
        }
        recovery::finished(context, &record);
    }
}

fn spawn_resume_thread(
    context: &Arc<Context_>,
    run_id: &str,
    team: &str,
    program_path: std::path::PathBuf,
    secrets: Arc<crate::grants::Secrets>,
    inbox: Arc<topology::Inbox>,
    ready_sender: mpsc::Sender<SocketAddr>,
) {
    // A resumed run answers web agents through the panel too: its credentials
    // arrive on their own channel, stored as they come, as on a fresh start.
    let (panel_sender, panel_receiver) = mpsc::channel::<topology::PanelAccess>();
    {
        let panels = context.panels.clone();
        let context = context.clone();
        let id = run_id.to_string();
        thread::spawn(move || {
            if let Ok(access) = panel_receiver.recv() {
                panels
                    .lock()
                    .expect("serve panels poisoned")
                    .insert(id.clone(), access.clone());
                recovery::watch_panel(context, id, access);
            }
        });
    }
    let context = context.clone();
    let run_id = run_id.to_string();
    let team = team.to_string();
    thread::spawn(move || {
        let diagram_address: SocketAddr = "127.0.0.1:0".parse().expect("loopback address");
        let generated = topology::generated_dir(&program_path);
        let outcome = topology::resume_topology(
            TopologyRunConfig {
                ea_id: context.ea_id,
                omar_dir: &context.omar_dir,
                generated: &generated,
                base_prefix: &context.session_prefix,
                health_idle_warning: context.health_idle_warning,
                // The paused run's recorded template wins.
                sandbox_template: None,
                inputs: &[],
                replace: true,
                // The paused run's recorded retry period wins.
                retry: Duration::from_secs(default_retry_seconds()),
                pace: topology::Pace::RealTime,
                diagram_address: Some(diagram_address),
                diagram_ready: Some(ready_sender),
                trace_path: Some(trace_path(&context, &run_id)),
                panel_ready: Some(panel_sender),
                checkpoint_policy: None,
                keep_workspaces: false,
                program_path: Some(&program_path),
                inbox: Some(inbox),
                secrets,
                run_id: Some(run_id.clone()),
            },
            &team,
        );
        finish_run(&context, &run_id, outcome);
    });
}

/// The status a recovered run reports, settling an interrupted record on disk.
fn recovered_status(
    record: &mut crate::deploy::DeploymentRecord,
    dir: &Path,
) -> (RunStatus, Option<String>) {
    use crate::deploy::DeploymentState;
    match record.state {
        DeploymentState::Paused => (RunStatus::Paused, None),
        DeploymentState::Failed => (RunStatus::Failed, record.error.clone()),
        DeploymentState::Cancelled => {
            let hard = record
                .history
                .last()
                .and_then(|event| event.detail.as_deref())
                .is_some_and(|detail| detail.starts_with(topology::HARD_STOPPED));
            (
                if hard {
                    RunStatus::HardStopped
                } else {
                    RunStatus::Stopped
                },
                None,
            )
        }
        DeploymentState::Terminated => {
            let stopped = record
                .history
                .last()
                .and_then(|event| event.detail.as_deref())
                .is_some_and(|detail| detail.starts_with("stopped"));
            (
                if stopped {
                    RunStatus::Stopped
                } else {
                    RunStatus::Completed
                },
                None,
            )
        }
        _ if record.pid != std::process::id() && record.runner_alive() => {
            // Another live process owns it; leave it alone and say so.
            (
                RunStatus::Failed,
                Some(format!(
                    "run is owned by another process (pid {})",
                    record.pid
                )),
            )
        }
        _ => {
            let now = crate::deploy::now_unix();
            record.finished_at = Some(now);
            // The panes belonged to the runtime that is gone, on a tmux server
            // that was killed before this one started; nothing is left to
            // tear down, and a resume must not go looking for it.
            record.sessions_cleaned = true;
            let (state, status, note) = match &record.checkpoint {
                Some(checkpoint) => (
                    DeploymentState::Paused,
                    RunStatus::Paused,
                    format!(
                        "runtime exited mid-run; resume continues from checkpoint {checkpoint}, work after it is lost"
                    ),
                ),
                None => (
                    DeploymentState::Failed,
                    RunStatus::Failed,
                    "runtime exited mid-run with no checkpoint to continue from".to_string(),
                ),
            };
            record.state = state;
            record.history.push(crate::deploy::TransitionEvent {
                state,
                at: now,
                detail: Some(note.clone()),
            });
            if status == RunStatus::Failed {
                record.error = Some(note.clone());
            }
            if let Err(error) = record.save(dir) {
                eprintln!("warning: could not settle interrupted run: {error:#}");
            }
            (status, Some(note))
        }
    }
}

fn now_unix() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0)
}

fn write_json(
    stream: &mut TcpStream,
    status: u16,
    body: &Value,
    origin: Option<&str>,
) -> Result<()> {
    write_json_with(stream, status, body, origin, "")
}

/// `write_json` with extra header lines, each ending in CRLF.
fn write_json_with(
    stream: &mut TcpStream,
    status: u16,
    body: &Value,
    origin: Option<&str>,
    extra: &str,
) -> Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        202 => "Accepted",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        502 => "Bad Gateway",
        _ => "Internal Server Error",
    };
    // Everything Mission Control is answered with shows a run's vault
    // values as `[secret NAME]`.
    let payload = if status == 204 {
        Vec::new()
    } else {
        crate::redact::bytes(&serde_json::to_vec(body)?).into_owned()
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{}{extra}Access-Control-Allow-Methods: GET, POST, OPTIONS\r\nAccess-Control-Allow-Headers: content-type, x-attachment-extension\r\nVary: Origin\r\nConnection: close\r\n\r\n",
        payload.len(),
        crate::diagram::cors_origin_header(origin)
    )?;
    stream.write_all(&payload)?;
    stream.flush()?;
    Ok(())
}

/// A file to download or open: a reply's file, or an artifact. `nosniff` keeps
/// the browser to the type `download_type` chose. Redacted like every JSON
/// answer, so a vault value in a file reads `[secret NAME]` here too.
fn write_file(
    stream: &mut TcpStream,
    name: &str,
    download: bool,
    cache: &str,
    bytes: &[u8],
    origin: Option<&str>,
) -> Result<()> {
    let (content_type, inline) = download_type(name);
    let bytes = crate::redact::bytes(bytes);
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Disposition: {}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nCache-Control: {cache}\r\n{}Vary: Origin\r\nConnection: close\r\n\r\n",
        content_disposition(name, inline && !download),
        bytes.len(),
        crate::diagram::cors_origin_header(origin)
    )?;
    stream.write_all(&bytes)?;
    stream.flush()?;
    Ok(())
}

/// An attachment's bytes. `nosniff` keeps the browser to the type named, and
/// a name is never reused, so the file can be cached for good.
fn write_attachment(
    stream: &mut TcpStream,
    content_type: &str,
    bytes: &[u8],
    origin: Option<&str>,
) -> Result<()> {
    let disposition = if content_type == "application/octet-stream" {
        "Content-Disposition: attachment\r\n"
    } else {
        ""
    };
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{disposition}X-Content-Type-Options: nosniff\r\nCache-Control: private, max-age=31536000, immutable\r\n{}Vary: Origin\r\nConnection: close\r\n\r\n",
        bytes.len(),
        crate::diagram::cors_origin_header(origin)
    )?;
    stream.write_all(bytes)?;
    stream.flush()?;
    Ok(())
}

/// Hands out an embedded Mission Control file.
///
/// Stored gzipped and sent gzipped: the bundle is 2.2MB raw and 0.65MB
/// compressed, and every browser understands the encoding. `no-cache` with
/// an ETag rather than `no-store`: the browser keeps its copy but asks before
/// each use, so a reload costs a bodiless 304 per file instead of the whole
/// bundle (seconds on a phone), and a new build is still fetched at once.
fn write_asset(
    stream: &mut TcpStream,
    asset: &crate::web_assets::Asset,
    if_none_match: Option<&str>,
) -> Result<()> {
    let etag = crate::web_assets::etag(asset);
    if if_none_match.is_some_and(|tags| crate::web_assets::matches(tags, etag)) {
        write!(
            stream,
            "HTTP/1.1 304 Not Modified\r\nETag: {etag}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n"
        )?;
        return Ok(stream.flush()?);
    }
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: {}\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\nETag: {etag}\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n",
        asset.content_type,
        asset.gzipped.len()
    )?;
    stream.write_all(asset.gzipped)?;
    stream.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires omarc; CI runs ignored tests after building the compiler"]
    async fn proposed_workflow_is_registered_only_after_approval_and_runs_through_messaging() {
        use crate::messaging::runtime::{OmarRuntime, Runtime};
        let server = test_server();
        let source = r#"type Decision from "schemas/decision.json"
        team Echo { input request : Decision output result : Decision request -> result after 0 }
        main ApprovedDemo { run = Echo() }"#;
        let files =
            json!({"schemas/decision.json":r#"{"type":"string","enum":["approved","review"]}"#});
        let proposal = json!({"token":server.agent_token,"program":source,"files":files,"summary":"echo","inputs":{"run.request":"approved"}});
        let response = request(
            server.address(),
            "POST",
            "/v1/agent/proposals",
            Some(&proposal.to_string()),
        );
        assert!(response.starts_with("HTTP/1.1 202"), "{response}");
        let runtime = OmarRuntime::new(format!(
            "http://{}/chats/{}",
            server.address(),
            server.context.conversation_id
        ))
        .unwrap();
        assert!(runtime.approved().await.unwrap().is_empty());
        let body = json!({"program":source,"files":files,"inputs":{"run.request":"approved"} });
        let mut invalid = body.clone();
        invalid["inputs"]["run.request"] = json!("not-allowed");
        assert!(runtime.start(&invalid).await.is_err());
        assert!(runtime.approved().await.unwrap().is_empty());
        let first = runtime.start(&body).await.unwrap();
        assert_eq!(
            runtime.wait(first).await.unwrap().outputs["run.result"],
            "approved"
        );
        let entries = runtime.approved().await.unwrap();
        assert_eq!(entries.len(), 1);
        assert!(entries[0].name.starts_with("web-ApprovedDemo-"));
        // A connector bound to another chat must still execute and monitor the
        // approval in its owning chat, including that chat's active-run guard.
        let other = server
            .workspaces
            .history
            .lock()
            .unwrap()
            .select_messaging_chat("discord:test", "Discord", false)
            .unwrap();
        server.workspaces.get(&other).unwrap();
        let connector =
            OmarRuntime::new(format!("http://{}/chats/{other}", server.address())).unwrap();
        let held = record("ApprovedDemo", RunStatus::Paused);
        let held_id = held.run_id.clone();
        server
            .context
            .runs
            .lock()
            .unwrap()
            .insert(held_id.clone(), held);
        let error = connector.start(&entries[0].request).await.unwrap_err();
        assert_eq!(
            error
                .downcast_ref::<crate::messaging::runtime::RuntimeError>()
                .unwrap()
                .status,
            409
        );
        server.context.runs.lock().unwrap().remove(&held_id);
        let second = connector.start(&entries[0].request).await.unwrap();
        let finished = connector.wait(second).await.unwrap();
        assert_eq!(finished.outputs["run.result"], "approved");
        assert!(server
            .workspaces
            .get(&other)
            .unwrap()
            .runs
            .lock()
            .unwrap()
            .is_empty());
        assert_eq!(runtime.approved().await.unwrap().len(), 1);
        // Discord approval submits only a version number. Source, schemas and
        // inputs are resolved by the runtime, and replay cannot execute again.
        let response = request(
            server.address(),
            "POST",
            "/v1/agent/proposals",
            Some(&proposal.to_string()),
        );
        assert!(response.starts_with("HTTP/1.1 202"), "{response}");
        let sequence = server
            .context
            .history
            .lock()
            .unwrap()
            .conversation(&server.context.conversation_id)
            .messages
            .last()
            .unwrap()
            .sequence;
        let approval =
            json!({"conversation_id":server.context.conversation_id,"proposal_sequence":sequence});
        let run = connector.start(&approval).await.unwrap();
        assert_eq!(
            connector.wait(run).await.unwrap().outputs["run.result"],
            "approved"
        );
        assert_eq!(
            connector
                .start(&approval)
                .await
                .unwrap_err()
                .downcast_ref::<crate::messaging::runtime::RuntimeError>()
                .unwrap()
                .status,
            409
        );
        let persisted = History::load_session(&server.context.omar_dir).unwrap();
        assert!(persisted
            .conversation(&server.context.conversation_id)
            .consumed_proposals
            .contains(&sequence));
        let response = request(
            server.address(),
            "POST",
            "/v1/agent/proposals",
            Some(&proposal.to_string()),
        );
        assert!(response.starts_with("HTTP/1.1 202"));
        let sequence = server
            .context
            .history
            .lock()
            .unwrap()
            .conversation(&server.context.conversation_id)
            .messages
            .last()
            .unwrap()
            .sequence;
        server
            .context
            .history
            .lock()
            .unwrap()
            .append_to(
                &server.context.conversation_id,
                ChatMessage {
                    sequence: 0,
                    role: ChatRole::Operator,
                    text: "change the workflow".into(),
                    runtime: false,
                    ends_turn: false,
                    interrupted: false,
                    restart: false,
                    question: false,
                    progress: false,
                    design: None,
                    selection: vec![],
                    files: Vec::new(),
                    agent_seq: None,
                    at: None,
                },
            )
            .unwrap();
        let stale =
            json!({"conversation_id":server.context.conversation_id,"proposal_sequence":sequence});
        assert_eq!(
            connector
                .start(&stale)
                .await
                .unwrap_err()
                .downcast_ref::<crate::messaging::runtime::RuntimeError>()
                .unwrap()
                .status,
            409
        );
        // Both platforms execute through the same saved source/schema pipeline;
        // Slack selects a thread chat rather than reusing the source chat.
        let slack = OmarRuntime::new(format!("http://{}", server.address()))
            .unwrap()
            .for_messaging("slack".into(), "T1".into());
        let prepared = slack
            .prepare_request("channel-C1-thread-100-1", &body)
            .await
            .unwrap();
        assert_ne!(prepared["conversation_id"], server.context.conversation_id);
        let run = slack.start(&prepared).await.unwrap();
        assert_eq!(
            slack.wait(run).await.unwrap().outputs["run.result"],
            "approved"
        );
        let restarted = OmarRuntime::new(format!("http://{}", server.address()))
            .unwrap()
            .for_messaging("slack".into(), "T1".into());
        let resumed = restarted
            .prepare_request("channel-C1-thread-100-1", &body)
            .await
            .unwrap();
        assert_eq!(resumed["conversation_id"], prepared["conversation_id"]);
    }

    #[test]
    fn approved_workflow_catalog_excludes_drafts_and_preserves_chat_scope_and_inputs() {
        let server = test_server();
        assert_eq!(approved_workflows(&server.workspaces), json!([]));
        let id = server.context.conversation_id.clone();
        let mut message = ChatMessage {
            sequence: 0,
            role: ChatRole::Assistant,
            text: "draft".into(),
            runtime: false,
            ends_turn: false,
            interrupted: false,
            restart: false,
            question: false,
            progress: false,
            design: None,
            selection: vec![],
            files: Vec::new(),
            agent_seq: None,
            at: None,
        };
        // Ordinary assistant text and unapproved designs are not registrations.
        server
            .context
            .history
            .lock()
            .unwrap()
            .append_to(&id, message.clone())
            .unwrap();
        assert_eq!(approved_workflows(&server.workspaces), json!([]));
        message.text = "still a draft".into();
        let bundle = json!({"program":"approved source", "files":{"schema.json":"schema"}, "inputs":{"run.request":"fixed"} });
        server
            .context
            .history
            .lock()
            .unwrap()
            .approve_workflow(&id, "News", bundle)
            .unwrap();
        let entries = approved_workflows(&server.workspaces);
        assert_eq!(entries[0]["request"]["conversation_id"], id);
        assert_eq!(entries[0]["request"]["inputs"]["run.request"], "fixed");
        assert_eq!(entries[0]["request"]["files"]["schema.json"], "schema");
        let response = request(server.address(), "GET", "/v1/workflows", None);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("web-News-"));
        assert!(view_refusal("GET", "/v1/workflows", false).is_some());
        server
            .context
            .history
            .lock()
            .unwrap()
            .set_removed(&id, true)
            .unwrap();
        assert_eq!(approved_workflows(&server.workspaces), json!([]));
        server
            .context
            .history
            .lock()
            .unwrap()
            .set_removed(&id, false)
            .unwrap();
        assert_eq!(
            approved_workflows(&server.workspaces)
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    #[test]
    fn concurrent_messaging_chat_requests_create_one_background_chat() {
        let server = test_server();
        let active = server.workspaces.history.lock().unwrap().active_id.clone();
        let address = server.address();
        let threads: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(move || {
                    let response = request(
                        address,
                        "POST",
                        "/v1/chats/messaging",
                        Some(r#"{"platform":"slack","accountId":"T1"}"#),
                    );
                    assert!(response.contains(" 200 "), "{response}");
                    let value: Value =
                        serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
                    value["id"].as_str().unwrap().to_string()
                })
            })
            .collect();
        let ids: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
        assert!(ids.iter().all(|id| id == &ids[0]));
        let history = server.workspaces.history.lock().unwrap();
        assert_eq!(history.active_id, active);
        // The active chat, the main chat and Slack's.
        assert_eq!(history.conversations.len(), 3);
        assert_eq!(history.conversation(&ids[0]).title, "Slack");
        drop(history);
        for body in [
            r#"{"platform":"other","accountId":"T1"}"#,
            r#"{"platform":"slack","accountId":""}"#,
            r#"{"platform":"slack","accountId":"../bad"}"#,
            r#"{"platform":"slack","accountId":"T1","title":"spoof"}"#,
        ] {
            assert!(request(address, "POST", "/v1/chats/messaging", Some(body)).contains(" 400 "));
        }
    }

    #[test]
    fn a_checked_program_brings_the_schemas_it_imports() {
        if !Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("lang/.lake/build/bin/omarc")
            .exists()
        {
            eprintln!("skipping: omarc has not been built");
            return;
        }
        let program = r#"
            type Decision from "./schemas/decision.json"
            team Review[reviewer : Stub] {
                input request : string
                output decision : Decision
                task reviewer(request) -> decision "Review $(request)"
            }
            main { review = Review() }
        "#;
        let files = json!({
            "schemas/decision.json": r#"{"type":"string","enum":["approved","needs_revision"]}"#
        });
        let companions: BTreeMap<String, String> = serde_json::from_value(files.clone()).unwrap();
        assert!(compile_preview(program, &companions).is_ok());
        assert!(compile_preview(program, &BTreeMap::new()).is_err());
        let server = test_server();
        let proposal = json!({
            "token": server.agent_token, "program": program, "files": files,
            "summary": "Review with a decision schema", "inputs": {"review.request": "hello"}
        })
        .to_string();
        let response = request(
            server.address(),
            "POST",
            "/v1/agent/proposals",
            Some(&proposal),
        );
        assert!(response.starts_with("HTTP/1.1 202"), "{response}");
        let saved = request(server.address(), "GET", "/v1/chat", None);
        assert!(saved.contains("schemas/decision.json"), "{saved}");
        let body = json!({"program": program, "filename": "review.omar", "files": files});
        let (status, answer) = check_program(body.to_string().as_bytes());
        assert_eq!(status, 200);
        assert_eq!(answer["ok"], json!(true), "{answer}");
        assert_eq!(answer["team"], json!("review"));

        // Without the file the check fails, naming the import rather than the
        // scratch directory it was looked for in.
        let body = json!({"program": program, "filename": "review.omar"});
        let (status, answer) = check_program(body.to_string().as_bytes());
        assert_eq!(status, 200);
        assert_eq!(answer["ok"], json!(false), "{answer}");
        let error = answer["errors"][0].as_str().unwrap();
        assert!(error.contains("schemas/decision.json"), "{error}");
        assert!(!error.contains("omar-check-"), "{error}");

        // A path that is not the program's own relative reference is refused
        // before anything is written.
        for bad in [
            "../decision.json",
            "/etc/decision.json",
            "",
            "schemas\\decision.json",
        ] {
            let body = json!({
                "program": program, "filename": "review.omar", "files": {bad: "{}"}
            });
            let (status, answer) = check_program(body.to_string().as_bytes());
            assert_eq!(status, 200);
            assert_eq!(answer["ok"], json!(false), "{bad:?}: {answer}");
            let error = answer["errors"][0].as_str().unwrap();
            assert!(error.contains("relative path"), "{bad:?}: {error}");
        }

        // Nor may a file replace the program the request said it was checking.
        for name in ["review.omar", "./review.omar"] {
            let body = json!({
                "program": program, "filename": "review.omar",
                "files": {name: "team Other { input x : string } main { o = Other() }"}
            });
            let (status, answer) = check_program(body.to_string().as_bytes());
            assert_eq!(status, 200);
            assert_eq!(answer["ok"], json!(false), "{name}: {answer}");
            let error = answer["errors"][0].as_str().unwrap();
            assert!(error.contains("the program itself"), "{name}: {error}");
        }

        // And the program's own imports are held to the same directory: a
        // request cannot have the compiler read the host's files by naming
        // them, however many files it brings.
        let elsewhere = tempfile::tempdir().unwrap();
        let outside = elsewhere.path().join("decision.json");
        fs::write(
            &outside,
            r#"{"type":"string","enum":["approved","needs_revision"]}"#,
        )
        .unwrap();
        for import in [
            outside.display().to_string(),
            "../decision.json".to_string(),
        ] {
            let program = program.replace("./schemas/decision.json", &import);
            let companions: BTreeMap<String, String> =
                serde_json::from_value(files.clone()).unwrap();
            assert!(compile_preview(&program, &companions).is_err());
            let body = json!({"program": program, "filename": "review.omar", "files": files});
            let (status, answer) = check_program(body.to_string().as_bytes());
            assert_eq!(status, 200);
            assert_eq!(answer["ok"], json!(false), "{import}: {answer}");
            let error = answer["errors"][0].as_str().unwrap();
            assert!(
                error.contains("inside the program's directory"),
                "{import}: {error}"
            );
        }
    }

    #[test]
    fn web_enum_inputs_reach_the_port_unquoted() {
        // One open input, so `parse_inputs` has nothing else to miss.
        let bytecode: topology::Bytecode = serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Gate",
              "instructions": [
                {"op":"begin_plan","team":"Gate"},
                {"op":"define_type","name":"Decision","type":"string in [\"continue\",\"stop\"]"},
                {"op":"spawn_agent","name":"keeper","backend":"Codex"},
                {"op":"define_port","kind":"input","name":"decision",
                 "type":"string in [\"continue\",\"stop\"]","declared":"Decision"},
                {"op":"define_port","kind":"output","name":"note","type":"string"},
                {"op":"install_reaction","id":"reaction.0","agent":"keeper",
                 "triggers":["decision"],"effects":["note"],"contract":"note","prompt":"p"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap();
        let state = topology::verify(&bytecode).unwrap();
        let encoded = encode_inputs(
            &state,
            &BTreeMap::from([("decision".to_string(), json!("stop"))]),
        )
        .expect("inputs encode");
        assert_eq!(encoded, vec!["decision=stop".to_string()]);
        // What the command line would have been handed, read back the same way.
        let parsed = topology::parse_inputs(&state, &encoded).expect("inputs parse");
        assert_eq!(parsed["decision"], json!("stop"));

        let encoded = encode_inputs(
            &state,
            &BTreeMap::from([("decision".to_string(), json!("maybe"))]),
        )
        .expect("encoding does not judge membership");
        let error = topology::parse_inputs(&state, &encoded)
            .unwrap_err()
            .to_string();
        assert!(error.contains("\"continue\""), "{error}");
        assert!(error.contains("\"maybe\""), "{error}");
    }
    use crate::topology::{AgentState, PortState};

    fn sample_state() -> VmState {
        VmState {
            version: 1,
            team: "Sample".to_string(),
            state_vars: BTreeMap::new(),
            params: BTreeMap::new(),
            types: BTreeMap::new(),
            instances: BTreeMap::new(),
            timers: BTreeMap::new(),
            agents: BTreeMap::from([(
                "worker".to_string(),
                AgentState {
                    backend: "codex".to_string(),
                    instance: String::new(),
                    lifetime: None,
                    model: None,
                    env: Vec::new(),
                },
            )]),
            ports: BTreeMap::from([
                (
                    "request".to_string(),
                    PortState {
                        kind: PortKind::Input,
                        ty: "string".to_string(),
                        declared: None,
                        delay: None,
                        instance: String::new(),
                        physical: false,
                        sources: Vec::new(),
                        title: None,
                    },
                ),
                (
                    "resume".to_string(),
                    PortState {
                        kind: PortKind::Input,
                        ty: "path".to_string(),
                        declared: None,
                        delay: None,
                        instance: String::new(),
                        physical: false,
                        sources: Vec::new(),
                        title: None,
                    },
                ),
                (
                    "answer".to_string(),
                    PortState {
                        kind: PortKind::Output,
                        ty: "string".to_string(),
                        declared: None,
                        delay: None,
                        instance: String::new(),
                        physical: false,
                        sources: Vec::new(),
                        title: None,
                    },
                ),
            ]),
            connections: Vec::new(),
            reactions: BTreeMap::new(),
        }
    }

    fn record(team: &str, status: RunStatus) -> RunRecord {
        RunRecord {
            run_id: format!("{team}-{status:?}"),
            team: team.to_string(),
            status,
            diagram_address: None,
            started_at: 0,
            activity_at: 0,
            finished_at: None,
            error: None,
            present: Vec::new(),
            outputs: BTreeMap::new(),
            state: BTreeMap::new(),
            mutation: None,
        }
    }

    fn test_server() -> Serve {
        let omar_dir = std::env::temp_dir().join(format!("omar-serve-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&omar_dir).expect("temp omar dir");
        Serve::start(
            "127.0.0.1:0".parse().expect("valid address"),
            &Config::default(),
            &omar_dir,
            0,
        )
        .expect("server starts")
    }

    #[test]
    fn trace_history_keeps_recorded_runs_outside_the_control_plane() {
        let server = test_server();
        let context = &server.context;
        let mut archived = record("Example", RunStatus::Completed);
        archived.run_id = Uuid::new_v4().to_string();
        persist_run(context, &archived);
        fs::create_dir_all(trace_dir(context)).unwrap();
        fs::write(trace_path(context, &archived.run_id), b"").unwrap();
        let other = record("Other", RunStatus::Running);
        context
            .runs
            .lock()
            .unwrap()
            .insert(other.run_id.clone(), other);
        let history = trace_runs(context);
        assert_eq!(history.len(), 2);
        assert!(history.iter().any(|r| r.run_id == archived.run_id));
        assert!(!context.runs.lock().unwrap().contains_key(&archived.run_id));
    }

    #[test]
    fn deleting_zero_retires_live_contexts_and_preserves_survivor_history() {
        let dir = tempfile::tempdir().unwrap();
        crate::ea::ensure_default_ea(dir.path()).unwrap();
        let mut config = Config::default();
        config.dashboard.session_prefix = format!("retire-{}-", Uuid::new_v4());
        let server = Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
        let first_message = |server: &Serve, chat: &str| {
            let history = server.workspaces.history.lock().unwrap();
            history.conversation(chat).messages[0].text.clone()
        };
        let survivor = server.session_create_ea("survivor", None).unwrap();
        let chat = server
            .workspaces
            .history
            .lock()
            .unwrap()
            .chat_for_ea(survivor)
            .unwrap();
        let other = server.workspaces.get(&chat).unwrap();
        other
            .publish(ChatRole::Assistant, "Keep this".into(), false, None)
            .unwrap();
        let saved = record("surviving", RunStatus::Paused);
        other
            .runs
            .lock()
            .unwrap()
            .insert(saved.run_id.clone(), saved);
        for status in [RunStatus::Paused, RunStatus::Completed] {
            let saved = record("target", status);
            server
                .context
                .runs
                .lock()
                .unwrap()
                .insert(saved.run_id.clone(), saved);
        }
        let scheduler = crate::scheduler::Scheduler::with_store(
            crate::scheduler::events_store_path(dir.path()),
        );
        assert_eq!(
            server.session_delete_ea(0, &scheduler).unwrap()["deleted_ea"],
            0
        );
        assert!(server
            .workspaces
            .get(&server.context.conversation_id)
            .is_err());
        assert!(server.context.agent_token.lock().unwrap().is_empty());
        assert!(server
            .workspaces
            .contexts
            .lock()
            .unwrap()
            .values()
            .all(|context| context.ea_id == survivor));
        assert!(server.session_runs(Some(0)).is_empty());
        assert_eq!(server.session_runs(Some(survivor)).len(), 1);
        assert_eq!(first_message(&server, &chat), "Keep this");
        assert!(!crate::ea::ea_state_dir(0, dir.path()).exists());
        drop(server);
        let restarted = Serve::start(
            "127.0.0.1:0".parse().unwrap(),
            &config,
            dir.path(),
            survivor,
        )
        .unwrap();
        assert_eq!(first_message(&restarted, &chat), "Keep this");
        assert!(!crate::ea::ea_state_dir(0, dir.path()).exists());
    }

    #[test]
    #[ignore = "requires omarc"]
    fn a_proposal_with_inputs_it_cannot_start_with_goes_back_to_the_assistant() {
        let server = test_server();
        let token = server.context.agent_token.lock().unwrap().clone();
        let propose = |inputs: Value| {
            let proposal = json!({"token": token, "inputs": inputs, "summary": "Payments", "program":
                "team Clerk[clerk : Claude] { input brief : string output done : string task clerk(brief) -> done \"Pay.\" }\nmain Pay { run = Clerk() }"});
            agent_proposal(&server.context, &serde_json::to_vec(&proposal).unwrap())
        };
        for (inputs, problem) in [
            (json!({"brief": "today"}), "unknown input port 'brief'"),
            (json!({}), "missing input 'run.brief'"),
        ] {
            assert_eq!(propose(inputs), (400, json!({"error": problem})));
        }
        assert_eq!(propose(json!({"run.brief": "today"})).0, 202);
        // One that waits for events from outside can start.
        let proposal = json!({"token": token, "inputs": {}, "summary": "Notes", "program":
            "team Clerk[clerk : Claude] { physical action ping : string output done : string task clerk(ping) -> done \"Note it.\" }\nmain Wait { run = Clerk() }"});
        let (status, answer) =
            agent_proposal(&server.context, &serde_json::to_vec(&proposal).unwrap());
        assert_eq!(status, 202, "{answer}");
    }

    #[test]
    #[ignore = "requires omarc"]
    fn builder_proposals_compile_and_preserve_imported_schema_files() {
        let server = test_server();
        let program = "type Decision from \"./schemas/decision.json\"\nteam Review[reviewer : Jev] { input request : string output out : Decision task reviewer(request) -> out \"Choose.\" }\nmain SchemaProposal { review = Review() }";
        let files = BTreeMap::from([(
            "schemas/decision.json".to_string(),
            "{\"type\":\"string\",\"enum\":[\"continue\",\"stop\",\"defer\"]}".to_string(),
        )]);
        let token = server.context.agent_token.lock().unwrap().clone();
        let proposal = json!({"token": token, "program": program, "files": files, "inputs":{"review.request":"Complete input"}, "summary":"Schema flow"});
        let (status, response) =
            agent_proposal(&server.context, &serde_json::to_vec(&proposal).unwrap());
        assert_eq!(status, 202, "{response}");
        let history = server.context.history.lock().unwrap();
        let conversation = history.conversation(&server.context.conversation_id);
        let design = conversation
            .messages
            .last()
            .unwrap()
            .design
            .as_ref()
            .unwrap();
        assert_eq!(design.files, files);
        assert_eq!(design.preview.team, "SchemaProposal");
        drop(history);
        assert!(compile_preview(program, &BTreeMap::new()).is_err());
        let escaped = BTreeMap::from([("../decision.json".into(), "{}".into())]);
        assert!(compile_preview(program, &escaped).is_err());
        let object = BTreeMap::from([(
            "schemas/decision.json".into(),
            "{\"type\":\"object\",\"properties\":{\"title\":{\"type\":\"string\"}},\"required\":[\"title\"]}".into(),
        )]);
        assert!(compile_preview(program, &object).is_ok());
        let invalid = BTreeMap::from([(
            "schemas/decision.json".into(),
            "{\"type\":\"unsupported\"}".into(),
        )]);
        assert!(compile_preview(program, &invalid).is_err());
    }

    #[test]
    fn workflow_editor_workspace_preserves_edits_and_imports_saved_files() {
        let server = test_server();
        let body = json!({"program": "main Review {}", "files": {"schemas/decision.json": "{\"type\":\"string\"}"}});
        let create = || {
            workspace_request(
                &server.workspaces,
                &server.context,
                "POST",
                "/v1/workspaces/workflow",
                &serde_json::to_vec(&body).unwrap(),
            )
            .unwrap()
        };
        let created = create();
        let id = created["workspace"]["id"].as_str().unwrap();
        let ws = crate::workspace::Workspace::load(&server.context.omar_dir, id).unwrap();
        let tree = ws.worktree(&server.context.omar_dir);
        assert_eq!(
            fs::read_to_string(tree.join("schemas/decision.json")).unwrap(),
            "{\"type\":\"string\"}"
        );
        fs::write(tree.join("program.omar"), "main Edited {}").unwrap();
        fs::write(tree.join("extra.json"), "{}").unwrap();
        assert_eq!(
            create()["workspace"]["id"],
            id,
            "reopening must keep saved edits"
        );
        let route = format!("/v1/workspaces/{id}/workflow");
        let imported =
            workspace_request(&server.workspaces, &server.context, "GET", &route, &[]).unwrap();
        assert_eq!(imported["program"], "main Edited {}");
        assert_eq!(imported["files"]["extra.json"], "{}");
        assert_eq!(
            imported["files"]["schemas/decision.json"],
            body["files"]["schemas/decision.json"]
        );
        let malicious = json!({"program": "main Review {}", "files": {"../escape": "bad"}});
        assert!(workspace_request(
            &server.workspaces,
            &server.context,
            "POST",
            "/v1/workspaces/workflow",
            &serde_json::to_vec(&malicious).unwrap()
        )
        .is_err());
        std::os::unix::fs::symlink("/etc/passwd", tree.join("link")).unwrap();
        assert!(
            workspace_request(&server.workspaces, &server.context, "GET", &route, &[]).is_err()
        );
    }

    #[test]
    fn workspace_routes_scope_files_to_the_chat_and_reject_cross_site_requests() {
        let server = test_server();
        let root = &server.context.omar_dir;
        let ws =
            crate::workspace::Workspace::create(root, server.context.ea_id, "run", "writer", None)
                .unwrap();
        fs::write(ws.worktree(root).join("report.txt"), "workspace data").unwrap();
        let other = crate::workspace::Workspace::create(
            root,
            server.context.ea_id + 1,
            "run",
            "other",
            None,
        )
        .unwrap();
        let listing = request(server.address(), "GET", "/v1/workspaces", None);
        assert!(listing.contains(&ws.id));
        assert!(!listing.contains(&other.id));
        let preview = request(
            server.address(),
            "POST",
            &format!("/v1/workspaces/{}/preview", ws.id),
            Some(r#"{"path":"report.txt"}"#),
        );
        assert!(preview.contains("workspace data"));
        let denied = request(
            server.address(),
            "GET",
            &format!("/v1/workspaces/{}", other.id),
            None,
        );
        assert!(denied.contains("workspace belongs to another chat"));
        let mut client = TcpStream::connect(server.address()).unwrap();
        write!(
            client,
            "GET /v1/workspaces HTTP/1.1\r\nHost: {}\r\nOrigin: https://attacker.example\r\n\r\n",
            server.address()
        )
        .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.contains("403 Forbidden"));
        assert!(!response.contains(&ws.id));
        let snapshot = ws.snapshots(root).unwrap()[0].id.clone();
        let restored = workspace_request(
            &server.workspaces,
            &server.context,
            "POST",
            &format!("/v1/workspaces/{}/restore", ws.id),
            serde_json::to_string(&json!({"snapshot":snapshot}))
                .unwrap()
                .as_bytes(),
        )
        .unwrap();
        assert_ne!(restored["workspace"]["id"], ws.id);
    }

    #[test]
    fn window_grace_requires_last_disconnect_and_resets_on_reconnect_or_run() {
        let now = Instant::now();
        let mut presence = Presence::default();
        assert!(!presence.shutdown_due(now + WINDOW_GRACE, false));
        presence.connect().unwrap();
        presence.connect().unwrap();
        presence.clients -= 1;
        assert!(!presence.shutdown_due(now, false));
        presence.clients -= 1;
        assert!(!presence.shutdown_due(now, false));
        assert!(!presence.shutdown_due(now + WINDOW_GRACE - Duration::from_millis(1), false));
        assert!(presence.shutdown_due(now + WINDOW_GRACE, false));
        presence.connect().unwrap();
        assert!(!presence.shutdown_due(now + WINDOW_GRACE, false));
        presence.clients -= 1;
        assert!(!presence.shutdown_due(now + WINDOW_GRACE, true));
        assert!(!presence.shutdown_due(now + WINDOW_GRACE * 2, false));
        assert!(presence.shutdown_due(now + WINDOW_GRACE * 3, false));
        presence.stopping = true;
        assert!(presence.connect().is_err());
    }

    #[test]
    fn runs_in_other_chats_keep_the_runtime_alive_through_teardown() {
        let server = test_server();
        server
            .workspaces
            .history
            .lock()
            .unwrap()
            .select(None)
            .unwrap();
        let id = server.workspaces.history.lock().unwrap().active_id.clone();
        let other = server.workspaces.get(&id).unwrap();
        for status in [RunStatus::Starting, RunStatus::Running, RunStatus::Stopping] {
            other
                .runs
                .lock()
                .unwrap()
                .insert("run".into(), record("background", status));
            {
                let mut presence = server.workspaces.presence.lock().unwrap();
                presence.seen = true;
                presence.idle_since = Some(Instant::now() - WINDOW_GRACE);
            }
            assert!(!server.workspaces.shutdown_if_idle());
            assert!(server
                .workspaces
                .presence
                .lock()
                .unwrap()
                .idle_since
                .is_none());
        }
        other.runs.lock().unwrap().get_mut("run").unwrap().status = RunStatus::Completed;
        assert!(!server.workspaces.shutdown_if_idle());
        server.workspaces.presence.lock().unwrap().idle_since = Some(Instant::now() - WINDOW_GRACE);
        assert!(server.workspaces.shutdown_if_idle());
    }

    #[test]
    fn sse_disconnect_releases_presence_and_stops_the_listener_after_grace() {
        let server = test_server();
        assert!(is_running(server.address()));
        let mut browser = TcpStream::connect(server.address()).unwrap();
        browser
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        write!(
            browser,
            "GET /v1/chat/events HTTP/1.1\r\nHost: localhost\r\n\r\n"
        )
        .unwrap();
        let mut buffer = [0; 1024];
        assert!(browser.read(&mut buffer).unwrap() > 0);
        // Wait for the server to have registered the stream, not merely sent headers.
        let deadline = Instant::now() + Duration::from_secs(2);
        while server.workspaces.presence.lock().unwrap().clients == 0 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        browser.shutdown(std::net::Shutdown::Both).unwrap();
        drop(browser);
        while server.workspaces.presence.lock().unwrap().clients != 0 {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(server.running.load(Ordering::Relaxed));
        server.workspaces.presence.lock().unwrap().idle_since = Some(Instant::now() - WINDOW_GRACE);
        while server.running.load(Ordering::Relaxed) {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(10));
        }
        assert!(!is_running(server.address()));
    }

    fn page_message(text: &str, design: Option<ProposedDesign>) -> ChatMessage {
        ChatMessage {
            sequence: 0,
            role: ChatRole::Assistant,
            text: text.into(),
            progress: false,
            runtime: false,
            ends_turn: false,
            interrupted: false,
            restart: false,
            question: false,
            design,
            selection: vec![],
            files: Vec::new(),
            agent_seq: None,
            at: None,
        }
    }

    fn page_sequences(server: &Serve, query: &str) -> (Vec<u64>, bool) {
        let response = request(
            server.address(),
            "GET",
            &format!("/v1/chat/messages{query}"),
            None,
        );
        assert!(response.contains(" 200 "), "{response}");
        let body: Value = serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(
            body["conversation_id"],
            json!(server.context.conversation_id)
        );
        let sequences = body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|message| message["sequence"].as_u64().unwrap())
            .collect();
        (sequences, body["more"].as_bool().unwrap())
    }

    #[test]
    fn chat_history_pages_back_by_sequence_while_new_messages_arrive() {
        let server = test_server();
        let id = server.context.conversation_id.clone();
        let append = |text: &str| {
            server
                .context
                .history
                .lock()
                .unwrap()
                .append_to(&id, page_message(text, None))
                .unwrap();
        };
        // Empty history: one empty page, nothing older.
        assert_eq!(page_sequences(&server, ""), (vec![], false));
        for n in 1..=120 {
            append(&format!("message {n}"));
        }
        // The newest page, oldest first.
        let (newest, more) = page_sequences(&server, "");
        assert_eq!(newest, (71..=120).collect::<Vec<_>>());
        assert!(more);
        // Messages sent between page fetches do not shift the older pages.
        for n in 121..=130 {
            append(&format!("message {n}"));
        }
        let (older, more) = page_sequences(&server, "?before=71");
        assert_eq!(older, (21..=70).collect::<Vec<_>>());
        assert!(more);
        // The start of history: a short last page, then nothing.
        let (oldest, more) = page_sequences(&server, "?before=21&limit=50");
        assert_eq!(oldest, (1..=20).collect::<Vec<_>>());
        assert!(!more);
        assert_eq!(page_sequences(&server, "?before=1"), (vec![], false));
        // Limits are bounded either way; a bad cursor is refused.
        assert_eq!(page_sequences(&server, "?before=11&limit=0").0, vec![10]);
        assert_eq!(page_sequences(&server, "?limit=100000").0.len(), 130);
        assert!(
            request(server.address(), "GET", "/v1/chat/messages?before=x", None).contains(" 400 ")
        );
        // The full history stays available to existing clients.
        let full = request(server.address(), "GET", "/v1/chat", None);
        assert!(full.contains("message 1\"") && full.contains("message 130\""));
    }

    #[test]
    fn the_chat_stream_carries_the_assistants_events_when_asked() {
        let server = test_server();
        let context = &server.context;
        let log = crate::backend::events::log_path(
            &context.omar_dir,
            &crate::ea::ea_manager_session(context.ea_id, &context.session_prefix),
        );
        let mut events = crate::backend::events::Log::open(&log).unwrap();
        events.push(crate::backend::events::Event::status("busy", None));
        events.flush();
        let open = |query: &str| {
            let mut browser = TcpStream::connect(server.address()).unwrap();
            write!(
                browser,
                "GET /v1/chat/events{query} HTTP/1.1\r\nHost: localhost\r\n\r\n"
            )
            .unwrap();
            browser
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            browser
        };
        let read_until = |browser: &mut TcpStream, needle: &str| {
            let mut seen = String::new();
            let mut buffer = [0; 65536];
            while !seen.contains(needle) {
                let read = browser.read(&mut buffer).unwrap();
                assert!(read > 0, "{seen}");
                seen.push_str(&String::from_utf8_lossy(&buffer[..read]));
            }
            seen
        };
        // Resuming: what came after the seq the tab saw, then what follows.
        let mut resumed = open("?agent_after=0");
        let replay = read_until(&mut resumed, "\"state\":\"busy\"");
        assert!(replay.contains("event: agent_event\nid: 1\n"), "{replay}");
        // `agent=1`: only what happens from now on.
        let mut live = open("?agent=1");
        let start = read_until(&mut live, "event: chat_state");
        assert!(!start.contains("agent_event"), "{start}");
        events.push(crate::backend::events::Event::status("idle", None));
        events.flush();
        let next = read_until(&mut live, "\"state\":\"idle\"");
        assert!(next.contains("event: agent_event\nid: 2\n"), "{next}");
        // Without either, no assistant events, as before.
        let mut plain = open("");
        let start = read_until(&mut plain, "event: chat_state");
        assert!(!start.contains("agent_event"), "{start}");
    }

    #[test]
    fn chat_stream_tail_replays_the_newest_messages_and_the_latest_proposal() {
        let server = test_server();
        let id = server.context.conversation_id.clone();
        let proposal = ProposedDesign {
            files: BTreeMap::new(),
            program: include_str!("../web/tests/fixtures/review-flow.omar").into(),
            inputs: BTreeMap::new(),
            preview: serde_json::from_str(include_str!(
                "../web/tests/fixtures/diagram-snapshot.v1.json"
            ))
            .unwrap(),
            lemmas: String::new(),
            properties: Vec::new(),
        };
        {
            let mut history = server.context.history.lock().unwrap();
            history
                .append_to(&id, page_message("old proposal", Some(proposal)))
                .unwrap();
            for n in 2..=10 {
                history
                    .append_to(&id, page_message(&format!("message {n}"), None))
                    .unwrap();
            }
        }
        let replay = |query: &str| {
            let mut browser = TcpStream::connect(server.address()).unwrap();
            write!(
                browser,
                "GET /v1/chat/events{query} HTTP/1.1\r\nHost: localhost\r\n\r\n"
            )
            .unwrap();
            browser
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut seen = String::new();
            let mut buffer = [0; 65536];
            while !seen.contains("event: chat_state") {
                let read = browser.read(&mut buffer).unwrap();
                assert!(read > 0, "{seen}");
                seen.push_str(&String::from_utf8_lossy(&buffer[..read]));
            }
            seen
        };
        let tail = replay("?tail=3");
        let ids: Vec<&str> = tail
            .lines()
            .filter_map(|line| line.strip_prefix("id: "))
            .collect();
        assert_eq!(ids, ["8", "9", "10"], "{tail}");
        assert!(tail.contains("event: latest_proposal") && tail.contains("old proposal"));
        // Once the proposal is in the tail, it is replayed in place only.
        let within = replay("?tail=10");
        assert!(!within.contains("event: latest_proposal"));
        assert!(within.contains("event: design_proposed") && within.contains("id: 1\n"));
        // A reconnect holding up to 5 catches up on everything since,
        // however far past the tail; one already current gets the tail.
        let ids = |seen: &str| -> Vec<String> {
            seen.lines()
                .filter_map(|line| line.strip_prefix("id: ").map(str::to_owned))
                .collect()
        };
        assert_eq!(ids(&replay("?tail=3&after=5")), ["6", "7", "8", "9", "10"]);
        assert_eq!(ids(&replay("?tail=3&after=10")), ["8", "9", "10"]);
        // Without `tail`, the whole history, as before.
        let all = replay("");
        assert_eq!(
            all.matches("\nid: ").count() + usize::from(all.starts_with("id: ")),
            10
        );
        assert!(!all.contains("event: latest_proposal"));
    }

    #[test]
    fn chat_history_routes_reopen_only_the_selected_conversation() {
        let server = test_server();
        let first = server.context.history.lock().unwrap().active_id.clone();
        server
            .context
            .publish_with_selection(
                ChatRole::Operator,
                "Release planning".into(),
                false,
                None,
                vec!["flow.planner".into()],
            )
            .unwrap();
        let created = request(server.address(), "POST", "/v1/chats", Some("{}"));
        assert!(created.contains(" 200 "), "{created}");
        let second = server.context.history.lock().unwrap().active_id.clone();
        assert_ne!(first, second);
        let empty = request(server.address(), "GET", "/v1/chat", None);
        assert!(empty.contains("\"messages\":[]"), "{empty}");
        let list = request(server.address(), "GET", "/v1/chats", None);
        assert!(
            list.contains("Release planning") && list.contains(&second),
            "{list}"
        );
        let reopened = request(
            server.address(),
            "POST",
            &format!("/v1/chats/{first}/activate"),
            Some("{}"),
        );
        assert!(reopened.contains(" 200 "), "{reopened}");
        let chat = request(server.address(), "GET", "/v1/chat", None);
        assert!(
            chat.contains("Release planning") && chat.contains("flow.planner"),
            "{chat}"
        );
        assert!(request(
            server.address(),
            "POST",
            "/v1/chats/unknown/activate",
            Some("{}")
        )
        .contains(" 404 "));
        let stale_run =
            json!({"conversation_id": second, "program": "must not be compiled"}).to_string();
        assert!(request(server.address(), "POST", "/v1/runs", Some(&stale_run)).contains(" 409 "));
        let stale =
            json!({"conversation_id": second, "text": "This belongs elsewhere"}).to_string();
        assert!(request(server.address(), "POST", "/v1/chat", Some(&stale)).contains(" 409 "));
        assert!(
            !request(server.address(), "GET", "/v1/chat", None).contains("This belongs elsewhere")
        );
        assert_eq!(server.context.runs.lock().unwrap().len(), 0);
    }

    #[test]
    fn deletion_requires_archiving_and_confirmation_and_blocks_late_writes() {
        let server = test_server();
        let id = server.context.conversation_id.clone();
        server
            .context
            .publish_with_selection(
                ChatRole::Operator,
                "Delete only this test".into(),
                false,
                None,
                vec![],
            )
            .unwrap();
        let delete = format!("/v1/chats/{id}/delete");
        assert!(request(
            server.address(),
            "POST",
            &delete,
            Some(r#"{"confirm":true}"#)
        )
        .contains(" 409 "));
        assert!(request(
            server.address(),
            "POST",
            &format!("/v1/chats/{id}/archive"),
            Some("{}")
        )
        .contains(" 200 "));
        assert!(request(server.address(), "GET", "/v1/chats/archived", None)
            .contains("Delete only this test"));
        assert!(request(server.address(), "POST", &delete, Some("{}")).contains(" 400 "));
        assert!(request(
            server.address(),
            "POST",
            &delete,
            Some(r#"{"confirm":false}"#)
        )
        .contains(" 400 "));
        server.context.chat.lock().unwrap().busy = true;
        assert!(request(
            server.address(),
            "POST",
            &delete,
            Some(r#"{"confirm":true}"#)
        )
        .contains(" 409 "));
        server.context.chat.lock().unwrap().busy = false;
        assert!(request(
            server.address(),
            "POST",
            &delete,
            Some(r#"{"confirm":true}"#)
        )
        .contains(" 200 "));
        assert!(!request(server.address(), "GET", "/v1/chats/archived", None).contains(&id));
        assert!(request(
            server.address(),
            "POST",
            &format!("/v1/chats/{id}/restore"),
            Some("{}")
        )
        .contains(" 404 "));
        assert!(request(
            server.address(),
            "GET",
            &format!("/chats/{id}/v1/chat"),
            None
        )
        .contains(" 404 "));
        assert!(server
            .context
            .publish_with_selection(
                ChatRole::Assistant,
                "Late result".into(),
                false,
                None,
                vec![]
            )
            .is_err());
        assert_eq!(start_run(&server.context, b"{}").0, 409);
        assert_eq!(send_to_ea(&server.context, b"{}").0, 409);
        assert!(server
            .context
            .history
            .lock()
            .unwrap()
            .conversation(&id)
            .messages
            .is_empty());
        // The hidden ID remains in the list for stale tabs to leave this chat.
        assert!(request(server.address(), "GET", "/v1/chats", None).contains(&id));
    }

    #[test]
    fn an_operator_message_is_published_before_the_assistant_finishes_relaunching() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.dashboard.session_prefix = format!("sendfirst-{}-", Uuid::new_v4());
        let server = Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
        let context = server.context.clone();
        let session = crate::ea::ea_manager_session(context.ea_id, &context.session_prefix);
        // Exits at once; no real assistant is started.
        *context.command.lock().unwrap() = "true".into();
        context.chat.lock().unwrap().needs_relaunch = true;
        let (subscriber, received) = mpsc::sync_channel(8);
        context.chat.lock().unwrap().subscribers.push(subscriber);
        // The relaunch reads the agent token, so holding it keeps the
        // relaunch from finishing: a slow assistant start.
        let starting = context.agent_token.lock().unwrap();
        let send = thread::spawn({
            let context = context.clone();
            move || send_to_ea(&context, br#"{"text":"Hello"}"#)
        });
        let broadcast = received.recv_timeout(Duration::from_secs(10));
        let saved = context
            .history
            .lock()
            .unwrap()
            .conversation(&context.conversation_id)
            .messages
            .iter()
            .any(|message| message.role == ChatRole::Operator && message.text == "Hello");
        drop(starting);
        let (status, _) = send.join().unwrap();
        let _ = TmuxClient::new("").kill_session(&session);
        let broadcast = broadcast.expect("message broadcast while the assistant was starting");
        assert_eq!(broadcast.role, ChatRole::Operator);
        assert_eq!(broadcast.text, "Hello");
        assert!(saved, "message saved while the assistant was starting");
        // `true` is no assistant: the failed delivery is still reported.
        assert_eq!(status, 502);
    }

    #[test]
    fn turns_are_served_in_ticket_order_and_an_unused_ticket_does_not_stall_them() {
        let turns = Arc::new(Turns::default());
        let order = Arc::new(Mutex::new(Vec::new()));
        let held = turns.wait();
        let first = turns.ticket();
        let unused = turns.ticket();
        let second = turns.ticket();
        let waiters: Vec<_> = [(second, "second"), (first, "first")]
            .into_iter()
            .map(|(ticket, name)| {
                // Tickets borrow `turns`; move a number across the thread instead.
                let number = ticket.number;
                std::mem::forget(ticket);
                let (turns, order) = (turns.clone(), order.clone());
                thread::spawn(move || {
                    let _turn = turns.take(number);
                    order.lock().unwrap().push(name);
                })
            })
            .collect();
        thread::sleep(Duration::from_millis(50));
        assert!(order.lock().unwrap().is_empty(), "nothing runs while held");
        drop(held);
        drop(unused);
        for waiter in waiters {
            waiter.join().unwrap();
        }
        assert_eq!(*order.lock().unwrap(), ["first", "second"]);
    }

    #[test]
    fn publishing_and_replies_do_not_wait_for_the_assistant_to_start() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        // No session of this name exists, so delivery fails without reaching
        // any assistant.
        config.dashboard.session_prefix = format!("replyfirst-{}-", Uuid::new_v4());
        let server = Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
        let context = server.context.clone();
        context.chat.lock().unwrap().needs_relaunch = false;
        let (subscriber, received) = mpsc::sync_channel(8);
        context.chat.lock().unwrap().subscribers.push(subscriber);
        // An assistant still starting, as the chat's opening relaunch holds it.
        let starting = context.assistant.wait();
        let send = thread::spawn({
            let context = context.clone();
            move || send_to_ea(&context, br#"{"text":"First"}"#)
        });
        let first = received.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(first.text, "First");
        // The next send is shown too, queued behind the first's delivery.
        let next = thread::spawn({
            let context = context.clone();
            move || send_to_ea(&context, br#"{"text":"Second"}"#)
        });
        let second = received.recv_timeout(Duration::from_secs(10)).unwrap();
        assert_eq!(second.text, "Second");
        let reply = json!({"token": server.agent_token, "text": "Answer", "progress": true});
        assert_eq!(
            agent_reply(&context, reply.to_string().as_bytes()).0,
            202,
            "a reply is published while the assistant is starting"
        );
        assert_eq!(received.try_recv().unwrap().text, "Answer");
        drop(starting);
        send.join().unwrap();
        next.join().unwrap();
    }

    #[test]
    fn notes_and_questions_can_quote_a_complete_answer() {
        let server = test_server();
        let example = r#"{"working":"example","text":"hello","files":[]}"#;
        for (progress, question) in [(true, false), (false, true)] {
            let reply = json!({"token":server.agent_token, "text":example,
                "progress":progress, "question":question});
            assert_eq!(
                agent_reply(&server.context, reply.to_string().as_bytes()).0,
                202
            );
            let history = server.context.history.lock().unwrap();
            let last = history.active().messages.last().unwrap();
            assert_eq!(last.text, example);
            assert_eq!((last.progress, last.question), (progress, question));
        }
    }

    #[test]
    fn closing_words_are_the_answer_only_when_none_was_sent() {
        let server = test_server();
        let context = server.context.clone();
        let say = |text: &str, progress: bool, closing: bool| {
            let reply = json!({"token": server.agent_token, "text": text, "progress": progress, "closing": closing, "asked": closing});
            agent_reply(&context, reply.to_string().as_bytes()).0
        };
        let ask = |text: &str| {
            context
                .publish_with_selection(ChatRole::Operator, text.into(), false, None, vec![])
                .unwrap();
            context.chat.lock().unwrap().busy = true;
        };
        let last = || {
            let history = context.history.lock().unwrap();
            let chat = history.conversation(&context.conversation_id);
            chat.messages.last().map(|message| message.text.clone())
        };
        assert_eq!(say("Ready.", false, true), 200);
        assert_eq!(last(), None, "nobody asked");

        ask("Is it done?");
        assert_eq!(say("Looking.", true, false), 202);
        // A legacy close cannot be asked again for a missing attachment.
        let legacy = json!({"token":server.agent_token, "text":"It is [done](file:done.txt).", "closing":true});
        assert_eq!(agent_reply(&context, legacy.to_string().as_bytes()).0, 202);
        assert_eq!(last().as_deref(), Some("It is [done](file:done.txt)."));
        assert!(!context.chat.lock().unwrap().busy);

        ask("Are you sure?");
        assert_eq!(say("Yes.", false, false), 202);
        assert_eq!(say("I have answered.", false, true), 200);
        assert_eq!(last().as_deref(), Some("Yes."));

        // Of the object that a message asks for, the operator gets the answer.
        ask("What is 40 + 2?");
        let said = r#"{"working": "40 + 2", "text": "42", "files": []}"#;
        let part = r#"Here it is: {"working": "40 + 2"}"#;
        let no_file = r#"{"working": "", "text": "[It](file:it.txt)"}"#;
        for refused in [
            part,
            &format!("Here it is: {said}"),
            no_file,
            "It is [done](file:done.txt).",
            "{}",
            r#"{"text":"42""#,
        ] {
            assert_eq!(say(refused, false, true), 400, "{refused}");
        }
        assert_eq!(say(&format!("```json\n{said}\n```"), false, true), 202);
        assert_eq!(last().as_deref(), Some("42"));
        assert_eq!(say(r#"{"working": "40 + 2"}"#, false, true), 200);
        // Claude was not asked for that object, so its words stay as they are.
        ask("Show me the format.");
        let own = json!({"token": server.agent_token, "text": part, "closing": true});
        assert_eq!(agent_reply(&context, own.to_string().as_bytes()).0, 202);
        assert_eq!(last().as_deref(), Some(part));

        // Without its working, too. Other JSON is what the operator asked for.
        ask("What is 40 + 2?");
        let bare = r#"{"text": "42", "files": []}"#;
        assert_eq!(say(bare, false, true), 202);
        assert_eq!(last().as_deref(), Some("42"));
        ask("The number only.");
        assert_eq!(say("42", false, true), 202);
        assert_eq!(last().as_deref(), Some("42"));
        ask("Which set?");
        assert_eq!(say("{1, 2}", false, true), 202);
        assert_eq!(last().as_deref(), Some("{1, 2}"));
        ask("Only JSON, please.");
        let other = r#"{"text": "42", "count": 1}"#;
        assert_eq!(say(other, false, true), 202);
        assert_eq!(last().as_deref(), Some(other));

        // Sent with the tool it counts as well, but any other JSON is a message.
        ask("And now?");
        assert_eq!(say(said, false, false), 202);
        assert_eq!(last().as_deref(), Some("42"));
        for example in [
            r#"Such as {"working": true, "text": "Hi"}."#,
            r#"{"working": true, "text": "Hi", "count": 5}"#,
            r#"{"working": "yes", "text": 5}"#,
            r#"{"working": "#,
        ] {
            ask("What does it say?");
            assert_eq!(say(example, false, false), 202);
            assert_eq!(last().as_deref(), Some(example));
        }

        // The operator writes again while a turn runs: its words answer what it
        // took in, whether that waited for a turn of its own or joined it.
        let inbox = crate::manager::assistant_inbox(&context.omar_dir, context.ea_id);
        std::fs::create_dir_all(inbox.parent().unwrap()).unwrap();
        let runs = |began: u64, joined: Value| {
            let turn =
                json!({"id":"m","text":"","operator":true,"tries":1,"began":began,"joined":joined});
            std::fs::write(&inbox, json!({"pending":[turn]}).to_string()).unwrap();
        };
        let now = || {
            let now = crate::chat_history::now();
            std::thread::sleep(Duration::from_millis(2));
            now
        };
        ask("What is 40 + 2?");
        runs(now(), json!([]));
        ask("And 2 + 2?");
        assert_eq!(say("42", false, true), 202);
        let began = now();
        runs(began, json!([]));
        assert_eq!(say("4, or shall I add 40?", false, true), 202);
        ask("Yes.");
        runs(began, json!([["Yes.", now()]]));
        assert_eq!(say("44", false, true), 202);
        assert_eq!(say("That was all.", false, true), 200);
        assert_eq!(last().as_deref(), Some("44"));
    }

    #[test]
    fn removing_chat_preserves_history_blocks_active_work_and_can_be_undone() {
        let server = test_server();
        let id = server.context.conversation_id.clone();
        server
            .context
            .publish_with_selection(
                ChatRole::Operator,
                "Keep this workflow".into(),
                false,
                None,
                vec![],
            )
            .unwrap();
        let path = format!("/v1/chats/{id}/remove");
        server.context.chat.lock().unwrap().busy = true;
        assert!(request(server.address(), "POST", &path, Some("{}")).contains(" 409 "));
        server.context.chat.lock().unwrap().busy = false;
        for status in [
            RunStatus::Starting,
            RunStatus::Running,
            RunStatus::Paused,
            RunStatus::Stopping,
        ] {
            server
                .context
                .runs
                .lock()
                .unwrap()
                .insert("test".into(), record("Team", status));
            assert!(request(server.address(), "POST", &path, Some("{}")).contains(" 409 "));
        }
        server.context.runs.lock().unwrap().clear();
        assert!(request(server.address(), "POST", &path, Some("{}")).contains(" 200 "));
        let listing = request(server.address(), "GET", "/v1/chats", None);
        let listing: Value =
            serde_json::from_str(listing.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert!(listing["conversations"]
            .as_array()
            .unwrap()
            .iter()
            .all(|chat| chat["id"] != id));
        assert!(request(server.address(), "GET", "/v1/chats/removed", None)
            .contains("Keep this workflow"));
        assert!(request(
            server.address(),
            "GET",
            &format!("/chats/{id}/v1/chat"),
            None
        )
        .contains(" 404 "));
        assert!(request(
            server.address(),
            "POST",
            &format!("/v1/chats/{id}/activate"),
            Some("{}")
        )
        .contains(" 404 "));
        // A cached Context from a request admitted before removal must not run.
        assert_eq!(start_run(&server.context, b"{}").0, 409);
        assert_eq!(send_to_ea(&server.context, b"{}").0, 409);
        assert!(request(
            server.address(),
            "POST",
            &format!("/v1/chats/{id}/restore"),
            Some("{}")
        )
        .contains(" 200 "));
        assert!(request(
            server.address(),
            "GET",
            &format!("/chats/{id}/v1/chat"),
            None
        )
        .contains("Keep this workflow"));
    }

    #[test]
    fn chats_keep_independent_replies_runs_and_ea_workspaces() {
        let server = test_server();
        let first = &server.context;
        first.chat.lock().unwrap().busy = true;
        first
            .runs
            .lock()
            .unwrap()
            .insert("live".into(), record("Team", RunStatus::Running));
        let thinking = first.chat_operation.lock().unwrap();
        let created = request(server.address(), "POST", "/v1/chats", Some("{}"));
        assert!(created.contains(" 200 "), "{created}");
        drop(thinking);
        let id = server.workspaces.history.lock().unwrap().active_id.clone();
        let second = server.workspaces.get(&id).unwrap();
        assert_ne!(first.ea_id, second.ea_id);
        assert_ne!(first.conversation_id, second.conversation_id);
        assert!(first.chat.lock().unwrap().busy);
        assert!(second.runs.lock().unwrap().is_empty());
        let reply = json!({"token": server.agent_token, "text": "Background answer"}).to_string();
        assert!(
            request(server.address(), "POST", "/v1/agent/reply", Some(&reply)).contains(" 202 ")
        );
        assert!(!first.chat.lock().unwrap().busy);
        assert!(request(
            server.address(),
            "GET",
            &format!("/chats/{}/v1/chat", first.conversation_id),
            None
        )
        .contains("Background answer"));
        assert!(!request(
            server.address(),
            "GET",
            &format!("/chats/{id}/v1/chat"),
            None
        )
        .contains("Background answer"));
        assert!(request(
            server.address(),
            "GET",
            &format!("/chats/{id}/v1/runs/live"),
            None
        )
        .contains(" 404 "));
        assert!(request(
            server.address(),
            "POST",
            &format!("/chats/{id}/v1/agent/reply"),
            Some(&reply)
        )
        .contains(" 403 "));
        assert!(request(
            server.address(),
            "POST",
            &format!("/v1/chats/{}/activate", first.conversation_id),
            Some("{}")
        )
        .contains(" 200 "));
        assert_eq!(
            first.runs.lock().unwrap()["live"].status,
            RunStatus::Running
        );
        let listing = request(server.address(), "GET", "/v1/chats", None);
        assert!(listing.contains("Team-Running"), "{listing}");
    }

    #[test]
    fn every_assistant_backend_reopens_the_same_saved_conversation() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        let mut history =
            History::load(crate::ea::ea_state_dir(0, dir.path()).join("chats.json")).unwrap();
        let id = history.active_id.clone();
        history
            .append(ChatMessage {
                sequence: 0,
                role: ChatRole::Operator,
                text: "Keep this across harnesses".into(),
                progress: false,
                runtime: false,
                ends_turn: false,
                interrupted: false,
                restart: false,
                question: false,
                design: None,
                selection: vec![],
                files: Vec::new(),
                agent_seq: None,
                at: None,
            })
            .unwrap();
        for kind in crate::backend::ASSISTANT {
            config.agent.default_command = crate::backend::of(kind).default_command().into();
            let server =
                Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
            assert_eq!(server.context.conversation_id, id);
            assert!(server.context.chat.lock().unwrap().needs_context);
            let response = request(server.address(), "GET", "/v1/chat", None);
            assert!(
                response.contains("Keep this across harnesses"),
                "{}: {response}",
                kind.name()
            );
            let response = request(server.address(), "GET", "/v1/agent", None);
            assert!(
                response.contains(&format!("\"backend\":\"{}\"", kind.name())),
                "{response}"
            );
        }
    }

    #[test]
    fn reopening_saved_chats_keeps_their_ea_assignments() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::default();
        let server = Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
        let first = server.context.conversation_id.clone();
        assert!(request(server.address(), "POST", "/v1/chats", Some("{}")).contains(" 200 "));
        let second = server.workspaces.history.lock().unwrap().active_id.clone();
        let second_ea = server.workspaces.get(&second).unwrap().ea_id;
        drop(server);
        let resumed = Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
        assert_eq!(resumed.ea_id, second_ea);
        assert_eq!(resumed.workspaces.get(&first).unwrap().ea_id, 0);
        assert_eq!(resumed.workspaces.get(&second).unwrap().ea_id, second_ea);
        assert!(resumed.context.runs.lock().unwrap().is_empty());
    }

    /// A paused run is durable state: the daemon that paused it may be gone
    /// by the time it is resumed, so the next one offers it under its own
    /// id, to the chat and to the CLI alike. A stopped one is not offered.
    #[test]
    fn a_paused_run_survives_a_runtime_restart() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::default();
        let server = Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
        for (id, team) in [("parked", "Cadence"), ("given-up", "Other")] {
            server.context.runs.lock().unwrap().insert(
                id.to_string(),
                RunRecord {
                    run_id: id.to_string(),
                    team: team.to_string(),
                    status: RunStatus::Running,
                    diagram_address: None,
                    started_at: 1,
                    activity_at: 0,
                    finished_at: None,
                    error: None,
                    present: Vec::new(),
                    outputs: BTreeMap::new(),
                    state: BTreeMap::new(),
                    mutation: None,
                },
            );
            finish_run(
                &server.context,
                id,
                Ok(topology::RunOutcome {
                    end: topology::RunEnd::Paused,
                    outputs: BTreeMap::new(),
                    state: BTreeMap::new(),
                    diagram: None,
                }),
            );
        }
        assert!(request(
            server.address(),
            "POST",
            "/v1/runs/given-up/stop",
            Some("{}")
        )
        .contains(" 200 "));
        // The daemon died between the deployment parking and the record
        // saying so: the deployment record settles it.
        let mut mid = record("Mid", RunStatus::Pausing);
        mid.run_id = "mid-pause".to_string();
        mid.started_at = 2;
        persist_run(&server.context, &mid);
        let mut deployment = crate::deploy::DeploymentRecord::create("Mid", BTreeMap::new());
        for state in [
            crate::deploy::DeploymentState::Deploying,
            crate::deploy::DeploymentState::Running,
            crate::deploy::DeploymentState::Pausing,
            crate::deploy::DeploymentState::Paused,
        ] {
            deployment.advance(state, None).unwrap();
        }
        let mid_dir = crate::deploy::dir_for(dir.path(), 0, "Mid");
        fs::create_dir_all(&mid_dir).unwrap();
        deployment.save(&mid_dir).unwrap();
        drop(server);
        let resumed = Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
        let response = request(resumed.address(), "GET", "/v1/runs/parked", None);
        assert!(
            response.contains(" 200 ") && response.contains("\"status\":\"paused\""),
            "{response}"
        );
        assert!(request(resumed.address(), "GET", "/v1/runs/given-up", None).contains(" 404 "));
        // The chat shows the latest parked run; both are listed for the CLI.
        let listing = request(resumed.address(), "GET", "/v1/chats", None);
        assert!(listing.contains("\"run_id\":\"mid-pause\""), "{listing}");
        let mid = request(resumed.address(), "GET", "/v1/runs/mid-pause", None);
        assert!(mid.contains("\"status\":\"paused\""), "{mid}");
        assert_eq!(resumed.session_runs(Some(0)).len(), 2);
        // A second chat on the same OMAR agent does not offer the runs twice.
        assert!(request(resumed.address(), "POST", "/v1/chats", Some("{}")).contains(" 200 "));
        assert_eq!(resumed.session_runs(None).len(), 2);
    }

    /// A hard stop accepted while the runner settled on pausing is not lost
    /// to the pause: the run is given up, as one asked of a paused run is.
    #[test]
    fn a_hard_stop_accepted_as_the_run_pauses_gives_it_up() {
        let server = test_server();
        let context = &server.context;
        let mut running = record("Racer", RunStatus::Running);
        running.run_id = "racer".into();
        context
            .runs
            .lock()
            .unwrap()
            .insert(running.run_id.clone(), running);
        assert_eq!(hard_stop_run(context, "racer").0, 202);
        let dir = crate::deploy::dir_for(&context.omar_dir, context.ea_id, "Racer");
        assert!(crate::deploy::hard_stop_requested(&dir));
        finish_run(
            context,
            "racer",
            Ok(topology::RunOutcome {
                end: topology::RunEnd::Paused,
                outputs: BTreeMap::new(),
                state: BTreeMap::new(),
                diagram: None,
            }),
        );
        assert_eq!(
            context.runs.lock().unwrap()["racer"].status,
            RunStatus::Stopped
        );
        assert!(!crate::deploy::hard_stop_requested(&dir));
        // A stale request is gone before the team's next run is published.
        crate::deploy::request_hard_stop(&dir).unwrap();
        clear_stale_hard_stop(context, "Racer").unwrap();
        assert!(!crate::deploy::hard_stop_requested(&dir));
    }

    /// So is a graceful one: also over a mutation's pause, whose resume would
    /// otherwise have the stopped run accept events again.
    #[test]
    fn a_stop_accepted_as_the_run_pauses_gives_it_up() {
        let server = test_server();
        let context = &server.context;
        let mut pausing = record("Racer", RunStatus::Pausing);
        pausing.run_id = "racer".into();
        context
            .runs
            .lock()
            .unwrap()
            .insert(pausing.run_id.clone(), pausing);
        let dir = crate::deploy::dir_for(&context.omar_dir, context.ea_id, "Racer");
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(stop_run(context, "racer").0, 202);
        // As the runner does once its pause is captured.
        crate::deploy::clear_stop(&dir).unwrap();
        finish_run(
            context,
            "racer",
            Ok(topology::RunOutcome {
                end: topology::RunEnd::Paused,
                outputs: BTreeMap::new(),
                state: BTreeMap::new(),
                diagram: None,
            }),
        );
        assert_eq!(
            context.runs.lock().unwrap()["racer"].status,
            RunStatus::Stopped
        );
    }

    /// The daemon died after the runner recorded a hard stop and before the
    /// run record said so: the deployment settles it on restart, rather than
    /// the run vanishing.
    #[test]
    fn a_hard_stop_the_daemon_never_recorded_is_recovered() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config::default();
        let server = Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
        let mut cut = record("Cut", RunStatus::Stopping);
        cut.run_id = "cut".to_string();
        persist_run(&server.context, &cut);
        let mut deployment = crate::deploy::DeploymentRecord::create("Cut", BTreeMap::new());
        deployment
            .advance(crate::deploy::DeploymentState::Deploying, None)
            .unwrap();
        deployment
            .advance(crate::deploy::DeploymentState::Running, None)
            .unwrap();
        deployment
            .advance(
                crate::deploy::DeploymentState::Cancelled,
                Some(&format!("{} at tag (0, 0)", topology::HARD_STOPPED)),
            )
            .unwrap();
        let cut_dir = crate::deploy::dir_for(dir.path(), 0, "Cut");
        fs::create_dir_all(&cut_dir).unwrap();
        deployment.save(&cut_dir).unwrap();
        drop(server);
        let resumed = Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
        let response = request(resumed.address(), "GET", "/v1/runs/cut", None);
        assert!(
            response.contains(" 200 ") && response.contains("\"status\":\"hard_stopped\""),
            "{response}"
        );
    }

    /// The file viewer sees one run's workspaces, not every workspace the
    /// OMAR agent ever had: the deployment's own, plus copies restored from them.
    #[test]
    fn a_run_lists_only_its_own_workspaces() {
        let server = test_server();
        let address = server.address();
        let root = &server.context.omar_dir;
        let mine = crate::workspace::Workspace::create(root, 0, "d1", "leader", None).unwrap();
        let _earlier = crate::workspace::Workspace::create(root, 0, "d0", "leader", None).unwrap();
        let snapshot = mine.snapshot(root, "v").unwrap();
        let copy = mine.restore(root, &snapshot.id).unwrap();
        let mut deployment = crate::deploy::DeploymentRecord::create("Cadence", BTreeMap::new());
        deployment
            .workspaces
            .insert("leader".into(), mine.id.clone());
        let dir = crate::deploy::dir_for(root, 0, "Cadence");
        std::fs::create_dir_all(&dir).unwrap();
        deployment.save(&dir).unwrap();
        server
            .context
            .runs
            .lock()
            .unwrap()
            .insert("run-1".into(), record("Cadence", RunStatus::Running));
        let response = request(address, "GET", "/v1/runs/run-1/workspaces", None);
        assert!(response.contains(" 200 "), "{response}");
        let body: Value = serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let listed: std::collections::BTreeSet<&str> = body["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .map(|w| w["id"].as_str().unwrap())
            .collect();
        assert_eq!(
            listed,
            [mine.id.as_str(), copy.id.as_str()].into_iter().collect()
        );
        assert!(request(address, "GET", "/v1/runs/nobody/workspaces", None).contains(" 404 "));
        // Still every workspace for the OMAR-agent-wide listing the CLI uses.
        assert_eq!(crate::workspace::list(root, 0).unwrap().len(), 3);
    }

    /// A later run of the team owns its live checkpoint directory; an
    /// earlier run's listing says so instead of showing the newer lineage.
    #[test]
    fn a_superseded_run_does_not_list_the_new_lineage() {
        let server = test_server();
        let address = server.address();
        {
            let mut runs = server.context.runs.lock().expect("runs");
            let mut older = record("Cadence", RunStatus::Completed);
            older.started_at = 1;
            let mut newer = record("Cadence", RunStatus::Running);
            newer.started_at = 2;
            runs.insert("old".to_string(), older);
            runs.insert("new".to_string(), newer);
        }
        let dir = crate::deploy::dir_for(&server.context.omar_dir, 0, "Cadence");
        std::fs::create_dir_all(&dir).expect("deployment dir");
        let response = request(address, "GET", "/v1/runs/old/checkpoints", None);
        assert!(
            response.contains(" 409 ") && response.contains("archived"),
            "{response}"
        );
        assert!(request(address, "GET", "/v1/runs/old/checkpoints/x", None).contains(" 409 "));
        assert!(request(address, "GET", "/v1/runs/new/checkpoints", None).contains(" 200 "));
    }

    #[test]
    fn history_save_errors_are_returned_before_a_reply_is_published() {
        let server = test_server();
        let path = server.context.omar_dir.join("chats.json");
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        let body = json!({"token": server.agent_token, "text": "Cannot persist this"}).to_string();
        let response = request(server.address(), "POST", "/v1/agent/reply", Some(&body));
        assert!(response.contains(" 500 "), "{response}");
        assert!(server
            .context
            .history
            .lock()
            .unwrap()
            .active()
            .messages
            .is_empty());
    }

    #[test]
    fn the_main_chat_is_added_once_listed_first_and_cannot_be_archived_or_deleted() {
        let server = test_server();
        let address = server.address();
        // As after its OMAR agent was deleted: concurrent lists add it back once.
        server
            .workspaces
            .history
            .lock()
            .unwrap()
            .conversations
            .retain(|chat| !chat.main);
        let lists: Vec<_> = (0..8)
            .map(|_| thread::spawn(move || request(address, "GET", "/v1/chats", None)))
            .collect();
        for list in lists {
            assert!(list.join().unwrap().contains(" 200 "));
        }
        let main = {
            let history = server.workspaces.history.lock().unwrap();
            let mains: Vec<_> = history.conversations.iter().filter(|c| c.main).collect();
            assert_eq!(mains.len(), 1);
            mains[0].id.clone()
        };
        let listing = request(address, "GET", "/v1/chats", None);
        let listing: Value =
            serde_json::from_str(listing.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(listing["conversations"][0]["id"], main.as_str());
        assert_eq!(listing["conversations"][0]["main"], true);
        assert_eq!(listing["conversations"][1]["main"], false);
        let archive = request(
            address,
            "POST",
            &format!("/v1/chats/{main}/archive"),
            Some("{}"),
        );
        assert!(
            archive.contains(" 409 ") && archive.contains("main chat"),
            "{archive}"
        );
        let delete = request(
            address,
            "POST",
            &format!("/v1/chats/{main}/delete"),
            Some(r#"{"confirm":true}"#),
        );
        assert!(delete.contains(" 409 "), "{delete}");
        assert!(!server.workspaces.history.lock().unwrap().is_removed(&main));
    }

    #[test]
    fn only_the_main_chats_assistant_reads_other_chats_and_starts_new_ones() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let captured = dir.path().join("captured.txt");
        let mut config = Config::default();
        let prefix = format!("omar-main-chat-test-{}-", Uuid::new_v4());
        config.dashboard.session_prefix = prefix.clone();
        config.agent.default_workdir = dir.path().display().to_string();
        // A recorder stands in for Claude Code's terminal UI: no real model.
        crate::backend::TUI_DIRS_FOR_TEST
            .lock()
            .unwrap()
            .push(dir.path().to_path_buf());
        let recorder = dir.path().join("claude");
        fs::write(
            &recorder,
            r#"#!/usr/bin/env python3
import json, os, pathlib, subprocess, sys, time
output = pathlib.Path(__file__).with_name('captured.txt')
os.environ.update(zip(['TMUX', 'TMUX_PANE'], (pathlib.Path(os.environ['TMUX_TMPDIR']) / 'omar-env').read_text().split()))
spool = output.with_suffix('.queue.' + os.environ['TMUX_PANE'].lstrip('%'))
subprocess.run(['tmux', 'set-environment', '-t', os.environ['TMUX_PANE'],
                'OMAR_DELIVERY', 'spool:' + str(spool)], check=True)
print('Claude Code\n❯ ', flush=True)
while True:
    claimed = spool.with_suffix('.draining')
    try:
        spool.rename(claimed)
    except FileNotFoundError:
        time.sleep(0.025)
        continue
    with output.open('a') as sink:
        for line in claimed.read_text().splitlines():
            sink.write(json.loads(line)['text'] + '\n')
    claimed.unlink()
"#,
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&recorder, fs::Permissions::from_mode(0o700)).unwrap();
        config.agent.default_command = format!("'{}' '{}'", recorder.display(), captured.display());
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let listed = crate::tmux::tmux_command()
                    .args(["list-sessions", "-F", "#{session_name}"])
                    .output();
                for name in listed
                    .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
                    .unwrap_or_default()
                    .lines()
                    .filter(|name| name.starts_with(&self.0))
                {
                    let _ = crate::tmux::tmux_command()
                        .args(["kill-session", "-t", &format!("={name}")])
                        .output();
                }
            }
        }
        let _cleanup = Cleanup(prefix);
        let server = Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
        let address = server.address();
        let workflow = server.context.conversation_id.clone();
        server
            .context
            .publish(
                ChatRole::Operator,
                "Summarise the sales pipeline".into(),
                false,
                None,
            )
            .unwrap();
        server
            .context
            .publish(
                ChatRole::Assistant,
                "Which region first?".into(),
                false,
                None,
            )
            .unwrap();
        let main_id = server
            .workspaces
            .history
            .lock()
            .unwrap()
            .main_chat()
            .unwrap()
            .id
            .clone();
        let main = server.workspaces.get(&main_id).unwrap();
        assert!(main.main && !server.context.main);
        let main_token = main.agent_token.lock().unwrap().clone();
        let call = |token: &str, route: &str, extra: Value| {
            let mut body = json!({"token": token});
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            request(address, "POST", route, Some(&body.to_string()))
        };
        let answer = |response: String| -> Value {
            assert!(response.contains(" 200 "), "{response}");
            serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap()
        };
        // Another chat's assistant reaches none of them.
        for route in [
            AGENT_CHATS_ROUTE,
            AGENT_CHAT_READ_ROUTE,
            AGENT_CHAT_START_ROUTE,
        ] {
            let refused = call(
                &server.agent_token,
                route,
                json!({"id": main_id, "request": "x"}),
            );
            assert!(refused.contains(" 403 "), "{route}: {refused}");
        }
        // A refused start leaves no chat behind.
        let count = server
            .workspaces
            .history
            .lock()
            .unwrap()
            .conversations
            .len();
        let refused = call(
            &main_token,
            AGENT_CHAT_START_ROUTE,
            json!({"request": "x", "name": "n".repeat(121)}),
        );
        assert!(refused.contains(" 400 "), "{refused}");
        assert_eq!(
            server
                .workspaces
                .history
                .lock()
                .unwrap()
                .conversations
                .len(),
            count
        );
        let listed = answer(call(&main_token, AGENT_CHATS_ROUTE, json!({})));
        let chats = listed["chats"].as_array().unwrap();
        assert_eq!(chats.len(), 1, "{listed}");
        assert_eq!(chats[0]["id"], workflow.as_str());
        assert_eq!(chats[0]["name"], "Summarise the sales pipeline");
        assert_eq!(chats[0]["needs_operator"], false);
        assert_eq!(chats[0]["link"], format!("?chat={workflow}"));
        let read = answer(call(
            &main_token,
            AGENT_CHAT_READ_ROUTE,
            json!({"id": workflow}),
        ));
        assert_eq!(read["messages"][1]["text"], "Which region first?");
        assert!(call(&main_token, AGENT_CHAT_READ_ROUTE, json!({"id": main_id})).contains(" 404 "));

        let started = answer(call(
            &main_token,
            AGENT_CHAT_START_ROUTE,
            json!({"request": "Draft a weekly digest of new issues", "name": "Weekly digest"}),
        ));
        let id = started["id"].as_str().unwrap().to_string();
        assert_eq!(started["link"], format!("?chat={id}"));
        let listing = request(address, "GET", "/v1/chats", None);
        assert!(
            listing.contains(&id) && listing.contains("Weekly digest"),
            "{listing}"
        );
        // The request is the new chat's first message, delivered to its own assistant.
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        while !fs::read_to_string(&captured)
            .unwrap_or_default()
            .contains("Draft a weekly digest of new issues")
        {
            assert!(std::time::Instant::now() < deadline, "never delivered");
            thread::sleep(Duration::from_millis(50));
        }
        let history = server.workspaces.history.lock().unwrap();
        let chat = history.conversation(&id);
        assert_eq!(chat.messages[0].role, ChatRole::Operator);
        assert_eq!(chat.messages[0].text, "Draft a weekly digest of new issues");
        assert_ne!(chat.ea_id, Some(main.ea_id));
        // The main chat's selection and transcript are untouched.
        assert!(history.conversation(&main_id).messages.is_empty());
    }

    #[test]
    fn restarting_restores_proposals_and_supplies_context_to_a_fresh_assistant() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let captured = dir.path().join("captured.txt");
        let mut config = Config::default();
        config.dashboard.session_prefix = format!("omar-history-test-{}-", Uuid::new_v4());
        config.agent.default_workdir = dir.path().display().to_string();
        // A recording backend drains its side-channel queue. No TTY input,
        // real Claude installation, or model credentials are involved.
        // The recorder stands in for Claude Code's terminal UI, the fallback.
        crate::backend::TUI_DIRS_FOR_TEST
            .lock()
            .unwrap()
            .push(dir.path().to_path_buf());
        let recorder = dir.path().join("claude");
        fs::write(
            &recorder,
            r#"#!/usr/bin/env python3
import json, os, pathlib, subprocess, sys, time
output = pathlib.Path(__file__).with_name('captured.txt')
os.environ.update(zip(['TMUX', 'TMUX_PANE'], (pathlib.Path(os.environ['TMUX_TMPDIR']) / 'omar-env').read_text().split()))
spool = output.with_suffix('.queue')
subprocess.run(['tmux', 'set-environment', '-t', os.environ['TMUX_PANE'],
                'OMAR_DELIVERY', 'spool:' + str(spool)], check=True)
print('Claude Code\n❯ ', flush=True)
while True:
    claimed = spool.with_suffix('.draining')
    try:
        spool.rename(claimed)
    except FileNotFoundError:
        time.sleep(0.025)
        continue
    with output.open('a') as sink:
        for line in claimed.read_text().splitlines():
            sink.write(json.loads(line)['text'] + '\n')
    claimed.unlink()
"#,
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&recorder, fs::Permissions::from_mode(0o700)).unwrap();
        config.agent.default_command = format!("'{}' '{}'", recorder.display(), captured.display());
        let session = crate::ea::ea_manager_session(0, &config.dashboard.session_prefix);
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = crate::tmux::tmux_command()
                    .args(["kill-session", "-t", &format!("={}", self.0)])
                    .output();
            }
        }
        let _cleanup = Cleanup(session);
        let first = Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
        first
            .context
            .publish_with_selection(
                ChatRole::Operator,
                "Preserve the launch requirements".into(),
                false,
                None,
                vec!["flow.planner".into()],
            )
            .unwrap();
        let proposal = ProposedDesign {
            files: BTreeMap::from([(
                "schemas/decision.json".into(),
                "{\"type\":\"string\"}".into(),
            )]),
            program: include_str!("../web/tests/fixtures/review-flow.omar").into(),
            inputs: BTreeMap::from([("flow.request".into(), json!("release evidence"))]),
            preview: serde_json::from_str(include_str!(
                "../web/tests/fixtures/diagram-snapshot.v1.json"
            ))
            .unwrap(),
            lemmas: String::new(),
            properties: Vec::new(),
        };
        first
            .context
            .publish(
                ChatRole::Assistant,
                "Saved proposal".into(),
                false,
                Some(proposal),
            )
            .unwrap();
        let first_id = first.context.history.lock().unwrap().active_id.clone();
        drop(first);
        let resumed = Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
        let body = request(resumed.address(), "GET", "/v1/chat", None);
        assert!(
            body.contains("Saved proposal")
                && body.contains("release evidence")
                && body.contains("schemas/decision.json"),
            "{body}"
        );
        assert_eq!(resumed.context.history.lock().unwrap().active_id, first_id);
        let response = request(
            resumed.address(),
            "POST",
            "/v1/chat",
            Some(r#"{"text":"Continue with a final review"}"#),
        );
        assert!(response.contains(" 202 "), "{response}");
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let text = loop {
            let text = fs::read_to_string(&captured).unwrap_or_default();
            if text.contains("Continue with a final review")
                || std::time::Instant::now() >= deadline
            {
                break text;
            }
            thread::sleep(Duration::from_millis(50));
        };
        for expected in [
            "Preserve the launch requirements",
            "flow.planner",
            "release evidence",
            "Saved proposal",
            "Continue with a final review",
        ] {
            assert!(
                text.contains(expected),
                "missing {expected} in delivered context: {text}"
            );
        }
        assert!(
            resumed.context.runs.lock().unwrap().is_empty(),
            "restoring a proposal never deploys it"
        );
    }

    /// Stopping is a request the runner reads, not a kill.
    ///
    /// The route's whole job is to leave the same control file `omar stop`
    /// leaves, in the directory the run is actually using — so the assertion
    /// worth making is that the file lands where the runner looks.
    /// A pause is the same kind of request as a stop: a control file where
    /// the runner looks, and a status the record carries until the boundary.
    #[test]
    fn pausing_a_run_leaves_the_request_and_resuming_needs_a_paused_run() {
        let server = test_server();
        let address = server.address();
        let team = "Cadence";
        {
            let mut runs = server.context.runs.lock().expect("runs");
            runs.insert(
                "run-1".to_string(),
                RunRecord {
                    run_id: "run-1".to_string(),
                    team: team.to_string(),
                    status: RunStatus::Running,
                    diagram_address: None,
                    started_at: 0,
                    activity_at: 0,
                    finished_at: None,
                    error: None,
                    present: Vec::new(),
                    outputs: BTreeMap::new(),
                    state: BTreeMap::new(),
                    mutation: None,
                },
            );
        }
        let dir = crate::deploy::dir_for(&server.context.omar_dir, 0, team);
        std::fs::create_dir_all(&dir).expect("deployment dir");

        // Not paused: nothing to resume.
        let response = request(address, "POST", "/v1/runs/run-1/resume", Some("{}"));
        assert!(response.contains(" 409 "), "{response}");
        assert!(
            response.contains("only a paused run can resume"),
            "{response}"
        );

        let response = request(address, "POST", "/v1/runs/run-1/pause", Some("{}"));
        assert!(response.contains(" 202 "), "{response}");
        assert_eq!(
            crate::deploy::pending_request(&dir),
            Some(crate::deploy::ControlOp::Pause)
        );
        assert!(response.contains("\"status\":\"pausing\""), "{response}");
        assert!(RunStatus::Pausing.is_active());

        // A stop outranks the pending pause: the operator wants the run to
        // end, and a capture that is held has no other way out.
        let response = request(address, "POST", "/v1/runs/run-1/stop", Some("{}"));
        assert!(
            response.contains(" 202 ") && response.contains("\"status\":\"stopping\""),
            "{response}"
        );
        assert_eq!(
            crate::deploy::pending_request(&dir),
            Some(crate::deploy::ControlOp::Stop)
        );

        // Paused, but the program the daemon staged is gone: refused before
        // anything is launched, with the path it looked at.
        {
            let mut runs = server.context.runs.lock().expect("runs");
            runs.get_mut("run-1").expect("run").status = RunStatus::Paused;
        }
        let response = request(address, "POST", "/v1/runs/run-1/resume", Some("{}"));
        assert!(response.contains(" 409 "), "{response}");
        assert!(response.contains("no longer staged"), "{response}");
        assert!(request(address, "POST", "/v1/runs/nobody/resume", Some("{}")).contains(" 404 "));
    }

    /// Mission Control lists a run's checkpoints and moves a paused run's
    /// resume point; the store underneath is the one `omar rollback` uses.
    #[test]
    fn checkpoints_are_listed_and_a_paused_run_rolls_back() {
        let server = test_server();
        let address = server.address();
        let team = "Cadence";
        {
            let mut runs = server.context.runs.lock().expect("runs");
            runs.insert(
                "run-1".to_string(),
                RunRecord {
                    run_id: "run-1".to_string(),
                    team: team.to_string(),
                    status: RunStatus::Running,
                    diagram_address: None,
                    started_at: 0,
                    activity_at: 0,
                    finished_at: None,
                    error: None,
                    present: Vec::new(),
                    outputs: BTreeMap::new(),
                    state: BTreeMap::new(),
                    mutation: None,
                },
            );
        }
        let dir = crate::deploy::dir_for(&server.context.omar_dir, 0, team);
        std::fs::create_dir_all(&dir).expect("deployment dir");
        let response = request(address, "GET", "/v1/runs/run-1/checkpoints", None);
        assert!(
            response.contains(" 200 ") && response.contains("\"checkpoints\":[]"),
            "{response}"
        );

        // Two checkpoints with no file versions to verify, published the way
        // the runtime publishes them.
        let store = crate::checkpoint::Store::new(&dir);
        let program = json!({"version": 1, "team": team, "instructions": [
            {"op": "begin_plan", "team": team},
            {"op": "define_port", "kind": "input", "name": "tick", "type": "int"},
            {"op": "commit_plan"}]});
        let mut ids = Vec::new();
        for sequence in 1..=2u64 {
            let state = crate::checkpoint::ExecutionState {
                version: crate::checkpoint::FORMAT,
                completed_tag: Some((sequence, 0)),
                queue: Vec::new(),
                outputs: BTreeMap::new(),
                state_vars: BTreeMap::new(),
                elapsed_ns: sequence,
            };
            let manifest = crate::checkpoint::Manifest {
                version: crate::checkpoint::FORMAT,
                id: Uuid::new_v4().to_string(),
                sequence,
                parent: ids.last().cloned(),
                deployment_id: "d".into(),
                team: team.into(),
                ea_id: 0,
                created_at: sequence,
                completed_tag: state.completed_tag,
                next_tag: None,
                trigger: crate::checkpoint::Trigger::Manual,
                policy: crate::checkpoint::Policy::default(),
                pace: "fast".into(),
                program_sha256: crate::checkpoint::sha256(&serde_json::to_vec(&program).unwrap()),
                program_path: None,
                state_sha256: crate::checkpoint::sha256(
                    &serde_json::to_vec_pretty(&state).unwrap(),
                ),
                elapsed_ns: state.elapsed_ns,
                workspaces: BTreeMap::new(),
                agents: BTreeMap::new(),
                mutation: Vec::new(),
            };
            store
                .publish(&manifest, &state, &program, None)
                .expect("publish");
            ids.push(manifest.id);
        }
        let response = request(address, "GET", "/v1/runs/run-1/checkpoints", None);
        assert!(
            response.contains(&format!("\"resume_point\":\"{}\"", ids[1])),
            "{response}"
        );
        // The preview: what the checkpoint holds, and whether it is the resume point.
        let response = request(
            address,
            "GET",
            &format!("/v1/runs/run-1/checkpoints/{}", ids[0]),
            None,
        );
        assert!(
            response.contains(" 200 ") && response.contains("\"is_resume_point\":false"),
            "{response}"
        );
        assert!(
            response.contains("\"queue_len\":0") && response.contains("\"completed_tag\":[1,0]"),
            "{response}"
        );
        assert!(request(address, "GET", "/v1/runs/run-1/checkpoints/nope", None).contains(" 404 "));

        // The run's own timeline, from the bytecode staged beside its program.
        let response = request(address, "GET", "/v1/runs/run-1/timeline", None);
        assert!(
            response.contains(" 409 ") && response.contains("no longer staged"),
            "{response}"
        );
        let staged = crate::ea::ea_state_dir(0, &server.context.omar_dir)
            .join("serve")
            .join("run-1");
        std::fs::create_dir_all(&staged).unwrap();
        std::fs::write(
            staged.join("program.json"),
            serde_json::to_vec(&program).unwrap(),
        )
        .unwrap();
        {
            let mut runs = server.context.runs.lock().expect("runs");
            runs.get_mut("run-1").expect("run").present = vec!["tick".to_string()];
        }
        let response = request(address, "GET", "/v1/runs/run-1/timeline", None);
        assert!(
            response.contains(" 200 ") && response.contains("\"steps\":[{"),
            "{response}"
        );
        assert!(response.contains("\"truncated\":false"), "{response}");

        // Only a paused run rolls back.
        let body = format!("{{\"checkpoint\":\"{}\"}}", ids[0]);
        let response = request(address, "POST", "/v1/runs/run-1/rollback", Some(&body));
        assert!(
            response.contains(" 409 ") && response.contains("only a paused run"),
            "{response}"
        );
        {
            let mut runs = server.context.runs.lock().expect("runs");
            runs.get_mut("run-1").expect("run").status = RunStatus::Paused;
        }
        let response = request(address, "POST", "/v1/runs/run-1/rollback", Some(&body));
        assert!(response.contains(" 200 "), "{response}");
        assert!(
            response.contains(&format!("\"abandoned\":\"{}\"", ids[1])),
            "{response}"
        );
        assert_eq!(store.resume_point().unwrap().unwrap().id, ids[0]);
        let response = request(
            address,
            "POST",
            "/v1/runs/run-1/rollback",
            Some("{\"checkpoint\":\"nope\"}"),
        );
        assert!(response.contains(" 409 "), "{response}");
    }

    #[test]
    fn stopping_a_run_leaves_the_request_where_the_runner_reads_it() {
        let server = test_server();
        let address = server.address();

        // A run the daemon believes is live, without agents to start.
        let team = "Cadence";
        {
            let mut runs = server.context.runs.lock().expect("runs");
            runs.insert(
                "run-1".to_string(),
                RunRecord {
                    run_id: "run-1".to_string(),
                    team: team.to_string(),
                    status: RunStatus::Running,
                    diagram_address: None,
                    started_at: 0,
                    activity_at: 0,
                    finished_at: None,
                    error: None,
                    present: Vec::new(),
                    outputs: BTreeMap::new(),
                    state: BTreeMap::new(),
                    mutation: None,
                },
            );
        }

        let dir = crate::deploy::dir_for(&server.context.omar_dir, 0, team);
        std::fs::create_dir_all(&dir).expect("deployment dir");
        assert!(!crate::deploy::stop_requested(&dir), "nothing asked yet");

        let response = request(address, "POST", "/v1/runs/run-1/stop", Some("{}"));
        assert!(response.contains(" 202 "), "{response}");
        assert!(
            crate::deploy::stop_requested(&dir),
            "the runner has nothing to read"
        );

        // Recorded, not merely answered. A client that reloads, and a second
        // one that never saw the ask, both learn the run is stopping from here
        // and from nowhere else.
        assert!(response.contains("\"status\":\"stopping\""), "{response}");
        assert_eq!(
            server
                .context
                .runs
                .lock()
                .expect("runs")
                .get("run-1")
                .expect("run")
                .status,
            RunStatus::Stopping
        );

        // And it stays active while it stops: the sessions are still up, so a
        // second run of the team would be answered by the first one's panes.
        assert!(RunStatus::Stopping.is_active());

        // A run that has already ended is not an error: asking is a race with
        // it finishing, and the outcome is the same either way. The status it
        // reached is not walked back to stopping.
        {
            let mut runs = server.context.runs.lock().expect("runs");
            runs.get_mut("run-1").expect("run").status = RunStatus::Completed;
        }
        let response = request(address, "POST", "/v1/runs/run-1/stop", Some("{}"));
        assert!(response.contains(" 200 "), "{response}");
        assert!(response.contains("\"status\":\"completed\""), "{response}");

        let response = request(address, "POST", "/v1/runs/nobody/stop", Some("{}"));
        assert!(response.contains(" 404 "), "{response}");

        // A body the route does not want is still a body it must read. Closing
        // a socket with bytes left unread sends RST rather than FIN, and the
        // client sees the connection reset instead of the answer. Large enough
        // not to hide inside a buffer.
        let ignored = format!("{{\"note\":\"{}\"}}", "x".repeat(16 * 1024));
        let response = request(address, "POST", "/v1/runs/run-1/stop", Some(&ignored));
        assert!(response.contains(" 200 "), "{response}");
    }

    #[test]
    fn encodes_paths_bare_and_everything_else_as_json() {
        let encoded = encode_inputs(
            &sample_state(),
            &BTreeMap::from([
                ("request".to_string(), json!("Review this plan")),
                ("resume".to_string(), json!("/tmp/resume.txt")),
            ]),
        )
        .expect("inputs encode");
        // `parse_inputs` canonicalises a bare path but JSON-decodes everything
        // else, so quoting has to differ by port type.
        assert!(encoded.contains(&"request=\"Review this plan\"".to_string()));
        assert!(encoded.contains(&"resume=/tmp/resume.txt".to_string()));
    }

    #[test]
    fn rejects_inputs_that_are_not_input_ports() {
        let error = encode_inputs(
            &sample_state(),
            &BTreeMap::from([("answer".to_string(), json!("nope"))]),
        )
        .expect_err("output ports are rejected");
        assert!(error.to_string().contains("not an input"));

        let error = encode_inputs(
            &sample_state(),
            &BTreeMap::from([("missing".to_string(), json!("nope"))]),
        )
        .expect_err("unknown ports are rejected");
        assert!(error.to_string().contains("unknown input port"));
    }

    #[test]
    fn active_run_lookup_ignores_finished_and_other_teams() {
        let runs = BTreeMap::from([
            ("a".to_string(), record("Sample", RunStatus::Completed)),
            ("b".to_string(), record("Other", RunStatus::Running)),
        ]);
        assert!(find_active_run(&runs, "Sample").is_none());

        let mut runs = runs;
        runs.insert("c".to_string(), record("Sample", RunStatus::Starting));
        assert_eq!(
            find_active_run(&runs, "Sample").map(|record| record.status),
            Some(RunStatus::Starting)
        );
        // A paused run holds its team too: a fresh run would overwrite the
        // deployment record and checkpoints its resume needs.
        runs.insert("c".to_string(), record("Sample", RunStatus::Paused));
        let held = find_active_run(&runs, "Sample").expect("paused holds the team");
        assert!(team_held_error(held)["error"]
            .as_str()
            .unwrap()
            .contains("paused run"));
    }

    /// A paused run's diagram outlives its server: the record of the pause
    /// keeps it, and the run's snapshot route serves it to a reload.
    #[test]
    fn a_paused_run_keeps_its_last_diagram() {
        let server = test_server();
        let address = server.address();
        {
            let mut runs = server.context.runs.lock().expect("runs");
            runs.insert(
                "run-1".to_string(),
                RunRecord {
                    run_id: "run-1".to_string(),
                    team: "Cadence".to_string(),
                    status: RunStatus::Running,
                    diagram_address: None,
                    started_at: 0,
                    activity_at: 0,
                    finished_at: None,
                    error: None,
                    present: Vec::new(),
                    outputs: BTreeMap::new(),
                    state: BTreeMap::new(),
                    mutation: None,
                },
            );
        }
        assert!(request(address, "GET", "/v1/runs/run-1/snapshot", None).contains(" 404 "));
        assert!(request(address, "GET", "/v1/runs/nobody/snapshot", None).contains(" 404 "));
        let diagram = crate::diagram::DiagramSnapshot::from_vm_state(&sample_state());
        finish_run(
            &server.context,
            "run-1",
            Ok(topology::RunOutcome {
                end: topology::RunEnd::Paused,
                outputs: BTreeMap::new(),
                state: BTreeMap::new(),
                diagram: Some(diagram),
            }),
        );
        let response = request(address, "GET", "/v1/runs/run-1/snapshot", None);
        assert!(
            response.contains(" 200 ") && response.contains("\"team\":\"Sample\""),
            "{response}"
        );
        assert!(request(address, "GET", "/v1/runs/run-1", None).contains("\"status\":\"paused\""));
    }

    /// An edit is compared against the source the run executes now, which
    /// the run's program route serves from where the run keeps it.
    #[test]
    fn a_run_serves_the_source_it_executes() {
        let server = test_server();
        let address = server.address();
        server.context.runs.lock().expect("runs").insert(
            "run-1".to_string(),
            RunRecord {
                run_id: "run-1".to_string(),
                team: "Morph".to_string(),
                activity_at: 0,
                status: RunStatus::Running,
                diagram_address: None,
                started_at: 0,
                finished_at: None,
                error: None,
                present: Vec::new(),
                outputs: BTreeMap::new(),
                state: BTreeMap::new(),
                mutation: None,
            },
        );
        assert!(request(address, "GET", "/v1/runs/run-1/program", None).contains(" 404 "));
        assert!(request(address, "GET", "/v1/runs/nobody/program", None).contains(" 404 "));
        let run_dir = crate::ea::ea_state_dir(server.context.ea_id, &server.context.omar_dir)
            .join("serve")
            .join("run-1");
        fs::create_dir_all(&run_dir).unwrap();
        fs::write(run_dir.join("Morph.omar"), "main Morph {}\n").unwrap();
        let response = request(address, "GET", "/v1/runs/run-1/program", None);
        assert!(
            response.contains(" 200 ")
                && response.contains("\"filename\":\"Morph.omar\"")
                && response.contains("\"program\":\"main Morph {}\\n\""),
            "{response}"
        );
    }

    /// A paused run has no runner to ask, so a stop gives it up in place,
    /// which frees its team; it cannot be resumed afterwards.
    #[test]
    fn stopping_a_paused_run_discards_it() {
        let server = test_server();
        let address = server.address();
        {
            let mut runs = server.context.runs.lock().expect("runs");
            runs.insert(
                "run-1".to_string(),
                RunRecord {
                    run_id: "run-1".to_string(),
                    team: "Cadence".to_string(),
                    status: RunStatus::Paused,
                    diagram_address: None,
                    started_at: 0,
                    activity_at: 0,
                    finished_at: None,
                    error: None,
                    present: Vec::new(),
                    outputs: BTreeMap::new(),
                    state: BTreeMap::new(),
                    mutation: None,
                },
            );
        }
        let response = request(address, "POST", "/v1/runs/run-1/stop", Some("{}"));
        assert!(
            response.contains(" 200 ") && response.contains("\"status\":\"stopped\""),
            "{response}"
        );
        {
            let runs = server.context.runs.lock().expect("runs");
            assert!(
                find_active_run(&runs, "Cadence").is_none(),
                "the team is free again"
            );
        }
        let response = request(address, "POST", "/v1/runs/run-1/resume", Some("{}"));
        assert!(response.contains(" 409 "), "{response}");
    }

    #[test]
    fn refuses_non_loopback_bindings() {
        let error = Serve::start(
            "0.0.0.0:0".parse().expect("valid address"),
            &Config::default(),
            Path::new("/tmp"),
            0,
        )
        .err()
        .expect("non-loopback binding is rejected");
        assert!(error
            .to_string()
            .contains("must bind to a loopback address"));
    }

    #[test]
    fn health_reports_the_protocol_version() {
        let server = test_server();
        let response = request(server.address(), "GET", "/health", None);
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("\"status\":\"ok\""));
        assert!(response.contains(&format!("\"protocol_version\":{SERVE_PROTOCOL_VERSION}")));
    }

    #[test]
    fn the_panel_routes_are_not_swallowed_by_the_run_record_route() {
        // `/v1/runs/{id}` matches any suffix, so the panel arms have to come
        // first or a GET for a panel answers with a record for a run id that
        // has "/panel" glued to it.
        let server = test_server();
        let response = request(server.address(), "GET", "/v1/runs/nope/panel", None);
        assert!(response.starts_with("HTTP/1.1 404 Not Found"), "{response}");
        assert!(response.contains("unknown run"), "{response}");

        let response = request(
            server.address(),
            "POST",
            "/v1/runs/nope/panel",
            Some(r#"{"task_id":1,"agent":"panel","values":{}}"#),
        );
        assert!(response.starts_with("HTTP/1.1 404 Not Found"), "{response}");
        assert!(response.contains("unknown run"), "{response}");
    }

    #[test]
    fn a_malformed_panel_answer_is_rejected_before_the_run_is_looked_up() {
        let server = test_server();
        let response = request(
            server.address(),
            "POST",
            "/v1/runs/nope/panel",
            Some("not json"),
        );
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request"),
            "{response}"
        );
        assert!(response.contains("invalid request"), "{response}");
    }

    /// Resume finds the source under the name the run was started with, and
    /// still finds a run staged before runs kept their names.
    #[test]
    fn a_staged_program_is_found_under_its_own_name() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(staged_program(dir.path()), None);
        fs::create_dir(dir.path().join("schemas")).unwrap();
        fs::write(dir.path().join("schemas/decision.json"), "{}").unwrap();
        fs::write(dir.path().join("HR.omar"), "").unwrap();
        assert_eq!(staged_program(dir.path()), Some(dir.path().join("HR.omar")));
        let legacy = tempfile::tempdir().unwrap();
        fs::write(legacy.path().join("program.omar"), "").unwrap();
        assert_eq!(
            staged_program(legacy.path()),
            Some(legacy.path().join("program.omar"))
        );
    }

    #[test]
    fn run_listing_starts_empty_and_unknown_runs_are_404() {
        let server = test_server();
        assert!(request(server.address(), "GET", "/v1/runs", None).contains("\"runs\":[]"));

        let response = request(server.address(), "GET", "/v1/runs/nope", None);
        assert!(response.starts_with("HTTP/1.1 404 Not Found"));
        assert!(response.contains("unknown run"));
    }

    #[test]
    fn malformed_admission_bodies_are_rejected() {
        let server = test_server();
        let response = request(server.address(), "POST", "/v1/runs", Some("not json"));
        assert!(response.starts_with("HTTP/1.1 400 Bad Request"));
        assert!(response.contains("invalid request"));
    }

    #[test]
    fn preflight_is_allowed_so_a_browser_can_admit_programs() {
        let server = test_server();
        let response = request(server.address(), "OPTIONS", "/v1/runs", None);
        assert!(response.starts_with("HTTP/1.1 204 No Content"));
        assert!(response.contains("Access-Control-Allow-Headers: content-type"));
    }

    #[test]
    fn agent_endpoints_reject_a_wrong_token() {
        let server = test_server();
        for path in ["/v1/agent/reply", "/v1/agent/proposals"] {
            let response = request(
                server.address(),
                "POST",
                path,
                Some(
                    r#"{"token":"not-the-token","text":"hi","program":"team T() {}","summary":"s"}"#,
                ),
            );
            assert!(
                response.starts_with("HTTP/1.1 403 Forbidden"),
                "{path} accepted a bad token: {response}"
            );
        }
        // Nothing reached the conversation.
        assert!(request(server.address(), "GET", "/v1/chat", None).contains("\"messages\":[]"));
    }

    #[test]
    fn an_unbuildable_proposal_never_reaches_the_operator() {
        // The OMAR agent gets the compiler diagnostic back as its tool result, so it
        // can correct the program rather than the operator seeing a broken one.
        let server = test_server();
        let body = json!({
            "token": server.agent_token,
            "program": "team Broken( {{{",
            "summary": "nonsense",
        })
        .to_string();
        let response = request(server.address(), "POST", "/v1/agent/proposals", Some(&body));
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request"),
            "{response}"
        );
        assert!(request(server.address(), "GET", "/v1/chat", None).contains("\"messages\":[]"));
    }

    #[test]
    fn the_manager_session_is_not_under_the_agent_prefix() {
        // `TmuxClient` resolves most lookups through a prefix-filtered session
        // list, but the OMAR agent is named `<base>ea-<id>` while agents are
        // `<base><id>-<name>`. Anything reaching for the manager session must
        // use an exact tmux query, or it silently reports "not found".
        let prefix = crate::ea::ea_prefix(0, "omar-agent-");
        let manager = crate::ea::ea_manager_session(0, "omar-agent-");
        assert!(
            !manager.starts_with(&prefix),
            "{manager} unexpectedly sits under {prefix}; prefix-scoped lookups \
             would now work and this guard is obsolete"
        );
    }

    #[test]
    fn the_agent_endpoint_names_the_backend_and_the_alternatives() {
        let server = test_server();

        let response = request(server.address(), "GET", "/v1/agent", None);

        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        // Whatever this machine defaults to, the choices are the ones an
        // operator can actually pick.
        assert!(response.contains("\"available\""), "{response}");
        for backend in crate::backend::assistant_names() {
            assert!(
                response.contains(backend),
                "{backend} missing from {response}"
            );
        }
        // The stub answers invocations without a model; there is nobody to talk
        // to, so it is not on offer.
        assert!(!response.contains("\"stub\""), "{response}");
    }

    #[test]
    fn an_unknown_backend_is_refused_before_anything_is_killed() {
        // Switching restarts the assistant, so a bad name must be caught while
        // the running one is still untouched.
        let server = test_server();

        let refused = request(
            server.address(),
            "POST",
            "/v1/agent/backend",
            Some(&json!({"backend": "notabackend"}).to_string()),
        );

        assert!(refused.starts_with("HTTP/1.1 400"), "{refused}");
        assert!(refused.contains("Unknown backend"), "{refused}");

        // The stub compiles as a backend but is not one an operator talks to.
        let stub = request(
            server.address(),
            "POST",
            "/v1/agent/backend",
            Some(&json!({"backend": "stub"}).to_string()),
        );
        assert!(stub.starts_with("HTTP/1.1 400"), "{stub}");
        assert!(stub.contains("not an assistant backend"), "{stub}");
    }

    /// Codex as connected, asked just now. Every test seeds the same value,
    /// so tests running at once cannot disagree about it.
    fn seed_backend_status() {
        use crate::backend::connection::Connection;
        *BACKEND_STATUS.lock().unwrap() = Some(BackendStatus {
            asked: Instant::now(),
            listing: json!({"backends": [{"name": "codex", "status": "connected", "via": "seeded"}]}),
            connections: BTreeMap::from([("codex", Connection::connected("seeded"))]),
        });
    }

    #[test]
    fn the_backend_menu_reads_status_from_the_cache_without_asking_each_cli() {
        seed_backend_status();
        let server = test_server();

        let started = Instant::now();
        let response = request(server.address(), "GET", "/v1/agent/backends", None);

        // Asking every CLI takes seconds and would not say "seeded".
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("\"via\":\"seeded\""), "{response}");
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
    }

    #[test]
    fn a_provided_key_is_reported_by_name_and_its_value_is_never_served() {
        use crate::backend::connection::{self, Connection};
        let _env = crate::test_env_lock();
        let value = "sk-ant-provided-never-served-0123456789";
        std::env::set_var("ANTHROPIC_API_KEY", value);
        std::env::set_var(crate::provided::VAR, "ANTHROPIC_API_KEY");
        // As the listing describes Claude signed in with that key.
        let claude = crate::backend::by_name("claude").unwrap();
        let described = connection::describe(
            claude,
            &Connection::connected("API key (ANTHROPIC_API_KEY)"),
        );
        let codex = connection::describe(
            crate::backend::by_name("codex").unwrap(),
            &Connection::SignedOut,
        );
        let provided = crate::provided::describe();
        let state = tempfile::tempdir().unwrap();
        let previous_state = std::env::var_os("OMAR_HOME");
        std::env::set_var("OMAR_HOME", state.path());
        let server = test_server();
        // Signed out, on the admin's key alone: the assistant may move there.
        let switchable = unusable(claude, &Connection::SignedOut);
        // The user picks their own sign-in for Claude, then a backend that
        // is no assistant.
        let chose = request(
            server.address(),
            "POST",
            "/v1/backends/claude/credential",
            Some(r#"{"choice": "subscription"}"#),
        );
        let refused = request(
            server.address(),
            "POST",
            "/v1/backends/stub/credential",
            Some(r#"{"choice": "provided"}"#),
        );
        let mut responses: Vec<String> = [
            "/",
            "/health",
            "/v1/agent",
            "/v1/agent/backends",
            "/v1/agents",
            "/v1/chats",
            "/v1/secrets",
            "/v1/workflows",
        ]
        .iter()
        .map(|path| request(server.address(), "GET", path, None))
        .collect();
        let kept = crate::credential::choice(claude);
        // Their own sign-in, which it lacks: no longer.
        let unswitchable = unusable(claude, &Connection::SignedOut);
        // The listing says so too, read at once rather than cached.
        let listing = with_credentials(
            json!({
                "backends": [{"name": "claude", "status": "signed_out"}]
            }),
            Some(server.vault()),
        )
        .to_string();
        responses.push(chose.clone());
        std::env::remove_var(crate::provided::VAR);
        std::env::remove_var("ANTHROPIC_API_KEY");
        match previous_state {
            Some(value) => std::env::set_var("OMAR_HOME", value),
            None => std::env::remove_var("OMAR_HOME"),
        }
        assert!(chose.starts_with("HTTP/1.1 200"), "{chose}");
        assert!(chose.contains(r#""choice":"subscription""#), "{chose}");
        assert!(chose.contains(r#""active":"subscription""#), "{chose}");
        assert!(refused.starts_with("HTTP/1.1 404"), "{refused}");
        assert_eq!(kept, crate::credential::Choice::Subscription);
        assert_eq!(switchable, None);
        assert!(unswitchable.is_some());
        assert!(
            listing.contains(r#""choice":"subscription""#)
                && listing.contains(r#""provided":true"#),
            "{listing}"
        );
        assert_eq!(described["provided"], json!(["ANTHROPIC_API_KEY"]));
        assert!(codex.get("provided").is_none(), "{codex}");
        assert_eq!(
            provided,
            json!([{"var": "ANTHROPIC_API_KEY", "provider": "Anthropic"}])
        );
        for text in [described.to_string(), provided.to_string()]
            .iter()
            .chain(&responses)
        {
            assert!(!text.contains(value), "{text}");
        }
    }

    #[test]
    fn a_backend_switch_answers_and_leaves_the_chat_free() {
        // It took `chat_operation` twice, which is not reentrant: Restart
        // hung for good, and every chat send after it.
        seed_backend_status();
        let server = test_server();
        let context = server.context.clone();
        // Stops the relaunch before it reaches tmux and the real assistant.
        context.shutdown.store(true, Ordering::SeqCst);

        let (answered, answer) = mpsc::channel();
        let switching = context.clone();
        thread::spawn(move || {
            let body = json!({"backend": "codex"}).to_string();
            let _ = answered.send(switch_backend(&switching, body.as_bytes()));
        });
        let (status, body) = answer
            .recv_timeout(Duration::from_secs(10))
            .expect("a switch answers rather than hanging");

        // Past the status check and the chat lock, into the relaunch.
        assert_eq!(status, 502, "{body}");
        assert!(body.to_string().contains("shutting down"), "{body}");
        assert!(context.chat_operation.try_lock().is_ok());
    }

    #[test]
    fn only_an_assistant_backend_has_a_sign_in_to_start() {
        let server = test_server();
        for name in ["notabackend", "stub", "jev"] {
            let refused = request(
                server.address(),
                "POST",
                &format!("/v1/backends/{name}/connect"),
                Some("{}"),
            );
            assert!(refused.starts_with("HTTP/1.1 404"), "{name}: {refused}");
            assert!(refused.contains("not an assistant backend"), "{refused}");
            let unchecked = request(
                server.address(),
                "POST",
                &format!("/v1/backends/{name}/check"),
                Some("{}"),
            );
            assert!(unchecked.starts_with("HTTP/1.1 404"), "{name}: {unchecked}");
            let kept = request(
                server.address(),
                "POST",
                &format!("/v1/backends/{name}/disconnect"),
                Some("{}"),
            );
            assert!(kept.starts_with("HTTP/1.1 404"), "{name}: {kept}");
        }
        assert!(connectable("codex").is_some());
        assert!(connectable("pi").is_some());
    }

    #[test]
    fn a_backend_that_cannot_start_is_refused_with_how_to_connect_it() {
        use crate::backend::connection::Connection;
        let cursor = crate::backend::by_name("cursor").unwrap();
        assert_eq!(
            unusable(cursor, &Connection::SignedOut).as_deref(),
            Some("cursor is not signed in; run `omar connect cursor`")
        );
        assert_eq!(
            unusable(cursor, &Connection::NotInstalled).as_deref(),
            Some("cursor is not installed; run `omar connect cursor`")
        );
        assert_eq!(unusable(cursor, &Connection::connected("me")), None);
        assert_eq!(unusable(cursor, &Connection::unknown("timed out")), None);
    }

    #[test]
    fn operator_messages_are_labelled_with_how_to_answer() {
        // Without this the OMAR agent answers in its pane, where nobody is looking.
        let envelope = mission_control_envelope("review the release plan", &[], None, false);
        assert!(envelope.starts_with("OMAR MISSION CONTROL"));
        assert!(envelope.contains("omar_reply"));
        assert!(envelope.contains("omar_propose_design"));
        assert!(envelope.ends_with("review the release plan"));
        // A bare tool name reads as a shell command: codex went looking for an
        // `omar_reply` binary on PATH and then answered into its own pane.
        assert!(envelope.contains("MCP TOOL"));
        assert!(envelope.contains("mcp__omar__omar_reply"));
        assert!(envelope.contains("NOT a shell command"));
        assert!(envelope.contains("answer must also go through `omar_reply`"));

        // Where a reply reaches the chat, the tool is for the rest.
        let envelope = mission_control_envelope("review the release plan", &[], None, true);
        assert!(!envelope.contains("must also go through"), "{envelope}");
        assert!(envelope.ends_with(&format!("plan\n\n{}", crate::mcp::ANSWER_ASK)));
    }

    #[test]
    fn a_selection_tells_the_ea_what_this_refers_to() {
        // The operator writes "make this one retry" with two nodes highlighted.
        // Without the selection the OMAR agent cannot resolve "this one" at all.
        let envelope = mission_control_envelope(
            "give this one a retry",
            &["n1.agent".to_string(), "n1.out".to_string()],
            None,
            false,
        );

        assert!(envelope.contains("n1.agent, n1.out"), "{envelope}");
        // The operator's words stay last, so the pane ends with what they said.
        assert!(envelope.ends_with("give this one a retry"), "{envelope}");
        let selected = envelope.find("n1.agent").expect("selection is present");
        let message = envelope
            .find("give this one a retry")
            .expect("message is present");
        assert!(selected < message, "the selection introduces the message");
    }

    #[test]
    fn a_live_run_tells_the_ea_how_to_change_it() {
        // "Add a keeper" mid-run means this run's program, changed in place.
        let live = LiveRun {
            team: "Morph".into(),
            status: "running".into(),
            program: PathBuf::from("/state/serve/run-1/Morph.omar"),
        };
        let envelope = mission_control_envelope("add a keeper", &[], Some(&live), false);
        assert!(envelope.contains("`Morph` is running"), "{envelope}");
        assert!(
            envelope.contains("/state/serve/run-1/Morph.omar"),
            "{envelope}"
        );
        assert!(envelope.contains("keeping `main Morph`"), "{envelope}");
        assert!(envelope.ends_with("add a keeper"), "{envelope}");
        assert!(!mission_control_envelope("add a keeper", &[], None, false).contains("Morph"));
    }

    #[test]
    fn an_empty_selection_adds_nothing_to_the_envelope() {
        // Most messages have no selection; they should read exactly as before.
        assert_eq!(
            mission_control_envelope("plain question", &[], None, false),
            mission_control_envelope("plain question", &[], None, false),
        );
        assert!(!mission_control_envelope("plain question", &[], None, false).contains("selected"));
    }

    #[test]
    fn an_oversized_selection_is_refused() {
        // It is echoed into the OMAR agent's pane, so it is bounded input.
        let server = test_server();
        let selection: Vec<String> = (0..MAX_SELECTION + 1).map(|i| format!("p{i}")).collect();
        let body = json!({"text": "hi", "selection": selection}).to_string();

        let response = request(server.address(), "POST", "/v1/chat", Some(&body));

        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        assert!(response.contains("more than"), "{response}");
    }

    #[test]
    fn starting_writes_the_context_before_anyone_can_be_told_the_address() {
        // `run` prints the address the moment `start` returns, and a harness
        // takes that as readiness. When the context was written afterwards, by
        // `attach_ea`, reading it right then found nothing.
        let omar_dir = std::env::temp_dir().join(format!("omar-serve-ready-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&omar_dir).expect("temp omar dir");

        let server = Serve::start(
            "127.0.0.1:0".parse().expect("valid address"),
            &Config::default(),
            &omar_dir,
            0,
        )
        .expect("server starts");

        // No `attach_ea`: an assistant never has to launch for this to hold.
        let raw = std::fs::read_to_string(crate::manager::ea_mcp_context_path(&omar_dir, 0))
            .expect("context exists as soon as the server does");
        let context: Value = serde_json::from_str(&raw).expect("context is JSON");
        assert_eq!(
            context["serve"]["token"].as_str(),
            Some(server.agent_token.as_str())
        );
        assert_eq!(
            context["serve"]["endpoint"].as_str(),
            Some(server.address().to_string().as_str())
        );
    }

    #[test]
    fn a_context_without_this_server_is_caught_at_startup() {
        let server = test_server();
        let omar_dir = std::env::temp_dir().join(format!("omar-ctx-{}", Uuid::new_v4()));
        let path = crate::manager::ea_mcp_context_path(&omar_dir, 0);
        std::fs::create_dir_all(path.parent().expect("context dir")).expect("dir");

        // What a runtime older than the OMAR agent tools writes: no `serve` at all.
        std::fs::write(&path, r#"{"ea_id":0,"topology":null}"#).expect("write");
        let error = server
            .verify_ea_context(&omar_dir, 0)
            .expect_err("a context without serve is rejected");
        assert!(error.to_string().contains("no serve context"), "{error}");

        // A live context from some other server must not pass either.
        std::fs::write(
            &path,
            r#"{"serve":{"endpoint":"127.0.0.1:1","token":"other"}}"#,
        )
        .expect("write");
        let error = server
            .verify_ea_context(&omar_dir, 0)
            .expect_err("a foreign token is rejected");
        assert!(error.to_string().contains("different server"), "{error}");

        // Our own token passes.
        std::fs::write(
            &path,
            json!({"serve": {"endpoint": "127.0.0.1:1", "token": server.agent_token}}).to_string(),
        )
        .expect("write");
        assert!(server.verify_ea_context(&omar_dir, 0).is_ok());
        let _ = std::fs::remove_dir_all(&omar_dir);
    }

    #[test]
    fn progress_replies_are_marked_so_the_wait_survives_them() {
        // A running commentary must not read as "the assistant is done", or the
        // operator is left thinking it stopped.
        let server = test_server();
        for (progress, expected) in [(true, "\"progress\":true"), (false, "\"progress\":false")] {
            let body = json!({
                "token": server.agent_token,
                "text": "looking at the ports",
                "progress": progress,
            })
            .to_string();
            let response = request(server.address(), "POST", "/v1/agent/reply", Some(&body));
            assert!(response.starts_with("HTTP/1.1 202 Accepted"), "{response}");
            assert!(
                request(server.address(), "GET", "/v1/chat", None).contains(expected),
                "expected {expected}"
            );
        }

        // Omitting it is the safe default: a plain reply ends the turn.
        let body = json!({"token": server.agent_token, "text": "done"}).to_string();
        let posted = request(server.address(), "POST", "/v1/agent/reply", Some(&body));
        assert!(posted.starts_with("HTTP/1.1 202 Accepted"), "{posted}");
        let chat = request(server.address(), "GET", "/v1/chat", None);
        assert!(chat.contains("\"text\":\"done\""), "{chat}");
        assert!(chat.contains("\"progress\":false"), "{chat}");
    }

    #[test]
    fn a_question_marks_the_chat_as_needing_input_until_the_operator_replies() {
        let server = test_server();
        let awaiting = |server: &Serve| {
            request(server.address(), "GET", "/v1/chats", None).contains("\"awaiting_input\":true")
        };
        assert!(!awaiting(&server));
        let body = json!({
            "token": server.agent_token,
            "text": "Which reviewer model?",
            "question": true,
        })
        .to_string();
        let posted = request(server.address(), "POST", "/v1/agent/reply", Some(&body));
        assert!(posted.starts_with("HTTP/1.1 202 Accepted"), "{posted}");
        assert!(request(server.address(), "GET", "/v1/chat", None).contains("\"question\":true"));
        assert!(awaiting(&server));
        assert!(!server.context.chat.lock().unwrap().busy);

        // The operator's message clears it, even before the assistant answers.
        request(
            server.address(),
            "POST",
            "/v1/chat",
            Some(r#"{"text":"the default one"}"#),
        );
        assert!(!awaiting(&server));

        // A progress note is never a question: it does not end the turn.
        let body = json!({
            "token": server.agent_token,
            "text": "looking",
            "progress": true,
            "question": true,
        })
        .to_string();
        request(server.address(), "POST", "/v1/agent/reply", Some(&body));
        assert!(!awaiting(&server));
    }

    #[test]
    fn chat_rejects_an_empty_message() {
        let server = test_server();
        let response = request(
            server.address(),
            "POST",
            "/v1/chat",
            Some(r#"{"text":"  "}"#),
        );
        assert!(
            response.starts_with("HTTP/1.1 400 Bad Request"),
            "{response}"
        );
    }

    #[test]
    fn a_turn_ends_with_a_sign_in_notice_once_the_assistant_is_signed_out() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.dashboard.session_prefix = format!("signedout-{}-", Uuid::new_v4());
        let server = Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
        let context = server.context.clone();
        // A shell stands in for Claude Code; the command names the backend.
        *context.command.lock().unwrap() = "claude".into();
        let client = TmuxClient::new(crate::ea::ea_prefix(context.ea_id, &context.session_prefix));
        let session = crate::ea::ea_manager_session(context.ea_id, &context.session_prefix);
        client.new_session(&session, "sh", None).unwrap();
        // Typed split, so only the output carries the line, not the command.
        let print_error = || {
            client
                .send_keys_literal(
                    &session,
                    "printf '⏺ Login reached its time limit · Please run /%s\\n' login",
                )
                .unwrap();
            client.send_keys(&session, "Enter").unwrap();
        };
        let shows = |count: usize| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                let screen = client.capture_pane_plain(&session, 100).unwrap_or_default();
                if screen.matches("⏺ Login reached").count() >= count {
                    return;
                }
                thread::sleep(Duration::from_millis(50));
            }
            panic!("the pane never showed the signed-out line {count} times");
        };
        // An error from before this turn is already on screen.
        print_error();
        shows(1);
        let (subscriber, received) = mpsc::sync_channel(8);
        context.chat.lock().unwrap().subscribers.push(subscriber);
        context.chat.lock().unwrap().busy = true;
        TurnWatch::start(&context)
            .expect("Claude has a signed-out line")
            .spawn(context.clone());
        thread::sleep(TURN_POLL * 2);
        assert!(
            context.chat.lock().unwrap().busy,
            "an old error does not end the turn"
        );

        print_error();
        let notice = received
            .recv_timeout(TURN_POLL * 5)
            .expect("the turn ends with a notice");
        let _ = client.kill_session(&session);
        assert!(notice.runtime && notice.ends_turn, "{notice:?}");
        assert!(
            notice.text.contains("signed out of claude"),
            "{}",
            notice.text
        );
        assert!(
            notice.text.contains("omar connect claude --replace"),
            "{}",
            notice.text
        );
        assert!(!context.chat.lock().unwrap().busy);
    }

    #[test]
    fn a_failed_launch_leads_with_what_the_cli_said() {
        let failure = |session: &str, held: Option<(&str, &str)>| {
            launch_failure(&anyhow::Error::from(crate::tmux::Exited {
                session: session.into(),
                held: held.map(|(status, output)| (status.into(), output.into())),
            }))
        };
        let ready = "OMAR claude protocol session ready. Type an operator message, or send one through OMAR.";
        let ended = "OMAR claude protocol session ended: backend protocol exited\nError: backend protocol exited";
        assert_eq!(
            failure(
                "s",
                Some(("1", &format!("Error: signed out\n{ready}\n{ended}")))
            ),
            "Error: signed out (status 1)"
        );
        assert_eq!(
            failure(
                "s",
                Some((
                    "1",
                    &format!("{ready}\nold\n[OMAR turn complete: 1]\n{ended}")
                ))
            ),
            "backend protocol exited"
        );
        let failed = "OMAR opencode protocol session ended: OpenCode turn failed: no credit";
        assert_eq!(
            failure(
                "s",
                Some(("1", &format!("{ready}\nHere is\n{failed}\nError: x")))
            ),
            "OpenCode turn failed: no credit"
        );
        assert_eq!(failure("s", None), "its terminal closed");
    }

    #[test]
    fn stop_interrupts_the_assistant_and_ends_the_turn_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.dashboard.session_prefix = format!("interrupt-{}-", Uuid::new_v4());
        let server = Serve::start("127.0.0.1:0".parse().unwrap(), &config, dir.path(), 0).unwrap();
        let context = server.context.clone();
        // A pane stands in for Claude Code mid-turn: its footer offers Esc,
        // and `cat -v` shows the key that arrives as `^[`.
        *context.command.lock().unwrap() = "claude".into();
        let client = TmuxClient::new(crate::ea::ea_prefix(context.ea_id, &context.session_prefix));
        let session = crate::ea::ea_manager_session(context.ea_id, &context.session_prefix);
        client
            .new_session(
                &session,
                "printf 'working\\n  esc to interrupt\\n'; exec cat -v",
                None,
            )
            .unwrap();
        let shows = |text: &str| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while Instant::now() < deadline {
                if client
                    .capture_viewport(&session)
                    .unwrap_or_default()
                    .contains(text)
                {
                    return true;
                }
                thread::sleep(Duration::from_millis(50));
            }
            false
        };
        assert!(shows("esc to interrupt"));
        let stop = || request(server.address(), "POST", "/v1/chat/stop", Some("{}"));
        let interrupted = || {
            context
                .history
                .lock()
                .unwrap()
                .active()
                .messages
                .iter()
                .filter(|message| message.interrupted && message.ends_turn)
                .map(|message| message.text.clone())
                .collect::<Vec<_>>()
        };

        context.chat.lock().unwrap().busy = true;
        let stopped = stop();
        let escaped = shows("^[");
        let _ = client.kill_session(&session);
        assert!(stopped.starts_with("HTTP/1.1 200 OK"), "{stopped}");
        assert!(escaped, "Esc reached the assistant's pane");
        assert!(!context.chat.lock().unwrap().busy);
        assert_eq!(interrupted(), vec!["Interrupted".to_string()]);
        // Nothing waits: nothing more is sent or said.
        assert!(stop().starts_with("HTTP/1.1 200 OK"));
        assert_eq!(interrupted().len(), 1);
    }

    #[test]
    fn a_message_sent_mid_turn_is_delivered_not_refused() {
        let server = test_server();
        server.context.chat.lock().unwrap().busy = true;
        let response = request(
            server.address(),
            "POST",
            "/v1/chat",
            Some(r#"{"text":"and also this"}"#),
        );
        // No assistant runs in the test server, so delivery itself fails; the
        // point is that a busy chat no longer turns the message away.
        assert!(!response.contains(" 409 "), "{response}");
        assert!(
            response.contains("started without an assistant"),
            "{response}"
        );
        let history = server.context.history.lock().unwrap();
        assert!(history
            .active()
            .messages
            .iter()
            .any(|message| message.text == "and also this"));
        // The turn the message queued behind is still running.
        assert!(server.context.chat.lock().unwrap().busy);
    }

    fn upload(address: SocketAddr, headers: &str, body: &[u8]) -> String {
        let mut stream = TcpStream::connect(address).expect("connect");
        write!(
            stream,
            "POST /v1/chat/attachments HTTP/1.1\r\nHost: {address}\r\n{headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .expect("request");
        stream.write_all(body).expect("body");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("response");
        response
    }

    #[test]
    fn an_attached_image_is_saved_where_the_assistant_can_read_it() {
        let server = test_server();
        let png = b"\x89PNG\r\n\x1a\nnot really pixels";
        let response = upload(server.address(), "Content-Type: image/png\r\n", png);
        assert!(response.contains(" 201 "), "{response}");
        let body: Value = serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let path = PathBuf::from(body["path"].as_str().unwrap());
        assert!(path.is_absolute(), "{path:?}");
        assert_eq!(path.extension().unwrap(), "png");
        assert!(path.starts_with(
            std::path::absolute(
                crate::ea::ea_state_dir(server.context.ea_id, &server.context.omar_dir)
                    .join("attachments")
            )
            .unwrap()
        ));
        assert_eq!(fs::read(&path).unwrap(), png);
    }

    fn get_bytes(address: SocketAddr, path: &str) -> Vec<u8> {
        let mut stream = TcpStream::connect(address).expect("connect");
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .expect("request");
        let mut response = Vec::new();
        stream.read_to_end(&mut response).expect("response");
        response
    }

    /// A reload revalidates the bundle instead of downloading it again.
    #[cfg(feature = "ui")]
    #[test]
    fn mission_control_revalidates_with_a_304() {
        let server = test_server();
        let first = get_bytes(server.address(), "/app.js");
        let (head, body) = split_response(&first);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.contains("Cache-Control: no-cache"), "{head}");
        assert!(!body.is_empty());
        let etag = head
            .lines()
            .find_map(|line| line.strip_prefix("ETag: "))
            .expect("an ETag")
            .to_owned();
        let again = |tag: &str| {
            let mut stream = TcpStream::connect(server.address()).unwrap();
            write!(
                stream,
                "GET /app.js HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {tag}\r\n\r\n"
            )
            .unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).unwrap();
            response
        };
        let current = again(&etag);
        let (head, body) = split_response(&current);
        assert!(head.starts_with("HTTP/1.1 304"), "{head}");
        assert!(head.contains(&format!("ETag: {etag}")), "{head}");
        assert!(body.is_empty());
        // Another build's copy is replaced.
        let stale = again("\"0000\"");
        assert!(split_response(&stale).0.starts_with("HTTP/1.1 200"));
    }

    #[test]
    fn an_attached_image_is_served_back_for_the_transcript() {
        let server = test_server();
        let png = b"\x89PNG\r\n\x1a\nnot really pixels";
        let response = upload(server.address(), "", png);
        let body: Value = serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let path = PathBuf::from(body["path"].as_str().unwrap());
        let name = path.file_name().unwrap().to_str().unwrap();
        let served = get_bytes(server.address(), &format!("/v1/chat/attachments/{name}"));
        let split = served.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&served[..split]);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.contains("Content-Type: image/png"), "{head}");
        assert!(head.contains("X-Content-Type-Options: nosniff"), "{head}");
        assert_eq!(&served[split + 4..], png);
        // Scoped to its chat, as Mission Control asks for it.
        let scoped = get_bytes(
            server.address(),
            &format!(
                "/chats/{}/v1/chat/attachments/{name}",
                server.context.conversation_id
            ),
        );
        assert!(scoped.ends_with(png));
    }

    #[test]
    fn only_saved_attachments_are_served() {
        let server = test_server();
        let state = crate::ea::ea_state_dir(server.context.ea_id, &server.context.omar_dir);
        fs::create_dir_all(state.join("attachments")).unwrap();
        fs::write(state.join("secret.png"), b"\x89PNG\r\n\x1a\nsecret").unwrap();
        let id = Uuid::new_v4();
        // A saved-looking name in another format, or no file at all.
        fs::write(
            state.join("attachments").join(format!("{id}.bad.ext")),
            b"text",
        )
        .unwrap();
        for name in [
            "../secret.png".to_string(),
            "..%2Fsecret.png".to_string(),
            "%2e%2e/secret.png".to_string(),
            "/etc/passwd".to_string(),
            format!("{id}.bad.ext"),
            format!("{id}.png"),
            format!("{}.png", id.simple()),
            format!("{{{id}}}.png"),
            format!("{id}.png/../../secret.png"),
            String::new(),
        ] {
            let response = get_bytes(server.address(), &format!("/v1/chat/attachments/{name}"));
            let response = String::from_utf8_lossy(&response);
            assert!(response.starts_with("HTTP/1.1 404"), "{name}: {response}");
            assert!(!response.contains("secret"), "{name}: {response}");
        }
    }

    #[test]
    fn attachments_round_trip_as_downloads() {
        let server = test_server();
        for (extension, expected) in [
            ("pdf", "pdf"),
            ("../bad", "bin"),
            ("png", "bin"),
            ("", "bin"),
        ] {
            let bytes = b"%PDF-1.4\n\x00\xff";
            let response = upload(
                server.address(),
                &format!("X-Attachment-Extension: {extension}\r\n"),
                bytes,
            );
            assert!(response.contains(" 201 "), "{response}");
            let body: Value =
                serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
            let path = PathBuf::from(body["path"].as_str().unwrap());
            assert_eq!(path.extension().unwrap(), expected);
            assert_eq!(fs::read(&path).unwrap(), bytes);
            let name = path.file_name().unwrap().to_str().unwrap();
            let served = get_bytes(server.address(), &format!("/v1/chat/attachments/{name}"));
            let (head, data) = split_response(&served);
            assert!(head.contains("Content-Type: application/octet-stream"));
            assert!(head.contains("Content-Disposition: attachment"));
            assert_eq!(data, bytes);
        }
    }

    #[test]
    fn attachments_must_be_small_and_same_site() {
        let server = test_server();
        let png = b"\x89PNG\r\n\x1a\n";
        let cross_site = upload(server.address(), "Origin: https://evil.example\r\n", png);
        assert!(cross_site.contains(" 403 "), "{cross_site}");
        let mut stream = TcpStream::connect(server.address()).expect("connect");
        write!(
            stream,
            "POST /v1/chat/attachments HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            server.address(),
            MAX_ATTACHMENT_BYTES + 1
        )
        .expect("request");
        let mut too_large = String::new();
        stream.read_to_string(&mut too_large).expect("response");
        assert!(too_large.contains(" 413 "), "{too_large}");
        assert!(
            !crate::ea::ea_state_dir(server.context.ea_id, &server.context.omar_dir)
                .join("attachments")
                .exists()
        );
    }

    /// Header and body of a byte response.
    fn split_response(response: &[u8]) -> (String, &[u8]) {
        let split = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        (
            String::from_utf8_lossy(&response[..split]).into_owned(),
            &response[split + 4..],
        )
    }

    fn reply_with_files(server: &Serve, files: &[&Path]) -> String {
        let token = server.context.agent_token.lock().unwrap().clone();
        let reply = json!({"token": token, "text": "The plan", "files": files}).to_string();
        request(server.address(), "POST", "/v1/agent/reply", Some(&reply))
    }

    #[test]
    fn a_reply_attaches_a_file_the_operator_downloads_or_opens() {
        let server = test_server();
        let dir = tempfile::tempdir().unwrap();
        let pdf = dir.path().join("iOS plan.pdf");
        let bytes = b"%PDF-1.4\n\x00\xffnot really a document";
        fs::write(&pdf, bytes).unwrap();
        let response = reply_with_files(&server, &[&pdf]);
        assert!(response.contains(" 202 "), "{response}");
        let file = {
            let history = server.context.history.lock().unwrap();
            let message = history.active().messages.last().unwrap().clone();
            assert_eq!(message.text, "The plan");
            message.files[0].clone()
        };
        assert_eq!(file.name, "iOS plan.pdf");
        assert_eq!(file.size, bytes.len() as u64);
        // A copy: the reply still downloads after the agent's file is gone.
        fs::remove_file(&pdf).unwrap();

        let opened = get_bytes(server.address(), &format!("/v1/chat/files/{}", file.id));
        let (head, body) = split_response(&opened);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.contains("Content-Type: application/pdf"), "{head}");
        assert!(
            head.contains(
                r#"Content-Disposition: inline; filename="iOS plan.pdf"; filename*=UTF-8''iOS%20plan.pdf"#
            ),
            "{head}"
        );
        assert!(head.contains("X-Content-Type-Options: nosniff"), "{head}");
        assert_eq!(body, bytes);

        let saved = get_bytes(
            server.address(),
            &format!(
                "/chats/{}/v1/chat/files/{}?download=1",
                server.context.conversation_id, file.id
            ),
        );
        let (head, body) = split_response(&saved);
        assert!(head.contains("Content-Disposition: attachment;"), "{head}");
        assert_eq!(body, bytes);
    }

    #[test]
    fn an_answer_that_links_a_file_has_to_attach_one() {
        let server = test_server();
        let dir = tempfile::tempdir().unwrap();
        let plan = dir.path().join("iOS plan.pdf");
        fs::write(&plan, "plan").unwrap();
        let say = |text: &str, progress: bool, files: Value| {
            let reply = json!({"token": server.agent_token, "text": text, "progress": progress, "files": files});
            agent_reply(&server.context, reply.to_string().as_bytes())
        };
        for link in [
            "[the plan](file:plan.pdf)",
            "[the plan](<file:iOS plan.pdf>)",
        ] {
            let (status, answer) = say(link, false, json!([]));
            assert_eq!(status, 400, "{answer}");
            assert!(answer["error"].as_str().unwrap().contains("`files`"));
            assert_eq!(say(link, true, json!([])).0, 202, "a note in passing");
            assert_eq!(say(link, false, json!([plan])).0, 202);
        }
    }

    #[test]
    fn reply_files_must_be_small_regular_files_named_by_absolute_path() {
        let server = test_server();
        let dir = tempfile::tempdir().unwrap();
        let good = dir.path().join("good.txt");
        fs::write(&good, "fine").unwrap();
        let large = dir.path().join("large.bin");
        fs::File::create(&large)
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap();
        let fifo = dir.path().join("fifo");
        assert!(std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success());
        let missing = dir.path().join("missing.pdf");
        for files in [
            vec![Path::new("good.txt")],
            vec![dir.path()],
            vec![missing.as_path()],
            vec![fifo.as_path()],
            vec![large.as_path()],
            // One refusal keeps none of the reply's files.
            vec![good.as_path(), large.as_path()],
        ] {
            let response = reply_with_files(&server, &files);
            assert!(response.contains(" 400 "), "{files:?}: {response}");
        }
        assert!(server
            .context
            .history
            .lock()
            .unwrap()
            .active()
            .messages
            .is_empty());
        let kept =
            crate::ea::ea_state_dir(server.context.ea_id, &server.context.omar_dir).join("files");
        assert_eq!(fs::read_dir(&kept).map_or(0, |dir| dir.count()), 0);
    }

    #[test]
    fn only_kept_reply_files_are_served_and_only_to_this_site() {
        let server = test_server();
        let state = crate::ea::ea_state_dir(server.context.ea_id, &server.context.omar_dir);
        fs::create_dir_all(&state).unwrap();
        fs::write(state.join("secret.pdf"), b"secret").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let page = dir.path().join("page.html");
        fs::write(&page, "<script>alert(1)</script>").unwrap();
        assert!(reply_with_files(&server, &[&page]).contains(" 202 "));
        let id = server.context.history.lock().unwrap().active().messages[0].files[0]
            .id
            .clone();
        // Active content is only ever saved, never shown on this origin.
        let (head, _) = split_response(&get_bytes(
            server.address(),
            &format!("/v1/chat/files/{id}"),
        ));
        assert!(
            head.contains("Content-Type: application/octet-stream"),
            "{head}"
        );
        assert!(head.contains("Content-Disposition: attachment;"), "{head}");

        let unknown = Uuid::new_v4();
        for name in [
            "../secret.pdf".to_string(),
            "..%2Fsecret.pdf".to_string(),
            "/etc/passwd".to_string(),
            unknown.to_string(),
            id.to_uppercase(),
            format!("{id}/page.html"),
            format!("{id}/../../secret.pdf"),
            String::new(),
        ] {
            let response = get_bytes(server.address(), &format!("/v1/chat/files/{name}"));
            let response = String::from_utf8_lossy(&response);
            assert!(response.starts_with("HTTP/1.1 404"), "{name}: {response}");
            assert!(!response.contains("secret"), "{name}: {response}");
        }

        let route = format!("/v1/chat/files/{id}");
        let cross_site = request_with(
            server.address(),
            "GET",
            &route,
            "Origin: https://attacker.example\r\n",
            "",
        );
        assert_eq!(status(&cross_site), 403, "{cross_site}");
        // A rebound name reaches the loopback port under another Host.
        let mut stream = TcpStream::connect(server.address()).unwrap();
        write!(
            stream,
            "GET {route} HTTP/1.1\r\nHost: attacker.example\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut rebound = String::new();
        stream.read_to_string(&mut rebound).unwrap();
        assert_eq!(status(&rebound), 403, "{rebound}");

        crate::vault::Vault::at(&server.workspaces.settings.omar_dir)
            .create("pw")
            .unwrap();
        assert_eq!(status(&request(server.address(), "GET", &route, None)), 401);
    }

    #[test]
    fn an_artifact_downloads_whole_from_this_chats_workspaces_only() {
        let server = test_server();
        let root = &server.context.omar_dir;
        let ws =
            crate::workspace::Workspace::create(root, server.context.ea_id, "run", "writer", None)
                .unwrap();
        let tree = ws.worktree(root);
        fs::create_dir(tree.join("out")).unwrap();
        // Binary, and over the 512 KiB preview limit.
        let mut pdf = b"%PDF-1.4\n\x00".to_vec();
        pdf.resize(600 * 1024, 7);
        fs::write(tree.join("out/my plan.pdf"), &pdf).unwrap();
        let snapshot = ws.snapshot(root, "saved").unwrap().id;
        fs::write(tree.join("out/my plan.pdf"), b"%PDF-1.4 changed").unwrap();

        let raw = |query: &str| {
            get_bytes(
                server.address(),
                &format!("/v1/workspaces/{}/raw?{query}", ws.id),
            )
        };
        let current = raw("path=out%2Fmy%20plan.pdf");
        let (head, body) = split_response(&current);
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        assert!(head.contains("Content-Type: application/pdf"), "{head}");
        assert!(head.contains(r#"inline; filename="my plan.pdf""#), "{head}");
        assert!(head.contains("Cache-Control: no-store"), "{head}");
        assert_eq!(body, b"%PDF-1.4 changed");
        let saved = raw(&format!(
            "path=out/my+plan.pdf&snapshot={snapshot}&download=1"
        ));
        let (head, body) = split_response(&saved);
        assert!(head.contains("Content-Disposition: attachment;"), "{head}");
        assert_eq!(body, pdf.as_slice());

        std::os::unix::fs::symlink("/etc/passwd", tree.join("link")).unwrap();
        for query in [
            "path=..%2F..%2Fetc%2Fpasswd",
            "path=%2Fetc%2Fpasswd",
            "path=link",
            "path=out",
            "path=.git%2Fconfig",
            "path=%ZZ",
            "",
        ] {
            let response = String::from_utf8_lossy(&raw(query)).into_owned();
            assert_eq!(status(&response), 400, "{query}: {response}");
            assert!(!response.contains("root:"), "{query}: {response}");
        }
        let other = crate::workspace::Workspace::create(
            root,
            server.context.ea_id + 1,
            "run",
            "other",
            None,
        )
        .unwrap();
        fs::write(other.worktree(root).join("x.txt"), "other chat").unwrap();
        let denied = get_bytes(
            server.address(),
            &format!("/v1/workspaces/{}/raw?path=x.txt", other.id),
        );
        let denied = String::from_utf8_lossy(&denied);
        assert!(
            denied.contains("workspace belongs to another chat"),
            "{denied}"
        );
        let cross_site = request_with(
            server.address(),
            "GET",
            &format!("/v1/workspaces/{}/raw?path=x.txt", ws.id),
            "Origin: https://attacker.example\r\n",
            "",
        );
        assert_eq!(status(&cross_site), 403, "{cross_site}");
    }

    #[test]
    fn download_names_are_quoted_and_query_values_decoded() {
        assert_eq!(
            content_disposition("a\"b\\c ü.pdf", false),
            r#"attachment; filename="a_b_c _.pdf"; filename*=UTF-8''a%22b%5Cc%20%C3%BC.pdf"#
        );
        assert_eq!(download_type("Plan.PDF"), ("application/pdf", true));
        assert_eq!(download_type("x.svg"), ("application/octet-stream", false));
        assert_eq!(download_type("x.html"), ("application/octet-stream", false));
        assert_eq!(
            query_value("path=a%2Fb+c&download=1", "path").as_deref(),
            Some("a/b c")
        );
        assert_eq!(query_value("xpath=a", "path"), None);
        assert_eq!(query_value("path=%2", "path"), None);
    }

    #[test]
    fn terminal_handshake_geometry_is_validated() {
        assert_eq!(terminal_dimensions("").unwrap(), None);
        assert_eq!(
            terminal_dimensions("cols=96&rows=30").unwrap(),
            Some((96, 30))
        );
        for bad in [
            "cols=80",
            "rows=24",
            "cols=0&rows=24",
            "cols=80&rows=1001",
            "cols=80&rows=24&cols=90",
            "cols=x&rows=24",
            "other=80&rows=24",
        ] {
            assert!(terminal_dimensions(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_terminal_carries_the_agent_screen_and_the_operator_keystrokes() {
        // The whole point is steering, so this drives a real tmux session
        // through a real socket: the agent's output has to arrive, and typing
        // has to reach the shell.
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        // The operator's own tmux server, so the name is distinctive and only
        // this session is cleaned up. OMAR_TMUX_SERVER is process-global and
        // would race every other tmux test.
        let prefix = crate::ea::ea_prefix(0, &Config::default().dashboard.session_prefix);
        let session = format!("{prefix}wsprobe");
        let tmux = |args: &[&str]| {
            let _ = crate::tmux::tmux_command().args(args).output();
        };
        tmux(&["kill-session", "-t", &session]);
        tmux(&[
            "new-session",
            "-d",
            "-s",
            &session,
            "-x",
            "120",
            "-y",
            "40",
            "sh",
        ]);

        let server = test_server();
        let url = format!(
            "ws://{}/v1/agents/wsprobe/terminal?cols=93&rows=31",
            server.address()
        );
        let (mut socket, _) = tungstenite::connect(&url).expect("terminal connects");

        // The PTY starts at the viewer's requested size before emitting bytes.
        let size: Value = serde_json::from_str(
            &socket
                .read()
                .expect("size frame")
                .into_text()
                .expect("text"),
        )
        .expect("json");
        assert_eq!(size["cols"], json!(93));
        assert_eq!(size["rows"], json!(31));

        socket
            .send(tungstenite::Message::Binary(b"echo omar-ws-ok\n".to_vec()))
            .expect("keystrokes");

        let mut seen = String::new();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        while !seen.contains("omar-ws-ok") && std::time::Instant::now() < deadline {
            match socket.read() {
                Ok(tungstenite::Message::Binary(bytes)) => {
                    seen.push_str(&String::from_utf8_lossy(&bytes))
                }
                Ok(_) => {}
                Err(error) => panic!("socket ended early: {error} after {seen}"),
            }
        }
        assert!(seen.contains("omar-ws-ok"), "got: {seen}");

        // Closing the socket detaches without taking the agent with it.
        drop(socket);
        std::thread::sleep(Duration::from_millis(500));
        let survived = crate::terminal::window_size(&session).is_ok();
        tmux(&["kill-session", "-t", &session]);
        assert!(survived, "the agent session outlives its viewer");
    }

    #[test]
    fn discarding_a_proposal_survives_a_reload_and_keeps_the_transcript() {
        let server = test_server();
        let design = ProposedDesign {
            program: "main Proposed {}".into(),
            files: Default::default(),
            inputs: Default::default(),
            preview: serde_json::from_str(include_str!(
                "../web/tests/fixtures/diagram-grand-test.v1.json"
            ))
            .unwrap(),
            lemmas: String::new(),
            properties: Vec::new(),
        };
        let sequence = server
            .context
            .history
            .lock()
            .unwrap()
            .append_to(
                &server.context.conversation_id,
                ChatMessage {
                    sequence: 0,
                    role: ChatRole::Assistant,
                    text: "Here is a design".into(),
                    progress: false,
                    runtime: false,
                    ends_turn: false,
                    interrupted: false,
                    restart: false,
                    question: false,
                    design: Some(design),
                    selection: Vec::new(),
                    files: Vec::new(),
                    agent_seq: None,
                    at: None,
                },
            )
            .unwrap()
            .sequence;
        let body = |value: Value| value.to_string();
        let post =
            |value: Value| request(server.address(), "POST", "/v1/workflow", Some(&body(value)));
        // A stale tab cannot discard a proposal it has not seen.
        let stale = post(json!({"revision": 0, "discard_proposal": sequence + 1}));
        assert!(stale.contains(" 409 "), "{stale}");
        let response = post(json!({"revision": 0, "discard_proposal": sequence}));
        assert!(response.contains(" 200 "), "{response}");

        // What a reloaded studio reads back.
        let saved = request(server.address(), "GET", "/v1/workflow", None);
        let saved: Value = serde_json::from_str(saved.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(saved["discarded_proposal"], json!(sequence));
        assert_eq!(saved["draft"], Value::Null);
        let chat = request(server.address(), "GET", "/v1/chat", None);
        assert!(
            chat.contains("main Proposed {}"),
            "the transcript keeps the proposal"
        );
    }

    #[test]
    fn the_view_port_answers_reads_and_refuses_writes() {
        let server = test_server();
        let view = server
            .start_viewer("127.0.0.1:0".parse().unwrap())
            .expect("view port binds");
        assert!(request(server.address(), "GET", "/health", None).contains(r#""access":"full""#));
        assert!(request(view, "GET", "/health", None).contains(r#""access":"view""#));
        for path in [
            "/v1/chats",
            "/v1/chat",
            "/v1/runs",
            "/v1/agent",
            "/v1/workflow",
        ] {
            let response = request(view, "GET", path, None);
            assert!(response.contains(" 200 "), "{path}: {response}");
        }
        // Writes, plus reads that hand out more than a view: host files,
        // editors, and a web agent's panel credentials.
        for (method, path) in [
            ("POST", "/v1/chats"),
            ("POST", "/v1/chat"),
            ("POST", "/v1/runs"),
            ("POST", "/v1/runs/r/stop"),
            ("POST", "/v1/agent/backend"),
            ("POST", "/v1/agent/restart"),
            ("DELETE", "/v1/runs/r"),
            ("GET", "/v1/workspaces"),
            ("GET", "/v1/workspaces/w/preview"),
            ("GET", "/v1/runs/r/panel"),
            ("POST", "/v1/workflow"),
            ("GET", "/v1/memory"),
            ("POST", "/v1/upgrade"),
        ] {
            let response = request(view, method, path, Some("{}"));
            assert!(
                response.contains(" 403 ") && response.contains("read-only view"),
                "{method} {path}: {response}"
            );
        }
        // Refused before anything ran: the full port still has one chat
        // beside the main chat.
        let listing = request(server.address(), "GET", "/v1/chats", None);
        let body: Value = serde_json::from_str(listing.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["conversations"].as_array().unwrap().len(), 2);
        // A viewer can't conjure a chat (or the OMAR agent one would be given).
        assert!(request(view, "GET", "/chats/nobody/v1/chat", None).contains(" 404 "));
        assert!(request(server.address(), "POST", "/v1/chats", Some("{}")).contains(" 200 "));
    }

    /// `W`, with physical actions from several sources.
    fn hook_state() -> VmState {
        let action = |name: &str, ty: &str, sources: Value| {
            json!({"op":"define_port","instance":"w","kind":"action","name":name,"type":ty,
                   "physical":true,"sources":sources})
        };
        topology::verify(
            &serde_json::from_value(json!({"version":5,"team":"W","instructions":[
                {"op":"begin_plan","team":"W"},
                {"op":"declare_instance","name":"w","parent":"","team":"W"},
                action("w.pr", "string", json!([{"name":"github","args":["Omar-OS/omar"]}])),
                action("w.go", "string", json!([{"name":"Webhook","args":["button"]},
                                                {"name":"Webhook","args":["app"]}])),
                action("w.count", "int", json!([{"name":"Webhook","args":["button"]}])),
                action("w.app", "signal", json!([{"name":"Webhook","args":["app"]}])),
                action("w.inside", "signal", json!([])),
                {"op":"commit_plan"}]}))
            .unwrap(),
        )
        .unwrap()
    }

    /// A run `id` of `W` in progress on `server`, accepting events.
    fn live_run(server: &Serve, id: &str) -> Arc<topology::Inbox> {
        let state = hook_state();
        let context = &server.context;
        let mut run = record("W", RunStatus::Running);
        run.run_id = id.into();
        context.runs.lock().unwrap().insert(id.into(), run);
        let inbox = register_live(context, id, &state);
        inbox.begin(&state);
        inbox
    }

    fn github_headers(key: &str, event: &str, body: &str) -> String {
        let signature: String = hooks::hmac_sha256(key.as_bytes(), body.as_bytes())
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        format!("X-GitHub-Event: {event}\r\nX-GitHub-Delivery: d-1\r\nX-Hub-Signature-256: sha256={signature}\r\n")
    }

    /// `POST` as a webhook sender: status and body.
    fn deliver(address: SocketAddr, path: &str, headers: &str, body: &str) -> (u16, Value) {
        let response = request_with(address, "POST", path, headers, body);
        let body = response.split("\r\n\r\n").nth(1).unwrap();
        (status(&response), serde_json::from_str(body).unwrap())
    }

    const PR: &str = "/hooks/github/omar-os/omar";
    const BUTTON: &str = "Authorization: Bearer t0ken-button\r\n";

    /// A server whose vault holds tokens for `W`'s sources, and one no run uses.
    fn hook_server() -> Serve {
        let server = test_server();
        server.vault().create("pw").unwrap();
        for (name, token) in [
            ("webhooks/github/omar-os/omar", "t0ken-github"),
            ("webhooks/button", "t0ken-button"),
            ("webhooks/app", "t0ken-app"),
            ("webhooks/idle", "t0ken-idle"),
        ] {
            server.vault().set(name, token.as_bytes()).unwrap();
        }
        server
    }

    #[test]
    fn a_delivery_is_let_in_only_by_its_sources_token_and_learns_nothing_else() {
        let server = hook_server();
        let address = server.address();
        let body = r#"{"action":"opened","repository":{"full_name":"Omar-OS/omar"},"pull_request":{"number":1,"head":{"sha":"a"}}}"#;
        let good = github_headers("t0ken-github", "pull_request", body);
        let inbox = live_run(&server, "r");
        // What every stranger is told, whether or not the source exists.
        let unproven = deliver(address, "/hooks/none", BUTTON, body);
        assert_eq!(unproven.0, 401);
        for (path, headers) in [
            (PR, ""),
            (PR, github_headers("wrong", "pull_request", body).as_str()),
            (
                PR,
                github_headers("t0ken-github", "pull_request", "other").as_str(),
            ),
            (PR, "Authorization: Bearer t0ken-github\r\n"),
            (PR, format!("{good}{good}").as_str()),
            ("/hooks/github/omar-os/other", good.as_str()),
            ("/hooks/button", ""),
            ("/hooks/button", "Authorization: Bearer wrong\r\n"),
            // Another name's token.
            ("/hooks/button", "Authorization: Bearer t0ken-app\r\n"),
            ("/hooks/button", "Authorization: t0ken-button\r\n"),
            ("/hooks/button", good.as_str()),
            // The dummy an unknown source is checked against is no token.
            ("/hooks/none", "Authorization: Bearer \0\r\n"),
            ("/hooks/", BUTTON),
            ("/hooks/../v1/secrets", BUTTON),
            ("/hooks/github/x", good.as_str()),
        ] {
            assert_eq!(
                deliver(address, path, headers, body),
                unproven,
                "{path} {headers}"
            );
        }
        // The token opens nothing else.
        let inside = request_with(address, "GET", "/v1/secrets", BUTTON, "");
        assert_eq!(status(&inside), 401);
        // Signed, but another repository's; its ping says so too.
        for event in ["pull_request", "ping"] {
            let other = body.replace("Omar-OS/omar", "omar-os/web");
            let headers = github_headers("t0ken-github", event, &other);
            let (code, answer) = deliver(address, PR, &headers, &other);
            assert_eq!(code, 403);
            assert!(
                answer["error"].as_str().unwrap().contains("omar-os/omar"),
                "{answer}"
            );
        }
        let form = github_headers("t0ken-github", "push", "payload=%7B%7D");
        assert_eq!(deliver(address, PR, &form, "payload=%7B%7D").0, 400);
        // A ping is answered, not scheduled.
        for ping in [body, r#"{"zen":"hi"}"#] {
            let headers = github_headers("t0ken-github", "ping", ping);
            assert_eq!(deliver(address, PR, &headers, ping).0, 200);
        }
        assert!(inbox.accepted().is_empty());

        // Proven, by any spelling of the repository.
        let (code, answer) = deliver(address, "/hooks/github/Omar-OS/Omar", &good, body);
        assert_eq!(code, 202, "{answer}");
        assert_eq!(answer["events"][0]["action"], "w.pr");
        let accepted = inbox.accepted();
        assert_eq!(accepted.len(), 1);
        let summary: Value = serde_json::from_str(accepted[0].1.as_str().unwrap()).unwrap();
        assert_eq!(
            summary,
            json!({"event":"pull_request","delivery":"d-1","action":"opened","repo":"Omar-OS/omar","pr":1,"sha":"a"})
        );

        // Bounded, a POST with a length, and nothing on the view port.
        for (header, expected) in [
            (format!("Content-Length: {}", hooks::MAX_BODY + 1), 413),
            ("Transfer-Encoding: chunked".to_string(), 411),
        ] {
            let mut stream = TcpStream::connect(address).unwrap();
            write!(stream, "POST {PR} HTTP/1.1\r\n{header}\r\n\r\n").unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).unwrap();
            assert_eq!(status(&response), expected);
        }
        assert_eq!(status(&request(address, "GET", PR, None)), 405);
        let view = server.start_viewer("127.0.0.1:0".parse().unwrap()).unwrap();
        assert_eq!(status(&request_with(view, "POST", PR, &good, body)), 403);
    }

    #[test]
    fn a_delivery_reaches_every_action_that_admits_its_source_in_every_live_run() {
        let server = hook_server();
        let address = server.address();
        let accepted = |inbox: &topology::Inbox| {
            let names = inbox.accepted().into_iter().map(|(name, _)| name);
            names.collect::<Vec<_>>()
        };
        // Known, but nobody to hear it: the sender may try again.
        assert_eq!(deliver(address, "/hooks/button", BUTTON, "7").0, 503);
        let one = live_run(&server, "one");
        let (code, answer) = deliver(address, "/hooks/button", BUTTON, "7");
        assert_eq!(code, 202);
        assert_eq!(answer["events"].as_array().unwrap().len(), 2, "{answer}");
        assert!(answer["events"][1]["tag"]["timestamp"].is_u64(), "{answer}");
        assert_eq!(accepted(&one), ["w.count", "w.go"]);
        assert_eq!(one.accepted()[0].1, json!(7));
        assert_eq!(one.accepted()[1].1, json!("7"));
        // A second source of the same action, at the same URL for both runs.
        let two = live_run(&server, "two");
        let app = "Authorization: Bearer t0ken-app\r\n";
        let (code, answer) = deliver(address, "/hooks/app", app, "");
        assert_eq!((code, answer["events"].as_array().unwrap().len()), (202, 4));
        assert_eq!(accepted(&two), ["w.app", "w.go"]);
        // One value may fit one action and not another: the answer says so.
        let (code, answer) = deliver(address, "/hooks/button", BUTTON, "seven");
        assert_eq!(code, 202);
        assert_eq!(answer["events"].as_array().unwrap().len(), 2);
        assert_eq!(answer["refused"][0]["action"], "w.count");
        let idle = "Authorization: Bearer t0ken-idle\r\n";
        assert_eq!(deliver(address, "/hooks/idle", idle, "").0, 503);

        // A new token counts at once, and the old one no more.
        server.vault().set("webhooks/button", b"t0ken-new").unwrap();
        assert_eq!(deliver(address, "/hooks/button", BUTTON, "7").0, 401);
        let new = "Authorization: Bearer t0ken-new\r\n";
        assert_eq!(deliver(address, "/hooks/button", new, "7").0, 202);
        // Stopped.
        server.context.live.lock().unwrap().clear();
        assert_eq!(deliver(address, "/hooks/button", new, "7").0, 503);
        // Locked, as after `omar passwd`: later, whoever asks and for whatever.
        crate::vault::Vault::at(&vault_home(&server.context.omar_dir))
            .change_password("root", "pw", "pw2")
            .unwrap();
        let locked = deliver(address, "/hooks/button", new, "7");
        assert_eq!(locked.0, 503);
        assert!(locked.1["error"].as_str().unwrap().contains("locked"));
        assert_eq!(deliver(address, "/hooks/none", "", "7"), locked);
    }

    /// From the answer to a stop on, no event is accepted only to be dropped,
    /// however the run is stopped and whatever the event comes by.
    #[test]
    fn no_event_is_accepted_once_a_stop_is_acknowledged() {
        let server = hook_server();
        let context = &server.context;
        let dir = crate::deploy::dir_for(&context.omar_dir, context.ea_id, "W");
        fs::create_dir_all(&dir).unwrap();
        type Stop = fn(&Serve, &str) -> Value;
        let stops: [Stop; 5] = [
            |server, id| stop_run(&server.context, id).1,
            |server, id| hard_stop_run(&server.context, id).1,
            |server, id| server.session_stop(server.context.ea_id, id).unwrap(),
            |server, id| server.session_hard_stop(server.context.ea_id, id).unwrap(),
            // Over a pause, which leaves the run accepting until its boundary.
            |server, id| {
                assert_eq!(pause_run(&server.context, id).0, 202);
                assert_eq!(
                    deliver(server.address(), "/hooks/button", BUTTON, "7").0,
                    202
                );
                stop_run(&server.context, id).1
            },
        ];
        for (index, stop) in stops.into_iter().enumerate() {
            let id = format!("run-{index}");
            let inbox = live_run(&server, &id);
            assert_eq!(
                deliver(server.address(), "/hooks/button", BUTTON, "7").0,
                202
            );
            let before = inbox.accepted().len();
            assert_eq!(stop(&server, &id)["status"], "stopping", "{index}");
            let before = before.max(inbox.accepted().len());
            assert_eq!(
                deliver(server.address(), "/hooks/button", BUTTON, "7").0,
                503,
                "{index}"
            );
            let api = schedule_physical(context, &id, "w.inside", b"{}");
            assert_eq!(api.0, 409, "{index}");
            assert_eq!(inbox.accepted().len(), before, "{index}");
            context.live.lock().unwrap().clear();
            context.runs.lock().unwrap().clear();
            crate::deploy::clear_stop(&dir).unwrap();
            crate::deploy::clear_hard_stop(&dir).unwrap();
        }
        // Asked while the run starts, before anything could reach it.
        for stop in [stop_run, hard_stop_run] {
            let mut starting = record("W", RunStatus::Starting);
            starting.run_id = "starting".into();
            let state = hook_state();
            let runs = || context.runs.lock().unwrap();
            runs().insert("starting".into(), starting);
            assert_eq!(stop(context, "starting").0, 202);
            register_live(context, "starting", &state).begin(&state);
            assert_eq!(
                deliver(server.address(), "/hooks/button", BUTTON, "7").0,
                503
            );
            runs().clear();
        }
    }

    #[test]
    fn a_full_run_refuses_for_now_and_the_others_still_get_the_delivery() {
        let server = hook_server();
        let full = live_run(&server, "full");
        for _ in 0..topology::MAX_HELD_EVENTS {
            full.accept("w.inside", Value::Null).unwrap();
        }
        let send = |body| deliver(server.address(), "/hooks/button", BUTTON, body);
        let (code, answer) = send("7");
        assert_eq!(code, 429, "{answer}");
        assert!(
            answer["error"].as_str().unwrap().contains("again later"),
            "{answer}"
        );
        // Also when the value would never fit one of the actions.
        assert_eq!(send("seven").0, 429);
        let (code, answer) = schedule_physical(&server.context, "full", "w.inside", b"{}");
        assert_eq!(code, 429, "{answer}");
        assert!(
            answer["error"].as_str().unwrap().contains("1000 events"),
            "{answer}"
        );

        let free = live_run(&server, "roomy");
        let (code, answer) = send("7");
        assert_eq!(code, 202, "{answer}");
        assert_eq!(answer["events"].as_array().unwrap().len(), 2, "{answer}");
        assert_eq!(answer["refused"].as_array().unwrap().len(), 2, "{answer}");
        assert_eq!(free.accepted().len(), 2);
        assert_eq!(full.accepted().len(), topology::MAX_HELD_EVENTS);
    }

    #[test]
    fn the_api_schedules_every_physical_action_whatever_its_sources() {
        let server = test_server();
        let inbox = live_run(&server, "r");
        let address = server.address();
        let post = |action: &str, headers: &str, body: &str| {
            let path = format!("/v1/runs/{action}");
            status(&request_with(address, "POST", &path, headers, body))
        };
        assert_eq!(post("r/actions/w.pr", "", r#"{"value":"now"}"#), 202);
        assert_eq!(post("r/actions/w.count", "", r#"{"value":3}"#), 202);
        assert_eq!(post("r/actions/w.inside", "", r#"{"value":null}"#), 202);
        assert_eq!(post("r/actions/w.count", "", r#"{"value":"x"}"#), 400);
        assert_eq!(post("r/actions/w.none", "", "{}"), 404);
        assert_eq!(post("none/actions/w.inside", "", "{}"), 404);
        // Another site's page cannot, nor can a viewer.
        let evil = "Origin: https://evil.example\r\n";
        assert_eq!(post("r/actions/w.inside", evil, "{}"), 403);
        let view = server.start_viewer("127.0.0.1:0".parse().unwrap()).unwrap();
        let viewed = request(view, "POST", "/v1/runs/r/actions/w.inside", Some("{}"));
        assert!(viewed.contains("read-only view"), "{viewed}");
        assert_eq!(inbox.accepted().len(), 3);
        // Over: refused, as not running.
        server.context.live.lock().unwrap().clear();
        assert_eq!(post("r/actions/w.inside", "", "{}"), 409);
    }

    #[test]
    fn the_upgrade_api_reports_this_build() {
        let server = test_server();
        let response = request(server.address(), "GET", "/v1/upgrade", None);
        assert_eq!(status(&response), 200, "{response}");
        let body: Value = serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body["version"], env!("CARGO_PKG_VERSION"));
        assert!(body.get("status").is_some() && body.get("refusal").is_some());
    }

    #[test]
    fn an_upgrade_starts_once_and_a_second_is_refused_while_it_runs() {
        let home = std::env::temp_dir().join(format!("omar-serve-upgrade-{}", Uuid::new_v4()));
        fs::create_dir_all(home.join("bin")).unwrap();
        // Stands in for omar: runs long enough to be the upgrade in progress.
        let omar = home.join("bin/omar");
        fs::write(&omar, "#!/bin/sh\nsleep 3\n").unwrap();
        fs::set_permissions(&omar, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        let (code, body) = start_upgrade_with(&home, &omar, br#"{"target":"next week"}"#);
        assert_eq!(
            (code, body["error"].as_str().unwrap()),
            (400, "not a version: next week")
        );
        let (code, started) = start_upgrade_with(&home, &omar, br#"{"target":"dev"}"#);
        assert_eq!(code, 202, "{started}");
        assert_eq!(
            (started["target"].as_str(), started["stage"].as_str()),
            (Some("dev"), Some("resolving"))
        );
        let (code, refused) = start_upgrade_with(&home, &omar, b"{}");
        assert_eq!(code, 409, "{refused}");
        assert_eq!(refused["status"]["id"], started["id"]);
    }

    #[test]
    fn the_view_port_relays_a_runs_loopback_diagram() {
        let diagram = TcpListener::bind("127.0.0.1:0").unwrap();
        let diagram_address = diagram.local_addr().unwrap();
        let upstream = std::thread::spawn(move || {
            let (mut stream, _) = diagram.accept().unwrap();
            let mut line = String::new();
            BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\n{\"diagram\":1}")
                .unwrap();
            line
        });
        let server = test_server();
        let view = server.start_viewer("127.0.0.1:0".parse().unwrap()).unwrap();
        let mut live = record("Live", RunStatus::Running);
        live.diagram_address = Some(diagram_address.to_string());
        server
            .context
            .runs
            .lock()
            .unwrap()
            .insert(live.run_id.clone(), live.clone());

        let path = format!("/v1/runs/{}/diagram/v1/diagram", live.run_id);
        let response = request(view, "GET", &path, None);
        assert!(response.ends_with(r#"{"diagram":1}"#), "{response}");
        assert!(upstream.join().unwrap().starts_with("GET /v1/diagram "));
        // Only the diagram server's own reads, and only for a live diagram.
        let other = format!("/v1/runs/{}/diagram/v1/other", live.run_id);
        assert!(request(view, "GET", &other, None).contains(" 404 "));
        assert!(request(view, "GET", "/v1/runs/nobody/diagram/v1/events", None).contains(" 404 "));
    }

    /// A tmux session of the test server's, killed when dropped.
    struct Pane(String);

    impl Pane {
        fn new(session: &str, cols: &str, rows: &str, command: &str) -> Self {
            let pane = Self(session.to_owned());
            pane.tmux(&["kill-session", "-t", &format!("={session}")]);
            pane.tmux(&[
                "new-session",
                "-d",
                "-s",
                session,
                "-x",
                cols,
                "-y",
                rows,
                command,
            ]);
            pane
        }

        fn tmux(&self, args: &[&str]) -> String {
            crate::tmux::tmux_command()
                .args(args)
                .output()
                .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
                .unwrap_or_default()
        }

        fn size(&self) -> (u16, u16) {
            let size = crate::terminal::window_size(&self.0).expect("window");
            (size.cols, size.rows)
        }
    }

    impl Drop for Pane {
        fn drop(&mut self) {
            self.tmux(&["kill-session", "-t", &format!("={}", self.0)]);
        }
    }

    type ViewSocket =
        tungstenite::WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

    /// Open a terminal's socket with these extra headers.
    fn watch(url: &str, headers: &[(&'static str, &str)]) -> Result<ViewSocket, u16> {
        let mut handshake =
            tungstenite::client::IntoClientRequest::into_client_request(url).unwrap();
        for (name, value) in headers {
            handshake
                .headers_mut()
                .insert(*name, value.parse().unwrap());
        }
        match tungstenite::connect(handshake) {
            Ok((socket, _)) => Ok(socket),
            Err(tungstenite::Error::Http(response)) => Err(response.status().as_u16()),
            Err(error) => panic!("{url}: {error}"),
        }
    }

    /// Read a watched terminal until `done` of its text frames and of its
    /// newest screen, or panic after a while.
    fn watch_until(
        socket: &mut ViewSocket,
        done: impl Fn(&[Value], &str) -> bool,
    ) -> (Vec<Value>, String) {
        let deadline = Instant::now() + Duration::from_secs(20);
        let (mut sizes, mut screen) = (Vec::new(), String::new());
        while !done(&sizes, &screen) {
            assert!(Instant::now() < deadline, "{sizes:?}\n{screen}");
            match socket.read().expect("a frame") {
                tungstenite::Message::Binary(bytes) => {
                    screen = String::from_utf8_lossy(&bytes).into_owned()
                }
                tungstenite::Message::Text(text) => {
                    sizes.push(serde_json::from_str(&text).unwrap())
                }
                _ => {}
            }
        }
        (sizes, screen)
    }

    fn omar_view(server: &Serve) -> String {
        let token = crate::login::local_token(&server.workspaces.settings.omar_dir).unwrap();
        format!("OMAR-View {}", token.as_str())
    }

    #[test]
    fn a_viewers_terminal_never_resizes_the_window_nor_types_into_it() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let prefix = crate::ea::ea_prefix(0, &Config::default().dashboard.session_prefix);
        let server = test_server();
        let view = server.start_viewer("127.0.0.1:0".parse().unwrap()).unwrap();
        let credential = omar_view(&server);
        // Any origin may watch the view port: it is public by design.
        for (address, header) in [
            (view, ("Origin", "https://display.example")),
            (server.address(), ("Authorization", credential.as_str())),
        ] {
            let pane = Pane::new(&format!("{prefix}wsview"), "120", "40", "sh");
            let options = || pane.tmux(&["show-options", "-t", &format!("={}:", pane.0)]);
            let set = options();
            let mut socket = watch(
                &format!("ws://{address}/v1/agents/wsview/terminal?cols=50&rows=10"),
                &[header],
            )
            .expect("a viewer's terminal");
            let (sizes, _) = watch_until(&mut socket, |_, screen| !screen.is_empty());
            assert_eq!(sizes, [json!({"cols": 120, "rows": 40})]);
            for message in [
                tungstenite::Message::Text(r#"{"cols":50,"rows":10}"#.into()),
                tungstenite::Message::Binary(b"echo omar-view-typed\n".to_vec()),
                tungstenite::Message::Text("echo omar-view-typed\n".into()),
            ] {
                socket.send(message).unwrap();
            }
            // The operator's own typing still shows up for the viewer.
            pane.tmux(&[
                "send-keys",
                "-t",
                &pane.0,
                "echo omar-view-$((40 + 2))",
                "Enter",
            ]);
            let (sizes, _) = watch_until(&mut socket, |_, screen| screen.contains("omar-view-42"));
            assert_eq!(sizes, [] as [Value; 0], "a resize was acknowledged");
            assert_eq!(pane.size(), (120, 40), "while a viewer watches");
            assert_eq!(pane.tmux(&["list-clients"]), "");
            assert_eq!(options(), set, "watching sets no option");
            let shown = pane.tmux(&["capture-pane", "-p", "-t", &pane.0]);
            assert!(
                !shown.contains("omar-view-typed"),
                "a viewer typed: {shown}"
            );

            // The window's own resize reaches the viewer.
            pane.tmux(&["resize-window", "-t", &pane.0, "-x", "100", "-y", "30"]);
            watch_until(&mut socket, |sizes, _| {
                sizes.contains(&json!({"cols": 100, "rows": 30}))
            });
            drop(socket);
            thread::sleep(WATCH_POLL * 2);
            assert_eq!(pane.size(), (100, 30), "after the viewer left");

            // The session ends, and says so.
            let mut socket = watch(
                &format!("ws://{address}/v1/agents/wsview/terminal"),
                &[header],
            )
            .unwrap();
            drop(pane);
            let close = loop {
                if let tungstenite::Message::Close(close) = socket.read().unwrap() {
                    break close.expect("a reason");
                }
            };
            assert_eq!((u16::from(close.code), &*close.reason), (1000, "ended"));
            // One that is not there, and a size that makes no sense, are
            // refused before the upgrade.
            for (query, status) in [("", 404), ("?cols=1&rows=10", 400)] {
                let url = format!("ws://{address}/v1/agents/wsview/terminal{query}");
                assert_eq!(watch(&url, &[header]).err(), Some(status), "{url}");
            }
        }
    }

    #[test]
    fn a_vault_value_wrapped_across_rows_reaches_a_viewer_redacted() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let value = "FAKE-wrapped-vault-value-0123456789-abcdefghij";
        let _registration = crate::redact::register([("WRAPPED_KEY", value)]);
        let prefix = crate::ea::ea_prefix(0, &Config::default().dashboard.session_prefix);
        let pane = Pane::new(
            &format!("{prefix}wswrap"),
            "40",
            "10",
            &format!("printf 'the key is {value} ok\\n'; sleep 60"),
        );
        let server = test_server();
        let mut socket = watch(
            &format!("ws://{}/v1/agents/wswrap/terminal", server.address()),
            &[("Authorization", &omar_view(&server))],
        )
        .unwrap();
        let (_, screen) = watch_until(&mut socket, |_, screen| screen.contains(" ok"));
        // The pane does show it on two rows, so neither holds it whole.
        let rows = pane.tmux(&["capture-pane", "-p", "-t", &pane.0]);
        assert!(
            !rows.contains(value) && rows.contains("FAKE-wrapped"),
            "{rows}"
        );
        assert!(
            screen.contains("the key is [secret WRAPPED_KEY] ok"),
            "{screen}"
        );
        assert!(!screen.contains("FAKE-wrapped"), "{screen}");
    }

    #[test]
    fn a_vault_value_cut_by_scrolling_or_half_printed_reaches_a_viewer_redacted() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        // Three rows of the pane, red, printed in two pieces.
        let (half, rest) = (
            "FAKE-Qw7Zp2Lx9Vb4Nm6Rt8Ky3Hj5Gd1Sf0AcUeIoXqWz",
            "PlMkJnBhVgYtFrDcEsRaT-Tg5Yh7Uj9Ik2Ol4Pz6Xs8Cd",
        );
        let value = format!("{half}{rest}");
        let _registration = crate::redact::register([("SCROLLED_KEY", value.as_str())]);
        let leaks = |screen: &str| {
            value
                .as_bytes()
                .windows(crate::redact::MIN)
                .any(|piece| screen.contains(std::str::from_utf8(piece).unwrap()))
        };
        let prefix = crate::ea::ea_prefix(0, &Config::default().dashboard.session_prefix);
        let server = test_server();
        let view = server.start_viewer("127.0.0.1:0".parse().unwrap()).unwrap();
        let credential = omar_view(&server);
        for (address, header) in [
            (view, ("Origin", "https://display.example")),
            (server.address(), ("Authorization", credential.as_str())),
        ] {
            // Each Enter prints the next piece.
            let pane = Pane::new(
                &format!("{prefix}wsscroll"),
                "40",
                "10",
                &format!(
                    "stty -echo; echo ready; read x; printf 'k=\\033[31m{half}'; read x; \
                     printf '{rest}\\033[0m ok\\n'; n=0; \
                     while read x; do n=$((n+1)); echo line$n.; done"
                ),
            );
            let open = || {
                let url = format!("ws://{address}/v1/agents/wsscroll/terminal");
                watch(&url, &[header]).unwrap()
            };
            // Every frame is checked, not only the one waited for.
            let until = |socket: &mut ViewSocket, wanted: &str| {
                watch_until(socket, |_, screen| {
                    assert!(!leaks(screen), "{address}, before {wanted:?}: {screen}");
                    screen.contains(wanted)
                })
                .1
            };
            let mut early = open();
            until(&mut early, "ready");
            let mut cut = 0;
            for step in 0..14 {
                pane.tmux(&["send-keys", "-t", &pane.0, "Enter"]);
                let wanted = match step {
                    0 => "[secret SCROLLED_KEY]".to_string(),
                    1 => " ok".to_string(),
                    _ => format!("line{}.", step - 1),
                };
                until(&mut early, &wanted);
                until(&mut open(), &wanted);
                let rows = pane.tmux(&["capture-pane", "-p", "-t", &pane.0]);
                if leaks(&rows) && !rows.contains("k=") {
                    cut += 1;
                }
            }
            assert_eq!(cut, 2, "the screen started at the value's 2nd and 3rd rows");
        }
    }

    #[test]
    fn a_credentialed_terminal_refuses_an_origin_it_does_not_know() {
        let server = test_server();
        let credential = omar_view(&server);
        let open = |origin: &str| {
            watch(
                &format!("ws://{}/v1/agents/nobody/terminal", server.address()),
                &[("Authorization", &credential), ("Origin", origin)],
            )
            .err()
        };
        assert_eq!(open("https://evil.example"), Some(403));
        // Its own page gets as far as the missing session.
        assert_eq!(open(&format!("http://{}", server.address())), Some(404));
    }

    #[test]
    fn an_omar_view_credential_gets_the_view_or_nothing() {
        let server = test_server();
        let dir = tempfile::tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target")).unwrap();
        std::fs::set_permissions(
            dir.path(),
            std::os::unix::fs::PermissionsExt::from_mode(0o700),
        )
        .unwrap();
        let path = dir.path().join("mc.sock");
        let _socket = server.serve_unix(&path, None).unwrap();
        let send = |method: &str, route: &str, headers: &str| {
            let response = unix_request(&path, method, route, headers, "");
            let body = response.split_once("\r\n\r\n").unwrap().1;
            (
                status(&response),
                serde_json::from_str(body).unwrap_or(Value::Null),
            )
        };
        crate::vault::Vault::at(&server.workspaces.settings.omar_dir)
            .create("pw")
            .unwrap();
        let signed_in = unix_request(
            &path,
            "POST",
            "/auth/login",
            "Origin: https://omar.example.com\r\n",
            &json!({"user": crate::login::user(), "password": "pw"}).to_string(),
        );
        let cookie = signed_in
            .lines()
            .find_map(|line| line.strip_prefix("Set-Cookie: "))
            .and_then(|rest| rest.split(';').next())
            .map(|cookie| format!("Cookie: {cookie}\r\n"))
            .expect("a login cookie");
        let token = crate::login::local_token(&server.workspaces.settings.omar_dir).unwrap();
        let token = token.as_str();
        let bearer = format!("Authorization: Bearer {token}\r\n");
        let view = format!("Authorization: OMAR-View {token}\r\n");

        let health =
            json!({"status": "ok", "protocol_version": 1, "access": "view", "credentialed": true});
        for headers in [
            view.clone(),
            format!("authorization:  omar-VIEW   {token} \r\n"),
            format!("{bearer}{view}{cookie}"),
            format!("{view}{bearer}"),
        ] {
            assert_eq!(send("GET", "/health", &headers), (200, health.clone()));
            assert_eq!(send("GET", "/v1/chats", &headers).0, 200);
            let refused = (403, json!({"error": "read-only view"}));
            assert_eq!(send("POST", "/v1/chats", &headers), refused, "{headers}");
        }
        assert_eq!(
            server
                .workspaces
                .history
                .lock()
                .unwrap()
                .conversations
                .len(),
            2
        );
        // A wrong one never falls back to what came beside it.
        for wrong in [
            "OMAR-View forged".to_string(),
            "OMAR-View".to_string(),
            format!("OMAR-View {}", token.to_uppercase()),
            format!("OMAR-View {token}x"),
        ] {
            for beside in ["", &bearer, &cookie] {
                for route in ["/health", "/", "/v1/chats", "/auth/me", "/v1/admin/status"] {
                    let headers = format!("{beside}Authorization: {wrong}\r\n");
                    assert_eq!(
                        send("GET", route, &headers),
                        (401, json!({"error": "sign in"})),
                        "{route} {wrong}"
                    );
                }
            }
        }
        // Without one, nothing changes.
        let full = json!({"status": "ok", "protocol_version": 1, "access": "full"});
        assert_eq!(send("GET", "/health", &bearer), (200, full));
        assert_eq!(send("GET", "/v1/chats", &cookie).0, 200);
    }

    /// Every route a view treats apart, on both views, at the root and under
    /// a chat.
    #[test]
    fn the_credentialed_view_also_reads_usage_and_secrets_and_the_view_port_does_not() {
        seed_backend_status();
        let server = test_server();
        let view = server.start_viewer("127.0.0.1:0".parse().unwrap()).unwrap();
        // The view port takes no notice of the credential.
        let header = format!("Authorization: {}\r\n", omar_view(&server));
        let chat = format!("/chats/{}", server.context.conversation_id);
        // What each answers: the view port, then the credentialed view.
        for (method, path, public, credentialed) in [
            ("GET", "/v1/usage", 403, 200),
            ("GET", "/v1/usage?group_by=day", 403, 200),
            ("GET", "/v1/secrets", 403, 200),
            ("GET", "/v1/secrets?x=1", 403, 200),
            ("POST", "/v1/usage", 403, 403),
            ("POST", "/v1/secrets", 403, 403),
            ("DELETE", "/v1/secrets", 403, 403),
            ("OPTIONS", "/v1/secrets", 403, 403),
            ("GET", "/v1/secrets/", 403, 403),
            ("GET", "/v1/secrets/password", 403, 403),
            ("GET", "/v1/secretsx", 403, 403),
            ("POST", "/v1/secrets/password", 403, 403),
            ("POST", "/v1/secrets/remove", 403, 403),
            ("POST", "/v1/secrets/backend", 403, 403),
            ("GET", "/v1/workspaces", 403, 403),
            ("GET", "/v1/workspaces/w/raw?path=x", 403, 403),
            ("GET", "/v1/memory", 403, 403),
            ("GET", "/v1/workflows", 403, 403),
            ("GET", "/v1/runs/r/panel", 403, 403),
            ("GET", "/v1/admin/status", 403, 403),
            ("GET", "/v1/admin/chats", 403, 403),
            ("GET", "/v1/backends/claude/terminal", 400, 403),
            ("POST", "/v1/backends/claude/connect", 403, 403),
            ("POST", "/v1/backends/claude/credential", 403, 403),
            ("POST", "/v1/agent/restart", 403, 403),
            ("POST", "/v1/chat", 403, 403),
            ("POST", "/v1/runs", 403, 403),
            ("POST", "/v1/upgrade", 403, 403),
            ("GET", "/v1/chats", 200, 200),
            ("GET", "/v1/chat", 200, 200),
            ("GET", "/v1/runs", 200, 200),
            ("GET", "/v1/agent", 200, 200),
            ("GET", "/v1/agent/backends", 200, 200),
            ("GET", "/v1/workflow", 200, 200),
            ("GET", "/v1/agents/worker/terminal", 400, 400),
        ] {
            for (address, expected) in [(view, public), (server.address(), credentialed)] {
                for prefix in ["", chat.as_str()] {
                    let response =
                        request_with(address, method, &format!("{prefix}{path}"), &header, "");
                    assert_eq!(
                        status(&response),
                        expected,
                        "{method} {prefix}{path} on the {} view: {response}",
                        if address == view {
                            "public"
                        } else {
                            "credentialed"
                        }
                    );
                    if expected == 403 && !(prefix.is_empty() && path.contains("/admin/")) {
                        assert!(
                            response.contains(r#"{"error":"read-only view"}"#),
                            "{response}"
                        );
                    }
                    if address == view && expected == 200 {
                        for field in ["credentialed", "\"credential\"", "workflows", "last4"] {
                            assert!(!response.contains(field), "{path} has {field}: {response}");
                        }
                    }
                }
            }
        }
        let health = request_with(view, "GET", "/health", &header, "");
        assert!(!health.contains("credentialed"), "{health}");
        // The same answers do name the credentials for the other view.
        let own = |path| request_with(server.address(), "GET", path, &header, "");
        assert!(own("/v1/agent").contains(r#""credential":{"#));
        assert!(own("/v1/agent/backends").contains(r#""workflows":{"#));
    }

    #[test]
    fn the_credentialed_view_never_carries_a_vault_value() {
        let _env = crate::test_env_lock();
        seed_backend_status();
        let server = test_server();
        let _vault = crate::credential::HeldVault::new(server.context.vault.clone());
        let header = format!("Authorization: {}\r\n", omar_view(&server));
        // Endings no random id has.
        let (value, key) = ("FAKE-view-secret-value-wxyz", "sk-FAKE-view-codex-key-qrst");
        server.vault().create("pw").unwrap();
        server
            .vault()
            .set("stripe/api_key", value.as_bytes())
            .unwrap();
        server
            .vault()
            .set("backends/codex", key.as_bytes())
            .unwrap();
        let answers = || -> Vec<String> {
            [
                "/",
                "/health",
                "/v1/secrets",
                "/v1/usage",
                "/v1/agent",
                "/v1/agent/backends",
                "/v1/chats",
                "/v1/chat",
            ]
            .iter()
            .map(|path| request_with(server.address(), "GET", path, &header, ""))
            .collect()
        };
        let unlocked = answers();
        assert!(unlocked[2].contains(r#""last4":"wxyz""#), "{}", unlocked[2]);
        assert!(unlocked[5].contains(r#""last4":"qrst""#), "{}", unlocked[5]);
        // The password changed elsewhere: this daemon is locked out.
        crate::vault::Vault::at(&server.workspaces.settings.omar_dir)
            .change_password("root", "pw", "new")
            .unwrap();
        let locked = answers();
        assert!(locked[2].contains(r#""unlocked":false"#), "{}", locked[2]);
        for answer in &locked {
            assert!(
                !answer.contains("wxyz") && !answer.contains("qrst"),
                "{answer}"
            );
        }
        for answer in unlocked.iter().chain(&locked) {
            assert!(!answer.contains(value) && !answer.contains(key), "{answer}");
        }
    }

    #[test]
    fn a_credentialed_viewers_event_stream_is_no_operator_window() {
        let server = test_server();
        let context = &server.context;
        // As a restarted daemon is, before any operator arrives.
        server.workspaces.launch_ea.store(true, Ordering::Relaxed);
        context.chat.lock().unwrap().needs_relaunch = true;
        *context.command.lock().unwrap() = "omar-view-must-not-launch".into();
        let mut browser = TcpStream::connect(server.address()).unwrap();
        write!(
            browser,
            "GET /v1/chat/events HTTP/1.1\r\nHost: localhost\r\nAuthorization: {}\r\n\r\n",
            omar_view(&server)
        )
        .unwrap();
        browser
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut seen = String::new();
        let mut buffer = [0; 4096];
        while !seen.contains("event: chat_state") {
            let read = browser.read(&mut buffer).unwrap();
            assert!(read > 0, "{seen}");
            seen.push_str(&String::from_utf8_lossy(&buffer[..read]));
        }
        let presence = server.workspaces.presence.lock().unwrap();
        assert_eq!((presence.clients, presence.seen), (0, false));
        drop(presence);
        assert!(context.chat.lock().unwrap().needs_relaunch);
        assert!(!context.chat.lock().unwrap().owned, "nothing was launched");
    }

    /// The chat keeps what it was launched with; what workflows use follows
    /// the vault and the choice.
    #[test]
    fn the_chats_credential_is_the_one_it_was_launched_with() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        use crate::credential::{set_choice, Choice};
        /// Puts the environment back, a failed assertion included.
        struct Restore(Vec<(&'static str, Option<std::ffi::OsString>)>);
        impl Drop for Restore {
            fn drop(&mut self) {
                for (name, value) in &self.0 {
                    match value {
                        Some(value) => std::env::set_var(name, value),
                        None => std::env::remove_var(name),
                    }
                }
            }
        }
        let _env = crate::test_env_lock();
        let _restore = Restore(
            ["OMAR_HOME", "ANTHROPIC_API_KEY", crate::provided::VAR]
                .map(|name| (name, std::env::var_os(name)))
                .into(),
        );
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("OMAR_HOME", home.path());
        std::env::remove_var("ANTHROPIC_API_KEY");
        std::env::remove_var(crate::provided::VAR);

        let claude = crate::backend::by_name("claude").unwrap();
        let mut config = Config::default();
        config.dashboard.session_prefix = format!("omar-stamp-{}-", Uuid::new_v4());
        let server = Serve::start("127.0.0.1:0".parse().unwrap(), &config, home.path(), 0).unwrap();
        let _vault = crate::credential::HeldVault::new(server.context.vault.clone());
        *server.context.command.lock().unwrap() = claude.default_command().to_string();
        let session = crate::ea::ea_manager_session(0, &config.dashboard.session_prefix);
        let client = TmuxClient::new("");
        struct Killed(String);
        impl Drop for Killed {
            fn drop(&mut self) {
                let _ = TmuxClient::new("").kill_session(&self.0);
            }
        }
        let _killed = Killed(session.clone());
        let launch = || {
            let _ = client.kill_session(&session);
            client
                .launch_session(&session, "sleep 60", None, Some("claude"))
                .unwrap();
        };
        let bearer = format!(
            "Authorization: Bearer {}\r\n",
            crate::login::local_token(home.path()).unwrap().as_str()
        );
        let chat = || {
            // Claude signed out, whatever a real check found meanwhile.
            seed_backend_status();
            let response = request_with(server.address(), "GET", "/v1/agent", &bearer, "");
            let body: Value =
                serde_json::from_str(response.split_once("\r\n\r\n").unwrap().1).unwrap();
            body["credential"].clone()
        };
        let workflows =
            || describe_credentials(claude, false, Some(server.vault()))["workflows"].clone();
        let credential = |source: &str, available: bool, last4: Value, live: bool| json!({"source": source, "available": available, "last4": last4, "live": live});
        let runs = |state: &str, source: &str, last4: Value| json!({"state": state, "source": source, "last4": last4});
        let null = Value::Null;

        // Not running, with nothing to run on: a sign-in it lacks.
        assert_eq!(
            chat(),
            credential("subscription", false, null.clone(), false)
        );
        assert_eq!(workflows(), runs("missing", "subscription", null.clone()));
        launch();
        assert_eq!(
            chat(),
            credential("subscription", false, null.clone(), true)
        );

        // A key saved now is for the next launch: this chat goes on without.
        server.vault().create("pw").unwrap();
        server
            .vault()
            .set("backends/claude", b"sk-ant-FAKE-stamp-key-1234")
            .unwrap();
        assert_eq!(
            chat(),
            credential("subscription", false, null.clone(), true)
        );
        assert_eq!(workflows(), runs("ready", "own_key", json!("1234")));
        launch();
        assert_eq!(chat(), credential("own_key", true, json!("1234"), true));
        client.kill_session(&session).unwrap();
        assert_eq!(chat(), credential("own_key", true, json!("1234"), false));

        // tmux takes a trailing `;` for the end of a command.
        server
            .vault()
            .set("backends/claude", b"sk-ant-FAKE-stamp-key-ab1;")
            .unwrap();
        launch();
        assert_eq!(chat(), credential("own_key", true, json!("ab1;"), true));

        // Too short to hint at.
        server.vault().set("backends/claude", b"FAKE123").unwrap();
        launch();
        assert_eq!(chat(), credential("own_key", true, null.clone(), true));

        set_choice(claude, Choice::Subscription).unwrap();
        assert_eq!(chat(), credential("own_key", true, null.clone(), true));
        assert_eq!(workflows(), runs("missing", "subscription", null.clone()));

        // Locked: a chat still running on a key gives no hint of it, though
        // its stamp has one, and a run is refused whatever the choice.
        server
            .vault()
            .set("backends/claude", b"sk-ant-FAKE-stamp-key-1234")
            .unwrap();
        set_choice(claude, Choice::OwnKey).unwrap();
        launch();
        assert_eq!(chat(), credential("own_key", true, json!("1234"), true));
        set_choice(claude, Choice::Subscription).unwrap();
        crate::vault::Vault::at(home.path())
            .change_password("root", "pw", "new")
            .unwrap();
        assert_eq!(chat(), credential("own_key", true, null.clone(), true));
        assert_eq!(workflows(), runs("locked", "own_key", null.clone()));
        set_choice(claude, Choice::OwnKey).unwrap();
        assert_eq!(workflows(), runs("locked", "own_key", null.clone()));
        launch();
        assert_eq!(chat(), credential("own_key", false, null.clone(), true));

        // The admin's key, chosen while there is none, then provided.
        crate::vault::Vault::at(home.path())
            .remove("backends/claude")
            .unwrap();
        set_choice(claude, Choice::Provided).unwrap();
        assert_eq!(workflows(), runs("missing", "provided", null.clone()));
        launch();
        assert_eq!(chat(), credential("provided", false, null.clone(), true));
        std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-FAKE-provided-9999");
        std::env::set_var(crate::provided::VAR, "ANTHROPIC_API_KEY");
        assert_eq!(workflows(), runs("ready", "provided", null.clone()));
        launch();
        assert_eq!(chat(), credential("provided", true, null.clone(), true));

        // The choice's own answer says it too, as the page shows that answer.
        let chosen = request_with(
            server.address(),
            "POST",
            "/v1/backends/claude/credential",
            &bearer,
            r#"{"choice": "provided"}"#,
        );
        assert!(
            chosen.contains(r#""workflows":{"last4":null,"source":"provided","state":"ready"}"#),
            "{chosen}"
        );

        // One an older build launched says nothing.
        client.kill_session(&session).unwrap();
        crate::tmux::tmux_command()
            .args(["new-session", "-d", "-s", &session, "sleep 60"])
            .output()
            .unwrap();
        assert_eq!(
            chat(),
            json!({"source": null, "available": false, "last4": null, "live": true})
        );
    }

    /// A WebSocket handshake for the terminal, with whatever Origin is given.
    fn terminal_handshake(address: SocketAddr, agent: &str, origin: Option<&str>) -> String {
        let mut stream = TcpStream::connect(address).expect("connect");
        let origin = origin
            .map(|value| format!("Origin: {value}\r\n"))
            .unwrap_or_default();
        write!(
            stream,
            "GET /v1/agents/{agent}/terminal HTTP/1.1\r\nHost: {address}\r\n\
             Upgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             {origin}\r\n"
        )
        .expect("request");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");
        let mut response = Vec::new();
        let _ = std::io::Read::read_to_end(&mut stream, &mut response);
        String::from_utf8_lossy(&response).into_owned()
    }

    #[test]
    fn the_assistant_has_a_terminal_of_its_own() {
        // Its session is `<base>ea-<id>`, not `<base><id>-<name>`, so no agent
        // name can reach it however the route is spelled.
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let prefix = Config::default().dashboard.session_prefix;
        let session = crate::ea::ea_manager_session(0, &prefix);
        let agent_shaped = format!("{}ea-0", crate::ea::ea_prefix(0, &prefix));
        assert_ne!(
            session, agent_shaped,
            "if these matched, the agent route would already reach it"
        );

        let tmux = |args: &[&str]| {
            let _ = crate::tmux::tmux_command().args(args).output();
        };
        tmux(&["kill-session", "-t", &format!("={session}")]);
        tmux(&[
            "new-session",
            "-d",
            "-s",
            &session,
            "-x",
            "90",
            "-y",
            "26",
            "sh",
        ]);

        let server = test_server();
        let expected_rows = crate::terminal::window_size(&session)
            .unwrap()
            .client_rows();
        let url = format!("ws://{}/v1/agent/terminal", server.address());
        let (mut socket, _) = tungstenite::connect(&url).expect("assistant terminal connects");
        let size: Value = serde_json::from_str(
            &socket
                .read()
                .expect("size frame")
                .into_text()
                .expect("text"),
        )
        .expect("json");

        tmux(&["kill-session", "-t", &format!("={session}")]);
        assert_eq!(size["cols"], json!(90));
        assert_eq!(size["rows"], json!(expected_rows));
    }

    #[test]
    fn a_terminal_says_when_its_session_ends() {
        // A sign-in's session ends when its command does; the page waiting on
        // it learns so from the close, not by polling.
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let prefix = crate::ea::ea_prefix(0, &Config::default().dashboard.session_prefix);
        let session = format!("{prefix}wsended");
        let tmux = |args: &[&str]| {
            let _ = crate::tmux::tmux_command().args(args).output();
        };
        tmux(&["kill-session", "-t", &format!("={session}")]);
        tmux(&[
            "new-session",
            "-d",
            "-s",
            &session,
            "-x",
            "80",
            "-y",
            "24",
            "sh",
        ]);

        let server = test_server();
        let url = format!("ws://{}/v1/agents/wsended/terminal", server.address());
        let (mut socket, _) = tungstenite::connect(&url).expect("terminal connects");
        socket.read().expect("size frame");
        if let tungstenite::stream::MaybeTlsStream::Plain(stream) = socket.get_ref() {
            stream
                .set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
        }
        tmux(&["kill-session", "-t", &format!("={session}")]);
        let deadline = Instant::now() + Duration::from_secs(10);
        let close = loop {
            assert!(
                Instant::now() < deadline,
                "no close after the session ended"
            );
            match socket.read() {
                Ok(tungstenite::Message::Close(frame)) => break frame,
                Ok(_) => {}
                Err(tungstenite::Error::Io(error))
                    if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => panic!("socket failed before closing: {error}"),
            }
        };
        let close = close.expect("a close frame says why");
        assert_eq!(
            close.code,
            tungstenite::protocol::frame::coding::CloseCode::Normal
        );
        assert_eq!(close.reason, "ended");
    }

    #[test]
    fn a_sign_in_session_is_reused_only_for_the_same_action() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let prefix = crate::ea::ea_prefix(0, &Config::default().dashboard.session_prefix);
        let client = TmuxClient::new(prefix.clone());
        let session = format!("{prefix}signinaction");
        let _ = client.kill_session(&session);
        let pid = || client.get_pane_pid(&session).unwrap();
        let claude = crate::backend::by_name("claude").unwrap();

        sign_in_session(&client, &session, claude, "connect --replace", "sleep 30").unwrap();
        let replacing = pid();
        // The page reopened: the same sign-in, still under way.
        sign_in_session(&client, &session, claude, "connect --replace", "sleep 30").unwrap();
        assert_eq!(pid(), replacing);
        // Closed midway, then a disconnect: that one runs instead.
        sign_in_session(&client, &session, claude, "disconnect", "sleep 30").unwrap();
        let disconnecting = pid();
        assert_ne!(disconnecting, replacing);
        assert_eq!(
            client.session_env(&session, SIGN_IN_ACTION_VAR).as_deref(),
            Some("disconnect")
        );
        let _ = client.kill_session(&session);
    }

    #[test]
    fn agents_blocked_on_a_prompt_are_listed_with_its_screen() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let server = test_server();
        let prefix = crate::ea::ea_prefix(0, &Config::default().dashboard.session_prefix);
        let client = TmuxClient::new(prefix.clone());
        let blocked = format!("{prefix}promptwaits-{}", std::process::id());
        let working = format!("{prefix}promptworks-{}", std::process::id());
        for session in [&blocked, &working] {
            client.new_session(session, "sleep 30", None).unwrap();
        }
        client
            .set_blocked_on_prompt(&blocked, Some("Update now?\n❯ 1. Yes\n  2. No"))
            .unwrap();

        let response = request(server.address(), "GET", "/v1/agents/blocked", None);
        for session in [&blocked, &working] {
            let _ = client.kill_session(session);
        }

        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let body: Value = serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let agents = body["agents"].as_array().unwrap();
        let name = blocked.strip_prefix(&prefix).unwrap();
        assert!(
            agents.contains(&json!({"agent": name, "prompt": "Update now?\n❯ 1. Yes\n  2. No"}))
        );
        let working = working.strip_prefix(&prefix).unwrap();
        assert!(
            !agents.iter().any(|agent| agent["agent"] == working),
            "{body}"
        );
    }

    /// Mission Control's × clears what OMAR holds, not only what one page
    /// shows: the hook's mark, and a launch still unconfirmed.
    #[test]
    fn dismissing_a_blocked_agent_clears_its_mark_for_everyone() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        // A prefix of its own, so its assistant is no other test's.
        let mut config = Config::default();
        config.dashboard.session_prefix = format!("omar-dismiss-{}-", std::process::id());
        let omar_dir = std::env::temp_dir().join(format!("omar-serve-test-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&omar_dir).unwrap();
        let server = Serve::start("127.0.0.1:0".parse().unwrap(), &config, &omar_dir, 0).unwrap();
        let base = &config.dashboard.session_prefix;
        let prefix = crate::ea::ea_prefix(0, base);
        let client = TmuxClient::new(prefix.clone());
        let session = format!("{prefix}worker");
        let assistant = crate::ea::ea_manager_session(0, base);
        for session in [&session, &assistant] {
            client.new_session(session, "sleep 30", None).unwrap();
            client
                .set_waiting_mark(session, Some("Do you want to proceed?"))
                .unwrap();
            crate::tmux::tmux_command()
                .args(["set-option", "-t", session, "@omar_launch_since", "1"])
                .output()
                .unwrap();
        }

        let dismiss = |body: &str| {
            request(
                server.address(),
                "POST",
                "/v1/agents/blocked/dismiss",
                Some(body),
            )
        };
        let marks = |session: &str| (client.waiting_mark(session), client.launch_since(session));
        let unknown = dismiss(r#"{"agent":"nobody-here"}"#);
        let worker = dismiss(r#"{"agent":"worker"}"#);
        let after_worker = (marks(&session), marks(&assistant));
        let assistant_dismissed = dismiss(r#"{"agent":null}"#);
        let after_assistant = marks(&assistant);
        for session in [&session, &assistant] {
            let _ = client.kill_session(session);
        }

        assert!(unknown.starts_with("HTTP/1.1 404"), "{unknown}");
        assert!(worker.starts_with("HTTP/1.1 200"), "{worker}");
        // Each its own: the assistant's holds until it is dismissed.
        assert_eq!(
            after_worker,
            (
                (None, None),
                (Some("Do you want to proceed?".into()), Some(1))
            )
        );
        assert!(
            assistant_dismissed.starts_with("HTTP/1.1 200"),
            "{assistant_dismissed}"
        );
        assert_eq!(after_assistant, (None, None));
    }

    #[test]
    fn agents_lists_only_what_this_chats_omar_agent_spawned() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            eprintln!("skipping: tmux is not installed");
            return;
        }
        let server = test_server();
        let omar_dir = server.context.omar_dir.clone();
        let base = Config::default().dashboard.session_prefix;
        let ours = crate::ea::ea_prefix(0, &base);
        let theirs = crate::ea::ea_prefix(1, &base);
        let client = TmuxClient::new("");
        let pid = std::process::id();
        let spawned = format!("{ours}listed-{pid}");
        let run_agent = format!("{ours}flow_planner-{pid}");
        let other = format!("{theirs}elsewhere-{pid}");
        for session in [&spawned, &run_agent, &other] {
            client
                .new_session(session, "echo compiling crate; sleep 30", None)
                .unwrap();
        }
        let state = crate::ea::ea_state_dir(0, &omar_dir);
        let project = crate::projects::add_project_in(&state, "Bug fixes").unwrap();
        crate::memory::save_worker_task_in(&state, &spawned, "Fix the flaky test");
        crate::memory::save_agent_project_in(&state, &spawned, project);
        crate::supervision::register(
            &omar_dir,
            crate::supervision::Task {
                id: String::new(),
                ea_id: 0,
                agent: format!("listed-{pid}"),
                session: spawned.clone(),
                parent: "ea".into(),
                parent_task_id: None,
                project_id: project,
                assignment: "Fix the flaky test".into(),
                status: crate::supervision::Status::Completed,
                result: None,
                result_revision: 0,
                acknowledged: false,
                retired: false,
                held_until_ms: 0,
            },
        )
        .unwrap();
        // Another OMAR agent's worker, recorded in its own state.
        let elsewhere = crate::ea::ea_state_dir(1, &omar_dir);
        crate::memory::save_worker_task_in(&elsewhere, &other, "Not this chat's");
        thread::sleep(Duration::from_millis(300));

        let response = request(server.address(), "GET", "/v1/agents", None);
        for session in [&spawned, &run_agent, &other] {
            let _ = client.kill_session(session);
        }

        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let body: Value = serde_json::from_str(response.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        let agents = body["agents"].as_array().unwrap();
        assert_eq!(agents.len(), 1, "{body}");
        let agent = &agents[0];
        assert_eq!(agent["name"], format!("listed-{pid}"));
        assert_eq!(agent["task"], "Fix the flaky test");
        assert_eq!(agent["status"], "completed");
        assert_eq!(
            agent["project"],
            json!({"id": project, "name": "Bug fixes"})
        );
        assert_eq!(agent["parent"], Value::Null);
        assert_eq!(agent["last_output"], "compiling crate");
        assert!(agent["started"].as_i64().unwrap() > 0, "{body}");
        assert!(
            matches!(agent["health"].as_str(), Some("running" | "idle")),
            "{body}"
        );
    }

    #[test]
    fn a_terminal_refuses_an_origin_it_does_not_know() {
        // CORS never reaches a WebSocket: the browser opens the socket whatever
        // the server would have said about cross-origin reads, so a page the
        // operator merely visits could otherwise get a shell in their agent.
        let server = test_server();

        let refused = terminal_handshake(server.address(), "worker", Some("https://evil.example"));

        assert!(refused.starts_with("HTTP/1.1 403"), "{refused}");
        assert!(!refused.contains("101 Switching Protocols"), "{refused}");
    }

    #[test]
    fn a_terminal_for_an_agent_that_is_not_running_is_not_an_upgrade() {
        // The failure has to arrive before the upgrade, while the client can
        // still read an ordinary HTTP error.
        let server = test_server();

        let missing = terminal_handshake(server.address(), "nobody", Some("http://localhost:3000"));

        assert!(missing.starts_with("HTTP/1.1 404"), "{missing}");
    }

    #[test]
    fn a_terminal_without_an_upgrade_is_rejected() {
        let server = test_server();

        let plain = request(server.address(), "GET", "/v1/agents/worker/terminal", None);

        assert!(plain.starts_with("HTTP/1.1 400"), "{plain}");
        assert!(plain.contains("WebSocket"), "{plain}");
    }

    fn request(address: SocketAddr, method: &str, path: &str, body: Option<&str>) -> String {
        let mut stream = TcpStream::connect(address).expect("connect");
        let body = body.unwrap_or("");
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("request");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("response");
        response
    }
    /// One request with extra header lines (each ending in CRLF).
    fn request_with(
        address: SocketAddr,
        method: &str,
        path: &str,
        headers: &str,
        body: &str,
    ) -> String {
        let mut stream = TcpStream::connect(address).expect("connect");
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: {address}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("request");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("response");
        response
    }

    fn status(response: &str) -> u16 {
        response.split_whitespace().nth(1).unwrap().parse().unwrap()
    }

    #[test]
    fn once_root_has_a_password_the_api_needs_a_sign_in_or_the_local_token() {
        let server = test_server();
        let address = server.address();
        let home = server.workspaces.settings.omar_dir.clone();
        let get = |headers: &str| status(&request_with(address, "GET", "/v1/chats", headers, ""));
        // No password: as before, and the login screen says so.
        assert_eq!(get(""), 200);
        assert!(request(address, "GET", "/auth/me", None).contains(r#""password":false"#));

        crate::vault::Vault::at(&home).create("pw").unwrap();
        assert_eq!(get(""), 401);
        let me = request(address, "GET", "/auth/me", None);
        assert_eq!(status(&me), 401);
        // Signed out, it tells the name to sign in with, and nothing else.
        let user = crate::login::user();
        let body: Value = serde_json::from_str(me.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(body, json!({"error": "sign in", "user": user}));
        assert_eq!(status(&request(address, "GET", "/health", None)), 200);
        // The assistant's own endpoint checks its token, as before.
        let reply = json!({"token": "forged", "text": "hi"}).to_string();
        assert_eq!(
            status(&request(address, "POST", "/v1/agent/reply", Some(&reply))),
            403
        );

        // Local tools: the token in the session's directory.
        let token = crate::login::local_token(&home).unwrap();
        assert_eq!(
            get(&format!("Authorization: Bearer {}\r\n", token.as_str())),
            200
        );
        assert_eq!(get("Authorization: Bearer forged\r\n"), 401);

        // Browsers: sign in, from this page only.
        let login_as = |user: &str, origin: &str, password: &str| {
            request_with(
                address,
                "POST",
                "/auth/login",
                origin,
                &json!({"user": user, "password": password}).to_string(),
            )
        };
        let login = |origin: &str, password: &str| login_as(user, origin, password);
        let evil = "Origin: https://evil.example\r\n";
        assert_eq!(status(&login(evil, "pw")), 403);
        let own = format!("Origin: http://{address}\r\n");
        assert_eq!(status(&login(&own, "wrong")), 401);
        assert_eq!(status(&login_as("admin", &own, "pw")), 401);
        // `root` is not a name for another account.
        if user != "root" {
            assert_eq!(status(&login_as("root", &own, "pw")), 401);
        }
        let signed_in = login(&own, "pw");
        assert_eq!(status(&signed_in), 200, "{signed_in}");
        let name = format!("omar_login_{}", address.port());
        let cookie = signed_in
            .lines()
            .find_map(|line| line.strip_prefix(&format!("Set-Cookie: {name}=")))
            .and_then(|rest| rest.split(';').next())
            .expect("a login cookie")
            .to_string();
        assert!(signed_in.contains("HttpOnly; Secure; SameSite=Strict; Max-Age=1209600"));
        assert!(server.vault().is_unlocked(), "signing in unlocks the vault");
        let with_cookie = format!("Cookie: other=1; {name}={cookie}\r\n");
        assert_eq!(get(&with_cookie), 200);
        assert!(request_with(address, "GET", "/auth/me", &with_cookie, "")
            .contains(&format!(r#""user":"{user}""#)));
        // Another port's cookie (another session on this host) is not this one's.
        assert_eq!(get(&format!("Cookie: omar_login_1={cookie}\r\n")), 401);
        // Signing out ends it.
        let out = request_with(
            address,
            "POST",
            "/auth/logout",
            &format!("{with_cookie}{own}"),
            "",
        );
        assert!(out.contains(&format!("Set-Cookie: {name}=; ")), "{out}");
        assert_eq!(get(&with_cookie), 401);
    }

    /// Two browsers saving one new name: one is told it exists, so neither
    /// shows a value that was replaced.
    #[test]
    fn of_two_first_saves_at_once_one_is_refused() {
        let server = test_server();
        server.vault().create("pw").unwrap();
        let address = server.workspaces.address();
        let barrier = std::sync::Barrier::new(2);
        let save = |name: &str, value: &str| {
            let form = json!({"name": name, "value": value}).to_string();
            barrier.wait();
            let reply = crate::vault::web::handle(
                &server.workspaces.login,
                "POST",
                "",
                form.as_bytes(),
                Vec::new,
                &address,
                |_, _| panic!("no backend's key here"),
            );
            match reply {
                crate::vault::web::Reply::Json(status, _) => status,
                _ => panic!("no sign-in here"),
            }
        };
        for round in 0..10 {
            for name in [format!("webhooks/hook-{round}"), format!("app/key-{round}")] {
                let codes = thread::scope(|scope| {
                    let one = scope.spawn(|| save(&name, "one"));
                    let two = scope.spawn(|| save(&name, "two"));
                    [one.join().unwrap(), two.join().unwrap()]
                });
                let kept = server.vault().read(&[&name]).unwrap().remove(0).unwrap();
                match codes {
                    [200, 409] => assert_eq!(&kept[..], b"one", "{name}"),
                    [409, 200] => assert_eq!(&kept[..], b"two", "{name}"),
                    codes => panic!("{name}: {codes:?}"),
                }
            }
        }
    }

    #[test]
    fn the_secrets_api_takes_values_in_and_never_gives_them_back() {
        let server = test_server();
        let address = server.address();
        let home = server.workspaces.settings.omar_dir.clone();
        let own = format!("Origin: http://{address}\r\n");
        let values = [
            "sk_test_FAKE_first_value_1234",
            "sk_test_FAKE_rotated_value_9876",
            "sk-ant-FAKE-backend-key-5555",
        ];
        let mut responses = Vec::new();
        let mut call = |method: &str, path: &str, headers: &str, body: Value| {
            let body = if method == "GET" {
                String::new()
            } else {
                body.to_string()
            };
            let response = request_with(address, method, path, headers, &body);
            responses.push(response.clone());
            let json = response
                .split_once("\r\n\r\n")
                .and_then(|(_, body)| serde_json::from_str::<Value>(body).ok())
                .unwrap_or(Value::Null);
            (status(&response), json, response)
        };

        // No password: the page offers to set one; nothing can be stored yet.
        let (code, list, _) = call("GET", "/v1/secrets", "", Value::Null);
        assert_eq!(code, 200);
        assert_eq!(list["password"], false);
        assert_eq!(list["secrets"], json!([]));
        let add = |name: &str, value: &str, replace: bool| json!({"name": name, "value": value, "replace": replace});
        let (code, ..) = call(
            "POST",
            "/v1/secrets",
            &own,
            add("stripe/api_key", values[0], false),
        );
        assert_eq!(code, 409);
        let evil = "Origin: https://evil.example\r\n";
        let (code, ..) = call(
            "POST",
            "/v1/secrets/password",
            evil,
            json!({"password": "pw"}),
        );
        assert_eq!(code, 403);
        assert!(!server.vault().has_password());

        // Setting it names the user, unlocks, and signs this browser in.
        let (code, set, raw) = call(
            "POST",
            "/v1/secrets/password",
            &own,
            json!({"password": "pw"}),
        );
        assert_eq!(code, 200, "{raw}");
        assert!(set["message"]
            .as_str()
            .unwrap()
            .contains(&format!("username {}", crate::login::user())));
        assert!(server.vault().is_unlocked());
        let name = format!("omar_login_{}", address.port());
        let cookie = raw
            .lines()
            .find_map(|line| line.strip_prefix(&format!("Set-Cookie: {name}=")))
            .and_then(|rest| rest.split(';').next())
            .expect("a login cookie")
            .to_string();
        let signed_in = format!("Cookie: {name}={cookie}\r\n{own}");
        let (code, ..) = call(
            "POST",
            "/v1/secrets/password",
            &signed_in,
            json!({"password": "x"}),
        );
        assert_eq!(code, 409, "only the first password is set here");

        // From now on the API needs the sign-in.
        let (code, ..) = call("GET", "/v1/secrets", "", Value::Null);
        assert_eq!(code, 401);
        let (code, ..) = call(
            "POST",
            "/v1/secrets",
            &own,
            add("stripe/api_key", values[0], false),
        );
        assert_eq!(code, 401);

        // Add, and the list shows only the last four.
        let (code, ..) = call(
            "POST",
            "/v1/secrets",
            &signed_in,
            add("stripe/api_key", values[0], false),
        );
        assert_eq!(code, 200);
        let (code, ..) = call(
            "POST",
            "/v1/secrets",
            &signed_in,
            add("stripe/api_key", values[1], false),
        );
        assert_eq!(code, 409, "adding never overwrites");
        let (_, list, _) = call("GET", "/v1/secrets", &signed_in, Value::Null);
        assert_eq!(list["unlocked"], true);
        let secret = &list["secrets"][0];
        assert_eq!(secret["name"], "stripe/api_key");
        assert_eq!(secret["last4"], "1234");
        assert!(secret["changed"].as_u64().is_some());
        assert_eq!(secret["managedBy"], Value::Null);
        assert_eq!(secret["workflows"], json!([]));

        // A saved workflow that reads it is named.
        {
            let mut history = server.workspaces.history.lock().unwrap();
            let id = history.active_id.clone();
            history
                .approve_workflow(
                    &id,
                    "Payments",
                    json!({"program": "team Payments[coder : Claude] {\n  env STRIPE_KEY(coder) = vault(\"stripe/api_key\")\n}"}),
                )
                .unwrap();
        }
        let (_, list, _) = call("GET", "/v1/secrets", &signed_in, Value::Null);
        assert_eq!(list["secrets"][0]["workflows"][0]["name"], "Payments");

        // Rotate replaces the value; it needs one to replace.
        let (code, ..) = call(
            "POST",
            "/v1/secrets",
            &signed_in,
            add("stripe/api_key", values[1], true),
        );
        assert_eq!(code, 200);
        let (code, ..) = call(
            "POST",
            "/v1/secrets",
            &signed_in,
            add("missing/key", values[1], true),
        );
        assert_eq!(code, 404);
        let (_, list, _) = call("GET", "/v1/secrets", &signed_in, Value::Null);
        assert_eq!(list["secrets"][0]["last4"], "9876");
        assert_eq!(
            server.vault().read(&["stripe/api_key"]).unwrap()[0]
                .as_deref()
                .map(Vec::as_slice),
            Some(values[1].as_bytes())
        );

        // OMAR's own entries are not this page's to change; a backend's key
        // goes through its own route, to the name the runtime reads.
        for name in ["backends/claude", "slack/bot_token", "omar/login/root"] {
            let (code, ..) = call(
                "POST",
                "/v1/secrets",
                &signed_in,
                add(name, values[2], false),
            );
            assert_eq!(code, 400, "{name}");
            let (code, ..) = call(
                "POST",
                "/v1/secrets/remove",
                &signed_in,
                json!({"name": name}),
            );
            assert_eq!(code, 400, "{name}");
        }
        // The test prompt, faked: only the key ending 5555 works.
        fn fake_check(_: &dyn crate::backend::Backend, key: &str) -> crate::backend::KeyCheck {
            if key.ends_with("5555") {
                crate::backend::KeyCheck::Works
            } else {
                crate::backend::KeyCheck::Failed("Invalid API key · Fix external API key".into())
            }
        }
        *server.workspaces.key_check.lock().unwrap() = fake_check;
        let backend = |backend: &str| json!({"backend": backend, "value": values[2]});
        let (code, ..) = call("POST", "/v1/secrets/backend", &signed_in, backend("pi"));
        assert_eq!(code, 400, "pi has no single key");
        // A typo fails its test prompt and is not kept.
        let (code, typo, _) = call(
            "POST",
            "/v1/secrets/backend",
            &signed_in,
            json!({"backend": "claude", "value": "sk-ant-FAKE-backend-key-555"}),
        );
        assert_eq!(code, 422);
        assert!(
            typo["error"].as_str().unwrap().contains("Invalid API key"),
            "{typo}"
        );
        assert!(!server
            .vault()
            .names()
            .unwrap()
            .contains(&"backends/claude".to_string()));
        let (code, saved, _) = call("POST", "/v1/secrets/backend", &signed_in, backend("claude"));
        assert_eq!(code, 200);
        assert_eq!(saved, json!({"saved": "backends/claude"}));
        let (_, list, _) = call("GET", "/v1/secrets", &signed_in, Value::Null);
        let stored = list["secrets"].as_array().unwrap();
        let claude = stored
            .iter()
            .find(|s| s["name"] == "backends/claude")
            .unwrap();
        assert_eq!(claude["managedBy"], "backends");
        assert_eq!(claude["last4"], "5555");
        assert!(list["backends"]
            .as_array()
            .unwrap()
            .contains(&json!({"backend": "claude", "var": "ANTHROPIC_API_KEY"})));
        let (code, ..) = call(
            "POST",
            "/v1/secrets/backend/remove",
            &signed_in,
            json!({"backend": "claude"}),
        );
        assert_eq!(code, 200);

        // Delete.
        let (code, ..) = call(
            "POST",
            "/v1/secrets/remove",
            &signed_in,
            json!({"name": "stripe/api_key"}),
        );
        assert_eq!(code, 200);
        let (code, ..) = call(
            "POST",
            "/v1/secrets/remove",
            &signed_in,
            json!({"name": "stripe/api_key"}),
        );
        assert_eq!(code, 404);
        let (_, list, _) = call("GET", "/v1/secrets", &signed_in, Value::Null);
        assert_eq!(list["secrets"], json!([]));

        // `omar passwd` signs the browser out and locks this daemon; a local
        // tool sees the lock, not a crash.
        call(
            "POST",
            "/v1/secrets",
            &signed_in,
            add("kept/key", values[0], false),
        );
        crate::vault::Vault::at(&home)
            .change_password("root", "pw", "new")
            .unwrap();
        let (code, ..) = call("GET", "/v1/secrets", &signed_in, Value::Null);
        assert_eq!(code, 401);
        let token = crate::login::local_token(&home).unwrap();
        let local = format!("Authorization: Bearer {}\r\n", token.as_str());
        let (code, list, _) = call("GET", "/v1/secrets", &local, Value::Null);
        assert_eq!(code, 200);
        assert_eq!(
            (list["password"].clone(), list["unlocked"].clone()),
            (json!(true), json!(false))
        );
        let (code, locked, _) = call(
            "POST",
            "/v1/secrets",
            &local,
            add("other/key", values[0], false),
        );
        assert_eq!((code, locked["locked"].clone()), (423, json!(true)));

        // A chat-scoped page reaches the same vault.
        let (code, list, _) = call("GET", "/chats/any/v1/secrets", &local, Value::Null);
        assert_eq!((code, list["password"].clone()), (200, json!(true)));

        // The read-only view never has them.
        assert!(view_refusal("GET", "/v1/secrets", false).is_some());

        for response in &responses {
            for value in values {
                assert!(!response.contains(value), "a value came back: {response}");
            }
        }
    }

    #[test]
    fn over_https_the_page_is_its_own_origin_and_sign_in_is_always_required() {
        let server = test_server();
        let dir = tempfile::tempdir().unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["omar.test".to_string()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        std::fs::write(dir.path().join("cert.pem"), cert.pem()).unwrap();
        std::fs::write(dir.path().join("key.pem"), key.serialize_pem()).unwrap();
        let https = server
            .serve_https(
                "127.0.0.1:0".parse().unwrap(),
                crate::tls::Source::SelfSigned {
                    host: "omar.test".into(),
                    dir: dir.path().into(),
                },
            )
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let config = std::sync::Arc::new(
            rustls::ClientConfig::builder_with_provider(crate::tls::provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_root_certificates(roots)
                .with_no_client_auth(),
        );
        let send = |method: &str, path: &str, headers: &str, body: &str| {
            let connection =
                rustls::ClientConnection::new(config.clone(), "omar.test".try_into().unwrap())
                    .unwrap();
            let mut tls = rustls::StreamOwned::new(connection, TcpStream::connect(https).unwrap());
            write!(
                tls,
                "{method} {path} HTTP/1.1\r\nHost: omar.test\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
            let mut response = String::new();
            let _ = tls.read_to_string(&mut response);
            status(&response)
        };
        // No password yet, but served beyond loopback: nothing without one.
        assert_eq!(send("GET", "/v1/chats", "", ""), 401);
        assert_eq!(send("GET", "/health", "", ""), 200);
        crate::vault::Vault::at(&server.workspaces.settings.omar_dir)
            .create("pw")
            .unwrap();
        let body = json!({"user": crate::login::user(), "password": "pw"}).to_string();
        assert_eq!(
            send(
                "POST",
                "/auth/login",
                "Origin: https://evil.example\r\n",
                &body
            ),
            403
        );
        assert_eq!(
            send("POST", "/auth/login", "Origin: http://omar.test\r\n", &body),
            403
        );
        assert_eq!(
            send(
                "POST",
                "/auth/login",
                "Origin: https://omar.test\r\n",
                &body
            ),
            200
        );
    }

    /// One request over a Unix socket, as a proxy in front would relay it.
    fn unix_request(socket: &Path, method: &str, path: &str, headers: &str, body: &str) -> String {
        let mut stream = std::os::unix::net::UnixStream::connect(socket).expect("connect");
        write!(
            stream,
            "{method} {path} HTTP/1.1\r\nHost: omar.example.com\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .expect("request");
        let mut response = String::new();
        stream.read_to_string(&mut response).expect("response");
        response
    }

    #[test]
    fn on_a_unix_socket_sign_in_is_always_required_and_the_page_is_its_https_origin() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let server = test_server();
        // Not in the shared temp directory: no ancestor may be sticky.
        let dir = tempfile::tempdir_in(concat!(env!("CARGO_MANIFEST_DIR"), "/target")).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = dir.path().join("mc.sock");
        let socket = server.serve_unix(&path, None).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o777, 0o660);
        let send = |method: &str, route: &str, headers: &str, body: &str| {
            status(&unix_request(&path, method, route, headers, body))
        };
        // No password: still nothing without a sign-in, but the page and
        // its login screen load.
        assert_eq!(send("GET", "/v1/chats", "", ""), 401);
        assert_eq!(send("GET", "/health", "", ""), 200);
        assert_eq!(send("GET", "/auth/me", "", ""), 401);
        // The loopback listener, which this Unix user's tools use, too.
        assert_eq!(
            status(&request(server.address(), "GET", "/v1/chats", None)),
            401
        );
        let token = crate::login::local_token(&server.workspaces.settings.omar_dir).unwrap();
        let bearer = format!("Authorization: Bearer {}\r\n", token.as_str());
        assert_eq!(send("GET", "/v1/chats", &bearer, ""), 200);

        crate::vault::Vault::at(&server.workspaces.settings.omar_dir)
            .create("pw")
            .unwrap();
        let body = json!({"user": crate::login::user(), "password": "pw"}).to_string();
        // The proxy serves https://<Host>: a page anywhere else, or the
        // same host over plain HTTP, is another origin.
        let evil = "Origin: https://evil.example\r\n";
        assert_eq!(send("POST", "/auth/login", evil, &body), 403);
        let plain = "Origin: http://omar.example.com\r\n";
        assert_eq!(send("POST", "/auth/login", plain, &body), 403);
        let own = "Origin: https://omar.example.com\r\n";
        let signed_in = unix_request(&path, "POST", "/auth/login", own, &body);
        assert_eq!(status(&signed_in), 200, "{signed_in}");
        let name = format!("omar_login_{}", server.address().port());
        let cookie = signed_in
            .lines()
            .find_map(|line| line.strip_prefix(&format!("Set-Cookie: {name}=")))
            .and_then(|rest| rest.split(';').next())
            .expect("a login cookie")
            .to_string();
        let with_cookie = format!("Cookie: {name}={cookie}\r\n");
        assert_eq!(send("GET", "/v1/chats", &with_cookie, ""), 200);
        // Signed in, an origin-checked POST from another site is refused.
        let forged = format!("{with_cookie}{evil}");
        assert_eq!(send("POST", "/v1/secrets/root", &forged, "{}"), 403);
        drop(socket);
        assert!(!path.exists(), "the socket goes with its guard");
    }

    #[test]
    fn a_policy_that_requires_a_password_asks_for_a_sign_in_even_without_one() {
        let server = test_server();
        let address = server.address();
        assert_eq!(status(&request(address, "GET", "/v1/chats", None)), 200);
        server.manage(crate::managed::Managed {
            require_password: true,
            ..Default::default()
        });
        assert_eq!(status(&request(address, "GET", "/v1/chats", None)), 401);
        let token = crate::login::local_token(&server.workspaces.settings.omar_dir).unwrap();
        let bearer = format!("Authorization: Bearer {}\r\n", token.as_str());
        assert_eq!(
            status(&request_with(address, "GET", "/v1/chats", &bearer, "")),
            200
        );
    }

    #[test]
    fn without_self_upgrade_the_upgrade_api_refuses_and_says_why() {
        let server = test_server();
        let address = server.address();
        server.manage(crate::managed::Managed {
            self_upgrade: false,
            ..Default::default()
        });
        let info = request(address, "GET", "/v1/upgrade", None);
        let body: Value = serde_json::from_str(info.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["refusal"], crate::managed::UPGRADE_REFUSAL);
        let refused = request(address, "POST", "/v1/upgrade", Some(r#"{"target":"dev"}"#));
        assert_eq!(status(&refused), 403);
        assert!(
            refused.contains(crate::managed::UPGRADE_REFUSAL),
            "{refused}"
        );
    }

    #[test]
    fn the_administrators_notice_is_served_before_sign_in() {
        let server = test_server();
        let address = server.address();
        let notice = |response: String| -> Value {
            assert_eq!(status(&response), 200, "{response}");
            serde_json::from_str::<Value>(response.split_once("\r\n\r\n").unwrap().1).unwrap()
                ["notice"]
                .clone()
        };
        assert_eq!(
            notice(request(address, "GET", "/auth/notice", None)),
            Value::Null
        );
        server.manage(crate::managed::Managed {
            require_password: true,
            notice: Some("The administrator of this server can read your chats.".into()),
            ..Default::default()
        });
        assert_eq!(status(&request(address, "GET", "/v1/chats", None)), 401);
        assert_eq!(
            notice(request(address, "GET", "/auth/notice", None)),
            "The administrator of this server can read your chats."
        );
    }

    #[test]
    fn recent_activity_includes_run_and_resume_times_without_polling_changes() {
        let server = test_server();
        let mut summary = server.context.history.lock().unwrap().active().summary();
        summary.updated_at = 10;
        let mut run = record("Sample", RunStatus::Running);
        run.started_at = 20;
        run.activity_at = 30_000;
        summary.run = Some(run);
        update_recency(&mut summary);
        assert_eq!(summary.updated_at, 30_000);
        update_recency(&mut summary);
        assert_eq!(summary.updated_at, 30_000);
        summary.run.as_mut().unwrap().activity_at = 40_000;
        update_recency(&mut summary);
        assert_eq!(summary.updated_at, 40_000);
    }
}
