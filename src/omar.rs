mod agent_chat;
mod agent_stream;
mod app;
mod backend;
mod backend_probe;
mod chat_history;
mod check;
mod checkpoint;
mod computer;
mod config;
mod deploy;
mod diagram;
mod ea;
mod ea_lifecycle;
mod event;
mod grants;
mod http_socket;
mod knowledge;
mod login;
mod managed;
mod manager;
mod mcp;
mod memory;
mod memory_wizard;
mod messaging;
mod metrics;
mod mutation;
mod panic_hook;
mod paths;
mod process;
mod projects;
// The generator runs under `cargo test`; nothing in a release build calls it.
mod artifacts;
mod editor;
mod properties;
#[cfg(test)]
mod protocol;
mod reaction;
mod redact;
mod sandbox;
mod scheduler;
mod schema;
mod serve;
mod sessions;
mod setup;
mod stub_agent;
mod supervision;
mod terminal;
#[cfg(test)]
mod test_tmux;
mod tls;
mod tmux;
mod topology;
mod trace;
mod ui;
mod upgrade;
mod vault;
mod web_assets;
mod workspace;

use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand};
use crossterm::{
    event::{
        KeyCode, KeyModifiers, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
        PushKeyboardEnhancementFlags,
    },
    execute,
    terminal::{
        disable_raw_mode, enable_raw_mode, supports_keyboard_enhancement, EnterAlternateScreen,
        LeaveAlternateScreen,
    },
};
use ratatui::{backend::CrosstermBackend, Terminal};
use tokio::sync::Mutex;

use app::App;
use config::Config;
use event::{AppEvent, EventHandler};
use tmux::{tmux_command, TmuxClient};

#[cfg(test)]
pub(crate) fn test_env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

/// Tmux session name used when omar auto-launches into tmux
pub const DASHBOARD_SESSION: &str = "omar-dashboard";

const TMUX_SETUP_WARNING: &str = "⚠ tmux not configured for omar — run 'omar setup-tmux' to fix";

#[derive(Parser)]
#[command(
    name = "omar",
    about = "Independent agent runtimes and topology orchestration",
    before_help = "Quick start:
  A session is a background OMAR server; detach with z or close the browser to
  leave agents running, or use omar down to pause workflows and stop it.

  omar up -s dev --tui      Start a session and open it
  omar attach -s dev --tui  Reopen it later (--web for the browser)
  omar down -s dev          Pause it; `omar up -s dev` resumes it
  omar rm -s dev            Delete it and all its state (cannot be undone)",
    after_help = "Environment:
  OMAR_TUI_AGENTS=<backends|all>
      Every agent runs through its backend's machine protocol, so Mission
      Control shows what it does and can steer it. List backends (e.g.
      claude,codex) or `all` to keep the OMAR agent and the agents it spawns
      in the backend's terminal UI instead, as before. Kept for one release.
  OMAR_TUI_WORKFLOW_AGENTS=<backends>
      The same, for workflow agents.",
    version,
    subcommand_required = true,
    arg_required_else_help = true
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Commands>,

    /// Target a runtime session by id or name; for up, the name of the
    /// session to start, or of a stopped one to restart
    #[arg(short = 's', long, global = true)]
    session: Option<String>,

    /// Print structured command results
    #[arg(long, global = true)]
    json: bool,

    /// Path to config file
    #[arg(short, long)]
    config: Option<String>,

    /// Backend for the initial OMAR agent of a new session
    #[arg(short, long)]
    agent: Option<String>,

    /// Target an OMAR agent within the selected runtime (default: 0)
    #[arg(long, global = true)]
    ea: Option<String>,

    // Preserve the allocated OMAR agent across our own cold dashboard exec in tmux.
    /// Enable global spawn metrics logging sink
    #[arg(long, global = true)]
    spawn_metrics: bool,
}

#[derive(Subcommand)]
enum Commands {
    /// Connect an external messaging platform to approved saved workflows
    Messaging {
        #[command(subcommand)]
        command: messaging::Command,
    },
    #[command(hide = true)]
    SandboxWorker,
    /// Set the password to sign in with (as this Linux account's name, or
    /// root). The first time, this makes the encrypted vault
    /// (~/.omar/vault) it unlocks; after that it changes the password
    Passwd,
    /// Unlock the vault in a running session (`-s NAME`). Every session
    /// starts locked, after any restart, so this asks each time
    Unlock,
    /// Keep secrets in the encrypted vault, through a running, unlocked
    /// session (`-s NAME`). Values are never shown again, only their last 4
    Secret {
        #[command(subcommand)]
        action: vault::cli::SecretAction,
    },
    /// Reopen the default workspace, starting its runtime only when needed
    Open {
        #[arg(long)]
        print_url: bool,
    },
    /// Install another omar and carry every session over to it: running
    /// workflows pause at their next tag boundary, the build is installed
    /// where this omar is, and each session restarts at the same URL with its
    /// chats, resuming what was running
    Upgrade {
        /// A release such as 0.4.5, or `dev` to build main from source with
        /// `make install` (needs git, cargo, Node and elan; the checkout is
        /// kept in ~/.omar/src/omar). Default: the latest release
        version: Option<String>,
        /// Seconds to wait for each session's workflows to pause
        #[arg(long, default_value_t = 600)]
        timeout: u64,
    },
    /// Create a new independent background runtime, or restart a stopped one by name on this build
    Up(sessions::UpOptions),
    /// List independently addressable runtime sessions
    Ls,
    /// Inspect the selected runtime session
    Info,
    /// Attach to the selected runtime with the terminal dashboard or Mission Control
    #[command(group = clap::ArgGroup::new("mode").required(true).args(["tui", "web"]))]
    Attach {
        /// Terminal dashboard inside the session's tmux server (z detaches; Q stops the session)
        #[arg(long)]
        tui: bool,
        /// Mission Control in the browser
        #[arg(long)]
        web: bool,
        /// Print the Mission Control URL instead of opening it
        #[arg(long, requires = "web")]
        print_url: bool,
    },
    /// Read a runtime's log
    Logs {
        #[arg(long)]
        follow: bool,
        #[arg(long, default_value_t = 100)]
        tail: usize,
    },
    /// Remove a session and everything it kept; a running one is killed first
    Rm,
    /// Stop one runtime: running workflows pause at their next tag boundary, and the stopped session keeps its state until `rm`, so `up -s NAME` restarts it
    Down {
        #[arg(long)]
        force: bool,
        #[arg(long, default_value_t = 30)]
        timeout: u64,
    },
    /// Run a topology in the selected runtime, or in a new session when none is selected
    #[command(visible_alias = "start")]
    Run(sessions::StartOptions),
    /// List topology runs in the selected runtime
    Runs {
        #[arg(long)]
        all_eas: bool,
    },
    /// Manage OMAR agents inside a runtime session
    Ea {
        #[command(subcommand)]
        action: sessions::EaAction,
    },
    /// Open the interactive saved-memory manager for the selected assistant
    Memory,
    #[command(hide = true)]
    SessionDaemon { directory: PathBuf },
    #[command(hide = true)]
    SessionExec {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },

    /// Inspect and version team-instance files (not runtime checkpoints)
    Workspace {
        #[command(subcommand)]
        action: WorkspaceAction,
    },
    /// Spawn a new agent session
    Spawn {
        /// Name for the agent session
        #[arg(short, long)]
        name: String,

        /// Command to run in the session (defaults to configured default_command)
        #[arg(short, long)]
        command: Option<String>,

        /// Working directory
        #[arg(short, long)]
        workdir: Option<String>,
    },

    /// List agent sessions in the target OMAR agent
    List {
        /// List sessions across all OMAR agents
        #[arg(long)]
        all_eas: bool,
    },

    /// Force kill a deployment, or kill an agent session
    Kill {
        /// Deployment (team) name, or an agent session name
        name: String,
    },

    /// Stop a deployment gracefully: the current tag closes, state and logs
    /// are persisted, sessions are cleaned up
    Stop {
        /// Deployment (team) name
        deployment: String,
        /// End it now, without waiting for the current tag: in-flight
        /// invocations are abandoned, agents killed, and that tag's port and
        /// state writes dropped. Also escalates a pending stop or pause. For
        /// a run stuck mid-tag, e.g. agents out of credits
        #[arg(long)]
        hard: bool,
    },

    /// Show a deployment's lifecycle state
    Status {
        /// Deployment (team) name
        deployment: String,
    },

    /// Hand queued OMAR events to a backend hook (invoked by the backend).
    ///
    /// Reads the spool named by $OMAR_EVENT_SPOOL, empties it, and prints the
    /// reply shape the backend expects on stdout.
    HookDrain {
        /// Which backend's hook contract to answer: cursor or agy.
        #[arg(long)]
        format: String,
    },

    /// Configure tmux for optimal omar experience
    SetupTmux,

    /// Show the connected agent backends, or the named ones
    Backends {
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
        /// Also have each signed-in backend answer a short test prompt, which
        /// proves its sign-in works (a rejected key still reads as signed in);
        /// exits 1 if one fails. Each check spends one prompt.
        #[arg(long)]
        check: bool,
        /// Print what each backend can do under the protocol runner, as
        /// declared next to its driver and checked against its recorded
        /// stream: a Markdown table. Columns: (a) the event kinds its stream
        /// carries, (b) a message sent mid-turn (steered into the turn, or
        /// queued for the next), (c) interrupt, (d) approvals asked of the
        /// host, (e) resume, MCP and hooks, (f) sign-in without the TUI
        #[arg(long, conflicts_with_all = ["json", "check", "backends"])]
        capabilities: bool,
        /// Only these backends; with --check, each must be signed in
        backends: Vec<String>,
    },

    /// Install an agent backend and sign it in
    Connect {
        /// claude, codex, cursor, opencode, pi or agy; omit to pick from a list
        backend: Option<String>,
        /// Sign in again even if its sign-in works, to switch to another
        /// account or kind of sign-in
        #[arg(long, requires = "backend")]
        replace: bool,
        /// Connect it for sandboxed teams instead (`omar run --sandbox`):
        /// reuse its API key from this machine, or give Docker Sandboxes one,
        /// then check it with a test prompt in a sandbox. Subscriptions other
        /// than ChatGPT's cannot cross into a sandbox.
        #[arg(long, requires = "backend")]
        sandbox: bool,
    },

    /// Sign an agent backend out
    Disconnect {
        /// claude, codex, cursor, opencode, pi or agy
        backend: String,
        /// Remove its sandbox sign-in instead, the key Docker Sandboxes holds
        #[arg(long)]
        sandbox: bool,
    },

    /// Restore authoritative coordination state to a backend lifecycle hook.
    AgentHook {
        #[arg(long)]
        context_file: PathBuf,
        #[arg(long, default_value = "claude")]
        format: String,
        #[arg(long)]
        event: Option<String>,
        /// Only tell OMAR what the event says about a dialog the agent waits
        /// on; answer nothing.
        #[arg(long, hide = true)]
        prompt_only: bool,
    },

    /// Claude Code hooks, wired into Claude launch settings by Omar.
    ClaudeHook {
        #[command(subcommand)]
        hook: ClaudeHookKind,
    },

    /// Run a protocol-backed agent with a durable side-channel inbox.
    BackendRunner {
        #[arg(long)]
        backend: String,
        #[arg(long)]
        config_file: PathBuf,
    },

    /// Start the OMAR MCP server over stdio
    McpServer {
        /// Path to a serialized MCP server context JSON file. When omitted,
        /// the server builds a default context from the current config and
        /// active OMAR agent — used by peer processes that aren't spawned by a
        /// specific backend launch.
        #[arg(long)]
        context_file: Option<String>,
        /// List tools without their `omar_` prefix, for clients that prefix
        /// every tool with the server name (opencode): their `omar_` then
        /// rebuilds the names OMAR's prompts use, instead of `omar_omar_...`.
        #[arg(long)]
        bare_tool_names: bool,
        /// Let spawn_agent and get_task take `wait_s` and hold their reply
        /// until the task finishes. For an orchestrator's stand-in only:
        /// OMAR-launched agents never pass it, so they cannot block. Only
        /// add_project, spawn_agent and get_task are exposed. If the client
        /// exits mid-hold, the workers keep running and a retried spawn_agent
        /// with the same name reattaches; a cancelled call cancels the task.
        #[arg(long)]
        hold: bool,
    },

    /// Pause a running topology: checkpoint at the next tag boundary, then
    /// stop its agents. `omar resume` continues it.
    Pause {
        /// Team name or run id
        deployment: String,
        /// Wait until the run is paused
        #[arg(long)]
        wait: bool,
    },

    /// Continue a paused topology from its resume point: the checkpoint a
    /// rollback chose, else the latest. The run keeps its id.
    Resume {
        /// Team name or run id
        deployment: String,
    },

    /// Change a running or paused topology's program. A running one pauses at
    /// its next tag boundary, takes the change, and resumes.
    Mutate {
        /// Team name or run id
        deployment: String,
        /// The new version of the program; its `main` must keep its name
        program: PathBuf,
        /// Print the changes and apply nothing
        #[arg(long)]
        dry_run: bool,
        /// Wait until the change is applied
        #[arg(long)]
        wait: bool,
    },

    /// Move a paused topology's resume point back to an earlier checkpoint.
    /// Nothing is deleted; `omar resume` then continues from there.
    Rollback {
        /// Team name or run id
        deployment: String,
        /// Checkpoint id, from `omar checkpoint list`
        #[arg(long)]
        checkpoint: String,
    },

    /// Request, inspect, verify, and configure runtime checkpoints
    Checkpoint {
        #[command(subcommand)]
        action: CheckpointAction,
    },

    /// Answer topology invocations without a model (test backend `stub`)
    #[command(hide = true)]
    StubAgent {
        /// MCP context written for this agent by the runtime
        #[arg(long)]
        context_file: PathBuf,
    },

    /// Removed: `omar up --fg`, with `--url URL` for an address. Its old
    /// flags still parse, so the error can name the equivalent.
    #[command(hide = true)]
    Serve {
        #[arg(long, hide = true)]
        name: Option<String>,
        #[arg(long, hide = true)]
        port: Option<u16>,
        #[arg(long, hide = true)]
        no_ea: bool,
        #[arg(long, hide = true)]
        ui: bool,
        #[arg(long, hide = true)]
        listen: Option<std::net::SocketAddr>,
        #[arg(long, hide = true)]
        domain: Option<String>,
        #[arg(long, hide = true)]
        tls_cert: Option<PathBuf>,
        #[arg(long, hide = true)]
        tls_key: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
enum ClaudeHookKind {
    /// PreToolUse: deny Workflow scripts whose agents bypass the omar stand-in.
    /// The reason it prints is the helper to route every agent() through;
    /// `// omar:allow-native` opts a script out.
    WorkflowGuard,
    /// PostToolUse on an accepted omar_complete: end the turn. The task is
    /// over, and whatever the model wrote next would go unread.
    TaskComplete,
}

#[derive(Subcommand)]
enum CheckpointAction {
    /// Checkpoint a running topology now, at its next tag boundary
    Create {
        deployment: String,
        /// Wait for the checkpoint to publish
        #[arg(long)]
        wait: bool,
    },
    /// List a topology's checkpoints, oldest first
    List { deployment: String },
    /// Print one checkpoint's manifest
    Show { deployment: String, id: String },
    /// Check that a checkpoint can be resumed from, without launching anything
    Verify { deployment: String, id: String },
    /// Change the automatic checkpoint period of a running topology
    Configure {
        deployment: String,
        /// `off`, `tag` (every tag), `30m` (physical), or `logical:30m`
        #[arg(long)]
        period: String,
    },
    /// Retry a capture that failed and holds the run at its boundary
    Retry { deployment: String },
}

#[derive(Subcommand)]
enum WorkspaceAction {
    /// List workspaces owned by the selected OMAR agent
    List,
    /// Show workspace paths and immutable file snapshots
    Show { id: String },
    /// Snapshot all worktree files. Writers must be quiescent for a consistent version
    Snapshot {
        id: String,
        #[arg(long, default_value = "Manual snapshot")]
        label: String,
    },
    /// Restore files into a new workspace; does not rewind or resume a topology
    Restore { id: String, snapshot: String },
}

#[derive(Subcommand, Debug)]
pub(crate) enum EventAction {
    /// Schedule an event for an agent or the OMAR agent
    Schedule {
        /// Receiver name ("ea" for the manager)
        #[arg(long)]
        receiver: String,

        /// Event payload text
        #[arg(long)]
        payload: String,

        /// Sender label shown in the delivered message
        #[arg(long)]
        sender: Option<String>,

        /// Absolute trigger timestamp in nanoseconds since epoch
        #[arg(long)]
        at_ns: Option<u64>,

        /// Relative delay in seconds from now
        #[arg(long)]
        in_seconds: Option<u64>,

        /// Relative delay in nanoseconds from now
        #[arg(long)]
        in_ns: Option<u64>,

        /// Recurrence interval in seconds
        #[arg(long)]
        every_seconds: Option<u64>,

        /// Recurrence interval in nanoseconds
        #[arg(long)]
        every_ns: Option<u64>,
    },

    /// List scheduled events for the target OMAR agent
    List,

    /// Cancel a scheduled event by id
    Cancel {
        /// Event id
        id: String,
    },
}

/// Asks the desktop to open a URL, and says it plainly if there is no desktop.
fn open_browser(url: &str) {
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    let opened = std::process::Command::new(opener)
        .arg(url)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !opened {
        println!("Open {url}");
    }
}

fn main() -> Result<()> {
    // Before any thread starts: installers' directories join PATH.
    crate::backend::connect::extend_path();
    // Only help shows backend status, and only then is it worth asking.
    // `args_os`: a path argument need not be UTF-8.
    let args: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    let help = args.is_empty()
        || matches!(args.as_slice(), [arg] if arg == "-h" || arg == "--help" || arg == "help");
    let backends = help.then(backends_help);
    let cli = Cli::from_arg_matches(
        &Cli::command()
            .help_template(help_template(backends.as_deref()))
            .get_matches(),
    )
    .unwrap_or_else(|error| error.exit());
    sessions::prepare_process(&cli)?;
    // Install the persisted-panic hook FIRST, before tokio builds its
    // runtime (and spawns worker threads). If the tmux parent dies it
    // takes the stderr pane with it (see issue #118), so panics need
    // to be written to disk before unwind. The hook chains to whatever
    // hook was previously installed, preserving RUST_BACKTRACE /
    // default stderr behaviour for non-tmux runs.
    //
    // We deliberately don't use `#[tokio::main]`: that macro builds
    // the runtime BEFORE the `async fn` body runs, so any panic on a
    // worker spawned during runtime construction would miss the hook.
    panic_hook::install(omar_dir().join("logs").join("panics"));

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main(cli))
}

async fn async_main(mut cli: Cli) -> Result<()> {
    if let Some(Commands::Messaging { command }) = &cli.command {
        return messaging::run(command).await;
    }
    if matches!(cli.command, Some(Commands::SandboxWorker)) {
        return topology::sandbox_worker();
    }
    let internal = if let Some(Commands::SessionExec { args }) = &cli.command {
        let args = args.clone();
        cli = Cli::try_parse_from(std::iter::once("omar".to_string()).chain(args))?;
        sessions::validate_exec(&cli)?;
        true
    } else {
        false
    };
    if !internal {
        if let Some(result) = sessions::dispatch(&cli).await {
            return result;
        }
    }
    let mut config = Config::load(cli.config.as_deref())?;
    if internal {
        let target = ea::resolve_ea_selector(&omar_dir(), cli.ea.as_deref())?;
        if let Ok(command) = std::fs::read_to_string(
            ea::ea_state_dir(target.id, &omar_dir()).join("assistant-command"),
        ) {
            config.agent.default_command = command;
        }
    }
    if let Some(ref agent) = cli.agent {
        config.agent.default_command = crate::backend::resolve(agent)
            .map(|backend| backend.default_command().to_string())
            .map_err(|e| anyhow::anyhow!("{}", e))?;
    }
    if cli.spawn_metrics {
        config.metrics.spawn_metrics_enabled = true;
        config.save_to_path(&Config::resolve_path(cli.config.as_deref()));
    }
    metrics::configure(config.metrics.spawn_metrics_enabled);
    let omar_dir = omar_dir();
    match cli.command {
        Some(
            Commands::Messaging { .. }
            | Commands::Open { .. }
            | Commands::Up(_)
            | Commands::Upgrade { .. }
            | Commands::Ls
            | Commands::Info
            | Commands::Attach { .. }
            | Commands::Logs { .. }
            | Commands::Down { .. }
            | Commands::Rm
            | Commands::Run(_)
            | Commands::Runs { .. }
            | Commands::Memory
            | Commands::Pause { .. }
            | Commands::Resume { .. }
            | Commands::Mutate { .. }
            | Commands::Rollback { .. }
            | Commands::SessionDaemon { .. }
            | Commands::SessionExec { .. }
            | Commands::Serve { .. }
            | Commands::Passwd
            | Commands::Unlock
            | Commands::Secret { .. },
        ) => unreachable!(),
        Some(Commands::Spawn {
            name,
            command,
            workdir,
        }) => {
            let target = resolve_cli_ea(&omar_dir, cli.ea.as_deref())?;
            let client =
                TmuxClient::new(ea::ea_prefix(target.id, &config.dashboard.session_prefix));
            let cmd = command.unwrap_or_else(|| config.agent.default_command.clone());
            spawn_agent(&client, &name, &cmd, workdir.as_deref())
        }
        Some(Commands::List { all_eas }) => {
            if all_eas {
                list_agents_all(&omar_dir, &config.dashboard.session_prefix)
            } else {
                let target = resolve_cli_ea(&omar_dir, cli.ea.as_deref())?;
                list_agents_for_ea(&config.dashboard.session_prefix, &target)
            }
        }
        Some(Commands::Kill { name }) => {
            let target = resolve_cli_ea(&omar_dir, cli.ea.as_deref())?;
            let client =
                TmuxClient::new(ea::ea_prefix(target.id, &config.dashboard.session_prefix));
            // A deployment record wins the name: a team and an agent session
            // rarely collide, and the record is the more deliberate target.
            let deployment = deployment_dir(&omar_dir, target.id, &name)
                .map(|dir| deploy::record_path(&dir).exists())
                .unwrap_or(false);
            if deployment {
                kill_deployment(&omar_dir, target.id, &name)
            } else {
                kill_agent(
                    &client,
                    &name,
                    &ea::ea_manager_session(target.id, &config.dashboard.session_prefix),
                    &scheduler::Scheduler::with_store(scheduler::events_store_path(&omar_dir)),
                    target.id,
                )
            }
        }
        Some(Commands::Workspace { action }) => {
            let target = resolve_cli_ea(&omar_dir, cli.ea.as_deref())?;
            let value = match action {
                WorkspaceAction::List => {
                    serde_json::to_value(workspace::list(&omar_dir, target.id)?)?
                }
                action => {
                    let id = match &action {
                        WorkspaceAction::Show { id }
                        | WorkspaceAction::Snapshot { id, .. }
                        | WorkspaceAction::Restore { id, .. } => id,
                        WorkspaceAction::List => unreachable!(),
                    };
                    let ws = workspace::Workspace::load(&omar_dir, id)?;
                    anyhow::ensure!(
                        ws.ea_id == target.id,
                        "workspace belongs to another OMAR agent"
                    );
                    match action {
                        WorkspaceAction::Show { .. } => serde_json::json!({
                            "workspace": ws, "worktree": ws.worktree(&omar_dir),
                            "temp": ws.temp(&omar_dir), "snapshots": ws.snapshots(&omar_dir)?,
                        }),
                        WorkspaceAction::Snapshot { label, .. } => {
                            ws.ensure_inactive(&omar_dir)?;
                            serde_json::to_value(ws.snapshot(&omar_dir, &label)?)?
                        }
                        WorkspaceAction::Restore { snapshot, .. } => {
                            let restored = ws.restore(&omar_dir, &snapshot)?;
                            serde_json::json!({"workspace": restored, "worktree": restored.worktree(&omar_dir), "temp": restored.temp(&omar_dir)})
                        }
                        WorkspaceAction::List => unreachable!(),
                    }
                }
            };
            println!("{}", serde_json::to_string_pretty(&value)?);
            Ok(())
        }
        Some(Commands::Stop { deployment, .. }) => {
            let target = resolve_cli_ea(&omar_dir, cli.ea.as_deref())?;
            stop_deployment(&omar_dir, target.id, &deployment)
        }
        Some(Commands::Status { deployment }) => {
            let target = resolve_cli_ea(&omar_dir, cli.ea.as_deref())?;
            status_deployment(&omar_dir, target.id, &deployment)
        }
        Some(Commands::SetupTmux) => setup_tmux(),
        Some(Commands::Backends {
            capabilities: true, ..
        }) => {
            print!("{}", backend::driver::matrix());
            Ok(())
        }
        Some(Commands::Backends {
            json,
            check,
            backends,
            ..
        }) => check_backends(json, check, &backends),
        Some(Commands::Connect { backend: None, .. }) => {
            use std::io::IsTerminal;
            if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
                crate::backend::connect::wizard(&config.sandbox)
            } else {
                print!("{}", backends_report(false));
                Ok(())
            }
        }
        Some(Commands::Connect {
            backend: Some(name),
            replace,
            sandbox,
        }) => {
            let backend = assistant_backend(&name)?;
            if sandbox {
                crate::sandbox::connect(backend, &config.sandbox, replace)
            } else {
                crate::backend::connect::host(backend, replace)
            }
        }
        Some(Commands::Disconnect { backend, sandbox }) => {
            let backend = assistant_backend(&backend)?;
            if sandbox {
                crate::sandbox::disconnect(backend)
            } else {
                crate::backend::connect::disconnect(backend)
            }
        }
        Some(Commands::Ea {
            action: sessions::EaAction::Event { action },
        }) => {
            let target = resolve_cli_ea(&omar_dir, cli.ea.as_deref())?;
            let scheduler =
                scheduler::Scheduler::with_store(scheduler::events_store_path(&omar_dir));
            match action {
                EventAction::Schedule {
                    receiver,
                    payload,
                    sender,
                    at_ns,
                    in_seconds,
                    in_ns,
                    every_seconds,
                    every_ns,
                } => schedule_cli_event(
                    &scheduler,
                    target.id,
                    receiver,
                    payload,
                    sender,
                    at_ns,
                    in_seconds,
                    in_ns,
                    every_seconds,
                    every_ns,
                ),
                EventAction::List => list_cli_events(&scheduler, target.id),
                EventAction::Cancel { id } => cancel_cli_event(&scheduler, target.id, &id),
            }
        }
        Some(Commands::Ea { .. }) => unreachable!("ea commands go through the runtime"),
        Some(Commands::BackendRunner {
            backend: _,
            config_file,
        }) => backend::runner::run(&config_file).await,
        Some(Commands::AgentHook {
            context_file,
            format,
            event,
            prompt_only,
        }) => supervision::run_hook(&context_file, &format, event.as_deref(), prompt_only),
        Some(Commands::ClaudeHook {
            hook: ClaudeHookKind::WorkflowGuard,
        }) => {
            use std::io::Read;
            let mut raw = String::new();
            io::stdin().take(1_048_576).read_to_string(&mut raw)?;
            let input = serde_json::from_str(&raw).unwrap_or_default();
            if let Some(reason) = workflow_guard_denial(&input) {
                println!(
                    "{}",
                    serde_json::json!({"hookSpecificOutput":{
                    "hookEventName":"PreToolUse","permissionDecision":"deny","permissionDecisionReason":reason}})
                );
            }
            Ok(())
        }
        Some(Commands::ClaudeHook {
            hook: ClaudeHookKind::TaskComplete,
        }) => {
            println!(
                "{}",
                serde_json::json!({"continue":false,"stopReason":"OMAR task complete"})
            );
            Ok(())
        }
        Some(Commands::McpServer {
            context_file,
            bare_tool_names,
            hold,
        }) => match context_file {
            Some(path) => {
                mcp::run_server_from_context_file(PathBuf::from(path), bare_tool_names, hold)
            }
            None => mcp::run_server_with_default_context(bare_tool_names, hold),
        },
        Some(Commands::SandboxWorker) => unreachable!(),
        Some(Commands::Checkpoint { action }) => {
            let target = resolve_cli_ea(&omar_dir, cli.ea.as_deref())?;
            checkpoint_command(&omar_dir, target.id, action)
        }
        Some(Commands::HookDrain { format }) => {
            // Always print valid JSON, even on misconfiguration: a hook that
            // writes nothing reads as a failure to the backend.
            // Check the format before touching the spool: draining first
            // would destroy every queued event on a typo.
            let reply = match crate::backend::by_name(&format) {
                Some(backend) if backend.hook_reply(&[]).is_some() => {
                    use std::io::Read;
                    let mut raw = String::new();
                    std::io::stdin().take(1_048_576).read_to_string(&mut raw)?;
                    let input =
                        serde_json::from_str(&raw).unwrap_or_else(|_| serde_json::json!({}));
                    let mut events = if backend.hook_consumes_spool(&input) {
                        std::env::var("OMAR_EVENT_SPOOL")
                            .ok()
                            .map(|spool| {
                                crate::backend::spool::drain_spool(std::path::Path::new(&spool))
                            })
                            .unwrap_or_default()
                    } else {
                        Vec::new()
                    };
                    let mut state = supervision::inherited_hook_response(&input, &format)?;
                    if input["hook_event_name"] == "stop" {
                        state.to_string()
                    } else if !backend.hook_takes_context(&input) {
                        "{}".to_string()
                    } else {
                        if let Some(value) = state["additional_context"].as_str() {
                            events.push(value.to_owned());
                        }
                        if let Some(steps) = state["injectSteps"].as_array_mut() {
                            for step in steps {
                                if let Some(value) = step["ephemeralMessage"].as_str() {
                                    events.push(value.to_owned());
                                }
                            }
                        }
                        backend
                            .hook_reply(&events)
                            .unwrap_or_else(|| "{}".to_string())
                    }
                }
                _ => "{}".to_string(),
            };
            println!("{}", reply);
            Ok(())
        }
        Some(Commands::StubAgent { context_file }) => stub_agent::run(&context_file),
        None => unreachable!("clap requires a command"),
    }
}

/// `omar --help` lists commands by what they are for. The last section is
/// what OMAR launches inside agent panes and hooks; a person never types it.
const HELP_SECTIONS: &[(&str, &[&str])] = &[
    ("Backends", &["connect", "disconnect", "backends"]),
    (
        "Sessions",
        &["up", "ls", "info", "attach", "logs", "down", "rm"],
    ),
    (
        "Topologies",
        &[
            "run",
            "runs",
            "status",
            "stop",
            "pause",
            "resume",
            "mutate",
            "rollback",
            "checkpoint",
            "workspace",
        ],
    ),
    (
        "OMAR agents and workers",
        &["ea", "memory", "spawn", "list", "kill"],
    ),
    ("Setup", &["setup-tmux", "help"]),
    (
        "For agents (launched by OMAR, not typed)",
        &[
            "agent-hook",
            "hook-drain",
            "claude-hook",
            "backend-runner",
            "mcp-server",
        ],
    ),
];

/// The connected backends, under the Backends commands in help; `omar
/// connect` lists the rest.
fn backends_help() -> String {
    use crate::backend::{connection, Connection};
    let mut out = String::new();
    for (backend, status) in connection::assistants() {
        let name = backend.kind().name();
        let next = match status {
            Connection::Connected { .. } => String::new(),
            Connection::SignedOut | Connection::NotInstalled => continue,
            Connection::Unknown { .. } => format!("omar connect {name}"),
        };
        let row = format!("    {name:<10}{:<26}{next}", connection::label(&status));
        out += row.trim_end();
        out.push('\n');
    }
    if out.is_empty() {
        out += "    No backend is connected yet.\n";
    }
    out
}

fn help_template(backends: Option<&str>) -> String {
    let command = Cli::command();
    let about: std::collections::BTreeMap<String, String> = command
        .get_subcommands()
        .filter(|c| !c.is_hide_set())
        .map(|c| {
            (
                c.get_name().to_string(),
                c.get_about().map(|a| a.to_string()).unwrap_or_default(),
            )
        })
        .collect();
    let width = about.keys().map(String::len).max().unwrap_or(0) + 2;
    fn section(
        title: &str,
        names: &[&str],
        about: &std::collections::BTreeMap<String, String>,
        width: usize,
        listed: &mut std::collections::BTreeSet<String>,
        out: &mut String,
    ) {
        out.push_str(title);
        out.push_str(":\n");
        for name in names {
            if let Some(text) = about.get(*name) {
                out.push_str(&format!("  {name:<width$}{text}\n"));
                listed.insert((*name).to_string());
            }
        }
        out.push('\n');
    }
    let mut sections = String::new();
    let mut listed = std::collections::BTreeSet::new();
    for (title, names) in HELP_SECTIONS {
        section(title, names, &about, width, &mut listed, &mut sections);
        if let (&"Backends", Some(backends)) = (title, backends) {
            sections.pop();
            sections.push_str(backends);
            sections.push('\n');
        }
    }
    let rest: Vec<&str> = about
        .keys()
        .map(String::as_str)
        .filter(|n| !listed.contains(*n))
        .collect();
    if !rest.is_empty() {
        section("Other", &rest, &about, width, &mut listed, &mut sections);
    }
    format!("{{before-help}}{{about-with-newline}}\n{{usage-heading}} {{usage}}\n\n{sections}Options:\n{{options}}{{after-help}}")
}

fn omar_dir() -> PathBuf {
    sessions::state_root()
}

fn resolve_cli_ea(omar_dir: &std::path::Path, selector: Option<&str>) -> Result<ea::EaInfo> {
    Ok(ea::resolve_or_create_ea_selector(omar_dir, selector)?.0)
}

fn list_agents_for_ea(base_prefix: &str, ea_info: &ea::EaInfo) -> Result<()> {
    let prefix = ea::ea_prefix(ea_info.id, base_prefix);
    let manager_session = ea::ea_manager_session(ea_info.id, base_prefix);
    let sessions = sessions_for_ea(base_prefix, ea_info.id)?;

    if sessions.is_empty() {
        println!(
            "No agent sessions found for OMAR agent {} ({})",
            ea_info.id, ea_info.name
        );
        return Ok(());
    }

    println!("OMAR agent {}: {}", ea_info.id, ea_info.name);
    println!("{:<20} {:<12} {:<10}", "NAME", "ATTACHED", "PID");
    println!("{}", "-".repeat(44));

    for session in sessions {
        let name = display_cli_session_name(&session.name, &prefix, &manager_session);
        let attached = if session.attached { "yes" } else { "no" };
        println!("{:<20} {:<12} {:<10}", name, attached, session.pane_pid);
    }

    Ok(())
}

fn list_agents_all(omar_dir: &std::path::Path, base_prefix: &str) -> Result<()> {
    let eas = ea::ensure_default_ea(omar_dir)?;
    let mut printed = false;

    println!(
        "{:<6} {:<20} {:<20} {:<12} {:<10}",
        "EA", "EA_NAME", "NAME", "ATTACHED", "PID"
    );
    println!("{}", "-".repeat(74));

    for ea_info in eas {
        let prefix = ea::ea_prefix(ea_info.id, base_prefix);
        let manager_session = ea::ea_manager_session(ea_info.id, base_prefix);
        for session in sessions_for_ea(base_prefix, ea_info.id)? {
            let name = display_cli_session_name(&session.name, &prefix, &manager_session);
            let attached = if session.attached { "yes" } else { "no" };
            println!(
                "{:<6} {:<20} {:<20} {:<12} {:<10}",
                ea_info.id, ea_info.name, name, attached, session.pane_pid
            );
            printed = true;
        }
    }

    if !printed {
        println!("No agent sessions found");
    }

    Ok(())
}

fn sessions_for_ea(base_prefix: &str, ea_id: ea::EaId) -> Result<Vec<tmux::Session>> {
    let prefix = ea::ea_prefix(ea_id, base_prefix);
    let manager_session = ea::ea_manager_session(ea_id, base_prefix);
    let client = TmuxClient::new("");
    let mut sessions = client.list_all_sessions()?;
    sessions.retain(|session| session.name == manager_session || session.name.starts_with(&prefix));
    sessions.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(sessions)
}

/// What the CLI calls the OMAR agent's own pane.
///
/// Not the name of its session. A worker is `<prefix><ea>-<name>` and the
/// manager is `<prefix>ea-<id>`, so the manager cannot be reached by the rule
/// that reaches everything else. The scheduler already addresses it by this
/// name -- an event's receiver is `"ea"` -- so the listing is not inventing
/// one, and `omar kill` should answer to it too.
const CLI_MANAGER_NAME: &str = "ea";

fn display_cli_session_name(session_name: &str, prefix: &str, manager_session: &str) -> String {
    if session_name == manager_session {
        CLI_MANAGER_NAME.to_string()
    } else {
        session_name
            .strip_prefix(prefix)
            .unwrap_or(session_name)
            .to_string()
    }
}

fn spawn_agent(
    client: &TmuxClient,
    name: &str,
    command: &str,
    workdir: Option<&str>,
) -> Result<()> {
    let full_name = client.session_for(name);

    if client.has_session(&full_name)? {
        anyhow::bail!("Session '{}' already exists", name);
    }

    client.new_session(&full_name, command, workdir)?;
    println!("Spawned agent: {}", name);
    Ok(())
}

/// The session a name from `omar list` refers to.
///
/// The inverse of `display_cli_session_name`, and the reason this exists: the
/// listing prints the manager as `ea`, and without an inverse that is the one
/// name in the listing `omar kill` cannot resolve.
fn cli_session_name(client: &TmuxClient, name: &str, manager_session: &str) -> String {
    if name == CLI_MANAGER_NAME {
        manager_session.to_string()
    } else {
        client.session_for(name)
    }
}

fn kill_agent(
    client: &TmuxClient,
    name: &str,
    manager_session: &str,
    scheduler: &scheduler::Scheduler,
    ea_id: ea::EaId,
) -> Result<()> {
    let full_name = cli_session_name(client, name, manager_session);

    if !client.has_session(&full_name)? {
        anyhow::bail!("Session '{}' not found", name);
    }
    let _ = client.ensure_session_not_attached(&full_name)?;

    backend::kill_worker(client, &full_name, false)?;
    let _ = scheduler.cancel_by_receiver_and_ea(name, ea_id);
    println!("Killed agent: {}", name);
    Ok(())
}

fn now_ns() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_nanos() as u64
}

/// Where a team's deployment record and artifacts live.
/// Checked, not trusted: the name comes off the command line, and
/// `PathBuf::join` treats an absolute path as a replacement rather than a
/// suffix -- so `/tmp/x` would name a directory outside the OMAR agent entirely, and
/// the record found there decides which pid gets killed.
///
/// The rule is the compiler's own. `verify` refuses any bytecode whose team is
/// not an identifier, so a name rejected here could never have been deployed
/// and has no record to act on.
fn deployment_dir(omar_dir: &std::path::Path, ea_id: ea::EaId, team: &str) -> Result<PathBuf> {
    if !topology::valid_identifier(team) {
        anyhow::bail!("invalid team name '{team}'");
    }
    Ok(deploy::dir_for(omar_dir, ea_id, team))
}

/// Ask the runner to stop, then wait, bounded by the run's own invocation
/// timeout: the longest a tag may take to close once the stop is seen.
fn stop_deployment(omar_dir: &std::path::Path, ea_id: ea::EaId, team: &str) -> Result<()> {
    let dir = deployment_dir(omar_dir, ea_id, team)?;
    let record = deploy::DeploymentRecord::load(&dir)?
        .ok_or_else(|| anyhow::anyhow!("no deployment '{}'", team))?;
    if record.state.is_terminal() {
        println!("Deployment '{}' is already {}", team, record.state);
        return Ok(());
    }
    if !record.runner_alive() {
        anyhow::bail!(
            "deployment '{}' is {} but its runner (pid {}) is gone; use 'omar kill {}' to clean up",
            team,
            record.state,
            record.pid,
            team
        );
    }
    deploy::request_stop(&dir)?;
    println!("Stop requested; waiting for the current tag to close");
    let deadline = std::time::Instant::now() + Duration::from_secs(record.stop_wait_seconds());
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        let Some(current) = deploy::DeploymentRecord::load(&dir)? else {
            break;
        };
        if current.state.is_terminal() {
            println!("Deployment '{}' is {}", team, current.state);
            return Ok(());
        }
        if !current.runner_alive() {
            anyhow::bail!(
                "runner (pid {}) died while stopping; use 'omar kill {}' to clean up",
                current.pid,
                team
            );
        }
    }
    anyhow::bail!(
        "deployment '{}' did not stop within {}s; 'omar kill {}' forces it",
        team,
        record.stop_wait_seconds(),
        team
    )
}

/// Report a deployment's state. A record claiming to run under a dead pid is
/// healed to FAILED here: nobody else is left to write the ending.
fn status_deployment(omar_dir: &std::path::Path, ea_id: ea::EaId, team: &str) -> Result<()> {
    let dir = deployment_dir(omar_dir, ea_id, team)?;
    let mut record = deploy::DeploymentRecord::load(&dir)?
        .ok_or_else(|| anyhow::anyhow!("no deployment '{}'", team))?;
    if record.is_active() && !record.runner_alive() {
        record.advance(deploy::DeploymentState::Failed, Some("runner process died"))?;
        record.error = Some("runner process died".to_string());
        record.save(&dir)?;
    }
    println!("Deployment '{}' ({})", team, record.deployment_id);
    println!("  state: {}", record.state);
    let pid_note = if record.is_active() { " (alive)" } else { "" };
    println!("  pid: {}{}", record.pid, pid_note);
    println!("  started_at: {}", record.started_at);
    if let Some(finished) = record.finished_at {
        println!("  finished_at: {}", finished);
    }
    if let Some(error) = &record.error {
        println!("  error: {}", error);
    }
    for event in &record.history {
        match &event.detail {
            Some(detail) => println!("  {} at {} ({})", event.state, event.at, detail),
            None => println!("  {} at {}", event.state, event.at),
        }
    }
    println!("  agents: {}", record.sessions.len());
    for (name, value) in &record.state_vars {
        println!("  state {name} = {value}");
    }
    if let Some(from) = &record.resumed_from {
        println!("  resumed_from: {from}");
    }
    if let Some(id) = &record.checkpoint {
        println!("  checkpoint: {id}");
    }
    if let Some(error) = &record.checkpoint_error {
        println!("  checkpoint_error: {error}");
    }
    if let Some(policy) = deploy::read_policy(&dir)? {
        println!("  checkpoints: {}", policy.describe());
    }
    if let Some(at) = record.next_checkpoint_at {
        println!("  next_checkpoint_at: {at}");
    }
    println!("  files: {}", dir.display());
    Ok(())
}

/// A live runner to send a request to, or the reason there is none.
fn live_record(dir: &std::path::Path, team: &str) -> Result<deploy::DeploymentRecord> {
    let record = deploy::DeploymentRecord::load(dir)?
        .ok_or_else(|| anyhow::anyhow!("no deployment '{}'", team))?;
    anyhow::ensure!(
        !record.state.is_terminal(),
        "deployment '{}' is {}; nothing is running to act on",
        team,
        record.state
    );
    anyhow::ensure!(
        record.runner_alive(),
        "deployment '{}' is {} but its runner (pid {}) is gone; use 'omar kill {}' to clean up",
        team,
        record.state,
        record.pid,
        team
    );
    Ok(record)
}

fn checkpoint_command(
    omar_dir: &std::path::Path,
    ea_id: ea::EaId,
    action: CheckpointAction,
) -> Result<()> {
    match action {
        CheckpointAction::Create { deployment, wait } => {
            let dir = deployment_dir(omar_dir, ea_id, &deployment)?;
            let before = live_record(&dir, &deployment)?;
            if let Some(pending) = deploy::pending_request(&dir) {
                anyhow::bail!(
                    "deployment '{deployment}' already has a pending {pending:?} request"
                );
            }
            deploy::request(&dir, deploy::ControlOp::Checkpoint)?;
            println!("Checkpoint requested; it publishes at the next tag boundary");
            if !wait {
                return Ok(());
            }
            let deadline =
                std::time::Instant::now() + Duration::from_secs(before.stop_wait_seconds());
            while std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(500));
                let Some(current) = deploy::DeploymentRecord::load(&dir)? else {
                    break;
                };
                if current.checkpoint != before.checkpoint {
                    println!(
                        "Checkpoint {} published",
                        current.checkpoint.as_deref().unwrap_or("?")
                    );
                    return Ok(());
                }
                if let Some(error) = &current.checkpoint_error {
                    anyhow::bail!("checkpoint failed: {error}; `omar checkpoint retry {deployment}` after fixing the cause");
                }
                if current.state.is_terminal() || !current.runner_alive() {
                    anyhow::bail!(
                        "deployment '{}' is {} before the checkpoint published",
                        deployment,
                        current.state
                    );
                }
            }
            anyhow::bail!("checkpoint did not publish within the wait; the run may be mid-tag")
        }
        CheckpointAction::List { deployment } => {
            let dir = deployment_dir(omar_dir, ea_id, &deployment)?;
            let store = checkpoint::Store::new(&dir);
            let (manifests, problems) = store.list()?;
            let head = store.resume_point()?.map(|m| m.id);
            if manifests.is_empty() {
                println!("No checkpoints for '{deployment}'");
            }
            for m in &manifests {
                let tag = m
                    .completed_tag
                    .map(|(t, s)| format!("({t}, {s})"))
                    .unwrap_or_else(|| "start".to_string());
                let mark = if head.as_deref() == Some(m.id.as_str()) {
                    " <- resume point"
                } else {
                    ""
                };
                println!(
                    "#{:<3} {}  {:<9} after {:<14} at {}  instances {}{}",
                    m.sequence,
                    m.id,
                    format!("{:?}", m.trigger).to_lowercase(),
                    tag,
                    m.created_at,
                    m.workspaces.len(),
                    mark
                );
            }
            for problem in problems {
                println!("unreadable: {problem}");
            }
            Ok(())
        }
        CheckpointAction::Show { deployment, id } => {
            let dir = deployment_dir(omar_dir, ea_id, &deployment)?;
            let (manifest, state, _) = checkpoint::Store::new(&dir).load(&id)?;
            println!("{}", serde_json::to_string_pretty(&manifest)?);
            println!(
                "queued tags: {}; outputs: {}; state variables: {}",
                state.queue.len(),
                state.outputs.len(),
                state.state_vars.len()
            );
            Ok(())
        }
        CheckpointAction::Verify { deployment, id } => {
            let dir = deployment_dir(omar_dir, ea_id, &deployment)?;
            let manifest = checkpoint::Store::new(&dir).verify(omar_dir, &id)?;
            println!(
                "Checkpoint {} verified: program, state, and {} instance file versions are intact",
                manifest.id,
                manifest.workspaces.len()
            );
            for (name, agent) in &manifest.agents {
                println!("  agent {name} ({}): {}", agent.backend, agent.restoration);
            }
            Ok(())
        }
        CheckpointAction::Configure { deployment, period } => {
            let dir = deployment_dir(omar_dir, ea_id, &deployment)?;
            let policy = checkpoint::parse_policy(&period)?;
            anyhow::ensure!(
                deploy::DeploymentRecord::load(&dir)?.is_some(),
                "no deployment '{deployment}'"
            );
            deploy::write_policy(&dir, policy)?;
            println!(
                "Checkpoints of '{}' are now {}; a running topology picks it up at its next boundary",
                deployment,
                policy.describe()
            );
            Ok(())
        }
        CheckpointAction::Retry { deployment } => {
            let dir = deployment_dir(omar_dir, ea_id, &deployment)?;
            let record = live_record(&dir, &deployment)?;
            anyhow::ensure!(
                record.checkpoint_error.is_some(),
                "deployment '{deployment}' has no failed checkpoint to retry"
            );
            deploy::request(&dir, deploy::ControlOp::RetryCheckpoint)?;
            println!("Retry requested");
            Ok(())
        }
    }
}

/// Force kill: the runner dies first, then its sessions, then the record says
/// CANCELLED. Also sweeps sessions a crashed run left behind.
fn kill_deployment(omar_dir: &std::path::Path, ea_id: ea::EaId, team: &str) -> Result<()> {
    let dir = deployment_dir(omar_dir, ea_id, team)?;
    let mut record = deploy::DeploymentRecord::load(&dir)?
        .ok_or_else(|| anyhow::anyhow!("no deployment '{}'", team))?;
    let client = if record.sandboxes.is_empty() {
        Some(record.session_client()?)
    } else {
        None
    };
    // A finished deployment's runner is done with it; the pid it recorded may
    // be a runtime that is still serving other work.
    if record.is_active() && record.pid != std::process::id() && record.runner_alive() {
        deploy::kill_process(record.pid);
        let waited = std::time::Instant::now();
        while crate::process::pid_alive(record.pid) && waited.elapsed() < Duration::from_secs(5) {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    let failures = if record.sessions_cleaned {
        Vec::new()
    } else if let Some(client) = client {
        deploy::teardown_sessions(&client, &record.sessions, &deploy::logs_dir(&dir))
    } else {
        sandbox::stop_all(&record.sandboxes)
    };
    for failure in &failures {
        eprintln!("warning: session not cleaned up: {failure}");
    }
    record.sessions_cleaned = failures.is_empty();
    deploy::clear_stop(&dir)?;
    if record.is_active() {
        record.advance(
            deploy::DeploymentState::Cancelled,
            Some("killed by operator"),
        )?;
    }
    record.save(&dir)?;
    anyhow::ensure!(
        failures.is_empty(),
        "deployment cleanup remains unconfirmed"
    );
    println!("Deployment '{}' is {}", team, record.state);
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn schedule_cli_event(
    scheduler: &scheduler::Scheduler,
    ea_id: ea::EaId,
    receiver: String,
    payload: String,
    sender: Option<String>,
    at_ns: Option<u64>,
    in_seconds: Option<u64>,
    in_ns: Option<u64>,
    every_seconds: Option<u64>,
    every_ns: Option<u64>,
) -> Result<()> {
    let base = now_ns();
    let delay_ns = scheduler::combine_seconds_and_ns(in_seconds, in_ns).unwrap_or(0);
    let timestamp = at_ns.unwrap_or_else(|| base.saturating_add(delay_ns));
    let recurring_ns = scheduler::combine_seconds_and_ns(every_seconds, every_ns);

    let event = scheduler::ScheduledEvent {
        id: uuid::Uuid::new_v4().to_string(),
        sender: sender.unwrap_or_else(|| "ea".to_string()),
        receiver,
        timestamp,
        payload,
        created_at: base,
        recurring_ns,
        ea_id,
    };
    scheduler.insert(event.clone());
    println!(
        "Scheduled event: {} -> {} at {}",
        event.sender, event.receiver, event.timestamp
    );
    println!("Event id: {}", event.id);
    Ok(())
}

fn list_cli_events(scheduler: &scheduler::Scheduler, ea_id: ea::EaId) -> Result<()> {
    let mut events = scheduler.list_by_ea(ea_id);
    if events.is_empty() {
        println!("No scheduled events found for OMAR agent {}", ea_id);
        return Ok(());
    }
    events.sort_by_key(|event| (event.timestamp, event.created_at));
    println!(
        "{:<36} {:<14} {:<14} {:<18} {:<12} PAYLOAD",
        "ID", "SENDER", "RECEIVER", "TIMESTAMP_NS", "RECURRING"
    );
    println!("{}", "-".repeat(120));
    for event in events {
        let recurring = event
            .recurring_ns
            .map(|ns| ns.to_string())
            .unwrap_or_else(|| "-".to_string());
        println!(
            "{:<36} {:<14} {:<14} {:<18} {:<12} {}",
            event.id, event.sender, event.receiver, event.timestamp, recurring, event.payload
        );
    }
    Ok(())
}

fn cancel_cli_event(
    scheduler: &scheduler::Scheduler,
    ea_id: ea::EaId,
    event_id: &str,
) -> Result<()> {
    match scheduler.cancel_if_ea(event_id, ea_id) {
        Ok(event) => {
            println!("Cancelled event: {}", event.id);
            Ok(())
        }
        Err(true) => anyhow::bail!("Event '{}' belongs to a different OMAR agent", event_id),
        Err(false) => anyhow::bail!("Event '{}' not found", event_id),
    }
}

/// Recommended tmux settings for omar, keyed by option name.
const TMUX_RECOMMENDED: &[(&str, &str, &str)] = &[
    (
        "default-terminal",
        "set -g default-terminal tmux-256color",
        "256-color terminal support",
    ),
    ("mouse", "set -g mouse on", "mouse scrolling and selection"),
    (
        "history-limit",
        "set -g history-limit 9999",
        "larger scrollback history",
    ),
    (
        "extended-keys",
        "set -g extended-keys on",
        "Shift+Enter in agents (on, not always — always breaks Shift+Tab in omar)",
    ),
    (
        "set-clipboard",
        "set -g set-clipboard on",
        "clipboard integration",
    ),
];

#[cfg(target_os = "macos")]
const TMUX_PLATFORM_RECOMMENDED: &[(&str, &str, &str)] = &[(
    "copy-command",
    "set -g copy-command pbcopy",
    "copy tmux selections to the macOS clipboard",
)];

#[cfg(not(target_os = "macos"))]
const TMUX_PLATFORM_RECOMMENDED: &[(&str, &str, &str)] = &[];

/// Additional raw lines that need to appear in tmux.conf (checked by substring).
const TMUX_EXTRA_LINES: &[(&str, &str, &str)] = &[
    (
        "terminal-features',*:RGB'",
        "set -as terminal-features ',*:RGB'",
        "truecolor support",
    ),
    (
        "terminal-features',*:extkeys'",
        "set -as terminal-features ',*:extkeys'",
        "extended key passthrough",
    ),
    (
        "terminal-features',*:clipboard'",
        "set -as terminal-features ',*:clipboard'",
        "clipboard passthrough",
    ),
    (
        "bind-key-nC-\\\\",
        "bind-key -n C-\\\\ detach-client",
        "Ctrl+\\\\ to detach from popup",
    ),
];

/// Check if any recommended tmux settings are missing.
fn tmux_setup_needed() -> bool {
    for &(opt, cmd, _) in TMUX_RECOMMENDED
        .iter()
        .chain(TMUX_PLATFORM_RECOMMENDED.iter())
    {
        // Extract expected value from the command string (last word)
        let expected = cmd.split_whitespace().last().unwrap_or("on");
        if let Ok(out) = tmux_command().args(["show-options", "-gv", opt]).output() {
            let val = String::from_utf8_lossy(&out.stdout);
            if val.trim() != expected {
                return true;
            }
        }
    }
    false
}

fn sync_tmux_setup_warning(app: &mut app::App) {
    if tmux_setup_needed() {
        app.set_persistent_warning_if_clear_or_same(TMUX_SETUP_WARNING);
    } else {
        app.clear_persistent_warning_if(TMUX_SETUP_WARNING);
    }
}

/// Interactive tmux configuration setup.
/// The agent backend `name` names, for `omar connect` and `omar disconnect`.
fn assistant_backend(name: &str) -> Result<&'static dyn crate::backend::Backend> {
    let backend = crate::backend::resolve(name).map_err(anyhow::Error::msg)?;
    anyhow::ensure!(
        crate::backend::ASSISTANT.contains(&backend.kind()),
        "{} is not an agent backend to connect",
        backend.kind().name()
    );
    Ok(backend)
}

/// Every assistant backend's sign-in, as a table or as JSON.
fn backends_report(json: bool) -> String {
    let (statuses, sandboxes) = crate::backend::connection::assistants_and_sandboxes();
    let versions = installed_versions(&statuses);
    report_backends(&statuses, &sandboxes, &versions, &[], json, true)
}

/// `omar backends`: the report for the named backends (all when none), and
/// with `check`, each signed-in one's test prompt, run in parallel.
fn check_backends(json: bool, check: bool, names: &[String]) -> Result<()> {
    use crate::backend::{connection, Connection};
    let (statuses, sandboxes) = connection::assistants_and_sandboxes();
    let mut statuses: Vec<_> = statuses.into_iter().zip(sandboxes).collect();
    if !names.is_empty() {
        let named = |backend: &&dyn crate::backend::Backend, name: &String| {
            backend
                .aliases()
                .contains(&name.to_ascii_lowercase().as_str())
        };
        for name in names {
            anyhow::ensure!(
                statuses
                    .iter()
                    .any(|((backend, _), _)| named(backend, name)),
                "'{name}' is not an assistant backend; see omar backends"
            );
        }
        statuses.retain(|((backend, _), _)| names.iter().any(|name| named(backend, name)));
    }
    let (statuses, sandboxes): (Vec<_>, Vec<_>) = statuses.into_iter().unzip();
    let checks: Vec<Option<Result<(), String>>> = if check {
        std::thread::scope(|scope| {
            // None: not signed in and not named, so nothing to check.
            // Some(None): named but not signed in, which fails.
            let runs: Vec<_> = statuses
                .iter()
                .map(|(backend, status)| {
                    let backend = *backend;
                    let name = backend.kind().name();
                    let connected = matches!(status, Connection::Connected { .. });
                    (connected || !names.is_empty()).then(|| {
                        connected.then(|| {
                            scope.spawn(move || {
                                connection::check_sign_in(backend).map_err(|error| {
                                    format!(
                                        "{name} is signed in, but its test prompt failed: {error}"
                                    )
                                })
                            })
                        })
                    })
                })
                .collect();
            runs.into_iter()
                .zip(&statuses)
                .map(|(run, (backend, status))| match run {
                    Some(Some(run)) => Some(
                        run.join()
                            .unwrap_or_else(|_| Err("the check panicked".into())),
                    ),
                    Some(None) => Some(Err(format!(
                        "{} is {}; run `omar connect {}`",
                        backend.kind().name(),
                        connection::label(status),
                        backend.kind().name()
                    ))),
                    None => None,
                })
                .collect()
        })
    } else {
        Vec::new()
    };
    let versions = installed_versions(&statuses);
    print!(
        "{}",
        report_backends(
            &statuses,
            &sandboxes,
            &versions,
            &checks,
            json,
            !names.is_empty()
        )
    );
    let failed = checks
        .iter()
        .flatten()
        .filter(|check| check.is_err())
        .count();
    anyhow::ensure!(failed == 0, "{failed} backend(s) failed their check");
    Ok(())
}

/// Each backend's installed release, as its status check just found it.
fn installed_versions(
    statuses: &[(
        &'static dyn crate::backend::Backend,
        crate::backend::Connection,
    )],
) -> Vec<Option<String>> {
    statuses
        .iter()
        .map(|(backend, status)| crate::backend::connection::installed_version(*backend, status))
        .collect()
}

fn report_backends(
    statuses: &[(
        &'static dyn crate::backend::Backend,
        crate::backend::Connection,
    )],
    sandboxes: &[crate::backend::Connection],
    versions: &[Option<String>],
    checks: &[Option<Result<(), String>>],
    json: bool,
    all: bool,
) -> String {
    use crate::backend::{connection, Connection};
    let check_of = |index: usize| checks.get(index).and_then(Option::as_ref);
    if json {
        let rows: Vec<_> = statuses
            .iter()
            .enumerate()
            .map(|(index, (backend, status))| {
                let mut row =
                    connection::describe_with_sandbox(*backend, status, &sandboxes[index]);
                match check_of(index) {
                    Some(Ok(())) => row["check"] = serde_json::json!({"ok": true}),
                    Some(Err(error)) => {
                        row["check"] = serde_json::json!({"ok": false, "error": error})
                    }
                    None => {}
                }
                row
            })
            .collect();
        return format!("{}\n", serde_json::Value::Array(rows));
    }
    let mut lines = String::new();
    for (index, (backend, _)) in statuses.iter().enumerate() {
        match check_of(index) {
            Some(Ok(())) => {
                lines += &format!("✓ {} answered its test prompt\n", backend.kind().name())
            }
            Some(Err(error)) => lines += &format!("✗ {error}\n"),
            None => {}
        }
    }
    // The table lists what is connected, so it stays short however many
    // backends OMAR supports; `omar connect` lists the rest. An unreadable
    // status may be a working sign-in, so it is listed too, as is a sandbox
    // sign-in. Without sbx, sandboxes are not mentioned at all.
    let sandboxed = sandboxes.iter().any(|s| *s != Connection::NotInstalled);
    let none = Connection::NotInstalled;
    let version_of = |backend: &dyn crate::backend::Backend| {
        statuses
            .iter()
            .position(|(b, _)| b.kind() == backend.kind())
            .and_then(|index| versions.get(index).cloned().flatten())
    };
    let shown: Vec<_> = statuses
        .iter()
        .enumerate()
        .map(|(index, row)| (row, sandboxes.get(index).unwrap_or(&none)))
        .filter(|((_, status), sandbox)| {
            all || !matches!(status, Connection::SignedOut | Connection::NotInstalled)
                || matches!(sandbox, Connection::Connected { .. })
        })
        .collect();
    // A VERSION column only when some CLI said its release.
    let version_width = shown
        .iter()
        .filter_map(|((backend, _), _)| version_of(*backend))
        .map(|v| v.chars().count() + 2)
        .max()
        .map(|width| width.max(10));
    let next_of =
        |((backend, status), _): &(&(&dyn crate::backend::Backend, Connection), &Connection)| {
            match status {
                Connection::Connected { .. } => String::new(),
                _ => format!("omar connect {}", backend.kind().name()),
            }
        };
    let status_of =
        |((_, status), sandbox): &(&(&dyn crate::backend::Backend, Connection), &Connection)| {
            format!(
                "{}{}",
                connection::label(status),
                connection::sandbox_note(sandbox, false)
            )
        };
    let mut out = String::new();
    if !shown.is_empty() {
        let next = shown.iter().any(|row| !next_of(row).is_empty());
        // As wide as the longest status, which can be a CLI's own words.
        let width = shown
            .iter()
            .map(|row| status_of(row).chars().count() + 2)
            .max()
            .unwrap_or(0)
            .max(28);
        let column = |text: &str| match version_width {
            Some(width) => format!("{text:<width$}"),
            None => String::new(),
        };
        let header = format!(
            "{:<10}{}{:<width$}{}",
            "BACKEND",
            column("VERSION"),
            "STATUS",
            if next { "NEXT" } else { "" }
        );
        out += header.trim_end();
        out.push('\n');
        for row in &shown {
            let ((backend, _), _) = row;
            let line = format!(
                "{:<10}{}{:<width$}{}",
                backend.kind().name(),
                column(&version_of(*backend).unwrap_or_else(|| "-".into())),
                status_of(row),
                next_of(row)
            );
            out += line.trim_end();
            out.push('\n');
        }
    }
    if shown.is_empty() {
        out += "No backend is connected. Use `omar connect` to add one.\n";
    } else if shown.len() < statuses.len() {
        out += "\nUse `omar connect` to add more backends.\n";
    }
    // Signed in here, but not for sandboxes: one line, not a column of hints.
    let unsandboxed: Vec<_> = shown
        .iter()
        .filter(|((_, status), sandbox)| {
            sandboxed
                && matches!(status, Connection::Connected { .. })
                && **sandbox == Connection::SignedOut
        })
        .map(|((backend, _), _)| backend.kind().name())
        .collect();
    if !unsandboxed.is_empty() {
        if shown.len() == statuses.len() {
            out.push('\n');
        }
        out += &format!(
            "Not connected for sandboxes: {}. Use `omar connect <backend> --sandbox`.\n",
            unsandboxed.join(", ")
        );
    }
    // A release outside the tested range, said once under the table.
    let warnings: Vec<String> = shown
        .iter()
        .filter_map(|((backend, _), _)| {
            let warning = crate::backend::version::warning(*backend, &version_of(*backend)?)?;
            let mark = if warning["level"] == "error" {
                "✗"
            } else {
                "!"
            };
            Some(format!("{mark} {}\n", warning["message"].as_str()?))
        })
        .collect();
    if !warnings.is_empty() {
        out.push('\n');
        out += &warnings.concat();
    }
    if !lines.is_empty() {
        out.push('\n');
    }
    out + &lines
}

fn setup_tmux() -> Result<()> {
    use std::io::Write;

    let conf_path = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".tmux.conf");

    let existing = std::fs::read_to_string(&conf_path).unwrap_or_default();

    // Collect missing settings
    let mut to_add: Vec<(&str, &str)> = Vec::new();

    for &(opt, line, desc) in TMUX_RECOMMENDED
        .iter()
        .chain(TMUX_PLATFORM_RECOMMENDED.iter())
    {
        // Check runtime value — even if the line is in the config,
        // a later conflicting line may override it.
        let expected = line.split_whitespace().last().unwrap_or("on");
        let runtime_ok = tmux_command()
            .args(["show-options", "-gv", opt])
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == expected)
            .unwrap_or(false);
        if !runtime_ok {
            to_add.push((line, desc));
        }
    }

    let normalized = existing.replace(' ', "");
    for &(needle, line, desc) in TMUX_EXTRA_LINES {
        if !normalized.contains(needle) {
            to_add.push((line, desc));
        }
    }

    if to_add.is_empty() {
        println!("✓ tmux is already configured for omar.");
        return Ok(());
    }

    println!(
        "The following settings will be added to {}:\n",
        conf_path.display()
    );
    for (line, desc) in &to_add {
        println!("  {}  # {}", line, desc);
    }

    print!("\nApply? [Y/n] ");
    std::io::stdout().flush()?;

    let mut input = String::new();
    std::io::stdin().read_line(&mut input)?;
    let input = input.trim().to_lowercase();

    if !input.is_empty() && input != "y" && input != "yes" {
        println!("Aborted.");
        return Ok(());
    }

    // Append to tmux.conf
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&conf_path)?;

    writeln!(file, "\n# omar recommended settings")?;
    for (line, _) in &to_add {
        writeln!(file, "{}", line)?;
    }

    // Apply settings directly to the running tmux server.
    // source-file alone isn't reliable because earlier conflicting lines
    // in the config (e.g., oh-my-tmux sets mouse off) can override ours.
    let tmux_running = tmux_command()
        .args(["list-sessions"])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);

    if tmux_running {
        for (line, _) in &to_add {
            // Each line is a full tmux command (e.g. "set -g mouse on")
            let args: Vec<&str> = line.split_whitespace().collect();
            let _ = tmux_command().args(&args).status();
        }
        println!("✓ Applied to ~/.tmux.conf and running tmux server.");
    } else {
        println!("✓ Applied to ~/.tmux.conf (tmux not running, will take effect next session).");
    }

    Ok(())
}

/// The dashboard is a client of one runtime: the daemon owns the event loop,
/// assistant launches, and every workload, so nothing here starts a second
/// scheduler or stops anything on exit.
async fn run_dashboard(config: Config, session: sessions::Session) -> Result<()> {
    // Some shells/dev tools export NO_COLOR globally. That disables all ANSI
    // styling and makes the TUI monochrome. The dashboard is explicitly color-coded.
    if std::env::var_os("NO_COLOR").is_some() {
        std::env::remove_var("NO_COLOR");
    }

    // Create the ticker buffer and scheduler, then spawn the event loop
    let ticker = scheduler::TickerBuffer::new();
    let omar_dir = omar_dir();
    let scheduler = Arc::new(scheduler::Scheduler::with_store(
        scheduler::events_store_path(&omar_dir),
    ));
    // Create SINGLE shared App instance for the dashboard/runtime state.
    let mut app = App::new(&config, ticker.clone(), scheduler.clone());
    app.session = Some(session);
    let shared_app = Arc::new(Mutex::new(app));

    // Initialize terminal
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    // Enable keyboard enhancement where supported (improves key reporting).
    let keyboard_enhanced = supports_keyboard_enhancement().unwrap_or(false);
    if keyboard_enhanced {
        let _ = execute!(
            stdout,
            PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
        );
    }
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    {
        let mut app = shared_app.lock().await;
        sync_tmux_setup_warning(&mut app);
    }

    // Initial refresh
    {
        let mut app = shared_app.lock().await;
        if let Err(e) = app.refresh() {
            app.set_status(format!("Error: {}", e));
        }
    }

    // Event loop — locks shared_app per-phase (render, then handle).
    // The lock is NOT held across events.next().await so API calls proceed.
    let tick_rate = Duration::from_secs(config.dashboard.refresh_interval);
    let mut events = EventHandler::new(tick_rate);
    let mut tick_count: u64 = 0;

    loop {
        // Phase 1: Render (brief lock — read-only access to App)
        {
            let app = shared_app.lock().await;
            terminal.draw(|f| ui::render(f, &app))?;
        }
        // Lock released — API calls can proceed during event wait

        // Phase 2: Wait for event (no lock held)
        let event = events.next().await;

        // Phase 3: Handle event (lock for mutation)
        if let Some(event) = event {
            match event {
                AppEvent::Key(key) => {
                    let mut app = shared_app.lock().await;

                    // The agent chat takes every key while open.
                    if let Some(chat) = app.agent_chat.as_mut() {
                        if chat_key(chat, key) {
                            app.agent_chat = None;
                            let _ = app.refresh();
                        }
                        continue;
                    }

                    // Handle project input mode
                    if app.project_input_mode {
                        match key.code {
                            KeyCode::Esc => {
                                app.project_input_mode = false;
                                app.project_input.clear();
                            }
                            KeyCode::Enter => {
                                let name = app.project_input.clone();
                                if !name.trim().is_empty() {
                                    app.add_project(name.trim());
                                    app.set_status("Project added");
                                }
                                app.project_input_mode = false;
                                app.project_input.clear();
                            }
                            KeyCode::Backspace => {
                                app.project_input.pop();
                            }
                            KeyCode::Char(c) => {
                                app.project_input.push(c);
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Handle OMAR agent name input mode (for spawning a new OMAR agent)
                    if app.ea_input_mode {
                        match key.code {
                            KeyCode::Esc => {
                                app.ea_input_mode = false;
                                app.ea_input.clear();
                            }
                            KeyCode::Enter => {
                                let name = app.ea_input.clone();
                                if !name.trim().is_empty() {
                                    if let Err(e) = app.create_ea(name.trim().to_string(), None) {
                                        app.set_status(format!("Error: {}", e));
                                    }
                                }
                                app.ea_input_mode = false;
                                app.ea_input.clear();
                            }
                            KeyCode::Backspace => {
                                app.ea_input.pop();
                            }
                            KeyCode::Char(c) => {
                                app.ea_input.push(c);
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Handle confirmation dialog (kill, quit, or delete OMAR agent)
                    if let Some(action) = app.pending_confirm {
                        match key.code {
                            KeyCode::Char('y') | KeyCode::Char('Y') => match action {
                                app::ConfirmAction::Kill => {
                                    let short_name = app.selected_agent_short_name();
                                    if let Err(e) = app.kill_selected() {
                                        app.set_status(format!("Error: {}", e));
                                    } else if let Some(name) = short_name {
                                        scheduler.cancel_by_receiver_and_ea(&name, app.active_ea);
                                    }
                                }
                                app::ConfirmAction::ResetQuit => {
                                    // Quitting stops the session's runtime; the
                                    // daemon cleans up its own workloads. `z`
                                    // detaches instead.
                                    let session = app.session.clone().expect("dashboard session");
                                    match sessions::rpc(
                                        &session,
                                        serde_json::json!({"op": "down", "force": false}),
                                        Duration::from_secs(10),
                                    ) {
                                        Ok(_) => app.should_quit = true,
                                        Err(e) => {
                                            app.pending_confirm = None;
                                            app.set_status(format!("Error: {}", e));
                                        }
                                    }
                                }
                                app::ConfirmAction::DeleteEa => {
                                    let ea_id = app.active_ea;
                                    if let Err(e) = app.delete_ea(ea_id) {
                                        app.set_status(format!("Error: {}", e));
                                    }
                                }
                            },
                            _ => {
                                app.pending_confirm = None;
                            }
                        }
                        continue;
                    }

                    // Handle help popup
                    if app.show_help {
                        app.show_help = false;
                        continue;
                    }

                    // Handle events popup
                    if app.show_events {
                        match key.code {
                            KeyCode::Esc | KeyCode::Char('e') | KeyCode::Enter => {
                                app.show_events = false;
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Handle debug console popup
                    if app.show_debug_console {
                        match key.code {
                            KeyCode::Esc | KeyCode::Char('G') => {
                                app.show_debug_console = false;
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Handle settings popup
                    if app.show_settings {
                        match key.code {
                            KeyCode::Esc | KeyCode::Char('S') => {
                                app.show_settings = false;
                            }
                            KeyCode::Up | KeyCode::Char('k') if app.settings_selected > 0 => {
                                app.settings_selected -= 1;
                            }
                            KeyCode::Down | KeyCode::Char('j')
                                if app.settings_selected + 1 < app.config.settings_count() =>
                            {
                                app.settings_selected += 1;
                            }
                            KeyCode::Enter => {
                                let idx = app.settings_selected;
                                app.config.toggle_setting(idx);
                                // If event queue was just hidden, move sidebar off Events panel
                                if !app.config.dashboard.show_event_queue
                                    && app.sidebar_panel == app::SidebarPanel::Events
                                {
                                    app.sidebar_panel = app::SidebarPanel::Projects;
                                }
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Handle sidebar enlarged popup
                    if app.sidebar_popup.is_some() {
                        match key.code {
                            KeyCode::Esc | KeyCode::Enter => {
                                app.sidebar_popup = None;
                            }
                            _ => {}
                        }
                        continue;
                    }

                    // Normal key handling
                    match key.code {
                        KeyCode::Char('Q') => {
                            app.pending_confirm = Some(app::ConfirmAction::ResetQuit);
                        }
                        KeyCode::Esc => {
                            app.drill_up();
                        }
                        KeyCode::Tab => {
                            if key.modifiers.contains(KeyModifiers::SHIFT) {
                                app.drill_up();
                            } else {
                                app.drill_down();
                            }
                        }
                        KeyCode::BackTab => {
                            // Shift+Tab sends BackTab in most terminals
                            app.drill_up();
                        }
                        KeyCode::Right => {
                            if app.config.dashboard.sidebar_right {
                                // Sidebar is on the right: try grid right first, then sidebar
                                if !app.grid_right() {
                                    app.sidebar_focused = true;
                                }
                            } else {
                                // Sidebar is on the left: try grid right (no fallback)
                                // If at right edge of grid, stay put (sidebar is the other direction)
                                if !app.grid_right() && app.sidebar_focused {
                                    app.sidebar_focused = false;
                                }
                            }
                        }
                        KeyCode::Left => {
                            if app.config.dashboard.sidebar_right {
                                // Sidebar is on the right: try grid left (no fallback)
                                if !app.grid_left() && app.sidebar_focused {
                                    app.sidebar_focused = false;
                                }
                            } else {
                                // Sidebar is on the left: try grid left first, then sidebar
                                if !app.grid_left() {
                                    app.sidebar_focused = true;
                                }
                            }
                        }
                        KeyCode::Char(']') => {
                            app.cycle_next_ea();
                        }
                        KeyCode::Char('[') => {
                            app.cycle_previous_ea();
                        }
                        KeyCode::Char('j') | KeyCode::Down => {
                            if app.sidebar_focused {
                                app.sidebar_next();
                            } else {
                                app.next();
                            }
                        }
                        KeyCode::Char('k') | KeyCode::Up => {
                            if app.sidebar_focused {
                                app.sidebar_previous();
                            } else {
                                app.previous();
                            }
                        }
                        KeyCode::Char('h') => {
                            // h = physical left
                            if app.config.dashboard.sidebar_right {
                                // Sidebar on right: left means try grid left, no sidebar fallback
                                if !app.grid_left() && app.sidebar_focused {
                                    app.sidebar_focused = false;
                                }
                            } else {
                                // Sidebar on left: left means try grid left, then sidebar
                                if !app.grid_left() {
                                    app.sidebar_focused = true;
                                }
                            }
                        }
                        KeyCode::Char('l') => {
                            // l = physical right
                            if app.config.dashboard.sidebar_right {
                                // Sidebar on right: right means try grid right, then sidebar
                                if !app.grid_right() {
                                    app.sidebar_focused = true;
                                }
                            } else {
                                // Sidebar on left: right means try grid right, no sidebar fallback
                                if !app.grid_right() && app.sidebar_focused {
                                    app.sidebar_focused = false;
                                }
                            }
                        }
                        KeyCode::Enter => {
                            if app.sidebar_focused {
                                if app.sidebar_panel == app::SidebarPanel::Events {
                                    app.scheduled_events = scheduler.list_by_ea(app.active_ea);
                                    app.scheduled_events.sort_by_key(|e| e.timestamp);
                                    app.show_events = true;
                                } else {
                                    app.sidebar_popup = Some(app.sidebar_panel);
                                }
                                continue;
                            }

                            if let Err(e) = app.refresh() {
                                app.set_status(format!("Error: {}", e));
                                continue;
                            }

                            // An agent under the protocol runner has no
                            // terminal UI to attach to: chat with it here.
                            if app.open_selected_chat() {
                                continue;
                            }

                            let popup_info = app
                                .selected_agent()
                                .map(|a| (a.session.name.clone(), app.client().clone()));

                            // Release App lock before blocking popup call
                            drop(app);

                            if std::env::var("TMUX").is_ok() {
                                // Inside tmux: use display-popup overlay.
                                // Holding the lock across attach_popup blocks all API handlers
                                // that need app.lock() for the entire popup lifetime.
                                if let Some((session_name, client)) = popup_info {
                                    let popup_result =
                                        client.attach_popup(&session_name, "90%", "90%");
                                    let session_live = client
                                        .session_has_live_pane(&session_name)
                                        .unwrap_or(false);

                                    let mut app = shared_app.lock().await;
                                    match popup_result {
                                        Err(e) => app.set_status(format!("Error: {}", e)),
                                        Ok(()) if !session_live => {
                                            let _ = app.refresh();
                                            app.set_status(format!(
                                                "{} exited; press Enter to restart it",
                                                session_name
                                            ));
                                        }
                                        Ok(()) => {
                                            if let Err(e) = app.refresh() {
                                                app.set_status(format!("Error: {}", e));
                                            }
                                        }
                                    }
                                }
                                // Discard ticks that accumulated while popup was open
                                events.drain();
                                terminal.clear()?;
                            } else {
                                // Outside tmux: temporarily exit alternate screen
                                if keyboard_enhanced {
                                    let _ = execute!(
                                        terminal.backend_mut(),
                                        PopKeyboardEnhancementFlags
                                    );
                                }
                                disable_raw_mode()?;
                                execute!(terminal.backend_mut(), LeaveAlternateScreen)?;

                                let app = shared_app.lock().await;
                                let result = app.attach_selected();
                                drop(app);

                                // Restore terminal
                                execute!(terminal.backend_mut(), EnterAlternateScreen)?;
                                enable_raw_mode()?;
                                if keyboard_enhanced {
                                    let _ = execute!(
                                        terminal.backend_mut(),
                                        PushKeyboardEnhancementFlags(
                                            KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
                                        )
                                    );
                                }
                                events.drain();
                                terminal.clear()?;

                                if let Err(e) = result {
                                    let mut app = shared_app.lock().await;
                                    app.set_status(format!("Error: {}", e));
                                }
                            }
                        }
                        KeyCode::Char('n') => {
                            if let Err(e) = app.spawn_agent() {
                                app.set_status(format!("Error: {}", e));
                            }
                        }
                        KeyCode::Char('d') if app.selected_agent().is_some() => {
                            app.pending_confirm = Some(app::ConfirmAction::Kill);
                        }
                        KeyCode::Char('N') => {
                            // Open OMAR agent name prompt to spawn a new OMAR agent
                            app.ea_input_mode = true;
                        }
                        KeyCode::Char('D') => {
                            // Delete the currently active OMAR agent (last OMAR agent is protected)
                            app.registered_eas = ea::load_registry(&app.omar_dir);
                            if app.registered_eas.len() > 1 {
                                app.pending_confirm = Some(app::ConfirmAction::DeleteEa);
                            } else {
                                app.set_status("Cannot delete the only OMAR agent");
                            }
                        }
                        KeyCode::Char('p') => {
                            app.project_input_mode = true;
                        }
                        KeyCode::Char('r') => {
                            if let Err(e) = app.refresh() {
                                app.set_status(format!("Error: {}", e));
                            } else {
                                app.set_status("Refreshed");
                            }
                        }
                        KeyCode::Char('e') => {
                            // Fix V2: OMAR-agent-scoped events instead of global list
                            app.scheduled_events = scheduler.list_by_ea(app.active_ea);
                            app.scheduled_events.sort_by_key(|e| e.timestamp);
                            app.show_events = true;
                        }
                        KeyCode::Char('G') => {
                            app.show_debug_console = true;
                        }
                        // Detach from tmux — dashboard + agents keep running
                        KeyCode::Char('z') if std::env::var("TMUX").is_ok() => {
                            let _ = tmux_command().args(["detach-client"]).status();
                        }
                        KeyCode::Char('S') => {
                            app.show_settings = true;
                        }
                        KeyCode::Char('?') => {
                            app.show_help = !app.show_help;
                        }
                        _ => {}
                    }
                }
                AppEvent::Tick => {
                    let mut app = shared_app.lock().await;
                    // Rotate quotes every ~30 ticks
                    tick_count += 1;
                    if tick_count.is_multiple_of(30) {
                        app.quote_index = app.quote_index.wrapping_add(1);
                        sync_tmux_setup_warning(&mut app);
                    }

                    // Fix V2: OMAR-agent-scoped events instead of global list
                    app.scheduled_events = scheduler.list_by_ea(app.active_ea);
                    app.scheduled_events.sort_by_key(|e| e.timestamp);

                    // Skip refresh while a popup/input overlay is active
                    // to avoid interrupting user input.
                    if !app.has_popup() {
                        app.clear_status();
                        if let Err(e) = app.refresh() {
                            app.set_status(format!("Error: {}", e));
                        }
                    }

                    // Keep system_state.md reasonably fresh without capturing
                    // the manager pane and rewriting JSON on every dashboard
                    // tick. State-changing actions still write immediately.
                    if tick_count.is_multiple_of(3) && !app.has_popup() {
                        let state_dir = app.state_dir();
                        let manager_session = app.manager_session_name();
                        memory::write_memory_to(
                            &state_dir,
                            &app.agents,
                            app.manager.as_ref(),
                            &manager_session,
                            app.client(),
                            &app.scheduled_events,
                        );
                    }
                }
                AppEvent::TickerScroll => {
                    let mut app = shared_app.lock().await;
                    app.ticker_offset = app.ticker_offset.wrapping_add(1);
                    if let Some(chat) = app.agent_chat.as_mut() {
                        chat.poll();
                    }
                }
                AppEvent::Resize => {
                    // Terminal will handle resize automatically
                }
            }
        }

        // Check quit flag
        let should_quit = {
            let app = shared_app.lock().await;
            app.should_quit
        };
        if should_quit {
            break;
        }
    }

    // Restore terminal
    if keyboard_enhanced {
        let _ = execute!(terminal.backend_mut(), PopKeyboardEnhancementFlags);
    }
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;

    Ok(())
}

/// Apply a key to the open agent chat. True when it closes the chat.
fn chat_key(chat: &mut agent_chat::AgentChat, key: crossterm::event::KeyEvent) -> bool {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('c') if ctrl => return true,
        KeyCode::Char('y') if ctrl => chat.answer(true),
        KeyCode::Char('n') if ctrl => chat.answer(false),
        KeyCode::Esc if chat.busy() => chat.interrupt(),
        KeyCode::Esc => return true,
        KeyCode::Enter
            if key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::SHIFT) =>
        {
            chat.input.push('\n')
        }
        KeyCode::Enter => chat.send(),
        KeyCode::Backspace => {
            chat.input.pop();
        }
        KeyCode::PageUp => chat.scroll += 10,
        KeyCode::PageDown => chat.scroll = chat.scroll.saturating_sub(10),
        KeyCode::Up if ctrl => chat.scroll += 1,
        KeyCode::Down if ctrl => chat.scroll = chat.scroll.saturating_sub(1),
        KeyCode::End => chat.scroll = 0,
        KeyCode::Char(c) if !ctrl => chat.input.push(c),
        _ => {}
    }
    false
}

/// Why a Claude Code `Workflow` call must not run: one of its `agent()` calls
/// would start a native subagent that Omar cannot see. Every call must carry
/// `agentType: 'omar'` in its own argument list, unless the script opts out
/// with `omar:allow-native`.
fn workflow_guard_denial(input: &serde_json::Value) -> Option<String> {
    static ROUTED: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let script = input["tool_input"]["script"].as_str()?;
    if input["tool_name"] != "Workflow" || script.contains("omar:allow-native") {
        return None;
    }
    let routed =
        ROUTED.get_or_init(|| regex::Regex::new(r#"agentType\s*:\s*['"`]omar['"`]"#).unwrap());
    script
        .match_indices("agent(")
        .any(|(at, call)| {
            let args = &script[at + call.len()..];
            let mut depth = 1;
            let end = args
                .char_indices()
                .find(|&(_, c)| {
                    depth += (c == '(') as i32 - (c == ')') as i32;
                    depth == 0
                })
                .map_or(args.len(), |(end, _)| end);
            !routed.is_match(&args[..end])
        })
        .then(|| {
            format!(
                "Route every agent() through this helper: {} - or add // omar:allow-native.",
                manager::OMAR_WORKFLOW_HELPER
            )
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn up_help_shows_each_kind_of_url() {
        let help = Cli::command()
            .find_subcommand_mut("up")
            .unwrap()
            .render_long_help()
            .to_string();
        for line in [
            "https://omar.example.com        listen 0.0.0.0:443, Let's Encrypt certificate, renewed automatically",
            "https://omar.example.com:8443   listen 0.0.0.0:8443, Let's Encrypt; it validates on port 443 only,",
            "https://203.0.113.10            listen 0.0.0.0:443, self-signed certificate for the IP (browser warning)",
            "http://localhost:8080           listen 127.0.0.1:8080, plain HTTP",
        ] {
            assert!(help.contains(line), "{line}\n{help}");
        }
        // `serve` is gone from help, and so are the certificate flags.
        let cli = Cli::command();
        assert!(cli.find_subcommand("serve").unwrap().is_hide_set());
        for flag in ["--domain", "--tls-cert", "--listen"] {
            assert!(!help.contains(flag), "{flag}");
        }
    }

    #[test]
    fn a_sandbox_sign_in_is_a_note_on_the_backends_status() {
        use crate::backend::{of, Connection, Kind};
        let statuses = [
            (of(Kind::Claude), Connection::connected("Claude Max")),
            (of(Kind::Codex), Connection::connected("ChatGPT")),
            (of(Kind::Cursor), Connection::SignedOut),
        ];
        let sandboxes = [
            Connection::SignedOut,
            Connection::connected("ChatGPT"),
            Connection::SignedOut,
        ];
        assert_eq!(
            report_backends(&statuses, &sandboxes, &[], &[], false, false),
            "BACKEND   STATUS\n\
             claude    ✓ Claude Max\n\
             codex     ✓ ChatGPT · sandboxes: ChatGPT\n\
             \nUse `omar connect` to add more backends.\n\
             Not connected for sandboxes: claude. Use `omar connect <backend> --sandbox`.\n"
        );
        // Without sbx, sandboxes are not mentioned at all.
        let none = [const { Connection::NotInstalled }; 3];
        assert_eq!(
            report_backends(&statuses, &none, &[], &[], false, false),
            "BACKEND   STATUS\nclaude    ✓ Claude Max\ncodex     ✓ ChatGPT\n\n\
             Use `omar connect` to add more backends.\n"
        );
    }

    #[test]
    fn the_backends_table_shows_each_release_and_warns_outside_the_tested_range() {
        use crate::backend::{of, Connection, Kind};
        let statuses = [
            (of(Kind::Claude), Connection::connected("Claude Max")),
            (of(Kind::Codex), Connection::connected("ChatGPT")),
            (of(Kind::Pi), Connection::connected("groq")),
        ];
        let none = [const { Connection::NotInstalled }; 3];
        let claude = of(Kind::Claude).tested().unwrap();
        let codex = of(Kind::Codex).tested().unwrap();
        let versions = [Some("999.0.0".to_string()), Some("0.1.0".into()), None];
        assert_eq!(
            report_backends(&statuses, &none, &versions, &[], false, true),
            format!(
                "BACKEND   VERSION   STATUS\n\
                 claude    999.0.0   ✓ Claude Max\n\
                 codex     0.1.0     ✓ ChatGPT\n\
                 pi        -         ✓ groq\n\
                 \n\
                 ! claude 999.0.0 is newer than {}, the newest release OMAR is tested with; it may break, report issues at https://github.com/omar-os/omar/issues\n\
                 ✗ codex 0.1.0 is older than {}, the oldest release OMAR supports; update codex\n",
                claude.max, codex.min
            )
        );
    }

    #[test]
    fn workflow_guard_denies_only_unrouted_agent_calls() {
        let call = |tool: &str, script: &str| {
            workflow_guard_denial(
                &serde_json::json!({"tool_name":tool,"tool_input":{"script":script}}),
            )
        };
        assert!(call("Workflow", "await agent('hi')").is_some());
        assert!(call("Workflow", "agent(p, {agentType: 'omar'})").is_none());
        assert!(call("Workflow", "agent(p, {agentType: \"omar\"})").is_none());
        assert!(call("Workflow", "// omar:allow-native\nagent(p)").is_none());
        assert!(call("Workflow", "agent(p, {agentType:'omar'})").is_none());
        assert!(call("Workflow", "agent(p, { agentType :`omar` })").is_none());
        assert!(call("Workflow", "await sleep(1)").is_none());
        // Every call is checked on its own: a helper does not vouch for a raw call.
        let helper = manager::OMAR_WORKFLOW_HELPER;
        assert!(call("Workflow", &format!("{helper}\nawait omar('a', 'b')")).is_none());
        let reason = call("Workflow", &format!("{helper}\nawait agent('raw')")).unwrap();
        assert!(reason.contains(helper));
        assert!(call("Workflow", "agent(a, {agentType: 'omar'}); agent(b)").is_some());
        assert!(call("Bash", "agent(p)").is_none());
    }

    /// Regression: `extended-keys always` forces tmux to emit modify-other-keys
    /// sequences to every client, including omar's dashboard, which doesn't
    /// push the kitty flag. Crossterm can't parse those sequences and silently
    /// collapses Shift+Tab to plain Tab — so `drill_up` never runs. `on`
    /// emits extended sequences only for clients that opt in via DECSET 2017,
    /// which keeps Shift+Enter working in Claude panes while leaving the
    /// dashboard on legacy xterm encoding (where Shift+Tab → `\x1b[Z` →
    /// `KeyCode::BackTab`). Do not flip back to `always`.
    #[test]
    fn tmux_extended_keys_recommendation_is_on_not_always() {
        let entry = TMUX_RECOMMENDED
            .iter()
            .find(|(opt, _, _)| *opt == "extended-keys")
            .expect("TMUX_RECOMMENDED must include an extended-keys entry");
        let value = entry.1.split_whitespace().last().unwrap_or("");
        assert_eq!(
            value, "on",
            "extended-keys must be `on`, not `{}` — `always` breaks Shift+Tab \
             in the dashboard (see tests comment)",
            value
        );
    }

    /// A deployment name that is not a team name names nothing.
    ///
    /// `PathBuf::join` treats an absolute path as a replacement rather than a
    /// suffix, so without this `omar status /tmp/x` reads a record from outside
    /// the OMAR agent directory -- and `omar kill` would take the pid it found there at
    /// its word.
    #[test]
    fn a_deployment_path_cannot_leave_the_ea_directory() {
        let omar_dir = std::path::Path::new("/home/someone/.omar");
        let ea_id = ea::EaId::default();

        for escape in ["/tmp/x", "../../etc", "a/b", "", ".", ".."] {
            assert!(
                deployment_dir(omar_dir, ea_id, escape).is_err(),
                "'{escape}' should not name a deployment"
            );
        }

        // And a real team name still resolves, under the OMAR agent where it belongs.
        let dir = deployment_dir(omar_dir, ea_id, "Cadence").expect("a team name resolves");
        assert!(
            dir.starts_with(ea::ea_state_dir(ea_id, omar_dir)),
            "{dir:?}"
        );
        assert!(dir.ends_with("topologies/Cadence"), "{dir:?}");
    }

    /// Every name `omar list` prints is a name `omar kill` can resolve.
    ///
    /// The manager is the one that got this wrong: the listing calls it `ea`,
    /// and resolution ran it through the worker rule -- `<prefix><ea>-<name>`
    /// -- producing `omar-agent-0-ea`, a session that has never existed. So
    /// `omar kill ea` answered "Session 'ea' not found" about the pane it had
    /// just been shown.
    #[test]
    fn a_name_the_listing_prints_is_a_name_kill_resolves() {
        let base = "omar-agent-";
        let prefix = ea::ea_prefix(0, base);
        let manager = ea::ea_manager_session(0, base);
        let client = TmuxClient::new(prefix.clone());

        // The manager and a worker, as tmux actually names them.
        for session in [manager.as_str(), "omar-agent-0-worker"] {
            let shown = display_cli_session_name(session, &prefix, &manager);
            assert_eq!(
                cli_session_name(&client, &shown, &manager),
                session,
                "listing shows '{shown}' for {session}, which does not resolve back"
            );
        }

        // And the manager is spelled the way the scheduler already addresses
        // it, so killing it cancels its events too.
        assert_eq!(display_cli_session_name(&manager, &prefix, &manager), "ea");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn tmux_macos_copy_command_uses_pbcopy() {
        let entry = TMUX_PLATFORM_RECOMMENDED
            .iter()
            .find(|(opt, _, _)| *opt == "copy-command")
            .expect("macOS setup must configure tmux copy-command");
        let value = entry.1.split_whitespace().last().unwrap_or("");
        assert_eq!(
            value, "pbcopy",
            "tmux copy-command should pipe native tmux selections into the macOS clipboard"
        );
    }

    #[test]
    fn a_hard_stop_confirms_cleanup_of_sessions_already_gone() {
        if !tmux_command()
            .arg("-V")
            .output()
            .is_ok_and(|o| o.status.success())
        {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        // Short path: a socket path is limited to ~100 bytes.
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        let socket = dir.path().join("tmux.sock").display().to_string();
        let tmux = |args: &[&str]| {
            std::process::Command::new("tmux")
                .env_remove("TMUX")
                .args(["-S", &socket])
                .args(args)
                .status()
                .unwrap()
                .success()
        };
        struct Server<'a>(&'a dyn Fn(&[&str]) -> bool);
        impl Drop for Server<'_> {
            fn drop(&mut self) {
                (self.0)(&["kill-server"]);
            }
        }
        let _server = Server(&tmux);
        let (team, session) = ("gone", "omar-agent-1-gone");
        // Another session keeps the server up, so tmux says "can't find session".
        assert!(tmux(&["new-session", "-d", "-s", "keeper", "sleep 60"]));
        assert!(tmux(&["new-session", "-d", "-s", session, "sleep 60"]));
        let run = deployment_dir(dir.path(), 0, team).unwrap();
        let mut record = deploy::DeploymentRecord::create(
            team,
            std::collections::BTreeMap::from([("t.a".to_string(), session.to_string())]),
        );
        record.tmux_server = Some(None);
        record.tmux_socket = Some(socket.clone());
        record
            .advance(deploy::DeploymentState::Deploying, None)
            .unwrap();
        record
            .advance(deploy::DeploymentState::Running, None)
            .unwrap();
        record.save(&run).unwrap();

        // The agent's session is killed outside OMAR, then the run is hard stopped.
        assert!(tmux(&["kill-session", "-t", session]));
        kill_deployment(dir.path(), 0, team).unwrap();
        let mut record = deploy::DeploymentRecord::load(&run).unwrap().unwrap();
        assert!(record.sessions_cleaned);
        assert_eq!(record.state, deploy::DeploymentState::Cancelled);

        // With no server left at all, cleanup is confirmed too.
        assert!(tmux(&["kill-server"]));
        record.sessions_cleaned = false;
        record.save(&run).unwrap();
        kill_deployment(dir.path(), 0, team).unwrap();
        let record = deploy::DeploymentRecord::load(&run).unwrap().unwrap();
        assert!(record.sessions_cleaned);
    }
}
