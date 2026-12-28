use anyhow::{anyhow, Context, Result};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

use super::Session;

/// Bound how long a newly launched backend may take to publish its channel.
#[derive(Debug, Clone)]
pub struct DeliveryOptions {
    pub startup_timeout: Duration,
    pub poll_interval: Duration,
}

impl Default for DeliveryOptions {
    fn default() -> Self {
        Self {
            startup_timeout: Duration::from_secs(15),
            poll_interval: Duration::from_millis(100),
        }
    }
}

fn tail_pane_lines(output: String, lines: i32) -> String {
    if lines <= 0 {
        return output;
    }

    let limit = lines as usize;
    let had_trailing_newline = output.ends_with('\n');
    let mut selected: Vec<&str> = output.lines().rev().take(limit).collect();
    selected.reverse();

    let mut capped = selected.join("\n");
    if had_trailing_newline {
        capped.push('\n');
    }
    capped
}

/// Prefer the launching terminal's geometry; headless launches use a modest
/// 120x40 pane. A forced 200-column canvas makes the first ordinary attachment
/// rewrap a large amount of TUI output before the backend can redraw.
fn agent_dimensions(terminal: Option<(u16, u16)>) -> (u16, u16) {
    terminal
        .filter(|(cols, rows)| (2..=1000).contains(cols) && (2..=1000).contains(rows))
        .unwrap_or((120, 40))
}

/// Session-environment key holding the backend a session was launched with.
const SESSION_BACKEND_VAR: &str = "OMAR_BACKEND";
/// The backend CLI release a session launched with.
const SESSION_BACKEND_VERSION_VAR: &str = "OMAR_BACKEND_VERSION";

/// Session-environment key describing the backend's side channel, if it has one.
const SESSION_DELIVERY_VAR: &str = "OMAR_DELIVERY";
const SESSION_STARTUP_VAR: &str = "@omar_startup_pending";
/// The excerpt of a prompt the session is blocked on; see `tmux::prompt`.
pub(crate) const BLOCKED_PROMPT_VAR: &str = "@omar_blocked_prompt";
/// When a launch began, in Unix seconds, until its backend confirms it has
/// started; see `tmux::prompt`. Apart from `SESSION_STARTUP_VAR`, which a
/// banner on screen clears.
const LAUNCH_SINCE_VAR: &str = "@omar_launch_since";
/// What a started backend's own hook said it waits on its user for: the
/// screen when it said so. See `tmux::prompt`.
const WAITING_VAR: &str = "@omar_waiting";
/// Set while an operator's terminal, one that can type, is attached; its
/// detach means the operator has seen the session.
const ATTACHED_VAR: &str = "@omar_attached";
/// How long a startup navigation key may go unanswered before it is resent.
const STARTUP_KEY_RETRY: Duration = Duration::from_secs(1);
/// How long `wait_backend_ready` watches a backend with no socket to wait
/// for: long enough to see a launch script or a missing command fail.
const LAUNCH_GRACE: Duration = Duration::from_millis(300);

/// What OMAR sets in an agent's environment, and removes from it, beyond
/// what every pane gets. See `TmuxClient::new_session_with_backend_env`.
#[derive(Default)]
pub struct Granted {
    pub set: Vec<(String, Zeroizing<String>)>,
    pub remove: Vec<&'static str>,
}

/// tmux, as one OMAR session sees it.
///
/// Every agent has a tmux server of its own, so that an agent running `tmux
/// kill-server` or `kill-session -a` ends its own terminal and nobody
/// else's: `TMUX` in its pane names a server with nothing else on it. This
/// client is made with the *session's* server and finds each agent's from
/// it: `on` is the one place that maps an agent to its server. The session's
/// server holds the terminal dashboard, and the agents an OMAR from before
/// this started there.
#[derive(Debug, Clone)]
pub struct TmuxClient {
    prefix: String,
    server: Option<Option<String>>,
    socket: Option<String>,
    /// Commands go to `server`/`socket` itself, whichever session they name.
    exact: bool,
}

/// How long a tmux server may take to exit once told to.
const SERVER_EXIT: Duration = Duration::from_secs(5);

/// The directory tmux keeps `-L` sockets in.
fn socket_directory() -> PathBuf {
    std::env::var_os("TMUX_TMPDIR")
        .filter(|dir| !dir.is_empty())
        .and_then(|dir| std::fs::canonicalize(dir).ok())
        .unwrap_or_else(|| std::fs::canonicalize("/tmp").unwrap_or_else(|_| "/tmp".into()))
        .join(format!("tmux-{}", unsafe { libc::getuid() }))
}

/// What the servers of the agents of the session on `server` are named by.
/// Hashed: a socket path is capped near 104 bytes, and an agent that reads
/// its own server's name should not find the session's in it.
fn agent_server_prefix(server: &str) -> String {
    format!("omar.{}.", short_hash(server, 8))
}

fn short_hash(text: &str, length: usize) -> String {
    use sha2::{Digest, Sha256};
    format!("{:x}", Sha256::digest(text.as_bytes()))[..length].to_string()
}

/// The variables in what `show-environment -s` prints: `NAME="value"; export
/// NAME;`, with a backslash before each `$`, backquote, `"` and backslash.
fn parse_environment(printed: &str) -> Vec<(String, String)> {
    let mut variables = Vec::new();
    let mut rest = printed;
    while let Some((name, after)) = rest.split_once("=\"") {
        let mut value = String::new();
        let mut chars = after.char_indices();
        let mut end = after.len();
        while let Some((at, c)) = chars.next() {
            match c {
                '"' => {
                    end = at + 1;
                    break;
                }
                '\\' => value.extend(chars.next().map(|(_, c)| c)),
                c => value.push(c),
            }
        }
        // A removed variable is a line of its own: `unset NAME;`.
        let name = name.rsplit('\n').next().unwrap_or(name);
        variables.push((name.to_string(), value));
        rest = after[end..].split_once('\n').map_or("", |(_, rest)| rest);
    }
    variables
}

/// Whether the tmux server named `name` is `session_server` or one of its
/// agents'.
pub fn serves(session_server: &str, name: &str) -> bool {
    name == session_server || name.starts_with(&agent_server_prefix(session_server))
}

/// The tmux server of the OMAR session this process belongs to, by name. An
/// agent's environment does not name it, so there it is read from the
/// session's own record.
pub fn session_server() -> Option<String> {
    std::env::var("OMAR_TMUX_SERVER")
        .ok()
        .or_else(crate::sessions::recorded_tmux_server)
        .map(|server| server.trim().to_string())
        .filter(|server| !server.is_empty())
}

/// An agent name as tmux will store it.
///
/// tmux reads `.` in a target as the window/pane separator, so a name carrying
/// one has to be flattened first: `new-session -s a.b` silently creates `a_b`,
/// and every later lookup for `a.b` then misses. Team instances qualify their
/// agents as `instance.agent`, which makes this the only spelling that
/// survives a round trip.
pub fn flatten_agent_name(agent: &str) -> String {
    agent.replace('.', "_")
}

#[cfg(test)]
thread_local! {
    pub(super) static TEST_TMUX: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

/// tmux on the session's own server, which holds no agent: see `TmuxClient`.
pub fn tmux_command() -> Command {
    let mut command = tmux_command_for_server(session_server().as_deref());
    // Ordinary interactive operations retain the caller's tmux context.
    if let Some(tmux) = std::env::var_os("TMUX") {
        command.env("TMUX", tmux);
    }
    command
}

/// tmux on the server of the pane this process runs in.
pub fn pane_command() -> Command {
    let mut command = tmux_command_for_server(None);
    if let Some(tmux) = std::env::var_os("TMUX") {
        command.env("TMUX", tmux);
    }
    command
}

fn tmux_command_for_server(server: Option<&str>) -> Command {
    #[cfg(test)]
    if let Some(path) = TEST_TMUX.with(|path| path.borrow().clone()) {
        return Command::new(path);
    }
    let mut cmd = Command::new("tmux");
    cmd.env_remove("TMUX");
    // A server passes on the environment it is started from, and an agent
    // has no use for the name of any server but its own.
    cmd.env_remove("OMAR_TMUX_SERVER");
    if let Some(server) = server {
        let server = server.trim();
        if !server.is_empty() {
            cmd.args(["-L", server]);
        }
    }
    cmd
}

/// The tmux hooks, on attach and on detach, that clear what a backend's
/// session waits on once an operator has attached to it and detached again:
/// by `tmux attach` or in Mission Control's terminal alike, as both attach a
/// tmux client. A read-only viewer is no operator. A detached client's
/// formats are gone in the detach hook, so its attach records that it could
/// type.
fn seen_hooks() -> [String; 2] {
    [
        format!("if-shell -F '#{{client_readonly}}' '' 'set-option {ATTACHED_VAR} 1'"),
        format!(
            "if-shell -F '#{{{ATTACHED_VAR}}}' 'set-option -u {ATTACHED_VAR} ; \
             set-option -u {WAITING_VAR} ; set-option -u {LAUNCH_SINCE_VAR}'"
        ),
    ]
}

/// `target` as tmux stores it: a dot is part of a name until a colon ends it.
fn stored_name(target: &str) -> String {
    if target.contains(':') {
        target.to_string()
    } else {
        flatten_agent_name(target)
    }
}

fn exact_session_target(target: &str) -> String {
    let target = stored_name(target);
    if target.starts_with('=') || target.contains(':') {
        target
    } else {
        format!("={target}")
    }
}

fn exact_pane_target(target: &str) -> String {
    let target = stored_name(target);
    if target.contains(':') {
        target
    } else if target.starts_with('=') {
        format!("{target}:")
    } else {
        format!("={target}:")
    }
}

/// `server` is the `-L` or `-S` pair naming the server `target` is on.
fn popup_attach_command(target: &str, server: &[String]) -> String {
    let mut command = String::from("env -u TMUX tmux");
    for arg in server {
        command.push(' ');
        command.push_str(arg);
    }
    let popup_target = target.strip_prefix('=').unwrap_or(target);
    command.push_str(" attach-session -t ");
    command.push_str(popup_target);
    command
}

impl TmuxClient {
    pub fn new(prefix: impl Into<String>) -> Self {
        Self {
            prefix: prefix.into(),
            server: None,
            socket: None,
            exact: false,
        }
    }

    /// Pin commands to a recorded server; None explicitly means the default server.
    pub fn on_server(prefix: impl Into<String>, server: Option<String>) -> Self {
        Self {
            prefix: prefix.into(),
            server: Some(server),
            socket: None,
            exact: false,
        }
    }

    pub fn on_socket(socket: String) -> Self {
        Self {
            prefix: String::new(),
            server: Some(None),
            socket: Some(socket),
            exact: false,
        }
    }

    /// The socket of the session's server.
    fn socket_path(&self) -> PathBuf {
        if let Some(socket) = &self.socket {
            return socket.into();
        }
        let name = match &self.server {
            Some(server) => server.clone(),
            None => match (session_server(), std::env::var("TMUX")) {
                (None, Ok(tmux)) if tmux.starts_with('/') => {
                    return tmux.rsplitn(3, ',').last().unwrap_or(&tmux).into();
                }
                (name, _) => name,
            },
        };
        let name = name.filter(|name| !name.trim().is_empty());
        socket_directory().join(name.as_deref().map_or("default", str::trim))
    }

    /// The server at `socket` and no other.
    fn exactly(&self, socket: &Path) -> Self {
        let named = socket.parent() == Some(&socket_directory());
        let text = |part: &std::ffi::OsStr| part.to_string_lossy().into_owned();
        Self {
            prefix: self.prefix.clone(),
            // By name where tmux can: it then makes and checks the directory.
            server: Some(socket.file_name().filter(|_| named).map(text)),
            socket: (!named).then(|| text(socket.as_os_str())),
            exact: true,
        }
    }

    /// The server the agent in `session` is launched on.
    fn agent_server(&self, session: &str) -> Self {
        let shared = self.socket_path();
        let name = shared.file_name().unwrap_or_default().to_string_lossy();
        // As tmux will name it: see `flatten_agent_name`.
        let session = flatten_agent_name(session);
        let own = format!("{}{}", agent_server_prefix(&name), short_hash(&session, 12));
        self.exactly(&shared.with_file_name(own))
    }

    /// The server `target`'s session is on: its own, or the session's for
    /// the dashboard and for an agent an older OMAR started.
    pub fn on(&self, target: &str) -> Self {
        if self.exact {
            return self.clone();
        }
        let session = target.trim_start_matches('=');
        let session = session.split(':').next().unwrap_or(session);
        let own = self.agent_server(session);
        if own.socket_path().exists() {
            return own;
        }
        Self {
            exact: true,
            ..self.clone()
        }
    }

    /// The live servers of this session's agents.
    fn agent_servers(&self) -> Vec<Self> {
        self.agent_sockets()
            .into_iter()
            .filter(|socket| UnixStream::connect(socket).is_ok())
            .map(|socket| self.exactly(&socket))
            .collect()
    }

    /// The session's own server and its agents', each to be asked for all
    /// that is on it, an agent's own tmux sessions included.
    pub fn servers(&self) -> Vec<Self> {
        let mut servers = vec![self.exactly(&self.socket_path())];
        servers.extend(self.agent_servers());
        servers
    }

    /// Their sockets, with those of servers that are gone: tmux leaves them.
    fn agent_sockets(&self) -> Vec<PathBuf> {
        if self.exact {
            return Vec::new();
        }
        let shared = self.socket_path();
        let prefix = agent_server_prefix(&shared.file_name().unwrap_or_default().to_string_lossy());
        let mut sockets: Vec<PathBuf> = shared
            .parent()
            .and_then(|directory| std::fs::read_dir(directory).ok())
            .into_iter()
            .flatten()
            .flatten()
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .map(|entry| entry.path())
            .collect();
        sockets.sort();
        sockets
    }

    /// Keep the session's server running, for the environment it holds: what
    /// every agent starts from, whichever process launches it.
    pub fn hold_session_server(&self) -> Result<()> {
        let server = self.exactly(&self.socket_path());
        server.run(&["start-server", ";", "set-option", "-s", "exit-empty", "off"])?;
        Ok(())
    }

    /// The environment the server passes on; `None` when it is not running.
    fn environment(&self) -> Option<Zeroizing<String>> {
        // `-u`: without a UTF-8 locale, tmux prints `_` for what is not ASCII.
        let output = self
            .command()
            .args(["-u", "show-environment", "-gs"])
            .output()
            .ok()?;
        let printed = Zeroizing::new(output.stdout);
        output
            .status
            .success()
            .then(|| Zeroizing::new(String::from_utf8_lossy(&printed).into_owned()))
    }

    /// Start this agent's server, if none is running, from the environment
    /// the `session`'s servers hold: a parent's own variables, its
    /// credentials among them, are not its worker's.
    fn start(&self, session: &Self, agent: &str) -> Result<()> {
        self.await_exit()?;
        if UnixStream::connect(self.socket_path()).is_ok() {
            return Ok(());
        }
        let mut command = self.command();
        // The session's own first; should that be gone, any agent's.
        let servers = session.servers();
        if let Some(environment) = servers.iter().find_map(Self::environment) {
            command.env_clear().envs(parse_environment(&environment));
            command.env_remove("OMAR_TMUX_SERVER");
            if let Some(directory) = std::env::var_os("TMUX_TMPDIR") {
                command.env("TMUX_TMPDIR", directory);
            }
        }
        let output = command
            .args(["start-server", ";", "set-option", "-s", "exit-empty", "off"])
            .output()
            .context("Failed to execute tmux - is tmux installed?")?;
        anyhow::ensure!(
            output.status.success(),
            "tmux error: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        // The user's tmux.conf may make sessions, which would keep the server
        // from ending with its agent. Not the agent's: another process may be
        // launching it too.
        for made in self.on_this_server()? {
            if made.name != agent {
                let _ = self.kill_session(&made.name);
            }
        }
        Ok(())
    }

    /// Wait out a server whose last session just ended: one still exiting
    /// would swallow the next launch under its name.
    fn await_exit(&self) -> Result<()> {
        let socket = self.socket_path();
        let deadline = Instant::now() + SERVER_EXIT;
        while UnixStream::connect(&socket).is_ok()
            && self.on_this_server()?.is_empty()
            && Instant::now() < deadline
        {
            thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }

    /// End this one server with whatever is on it.
    fn end_server(&self) {
        let socket = self.socket_path();
        if UnixStream::connect(&socket).is_ok() {
            let _ = self.command().arg("kill-server").output();
        }
        let deadline = Instant::now() + SERVER_EXIT;
        while UnixStream::connect(&socket).is_ok() {
            if Instant::now() >= deadline {
                // Its socket is the only way left to reach it.
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
        let _ = std::fs::remove_file(&socket);
    }

    /// End every tmux server of this OMAR session, its agents' and its own.
    pub fn end_servers(&self) {
        for socket in self.agent_sockets() {
            self.exactly(&socket).end_server();
        }
        self.exactly(&self.socket_path()).end_server();
    }

    /// The `-L` or `-S` arguments that name this server.
    pub fn server_args(&self) -> Vec<String> {
        let socket = self.socket_path();
        let exact = self.exactly(&socket);
        match (exact.server.flatten(), exact.socket) {
            (Some(name), _) => vec!["-L".into(), name],
            (None, socket) => vec!["-S".into(), socket.unwrap_or_default()],
        }
    }

    pub fn command(&self) -> Command {
        if let Some(socket) = &self.socket {
            let mut command = tmux_command_for_server(None);
            command.args(["-S", socket]);
            return command;
        }
        match &self.server {
            Some(server) => tmux_command_for_server(server.as_deref()),
            None => tmux_command(),
        }
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// The session an agent runs in.
    pub fn session_for(&self, agent: &str) -> String {
        format!("{}{}", self.prefix, flatten_agent_name(agent))
    }

    /// Run one tmux command, on the server of the session its `-t` names.
    fn run(&self, args: &[&str]) -> Result<String> {
        let target = args.iter().position(|arg| *arg == "-t");
        let output = target
            .and_then(|at| args.get(at + 1))
            .map_or_else(|| self.clone(), |target| self.on(target))
            .command()
            .args(args)
            .output()
            .context("Failed to execute tmux - is tmux installed?")?;

        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            // "no server running" is not an error for list-sessions.
            // Other tmux commands must surface failures to callers.
            if args.first() == Some(&"list-sessions")
                && (stderr.contains("no server running")
                    || stderr.contains("no sessions")
                    || stderr.contains("server exited")
                    || stderr.contains("error connecting to"))
            {
                return Ok(String::new());
            }
            anyhow::bail!("tmux error: {}", stderr);
        }
        Ok(String::from_utf8_lossy(&output.stdout).into())
    }

    /// Run one command line that tmux reads from stdin rather than argv,
    /// each argument single-quoted for tmux's config parser (a bare `;`
    /// still separates commands), so nothing in it is expanded.
    fn run_on_stdin(&self, args: &[&str]) -> Result<()> {
        // Sized up front, so no reallocation leaves an unwiped copy behind.
        let size = args.iter().map(|arg| arg.len() * 5 + 3).sum::<usize>() + 1;
        let mut line = Zeroizing::new(String::with_capacity(size));
        for arg in args {
            if *arg == ";" {
                line.push_str(" ;");
            } else {
                line.push_str(" '");
                for c in arg.chars() {
                    match c {
                        '\'' => line.push_str("'\"'\"'"),
                        c => line.push(c),
                    }
                }
                line.push('\'');
            }
        }
        line.push('\n');
        // `start-server`: with none running yet, `source-file` has nothing to
        // talk to.
        let mut child = self
            .command()
            .args(["start-server", ";", "source-file", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .context("Failed to execute tmux - is tmux installed?")?;
        let written = child
            .stdin
            .take()
            .context("tmux stdin")?
            .write_all(line.as_bytes());
        let output = child.wait_with_output()?;
        written.context("write to tmux")?;
        if !output.status.success() {
            // What tmux says names the line, never its values: they are quoted
            // arguments it could not run, and it does not echo them.
            anyhow::bail!(
                "tmux error: {}",
                crate::redact::text(&String::from_utf8_lossy(&output.stderr))
            );
        }
        Ok(())
    }

    /// List all sessions matching the prefix
    pub fn list_sessions(&self) -> Result<Vec<Session>> {
        let mut sessions = self.list_all_sessions()?;
        sessions.retain(|session| session.name.starts_with(&self.prefix));
        Ok(sessions)
    }

    /// List all sessions (regardless of prefix): the agents', and what is on
    /// the session's own server. A session an agent made for itself is not
    /// one of them.
    pub fn list_all_sessions(&self) -> Result<Vec<Session>> {
        let mut sessions = self.on_this_server()?;
        for server in self.agent_servers() {
            let socket = server.socket_path();
            sessions.extend(
                server
                    .on_this_server()?
                    .into_iter()
                    .filter(|session| self.agent_server(&session.name).socket_path() == socket),
            );
        }
        sessions.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(sessions)
    }

    fn on_this_server(&self) -> Result<Vec<Session>> {
        let output = self.run(&[
            "list-sessions",
            "-F",
            "#{session_name}|#{session_activity}|#{session_attached}|#{pane_pid}",
        ])?;

        if output.is_empty() {
            return Ok(Vec::new());
        }

        let sessions = output
            .lines()
            .filter_map(|line| {
                let parts: Vec<&str> = line.split('|').collect();
                if parts.len() != 4 {
                    return None;
                }
                Some(Session::new(
                    parts[0].to_string(),
                    parts[1].parse().ok()?,
                    parts[2] == "1",
                    parts[3].parse().ok()?,
                ))
            })
            .collect();

        Ok(sessions)
    }

    /// Capture the last N lines of a pane's output, including ANSI escape
    /// sequences (suitable for display in a colored dashboard).
    /// Like every capture, with a run's vault values shown as `[secret NAME]`.
    pub fn capture_pane(&self, target: &str, lines: i32) -> Result<String> {
        let target = exact_pane_target(target);
        let output = self.run(&[
            "capture-pane",
            "-e",
            "-t",
            &target,
            "-p",
            "-S",
            &(-lines).to_string(),
        ])?;
        Ok(crate::redact::text(&output).into_owned())
    }

    /// Capture the last N lines of a pane's output as plain text (no ANSI
    /// escapes). Required for substring matching — e.g. Claude Code renders
    /// its banner as `Claude<ESC>[0m <ESC>[1mCode`, so a raw ANSI capture
    /// would *not* contain the contiguous string "Claude Code".
    pub fn capture_pane_plain(&self, target: &str, lines: i32) -> Result<String> {
        let target = exact_pane_target(target);
        let output = self.run(&[
            "capture-pane",
            "-t",
            &target,
            "-p",
            "-S",
            &(-lines).to_string(),
        ])?;
        Ok(tail_pane_lines(
            crate::redact::text(&output).into_owned(),
            lines,
        ))
    }

    /// Get the name of the command currently running in a pane.
    ///
    /// Returns the executable name (e.g. "opencode", "claude", "zsh").
    pub fn get_pane_command(&self, target: &str) -> Result<String> {
        let target = exact_pane_target(target);
        let output = self.run(&[
            "display-message",
            "-t",
            &target,
            "-p",
            "#{pane_current_command}",
        ])?;
        Ok(output.trim().to_string())
    }

    /// Get the pane process id.
    pub fn get_pane_pid(&self, target: &str) -> Result<u32> {
        let target = exact_pane_target(target);
        let output = self.run(&["display-message", "-t", &target, "-p", "#{pane_pid}"])?;
        output.trim().parse().context("Failed to parse pane pid")
    }

    /// Get the full command line for the process running in a pane.
    pub fn get_pane_process_command(&self, target: &str) -> Result<String> {
        let pid = self.get_pane_pid(target)?;
        let output = Command::new("ps")
            .args(["-p", &pid.to_string(), "-o", "command="])
            .output()
            .context("Failed to execute ps")?;
        if !output.status.success() {
            anyhow::bail!(
                "ps failed: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    }

    /// Get the activity timestamp of a pane.
    ///
    /// Uses `#{window_activity}` — the per-pane `#{pane_activity}` format is
    /// empty on tmux 3.6a (macOS homebrew) unless `monitor-activity` is
    /// enabled, which would break readiness checks entirely. Window activity
    /// is universally populated and tracks the most recent input/output in
    /// the window. Since OMAR worker sessions always have exactly one window
    /// and one pane, window-level granularity is equivalent to pane-level.
    pub fn get_pane_activity(&self, target: &str) -> Result<i64> {
        let target = exact_pane_target(target);
        let output = self.run(&["display-message", "-t", &target, "-p", "#{window_activity}"])?;
        output
            .trim()
            .parse()
            .context("Failed to parse window activity timestamp")
    }

    /// When a session was created, in Unix seconds.
    pub fn session_created(&self, name: &str) -> Option<i64> {
        let target = exact_pane_target(name);
        self.run(&["display-message", "-t", &target, "-p", "#{session_created}"])
            .ok()?
            .trim()
            .parse()
            .ok()
    }

    /// Send keys to a pane
    pub fn send_keys(&self, target: &str, keys: &str) -> Result<()> {
        let target = exact_pane_target(target);
        self.run(&["send-keys", "-t", &target, keys])?;
        Ok(())
    }

    /// Send literal text to a pane.
    ///
    /// For small payloads uses `send-keys -l` directly. For large payloads
    /// (>= 2 KB) writes to a temporary file and uses `load-buffer` +
    /// `paste-buffer` to avoid tmux's internal message-size limit, which
    /// silently drops oversized `send-keys -l` arguments.
    pub const LARGE_PAYLOAD_THRESHOLD: usize = 2048;

    pub fn send_keys_literal(&self, target: &str, text: &str) -> Result<()> {
        let target = exact_pane_target(target);
        if text.len() < Self::LARGE_PAYLOAD_THRESHOLD {
            self.run(&["send-keys", "-t", &target, "-l", "--", text])?;
        } else {
            // Avoid passing large text as a CLI arg; owner-only temp file is
            // removed when `tmp` drops.
            let mut tmp = crate::paths::create_private_temp_file("omar-task", "txt")
                .context("Failed to create temp file for task payload")?;
            tmp.write_all(text.as_bytes())
                .context("Failed to write task to temp file")?;
            let path_str = tmp
                .path()
                .to_str()
                .context("Temp file path is not valid UTF-8")?;
            let server = self.on(&target);
            server.run(&["load-buffer", path_str])?;
            server.run(&["paste-buffer", "-t", &target])?;
        }
        Ok(())
    }

    /// Deliver through the backend channel without reading or editing its composer.
    /// Channel discovery may be retried during startup. A send is attempted only
    /// once: an ambiguous transport error must not duplicate the message.
    pub fn deliver_prompt(&self, session: &str, text: &str, opts: &DeliveryOptions) -> Result<()> {
        self.deliver_prompt_until(session, text, opts, &|| false)
    }

    pub fn deliver_prompt_until(
        &self,
        session: &str,
        text: &str,
        opts: &DeliveryOptions,
        answered: &dyn Fn() -> bool,
    ) -> Result<()> {
        let deadline = Instant::now() + opts.startup_timeout;
        if !answered() {
            self.finish_backend_startup(session, opts.startup_timeout)?;
        }
        loop {
            if answered() {
                return Ok(());
            }
            let backend = self
                .session_backend(session)
                .context("agent backend is not stamped; refusing terminal input")?;
            let pid = self.get_pane_pid(session)?;
            let stamp = self.session_delivery(session);
            if let Some(backend) = crate::backend::by_name(&backend) {
                let target = crate::backend::Target {
                    name: session,
                    pane_pid: pid,
                    stamp: stamp.as_deref(),
                };
                match backend.deliver(&target, text) {
                    Ok(()) => return Ok(()),
                    Err(error) if error.is::<crate::backend::NotReady>() => {
                        // Nothing was sent. Only this condition is safe to
                        // retry automatically.
                    }
                    Err(error) => return Err(error),
                }
            }
            // A relaunch nobody waited for may have died at startup.
            self.check_launch_alive(session)?;
            anyhow::ensure!(
                Instant::now() < deadline,
                "no delivery channel available for {session} ({backend}); composer untouched{}",
                self.waiting_on_prompt(session)
            );
            thread::sleep(opts.poll_interval);
        }
    }

    /// Wait, sending nothing, until the socket a just-launched backend's
    /// launch provisioned (codex app-server, protocol runner) accepts
    /// connections; a backend without one, for `LAUNCH_GRACE`. Delivery
    /// itself resolves startup gates. A pane `launch_session` held because
    /// its process exited fails the wait with what the pane showed.
    pub fn wait_backend_ready(&self, session: &str, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        let socket = self.session_delivery(session).and_then(|stamp| {
            crate::backend::codex::from_stamp(&stamp)
                .or_else(|| crate::backend::managed::from_stamp(&stamp))
        });
        loop {
            self.check_launch_alive(session)?;
            let ready = match &socket {
                Some(socket) => std::os::unix::net::UnixStream::connect(socket).is_ok(),
                None => start.elapsed() >= LAUNCH_GRACE,
            };
            if ready {
                // Launched: from here an exit closes the pane as usual.
                let target = exact_pane_target(session);
                let _ = self.run(&["set-option", "-wu", "-t", &target, "remain-on-exit"]);
                return Ok(());
            }
            anyhow::ensure!(
                start.elapsed() < timeout,
                "{session} did not open its delivery socket within {timeout:?}"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    /// Fail if the session's process has exited: gone, or a pane held by
    /// `launch_session` (until `wait_backend_ready` releases it). A held pane
    /// is read for its error, then closed.
    fn check_launch_alive(&self, session: &str) -> Result<()> {
        let target = exact_pane_target(session);
        let state = match self.run(&[
            "display-message",
            "-p",
            "-t",
            &target,
            "#{pane_dead}|#{pane_dead_status}",
        ]) {
            Ok(state) => state,
            Err(_) if !self.has_session(session)? => {
                anyhow::bail!("{session} exited")
            }
            Err(error) => return Err(error),
        };
        let Some(status) = state.trim().strip_prefix("1|") else {
            return Ok(());
        };
        let output = self
            .run(&["capture-pane", "-p", "-J", "-S", "-", "-t", &target])
            .unwrap_or_default();
        let _ = self.kill_session(session);
        let output = output
            .lines()
            .filter(|line| !line.starts_with("Pane is dead"))
            .collect::<Vec<_>>()
            .join("\n");
        anyhow::bail!("{session} exited (status {status}): {}", output.trim())
    }

    fn startup_state(&self, session: &str, option: &str) -> Option<String> {
        let value = self
            .run(&[
                "show-options",
                "-qv",
                "-t",
                exact_session_target(session).trim_start_matches('='),
                option,
            ])
            .ok()?;
        let value = value.trim();
        (!value.is_empty()).then(|| value.to_owned())
    }

    /// The screen of a prompt the session waits on, as `PromptWatch` recorded
    /// it; `None` while it is not blocked on one.
    pub fn blocked_on_prompt(&self, session: &str) -> Option<String> {
        self.startup_state(session, BLOCKED_PROMPT_VAR)
    }

    /// Said after an error, when the session waits on a prompt: the reason.
    fn waiting_on_prompt(&self, session: &str) -> String {
        self.blocked_on_prompt(session)
            .map(|excerpt| {
                format!("; it is waiting on a prompt only the operator can answer (attach to its terminal):\n{excerpt}")
            })
            .unwrap_or_default()
    }

    pub(crate) fn set_blocked_on_prompt(&self, session: &str, excerpt: Option<&str>) -> Result<()> {
        let target = exact_session_target(session);
        let target = target.trim_start_matches('=');
        match excerpt {
            Some(excerpt) => self.run(&["set-option", "-t", target, BLOCKED_PROMPT_VAR, excerpt]),
            None => self.run(&["set-option", "-u", "-t", target, BLOCKED_PROMPT_VAR]),
        }
        .map(drop)
    }

    /// When the session's launch began, while its backend has yet to
    /// confirm it started.
    pub(crate) fn launch_since(&self, session: &str) -> Option<u64> {
        self.startup_state(session, LAUNCH_SINCE_VAR)?.parse().ok()
    }

    pub(crate) fn confirm_launch(&self, session: &str) -> Result<()> {
        let target = exact_session_target(session);
        self.run(&[
            "set-option",
            "-u",
            "-t",
            target.trim_start_matches('='),
            LAUNCH_SINCE_VAR,
        ])
        .map(drop)
    }

    /// The screen a started backend's hook said it waits on its user at;
    /// `None` while it waits on nobody.
    pub(crate) fn waiting_mark(&self, session: &str) -> Option<String> {
        self.startup_state(session, WAITING_VAR)
    }

    pub(crate) fn set_waiting_mark(&self, session: &str, excerpt: Option<&str>) -> Result<()> {
        let target = exact_session_target(session);
        let target = target.trim_start_matches('=');
        match excerpt {
            Some(excerpt) => self.run(&["set-option", "-t", target, WAITING_VAR, excerpt]),
            None => self.run(&["set-option", "-u", "-t", target, WAITING_VAR]),
        }
        .map(drop)
    }

    /// The operator has seen what the session waits on: it waits on nobody
    /// OMAR should tell of, until its backend says so again. What detaching
    /// from it does (see `seen_hooks`), and the dismiss in Mission Control.
    pub(crate) fn operator_saw(&self, session: &str) -> Result<()> {
        let target = exact_session_target(session);
        let target = target.trim_start_matches('=');
        self.run(&[
            "set-option",
            "-u",
            "-t",
            target,
            WAITING_VAR,
            ";",
            "set-option",
            "-u",
            "-t",
            target,
            LAUNCH_SINCE_VAR,
        ])
        .map(drop)
    }

    /// What the pane shows now, without scrollback or escapes.
    pub(crate) fn capture_viewport(&self, session: &str) -> Result<String> {
        self.run(&["capture-pane", "-p", "-t", &exact_pane_target(session)])
    }

    /// Resolve only known launch-time gates, before any protocol prompt is sent.
    /// The launch stamp is cleared permanently once the native TUI is ready;
    /// normal delivery never scans or edits an existing conversation's composer.
    pub(crate) fn finish_backend_startup(&self, session: &str, timeout: Duration) -> Result<()> {
        if self.startup_state(session, SESSION_STARTUP_VAR).as_deref() != Some("1") {
            return Ok(());
        }
        let name = self
            .session_backend(session)
            .context("missing startup backend")?;
        let backend = crate::backend::by_name(&name).context("unknown startup backend")?;
        let target = exact_pane_target(session);
        let pane_pid = self.get_pane_pid(session)?;
        let start = Instant::now();
        // Scheduler deliveries have a zero wait budget. Persist observations
        // so their next poll can advance the handshake without blocking.
        let mut previous = self
            .startup_state(session, "@omar_startup_observed")
            .unwrap_or_default();
        let mut acted_on = self
            .startup_state(session, "@omar_startup_action")
            .unwrap_or_default();
        let mut answered_gate = self.startup_state(session, "@omar_startup_answered");
        // A TUI can paint its dialog before it reads keys, and a key sent then
        // is lost with the screen unchanged. Navigation is recomputed from the
        // screen, so resending it to a screen that still shows the same
        // selection is safe; a confirmation is never resent.
        let mut acted_at = Instant::now();
        loop {
            // Current viewport only: scrollback may contain old dialogs.
            let screen = self.run(&["capture-pane", "-p", "-t", &target])?;
            use std::hash::{Hash, Hasher};
            let mut hash = std::collections::hash_map::DefaultHasher::new();
            screen.hash(&mut hash);
            let observation = format!("{:x}", hash.finish());
            if let Some(gate) = backend.startup_gate(&screen) {
                let unheard = !gate.confirms && acted_at.elapsed() >= STARTUP_KEY_RETRY;
                if observation == previous
                    && (observation != acted_on || unheard)
                    && !gate.keys.is_empty()
                    && answered_gate.as_deref() != Some(gate.id)
                {
                    self.claim_startup_action(session, &gate, &observation, &acted_on)?;
                    acted_on = self
                        .startup_state(session, "@omar_startup_action")
                        .unwrap_or_default();
                    acted_at = Instant::now();
                    answered_gate = self.startup_state(session, "@omar_startup_answered");
                }
            } else if backend.startup_finished(&screen, pane_pid) {
                self.run(&[
                    "set-option",
                    "-u",
                    "-t",
                    exact_session_target(session).trim_start_matches('='),
                    SESSION_STARTUP_VAR,
                ])?;
                return Ok(());
            }
            if observation != previous {
                self.run(&[
                    "set-option",
                    "-t",
                    exact_session_target(session).trim_start_matches('='),
                    "@omar_startup_observed",
                    &observation,
                ])?;
            }
            self.check_launch_alive(session)?;
            anyhow::ensure!(
                start.elapsed() < timeout,
                "{name} startup did not become ready for {session}{}",
                self.waiting_on_prompt(session)
            );
            previous = observation;
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// Compare-and-set inside one tmux command queue, shared by every client
    /// process. A stale reader cannot repeat navigation or confirmation after
    /// another caller advances the startup handshake.
    fn claim_startup_action(
        &self,
        session: &str,
        gate: &crate::backend::StartupGate,
        observation: &str,
        expected_action: &str,
    ) -> Result<()> {
        use crate::manager::shell_single_quote as quote;
        anyhow::ensure!(
            expected_action.bytes().all(|byte| byte.is_ascii_hexdigit()),
            "invalid startup action marker"
        );
        let target = exact_session_target(session);
        let condition = format!(
            "#{{&&:#{{==:#{{@omar_startup_pending}},1}},#{{&&:#{{==:#{{@omar_startup_action}},{expected_action}}},#{{!=:#{{@omar_startup_answered}},{}}}}}}}",
            gate.id,
        );
        let mut commands = format!(
            "set-option -t {} @omar_startup_action {}",
            quote(target.trim_start_matches('=')),
            quote(observation)
        );
        if gate.confirms {
            commands.push_str(&format!(
                " ; set-option -t {} @omar_startup_answered {}",
                quote(target.trim_start_matches('=')),
                quote(gate.id)
            ));
        }
        commands.push_str(&format!(
            " ; send-keys -t {} {}",
            quote(&exact_pane_target(session)),
            gate.keys
                .iter()
                .map(|key| quote(key))
                .collect::<Vec<_>>()
                .join(" ")
        ));
        self.run(&[
            "if-shell",
            "-F",
            "-t",
            &exact_pane_target(session),
            &condition,
            &commands,
        ])?;
        Ok(())
    }

    /// Wait for pane activity to be quiet for `quiet` duration, or until `timeout`.
    /// Returns Ok(()) as soon as the pane becomes stable; returns Ok(()) anyway
    /// after timeout (best-effort — caller should proceed regardless).
    pub fn wait_for_stable(
        &self,
        session: &str,
        quiet: Duration,
        timeout: Duration,
        poll_interval: Duration,
        require_initial_change: bool,
    ) -> Result<()> {
        let start = Instant::now();
        let mut last_activity = self.get_pane_activity(session).unwrap_or(0);
        let mut last_content = self.capture_pane(session, 50).unwrap_or_default();
        let mut saw_change = false;
        let mut last_change = Instant::now();

        while start.elapsed() < timeout {
            thread::sleep(poll_interval);
            let current = self.get_pane_activity(session).unwrap_or(last_activity);
            let content = self
                .capture_pane(session, 50)
                .unwrap_or_else(|_| last_content.clone());
            if current != last_activity || content != last_content {
                saw_change = true;
                last_activity = current;
                last_content = content;
                last_change = Instant::now();
            } else if last_change.elapsed() >= quiet && (!require_initial_change || saw_change) {
                return Ok(());
            }
        }
        // Timed out waiting for stability — proceed anyway
        Ok(())
    }

    /// Wait until pane output contains ALL of the provided markers.
    /// Matching is case-insensitive; returns false on timeout.
    ///
    /// All-match (rather than any-match) semantics matter for backends like
    /// Claude Code v2.1.116, where the product banner paints hundreds of
    /// ms before the input widget is actually ready to accept keystrokes.
    /// Matching on only one of several markers would let the caller fire
    /// Enter into a pane that silently swallows it.
    pub fn wait_for_markers(
        &self,
        session: &str,
        markers: &[&str],
        timeout: Duration,
        poll_interval: Duration,
    ) -> bool {
        if markers.is_empty() {
            return true;
        }
        let needles: Vec<String> = markers.iter().map(|m| m.to_ascii_lowercase()).collect();
        let start = Instant::now();
        if self.finish_backend_startup(session, timeout).is_err() {
            return false;
        }
        // A resumed conversation may never paint the banner; its backend can
        // still know it has started.
        let backend = self
            .session_backend(session)
            .and_then(|name| crate::backend::by_name(&name));
        let pane_pid = self.get_pane_pid(session).ok();
        while start.elapsed() < timeout {
            // A killed session never becomes ready: a hard stop's teardown
            // must not leave this waiting out its timeout.
            if matches!(self.has_session(session), Ok(false)) {
                return false;
            }
            // Use plain capture (no ANSI escapes) so multi-word markers like
            // "Claude Code" match even when the TUI styles each word
            // independently (Claude Code inserts a reset between them).
            if let Ok(content) = self.capture_pane_plain(session, 120) {
                let hay = content.to_ascii_lowercase();
                if needles.iter().all(|needle| hay.contains(needle))
                    || backend
                        .zip(pane_pid)
                        .is_some_and(|(backend, pid)| backend.startup_finished(&content, pid))
                {
                    return true;
                }
            }
            thread::sleep(poll_interval);
        }
        false
    }

    /// Create a new detached session
    pub fn new_session(&self, name: &str, command: &str, workdir: Option<&str>) -> Result<()> {
        self.new_session_with_backend(name, command, workdir, None)
    }

    /// Keep the selected backend through generated shell bootstraps. Raw
    /// commands are classified only by executable position.
    pub(crate) fn new_session_with_backend(
        &self,
        name: &str,
        command: &str,
        workdir: Option<&str>,
        backend: Option<&str>,
    ) -> Result<()> {
        self.new_session_with_backend_env(name, command, workdir, backend, &[], &Granted::default())
    }

    /// `environment` goes on tmux's command line; `granted`, the keys
    /// provided where OMAR runs (`crate::provided`) and the user's own key
    /// (`crate::credential`) never do: when there is any, the whole
    /// `new-session` is sent to tmux on stdin (`source-file -`), so a value is
    /// never in any process's argv, where `ps` would show it. `granted.remove`
    /// names variables the pane's process starts without (`env -u`), as do
    /// the backend's credential variables when its user chose its own login.
    pub(crate) fn new_session_with_backend_env(
        &self,
        name: &str,
        command: &str,
        workdir: Option<&str>,
        backend: Option<&str>,
        environment: &[(String, String)],
        granted: &Granted,
    ) -> Result<()> {
        self.create_session(name, command, workdir, backend, environment, granted, false)
    }

    /// `new_session_with_backend_env` for a caller that then calls
    /// `wait_backend_ready`: held, like `launch_session`, if it exits first.
    pub(crate) fn launch_session_with_backend_env(
        &self,
        name: &str,
        command: &str,
        workdir: Option<&str>,
        backend: Option<&str>,
        environment: &[(String, String)],
        granted: &Granted,
    ) -> Result<()> {
        self.create_session(name, command, workdir, backend, environment, granted, true)
    }

    /// Start an agent whose caller then calls `wait_backend_ready`: its pane
    /// is held if the process exits first, so a backend that dies at startup
    /// leaves its error on screen for that wait to report.
    pub(crate) fn launch_session(
        &self,
        name: &str,
        command: &str,
        workdir: Option<&str>,
        backend: Option<&str>,
    ) -> Result<()> {
        self.create_session(
            name,
            command,
            workdir,
            backend,
            &[],
            &Granted::default(),
            true,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn create_session(
        &self,
        name: &str,
        command: &str,
        workdir: Option<&str>,
        backend: Option<&str>,
        environment: &[(String, String)],
        granted: &Granted,
        hold_on_exit: bool,
    ) -> Result<()> {
        let name = &flatten_agent_name(name);
        let (cols, rows) = agent_dimensions(crossterm::terminal::size().ok());
        let cols = cols.to_string();
        let rows = rows.to_string();
        // An agent's server ends with it, whatever the user's tmux.conf says.
        let mut args = vec!["set-option", "-s", "exit-empty", "on", ";"];
        args.extend(["new-session", "-d", "-s", name, "-x", &cols, "-y", &rows]);

        if let Some(dir) = workdir {
            args.extend(["-c", dir]);
        }

        // The backend decides what its pane is launched with; this only
        // hands tmux what it was given.
        let backend = backend
            .and_then(crate::backend::by_name)
            .or_else(|| crate::backend::detect(command));
        let setup = match backend {
            Some(backend) => backend.prepare_pane(name, command)?,
            None => crate::backend::PaneSetup {
                command: command.to_string(),
                ..Default::default()
            },
        };
        // Its CLI's release, asked beside the launch so a failure can be tied
        // to it; a status check moments ago already knows it.
        let version = backend
            .filter(|backend| crate::backend::ASSISTANT.contains(&backend.kind()))
            .map(|backend| {
                let program = crate::backend::version::program(backend);
                thread::spawn(move || crate::backend::version::launching(program))
            });
        // The credential its backend's agents run on, as the user chose
        // (`crate::credential`): set, or unset so its CLI uses its own login.
        let plan = backend.map(crate::credential::plan).unwrap_or_default();
        let own_vars = backend.map_or(&[][..], |backend| backend.credential_vars());
        // Which variables the keys provided where this OMAR runs are in
        // (`crate::provided`), for what the pane starts in turn; not its
        // backend's, when the pane holds none of them.
        let all_provided = crate::provided::names();
        let provided_names: Vec<String> = all_provided
            .iter()
            .filter(|name| !(plan.withheld && own_vars.contains(&name.as_str())))
            .cloned()
            .collect();
        // None left to name: nor may the tmux server's copy.
        let unnamed = provided_names.is_empty() && !all_provided.is_empty();
        let provided_list = (!provided_names.is_empty())
            .then(|| (crate::provided::VAR.to_string(), provided_names.join(",")));
        let env: Vec<String> = setup
            .env
            .iter()
            .chain(environment)
            .chain(&provided_list)
            .map(|(key, value)| format!("{key}={value}"))
            .collect();
        for value in &env {
            args.extend(["-e", value]);
        }
        // Anything given to this pane outright wins over what follows.
        let given = |key: &str| {
            setup
                .env
                .iter()
                .chain(environment)
                .any(|(set, _)| set == key)
                || granted.set.iter().any(|(set, _)| set == key)
        };
        // A key given otherwise is not the one its label names.
        let unlabelled = plan.labels.is_some_and(given);
        // Keys provided where this OMAR runs, set here rather than left to
        // the tmux server's environment, which a server from an earlier start
        // holds without them. The pane's own backend's are as its plan says.
        let provided: Vec<(String, Zeroizing<String>)> = crate::provided::environment()
            .into_iter()
            .filter(|(key, _)| !own_vars.contains(&key.as_str()))
            .chain(plan.set)
            .filter(|(key, _)| !given(key))
            .filter(|(key, _)| !(unlabelled && key == crate::credential::SOURCE_VAR))
            .collect();
        let granted_env: Vec<Zeroizing<String>> = provided
            .iter()
            .chain(&granted.set)
            .map(|(key, value)| Zeroizing::new(format!("{key}={}", value.as_str())))
            .collect();
        for value in &granted_env {
            args.extend(["-e", value.as_str()]);
        }
        let mut remove: Vec<&str> = granted.remove.clone();
        if unnamed {
            remove.push(crate::provided::VAR);
        }
        for key in plan.remove {
            if !given(key) && !remove.contains(&key) {
                remove.push(key);
            }
        }
        if !remove.is_empty() {
            args.push("env");
            for key in &remove {
                args.extend(["-u", key]);
            }
        }
        // Execute the provided command through a shell so the full string is
        // interpreted consistently (including quoted args and shell metacharacters)
        // instead of relying on tmux's shell-command parser heuristics.
        args.extend(["sh", "-lc", &setup.command]);
        let palette = setup.window_style.as_ref().map(|style| {
            format!(
                "set-option -w -t {} window-style '{style}'",
                crate::manager::shell_single_quote(name)
            )
        });
        if let Some(palette) = &palette {
            // One tmux command queue establishes the palette before the
            // server processes the new pane's terminal-probe output.
            args.extend([
                ";",
                "if-shell",
                "-F",
                "-t",
                name,
                "#{==:#{window-style},default}",
                palette,
            ]);
        }
        let hold = hold_on_exit.then(|| exact_pane_target(name));
        if let Some(hold) = &hold {
            // Same command queue as `new-session`: tmux applies it before it
            // handles the exit of even an instant failure.
            args.extend([";", "set-option", "-w", "-t", hold, "remain-on-exit", "on"]);
        }
        // tmux would store it under another name than its server is found by.
        anyhow::ensure!(
            !name.contains(':'),
            "a session name cannot hold ':': {name}"
        );
        anyhow::ensure!(!self.has_session(name)?, "duplicate session: {name}");
        let server = if self.exact {
            self.clone()
        } else {
            self.agent_server(name)
        };
        let started = if self.exact {
            Ok(())
        } else {
            server.start(self, name)
        };
        let launched = started.and_then(|()| {
            if granted_env.is_empty() {
                server.run(&args).map(drop)
            } else {
                server.run_on_stdin(&args)
            }
        });
        if launched.is_err() && server.on_this_server().is_ok_and(|all| all.is_empty()) {
            server.end_server();
        }
        launched?;
        self.run(&["set-option", "-t", name, "history-limit", "10000"])?;
        // Record which backend this session was launched with. Everything that
        // later needs to know reads it back instead of guessing from the pane,
        // which cannot be done reliably: `#{pane_current_command}` is `node`
        // for any npm-installed backend, and banner text scrolls away.
        if let Some(backend) = backend {
            let _ = self.set_session_backend(name, backend.kind().name());
            let target = exact_session_target(name);
            let target = target.trim_start_matches('=');
            let [attached, detached] = seen_hooks();
            let _ = self.run(&[
                "set-hook",
                "-t",
                target,
                "client-attached",
                &attached,
                ";",
                "set-hook",
                "-t",
                target,
                "client-detached",
                &detached,
            ]);
        }
        if let Some(stamp) = &setup.stamp {
            let _ = self.set_session_delivery(name, stamp);
        }
        if let Some(backend) = backend {
            if backend.has_startup_gates()
                && matches!(
                    backend.readiness(&setup.command),
                    crate::backend::Readiness::Banner(_)
                )
            {
                self.run(&[
                    "set-option",
                    "-t",
                    exact_session_target(name).trim_start_matches('='),
                    SESSION_STARTUP_VAR,
                    "1",
                ])?;
                let now = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
                    .to_string();
                self.run(&[
                    "set-option",
                    "-t",
                    exact_session_target(name).trim_start_matches('='),
                    LAUNCH_SINCE_VAR,
                    &now,
                ])?;
            }
        }
        // Finish channel setup before the launcher can return or exec tmux.
        if let Some(backend) = backend {
            if let Some(stamp) = backend.provision(name, &setup.command)? {
                self.set_session_delivery(name, &stamp)
                    .context("record backend delivery channel")?;
            }
        }
        if let Some(version) = version.and_then(|ask| ask.join().ok().flatten()) {
            let target = exact_session_target(name);
            let _ = self.run(&[
                "set-environment",
                "-t",
                &target,
                SESSION_BACKEND_VERSION_VAR,
                &version,
            ]);
        }
        Ok(())
    }

    /// Stamp the backend name into the session's own environment.
    pub fn set_session_backend(&self, name: &str, backend: &str) -> Result<()> {
        let target = exact_session_target(name);
        self.run(&[
            "set-environment",
            "-t",
            &target,
            SESSION_BACKEND_VAR,
            backend,
        ])?;
        Ok(())
    }

    /// Read one variable out of a session's own environment.
    pub fn session_env(&self, name: &str, var: &str) -> Option<String> {
        let target = exact_session_target(name);
        let output = self.run(&["show-environment", "-t", &target, var]).ok()?;
        let value = output.trim().strip_prefix(&format!("{}=", var))?;
        (!value.is_empty()).then(|| value.to_string())
    }

    /// Record how events reach this session's backend without the input box.
    /// Each backend defines its own stamp; see `crate::backend`.
    pub fn set_session_delivery(&self, name: &str, stamp: &str) -> Result<()> {
        let target = exact_session_target(name);
        self.run(&[
            "set-environment",
            "-t",
            &target,
            SESSION_DELIVERY_VAR,
            stamp,
        ])?;
        Ok(())
    }

    pub fn session_delivery(&self, name: &str) -> Option<String> {
        self.session_env(name, SESSION_DELIVERY_VAR)
    }

    /// The backend CLI release this session launched with, when known.
    pub fn session_backend_version(&self, name: &str) -> Option<String> {
        self.session_env(name, SESSION_BACKEND_VERSION_VAR)
    }

    /// Which backend is running in this session.
    ///
    /// Prefers the stamp written at launch. Falls back to the pane command and
    /// then to the pane process's full argv, so sessions started by an older
    /// OMAR — or attached by hand — are still identified when they can be.
    pub fn session_backend(&self, name: &str) -> Option<String> {
        if let Some(value) = self.session_env(name, SESSION_BACKEND_VAR) {
            return Some(value);
        }

        self.get_pane_command(name)
            .ok()
            .and_then(|command| crate::backend::command_name(&command))
            .or_else(|| {
                self.get_pane_process_command(name)
                    .ok()
                    .and_then(|command| crate::backend::command_name(&command))
            })
            .map(|backend| backend.to_string())
    }

    /// Kill a session
    pub fn kill_session(&self, name: &str) -> Result<()> {
        let target = exact_session_target(name);
        let server = self.on(name);
        if server.socket_path() == self.socket_path() {
            return server.run(&["kill-session", "-t", &target]).map(drop);
        }
        // With what else the agent started there, even deaf to the hangup:
        // with their server gone, nothing would find them again.
        let mut others = Vec::new();
        for session in server.on_this_server().unwrap_or_default() {
            if session.name != flatten_agent_name(name) {
                others.extend(
                    server
                        .session_process_tree(&session.name)
                        .unwrap_or_default(),
                );
            }
        }
        let killed = server.run(&["kill-session", "-t", &target]);
        server.end_server();
        if !others.is_empty() {
            crate::process::signal_tree(&others, "-TERM");
            thread::sleep(Duration::from_millis(500));
            crate::process::signal_tree(&others, "-KILL");
        }
        killed.map(drop)
    }

    /// Stop the assistant and its sidecars, including background children
    /// which may ignore the terminal hangup sent by `kill-session` alone.
    pub fn kill_session_tree(&self, name: &str) -> Result<()> {
        self.has_session(name)?;
        let tree = crate::process::process_tree(self.get_pane_pid(name)?);
        // Capture ownership before closing tmux. Always signal the captured
        // descendants, including when kill-session itself fails.
        let teardown = self.kill_session(name);
        crate::process::signal_tree(&tree, "-TERM");
        thread::sleep(Duration::from_millis(500));
        crate::process::signal_tree(&tree, "-KILL");
        teardown
    }

    /// Capture every pane in every window, including descendant processes.
    pub(crate) fn session_process_tree(&self, name: &str) -> Result<Vec<(u32, String)>> {
        let target = exact_session_target(name);
        let panes = self.run(&[
            "list-panes",
            "-s",
            "-t",
            &target,
            "-F",
            "#{pane_pid}|#{pane_dead}",
        ])?;
        let mut tree = Vec::new();
        for pane in panes.lines() {
            let (pid, dead) = pane.split_once('|').context("invalid tmux pane identity")?;
            if dead == "1" {
                continue;
            }
            tree.extend(crate::process::process_tree(pid.parse()?));
        }
        Ok(tree)
    }

    /// The process of every live pane outside session `except`, on every
    /// server of this OMAR session: no server is none.
    #[cfg(target_os = "macos")]
    pub(crate) fn other_pane_pids(&self, except: &str) -> Result<Vec<u32>> {
        let mut pids = Vec::new();
        for server in self.servers() {
            let output = server
                .command()
                .args([
                    "list-panes",
                    "-a",
                    "-F",
                    "#{session_name}|#{pane_dead}|#{pane_pid}",
                ])
                .output()
                .context("Failed to execute tmux - is tmux installed?")?;
            let stderr = String::from_utf8_lossy(&output.stderr);
            if !output.status.success() {
                anyhow::ensure!(
                    stderr.contains("no server running")
                        || stderr.contains("no current target")
                        || stderr.contains("server exited")
                        || stderr.contains("error connecting to"),
                    "tmux list-panes failed: {stderr}"
                );
                continue;
            }
            for pane in String::from_utf8_lossy(&output.stdout).lines() {
                let mut fields = pane.rsplitn(3, '|');
                let (Some(pid), Some(dead), Some(session)) =
                    (fields.next(), fields.next(), fields.next())
                else {
                    anyhow::bail!("invalid tmux pane identity: {pane}");
                };
                if session != except && dead != "1" {
                    pids.push(pid.parse()?);
                }
            }
        }
        Ok(pids)
    }

    /// Check if a session exists
    pub fn has_session(&self, name: &str) -> Result<bool> {
        let target = exact_session_target(name);
        let result = self
            .on(name)
            .command()
            .args(["has-session", "-t", &target])
            .output()
            .context("Failed to execute tmux")?;

        if result.status.success() {
            return Ok(true);
        }
        let error = String::from_utf8_lossy(&result.stderr);
        if error.contains("can't find session")
            || error.contains("no server running")
            // A server held open with no session on it.
            || error.contains("no current target")
            || error.contains("no sessions")
            // Asked while it shut down after its last session: none left.
            || error.contains("server exited")
            || (error.contains("error connecting to")
                && (error.contains("No such file or directory")
                    || error.contains("Connection refused")))
        {
            return Ok(false);
        }
        anyhow::bail!("tmux session state is unknown: {}", error.trim())
    }

    /// Return true when a tmux session exists and has at least one live pane.
    ///
    /// A user can exit the process inside a pane while tmux keeps the session
    /// around with `remain-on-exit`. `has-session` is still true in that state,
    /// but the session cannot accept input or be attached as a running agent.
    pub fn session_has_live_pane(&self, name: &str) -> Result<bool> {
        let target = exact_session_target(name);
        let result = self
            .on(name)
            .command()
            .args(["list-panes", "-t", &target, "-F", "#{pane_dead}"])
            .output()
            .context("Failed to execute tmux")?;

        if !result.status.success() {
            let stderr = String::from_utf8_lossy(&result.stderr);
            if stderr.contains("can't find")
                || stderr.contains("no server running")
                || stderr.contains("no current target")
                || stderr.contains("no sessions")
                || stderr.contains("server exited")
                || stderr.contains("error connecting to")
            {
                return Ok(false);
            }
            anyhow::bail!("tmux error: {}", stderr);
        }

        Ok(String::from_utf8_lossy(&result.stdout)
            .lines()
            .any(|line| line.trim() != "1"))
    }

    /// Find a session by exact name.
    ///
    /// Unfiltered, unlike `list_sessions`: the caller has already named one
    /// session, and the prefix is for enumerating an OMAR agent's agents rather than
    /// for deciding whether a named one exists. Filtering here could not see
    /// the OMAR agent's own pane at all -- the manager is `<prefix>ea-<id>` where a
    /// worker is `<prefix><ea>-<name>` -- so `ensure_session_not_attached`
    /// called it missing while `has_session`, which asks tmux directly, found
    /// it.
    pub fn get_session(&self, name: &str) -> Result<Option<Session>> {
        let target = exact_session_target(name);
        let sessions = self.on(name).list_all_sessions()?;
        Ok(sessions
            .into_iter()
            .find(|session| exact_session_target(&session.name) == target))
    }

    /// Ensure the session exists and is not currently attached.
    pub fn ensure_session_not_attached(&self, name: &str) -> Result<Session> {
        let session = self
            .get_session(name)?
            .ok_or_else(|| anyhow!("Session '{}' not found", name))?;
        if session.attached {
            anyhow::bail!("Cannot kill attached session")
        }
        Ok(session)
    }

    /// Open a popup attached to a session
    pub fn attach_popup(&self, session: &str, width: &str, height: &str) -> Result<()> {
        let target = exact_session_target(session);
        let command = popup_attach_command(&target, &self.on(session).server_args());
        let status = self
            .command()
            .args(["display-popup", "-E", "-w", width, "-h", height, &command])
            .status()
            .context("Failed to open tmux popup")?;
        if !status.success() {
            anyhow::bail!("tmux popup exited with status {}", status);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A grant reaches the pane's environment through tmux's stdin, intact
    /// whatever it holds, and a removed variable is gone from it.
    #[test]
    fn granted_values_reach_the_pane_over_stdin_and_removed_ones_do_not() {
        if !tmux_command()
            .arg("-V")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        let dir = crate::manager::tests::short_tempdir();
        let client = TmuxClient::on_socket(dir.path().join("s").display().to_string());
        struct Server(TmuxClient);
        impl Drop for Server {
            fn drop(&mut self) {
                self.0.end_servers();
            }
        }
        let _server = Server(client.clone());
        // Everything tmux's parser would otherwise act on.
        let value = "it's \"$HOME\" #{session_name}; ~x \\ %if\nline2";
        let out = dir.path().join("out");
        let granted = Granted {
            set: vec![("GRANTED".into(), Zeroizing::new(value.into()))],
            remove: vec!["OMAR_TEST_FOREIGN_KEY"],
        };
        client
            .new_session_with_backend_env(
                "granted",
                &format!(
                    "printf '%s|%s' \"$GRANTED\" \"${{OMAR_TEST_FOREIGN_KEY-unset}}\" > {}; sleep 30",
                    out.display()
                ),
                None,
                None,
                &[("OMAR_TEST_FOREIGN_KEY".into(), "leaked".into())],
                &granted,
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !out.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        thread::sleep(Duration::from_millis(100));
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            format!("{value}|unset")
        );
    }

    /// A provided key reaches the pane from a tmux server started before it
    /// was set, and anything else given for the same variable wins.
    #[test]
    fn provided_keys_reach_a_pane_on_an_older_server_unless_given_otherwise() {
        if !tmux_command()
            .arg("-V")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        let _env = crate::test_env_lock();
        let dir = crate::manager::tests::short_tempdir();
        let client = TmuxClient::on_socket(dir.path().join("s").display().to_string());
        struct Server(TmuxClient);
        impl Drop for Server {
            fn drop(&mut self) {
                self.0.end_servers();
            }
        }
        let _server = Server(client.clone());
        // The server starts before the keys exist, as a stale one would.
        client.new_session("keeper", "sleep 30", None).unwrap();
        std::env::set_var("OMAR_TEST_PROVIDED_A", "provided-a-value");
        std::env::set_var("OMAR_TEST_PROVIDED_B", "provided-b-value");
        std::env::set_var(
            crate::provided::VAR,
            "OMAR_TEST_PROVIDED_A,OMAR_TEST_PROVIDED_B",
        );
        let out = dir.path().join("out");
        let granted = Granted {
            set: vec![(
                "OMAR_TEST_PROVIDED_B".into(),
                Zeroizing::new("own-b-value".into()),
            )],
            remove: Vec::new(),
        };
        let started = client.new_session_with_backend_env(
            "provided",
            &format!(
                "printf '%s|%s' \"$OMAR_TEST_PROVIDED_A\" \"$OMAR_TEST_PROVIDED_B\" > {}; sleep 30",
                out.display()
            ),
            None,
            None,
            &[],
            &granted,
        );
        std::env::remove_var(crate::provided::VAR);
        std::env::remove_var("OMAR_TEST_PROVIDED_A");
        std::env::remove_var("OMAR_TEST_PROVIDED_B");
        started.unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !out.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        thread::sleep(Duration::from_millis(100));
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            "provided-a-value|own-b-value"
        );
    }

    /// Each credential choice for Claude reaches its agent's pane, on a tmux
    /// server whose own environment holds the provided key (one started
    /// before the choice): the admin's key, the user's own from the vault
    /// with its source named, or neither, so Claude Code uses its login.
    #[test]
    fn each_credential_choice_reaches_a_claude_pane() {
        if !tmux_command()
            .arg("-V")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        use crate::credential::{set_choice, Choice};
        let _env = crate::test_env_lock();
        let dir = crate::manager::tests::short_tempdir();
        let previous_state = std::env::var_os("OMAR_HOME");
        std::env::set_var("OMAR_HOME", dir.path());
        std::env::set_var("ANTHROPIC_API_KEY", "admin-provided-value");
        std::env::set_var(crate::provided::VAR, "ANTHROPIC_API_KEY");
        let client = TmuxClient::on_socket(dir.path().join("s").display().to_string());
        struct Server(TmuxClient);
        impl Drop for Server {
            fn drop(&mut self) {
                self.0.end_servers();
            }
        }
        let _server = Server(client.clone());
        // Its global environment now holds the provided key.
        client.new_session("keeper", "sleep 60", None).unwrap();
        let vault = std::sync::Arc::new(crate::vault::Holder::new(crate::vault::Vault::at(
            &dir.path().join("vault"),
        )));
        vault.create("a test password").unwrap();
        vault.set("backends/claude", b"own-vault-value").unwrap();
        crate::credential::use_vault(vault);
        let claude = crate::backend::by_name("claude").unwrap();
        let pane = |name: &str, granted: &Granted| {
            let out = dir.path().join(name);
            client
                .new_session_with_backend_env(
                    name,
                    &format!(
                        "printf '%s|%s|%s' \"${{ANTHROPIC_API_KEY-unset}}\" \"${{OMAR_CREDENTIAL_SOURCE-unset}}\" \"${{OMAR_PROVIDED_KEYS-unset}}\" > {}; sleep 30",
                        out.display()
                    ),
                    None,
                    Some("claude"),
                    &[],
                    granted,
                )
                .map(|()| out)
        };
        let mut seen = Vec::new();
        for (name, choice) in [
            ("provided", Choice::Provided),
            ("own", Choice::OwnKey),
            ("subscription", Choice::Subscription),
            ("automatic", Choice::Automatic),
        ] {
            set_choice(claude, choice).unwrap();
            seen.push(pane(name, &Granted::default()));
        }
        // A program's grant of the same variable wins, and takes no label.
        let program = Granted {
            set: vec![(
                "ANTHROPIC_API_KEY".into(),
                Zeroizing::new("program-granted-value".into()),
            )],
            remove: Vec::new(),
        };
        seen.push(pane("granted", &program));
        set_choice(claude, Choice::Automatic).unwrap();
        crate::credential::use_vault(std::sync::Arc::new(crate::vault::Holder::new(
            crate::vault::Vault::at(&dir.path().join("none")),
        )));
        std::env::remove_var(crate::provided::VAR);
        std::env::remove_var("ANTHROPIC_API_KEY");
        match previous_state {
            Some(value) => std::env::set_var("OMAR_HOME", value),
            None => std::env::remove_var("OMAR_HOME"),
        }
        let read = |out: &std::path::Path| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !out.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(50));
            }
            thread::sleep(Duration::from_millis(100));
            std::fs::read_to_string(out).unwrap()
        };
        let seen: Vec<String> = seen.into_iter().map(|out| read(&out.unwrap())).collect();
        assert_eq!(
            seen,
            [
                "admin-provided-value|unset|ANTHROPIC_API_KEY",
                // What it starts is not told this key is the admin's.
                "own-vault-value|vault:backends/claude|unset",
                // The server's own copy of the admin's key is gone too.
                "unset|unset|unset",
                // Automatic: the user's own key wins over the admin's.
                "own-vault-value|vault:backends/claude|unset",
                "program-granted-value|unset|unset",
            ]
        );
    }

    /// A session server's client, with its servers ended however a test ends.
    struct Isolated(TmuxClient);
    impl Drop for Isolated {
        fn drop(&mut self) {
            self.0.end_servers();
        }
    }
    impl Isolated {
        fn new() -> Self {
            let name = format!("omar-test-own-{}", uuid::Uuid::new_v4());
            Self(TmuxClient::on_server("", Some(name)))
        }
        fn names(&self) -> Vec<String> {
            let sessions = self.0.list_all_sessions().unwrap();
            sessions.into_iter().map(|session| session.name).collect()
        }
    }

    #[test]
    fn ending_one_agents_tmux_server_leaves_the_others() {
        if !tmux_available() {
            return;
        }
        let tmux = Isolated::new();
        for name in ["one", "two"] {
            tmux.0.new_session(name, "exec sleep 60", None).unwrap();
        }
        assert_eq!(tmux.names(), ["one", "two"]);
        // An agent's own session is neither listed nor mistaken for an agent,
        // even under another's name, and does not outlive its agent.
        let one = tmux.0.on("one");
        for name in ["mine", "two"] {
            one.run(&["new-session", "-d", "-s", name, "sleep 60"])
                .unwrap();
        }
        assert_eq!(tmux.names(), ["one", "two"]);
        one.run(&["kill-server"]).unwrap();
        assert_eq!(tmux.names(), ["two"]);
        assert!(!tmux.0.has_session("one").unwrap());

        // Relaunched at once, on a server that may still be exiting.
        for _ in 0..10 {
            tmux.0.new_session("one", "exec sleep 60", None).unwrap();
            assert!(tmux.0.new_session("one", "exec sleep 60", None).is_err());
            tmux.0.kill_session("one").unwrap();
            assert!(!tmux.0.agent_server("one").socket_path().exists());
        }
        tmux.0.end_servers();
        assert!(tmux.0.agent_sockets().is_empty());
        assert!(tmux.names().is_empty());
    }

    #[test]
    fn a_dotted_name_reaches_its_agent_and_a_colon_is_refused() {
        if !tmux_available() {
            return;
        }
        let tmux = Isolated::new();
        // The terminal dashboard, say, is open.
        tmux.0
            .exactly(&tmux.0.socket_path())
            .run(&["new-session", "-d", "-s", "other", "sleep 60"])
            .unwrap();
        tmux.0.new_session("v1.2", "exec sleep 60", None).unwrap();
        assert_eq!(tmux.names(), ["other", "v1_2"]);
        assert!(tmux.0.has_session("v1.2").unwrap());
        assert!(tmux.0.session_has_live_pane("v1_2").unwrap());
        assert!(tmux.0.new_session("v1.2", "exec sleep 60", None).is_err());
        tmux.0.kill_session("v1.2").unwrap();
        assert!(tmux.0.new_session("fix:bug", "sleep 60", None).is_err());
        assert_eq!(tmux.names(), ["other"]);
        assert!(tmux.0.agent_sockets().is_empty());
    }

    #[test]
    fn an_agents_server_starts_from_the_sessions_environment() {
        let printed =
            "A=\"one\"; export A;\nunset GONE;\nB=\"two\nlines \\\"\\$x\\`\\\\\"; export B;\n";
        assert_eq!(
            parse_environment(printed),
            [("A", "one"), ("B", "two\nlines \"$x`\\")].map(|(k, v)| (k.into(), v.into()))
        );
        if !tmux_available() {
            return;
        }
        let tmux = Isolated::new();
        let shared = tmux.0.exactly(&tmux.0.socket_path());
        tmux.0.hold_session_server().unwrap();
        // One it has and this process, the launcher, has not; and the reverse.
        shared
            .run(&["set-environment", "-g", "OMAR_TEST_HELD", "é \"b\" $c"])
            .unwrap();
        shared
            .run(&["set-environment", "-gu", "CARGO_MANIFEST_DIR"])
            .unwrap();
        assert!(std::env::var_os("CARGO_MANIFEST_DIR").is_some());
        tmux.0.new_session("one", "exec sleep 60", None).unwrap();
        let held = tmux.0.on("one").environment().unwrap();
        let held = parse_environment(&held);
        let value = |name| {
            held.iter()
                .find(|(key, _)| key == name)
                .map(|(_, v)| v.as_str())
        };
        assert_eq!(value("OMAR_TEST_HELD"), Some("é \"b\" $c"));
        assert_eq!(value("CARGO_MANIFEST_DIR"), None);

        // Nor from the launcher's once the session's server is gone.
        shared.run(&["kill-server"]).unwrap();
        tmux.0.new_session("two", "exec sleep 60", None).unwrap();
        let held = tmux.0.on("two").environment().unwrap();
        assert!(held.contains("OMAR_TEST_HELD") && !held.contains("CARGO_MANIFEST_DIR"));
    }

    #[test]
    fn an_agent_on_the_shared_server_of_an_older_omar_is_still_reached() {
        if !tmux_available() {
            return;
        }
        let tmux = Isolated::new();
        let shared = tmux.0.exactly(&tmux.0.socket_path());
        for name in ["old", "omar-dashboard"] {
            shared
                .run(&["new-session", "-d", "-s", name, "sleep 60"])
                .unwrap();
        }
        tmux.0.new_session("new", "exec sleep 60", None).unwrap();
        assert_eq!(tmux.names(), ["new", "old", "omar-dashboard"]);
        assert!(tmux.0.session_has_live_pane("old").unwrap());
        assert!(tmux.0.new_session("old", "exec sleep 60", None).is_err());
        tmux.0.kill_session("old").unwrap();
        assert_eq!(tmux.names(), ["new", "omar-dashboard"]);
        // Relaunched, it gets a server of its own.
        tmux.0.new_session("old", "exec sleep 60", None).unwrap();
        shared.run(&["kill-server"]).unwrap();
        assert_eq!(tmux.names(), ["new", "old"]);
    }

    #[test]
    fn a_gone_session_or_server_is_missing_and_other_errors_propagate() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let script = directory.path().join("tmux");
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                TEST_TMUX.with(|p| *p.borrow_mut() = None);
            }
        }
        let _reset = Reset;
        TEST_TMUX.with(|p| *p.borrow_mut() = Some(script.clone()));
        let client = TmuxClient::new("");
        // Gone is what cleanup wants: a hard stop or replace confirms it.
        for (message, missing) in [
            ("can't find session: example", true),
            ("no server running on /tmp/test", true),
            ("no current target", true),
            ("server exited unexpectedly", true),
            (
                "error connecting to /tmp/test (No such file or directory)",
                true,
            ),
            ("error connecting to /tmp/test (Permission denied)", false),
            ("unexpected failure", false),
        ] {
            std::fs::write(
                &script,
                format!("#!/bin/sh\nprintf '%s\\n' \"{message}\" >&2\nexit 1\n"),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
            match client.has_session("example") {
                Ok(exists) => assert!(missing && !exists, "{message}"),
                Err(error) => assert!(!missing, "{message}: {error:#}"),
            }
        }
    }

    #[test]
    fn launch_geometry_uses_the_terminal_or_a_bounded_headless_fallback() {
        assert_eq!(agent_dimensions(Some((91, 27))), (91, 27));
        assert_eq!(agent_dimensions(None), (120, 40));
        for invalid in [(0, 0), (1, 24), (80, 1001)] {
            assert_eq!(agent_dimensions(Some(invalid)), (120, 40));
        }
    }

    #[test]
    fn an_agent_pane_starts_at_the_launch_geometry() {
        // Detached launches use the caller's terminal when available, otherwise
        // the same moderate fallback regardless of tmux's server defaults.
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        let session = "omar-test-pane-size";
        let _ = TmuxClient::new("").kill_session(session);
        let _guard = SessionGuard(session.to_string());

        TmuxClient::new("")
            .new_session(session, "exec sh", None)
            .expect("session");

        let reported = TmuxClient::new("")
            .on(session)
            .command()
            .args([
                "display-message",
                "-p",
                "-t",
                session,
                "#{window_width}x#{window_height}",
            ])
            .output()
            .expect("tmux answers");
        let size = String::from_utf8_lossy(&reported.stdout).trim().to_string();
        let (cols, rows) = agent_dimensions(crossterm::terminal::size().ok());
        assert_eq!(size, format!("{cols}x{rows}"));
    }

    #[test]
    fn concurrent_startup_claims_send_each_action_once() {
        if !tmux_available() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("record.py");
        let log = dir.path().join("keys");
        std::fs::write(
            &script,
            r#"import os, sys, tty
from pathlib import Path
tty.setraw(0)
print('recorder ready', flush=True)
with Path(sys.argv[1]).open('ab', buffering=0) as log:
    while True:
        log.write(os.read(0, 1024))
"#,
        )
        .unwrap();
        let session = format!("omar-test-startup-claims-{}", std::process::id());
        let _guard = SessionGuard(session.clone());
        let client = TmuxClient::new("");
        let command = format!(
            "python3 {} {}",
            crate::manager::shell_single_quote(&script.display().to_string()),
            crate::manager::shell_single_quote(&log.display().to_string())
        );
        client.new_session(&session, &command, None).unwrap();
        assert!(client.wait_for_markers(
            &session,
            &["recorder ready"],
            Duration::from_secs(5),
            Duration::from_millis(50)
        ));
        client
            .run(&["set-option", "-t", &session, SESSION_STARTUP_VAR, "1"])
            .unwrap();
        for (expected, observation, keys, confirms) in
            [("", "a", &["x"][..], false), ("a", "b", &["y"][..], true)]
        {
            // Separate tmux clients all race with the same stale observation.
            let barrier = std::sync::Barrier::new(8);
            thread::scope(|scope| {
                let mut workers = Vec::new();
                for _ in 0..8 {
                    let barrier = &barrier;
                    let client = &client;
                    let session = &session;
                    workers.push(scope.spawn(move || {
                        barrier.wait();
                        client
                            .claim_startup_action(
                                session,
                                &crate::backend::StartupGate {
                                    id: "test",
                                    keys,
                                    confirms,
                                },
                                observation,
                                expected,
                            )
                            .unwrap();
                    }));
                }
                for worker in workers {
                    worker.join().unwrap();
                }
            });
        }
        // A delayed navigation reader and a caller arriving after readiness
        // must not type into the now-live composer.
        let gate = crate::backend::StartupGate {
            id: "test",
            keys: &["z"],
            confirms: false,
        };
        client
            .claim_startup_action(&session, &gate, "c", "a")
            .unwrap();
        client
            .run(&["set-option", "-u", "-t", &session, SESSION_STARTUP_VAR])
            .unwrap();
        client
            .claim_startup_action(&session, &gate, "c", "b")
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while std::fs::read(&log).unwrap_or_default().len() < 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(std::fs::read(&log).unwrap(), b"xy");
    }

    /// A key sent before the TUI reads keys is lost and leaves the dialog as
    /// it was. Readiness must not wait out its timeout on that dialog.
    #[test]
    fn a_startup_key_the_tui_did_not_hear_is_sent_again() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("startup.py");
        let log = dir.path().join("keys");
        std::fs::write(
            &script,
            include_str!("../../tests/fixtures/delivery/startup_gate.py"),
        )
        .unwrap();
        let session = format!("omar-test-startup-deaf-{}", std::process::id());
        let _guard = SessionGuard(session.clone());
        let client = TmuxClient::new("");
        let command = format!(
            "python3 {} claude-deaf {}",
            crate::manager::shell_single_quote(&script.display().to_string()),
            crate::manager::shell_single_quote(&log.display().to_string())
        );
        client
            .new_session_with_backend(&session, &command, None, Some("claude"))
            .unwrap();
        assert!(client.wait_for_markers(
            &session,
            &["Claude Code", "❯"],
            Duration::from_secs(10),
            Duration::from_millis(50)
        ));
        // One Down heard after the deaf window, then one Enter.
        assert_eq!(std::fs::read(&log).unwrap(), b"\x1b[B\r");
    }

    /// Launches the fake backend's `claude-unknown` mode: a startup dialog
    /// OMAR has no gate for, answered with Enter.
    fn launch_unknown_dialog(dir: &std::path::Path, session: &str) -> TmuxClient {
        let script = dir.join("startup.py");
        std::fs::write(
            &script,
            include_str!("../../tests/fixtures/delivery/startup_gate.py"),
        )
        .unwrap();
        let client = TmuxClient::new("");
        let command = format!(
            "python3 {} claude-unknown {}",
            crate::manager::shell_single_quote(&script.display().to_string()),
            crate::manager::shell_single_quote(&dir.join("keys").display().to_string())
        );
        client
            .new_session_with_backend(session, &command, None, Some("claude"))
            .unwrap();
        client
    }

    /// A watch for a backend launched with OMAR's hooks, as Claude is: only
    /// its SessionStart hook confirms its launch, which the fake does as the
    /// hook would, by clearing `@omar_launch_since`. Its launches time out at
    /// once.
    fn hooked_watch(settle: Duration) -> super::super::prompt::PromptWatch {
        let mut watch = super::super::prompt::PromptWatch::new(settle, Duration::ZERO);
        watch.launch_confirmed = |_, _| Some(false);
        watch
    }

    /// Scans with every watch until each has reported a change of the wanted
    /// kind, or panics after ten seconds. Returns every change reported
    /// meanwhile, with whether that watch changed the session's record.
    fn scan_until(
        watches: &mut [super::super::prompt::PromptWatch],
        client: &TmuxClient,
        session: &str,
        wanted: fn(&super::super::prompt::Change) -> bool,
    ) -> Vec<(super::super::prompt::Change, bool)> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut seen = Vec::new();
        loop {
            for watch in watches.iter_mut() {
                seen.extend(
                    watch
                        .scan(client, session)
                        .into_iter()
                        .map(|(_, change, first)| (change, first)),
                );
            }
            if seen.iter().filter(|(change, _)| wanted(change)).count() == watches.len() {
                return seen;
            }
            assert!(Instant::now() < deadline, "no change for {session}");
            thread::sleep(Duration::from_millis(100));
        }
    }

    #[test]
    fn an_unknown_startup_dialog_blocks_the_agent_until_answered() {
        use super::super::prompt::Change;
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let session = format!("omar-test-prompt-{}", std::process::id());
        let _guard = SessionGuard(session.clone());
        let client = launch_unknown_dialog(dir.path(), &session);
        // Two processes watch the same pane, as the runtime and an MCP
        // server's fallback loop do: both see it, one changes the record.
        let mut watches = [
            hooked_watch(Duration::from_millis(600)),
            hooked_watch(Duration::from_millis(700)),
        ];
        let changes = scan_until(&mut watches, &client, &session, |c| {
            matches!(c, Change::Blocked(_))
        });
        let [(Change::Blocked(excerpt), first), (Change::Blocked(same), second)] = &changes[..]
        else {
            panic!("{changes:?}")
        };
        assert_eq!(excerpt, same);
        // Only the first to see it is the one to tell anyone.
        assert!(*first && !*second, "{changes:?}");
        assert!(
            excerpt.starts_with("Allow external CLAUDE.md file imports?"),
            "{excerpt}"
        );
        assert!(
            excerpt.ends_with("Enter to confirm · Esc to exit"),
            "{excerpt}"
        );
        // Every process reads it from the session, not from a watch.
        assert_eq!(client.blocked_on_prompt(&session).as_ref(), Some(excerpt));
        // A delivery that gives up says why, where it used to say only that
        // startup never finished.
        let error = client
            .deliver_prompt(
                &session,
                "must not send",
                &DeliveryOptions {
                    startup_timeout: Duration::from_millis(200),
                    poll_interval: Duration::from_millis(50),
                },
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("did not become ready"), "{error}");
        assert!(error.contains("waiting on a prompt"), "{error}");
        assert!(error.ends_with(excerpt.as_str()), "{error}");
        // A watch started after it was recorded adopts it without a word.
        let mut late = hooked_watch(Duration::from_millis(600));
        for _ in 0..10 {
            assert!(late.scan(&client, &session).is_empty());
            thread::sleep(Duration::from_millis(100));
        }
        for watch in watches.iter_mut() {
            assert!(watch.scan(&client, &session).is_empty());
        }

        client.send_keys(&session, "Enter").unwrap();
        let changes = scan_until(&mut watches, &client, &session, |c| *c == Change::Cleared);
        assert_eq!(changes, [(Change::Cleared, true), (Change::Cleared, false)]);
        assert_eq!(client.blocked_on_prompt(&session), None);
        let late_saw: Vec<_> = late.scan(&client, &session).into_iter().collect();
        assert_eq!(late_saw, [(session.clone(), Change::Cleared, false)]);
        assert_eq!(std::fs::read(dir.path().join("keys")).unwrap(), b"\r");
        // The backend went on to start, and stays clear.
        assert!(client
            .capture_viewport(&session)
            .unwrap()
            .contains("Claude Code"));
        thread::sleep(Duration::from_millis(800));
        for watch in watches.iter_mut().chain([&mut late]) {
            assert!(watch.scan(&client, &session).is_empty());
        }
    }

    /// A started Claude with a permission dialog on screen, as its hooks
    /// see it: `hook` runs one of OMAR's hooks for it.
    fn started_with_dialog(session: &str) -> TmuxClient {
        let client = TmuxClient::new("");
        let dialog = "Do you want to proceed?\n❯ 1. Yes\n  2. No\n\nEsc to cancel";
        client
            .new_session_with_backend(
                session,
                &format!("printf '{dialog}'; sleep 60"),
                None,
                Some("claude"),
            )
            .unwrap();
        assert!(client.launch_since(session).is_some());
        hook(&client, session, json!({"hook_event_name": "SessionStart"}));
        assert_eq!(client.launch_since(session), None);
        client
    }

    fn hook(client: &TmuxClient, session: &str, input: serde_json::Value) {
        super::super::prompt::hook_event(client, session, &input);
    }

    fn notification(kind: &str) -> serde_json::Value {
        json!({"hook_event_name": "Notification", "notification_type": kind,
               "message": "Claude needs your permission"})
    }

    /// Scans a few times, and returns what changed.
    fn scan_a_while(
        watch: &mut super::super::prompt::PromptWatch,
        client: &TmuxClient,
        session: &str,
    ) -> Vec<(String, super::super::prompt::Change, bool)> {
        let mut changes = Vec::new();
        for _ in 0..5 {
            changes.extend(watch.scan(client, session));
            thread::sleep(Duration::from_millis(100));
        }
        changes
    }

    /// After launch only Claude's own hooks count: a dialog on screen is
    /// nothing until its Notification says it waits, and any later hook of
    /// the session ends it.
    #[test]
    fn a_hook_marks_a_dialog_until_a_later_hook_of_the_session() {
        use super::super::prompt::Change;
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        let session = format!("omar-test-marked-{}", std::process::id());
        let _guard = SessionGuard(session.clone());
        let client = started_with_dialog(&session);
        let mut watch = hooked_watch(Duration::from_secs(60));
        assert_eq!(scan_a_while(&mut watch, &client, &session), []);
        // An idle composer's notification waits on nobody.
        hook(&client, &session, notification("idle_prompt"));
        assert_eq!(client.waiting_mark(&session), None);
        assert_eq!(scan_a_while(&mut watch, &client, &session), []);
        for later in [
            "UserPromptSubmit",
            "PreToolUse",
            "PostToolUse",
            "PostToolUseFailure",
            "Stop",
            "SubagentStop",
            "SessionEnd",
        ] {
            for kind in ["permission_prompt", "elicitation_dialog"] {
                hook(&client, &session, notification(kind));
                // The screen when it said so; no settle, as Claude took its own.
                let excerpt = client.waiting_mark(&session).unwrap();
                assert!(excerpt.starts_with("Do you want to proceed?"), "{excerpt}");
                let blocked = watch.scan(&client, &session);
                assert_eq!(
                    blocked,
                    [(session.clone(), Change::Blocked(excerpt.clone()), true)]
                );
                assert_eq!(client.blocked_on_prompt(&session), Some(excerpt));
                hook(&client, &session, json!({"hook_event_name": later}));
                assert_eq!(client.waiting_mark(&session), None, "{later}");
                let cleared = watch.scan(&client, &session);
                assert_eq!(
                    cleared,
                    [(session.clone(), Change::Cleared, true)],
                    "{later}"
                );
                assert_eq!(client.blocked_on_prompt(&session), None);
            }
        }
        // The session ends, and what it held with it.
        hook(&client, &session, notification("permission_prompt"));
        assert_eq!(watch.scan(&client, &session).len(), 1);
        client.kill_session(&session).unwrap();
        assert_eq!(scan_a_while(&mut watch, &client, &session), []);
        assert_eq!(client.waiting_mark(&session), None);
        assert_eq!(client.blocked_on_prompt(&session), None);
    }

    /// A tmux client of the test server's `session`, read-only or not,
    /// from `tmux attach` or Mission Control's terminal, until dropped.
    struct Attached {
        client: Option<Box<dyn std::any::Any>>,
        session: String,
    }

    /// A `tmux attach` process, and the terminal it needs to stay, killed
    /// on drop.
    struct Killed {
        child: Box<dyn portable_pty::Child + Send + Sync>,
        _terminal: Box<dyn portable_pty::MasterPty + Send>,
    }

    impl Drop for Killed {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }

    impl Attached {
        fn new(session: &str, read_only: bool, mission_control: bool) -> Self {
            let client: Box<dyn std::any::Any> = if mission_control {
                Box::new(if read_only {
                    crate::terminal::Attachment::open_session_read_only(session, None).unwrap()
                } else {
                    crate::terminal::Attachment::open_session(session).unwrap()
                })
            } else {
                let pty = portable_pty::native_pty_system()
                    .openpty(portable_pty::PtySize::default())
                    .unwrap();
                let mut command = portable_pty::CommandBuilder::new("tmux");
                command.args(TmuxClient::new("").on(session).server_args());
                command.args(["attach-session", "-t", &exact_session_target(session)]);
                if read_only {
                    command.arg("-r");
                }
                command.env_remove("TMUX");
                command.env("TERM", "xterm-256color");
                Box::new(Killed {
                    child: pty.slave.spawn_command(command).unwrap(),
                    _terminal: pty.master,
                })
            };
            let attached = Self {
                client: Some(client),
                session: session.to_owned(),
            };
            attached.wait_clients(1);
            attached
        }

        fn wait_clients(&self, count: usize) {
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let clients = TmuxClient::new("")
                    .run(&["list-clients", "-t", &exact_session_target(&self.session)])
                    .unwrap_or_default();
                if clients.lines().count() == count {
                    return;
                }
                assert!(Instant::now() < deadline, "clients: {clients}");
                thread::sleep(Duration::from_millis(50));
            }
        }
    }

    impl Drop for Attached {
        fn drop(&mut self) {
            drop(self.client.take());
            self.wait_clients(0);
        }
    }

    /// Claude says nothing when a dialog is denied: the mark holds until the
    /// operator has attached to the terminal and detached again. A viewer
    /// that cannot type is no operator.
    #[test]
    fn a_denied_dialog_stays_marked_until_the_operator_attaches_and_detaches() {
        use super::super::prompt::Change;
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        for path in ["tmux attach", "Mission Control"] {
            let session = format!("omar-test-denied-{}", std::process::id());
            let _guard = SessionGuard(session.clone());
            let client = started_with_dialog(&session);
            let mut watch = hooked_watch(Duration::from_secs(60));
            hook(&client, &session, notification("permission_prompt"));
            let excerpt = client.waiting_mark(&session).unwrap();
            assert_eq!(watch.scan(&client, &session).len(), 1);
            // Denied with Esc: no hook runs, and the screen may not change.
            client.send_keys(&session, "Escape").unwrap();
            assert_eq!(scan_a_while(&mut watch, &client, &session), [], "{path}");
            assert_eq!(client.blocked_on_prompt(&session), Some(excerpt.clone()));
            let mission_control = path == "Mission Control";
            let attach = |read_only| Attached::new(&session, read_only, mission_control);
            drop(attach(true));
            assert_eq!(
                client.waiting_mark(&session),
                Some(excerpt.clone()),
                "{path}"
            );
            assert_eq!(scan_a_while(&mut watch, &client, &session), [], "{path}");
            // Attached: still marked while the operator looks. A launch not
            // yet confirmed is seen too.
            client
                .run(&["set-option", "-t", &session, LAUNCH_SINCE_VAR, "1"])
                .unwrap();
            let operator = attach(false);
            assert_eq!(
                client.waiting_mark(&session),
                Some(excerpt.clone()),
                "{path}"
            );
            drop(operator);
            assert_eq!(client.waiting_mark(&session), None, "{path}");
            assert_eq!(client.launch_since(&session), None, "{path}");
            assert_eq!(
                watch.scan(&client, &session),
                [(session.clone(), Change::Cleared, true)],
                "{path}"
            );
            assert_eq!(client.blocked_on_prompt(&session), None);
        }
    }

    #[test]
    fn the_ea_hears_an_agent_is_blocked_and_when_it_moves_on() {
        use super::super::prompt::PromptWatch;
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        let base = format!("omar-test-notice-{}-", std::process::id());
        let (worker, reviewer) = (format!("{base}3-worker"), format!("{base}3-reviewer"));
        let (_worker_guard, _reviewer_guard) =
            (SessionGuard(worker.clone()), SessionGuard(reviewer.clone()));
        let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
        let client = launch_unknown_dialog(dirs[0].path(), &worker);
        launch_unknown_dialog(dirs[1].path(), &reviewer);
        let scheduler = crate::scheduler::Scheduler::new();
        let ticker = crate::scheduler::TickerBuffer::new();
        let mut watch = hooked_watch(Duration::from_millis(600));
        let notices =
            |watch: &mut PromptWatch,
             until: &dyn Fn(&[crate::scheduler::ScheduledEvent]) -> bool| {
                let deadline = Instant::now() + Duration::from_secs(10);
                loop {
                    crate::scheduler::report_prompts(&scheduler, watch, &base, &ticker);
                    let events = scheduler.list_by_ea(3);
                    if until(&events) {
                        return events;
                    }
                    assert!(Instant::now() < deadline, "{events:?}");
                    thread::sleep(Duration::from_millis(100));
                }
            };
        let events = notices(&mut watch, &|events| events.len() == 2);
        for event in &events {
            assert_eq!(event.receiver, "ea");
            assert!(event.payload.contains("is blocked on a prompt"));
            assert!(event.payload.contains("❯ 1. Yes, allow external imports"));
        }
        let told = events
            .iter()
            .find(|e| e.id == format!("prompt-{worker}"))
            .unwrap();
        assert!(told
            .payload
            .starts_with("Agent worker is blocked on a prompt"));
        assert!(told.payload.contains("omar attach --tui"));
        // The OMAR agent reads the worker's notice: it is delivered, so gone.
        assert!(scheduler.cancel_if_ea(&told.id, 3).is_ok());

        client.send_keys(&worker, "Enter").unwrap();
        client.send_keys(&reviewer, "Enter").unwrap();
        // The OMAR agent, told the worker waits, hears that it no longer does; the
        // reviewer's notice, unread, is withdrawn.
        let events = notices(&mut watch, &|events| {
            events
                .iter()
                .all(|e| e.payload.contains("moved past its prompt"))
        });
        assert_eq!(events.len(), 1, "{events:?}");
        assert_eq!(
            events[0].payload,
            "Agent worker moved past its prompt and is running again."
        );
        assert_eq!(client.blocked_on_prompt(&worker), None);
        assert_eq!(client.blocked_on_prompt(&reviewer), None);
    }

    #[test]
    fn the_bypass_permissions_warning_is_accepted_before_ready() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("startup.py");
        let log = dir.path().join("keys");
        std::fs::write(
            &script,
            include_str!("../../tests/fixtures/delivery/startup_gate.py"),
        )
        .unwrap();
        let session = format!("omar-test-startup-bypass-{}", std::process::id());
        let _guard = SessionGuard(session.clone());
        let client = TmuxClient::new("");
        let command = format!(
            "python3 {} claude-bypass {}",
            crate::manager::shell_single_quote(&script.display().to_string()),
            crate::manager::shell_single_quote(&log.display().to_string())
        );
        client
            .new_session_with_backend(&session, &command, None, Some("claude"))
            .unwrap();
        // The warning shows both readiness markers; it must not pass for ready.
        assert!(client.wait_for_markers(
            &session,
            &["Claude Code", "❯"],
            Duration::from_secs(10),
            Duration::from_millis(50)
        ));
        // Trust: Down, Enter. Then the warning: Down, Enter.
        assert_eq!(std::fs::read(&log).unwrap(), b"\x1b[B\r\x1b[B\r");
    }

    /// Claude Code v2.1.353 asks to trust a worktree's repository, with no
    /// "Accessing workspace:" line; a workflow agent waited on it forever.
    #[test]
    fn the_repository_trust_dialog_is_accepted_before_ready() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("startup.py");
        let log = dir.path().join("keys");
        std::fs::write(
            &script,
            include_str!("../../tests/fixtures/delivery/startup_gate.py"),
        )
        .unwrap();
        let session = format!("omar-test-startup-repo-{}", std::process::id());
        let _guard = SessionGuard(session.clone());
        let client = TmuxClient::new("");
        let command = format!(
            "python3 {} claude-repo {}",
            crate::manager::shell_single_quote(&script.display().to_string()),
            crate::manager::shell_single_quote(&log.display().to_string())
        );
        client
            .new_session_with_backend(&session, &command, None, Some("claude"))
            .unwrap();
        assert!(client.wait_for_markers(
            &session,
            &["Claude Code", "❯"],
            Duration::from_secs(10),
            Duration::from_millis(50)
        ));
        assert_eq!(std::fs::read(&log).unwrap(), b"\x1b[B\r");
    }

    #[test]
    fn a_resumed_claude_without_its_banner_finishes_starting_on_its_peer_socket() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        let _env = crate::test_env_lock();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var("HOME").ok();
        std::env::set_var("HOME", home.path());
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(
            home.path().join(".claude/settings.json"),
            r#"{"crossSessionInbound":"accept"}"#,
        )
        .unwrap();
        let script = home.path().join("resumed.py");
        let log = home.path().join("keys");
        let spool = home.path().join("events");
        std::fs::write(
            &script,
            include_str!("../../tests/fixtures/delivery/claude_resumed.py"),
        )
        .unwrap();
        let session = format!("omar-test-resumed-claude-{}", std::process::id());
        let _guard = SessionGuard(session.clone());
        let client = TmuxClient::new("");
        let command = format!(
            "python3 {} {} {}",
            crate::manager::shell_single_quote(&script.display().to_string()),
            crate::manager::shell_single_quote(&home.path().display().to_string()),
            crate::manager::shell_single_quote(&log.display().to_string())
        );
        client
            .new_session_with_backend(&session, &command, None, Some("claude"))
            .unwrap();
        client
            .set_session_delivery(&session, &format!("spool:{}", spool.display()))
            .unwrap();
        let options = DeliveryOptions {
            startup_timeout: Duration::from_secs(5),
            poll_interval: Duration::from_millis(50),
        };
        let delivered = client.deliver_prompt(&session, "after the resume", &options);
        let ready = client.wait_for_markers(
            &session,
            &["Claude Code", "❯"],
            Duration::from_secs(5),
            Duration::from_millis(50),
        );
        match previous {
            Some(home) => std::env::set_var("HOME", home),
            None => std::env::remove_var("HOME"),
        }
        delivered.unwrap();
        assert!(ready, "a resumed agent never became ready");
        assert_eq!(
            crate::backend::spool::drain_spool(&spool),
            ["after the resume"]
        );
        assert_eq!(client.startup_state(&session, SESSION_STARTUP_VAR), None);
        assert!(std::fs::read(&log).unwrap_or_default().is_empty());
    }

    #[test]
    fn startup_gates_are_answered_once_before_channel_delivery() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        for scenario in ["claude", "codex", "unknown"] {
            let backend = if scenario == "unknown" {
                "claude"
            } else {
                scenario
            };
            let dir = tempfile::tempdir().unwrap();
            let script = dir.path().join("startup.py");
            let log = dir.path().join("keys");
            let spool = dir.path().join("events");
            std::fs::write(
                &script,
                include_str!("../../tests/fixtures/delivery/startup_gate.py"),
            )
            .unwrap();
            let session = format!("omar-test-startup-{backend}-{}", std::process::id());
            let _guard = SessionGuard(session.clone());
            let client = TmuxClient::new("");
            let command = format!(
                "python3 {} {} {}",
                crate::manager::shell_single_quote(&script.display().to_string()),
                scenario,
                crate::manager::shell_single_quote(&log.display().to_string())
            );
            client
                .new_session_with_backend(&session, &command, None, Some(backend))
                .unwrap();
            client
                .set_session_delivery(&session, &format!("spool:{}", spool.display()))
                .unwrap();
            if scenario == "unknown" {
                assert!(client
                    .deliver_prompt(
                        &session,
                        "must not send",
                        &DeliveryOptions {
                            startup_timeout: Duration::from_millis(400),
                            poll_interval: Duration::from_millis(50),
                        }
                    )
                    .is_err());
                assert!(crate::backend::spool::drain_spool(&spool).is_empty());
                assert!(std::fs::read(&log).unwrap_or_default().is_empty());
                continue;
            }
            // Exercise the topology readiness path for Claude and the direct
            // delivery path for Codex. Both must clear the launch gate first.
            if backend == "claude" {
                assert!(client.wait_for_markers(
                    &session,
                    &["Claude Code", "❯"],
                    Duration::from_secs(5),
                    Duration::from_millis(50)
                ));
            }
            let options = DeliveryOptions {
                startup_timeout: Duration::from_secs(5),
                poll_interval: Duration::from_millis(50),
            };
            if backend == "codex" {
                // The scheduler deliberately never waits inside a poll.
                let deadline = Instant::now() + Duration::from_secs(5);
                loop {
                    if client
                        .deliver_prompt(
                            &session,
                            "first task",
                            &DeliveryOptions {
                                startup_timeout: Duration::ZERO,
                                ..options.clone()
                            },
                        )
                        .is_ok()
                    {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "zero-budget startup never progressed"
                    );
                    thread::sleep(Duration::from_millis(100));
                }
            } else {
                client
                    .deliver_prompt(&session, "first task", &options)
                    .unwrap();
            }
            // Dialog text later printed in a conversation is not a startup gate.
            std::fs::write(log.with_extension("again"), "").unwrap();
            thread::sleep(Duration::from_millis(200));
            client
                .deliver_prompt(&session, "follow-up", &options)
                .unwrap();
            assert_eq!(
                crate::backend::spool::drain_spool(&spool),
                ["first task", "follow-up"]
            );
            assert_eq!(client.startup_state(&session, SESSION_STARTUP_VAR), None);
            thread::sleep(Duration::from_millis(150));
            let expected: &[u8] = if backend == "claude" {
                b"\x1b[B\r"
            } else {
                b"\x1b"
            };
            assert_eq!(std::fs::read(&log).unwrap(), expected);
        }
    }

    #[test]
    fn a_claude_pane_is_launched_to_accept_peer_messages() {
        // Whatever path spawned it, the pane's launch line carries the setting
        // that keeps a peer message out of Claude Code's approval dialog.
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        let session = "omar-test-claude-inbound";
        let _ = TmuxClient::new("").kill_session(session);
        let _guard = SessionGuard(session.to_string());

        TmuxClient::new("")
            .new_session(session, "claude --version; exec sh", None)
            .expect("session");

        let reported = TmuxClient::new("")
            .on(session)
            .command()
            .args([
                "display-message",
                "-p",
                "-t",
                session,
                "#{pane_start_command}",
            ])
            .output()
            .expect("tmux answers");
        let launched = String::from_utf8_lossy(&reported.stdout);
        // tmux escapes the quotes when it shows the line, so match loosely.
        assert!(
            launched.contains("claude --settings") && launched.contains("crossSessionInbound"),
            "launch line was not given the setting: {launched}"
        );
    }

    #[test]
    fn a_qualified_agent_name_survives_the_round_trip_to_tmux() {
        // tmux would store `n1.agent` as `n1_agent` and then fail every lookup
        // for the name it was given, so the flattening has to happen here.
        let client = TmuxClient::new("omar-agent-0-");
        assert_eq!(client.session_for("n1.agent"), "omar-agent-0-n1_agent");
        // Unqualified names, which is every agent outside a main block, are
        // untouched.
        assert_eq!(client.session_for("worker"), "omar-agent-0-worker");
    }

    #[test]
    fn test_client_creation() {
        let client = TmuxClient::new("");
        assert_eq!(client.prefix(), "");
    }

    #[test]
    fn test_plain_capture_tail_caps_real_idle_claude_fixture() {
        // Captured locally with:
        // `tmux capture-pane -t omar-fixture-claude -p -S -30`
        // from an idle Claude Code v2.1.136 pane.
        const IDLE_CLAUDE_CAPTURE: &str = r#" ▐▛███▜▌   Claude Code v2.1.136
▝▜█████▛▘  Opus 4.7 with low effort · Claude Max
  ▘▘ ▝▝    /workspace/omar

───────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
❯ Try "refactor dashboard.rs"
───────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  PR #133











































"#;

        let capped = tail_pane_lines(IDLE_CLAUDE_CAPTURE.to_string(), 1);

        assert_eq!(capped.lines().count(), 1);
        assert!(!capped.contains("Claude Code"));
        assert!(!capped.contains("PR #133"));
    }

    #[test]
    fn test_client_with_different_prefix() {
        let client = TmuxClient::new("test-");
        assert_eq!(client.prefix(), "test-");
    }

    #[test]
    fn test_exact_target_prefixes_plain_session_names() {
        assert_eq!(
            exact_session_target("omar-agent-0-gx-r"),
            "=omar-agent-0-gx-r"
        );
        assert_eq!(exact_session_target("=already-exact"), "=already-exact");
        assert_eq!(exact_session_target("session:1.0"), "session:1.0");
        assert_eq!(
            exact_pane_target("omar-agent-0-gx-r"),
            "=omar-agent-0-gx-r:"
        );
        assert_eq!(exact_pane_target("=already-exact"), "=already-exact:");
        assert_eq!(exact_pane_target("session:1.0"), "session:1.0");
    }

    #[test]
    fn test_popup_attach_command_unsets_nested_tmux_and_quotes_target() {
        assert_eq!(
            popup_attach_command("=omar-agent-ea-0", &[]),
            "env -u TMUX tmux attach-session -t omar-agent-ea-0"
        );
    }

    #[test]
    fn test_popup_attach_command_preserves_custom_tmux_server() {
        assert_eq!(
            popup_attach_command(
                "=omar-agent-ea-0",
                &TmuxClient::on_server("", Some("omar-test-server".into())).server_args()
            ),
            "env -u TMUX tmux -L omar-test-server attach-session -t omar-agent-ea-0"
        );
    }

    fn tmux_available() -> bool {
        tmux_command()
            .arg("-V")
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false)
    }

    /// Cleanup guard: kill the named tmux session on drop (even on panic).
    #[test]
    fn backend_ready_waits_for_its_delivery_socket_to_accept() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("app.sock");
        let session = format!("omar-test-backend-ready-{}", std::process::id());
        let _guard = SessionGuard(session.clone());
        let client = TmuxClient::new("");
        client.new_session(&session, "sleep 60", None).unwrap();
        client
            .set_session_delivery(&session, &format!("codex:{}", socket.display()))
            .unwrap();
        // Never opened: the wait gives up instead of returning a dead backend.
        let error = client
            .wait_backend_ready(&session, Duration::from_millis(300))
            .unwrap_err();
        assert!(error.to_string().contains("did not open"), "{error}");
        // Opened late, as a backend does while it starts.
        let path = socket.clone();
        let opener = thread::spawn(move || {
            thread::sleep(Duration::from_millis(300));
            std::os::unix::net::UnixListener::bind(path).unwrap()
        });
        let start = Instant::now();
        client
            .wait_backend_ready(&session, Duration::from_secs(10))
            .unwrap();
        assert!(start.elapsed() >= Duration::from_millis(250));
        drop(opener.join().unwrap());
    }

    /// A backend that exits during startup fails the wait with what it
    /// printed, even when it exits at once; a healthy one is ready after a
    /// short grace and then closes like any pane when it exits.
    #[test]
    fn a_launch_that_exits_fails_the_wait_with_its_output() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        let dir = crate::manager::tests::short_tempdir();
        let client = TmuxClient::on_socket(dir.path().join("s").display().to_string());
        struct Server(TmuxClient);
        impl Drop for Server {
            fn drop(&mut self) {
                self.0.end_servers();
            }
        }
        let _server = Server(client.clone());
        // Keeps the server up while the failing sessions come and go.
        client.new_session("keep", "sleep 60", None).unwrap();

        client
            .launch_session(
                "dies",
                "echo 'error: bad -c setting' >&2; exit 3",
                None,
                None,
            )
            .unwrap();
        let error = client
            .wait_backend_ready("dies", Duration::from_secs(10))
            .unwrap_err()
            .to_string();
        assert!(error.contains("error: bad -c setting"), "{error}");
        assert!(error.contains("status 3"), "{error}");
        assert!(!client.has_session("dies").unwrap(), "held pane is closed");

        let start = Instant::now();
        client
            .launch_session("lives", "sleep 3; exit 3", None, None)
            .unwrap();
        client
            .wait_backend_ready("lives", Duration::from_secs(10))
            .unwrap();
        assert!(start.elapsed() < Duration::from_secs(3));
        let deadline = Instant::now() + Duration::from_secs(10);
        while client.has_session("lives").unwrap() {
            assert!(
                Instant::now() < deadline,
                "an exit after launch closes the pane"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }

    struct SessionGuard(String);
    impl Drop for SessionGuard {
        fn drop(&mut self) {
            let _ = TmuxClient::new("").kill_session(&self.0);
        }
    }

    #[test]
    fn test_has_session_uses_exact_target_not_tmux_prefix_match() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }

        let existing = "omar-test-prefix-root";
        let prefix_only = "omar-test-prefix-r";
        let _ = tmux_command()
            .args(["kill-session", "-t", existing])
            .output();
        let _guard = SessionGuard(existing.to_string());

        let ok = tmux_command()
            .args(["new-session", "-d", "-s", existing, "sleep", "60"])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("Skipping test: failed to create tmux session");
            return;
        }

        let client = TmuxClient::new("omar-test-");
        assert!(client.has_session(existing).unwrap());
        assert!(
            !client.has_session(prefix_only).unwrap(),
            "tmux prefix target matching must not make {prefix_only} resolve to {existing}"
        );
        assert!(
            client.send_keys(prefix_only, "C-l").is_err(),
            "pane targets must also avoid tmux prefix matching"
        );
    }

    #[test]
    fn test_wait_for_stable_returns_on_idle_pane() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }

        let session = "omar-test-wait-stable";
        let _ = TmuxClient::new("").kill_session(session);
        let _guard = SessionGuard(session.to_string());

        let ok = tmux_command()
            .args(["new-session", "-d", "-s", session])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return;
        }

        // Let the shell prompt finish drawing
        thread::sleep(Duration::from_millis(300));

        let client = TmuxClient::new("omar-test-");
        let start = Instant::now();
        client
            .wait_for_stable(
                session,
                Duration::from_millis(200),
                Duration::from_secs(3),
                Duration::from_millis(50),
                false,
            )
            .unwrap();
        // Should return within a couple hundred ms on a fully idle pane.
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "wait_for_stable took too long on idle pane: {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn test_wait_for_markers_detects_backend_banner_text() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }

        let session = "omar-test-wait-markers";
        let _ = TmuxClient::new("").kill_session(session);
        let _guard = SessionGuard(session.to_string());

        let ok = tmux_command()
            .args(["new-session", "-d", "-s", session])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return;
        }

        let client = TmuxClient::new("omar-test-");
        let _ = client.send_keys_literal(session, "echo OpenAI Codex");
        let _ = client.send_keys(session, "Enter");
        let found = client.wait_for_markers(
            session,
            &["openai codex"],
            Duration::from_secs(3),
            Duration::from_millis(50),
        );
        assert!(found, "Expected marker not detected in tmux pane");
    }

    #[test]
    fn waiting_for_markers_ends_when_the_session_is_killed() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        let session = "omar-test-wait-markers-killed";
        let _ = TmuxClient::new("").kill_session(session);
        let _guard = SessionGuard(session.to_string());
        let ok = tmux_command()
            .args(["new-session", "-d", "-s", session])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return;
        }
        let client = TmuxClient::new("omar-test-");
        let killer = {
            let session = session.to_string();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                let _ = tmux_command()
                    .args(["kill-session", "-t", &session])
                    .output();
            })
        };
        let start = Instant::now();
        let found = client.wait_for_markers(
            session,
            &["never painted"],
            Duration::from_secs(30),
            Duration::from_millis(50),
        );
        killer.join().unwrap();
        assert!(!found);
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "waited {:?} on a killed session",
            start.elapsed()
        );
    }

    /// Regression: on tmux 3.6a (macOS homebrew) `#{pane_activity}` is empty
    /// unless `monitor-activity` is enabled. `get_pane_activity` used to
    /// swallow this with `unwrap_or(0)`, freezing the "activity timestamp"
    /// at 0 forever and breaking `wait_for_stable` on
    /// readiness-gated prompt delivery. This test asserts we get a usable,
    /// advancing timestamp out of the box (no monitor-activity needed).
    #[test]
    fn a_sessions_backend_is_recorded_at_launch_and_read_back() {
        // The pane cannot be asked what it is running: `pane_current_command`
        // is `node` for every npm-installed backend, and banner text scrolls
        // away. So the launcher records it and everything else reads the stamp.
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }

        let session = "omar-test-backend-stamp";
        let _ = TmuxClient::new("").kill_session(session);
        let _guard = SessionGuard(session.to_string());

        let ok = tmux_command()
            .args(["new-session", "-d", "-s", session, "sleep", "60"])
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("Skipping test: failed to create tmux session");
            return;
        }

        let client = TmuxClient::new("");
        client
            .set_session_backend(session, "codex")
            .expect("stamp the backend");

        assert_eq!(client.session_backend(session).as_deref(), Some("codex"));
    }

    #[test]
    fn a_session_without_a_stamp_falls_back_to_the_pane_command() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }

        let session = "omar-test-backend-unstamped";
        let _ = TmuxClient::new("").kill_session(session);
        let _guard = SessionGuard(session.to_string());

        let ok = tmux_command()
            .args(["new-session", "-d", "-s", session, "sleep", "60"])
            .status()
            .map(|status| status.success())
            .unwrap_or(false);
        if !ok {
            eprintln!("Skipping test: failed to create tmux session");
            return;
        }

        // `sleep` is not a backend, so nothing is claimed rather than a guess.
        assert_eq!(TmuxClient::new("").session_backend(session), None);
    }

    #[test]
    fn test_get_pane_activity_returns_usable_timestamp() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }

        let session = "omar-test-pane-activity";
        let _ = TmuxClient::new("").kill_session(session);
        let _guard = SessionGuard(session.to_string());

        let ok = tmux_command()
            .args(["new-session", "-d", "-s", session])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return;
        }

        let client = TmuxClient::new("omar-test-");
        let t0 = client
            .get_pane_activity(session)
            .expect("get_pane_activity must parse a timestamp on a fresh session");
        assert!(
            t0 > 0,
            "activity timestamp should be a real unix time, got {}",
            t0
        );

        // Generate activity and verify the timestamp advances.
        let _ = client.send_keys(session, "Space");
        thread::sleep(Duration::from_secs(2));
        let t1 = client.get_pane_activity(session).unwrap();
        assert!(
            t1 >= t0,
            "activity timestamp must not go backwards: {} -> {}",
            t0,
            t1
        );
    }

    /// Regression: Claude Code's banner renders each word of "Claude Code"
    /// with its own bold/reset ANSI pair — `Claude<ESC>[0m <ESC>[1mCode` —
    /// so an ANSI-inclusive capture (`-e`) contains the bytes
    /// `claude\x1b[0m code`, which the literal substring "claude code" does
    /// NOT match. `wait_for_markers` must use a plain capture so multi-word
    /// markers survive styling. Without this, readiness detection silently
    /// fails for claude (works for single-word markers like "OpenAI Codex",
    /// which is why the bug escaped earlier testing).
    #[test]
    fn test_wait_for_markers_handles_ansi_styled_multiword_banner() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }

        let session = "omar-test-ansi-marker";
        let _ = TmuxClient::new("").kill_session(session);
        let _guard = SessionGuard(session.to_string());

        let ok = tmux_command()
            .args(["new-session", "-d", "-s", session])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return;
        }

        let client = TmuxClient::new("omar-test-");
        // Reproduce the Claude Code banner pattern: each word wrapped in
        // its own bold/reset pair, exactly like the real TUI.
        let banner = "printf '\\033[1mClaude\\033[0m \\033[1mCode\\033[0m v2.1.113\\n'";
        let _ = client.send_keys_literal(session, banner);
        let _ = client.send_keys(session, "Enter");

        // Confirm the bug's precondition: an ANSI-inclusive capture does
        // NOT contain the contiguous bytes "claude code".
        thread::sleep(Duration::from_millis(300));
        let ansi_capture = client.capture_pane(session, 50).unwrap_or_default();
        assert!(
            !ansi_capture.to_ascii_lowercase().contains("claude code"),
            "precondition: styled banner must NOT contain contiguous 'claude code' in an ANSI capture (if it does, the test is trivially passing and won't catch regressions)"
        );

        // And the fix: wait_for_markers must still find "Claude Code".
        let found = client.wait_for_markers(
            session,
            &["Claude Code"],
            Duration::from_secs(3),
            Duration::from_millis(50),
        );
        assert!(
            found,
            "wait_for_markers must detect multi-word marker under ANSI styling"
        );
    }

    /// Regression: `wait_for_markers` must require ALL markers to be
    /// present, not any-of. Claude Code v2.1.116 paints "Claude Code" in
    /// its banner several hundred ms before the input widget is actually
    /// wired up to accept Enter; any-of matching returned true immediately
    /// when only the banner was visible and let `deliver_prompt` fire
    /// Enter into a pane that would silently swallow it. With all-of
    /// semantics, we don't succeed until every marker (banner + input-
    /// widget prompt glyph "❯" for claude) has rendered.
    #[test]
    fn test_wait_for_markers_requires_all_markers() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }

        let session = "omar-test-wait-markers-all";
        let _ = TmuxClient::new("").kill_session(session);
        let _guard = SessionGuard(session.to_string());

        let ok = tmux_command()
            .args(["new-session", "-d", "-s", session])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return;
        }

        let client = TmuxClient::new("omar-test-");

        // Print only the first marker. With the old any-of semantics
        // wait_for_markers would return true; with all-of it must not.
        let _ = client.send_keys_literal(session, "echo FIRST_MARKER_ONLY");
        let _ = client.send_keys(session, "Enter");
        thread::sleep(Duration::from_millis(300));

        let found = client.wait_for_markers(
            session,
            &["FIRST_MARKER_ONLY", "SECOND_MARKER_MISSING"],
            Duration::from_millis(600),
            Duration::from_millis(50),
        );
        assert!(
            !found,
            "wait_for_markers must require ALL markers; returning true \
             when only one is present regresses the Claude Code v2.1.116 \
             Enter-swallow fix"
        );

        // Now print the second marker too; both present -> must return true.
        let _ = client.send_keys_literal(session, "echo SECOND_MARKER_MISSING");
        let _ = client.send_keys(session, "Enter");
        let found = client.wait_for_markers(
            session,
            &["FIRST_MARKER_ONLY", "SECOND_MARKER_MISSING"],
            Duration::from_secs(3),
            Duration::from_millis(50),
        );
        assert!(
            found,
            "wait_for_markers must return true once ALL markers are present"
        );
    }

    /// Regression: the claude readiness marker set includes "❯" (U+276F),
    /// the non-ASCII input-widget prompt glyph. `wait_for_markers` lowercases
    /// the hay with `to_ascii_lowercase`, which leaves "❯" byte-identical,
    /// so substring matching must still find it. This test locks in that
    /// UTF-8 markers work, so nobody later "fixes" readiness matching with a
    /// full-Unicode lowercase transform that would shift the bytes and break
    /// the match. Also guards against a prior bug where `capture_pane` (with
    /// `-e`, ANSI-inclusive) was used for marker matching, which inserts
    /// escape sequences mid-string and breaks multi-byte char boundaries.
    #[test]
    fn test_wait_for_markers_matches_claude_prompt_glyph() {
        if !tmux_available() {
            eprintln!("Skipping test: tmux not available");
            return;
        }

        let session = "omar-test-claude-glyph-marker";
        let _ = TmuxClient::new("").kill_session(session);
        let _guard = SessionGuard(session.to_string());

        let ok = tmux_command()
            .args(["new-session", "-d", "-s", session])
            .status()
            .map(|s| s.success())
            .unwrap_or(false);
        if !ok {
            return;
        }

        let client = TmuxClient::new("omar-test-");

        // Put "Claude Code" and "❯" directly into the pane as literal
        // bytes via `send-keys -l`. Avoids running a shell command so
        // the test is independent of the sandbox's default shell actually
        // executing inputs.
        let _ = client.send_keys_literal(session, "Claude Code ❯ ");

        let found = client.wait_for_markers(
            session,
            &["Claude Code", "❯"],
            Duration::from_secs(3),
            Duration::from_millis(50),
        );
        assert!(
            found,
            "wait_for_markers must match the non-ASCII \"❯\" glyph used as \
             Claude Code's input prompt — regresses the v2.1.116 Enter- \
             swallow fix if missing"
        );
    }

    #[test]
    fn large_payload_threshold_is_reasonable() {
        // Threshold must be large enough that typical short tasks go through send-keys
        // but small enough to catch the ~1-3 KB tasks that silently fail
        const { assert!(TmuxClient::LARGE_PAYLOAD_THRESHOLD >= 512) };
        const { assert!(TmuxClient::LARGE_PAYLOAD_THRESHOLD <= 8192) };
    }
}
