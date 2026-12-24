//! Everything OMAR knows about an agent backend, in one place.
//!
//! Each backend implements [`Backend`] (how it launches, in its own file or
//! folder here). The rest of the tree reaches a backend only through the
//! registry here: it asks for one by name or detects one from a command
//! line, and never names one itself. Adding a backend is one variant of
//! [`Kind`], its module, and one entry in [`ALL`].
//!
//! A backend OMAR drives through its machine protocol also has a
//! [`driver::Driver`] (`<backend>/driver.rs`, ACP's in `acp/`) that the
//! protocol runner ([`runner`]) runs turns through, and a mapper
//! (`<backend>/events.rs`) from its stream into [`events::Event`]s.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Result};
use serde_json::Value;

use crate::manager::McpLaunchContext;
pub use connection::{Connection, KeyCheck};

pub(crate) mod acp;
pub(crate) mod antigravity;
pub(crate) mod claude;
pub(crate) mod codex;
pub(crate) mod connect;
pub(crate) mod connection;
pub(crate) mod cursor;
pub(crate) mod driver;
pub(crate) mod events;
pub(crate) mod jev;
pub(crate) mod managed;
pub(crate) mod opencode;
pub(crate) mod pi;
pub(crate) mod runner;
pub(crate) mod spool;
pub(crate) mod stub;
mod tool_line;
pub(crate) mod version;

/// How long to wait on a socket that has accepted the connection but is not
/// reading. A timeout reports failure; it never enables terminal-input delivery.
pub(crate) const WRITE_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a backend's MCP client waits on one omar tool call, seconds (a
/// day: never the binding bound). `omar_complete` runs the task's check, so
/// only the task's within(...) or the run timeout may cut it short.
pub(crate) const MCP_TOOL_TIMEOUT_SEC: u32 = 86400;

/// How a window's conversation is shown to be new.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Freshness {
    /// The launch opens the attempt's `native_session` id, and the worker
    /// must report exactly that one.
    Chosen,
    /// The backend mints the id. The runtime takes it only when it is
    /// non-empty, no earlier attempt of the deployment reported it, and
    /// [`Backend::prove_fresh`] holds.
    Reported,
}

impl Freshness {
    /// As `attempts.jsonl` records it.
    pub fn name(self) -> &'static str {
        match self {
            Freshness::Chosen => "chosen",
            Freshness::Reported => "reported",
        }
    }
}

/// A retryable pre-send condition: nothing has been sent, and the caller may
/// try again once the backend has come up.
#[derive(Debug)]
pub struct NotReady(pub &'static str);

impl std::fmt::Display for NotReady {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for NotReady {}

/// A launched session, as delivery needs to see it.
pub struct Target<'a> {
    /// The tmux session.
    pub name: &'a str,
    /// The pane's own process. The backend may be a child of it.
    pub pane_pid: u32,
    /// What launch recorded about how to reach the backend, if anything.
    pub stamp: Option<&'a str>,
}

/// Delivery through the transport a stamp names. The transports are shared:
/// which one a session has is decided at launch, not by its backend.
fn deliver_stamped(
    backend: &(impl Backend + ?Sized),
    target: &Target<'_>,
    stamp: &str,
    text: &str,
) -> Result<()> {
    use anyhow::Context;
    if let Some(socket) = managed::from_stamp(stamp) {
        // A pane that has exited takes its runner with it.
        if !socket.exists() {
            return Err(NotReady("the runner socket is gone").into());
        }
        return managed::deliver(&socket, text, false)
            .with_context(|| delivery_failed(target, "managed backend protocol"));
    }
    if let Some(path) = spool::from_stamp(stamp) {
        // A spool only works if the hook is draining it. If the oldest event
        // has been waiting too long it plainly is not.
        if spool::spool_is_stale(&path) {
            return Err(NotReady("the hook has stopped draining its spool").into());
        }
        anyhow::ensure!(
            backend.spool_wakes_idle(),
            "{} has a passive legacy hook channel; relaunch it as an OMAR protocol session to enable idle wake",
            target.name
        );
        return spool::append(&path, text).with_context(|| delivery_failed(target, "hook spool"));
    }
    if let Some(socket) = codex::from_stamp(stamp) {
        // A pane that has exited takes its app-server with it.
        if !socket.exists() {
            return Err(NotReady("the app-server socket is gone").into());
        }
        return match codex::deliver_via_app_server(&socket, text) {
            Err(error) if error.is::<NotReady>() => Err(error),
            result => result.with_context(|| delivery_failed(target, "codex app-server")),
        };
    }
    if let Some((port, session)) = opencode::from_stamp(stamp) {
        return opencode::deliver_over_http(port, &session, text)
            .with_context(|| delivery_failed(target, "opencode http api"));
    }
    backend.discover_and_deliver(target, text)
}

/// What asking an agent to stop its current turn came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Interrupt {
    /// The backend's own channel stopped the turn.
    Stopped,
    /// Press these keys in the pane: the backend's own interrupt key, which
    /// its screen showed while the turn ran.
    Keys(&'static str),
    /// No turn was running, so nothing was sent.
    Idle,
    /// The backend has no interrupt OMAR can send safely.
    Unsupported,
}

/// A terminal UI's interrupt key, only while its footer offers it, e.g.
/// Claude Code's "esc to interrupt". Read from the last lines, below the
/// transcript, where the same words in a message cannot reach.
pub(crate) fn key_while_offered(screen: &str, hint: &str, key: &'static str) -> Interrupt {
    let offered = screen
        .lines()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .take(6)
        .any(|line| line.contains(hint));
    if offered {
        Interrupt::Keys(key)
    } else {
        Interrupt::Idle
    }
}

/// Interrupt through the channel a stamp names, as [`deliver_stamped`] does.
fn interrupt_stamped(
    backend: &(impl Backend + ?Sized),
    target: &Target<'_>,
    stamp: &str,
    screen: &str,
) -> Result<Interrupt> {
    if let Some(socket) = codex::from_stamp(stamp) {
        return codex::interrupt_via_app_server(&socket);
    }
    if let Some((port, session)) = opencode::from_stamp(stamp) {
        return opencode::abort_over_http(port, &session);
    }
    // The protocol runner stops the turn through the backend's protocol.
    if let Some(socket) = managed::from_stamp(stamp) {
        return managed::interrupt(&socket);
    }
    // A hook spool only carries events in; the pane still runs the TUI.
    backend.discover_and_interrupt(target, screen)
}

/// The context every final delivery error carries.
pub(crate) fn delivery_failed(target: &Target<'_>, via: &str) -> String {
    format!(
        "delivery to {} via {via} failed; composer untouched",
        target.name
    )
}

/// What proves a launched pane is ready for its first message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Readiness {
    /// A side channel the launch provisioned; delivery waits on it.
    Channel,
    /// Banner text the TUI paints once its input widget is live.
    Banner(&'static [&'static str]),
    /// Nothing is known; a caller may wait for the pane to stop changing.
    Settle,
}

/// What a pane is launched with, beyond the command an operator gave.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PaneSetup {
    /// The line the pane runs.
    pub command: String,
    /// Environment the pane's shell starts with.
    pub env: Vec<(String, String)>,
    /// A window style to apply when the operator has not set one.
    pub window_style: Option<String>,
    /// A delivery stamp to record before the pane runs.
    pub stamp: Option<String>,
}

impl PaneSetup {
    /// These backends draw a TUI in a real tmux pane, even when their launcher
    /// has no terminal. Advertise RGB and take NO_COLOR from this launch, not
    /// from the environment a long-lived tmux server happened to inherit.
    pub(crate) fn interactive(command: &str) -> Self {
        let mut env = vec![("COLORTERM".into(), "truecolor".into())];
        let no_color = std::env::var_os("NO_COLOR");
        if let Some(value) = &no_color {
            env.push(("NO_COLOR".into(), value.to_string_lossy().into_owned()));
        }
        Self {
            // An empty value is still an opt-out for some backends. Unset a
            // stale server value only when the caller did not supply one.
            command: if no_color.is_none() {
                format!("unset NO_COLOR; {command}")
            } else {
                command.into()
            },
            env,
            ..Self::default()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Kind {
    Antigravity,
    Claude,
    Codex,
    Cursor,
    Opencode,
    Pi,
    Jev,
    Stub,
}

impl Kind {
    /// The canonical name, which is what goes on the wire and in a session's
    /// backend stamp.
    pub fn name(self) -> &'static str {
        of(self).aliases()[0]
    }
}

/// What a worker launch is made of. The manager assembles it; a backend
/// turns it into its own command line.
pub struct Launch<'a> {
    /// The operator's command, already passed through `normalize_command`.
    pub base_command: &'a str,
    pub prompt_file: &'a Path,
    pub substitutions: &'a [(&'a str, &'a str)],
    /// The prompt inlined as a shell expression, for backends that take it
    /// on the command line.
    pub shell_expr: &'a str,
    pub context: &'a McpLaunchContext,
}

/// A recognized startup dialog. Empty keys mean its options are still painting.
pub struct StartupGate {
    pub id: &'static str,
    pub keys: &'static [&'static str],
    pub confirms: bool,
}

/// A topology prompt evaluated directly by a backend, without a coding-agent pane.
/// Output types are the canonical types already resolved and checked by the VM.
/// A CLI's own sign-in: `program args`, attached to the operator's terminal.
pub struct Login {
    pub args: &'static [&'static str],
    /// Said before it starts, when the CLI does not say it itself.
    pub note: Option<&'static str>,
}

/// Where a CLI keeps its sign-in, for one whose login drops the old sign-in
/// as soon as it starts: a replace signs in under a fresh home named by `var`
/// first, and moves only `files` into `dir` once the new sign-in works.
pub struct SignInHome {
    pub var: &'static str,
    pub dir: PathBuf,
    pub files: &'static [&'static str],
}

pub struct TopologyInvocation<'a> {
    pub effects: &'a BTreeMap<String, String>,
    pub triggers: &'a BTreeMap<String, Value>,
    pub instructions: &'a str,
    /// The program's `within`. A backend that runs past it answers
    /// `DeadlineExpired`, and the program's handler or contract decides.
    pub deadline: Option<Duration>,
    /// The agent's `model`, when its program named one.
    pub model: Option<&'a str>,
    /// Set by an operator's hard stop: the request is abandoned, and what
    /// the backend started for it is killed.
    pub cancel: Option<&'a std::sync::atomic::AtomicBool>,
}

/// A topology-only backend's answer when the invocation's `within` passed:
/// what that means is the program's to decide, not the backend's.
#[derive(Debug)]
pub struct DeadlineExpired;

impl std::fmt::Display for DeadlineExpired {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the invocation's deadline passed")
    }
}
impl std::error::Error for DeadlineExpired {}

pub trait Backend: Send + Sync {
    /// This backend evaluates topology prompts directly and cannot run a chat assistant.
    fn topology_only(&self) -> bool {
        false
    }

    /// Only called for a topology-only backend. The VM validates returned writes
    /// against the invocation's effect contract and port types before publishing.
    fn invoke_topology(
        &self,
        _invocation: &TopologyInvocation<'_>,
    ) -> Result<BTreeMap<String, Value>> {
        bail!(
            "{} does not evaluate topology prompts directly",
            self.kind().name()
        )
    }

    /// Only freshly launched native TUIs may have their startup dialogs answered.
    fn has_startup_gates(&self) -> bool {
        false
    }
    fn startup_gate(&self, _screen: &str) -> Option<StartupGate> {
        None
    }

    /// Whether this backend's installed CLI, run as `program`, is signed in.
    fn connection(&self, _program: &str) -> Connection {
        Connection::unknown("no sign-in check for this backend")
    }
    /// The vendor's official installer, which `omar connect` runs.
    fn install_command(&self) -> Option<&'static str> {
        None
    }
    /// How `omar connect` has the installed CLI sign itself in. `headless`:
    /// no browser can open here, so prefer a code the operator types elsewhere.
    fn login(&self, _headless: bool) -> Option<Login> {
        None
    }
    /// Environment variables that sign the CLI in, which no sign-out clears.
    fn credential_vars(&self) -> &'static [&'static str] {
        &[]
    }
    /// How the connect picker has the CLI sign itself out.
    fn logout(&self) -> Option<Login> {
        None
    }
    /// Whether a pane line is the session's own report that its sign-in
    /// stopped working, so a turn waits on a login only the operator can
    /// redo. Never text the agent merely shows, such as a log it reads.
    fn signed_out_line(&self, _line: &str) -> bool {
        false
    }
    /// Whether this backend reports a lost sign-in on its pane at all.
    fn reports_signed_out(&self) -> bool {
        false
    }
    /// Set when the CLI's login signs it out before the new sign-in is made.
    fn sign_in_home(&self) -> Option<SignInHome> {
        None
    }
    /// The CLI's own headless run of `connection::CHECK_PROMPT` as `program`,
    /// which proves a sign-in works (`connection::check_sign_in`).
    fn sign_in_check(&self, _program: &str) -> Option<Vec<&'static str>> {
        None
    }
    /// The variable `connection::check_key` puts an API key in for the
    /// test prompt: the first of `credential_vars`, unless the headless run
    /// reads its key elsewhere.
    fn key_check_var(&self) -> Option<&'static str> {
        self.credential_vars().first().copied()
    }

    fn kind(&self) -> Kind;
    /// Names an operator may type. The first is canonical.
    fn aliases(&self) -> &'static [&'static str];
    /// Executable basenames, as a pane reports the process it runs.
    fn executables(&self) -> &'static [&'static str];
    /// The command `omar -a <name>` runs.
    fn default_command(&self) -> &'static str;
    /// The CLI releases OMAR supports and is tested with, which CI pins.
    fn tested(&self) -> Option<version::Tested> {
        None
    }
    /// Startup banner text, for launch diagnostics only. Delivery waits for
    /// the backend's channel and never types into the widget these describe.
    fn readiness_markers(&self) -> &'static [&'static str] {
        &[]
    }
    /// Whether a launch with no startup dialog on screen has finished
    /// starting: its banner by default.
    fn startup_finished(&self, screen: &str, _pane_pid: u32) -> bool {
        let markers = self.readiness_markers();
        !markers.is_empty() && markers.iter().all(|marker| screen.contains(marker))
    }
    /// Whether a launched terminal UI has finished starting, by a signal the
    /// backend gives besides its screen: `None` when it gives none. The
    /// prompt watch (`tmux::prompt`) reports a launch that has not, after a
    /// while, as waiting on someone. `Some(false)` also when a hook of OMAR's
    /// will say so, by clearing the launch (`tmux::prompt::hook_event`).
    fn launch_confirmed(&self, _target: &Target<'_>) -> Option<bool> {
        None
    }
    /// How a caller learns that a launched pane can take work. A launch under
    /// OMAR's protocol runner has no banner: the runner's socket is the proof,
    /// and delivery waits on it. Otherwise the backend's banner, or nothing
    /// to wait for at all.
    fn readiness(&self, command: &str) -> Readiness {
        if managed::managed_launch_socket(command).is_some() {
            return Readiness::Channel;
        }
        match self.readiness_markers() {
            [] => Readiness::Settle,
            markers => Readiness::Banner(markers),
        }
    }
    /// Flags a command line must carry before this backend runs under OMAR.
    /// A line that already carries them, or that must not, comes back as is.
    fn normalize_command(&self, command: &str) -> String {
        command.to_string()
    }
    /// Whether the agent prompt must ride in the first message because the
    /// backend has no way to take it at launch.
    fn takes_prompt_in_first_message(&self) -> bool {
        false
    }
    /// A worker's launch line.
    fn launch_command(&self, launch: &Launch<'_>) -> String;
    /// Launch-time pane setup: the line as it will run, environment, and a
    /// stamp to record before the pane exists. The line is unchanged by
    /// default.
    fn prepare_pane(&self, _session: &str, command: &str) -> Result<PaneSetup> {
        Ok(PaneSetup {
            command: command.to_string(),
            ..PaneSetup::default()
        })
    }
    /// Once the pane exists: wait for the side channel and say how to reach
    /// it. By default that is the runner's socket, when the line names one.
    fn provision(&self, _session: &str, command: &str) -> Result<Option<String>> {
        Ok(managed::stamp(command))
    }
    /// Hand `text` to the agent without touching its composer. `NotReady`
    /// means nothing was sent and the caller may try again; any other error
    /// is final, and never authorizes terminal input.
    ///
    /// A stamp recorded at launch names the transport, whatever the backend;
    /// a session launch recorded nothing about is the backend's to find.
    fn deliver(&self, target: &Target<'_>, text: &str) -> Result<()> {
        match target.stamp {
            Some(stamp) => deliver_stamped(self, target, stamp, text),
            None => self.discover_and_deliver(target, text),
        }
    }
    /// Delivery to a session whose launch recorded no transport: found from
    /// the process, or not at all.
    fn discover_and_deliver(&self, _target: &Target<'_>, _text: &str) -> Result<()> {
        Err(NotReady("no delivery channel").into())
    }
    /// Stop the agent's current turn, as Esc does in Claude Code. `screen` is
    /// what its pane shows now. Never sends anything when no turn runs.
    fn interrupt(&self, target: &Target<'_>, screen: &str) -> Result<Interrupt> {
        match target.stamp {
            Some(stamp) => interrupt_stamped(self, target, stamp, screen),
            None => self.discover_and_interrupt(target, screen),
        }
    }
    /// Interrupt a session whose stamp names no channel that can.
    fn discover_and_interrupt(&self, _target: &Target<'_>, _screen: &str) -> Result<Interrupt> {
        Ok(Interrupt::Unsupported)
    }
    /// Whether an event queued in a hook spool reaches an idle agent. A
    /// passive hook only runs once the agent is already working.
    fn spool_wakes_idle(&self) -> bool {
        true
    }
    /// The reply the backend's hook expects, carrying queued events, or
    /// `None` when the backend runs no hook of OMAR's.
    fn hook_reply(&self, _events: &[String]) -> Option<String> {
        None
    }
    /// Whether this hook invocation takes context at all.
    fn hook_takes_context(&self, _input: &serde_json::Value) -> bool {
        true
    }
    /// Whether this hook invocation should consume the spool.
    fn hook_consumes_spool(&self, _input: &serde_json::Value) -> bool {
        true
    }
    /// Native conversation currently displayed by this pane, if unambiguous.
    fn conversation_id(&self, _target: &Target<'_>) -> Option<String> {
        None
    }

    /// Best-effort: delete the native session of an ephemeral worker, just
    /// before its pane is killed. Errors are ignored.
    fn forget(&self, _target: &Target<'_>) {}

    /// Whether this backend can run an agent with a `per` lifetime: a launch whose
    /// topology context names an attempt opens a new native conversation,
    /// holding nothing from an earlier one, and `conversation_id` reports it
    /// once it is open. That report is what the runtime checks before it
    /// delivers anything, so a backend that cannot make it must say no here.
    /// A `topology_only` backend starts no worker and has no conversation; it
    /// may say yes only if no `invoke_topology` call carries anything from an
    /// earlier one.
    /// omarc's copy of this, `lang/Omar/Backends.lean`, is generated from it.
    fn fresh_conversation(&self) -> bool {
        false
    }

    /// The words that make this backend's worker run `model`, appended to its
    /// command; `None` if it cannot be told one. omarc's copy of which
    /// backends can, `lang/Omar/Backends.lean`, is generated from this.
    fn model_flag(&self, _model: &str) -> Option<String> {
        None
    }

    /// A new attempt's `native_session`: the id its launch is told to open,
    /// in whatever form the backend takes one.
    fn new_conversation_id(&self) -> String {
        uuid::Uuid::new_v4().to_string()
    }

    /// How the runtime checks the conversation an attempt reports, when
    /// `fresh_conversation` is true. The default is the strict form: a
    /// backend that mints its own id fails it, closed, until it says so.
    fn freshness(&self) -> Freshness {
        Freshness::Chosen
    }

    /// Any proof beyond the id itself that the conversation `id`, which the
    /// worker in `target` reported, is new: checked after the id passes, and
    /// before anything is delivered. `since` is when the attempt began, before
    /// its worker was launched. An error refuses the attempt.
    fn prove_fresh(
        &self,
        _target: &Target<'_>,
        _id: &str,
        _since: std::time::SystemTime,
    ) -> Result<()> {
        Ok(())
    }

    /// An OMAR agent's launch line, when it differs from a worker's.
    /// `prompt_file` holds the prompt with its placeholders intact and
    /// `prompt` is the same text with them resolved; a backend that takes the
    /// prompt by file writes the resolved text there. `None` means launch it
    /// as a worker with the prompt inlined.
    fn ea_launch_command(
        &self,
        _base_command: &str,
        _prompt_file: &Path,
        _prompt: &str,
        _context: &McpLaunchContext,
    ) -> Option<String> {
        None
    }
}

/// A worker (or topology agent) leaves no native session behind, unless the
/// operator sets `OMAR_PERSIST_WORKER_SESSIONS=1`. Backends with no
/// `ea_launch_command` launch the OMAR agent through the worker path, so the OMAR agent is
/// excluded here.
pub(crate) fn ephemeral_worker(context: &McpLaunchContext) -> bool {
    (context.agent_name.is_some() || context.topology.is_some()) && !persist_worker_sessions()
}

fn persist_worker_sessions() -> bool {
    std::env::var("OMAR_PERSIST_WORKER_SESSIONS").is_ok_and(|v| v == "1")
}

/// Kill a worker's tmux session (and its process tree when `tree`), after
/// deleting its native session. The one teardown for every worker; never call
/// it for an OMAR agent's manager session.
pub(crate) fn kill_worker(
    client: &crate::tmux::TmuxClient,
    session: &str,
    tree: bool,
) -> anyhow::Result<()> {
    forget_worker(client, session);
    if tree {
        client.kill_session_tree(session)
    } else {
        client.kill_session(session)
    }
}

/// Delete a worker's native session before its tmux session is killed.
fn forget_worker(client: &crate::tmux::TmuxClient, session: &str) {
    if persist_worker_sessions() {
        return;
    }
    let (Some(name), Ok(pane_pid)) = (
        client.session_backend(session),
        client.get_pane_pid(session),
    ) else {
        return;
    };
    let stamp = client.session_delivery(session);
    if let Some(backend) = by_name(&name) {
        backend.forget(&Target {
            name: session,
            pane_pid,
            stamp: stamp.as_deref(),
        });
    }
}

/// Whether a workflow (topology) agent on `kind` runs under OMAR's protocol
/// runner, through the backend's machine protocol, rather than in its
/// terminal UI. `OMAR_TUI_WORKFLOW_AGENTS` names backends (comma-separated)
/// kept on the terminal path, the fallback until a driver has proven itself.
pub(crate) fn protocol_workflow_agents(kind: Kind) -> bool {
    !kept_on_tui("OMAR_TUI_WORKFLOW_AGENTS", kind)
}

/// Whether an agent with `context` on `kind` runs under OMAR's protocol
/// runner: every agent does (the OMAR agent, the agents it spawns, workflow
/// agents), unless a fallback keeps its backend in the terminal UI.
/// `OMAR_TUI_AGENTS` (comma-separated backends, or `all`) is that fallback
/// for the OMAR agent and the agents it spawns, kept for one release;
/// workflow agents keep `OMAR_TUI_WORKFLOW_AGENTS`.
pub(crate) fn protocol_agents(kind: Kind, context: &McpLaunchContext) -> bool {
    if context.topology.is_some() {
        return protocol_workflow_agents(kind);
    }
    #[cfg(test)]
    if TUI_FOR_TEST.get()
        || TUI_DIRS_FOR_TEST
            .lock()
            .unwrap()
            .contains(&context.omar_dir)
    {
        return false;
    }
    !kept_on_tui("OMAR_TUI_AGENTS", kind)
}

/// State directories whose agents launch with the fallback, for a test
/// whose launches happen on threads it does not own.
#[cfg(test)]
pub(crate) static TUI_DIRS_FOR_TEST: std::sync::Mutex<Vec<std::path::PathBuf>> =
    std::sync::Mutex::new(Vec::new());

#[cfg(test)]
thread_local! {
    static TUI_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// While held, this thread launches as with `OMAR_TUI_AGENTS=all`: for
/// tests of the terminal-UI fallback.
#[cfg(test)]
pub(crate) struct TuiForTest;

#[cfg(test)]
impl TuiForTest {
    pub(crate) fn new() -> Self {
        TUI_FOR_TEST.set(true);
        TuiForTest
    }
}

#[cfg(test)]
impl Drop for TuiForTest {
    fn drop(&mut self) {
        TUI_FOR_TEST.set(false);
    }
}

fn kept_on_tui(variable: &str, kind: Kind) -> bool {
    std::env::var(variable).is_ok_and(|kept| {
        kept.split(',').any(|name| {
            let name = name.trim();
            name.eq_ignore_ascii_case("all") || by_name(name).is_some_and(|b| b.kind() == kind)
        })
    })
}

/// A launch line that only says why the protocol launch could not be built,
/// and fails, so the pane shows the reason.
pub(crate) fn launch_failed(error: &anyhow::Error) -> String {
    format!(
        "printf '%s\n' {} >&2; exit 1",
        crate::manager::shell_single_quote(&format!("OMAR protocol launch failed: {error:#}"))
    )
}

/// Native IDs are scoped to both the OMAR agent (one per chat) and backend. Never use
/// a backend's global "last session", which may belong to another window.
pub(crate) fn saved_conversation(context: &McpLaunchContext, backend: &str) -> Option<String> {
    if context.serve.is_none() || context.agent_name.is_some() || context.topology.is_some() {
        return None;
    }
    std::fs::read_to_string(conversation_path(&context.omar_dir, context.ea_id, backend))
        .ok()
        .filter(|id| !id.trim().is_empty())
}

pub(crate) fn conversation_path(
    root: &Path,
    ea_id: crate::ea::EaId,
    backend: &str,
) -> std::path::PathBuf {
    crate::ea::ea_state_dir(ea_id, root).join(format!("native-{backend}-session"))
}

pub(crate) fn remember_conversation(
    context: &McpLaunchContext,
    backend: &str,
    id: &str,
) -> Result<()> {
    if context.serve.is_some() && context.agent_name.is_none() && context.topology.is_none() {
        crate::manager::write_private_file(
            &conversation_path(&context.omar_dir, context.ea_id, backend),
            id.as_bytes(),
        )?;
    }
    Ok(())
}

pub const ALL: [&dyn Backend; 8] = [
    &claude::Claude,
    &codex::Codex,
    &cursor::Cursor,
    &opencode::Opencode,
    &pi::Pi,
    &antigravity::Antigravity,
    &jev::Jev,
    &stub::Stub,
];

/// Backends an operator can run an assistant on.
///
/// Stub and Jev are deliberately absent: neither is a conversational assistant.
pub const ASSISTANT: [Kind; 6] = [
    Kind::Claude,
    Kind::Codex,
    Kind::Cursor,
    Kind::Opencode,
    Kind::Pi,
    Kind::Antigravity,
];

/// The backends an agent with a `per` lifetime may name, as an error lists them.
pub fn fresh_conversation_backends() -> Vec<&'static str> {
    ALL.iter()
        .filter(|backend| backend.fresh_conversation())
        .map(|backend| backend.kind().name())
        .collect()
}

/// The backends an agent may give a model, as an error lists them.
pub fn model_backends() -> Vec<&'static str> {
    ALL.iter()
        .filter(|backend| backend.model_flag("m").is_some())
        .map(|backend| backend.kind().name())
        .collect()
}

pub fn of(kind: Kind) -> &'static dyn Backend {
    ALL.into_iter()
        .find(|backend| backend.kind() == kind)
        .expect("every kind is registered")
}

pub fn assistant_names() -> [&'static str; 6] {
    ASSISTANT.map(Kind::name)
}

/// The backend an operator named, by any of its aliases.
pub fn by_name(name: &str) -> Option<&'static dyn Backend> {
    let name = name.trim().to_ascii_lowercase();
    ALL.into_iter()
        .find(|backend| backend.aliases().contains(&name.as_str()))
}

/// Like [`by_name`], with the error an operator reads.
pub fn resolve(name: &str) -> Result<&'static dyn Backend, String> {
    // Web has no launched process; direct topology backends are registered
    // but cannot supply a command for an OMAR agent or coding pane.
    let backend = by_name(name).ok_or_else(|| {
        format!(
            "Unknown backend '{}'. Supported: claude, codex, cursor, opencode, pi, agy, stub, web; topology-only: jev",
            name
        )
    })?;
    if backend.topology_only() {
        return Err(format!(
            "{} is a topology-only backend; use it in an .omar team, not as a coding assistant",
            backend.kind().name()
        ));
    }
    Ok(backend)
}

/// The backend one token of a command line runs, if it is one of ours.
pub fn detect_token(token: &str) -> Option<&'static dyn Backend> {
    let token = token.trim_matches(|c| matches!(c, '"' | '\'' | '(' | ')' | '[' | ']'));
    let executable = Path::new(token)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(token);
    ALL.into_iter()
        .find(|backend| backend.executables().contains(&executable))
}

/// Read a literal shell word without evaluating it. Retain byte offsets so
/// runtime flags can be inserted after a quoted executable path. Stop at shell
/// operators or expansions: guessing through those can modify another program.
fn command_word(command: &str, offset: &mut usize) -> Option<String> {
    let mut chars = command[*offset..].char_indices().peekable();
    while chars
        .peek()
        .is_some_and(|(_, c)| c.is_whitespace() && *c != '\n')
    {
        chars.next();
    }
    let start = chars.peek()?.0;
    if chars.peek()?.1 == '#' {
        return None;
    }
    let mut word = String::new();
    let mut quote = None;
    let mut end = start;
    while let Some((index, c)) = chars.next() {
        if quote.is_none() && (c.is_whitespace() || ";|&()<>".contains(c)) {
            break;
        }
        end = index + c.len_utf8();
        match (quote, c) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (None, '\'' | '"') => quote = Some(c),
            (Some('\''), _) => word.push(c),
            (_, '$' | '`') => return None,
            (_, '\\') => {
                let (index, escaped) = chars.next()?;
                if quote == Some('"') && !matches!(escaped, '$' | '`' | '"' | '\\' | '\n') {
                    word.push('\\');
                }
                if escaped != '\n' {
                    word.push(escaped);
                }
                end = index + escaped.len_utf8();
            }
            _ => word.push(c),
        }
    }
    if quote.is_some() || end == start {
        return None;
    }
    *offset += end;
    Some(word)
}

fn is_environment_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    !name.is_empty()
        && name
            .chars()
            .enumerate()
            .all(|(i, c)| c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit()))
}

/// Only classify the executable, after literal assignments and supported
/// launch wrappers. Arguments and later pipeline/compound commands are never
/// searched for backend names.
pub(crate) fn executable(command: &str) -> Option<(Kind, usize)> {
    let mut offset = 0;
    let word = program_word(command, &mut offset)?;
    if Path::new(&word).file_name()?.to_str()? == "omar" {
        return (command_word(command, &mut offset)? == "stub-agent")
            .then_some((Kind::Stub, offset));
    }
    detect_token(&word).map(|backend| (backend.kind(), offset))
}

/// The backend CLI `command` runs when it is not installed: found in no
/// `PATH` directory, or, given as a path, not there. Looked up rather than
/// left to fail, so a missing CLI is reported before anything is launched.
/// Only a command that starts with a backend's CLI is judged: one that starts
/// with anything else (`cd dir && claude`, a wrapper script, the stub's
/// `omar`) is left to run as it is.
pub(crate) fn missing_program(command: &str) -> Option<String> {
    if !matches!(executable(command), Some((kind, _)) if kind != Kind::Stub) {
        return None;
    }
    let word = program_word(command, &mut 0)?;
    let path = match word.strip_prefix("~/") {
        Some(rest) => dirs::home_dir()?.join(rest),
        None => PathBuf::from(&word),
    };
    // A relative path is the launch directory's to resolve, not ours.
    if word.contains('/') && !path.is_absolute() {
        return None;
    }
    (!connection::installed(&path.to_string_lossy())).then_some(word)
}

/// Why `command` cannot start when its backend CLI is not installed, and how
/// to fix that.
pub(crate) fn not_installed(command: &str) -> Option<String> {
    let program = missing_program(command)?;
    let name = detect(command)?.kind().name();
    Some(format!(
        "{program} is not installed (not found on PATH); install it with `omar connect {name}`, or pick another backend"
    ))
}

/// The program word of `command`, after literal assignments and supported
/// launch wrappers (`exec`, `command`, `env`).
fn program_word(command: &str, offset: &mut usize) -> Option<String> {
    let mut word;
    loop {
        let start = *offset;
        word = command_word(command, offset)?;
        if !is_environment_assignment(command[start..*offset].trim_start()) {
            break;
        }
    }
    if matches!(word.as_str(), "exec" | "command") {
        word = command_word(command, offset)?;
        if word == "--" {
            word = command_word(command, offset)?;
        }
    }
    if Path::new(&word).file_name()?.to_str()? == "env" {
        let mut options = true;
        loop {
            word = command_word(command, offset)?;
            match word.as_str() {
                "-i" | "--ignore-environment" if options => continue,
                "-u" | "--unset" | "-C" | "--chdir" if options => {
                    command_word(command, offset)?;
                    continue;
                }
                "--" if options => {
                    options = false;
                    continue;
                }
                _ if options && (word.starts_with("--unset=") || word.starts_with("--chdir=")) => {
                    continue
                }
                _ if is_environment_assignment(&word) => {
                    options = false;
                    continue;
                }
                _ if word.starts_with('-') => return None,
                _ => break,
            }
        }
    }
    Some(word)
}

pub fn detect(command: &str) -> Option<&'static dyn Backend> {
    executable(command).map(|(kind, _)| of(kind))
}

/// The canonical name of the backend a command line runs.
pub fn command_name(command: &str) -> Option<&'static str> {
    detect(command).map(|backend| backend.kind().name())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A CLI is looked up before launch, past assignments and wrappers, so a
    /// missing one is named instead of exiting at once.
    #[test]
    fn missing_program_names_a_cli_that_is_not_installed() {
        assert_eq!(
            missing_program("FOO=1 env -u BAR /nonexistent/claude --x").as_deref(),
            Some("/nonexistent/claude")
        );
        assert_eq!(
            missing_program("~/omar-no-such-dir/codex").as_deref(),
            Some("~/omar-no-such-dir/codex")
        );
        assert_eq!(
            not_installed("/nonexistent/claude --dangerously-skip-permissions").as_deref(),
            Some("/nonexistent/claude is not installed (not found on PATH); install it with `omar connect claude`, or pick another backend")
        );
        // Only a backend's CLI is judged: whatever else a command starts
        // with runs as before, a shell builtin, a wrapper or the stub.
        assert_eq!(missing_program("cd /nonexistent && claude"), None);
        assert_eq!(missing_program("omar-no-such-wrapper claude"), None);
        assert_eq!(missing_program("omar stub-agent"), None);
        // A relative path is resolved where it launches.
        assert_eq!(missing_program("./bin/claude"), None);
    }

    /// `lang/Omar/Backends.lean` as it should be: omarc's copy of which
    /// backends may run an agent with a `per` lifetime. Committed, not built:
    /// `lake build` must not need cargo.
    fn lean_backends() -> String {
        let rows: Vec<String> = ALL
            .iter()
            .filter(|backend| backend.fresh_conversation())
            .map(|backend| {
                let aliases: Vec<String> =
                    backend.aliases().iter().map(|a| format!("{a:?}")).collect();
                format!("  #[{}]", aliases.join(", "))
            })
            .collect();
        let models: Vec<String> = ALL
            .iter()
            .filter(|backend| backend.model_flag("m").is_some())
            .map(|backend| {
                let aliases: Vec<String> =
                    backend.aliases().iter().map(|a| format!("{a:?}")).collect();
                format!("  #[{}]", aliases.join(", "))
            })
            .collect();
        format!(
            "-- Generated from src/backend/mod.rs; do not edit. Regenerate with\n\
             --     UPDATE_BACKENDS=1 cargo test --bin omar the_lean_backends_are_current\n\
             \n\
             namespace Omar.Backends\n\
             \n\
             /-- The backends an agent with a `per` lifetime may name, each by its aliases,\n    \
             its name first: those whose `fresh_conversation` is true. -/\n\
             def freshConversation : Array (Array String) := #[\n{}\n]\n\
             \n\
             /-- The backends an agent may give a model, likewise: those whose\n    \
             `model_flag` is some. -/\n\
             def modelSelectable : Array (Array String) := #[\n{}\n]\n\
             \n\
             end Omar.Backends\n",
            rows.join(",\n"),
            models.join(",\n")
        )
    }

    /// The checked-in table is what the backends say, so omarc refuses
    /// a `per` lifetime exactly where the runtime would.
    #[test]
    fn the_lean_backends_are_current() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("lang/Omar/Backends.lean");
        let generated = lean_backends();
        if std::fs::read_to_string(&path).unwrap_or_default() == generated {
            return;
        }
        if std::env::var_os("UPDATE_BACKENDS").is_some() {
            std::fs::write(&path, &generated).expect("failed to write lang/Omar/Backends.lean");
            panic!("lang/Omar/Backends.lean was stale and has been rewritten; commit it");
        }
        panic!(
            "lang/Omar/Backends.lean is stale: a backend's fresh_conversation or aliases \
             changed and omarc's copy did not.\nRegenerate it with:\n\n    \
             UPDATE_BACKENDS=1 cargo test --bin omar the_lean_backends_are_current\n"
        );
    }

    #[test]
    fn interactive_backends_take_color_preferences_from_the_launcher_not_tmux() {
        let _lock = crate::test_env_lock();
        let original = std::env::var_os("NO_COLOR");
        // All three cases matter: no override, explicit opt-out, and an empty
        // value (which some backends also treat as an opt-out).
        for caller in [None, Some("1"), Some("")] {
            match caller {
                Some(value) => std::env::set_var("NO_COLOR", value),
                None => std::env::remove_var("NO_COLOR"),
            }
            let setups: Vec<_> = [Kind::Claude, Kind::Codex]
                .map(|kind| {
                    of(kind).prepare_pane(
                        "unused",
                        r#"printf '%s|%s' "$COLORTERM" "${NO_COLOR-unset}""#,
                    )
                })
                .into_iter()
                .collect();
            // Restore before asserting, including on a failed setup.
            match &original {
                Some(value) => std::env::set_var("NO_COLOR", value),
                None => std::env::remove_var("NO_COLOR"),
            }
            for setup in setups {
                let setup = setup.unwrap();
                let output = std::process::Command::new("sh")
                    .args(["-c", &setup.command])
                    .env("NO_COLOR", "stale-server-value")
                    .env("COLORTERM", "")
                    .envs(setup.env)
                    .output()
                    .unwrap();
                assert!(output.status.success());
                assert_eq!(
                    String::from_utf8(output.stdout).unwrap(),
                    format!("truecolor|{}", caller.unwrap_or("unset"))
                );
            }
        }
    }

    #[test]
    fn native_resume_is_scoped_to_chat_and_backend_and_preserves_worker_launches() {
        let dir = tempfile::tempdir().unwrap();
        let mut context = crate::manager::tests::test_mcp_context(dir.path());
        context.serve = Some(crate::manager::ServeMcpContext {
            endpoint: "127.0.0.1:7340".into(),
            token: "test".into(),
            main: false,
        });
        std::fs::create_dir_all(crate::ea::ea_state_dir(0, dir.path())).unwrap();
        remember_conversation(&context, "claude", "11111111-1111-4111-8111-111111111111").unwrap();
        remember_conversation(&context, "codex", "saved-codex").unwrap();
        // Under the runner, the saved conversation is the one it opens.
        for backend in ["claude", "codex"] {
            let (line, _) =
                crate::manager::build_ea_command(backend, 0, "test", dir.path(), &context);
            let config = line
                .split("--config-file ")
                .nth(1)
                .and_then(managed::unquote_single)
                .unwrap();
            let config: crate::backend::runner::Config =
                serde_json::from_slice(&std::fs::read(config).unwrap()).unwrap();
            let saved = if backend == "claude" {
                "11111111-1111-4111-8111-111111111111"
            } else {
                "saved-codex"
            };
            assert_eq!(config.initial_session.as_deref(), Some(saved), "{backend}");
        }
        // The terminal-UI fallback resumes it on the line.
        let _tui = TuiForTest::new();
        let (claude, _) =
            crate::manager::build_ea_command("claude", 0, "test", dir.path(), &context);
        assert!(claude.contains("--resume '11111111-1111-4111-8111-111111111111'"));
        assert!(claude.contains("||"));
        assert!(claude.contains("--session-id '11111111-1111-4111-8111-111111111111'"));
        let (codex, _) = crate::manager::build_ea_command("codex", 0, "test", dir.path(), &context);
        assert!(
            codex.contains(
                "codex resume 'saved-codex' -c check_for_update_on_startup=false --remote"
            ),
            "{codex}"
        );
        assert!(!codex.contains("codex resume 'saved-codex' --dangerously"));
        assert!(codex.contains("|| codex --dangerously-bypass-approvals-and-sandbox -c check_for_update_on_startup=false --remote"));
        let (managed, _) = crate::manager::build_ea_command(
            "codex --profile work",
            0,
            "test",
            dir.path(),
            &context,
        );
        assert!(
            managed.contains("backend-runner --backend codex"),
            "{managed}"
        );
        context.ea_id = 1;
        assert!(saved_conversation(&context, "claude").is_none());
        context.ea_id = 0;
        assert!(saved_conversation(&context, "cursor").is_none());
        context.agent_name = Some("worker".into());
        assert!(saved_conversation(&context, "claude").is_none());
        context.agent_name = None;
        context.serve = None;
        assert!(saved_conversation(&context, "claude").is_none());
    }

    #[test]
    fn managed_resume_passes_the_saved_native_id_to_the_new_runner() {
        let dir = tempfile::tempdir().unwrap();
        let mut context = crate::manager::tests::test_mcp_context(dir.path());
        context.serve = Some(crate::manager::ServeMcpContext {
            endpoint: "127.0.0.1:7340".into(),
            token: "test".into(),
            main: false,
        });
        std::fs::create_dir_all(crate::ea::ea_state_dir(0, dir.path())).unwrap();
        remember_conversation(&context, "cursor", "cursor-thread").unwrap();
        crate::manager::managed_agent_command(
            "cursor",
            "cursor agent --yolo",
            &dir.path().join("prompt"),
            &context,
            None,
        )
        .unwrap();
        let config = std::fs::read_dir(dir.path().join("mcp/ea-0"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| {
                path.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("protocol-")
            })
            .unwrap();
        let config: crate::backend::runner::Config =
            serde_json::from_slice(&std::fs::read(config).unwrap()).unwrap();
        assert_eq!(config.initial_session.as_deref(), Some("cursor-thread"));
    }

    #[test]
    fn every_kind_is_registered_once_under_its_canonical_name() {
        for kind in [
            Kind::Antigravity,
            Kind::Claude,
            Kind::Codex,
            Kind::Cursor,
            Kind::Opencode,
            Kind::Pi,
            Kind::Jev,
            Kind::Stub,
        ] {
            assert_eq!(of(kind).kind(), kind);
            assert_eq!(by_name(kind.name()).unwrap().kind(), kind);
            assert_eq!(
                ALL.iter().filter(|b| b.kind() == kind).count(),
                1,
                "{kind:?} registered more than once"
            );
        }
        assert_eq!(
            assistant_names(),
            ["claude", "codex", "cursor", "opencode", "pi", "agy"]
        );
    }

    #[test]
    fn jev_is_registered_for_direct_topology_calls_not_assistant_launches() {
        let backend = by_name("JeV").unwrap();
        assert!(resolve("jev").err().unwrap().contains("topology-only"));
        assert_eq!(backend.kind(), Kind::Jev);
        assert!(backend.topology_only());
        assert!(backend.executables().is_empty());
        assert!(!ASSISTANT.contains(&Kind::Jev));
        assert!(!resolve("Codex").unwrap().topology_only());
        assert!(!resolve("ClaudeCode").unwrap().topology_only());
    }

    #[test]
    fn names_resolve_by_alias_and_case() {
        assert_eq!(by_name("Claude-Code").unwrap().kind(), Kind::Claude);
        assert_eq!(by_name("claudecode").unwrap().kind(), Kind::Claude);
        assert_eq!(by_name(" antigravity ").unwrap().kind(), Kind::Antigravity);
        assert!(by_name("aider").is_none());
        assert!(resolve("aider --yes").is_err());
        assert!(resolve("custom-agent").is_err());
        assert_eq!(
            resolve("codex").unwrap().default_command(),
            "codex --dangerously-bypass-approvals-and-sandbox"
        );
        assert_eq!(
            resolve("claude").unwrap().default_command(),
            "claude --dangerously-skip-permissions"
        );
        assert_eq!(resolve("opencode").unwrap().default_command(), "opencode");
        assert_eq!(
            resolve("agy").unwrap().default_command(),
            "agy --dangerously-skip-permissions"
        );
        assert_eq!(
            resolve("stub").unwrap().default_command(),
            "omar stub-agent"
        );
    }

    #[test]
    fn detection_reads_the_executable_through_wrappers_and_paths() {
        assert_eq!(
            command_name("claude --dangerously-skip-permissions"),
            Some("claude")
        );
        assert_eq!(
            command_name("env FOO=bar agy --dangerously-skip-permissions"),
            Some("agy")
        );
        assert_eq!(
            command_name("/opt/homebrew/bin/claude.exe -p hi"),
            Some("claude")
        );
        assert_eq!(
            command_name("'/usr/local/bin/codex' resume abc"),
            Some("codex")
        );
        assert_eq!(
            command_name("/usr/bin/omar stub-agent --context-file x"),
            Some("stub")
        );
        assert_eq!(
            command_name("TERM=xterm opencode --port 1"),
            Some("opencode")
        );
        assert_eq!(command_name("aider --yes"), None);
    }

    #[test]
    fn command_backend_name_detects_executable_tokens() {
        assert_eq!(
            command_name("agy --dangerously-skip-permissions"),
            Some("agy")
        );
        assert_eq!(command_name("env FOO=bar /opt/bin/codex"), Some("codex"));
        assert_eq!(command_name("bash -lc 'echo hi'"), None);
    }

    #[test]
    fn a_hook_reply_carries_every_queued_event_in_the_backends_own_shape() {
        let events = vec!["standup in 5".to_string(), "CI went red".to_string()];

        let cursor: serde_json::Value =
            serde_json::from_str(&of(Kind::Cursor).hook_reply(&events).unwrap()).unwrap();
        assert_eq!(cursor["additional_context"], "standup in 5\n\nCI went red");

        let agy: serde_json::Value =
            serde_json::from_str(&of(Kind::Antigravity).hook_reply(&events).unwrap()).unwrap();
        assert_eq!(
            agy["injectSteps"][0]["ephemeralMessage"],
            "standup in 5\n\nCI went red"
        );
    }

    #[test]
    fn an_empty_spool_still_answers_with_valid_json() {
        // A hook that prints nothing reads as a failure to the backend.
        for kind in [Kind::Cursor, Kind::Antigravity] {
            let reply = of(kind).hook_reply(&[]).unwrap();
            serde_json::from_str::<serde_json::Value>(&reply)
                .unwrap_or_else(|_| panic!("{kind:?} must render JSON, got {reply:?}"));
        }
        // A backend that runs no hook of OMAR's has no reply to give, and a
        // name that is no backend at all resolves to nothing.
        assert!(of(Kind::Claude).hook_reply(&[]).is_none());
        assert!(by_name("nonsense").is_none());
    }

    #[test]
    fn provisioning_is_gated_on_the_backend_not_on_the_command() {
        // Plenty of things are launched with a `--port` — tunnels, notebook
        // servers, tensorboard. Polling one of those and then stamping
        // whatever answered as a delivery channel would send events into it.
        // The same goes for an inherited `CODEX_HOME`.
        assert_eq!(
            opencode::opencode_port("tensorboard --port 6006"),
            Some(6006)
        );
        assert!(
            codex::codex_launch_socket("export CODEX_HOME='/somewhere'; jupyter lab").is_some()
        );
        for kind in [Kind::Claude, Kind::Cursor, Kind::Antigravity] {
            // Nothing is spawned and nothing is stamped: the guard is on the
            // backend, and the flag alone must never be enough.
            assert_eq!(
                of(kind)
                    .provision(
                        "unused-session",
                        "export CODEX_HOME='/somewhere'; tensorboard --port 6006",
                    )
                    .unwrap(),
                None
            );
        }
        // And a backend that is provisioned still needs its command to say so.
        for kind in [Kind::Opencode, Kind::Codex] {
            assert_eq!(of(kind).provision("unused-session", "bare").unwrap(), None);
        }
    }

    #[test]
    fn a_backend_without_a_side_channel_resolves_to_nothing() {
        // "No channel" must be an ordinary
        // answer rather than an error.
        let target = Target {
            name: "pane",
            pane_pid: std::process::id(),
            stamp: None,
        };
        for kind in [
            Kind::Codex,
            Kind::Opencode,
            Kind::Pi,
            Kind::Cursor,
            Kind::Antigravity,
            Kind::Stub,
        ] {
            let error = of(kind).deliver(&target, "event").unwrap_err();
            assert!(error.is::<NotReady>(), "{kind:?}: {error}");
        }
    }

    #[test]
    fn each_backend_interrupts_its_own_way_and_only_a_running_turn() {
        let unstamped = Target {
            name: "pane",
            pane_pid: std::process::id(),
            stamp: None,
        };
        let footer = |hint: &str| {
            format!("● reading files\n\n────\n❯ \n────\n  ⏵⏵ bypass permissions on · {hint}\n")
        };
        // Terminal UIs: their own key, only while their footer offers it.
        for (kind, hint, key) in [
            (Kind::Claude, "esc to interrupt", "Escape"),
            (Kind::Antigravity, "esc to cancel", "Escape"),
            (Kind::Cursor, "ctrl+c to stop", "C-c"),
        ] {
            let backend = of(kind);
            assert_eq!(
                backend.interrupt(&unstamped, &footer(hint)).unwrap(),
                Interrupt::Keys(key),
                "{kind:?}"
            );
            assert_eq!(
                backend
                    .interrupt(&unstamped, &footer("shift+tab to cycle"))
                    .unwrap(),
                Interrupt::Idle,
                "{kind:?} idle"
            );
        }
        // The same words in the transcript, above the footer, are not the footer.
        let quoted = format!("● Press esc to interrupt it.\n{}", "line\n".repeat(8));
        assert_eq!(
            of(Kind::Claude).interrupt(&unstamped, &quoted).unwrap(),
            Interrupt::Idle
        );

        // No channel, no keys: nothing is sent.
        for kind in [Kind::Pi, Kind::Stub, Kind::Codex, Kind::Opencode] {
            assert_eq!(
                of(kind)
                    .interrupt(&unstamped, &footer("esc to interrupt"))
                    .unwrap(),
                Interrupt::Unsupported,
                "{kind:?}"
            );
        }
        // The protocol runner stops the turn through the backend's protocol,
        // whatever the backend: its inbox says whether a turn was running.
        let runner = tempfile::tempdir().unwrap();
        let socket = runner.path().join("agent.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let answering = std::thread::spawn(move || {
            use std::io::{BufRead, Write};
            for reply in [
                r#"{"interrupted":true}"#,
                r#"{"error":"the agent is idle"}"#,
            ] {
                let (stream, _) = listener.accept().unwrap();
                let mut line = String::new();
                std::io::BufReader::new(&stream)
                    .read_line(&mut line)
                    .unwrap();
                assert_eq!(line.trim(), r#"{"interrupt":true}"#);
                writeln!(&stream, "{reply}").unwrap();
            }
        });
        let stamp = format!("managed:{}", socket.display());
        let managed = Target {
            stamp: Some(&stamp),
            ..unstamped
        };
        assert_eq!(
            of(Kind::Claude)
                .interrupt(&managed, &footer("esc to interrupt"))
                .unwrap(),
            Interrupt::Stopped
        );
        assert_eq!(
            of(Kind::Codex).interrupt(&managed, "").unwrap(),
            Interrupt::Idle
        );
        answering.join().unwrap();

        // opencode: its session's abort, over the port its stamp names.
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            use std::io::{Read, Write};
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0u8; 1024];
            let read = stream.read(&mut request).unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntrue")
                .unwrap();
            String::from_utf8_lossy(&request[..read]).into_owned()
        });
        let stamp = format!("opencode:{port}:ses_abc");
        let opencode = Target {
            stamp: Some(&stamp),
            ..unstamped
        };
        assert_eq!(
            of(Kind::Opencode).interrupt(&opencode, "").unwrap(),
            Interrupt::Stopped
        );
        assert!(server
            .join()
            .unwrap()
            .starts_with("POST /session/ses_abc/abort HTTP/1.1"));
    }
}
