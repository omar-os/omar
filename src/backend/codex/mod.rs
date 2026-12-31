//! Codex: a per-agent app-server the TUI attaches to, or a native exec
//! runner when the TUI would refuse the flags.

pub(crate) mod driver;
pub(crate) mod events;
pub(crate) mod exec;

use anyhow::{Context, Result};
use uuid::Uuid;

use super::{connection, Connection, Login, SignInHome};
use super::{detect, detect_token, Backend, Kind, Launch};
use super::{managed, NotReady, PaneSetup, MCP_TOOL_TIMEOUT_SEC, WRITE_TIMEOUT};
use crate::manager::{
    managed_agent_command, materialize_mcp_context_file, materialize_prompt_file, omar_server_exe,
    shell_single_quote, short_protocol_dir, write_private_file, McpLaunchContext,
};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Codex;

impl Backend for Codex {
    fn has_startup_gates(&self) -> bool {
        true
    }
    fn startup_gate(&self, screen: &str) -> Option<super::StartupGate> {
        if screen.contains("Update available")
            && screen.contains("Update now")
            && screen.contains("Skip until next version")
            && screen.lines().any(|line| {
                let option = line.trim().trim_start_matches(['›', '❯', '>']).trim();
                option.strip_prefix("2.").unwrap_or(option).trim() == "Skip"
            })
        {
            // Codex maps Escape to NotNow, exactly like plain Skip. It does
            // not persist a version dismissal or change update preferences.
            Some(super::StartupGate {
                id: "update",
                keys: &["Escape"],
                confirms: true,
            })
        } else {
            None
        }
    }
    fn kind(&self) -> Kind {
        Kind::Codex
    }
    fn aliases(&self) -> &'static [&'static str] {
        &["codex"]
    }
    fn executables(&self) -> &'static [&'static str] {
        &["codex"]
    }
    /// CI pins and tests these; `max` is tests/ci/backend_versions.json's newest
    /// compatible (`version::tests::ci_pins_stay_in_each_backends_tested_range`).
    fn tested(&self) -> Option<super::version::Tested> {
        Some(super::version::Tested {
            min: "0.154.0",
            max: "0.164.0",
        })
    }
    fn default_command(&self) -> &'static str {
        "codex --dangerously-bypass-approvals-and-sandbox"
    }
    fn connection(&self, program: &str) -> Connection {
        match connection::run(program, &["login", "status"]) {
            Some(output) => login_status(&output.text),
            None => Connection::unknown("`codex login status` did not answer"),
        }
    }
    fn install_command(&self) -> Option<&'static str> {
        Some("curl -fsSL https://chatgpt.com/codex/install.sh | sh")
    }
    fn login(&self, headless: bool) -> Option<Login> {
        Some(if headless {
            Login {
                args: &["login", "--device-auth"],
                note: Some("Device code sign-in must be allowed in ChatGPT: Settings → Security."),
            }
        } else {
            Login {
                args: &["login"],
                note: None,
            }
        })
    }
    fn credential_vars(&self) -> &'static [&'static str] {
        &["OPENAI_API_KEY", "CODEX_API_KEY"]
    }
    fn logout(&self) -> Option<Login> {
        Some(Login {
            args: &["logout"],
            note: None,
        })
    }
    /// `codex login` deletes `auth.json` as it starts, so an abandoned
    /// replace would leave Codex signed out.
    fn sign_in_home(&self) -> Option<SignInHome> {
        Some(SignInHome {
            var: "CODEX_HOME",
            dir: codex_home().ok()??,
            files: &["auth.json"],
        })
    }
    /// `codex exec` reads an API key from CODEX_API_KEY only; it ignores
    /// OPENAI_API_KEY (codex-cli 0.163). A workflow agent gets its vault key
    /// here too, and [`API_KEY_PROVIDER`] makes its interactive Codex use it.
    fn key_check_var(&self) -> Option<&'static str> {
        Some(API_KEY_VAR)
    }
    /// The check runs in an empty directory, which is no git repository.
    fn sign_in_check(&self, _program: &str) -> Option<Vec<&'static str>> {
        Some(vec![
            "exec",
            "--skip-git-repo-check",
            connection::CHECK_PROMPT,
        ])
    }
    /// Under the protocol runner, the thread the runner opened; otherwise
    /// the one thread the TUI's app-server has loaded.
    fn conversation_id(&self, target: &super::Target<'_>) -> Option<String> {
        let stamp = target.stamp?;
        if managed::from_stamp(stamp).is_some() {
            return managed::conversation_id(stamp);
        }
        let socket = from_stamp(stamp)?;
        CodexSession::open(&socket).ok()?.only_thread().ok()
    }
    /// Codex mints a thread's id and takes none, so the id is reported, not
    /// chosen. An attempt's launch starts an app-server of its own, never
    /// resumes or uses the exec runner. Under the protocol runner the runner
    /// starts its one thread; in the TUI fallback the TUI opens one as it
    /// attaches, and `conversation_id` takes it only while it is the only one.
    fn fresh_conversation(&self) -> bool {
        true
    }
    fn freshness(&self) -> super::Freshness {
        super::Freshness::Reported
    }
    /// Asked of the live app-server: the thread is still its only one, was
    /// not forked, is no subagent's, holds no user message, and was created
    /// once the attempt began. The protocol runner's app-server answers only
    /// its runner, which holds one thread and leaves what `thread/start`
    /// said of it beside its socket: the same questions are asked of that.
    fn prove_fresh(
        &self,
        target: &super::Target<'_>,
        id: &str,
        since: std::time::SystemTime,
    ) -> Result<()> {
        if let Some(socket) = target.stamp.and_then(managed::from_stamp) {
            let started = std::fs::read(thread_file(&socket))
                .context("the protocol runner left no thread/start reply")?;
            return new_thread(&serde_json::from_slice(&started)?, id, since);
        }
        let socket = target
            .stamp
            .and_then(from_stamp)
            .context("no Codex delivery channel")?;
        let mut session = CodexSession::open(&socket)?;
        let only = session.only_thread()?;
        anyhow::ensure!(only == id, "the app-server now shows thread {only}");
        let read = session.call(
            "thread/read",
            serde_json::json!({ "threadId": id, "includeTurns": false }),
        )?;
        new_thread(&read["thread"], id, since)
    }
    /// A worker under the protocol runner holds an ephemeral thread, which
    /// leaves nothing behind; `from_stamp` finds no app-server for it.
    fn forget(&self, target: &super::Target<'_>) {
        let Some(socket) = target.stamp.and_then(from_stamp) else {
            return;
        };
        let _ = (|| {
            let mut session = CodexSession::open(&socket)?;
            let thread = session.only_thread()?;
            session.call("thread/delete", serde_json::json!({ "threadId": thread }))
        })();
    }
    fn readiness_markers(&self) -> &'static [&'static str] {
        &["OpenAI Codex"]
    }
    /// The TUI has started once the app-server OMAR runs for it has loaded
    /// its thread, which the TUI asks for only past its startup screens.
    /// A TUI with no app-server of OMAR's gives no signal.
    fn launch_confirmed(&self, target: &super::Target<'_>) -> Option<bool> {
        let socket = target.stamp.and_then(from_stamp)?;
        Some(
            CodexSession::open(&socket)
                .and_then(|mut session| session.call("thread/loaded/list", serde_json::json!({})))
                .is_ok_and(|listed| listed["data"].as_array().is_some_and(|d| !d.is_empty())),
        )
    }
    fn normalize_command(&self, command: &str) -> String {
        ensure_codex_runtime_flags(command)
    }
    /// `-m`, on the TUI that attaches to the app-server and on the exec fallback.
    fn model_flag(&self, model: &str) -> Option<String> {
        Some(format!("-m {}", crate::manager::shell_single_quote(model)))
    }
    /// Every agent runs under OMAR's protocol runner on an app-server of its
    /// own, with no TUI in front. The TUI is the fallback (`protocol_agents`).
    fn launch_command(&self, launch: &Launch<'_>) -> String {
        if super::protocol_agents(Kind::Codex, launch.context) {
            if let Some(command) = app_server_command(launch.base_command, launch.context) {
                let rendered = materialize_prompt_file(launch.prompt_file, launch.substitutions);
                return managed_agent_command("codex", &command, &rendered, launch.context, None)
                    .unwrap_or_else(|error| super::launch_failed(&error));
            }
        }
        tui_launch(launch)
    }

    /// Detached panes have no client to answer OSC 10/11 palette queries.
    /// Codex caches that failed probe and suppresses RGB composer effects.
    /// Give its pane the same default palette as our web terminal, while
    /// preserving an operator's explicitly configured window style. And a
    /// long-lived tmux server may retain another launcher's environment:
    /// select the caller's normal Codex home explicitly.
    fn prepare_pane(&self, _session: &str, command: &str) -> Result<PaneSetup> {
        let mut setup = PaneSetup::interactive(command);
        if let Some(home) = codex_home()? {
            setup
                .env
                .push(("CODEX_HOME".to_string(), home.display().to_string()));
        }
        setup.window_style = Some("fg=#d8d5e0,bg=#0b0b0e".to_string());
        Ok(setup)
    }

    fn provision(&self, _session: &str, command: &str) -> Result<Option<String>> {
        if let Some(stamp) = managed::stamp(command) {
            return Ok(Some(stamp));
        }
        Ok(codex_launch_socket(command).map(|socket| format!("codex:{}", socket.display())))
    }
}

/// A TUI launch. Conversations stay in the operator's normal home. A
/// dedicated app-server owns the per-agent overrides and a socket the TUI
/// connects to explicitly; custom flags that the TUI refuses to attach with
/// use a native exec runner instead, preserving Codex config layers. The
/// fallback for a workflow agent, and how every agent a person may chat with
/// runs.
fn tui_launch(launch: &Launch<'_>) -> String {
    let resumed = super::saved_conversation(launch.context, "codex")
        .map(|id| resume_command(launch.base_command, &id));
    let base_command = resumed.as_deref().unwrap_or(launch.base_command);
    let mcp_context = launch.context;
    let instructions = std::fs::read_to_string(launch.prompt_file).map(|body| {
        launch
            .substitutions
            .iter()
            .fold(body, |body, (pattern, replacement)| {
                body.replace(pattern, replacement)
            })
    });
    let (tui_command, reasoning_effort) = codex_launch_reasoning_effort(base_command);
    if !codex_refuses_to_attach(&tui_command) {
        if let Some(command) = instructions.ok().and_then(|instructions| {
            codex_server_command(
                mcp_context,
                &instructions,
                reasoning_effort.as_deref(),
                &tui_command,
            )
        }) {
            return command;
        }
    }
    // The exec runner resumes one conversation turn after turn, which is
    // what a per-lifetime attempt must never do.
    if is_attempt(mcp_context) {
        return failed_launch(
            "an agent that resets its conversation (per lifetime) needs an app-server of its own, which could not be set up",
        );
    }
    let rendered = materialize_prompt_file(launch.prompt_file, launch.substitutions);
    let protocol = (|| -> Result<String> {
        let (mut command, initial_session) = codex_exec_command(launch.base_command)?;
        let overrides = codex_mcp_overrides(mcp_context).context("cannot configure Codex MCP")?;
        command.push_str(&format!(" {overrides} -c {NO_PLUGIN_OFFERS}"));
        managed_agent_command("codex", &command, &rendered, mcp_context, initial_session)
    })();
    protocol.unwrap_or_else(|error| failed_launch(&format!("{error:#}")))
}

/// Codex loads a project's `.codex/hooks.json` only when the project is
/// trusted and its hooks are trusted. This is the second: it makes Codex run
/// the hooks it finds without a persisted trust hash, for this launch only.
/// It runs whatever the workspace's `setup` installed, which is already code
/// the program's author chose to run, and OMAR's workers are launched with
/// `--dangerously-bypass-approvals-and-sandbox` anyway.
pub(crate) const HOOK_TRUST: &str = "--dangerously-bypass-hook-trust";

/// `command` with Codex told to run its project's hooks, right after the
/// executable: the flag belongs to the top-level `codex`, before a subcommand.
pub(crate) fn trust_project_hooks(command: &str) -> String {
    let Some(executable) = command
        .split_whitespace()
        .find(|word| detect_token(word).is_some_and(|b| b.kind() == Kind::Codex))
    else {
        return command.to_string();
    };
    if command.split_whitespace().any(|word| word == HOOK_TRUST) {
        return command.to_string();
    }
    let end = command.find(executable).unwrap_or(0) + executable.len();
    format!("{} {HOOK_TRUST}{}", &command[..end], &command[end..])
}

/// Project trust OMAR added to the operator's Codex config for a run.
///
/// Codex reads whether a directory is a trusted project only from the user's
/// `config.toml`: a `-c projects.<dir>.trust_level` flag is ignored, and the
/// app-server has no call for it. A per-run `CODEX_HOME` would have to copy or
/// link everything Codex keeps there (auth, history, session index and
/// databases it rewrites in place) and would fork them from the operator's.
/// So OMAR appends one `[projects."<workspace>"]` table before launching Codex
/// in a workspace and removes exactly that text when the run ends. A workspace
/// path is unique per run, so no entry of the operator's is ever touched; a
/// killed run leaves a table for a directory that no longer exists.
pub(crate) struct TrustedProjects {
    /// `None` when there is no Codex home to write to; trusting then fails.
    config: Option<PathBuf>,
    /// Whether the file existed before the first entry was appended.
    existed: bool,
    blocks: Vec<String>,
}

impl TrustedProjects {
    pub(crate) fn new() -> Self {
        let config = codex_home()
            .ok()
            .flatten()
            .map(|home| home.join("config.toml"));
        Self::at(config)
    }

    pub(crate) fn at(config: Option<PathBuf>) -> Self {
        let existed = config.as_ref().is_some_and(|config| config.exists());
        Self {
            config,
            existed,
            blocks: Vec::new(),
        }
    }

    /// Mark `directory` trusted until `self` is dropped.
    pub(crate) fn trust(&mut self, directory: &Path) -> Result<()> {
        use std::io::Write;
        let config = self.config.as_ref().context("cannot find the Codex home")?;
        let directory = directory
            .canonicalize()
            .with_context(|| format!("cannot resolve {}", directory.display()))?;
        // A JSON string is a valid TOML basic string.
        let key = serde_json::to_string(&directory.display().to_string())?;
        let block = format!("\n[projects.{key}]\ntrust_level = \"trusted\"\n");
        // Agents of one instance share its workspace; a second table with the
        // same key would make Codex reject the whole config.
        if self.blocks.contains(&block) {
            return Ok(());
        }
        if let Some(parent) = config.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Rewrite the target, never the symlink an operator keeps in CODEX_HOME.
        let resolved = if config.is_symlink() {
            config.canonicalize()?
        } else {
            config
                .parent()
                .context("Codex config directory")?
                .canonicalize()?
                .join(config.file_name().context("Codex config filename")?)
        };
        self.config = Some(resolved);
        let config = self.config.as_ref().unwrap();
        let _held = Self::lock(config)?;
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(config)
            .and_then(|mut file| file.write_all(block.as_bytes()))
            .with_context(|| format!("cannot trust {} in Codex", directory.display()))?;
        self.blocks.push(block);
        Ok(())
    }

    fn remove(&self) -> Result<()> {
        let Some(config) = self.config.as_ref().filter(|_| !self.blocks.is_empty()) else {
            return Ok(());
        };
        let _held = Self::lock(config)?;
        let mut text = std::fs::read_to_string(config)?;
        for block in &self.blocks {
            text = text.replacen(block, "", 1);
        }
        if text.is_empty() && !self.existed {
            return Ok(std::fs::remove_file(config)?);
        }
        let staged = config.with_extension(format!("toml.omar-{}.tmp", Uuid::new_v4()));
        let result = (|| -> Result<()> {
            use std::io::Write;
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            let permissions = std::fs::metadata(config)?.permissions();
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(permissions.mode())
                .open(&staged)?;
            file.write_all(text.as_bytes())?;
            std::fs::set_permissions(&staged, permissions)?;
            Ok(std::fs::rename(&staged, config)?)
        })();
        if result.is_err() {
            let _ = std::fs::remove_file(&staged);
        }
        result
    }

    fn lock(config: &Path) -> Result<std::fs::File> {
        use std::os::fd::AsRawFd;
        // A separate inode survives config renames; closing releases flock.
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(config.with_extension("toml.omar-lock"))?;
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
            return Err(std::io::Error::last_os_error()).context("lock Codex config");
        }
        Ok(file)
    }
}

impl Drop for TrustedProjects {
    fn drop(&mut self) {
        if let Err(error) = self.remove() {
            eprintln!(
                "warning: could not remove OMAR's project trust from {}: {error:#}",
                self.config.as_deref().unwrap_or(Path::new("")).display()
            );
        }
    }
}

/// A pane command that says why the launch failed, and exits.
fn failed_launch(why: &str) -> String {
    format!(
        "printf '%s\n' {} >&2; exit 1",
        shell_single_quote(&format!("OMAR Codex protocol launch failed: {why}"))
    )
}

/// Whether this launch is a per-lifetime attempt's.
fn is_attempt(context: &McpLaunchContext) -> bool {
    context
        .topology
        .as_ref()
        .is_some_and(|topology| topology.attempt.is_some())
}

/// Codex memories carry notes from one conversation into the next. Off for
/// an attempt's app-server, whatever the operator's config says. Codex 0.154
/// knows all three (tests/ci/codex_event_wake.py, under `--strict-config`).
const NO_MEMORIES: &str =
    " -c features.memories=false -c memories.use_memories=false -c memories.generate_memories=false";

/// A workflow agent hands its work on through OMAR, as on the other backends
/// (`BACKEND_NATIVE_AGENT_TOOLS`). Codex's own team also has every model call
/// carry its tools and a role as its lead: 1,568 tokens with codex-cli 0.162.
/// The assistant keeps it: without it, plain questions take it a third more calls.
/// Codex knows the key since 0.147; before, it does not start with it.
const NO_SUBAGENTS: &str = "agents.enabled=false";

/// A goal has a thread go on by itself. A workflow agent works when the
/// runtime gives it a task, and each of its calls carries 616 tokens for the
/// goal tools with codex-cli 0.162.
const NO_GOALS: &str = "features.goals=false";

/// Codex offers to install a plugin on its own screen; a session that OMAR
/// drives has none. With the offer on, codex-cli 0.162 reads its plugin
/// catalogue before every turn, once it has it (some three minutes after its
/// very first start): 388 MB, a second or more and up to 1.6 GB of memory.
/// Plugins the operator has installed stay.
const NO_PLUGIN_OFFERS: &str = "features.tool_suggest=false";

/// Where a protocol runner leaves its thread as `thread/start` gave it: next
/// to its socket.
pub(crate) fn thread_file(socket: &Path) -> PathBuf {
    socket.with_extension("thread.json")
}

/// Whether `thread`, as `thread/read` gives it, is the new thread `id` that an
/// attempt begun at `since` opened, and nothing older or derived.
fn new_thread(thread: &serde_json::Value, id: &str, since: std::time::SystemTime) -> Result<()> {
    anyhow::ensure!(
        thread["id"] == id,
        "thread/read answered for {} instead",
        thread["id"]
    );
    // Optional in the schema: absent is not forked, and no subagent's.
    for (field, what) in [
        ("forkedFromId", "forked from"),
        ("parentThreadId", "a subagent of"),
    ] {
        if let Some(other) = thread.get(field).filter(|value| !value.is_null()) {
            anyhow::bail!("it is {what} thread {other}");
        }
    }
    let preview = thread["preview"]
        .as_str()
        .context("thread/read gave no preview")?;
    anyhow::ensure!(
        preview.is_empty(),
        "it already holds a message: {preview:?}"
    );
    let created = thread["createdAt"]
        .as_u64()
        .context("thread/read gave no createdAt")?;
    let since = since.duration_since(std::time::UNIX_EPOCH)?.as_secs();
    anyhow::ensure!(
        created >= since,
        "it was created at {created}, before the attempt began at {since}"
    );
    Ok(())
}

fn resume_command(command: &str, id: &str) -> String {
    let words = shlex::split(command).unwrap_or_default();
    let mut resumed = Vec::new();
    for word in words {
        if word == "--dangerously-bypass-approvals-and-sandbox" {
            continue;
        }
        resumed.push(
            shlex::try_quote(&word)
                .expect("command contains no NUL")
                .into_owned(),
        );
        if detect_token(&word).is_some_and(|b| b.kind() == Kind::Codex) {
            resumed.push("resume".into());
            resumed.push(shell_single_quote(id));
        }
    }
    resumed.join(" ")
}

/// An agent's TUI never checks for updates. Its update prompt can open after
/// the banner OMAR waits for, and holds the thread an event needs until a
/// key that nobody presses; the operator updates codex on their own.
const NO_UPDATE_CHECK: &str = "-c check_for_update_on_startup=false";

pub(crate) fn ensure_codex_runtime_flags(base_command: &str) -> String {
    if !detect(base_command).is_some_and(|b| b.kind() == Kind::Codex) {
        return base_command.to_string();
    }

    // Remote resume must use the thread's persisted permissions. Codex rejects
    // permission overrides on this path, including an automatically added YOLO.
    let mut words = base_command.split_whitespace();
    if words.any(|word| detect_token(word).is_some_and(|b| b.kind() == Kind::Codex))
        && matches!(words.next(), Some("resume" | "fork"))
    {
        return base_command.to_string();
    }
    let mut command = base_command.to_string();

    if !base_command
        .split_whitespace()
        .any(|token| token == "--dangerously-bypass-approvals-and-sandbox")
    {
        command.push_str(" --dangerously-bypass-approvals-and-sandbox");
    }

    command
}

pub(crate) fn codex_mcp_overrides(context: &McpLaunchContext) -> Option<String> {
    let server_exe = omar_server_exe()?;
    let context_file = materialize_mcp_context_file(context)?;
    let command = serde_json::to_string(&server_exe.display().to_string()).ok()?;
    let args = serde_json::to_string(&vec![
        "mcp-server".to_string(),
        "--context-file".to_string(),
        context_file.display().to_string(),
    ])
    .ok()?;
    let command_arg = format!("mcp_servers.omar.command={}", command);
    let args_arg = format!("mcp_servers.omar.args={}", args);
    // Codex aborts an MCP tool call after 60 s by default. omar_complete runs the
    // task's check and get_task can wait up to 600 s, so Codex's bound must not
    // cut in first: OMAR's own bound is the task's within(...) or the run timeout.
    // Under `approval_policy="never"` (every OMAR launch) Codex fails an MCP
    // call that would need approval ("MCP tool call requires approval",
    // codex-cli 0.163) unless the server's tools are approved up front.
    let unused = match context.topology {
        Some(_) => format!(" -c {NO_SUBAGENTS} -c {NO_GOALS}"),
        None => String::new(),
    };
    Some(format!(
        "-c {} -c {} -c mcp_servers.omar.tool_timeout_sec={} -c {}{unused}",
        shell_single_quote(&command_arg),
        shell_single_quote(&args_arg),
        MCP_TOOL_TIMEOUT_SEC,
        shell_single_quote(r#"mcp_servers.omar.default_tools_approval_mode="approve""#),
    ))
}

/// The longest socket path codex will bind.
///
/// Not the operating system's limit — macOS itself accepts 103 bytes — but
/// codex's own, measured against the shipped 0.147.0 binary: 95 binds and 96
/// fails with "path must be shorter than SUN_LEN". A path in between passes
/// the OS and is refused by codex, which loses the channel silently and leaves
/// a home behind for nothing, so the stricter bound is the useful one. It may
/// move with the codex version.
pub(crate) const SUN_PATH_MAX: usize = 96;

/// Flags that make codex refuse to attach to a running app-server.
///
/// The refusal is silent, so a pane carrying one of these would start a server
/// nobody joins, sit out the socket wait, and then have provisioning poll it
/// for ninety seconds — all to arrive where it started. Better to see the flag
/// and not build the home at all.
pub(crate) const CODEX_NO_ATTACH_FLAGS: &[&str] = &[
    "-c",
    "--config",
    "--profile",
    "-p",
    "--strict-config",
    "--search",
    "--approve-for-me",
    "--enable",
    "--disable",
];

/// Flags unsupported by remote TUI attachment run through native `exec` instead.
/// Keep profile/config semantics in Codex itself; never flatten its config layers.
pub(crate) fn codex_exec_command(command: &str) -> Result<(String, Option<String>)> {
    let words = shlex::split(command).context("invalid quoted Codex command")?;
    let executable = words
        .iter()
        .position(|word| detect_token(word).is_some_and(|b| b.kind() == Kind::Codex))
        .context("missing Codex executable")?;
    anyhow::ensure!(
        !words
            .iter()
            .any(|word| matches!(word.as_str(), ";" | "&&" | "||" | "|")),
        "use a wrapper executable for compound Codex commands"
    );
    let resume = words
        .iter()
        .enumerate()
        .skip(executable + 1)
        .find(|(_, word)| word.as_str() == "resume")
        .map(|(i, _)| i);
    let initial_session = resume
        .map(|i| {
            words
                .get(i + 1)
                .filter(|v| !v.starts_with('-'))
                .cloned()
                .context("managed Codex resume requires an explicit session ID")
        })
        .transpose()?;
    let mut out = Vec::new();
    for (i, word) in words.iter().enumerate() {
        if resume.is_some_and(|r| i == r || i == r + 1) {
            continue;
        }
        if i < executable {
            if let Some((name, value)) = word.split_once('=') {
                if name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
                    out.push(format!("{name}={}", shell_single_quote(value)));
                    continue;
                }
            }
        }
        match word.as_str() {
            "--search" if i > executable => out.push("-c 'web_search=\"live\"'".into()),
            "--no-alt-screen" if i > executable => {}
            _ => out.push(shell_single_quote(word)),
        }
        if i == executable {
            out.push("exec --skip-git-repo-check".into());
        }
    }
    Ok((out.join(" "), initial_session))
}

pub(crate) fn codex_refuses_to_attach(base_command: &str) -> bool {
    base_command.split_whitespace().any(|token| {
        let flag = token.split_once('=').map_or(token, |(flag, _)| flag);
        CODEX_NO_ATTACH_FLAGS.contains(&flag)
            || (token.starts_with("-c") && !token.starts_with("--"))
            || (token.starts_with("-p") && !token.starts_with("--"))
    })
}

/// Move the override emitted by `spawn_agent` onto the dedicated app-server.
/// Only consume that known literal spelling, leaving arbitrary shell/config
/// expressions on the fallback path. Keep the original command for fallback
/// so an IO failure never loses the requested effort.
pub(crate) fn codex_launch_reasoning_effort(base_command: &str) -> (String, Option<String>) {
    // spawn_agent appends the override; runtime flag normalization may append
    // the bypass flag after it. Do not search inside arbitrary shell arguments.
    let runtime_flag = " --dangerously-bypass-approvals-and-sandbox";
    let (command, suffix) = base_command
        .strip_suffix(runtime_flag)
        .map_or((base_command, ""), |command| (command, runtime_flag));
    for value in ["low", "medium", "high", "xhigh"] {
        let flag = format!(" -c model_reasoning_effort='\"{value}\"'");
        if let Some(command) = command.strip_suffix(&flag) {
            // Multiple overrides or other config flags still trigger the
            // fallback; do not reorder or reinterpret their precedence.
            return (format!("{command}{suffix}"), Some(value.to_string()));
        }
    }
    (base_command.to_string(), None)
}

/// Where Codex's API key is read from: `codex exec` reads it, and OMAR
/// delivers a vault key in it.
pub(crate) const API_KEY_VAR: &str = "CODEX_API_KEY";

/// Interactive Codex (app-server and TUI) reads no key from the environment,
/// neither CODEX_API_KEY nor OPENAI_API_KEY (codex-cli 0.163): signed out it
/// shows its sign-in screen, signed in it uses the stored login. So when a
/// workflow agent's pane has [`API_KEY_VAR`], this shell selects a provider
/// that is OpenAI's API with its key read from that variable (`env_key`), as
/// `"$@"` for both commands. The key never goes to a file, and the operator's
/// Codex home is not changed.
fn api_key_provider() -> String {
    format!(
        "if [ -n \"${{{API_KEY_VAR}:-}}\" ]; then set -- {}; fi; ",
        api_key_flags()
    )
}

/// The flags that select [`API_KEY_VAR`]'s provider, as a line takes them.
pub(crate) fn api_key_flags() -> String {
    let provider = format!(
        "model_providers.omar-api-key={{name=\"OpenAI\",base_url=\"https://api.openai.com/v1\",env_key=\"{API_KEY_VAR}\",wire_api=\"responses\"}}"
    );
    format!(
        "-c {} -c {}",
        shell_single_quote(&provider),
        shell_single_quote("model_provider=\"omar-api-key\"")
    )
}

/// What `--dangerously-bypass-approvals-and-sandbox` sets, in the config form
/// the app-server takes.
const NO_APPROVALS: &str =
    "-c 'approval_policy=\"never\"' -c 'sandbox_mode=\"danger-full-access\"'";

/// A workflow agent's app-server line, for the protocol runner
/// (`backend::codex::driver`): the worker's flags in the form the server takes
/// them, OMAR's MCP server, and for an attempt no memories. The runner adds
/// the vault key's provider and opens the thread with the instructions.
/// `None` for a word the server has no form of (a profile, `--search`, a
/// directory, a wrapper script): such an agent keeps the launch it had.
pub(crate) fn app_server_command(base_command: &str, context: &McpLaunchContext) -> Option<String> {
    let words = shlex::split(base_command)?;
    let executable = words
        .iter()
        .position(|word| detect_token(word).is_some_and(|b| b.kind() == Kind::Codex))?;
    let mut line = Vec::new();
    for word in &words[..executable] {
        let (name, value) = word.split_once('=')?;
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
            return None;
        }
        line.push(format!("{name}={}", shell_single_quote(value)));
    }
    line.push(shell_single_quote(&words[executable]));
    let mut flags = Vec::new();
    let mut rest = words[executable + 1..].iter();
    while let Some(word) = rest.next() {
        let (flag, inline) = match word.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value.to_owned())),
            _ => (word.as_str(), None),
        };
        let mut value = || inline.clone().or_else(|| rest.next().cloned());
        match flag {
            "--dangerously-bypass-approvals-and-sandbox" if inline.is_none() => {
                flags.push(NO_APPROVALS.to_owned())
            }
            // The flag belongs before the subcommand.
            HOOK_TRUST if inline.is_none() => line.push(HOOK_TRUST.to_owned()),
            "--no-alt-screen" if inline.is_none() => {}
            "--strict-config" if inline.is_none() => flags.push(flag.to_owned()),
            "-m" | "--model" => {
                let model = serde_json::to_string(&value()?).ok()?;
                flags.push(format!(
                    "-c {}",
                    shell_single_quote(&format!("model={model}"))
                ));
            }
            "-c" | "--config" => flags.push(format!("-c {}", shell_single_quote(&value()?))),
            "--enable" | "--disable" => {
                flags.push(format!("{flag} {}", shell_single_quote(&value()?)))
            }
            _ => return None,
        }
    }
    line.push("app-server".to_owned());
    line.extend(flags);
    line.push(codex_mcp_overrides(context)?);
    Some(format!(
        "{} -c {NO_PLUGIN_OFFERS}{}",
        line.join(" "),
        if is_attempt(context) { NO_MEMORIES } else { "" }
    ))
}

/// Isolate the live connection, not the user's saved conversations. Both the
/// server and TUI inherit the operator's CODEX_HOME (or Codex's normal default).
/// Only transient socket and prompt files live under OMAR's runtime directory.
pub(crate) fn codex_server_command(
    context: &McpLaunchContext,
    instructions: &str,
    reasoning_effort: Option<&str>,
    tui_command: &str,
) -> Option<String> {
    // The server must come from the same executable and environment wrapper
    // as the requested TUI, including an explicitly selected Codex install.
    let executable = tui_command
        .split_whitespace()
        .find(|word| detect_token(word).is_some_and(|b| b.kind() == Kind::Codex))?;
    let executable_end = tui_command.find(executable)? + executable.len();
    let server_command = &tui_command[..executable_end];
    // The TUI is only a client; it is the server that runs hooks.
    let hook_trust = if tui_command
        .split_whitespace()
        .any(|word| word == HOOK_TRUST)
    {
        format!(" {HOOK_TRUST}")
    } else {
        String::new()
    };
    let overrides = codex_mcp_overrides(context)?;
    let id = Uuid::new_v4().simple().to_string();
    let runtime = context.omar_dir.join("codex-runtime").join(&id[..12]);
    let socket = if runtime.join("app.sock").as_os_str().len() >= SUN_PATH_MAX {
        short_protocol_dir().ok()?.join("app.sock")
    } else {
        runtime.join("app.sock")
    };
    std::fs::create_dir_all(runtime.parent()?).ok()?;
    use std::os::unix::fs::DirBuilderExt;
    std::fs::DirBuilder::new()
        .mode(0o700)
        .create(&runtime)
        .ok()?;
    let prompt_file = runtime.join("instructions.json");
    let encoded = serde_json::to_vec(instructions).ok()?;
    if write_private_file(&prompt_file, &encoded).is_err() {
        let _ = std::fs::remove_dir_all(&runtime);
        return None;
    }
    let effort = reasoning_effort
        .map(|effort| {
            format!(
                " -c {}",
                shell_single_quote(&format!("model_reasoning_effort=\"{effort}\""))
            )
        })
        .unwrap_or_default();
    let endpoint = shell_single_quote(&format!("unix://{}", socket.display()));
    // Only a workflow agent is given a key from the vault.
    let (key_provider, key_flags) = if context.topology.is_some() {
        (api_key_provider(), " \"$@\"")
    } else {
        (String::new(), "")
    };
    let mut tui = format!("{tui_command} {NO_UPDATE_CHECK}{key_flags} --remote {endpoint}");
    if let Some(words) =
        super::saved_conversation(context, "codex").and_then(|_| shlex::split(tui_command))
    {
        if let Some(index) = words.iter().position(|word| word == "resume") {
            let fresh = words
                .iter()
                .enumerate()
                .filter(|(i, _)| *i != index && *i != index + 1)
                .map(|(_, word)| {
                    shlex::try_quote(word)
                        .expect("command contains no NUL")
                        .into_owned()
                })
                .collect::<Vec<_>>()
                .join(" ");
            tui.push_str(&format!(
                " || {} {NO_UPDATE_CHECK}{key_flags} --remote {endpoint}",
                ensure_codex_runtime_flags(&fresh)
            ));
        }
    }
    Some(format!(
        "export OMAR_CODEX_SOCKET={socket}; {key_provider}\
         {server_command}{hook_trust} app-server --listen {endpoint} {overrides}{effort}{memories}{key_flags} \
         -c \"developer_instructions=$(cat {prompt_file})\" >{log} 2>&1 & \
         omar_srv=$!; omar_waited=0; \
         while [ ! -S \"$OMAR_CODEX_SOCKET\" ] && [ \"$omar_waited\" -lt 100 ] \
         && kill -0 \"$omar_srv\" 2>/dev/null; \
         do sleep 0.2; omar_waited=$((omar_waited+1)); done; \
         if [ ! -S \"$OMAR_CODEX_SOCKET\" ]; then \
         cat {log} >&2; kill \"$omar_srv\" 2>/dev/null; exit 1; fi; \
         {tui}",
        socket = shell_single_quote(&socket.display().to_string()),
        prompt_file = shell_single_quote(&prompt_file.display().to_string()),
        log = shell_single_quote(&runtime.join("server.log").display().to_string()),
        memories = if is_attempt(context) { NO_MEMORIES } else { "" },
    ))
}

/// Parse a stamp written at launch, e.g. `codex:/path/to/app.sock`.
pub(crate) fn from_stamp(stamp: &str) -> Option<PathBuf> {
    let rest = stamp.strip_prefix("codex:")?;
    (!rest.is_empty()).then(|| PathBuf::from(rest))
}

/// Hand an event to the one thread the pane has loaded.
pub(crate) fn deliver_via_app_server(socket: &Path, text: &str) -> Result<()> {
    let mut session = CodexSession::open(socket)?;
    let thread = session.only_thread()?;
    session.deliver_event(&thread, text)
}

/// Stop the running turn of the one thread the pane has loaded, as Esc
/// does in the TUI attached to the same app-server.
pub(crate) fn interrupt_via_app_server(socket: &Path) -> Result<super::Interrupt> {
    let mut session = CodexSession::open(socket)?;
    let thread = session.only_thread()?;
    match session.running_turn(&thread)? {
        Some(turn) => {
            session.interrupt(&thread, &turn)?;
            Ok(super::Interrupt::Stopped)
        }
        None => Ok(super::Interrupt::Idle),
    }
}

pub(crate) fn codex_launch_socket(command: &str) -> Option<PathBuf> {
    if let Some((_, assignment)) = command.split_once("export OMAR_CODEX_SOCKET=") {
        let path = managed::unquote_single(assignment)?;
        return (!path.is_empty()).then(|| PathBuf::from(path));
    }
    let assignment = command.split_once("export CODEX_HOME=")?.1;
    let dir = managed::unquote_single(assignment)?;
    (!dir.is_empty()).then(|| codex_socket_path(Path::new(&dir)))
}

/// Where a codex home's app-server listens.
pub fn codex_socket_path(home: &Path) -> PathBuf {
    home.join("app-server-control")
        .join("app-server-control.sock")
}

/// A JSON-RPC conversation with a codex app-server.
///
/// The transport is a WebSocket over a Unix socket. `tungstenite::client`
/// performs the upgrade: it wants a URL only to build the request line and
/// `Host` header, so a placeholder is fine — the bytes go wherever the stream
/// already points, which here is a socket path.
pub(crate) struct CodexSession {
    socket: tungstenite::WebSocket<UnixStream>,
    next_id: u64,
}

/// How long to wait for an app-server answer once the session is up. Answers
/// wait on the server, busy for seconds when several agents start at once; the
/// upgrade keeps `WRITE_TIMEOUT`, since provisioning retries `open` until it listens.
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

impl CodexSession {
    /// Connect, upgrade, and complete the app-server's opening handshake.
    pub(crate) fn open(path: &Path) -> Result<CodexSession> {
        let stream =
            UnixStream::connect(path).with_context(|| format!("connect to {}", path.display()))?;
        stream.set_read_timeout(Some(WRITE_TIMEOUT))?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;

        let (socket, _) = tungstenite::client("ws://localhost/", stream).map_err(|error| {
            match error {
                // The read timeout set above surfaces as WouldBlock, which
                // tungstenite renders as a bare "Interrupted handshake" —
                // say what actually ran out, since provisioning retries this
                // for 90s and every line would otherwise read the same.
                tungstenite::HandshakeError::Interrupted(_) => anyhow::anyhow!(
                    "app-server did not answer the websocket upgrade within {}s",
                    WRITE_TIMEOUT.as_secs()
                ),
                tungstenite::HandshakeError::Failure(error) => {
                    anyhow::anyhow!("websocket upgrade failed: {error}")
                }
            }
        })?;
        // Requests from here on wait on the server, not on the socket.
        socket.get_ref().set_read_timeout(Some(REPLY_TIMEOUT))?;

        let mut session = CodexSession { socket, next_id: 1 };
        session
            .call(
                "initialize",
                serde_json::json!({
                    "clientInfo": {
                        "name": "omar",
                        "title": "omar",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                }),
            )
            .context("initialize the app-server session")?;
        session.notify("initialized")?;
        Ok(session)
    }

    fn send(&mut self, message: serde_json::Value) -> Result<()> {
        self.socket
            .send(tungstenite::Message::Text(message.to_string()))
            .context("write to the app-server")
    }

    fn notify(&mut self, method: &str) -> Result<()> {
        self.send(serde_json::json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": {},
        }))
    }

    /// Send a request and read until its answer arrives.
    ///
    /// The server pushes notifications of its own down the same socket, so a
    /// reply is found by id rather than by being the next message.
    fn call(&mut self, method: &str, params: serde_json::Value) -> Result<serde_json::Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }))?;

        loop {
            let message = self.socket.read().context("read from the app-server")?;
            let tungstenite::Message::Text(body) = message else {
                continue;
            };
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&body) else {
                continue;
            };
            if value.get("id").and_then(serde_json::Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(error) = value.get("error") {
                anyhow::bail!("{} failed: {}", method, error);
            }
            return Ok(value.get("result").cloned().unwrap_or_default());
        }
    }

    /// The thread the pane is showing, when that is unambiguous.
    pub(crate) fn only_thread(&mut self) -> Result<String> {
        let listed = self.call("thread/loaded/list", serde_json::json!({}))?;
        if listed
            .get("data")
            .and_then(serde_json::Value::as_array)
            .is_some_and(Vec::is_empty)
        {
            return Err(NotReady("the app-server has not loaded a thread yet").into());
        }
        only_thread(&listed).context("the pane has no single loaded thread to inject into")
    }

    /// Start an idle thread, or queue tool output on its active turn.
    ///
    /// App-server owns the idle/active decision atomically. A separate read
    /// followed by inject_items/start can strand an event when a turn ends,
    /// or deliver it twice. Tool output also keeps scheduler messages from
    /// masquerading as user instructions. No thread settings are overridden.
    /// Protocol: https://learn.chatgpt.com/docs/app-server#start-a-turn
    pub(crate) fn deliver_event(&mut self, thread: &str, text: &str) -> Result<()> {
        self.call(
            "turn/start",
            serde_json::json!({
                "threadId": thread,
                "input": [],
                "toolOutput": {
                    "name": "omar_event",
                    "namespace": "omar",
                    "output": text,
                },
            }),
        )?;
        Ok(())
    }
}

impl CodexSession {
    /// The thread's latest turn, while it is still running.
    fn running_turn(&mut self, thread: &str) -> Result<Option<String>> {
        let listed = self.call(
            "thread/turns/list",
            serde_json::json!({ "threadId": thread, "limit": 1, "sortDirection": "desc" }),
        )?;
        let latest = listed
            .get("data")
            .and_then(serde_json::Value::as_array)
            .and_then(|turns| turns.first());
        Ok(latest
            .filter(|turn| turn["status"] == "inProgress")
            .and_then(|turn| turn["id"].as_str())
            .map(str::to_string))
    }

    /// Protocol: `turn/interrupt`; the turn then completes as `interrupted`.
    fn interrupt(&mut self, thread: &str, turn: &str) -> Result<()> {
        self.call(
            "turn/interrupt",
            serde_json::json!({ "threadId": thread, "turnId": turn }),
        )?;
        Ok(())
    }
}

/// The thread an event belongs in, out of a `thread/loaded/list` reply — and
/// only when there is no doubt which that is.
///
/// The app-server will say which threads a pane has loaded but not which one
/// it is showing, and neither creation order nor activity separates them:
/// `/new` leaves the old thread loaded under a newer id, and `/resume` puts
/// the pane back on an *older* id while the abandoned new one stays loaded. A
/// guess that lands on the thread the user has moved on from is delivered,
/// acknowledged, and never read.
///
/// So OMAR only claims a channel it is sure of. More than one loaded thread
/// means delivery fails rather than guessing or using the input box.
pub(crate) fn only_thread(listed: &serde_json::Value) -> Option<String> {
    let threads = listed.get("data")?.as_array()?;
    match threads.as_slice() {
        [only] => only.as_str().map(str::to_string),
        _ => None,
    }
}

/// `codex login status` answers in a sentence, on stderr.
/// The operator's Codex home: `CODEX_HOME`, or Codex's default.
pub(crate) fn codex_home() -> std::io::Result<Option<PathBuf>> {
    std::env::var_os("CODEX_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".codex")))
        .map(|home| {
            if home.is_absolute() {
                Ok(home)
            } else {
                std::env::current_dir().map(|cwd| cwd.join(home))
            }
        })
        .transpose()
}

fn login_status(text: &str) -> Connection {
    if text.contains("Not logged in") {
        return Connection::SignedOut;
    }
    match text
        .lines()
        .find_map(|line| line.trim().strip_prefix("Logged in using "))
    {
        Some(via) if via.starts_with("an API key") => Connection::connected("API key"),
        Some(via) => Connection::connected(via.trim()),
        // Codex 0.167 and later, for a key it has not tried yet.
        None if text
            .lines()
            .any(|line| line.trim().starts_with("API key configured")) =>
        {
            Connection::connected("API key")
        }
        None => Connection::unknown("`codex login status` gave no answer OMAR knows"),
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn login_status_reads_the_sentence_codex_prints() {
        use super::{login_status, Connection};
        assert_eq!(
            login_status("\nLogged in using ChatGPT\n"),
            Connection::connected("ChatGPT")
        );
        assert_eq!(
            login_status("Logged in using an API key - sk-proj-***ABCD"),
            Connection::connected("API key")
        );
        assert_eq!(
            login_status(
                "API key configured - sk-dummy***gn-in\nAuthentication is checked when you send a request.\n"
            ),
            Connection::connected("API key")
        );
        assert_eq!(
            login_status("WARNING: proceeding\nNot logged in\n"),
            Connection::SignedOut
        );
        assert!(matches!(login_status(""), Connection::Unknown { .. }));
    }

    #[test]
    fn startup_update_gate_skips_once_without_persistent_dismissal() {
        use super::Backend;
        for options in [
            "› 1. Update now (runs `brew upgrade codex`)\n  2. Skip\n  3. Skip until next version",
            "  Update now\n› Skip\n  Skip until next version",
            "  1. Update now\n  2. Skip\n› 3. Skip until next version",
        ] {
            let screen =
                format!("Update available · 1.0 → 2.0\n{options}\nenter continue · esc skip");
            assert_eq!(super::Codex.startup_gate(&screen).unwrap().keys, ["Escape"]);
        }
        assert!(super::Codex
            .startup_gate("Update available! See release notes")
            .is_none());
        assert!(super::Codex
            .startup_gate("OpenAI Codex\n› draft about Skip until next version")
            .is_none());
    }

    use super::*;
    use crate::manager::build_agent_command;
    use crate::manager::tests::*;
    use std::os::unix::net::UnixListener;
    use std::time::Duration;

    #[test]
    fn codex_outwaits_a_long_check() {
        let dir = tempfile::tempdir().unwrap();
        let overrides = codex_mcp_overrides(&test_mcp_context(dir.path())).unwrap();
        assert!(overrides.contains("mcp_servers.omar.tool_timeout_sec=86400"));
        assert!(overrides.contains(r#"mcp_servers.omar.default_tools_approval_mode="approve""#));
    }

    /// Codex 0.178 rejects any `-c` key it does not know and the app-server
    /// exits before binding its socket; 0.163 and earlier ignored such keys.
    /// No codex has a `features.scheduled_tasks` flag, so the override OMAR
    /// once passed here did nothing on old versions and broke new ones.
    /// tests/ci/codex_event_wake.py has a real codex take the ones passed now.
    #[test]
    fn a_workflow_agent_starts_without_a_team_and_a_goal_of_its_own() {
        let dir = tempfile::tempdir().unwrap();
        let mut context = test_mcp_context(dir.path());
        let overrides = codex_mcp_overrides(&context).unwrap();
        assert!(!overrides.contains("agents.enabled"), "{overrides}");
        assert!(!overrides.contains("features."), "{overrides}");
        context.topology = Some(crate::manager::TopologyMcpContext {
            run: None,
            team: "Demo".into(),
            agent: "t.coder".into(),
            endpoint: "localhost:1".into(),
            token: "t".into(),
            effect_schemas: Default::default(),
            attempt: None,
        });
        let overrides = codex_mcp_overrides(&context).unwrap();
        assert!(
            overrides.ends_with(" -c agents.enabled=false -c features.goals=false"),
            "{overrides}"
        );
    }

    #[test]
    fn codex_launch_does_not_install_untrusted_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let overrides = codex_mcp_overrides(&test_mcp_context(dir.path())).unwrap();
        assert!(overrides.contains("mcp_servers.omar.command"));
        assert!(!overrides.contains("hooks."));
        assert!(!overrides.contains("developer_instructions"));
    }

    #[test]
    fn codex_uses_its_alternate_screen_unless_explicitly_disabled() {
        let default = ensure_codex_runtime_flags("codex");
        assert_eq!(default, "codex --dangerously-bypass-approvals-and-sandbox");
        assert_eq!(ensure_codex_runtime_flags(&default), default);
        let explicit = "codex --no-alt-screen --dangerously-bypass-approvals-and-sandbox";
        assert_eq!(ensure_codex_runtime_flags(explicit), explicit);
        assert_eq!(ensure_codex_runtime_flags("bash"), "bash");
    }

    #[test]
    fn codex_exec_preserves_config_precedence_and_native_resume() {
        let (command, session) = codex_exec_command(
            "env TEAM='a b' codex --profile work --search -c model_reasoning_effort='\"low\"' -c model_reasoning_effort='\"high\"' resume saved-session"
        ).unwrap();
        assert_eq!(session.as_deref(), Some("saved-session"));
        assert_eq!(
            shlex::split(&command).unwrap(),
            [
                "env",
                "TEAM=a b",
                "codex",
                "exec",
                "--skip-git-repo-check",
                "--profile",
                "work",
                "-c",
                "web_search=\"live\"",
                "-c",
                "model_reasoning_effort=\"low\"",
                "-c",
                "model_reasoning_effort=\"high\""
            ]
        );
        assert!(codex_exec_command("codex --search resume --last").is_err());
    }

    #[test]
    fn the_socket_bound_is_the_one_codex_enforces_not_the_kernel() {
        // Measured against codex 0.147.0: a 95-byte socket path binds, 96
        // fails with "path must be shorter than SUN_LEN". macOS itself would
        // take 103, and a path in that gap is the bad case — it passes the
        // kernel, codex refuses it, and the channel is lost silently while a
        // home is left behind for nothing.
        assert_eq!(
            SUN_PATH_MAX, 96,
            "the guard must reject the paths codex rejects, not the ones the OS does"
        );
    }

    #[test]
    fn deep_state_paths_keep_a_short_native_codex_socket() {
        // The terminal-UI fallback's app-server socket.
        let _tui = crate::backend::TuiForTest::new();
        let dir = short_tempdir();
        let deep = dir.path().join("d".repeat(90));
        std::fs::create_dir_all(&deep).unwrap();
        let prompt = deep.join("ea.md");
        std::fs::write(&prompt, "be helpful").unwrap();
        let cmd = build_agent_command("codex", &prompt, &[], &test_mcp_context(&deep));
        let socket = codex_launch_socket(&cmd).unwrap();
        assert!(socket.as_os_str().len() < SUN_PATH_MAX);
        assert!(socket.parent().unwrap().is_dir());
        assert!(!cmd.contains("CODEX_HOME="));
        assert!(cmd.contains("mcp_servers.omar.command"));
    }

    /// The dedup joined two strings; a missing separator is a launch that
    /// never reaches codex, and no `contains` assertion would notice.
    #[test]
    fn a_provisioning_launch_is_valid_shell() {
        let out = std::process::Command::new("sh")
            .args(["-n", "-c", ""])
            .output()
            .expect("sh -n");
        assert!(out.status.success(), "sh cannot syntax-check");

        let dir = short_tempdir();
        let cmd = codex_server_command(&test_mcp_context(dir.path()), "be helpful", None, "codex")
            .unwrap();
        let checked = std::process::Command::new("sh")
            .arg("-n")
            .stdin(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                use std::io::Write;
                child.stdin.take().unwrap().write_all(cmd.as_bytes())?;
                child.wait_with_output()
            })
            .expect("syntax-check the launch command");
        assert!(
            checked.status.success(),
            "generated launch is not valid shell: {}\n{}",
            String::from_utf8_lossy(&checked.stderr),
            cmd
        );
        // Syntax alone does not catch a lost separator: the append would just
        // redirect into `config.tomlcodex` and `sh -n` would still be happy.
        assert!(
            cmd.contains("; codex app-server"),
            "the trust fragment must end in a separator: {cmd}"
        );
    }

    #[test]
    fn launching_codex_preserves_legacy_conversation_history() {
        let dir = short_tempdir();
        let history = dir.path().join("codex/old/sessions/conversation.jsonl");
        std::fs::create_dir_all(history.parent().unwrap()).unwrap();
        std::fs::write(&history, "persistent conversation").unwrap();
        codex_server_command(&test_mcp_context(dir.path()), "be helpful", None, "codex").unwrap();
        assert_eq!(
            std::fs::read_to_string(history).unwrap(),
            "persistent conversation"
        );
    }

    /// Interactive Codex ignores CODEX_API_KEY, so a workflow agent given one
    /// (its vault key) selects a provider that reads it; without one, or for
    /// an agent no workflow launched, Codex keeps its own sign-in.
    #[test]
    fn a_workflow_codex_agent_uses_the_api_key_it_is_given() {
        let flags = |key: Option<&str>| {
            let mut sh = std::process::Command::new("sh");
            sh.arg("-c")
                .arg(format!("{}printf '%s\\n' \"$@\"", api_key_provider()))
                .env_remove("CODEX_API_KEY");
            if let Some(key) = key {
                sh.env("CODEX_API_KEY", key);
            }
            String::from_utf8(sh.output().unwrap().stdout).unwrap()
        };
        assert_eq!(
            flags(Some("sk-fake")),
            "-c\n\
             model_providers.omar-api-key={name=\"OpenAI\",base_url=\"https://api.openai.com/v1\",env_key=\"CODEX_API_KEY\",wire_api=\"responses\"}\n\
             -c\nmodel_provider=\"omar-api-key\"\n"
        );
        assert_eq!(flags(None), "\n");
        assert_eq!(flags(Some("")), "\n");
        // The variable the key is delivered in is the one the key test uses.
        assert_eq!(Codex.key_check_var(), Some(API_KEY_VAR));

        let dir = short_tempdir();
        let mut context = test_mcp_context(dir.path());
        let ea = codex_server_command(&context, "hi", None, "codex").unwrap();
        assert!(!ea.contains("$@"), "{ea}");
        context.topology = Some(crate::manager::TopologyMcpContext {
            team: "T".into(),
            agent: "t.coder".into(),
            endpoint: "http://127.0.0.1:1".into(),
            token: "token".into(),
            effect_schemas: Default::default(),
            attempt: None,
            run: None,
        });
        let worker = codex_server_command(&context, "hi", None, "codex").unwrap();
        assert!(worker.contains("; fi; codex app-server"), "{worker}");
        let (server, tui) = worker.split_once(" >").unwrap();
        assert!(server.contains(" \"$@\" "), "{worker}");
        assert!(
            tui.contains("codex -c check_for_update_on_startup=false \"$@\" --remote"),
            "{worker}"
        );
    }

    /// Hooks in a setup-populated workspace run only when the server is told
    /// to trust them, and the server is the process that runs hooks.
    #[test]
    fn a_setup_workspace_launches_the_app_server_with_hook_trust() {
        let dir = short_tempdir();
        let context = test_mcp_context(dir.path());
        let trusted = trust_project_hooks("codex --dangerously-bypass-approvals-and-sandbox");
        assert_eq!(
            trusted,
            "codex --dangerously-bypass-hook-trust --dangerously-bypass-approvals-and-sandbox"
        );
        // Once, and right after the executable, wherever the wrapper put it.
        assert_eq!(trust_project_hooks(&trusted), trusted);
        assert_eq!(
            trust_project_hooks("env A=1 codex --x"),
            "env A=1 codex --dangerously-bypass-hook-trust --x"
        );
        assert_eq!(trust_project_hooks("claude --x"), "claude --x");
        // The TUI attaches with it; the server is what needs it.
        assert!(!codex_refuses_to_attach(&trusted));

        let cmd = codex_server_command(&context, "hi", None, &trusted).unwrap();
        assert!(
            cmd.contains("codex --dangerously-bypass-hook-trust app-server --listen"),
            "{cmd}"
        );
        let plain = codex_server_command(&context, "hi", None, "codex").unwrap();
        assert!(!plain.contains("hook-trust"), "{plain}");
    }

    #[test]
    fn project_trust_preserves_a_config_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("settings.toml");
        let config = dir.path().join("config.toml");
        std::fs::write(&target, "model = \"x\"\n").unwrap();
        std::os::unix::fs::symlink("settings.toml", &config).unwrap();
        {
            let mut trusted = TrustedProjects::at(Some(config.clone()));
            trusted.trust(dir.path()).unwrap();
            assert!(std::fs::read_to_string(&target)
                .unwrap()
                .contains("projects"));
        }
        assert_eq!(
            std::fs::read_link(&config).unwrap(),
            Path::new("settings.toml")
        );
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "model = \"x\"\n");
    }

    #[test]
    fn project_trust_process() {
        let Some(root) = std::env::var_os("OMAR_TRUST_TEST_ROOT") else {
            return;
        };
        let root = PathBuf::from(root);
        let id = std::env::var("OMAR_TRUST_TEST_ID").unwrap();
        let workspace = root.join(&id);
        std::fs::create_dir(&workspace).unwrap();
        let mut trusted = TrustedProjects::at(Some(root.join("config.toml")));
        std::fs::write(workspace.join("started"), "").unwrap();
        trusted.trust(&workspace).unwrap();
        std::fs::write(workspace.join("appended"), "").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        while !root.join("remove").exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        std::fs::write(workspace.join("removing"), "").unwrap();
        trusted.remove().unwrap();
        trusted.blocks.clear();
        std::fs::write(workspace.join("removed"), "").unwrap();
    }

    #[test]
    fn project_trust_serializes_process_appends_and_removals() {
        use std::os::fd::AsRawFd;
        use std::time::{Duration, Instant};
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let original = "model = \"x\"\n";
        std::fs::write(&config, original).unwrap();
        let lock = std::fs::File::create(config.with_extension("toml.omar-lock")).unwrap();
        let hold = |operation| {
            assert_eq!(unsafe { libc::flock(lock.as_raw_fd(), operation) }, 0);
        };
        let wait = |name: &str| {
            let deadline = Instant::now() + Duration::from_secs(10);
            while !(0..8).all(|id| dir.path().join(id.to_string()).join(name).exists()) {
                assert!(Instant::now() < deadline, "waiting for {name}");
                std::thread::sleep(Duration::from_millis(10));
            }
        };
        hold(libc::LOCK_EX);
        let mut children: Vec<_> = (0..8)
            .map(|id| {
                std::process::Command::new(std::env::current_exe().unwrap())
                    .args(["--exact", "backend::codex::tests::project_trust_process"])
                    .env("OMAR_TRUST_TEST_ROOT", dir.path())
                    .env("OMAR_TRUST_TEST_ID", id.to_string())
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .unwrap()
            })
            .collect();
        wait("started");
        std::thread::sleep(Duration::from_millis(200));
        let append_locked = std::fs::read_to_string(&config).unwrap() == original;
        hold(libc::LOCK_UN);
        wait("appended");
        let appended = std::fs::read_to_string(&config)
            .unwrap()
            .parse::<toml::Table>()
            .unwrap();
        assert_eq!(appended["projects"].as_table().unwrap().len(), 8);
        hold(libc::LOCK_EX);
        std::fs::write(dir.path().join("remove"), "").unwrap();
        wait("removing");
        std::thread::sleep(Duration::from_millis(200));
        let remove_locked =
            !(0..8).any(|id| dir.path().join(id.to_string()).join("removed").exists());
        hold(libc::LOCK_UN);
        let statuses: Vec<_> = children
            .iter_mut()
            .map(|child| child.wait().unwrap())
            .collect();
        assert!(
            statuses.iter().all(|status| status.success()),
            "{statuses:?}"
        );
        assert!(append_locked, "appending did not acquire the config lock");
        assert!(remove_locked, "removal did not acquire the config lock");
        assert_eq!(std::fs::read_to_string(&config).unwrap(), original);
    }

    #[test]
    fn project_trust_is_appended_and_removed_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let workspace = dir.path().join("ws \"one\"");
        std::fs::create_dir(&workspace).unwrap();
        // No trailing newline: the entry must not run into the last line.
        let original = "model = \"x\"\n[projects.\"/a\"]\ntrust_level = \"trusted\"";
        std::fs::write(&config, original).unwrap();
        {
            let mut trusted = TrustedProjects::at(Some(config.clone()));
            trusted.trust(&workspace).unwrap();
            // A second agent in the same workspace adds no duplicate table,
            // which would make the config unparseable.
            trusted.trust(&workspace).unwrap();
            let text = std::fs::read_to_string(&config).unwrap();
            let table = text.parse::<toml::Table>().unwrap();
            let key = workspace.canonicalize().unwrap().display().to_string();
            assert_eq!(
                table["projects"][&key]["trust_level"].as_str(),
                Some("trusted")
            );
            assert_eq!(
                table["projects"]["/a"]["trust_level"].as_str(),
                Some("trusted")
            );
        }
        assert_eq!(std::fs::read_to_string(&config).unwrap(), original);

        // A config that did not exist is not left behind empty.
        let absent = dir.path().join("fresh/config.toml");
        {
            let mut trusted = TrustedProjects::at(Some(absent.clone()));
            trusted.trust(&workspace).unwrap();
            assert!(absent.exists());
        }
        assert!(!absent.exists());
        assert!(TrustedProjects::at(None).trust(&workspace).is_err());
    }

    /// Play the app-server's half of one delivery and report what it was
    /// asked, so the framing is checked against a real socket rather than a
    /// string.
    fn fake_app_server(listener: UnixListener, threads: Vec<&'static str>) -> Vec<String> {
        fake_app_server_reply(
            listener,
            threads,
            serde_json::json!({
                "result": { "turn": { "id": "new-turn", "status": "inProgress", "items": [], "error": null } }
            }),
            Duration::ZERO,
        )
    }

    /// `initialize_delay` stands in for a busy server: it holds the first answer.
    fn fake_app_server_reply(
        listener: UnixListener,
        threads: Vec<&'static str>,
        turn_reply: serde_json::Value,
        initialize_delay: Duration,
    ) -> Vec<String> {
        let (stream, _) = listener.accept().unwrap();
        // `tungstenite::accept` answers the upgrade, so the test exercises the
        // same handshake the app-server does rather than a hand-made reply.
        let mut socket = tungstenite::accept(stream).unwrap();
        let answer = |socket: &mut tungstenite::WebSocket<UnixStream>,
                      request: &serde_json::Value,
                      result: serde_json::Value| {
            let reply = serde_json::json!({ "id": request["id"], "result": result });
            socket
                .send(tungstenite::Message::Text(reply.to_string()))
                .unwrap();
        };

        let mut asked = Vec::new();
        loop {
            let message = match socket.read() {
                Ok(message) => message,
                Err(_) => return asked,
            };
            let tungstenite::Message::Text(body) = message else {
                continue;
            };
            asked.push(body.clone());
            let request: serde_json::Value = serde_json::from_str(&body).unwrap();
            match request["method"].as_str().unwrap_or_default() {
                "initialize" => {
                    std::thread::sleep(initialize_delay);
                    // The server talks unprompted; a reply is found by id, not
                    // by being the next thing to arrive.
                    socket
                        .send(tungstenite::Message::Text(
                            serde_json::json!({
                                "method": "remoteControl/status/changed",
                                "params": { "status": "disabled" },
                            })
                            .to_string(),
                        ))
                        .unwrap();
                    answer(
                        &mut socket,
                        &request,
                        serde_json::json!({ "userAgent": "codex-tui/0.147.0" }),
                    );
                }
                "thread/loaded/list" => answer(
                    &mut socket,
                    &request,
                    serde_json::json!({ "data": threads, "nextCursor": null }),
                ),
                // A thread as a TUI opens it: no fork, no parent, no message.
                "thread/read" => answer(
                    &mut socket,
                    &request,
                    serde_json::json!({ "thread": {
                        "id": request["params"]["threadId"],
                        "forkedFromId": null,
                        "parentThreadId": null,
                        "preview": "",
                        "createdAt": 1_800_000_000,
                    } }),
                ),
                // The latest turn, as `turn_reply` describes it.
                "thread/turns/list" => answer(
                    &mut socket,
                    &request,
                    serde_json::json!({ "data": [turn_reply["result"]["turn"].clone()], "nextCursor": null }),
                ),
                "turn/interrupt" => {
                    answer(&mut socket, &request, serde_json::json!({}));
                    return asked;
                }
                "thread/delete" => {
                    answer(&mut socket, &request, serde_json::json!({}));
                    return asked;
                }
                "turn/start" => {
                    // Notifications can interleave with the acknowledgement,
                    // including completion of a previously active turn.
                    socket
                        .send(tungstenite::Message::Text(
                            serde_json::json!({
                                "method": "turn/completed", "params": { "threadId": threads[0] }
                            })
                            .to_string(),
                        ))
                        .unwrap();
                    let mut reply = turn_reply.clone();
                    reply["id"] = request["id"].clone();
                    socket
                        .send(tungstenite::Message::Text(reply.to_string()))
                        .unwrap();
                    return asked;
                }
                _ => {}
            }
        }
    }

    #[test]
    fn an_event_wakes_codex_with_tool_output_over_the_app_server_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("app-server-control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            fake_app_server(listener, vec!["01a02051-f65b-7260-9afe-13ffe5229bf6"])
        });

        deliver_via_app_server(&socket, "CI went red on main")
            .expect("deliver over the app-server");

        let asked: Vec<serde_json::Value> = server
            .join()
            .unwrap()
            .iter()
            .map(|body| serde_json::from_str(body).unwrap())
            .collect();
        let methods: Vec<&str> = asked
            .iter()
            .map(|request| request["method"].as_str().unwrap())
            .collect();
        assert_eq!(
            methods,
            vec![
                "initialize",
                "initialized",
                "thread/loaded/list",
                "turn/start"
            ]
        );

        let inject = asked.last().unwrap();
        assert_eq!(
            inject["params"]["threadId"], "01a02051-f65b-7260-9afe-13ffe5229bf6",
            "the event belongs in the thread the pane is showing"
        );
        assert_eq!(inject["params"]["input"], serde_json::json!([]));
        assert_eq!(
            inject["params"]["toolOutput"],
            serde_json::json!({
                "name": "omar_event", "namespace": "omar", "output": "CI went red on main"
            })
        );
        assert_eq!(
            inject["params"].as_object().unwrap().len(),
            3,
            "delivery must not override the thread's model, permissions or effort"
        );
        // Every request is JSON-RPC; a notification carries no id.
        assert_eq!(asked[1].get("id"), None);
    }

    #[test]
    fn forgetting_a_worker_deletes_its_one_thread() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("forget.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || fake_app_server(listener, vec!["thread-1"]));
        let stamp = format!("codex:{}", socket.display());
        Codex.forget(&super::super::Target {
            name: "pane",
            pane_pid: 0,
            stamp: Some(&stamp),
        });
        let last: serde_json::Value =
            serde_json::from_str(server.join().unwrap().last().unwrap()).unwrap();
        assert_eq!(last["method"], "thread/delete");
        assert_eq!(last["params"], serde_json::json!({"threadId": "thread-1"}));
    }

    /// An attempt's own app-server runs with memories off, which nothing
    /// else's does, and an attempt never falls back to the exec runner,
    /// which resumes a conversation.
    #[test]
    fn an_attempt_starts_its_own_app_server_without_memories_or_falls_through_to_nothing() {
        let dir = short_tempdir();
        let prompt = dir.path().join("prompt.md");
        std::fs::write(&prompt, "be helpful").unwrap();
        let mut attempt = test_mcp_context(dir.path());
        attempt.topology = Some(crate::manager::TopologyMcpContext {
            run: None,
            team: "Scoped".into(),
            agent: "t.coder".into(),
            endpoint: "localhost:1".into(),
            token: "t".into(),
            effect_schemas: Default::default(),
            attempt: Some(crate::manager::TopologyAttempt {
                id: "attempt".into(),
                key: "key".into(),
                native_session: "unused".into(),
            }),
        });
        // The TUI fallback (OMAR_TUI_WORKFLOW_AGENTS=codex).
        let fallback = |prompt: &Path| {
            tui_launch(&Launch {
                base_command: &Codex.normalize_command(Codex.default_command()),
                prompt_file: prompt,
                substitutions: &[],
                shell_expr: "",
                context: &attempt,
            })
        };
        let line = fallback(&prompt);
        let server = line
            .split(" app-server ")
            .nth(1)
            .and_then(|rest| rest.split(" & ").next())
            .unwrap_or_else(|| panic!("no app-server in {line}"));
        assert!(server.contains(NO_MEMORIES.trim()), "{line}");
        let tui = line.rsplit("; ").next().unwrap();
        assert!(tui.contains("--remote "), "{line}");
        assert!(!tui.contains("memories"), "{line}");
        assert!(
            !line.contains("resume") && !line.contains(" exec "),
            "{line}"
        );
        let agent = build_agent_command(
            Codex.default_command(),
            &prompt,
            &[],
            &test_mcp_context(dir.path()),
        );
        assert!(!agent.contains("memories"), "{agent}");

        // No prompt to give the server: an agent's launch takes the exec
        // runner, an attempt's fails.
        let missing = dir.path().join("missing.md");
        let agent = build_agent_command(
            Codex.default_command(),
            &missing,
            &[],
            &test_mcp_context(dir.path()),
        );
        assert!(
            agent.contains(" backend-runner --backend codex "),
            "{agent}"
        );
        let line = fallback(&missing);
        assert!(line.starts_with("printf "), "{line}");
        assert!(line.ends_with("exit 1"), "{line}");
        assert!(
            line.contains("resets its conversation (per lifetime)"),
            "{line}"
        );
        assert!(
            !line.contains("backend-runner") && !line.contains("--listen"),
            "{line}"
        );
        assert!(Codex.fresh_conversation());
        assert_eq!(Codex.freshness(), super::super::Freshness::Reported);
    }

    /// A workflow agent runs under the protocol runner on its own
    /// app-server, never in the TUI: the pane runs `omar backend-runner`,
    /// whose config carries the server's whole line, and the runner opens the
    /// thread and reports it.
    #[test]
    fn a_workflow_agent_launches_under_the_protocol_runner() {
        let dir = short_tempdir();
        let prompt = dir.path().join("prompt.md");
        std::fs::write(&prompt, "be helpful").unwrap();
        let mut context = test_mcp_context(dir.path());
        let launch = |context: &McpLaunchContext, base: &str| {
            build_agent_command(&format!("{base} -m 'gpt-x'"), &prompt, &[], context)
        };
        // An agent a person may chat with runs under the runner too; only
        // the fallback keeps the terminal UI.
        assert!(launch(&context, "codex").contains("backend-runner"));
        {
            let _tui = crate::backend::TuiForTest::new();
            assert!(!launch(&context, "codex").contains("backend-runner"));
        }
        context.topology = Some(crate::manager::TopologyMcpContext {
            run: None,
            team: "Scoped".into(),
            agent: "t.coder".into(),
            endpoint: "localhost:1".into(),
            token: "t".into(),
            effect_schemas: Default::default(),
            attempt: Some(crate::manager::TopologyAttempt {
                id: "attempt".into(),
                key: "key".into(),
                native_session: "unused".into(),
            }),
        });
        let line = launch(&context, "codex");
        assert!(line.contains("backend-runner --backend codex"), "{line}");
        assert!(
            !line.contains("--remote") && !line.contains("--listen"),
            "{line}"
        );
        let socket = managed::managed_launch_socket(&line).expect("a runner socket");
        assert_eq!(Codex.readiness(&line), super::super::Readiness::Channel);
        let config = line.rsplit_once("--config-file ").unwrap().1;
        let config = managed::unquote_single(config).unwrap();
        let config: crate::backend::runner::Config =
            serde_json::from_slice(&std::fs::read(config).unwrap()).unwrap();
        assert_eq!(config.backend, "codex");
        assert_eq!(config.socket, socket);
        let command = &config.command;
        assert!(command.starts_with("'codex' app-server "), "{command}");
        for part in [
            NO_APPROVALS,
            "-c 'model=\"gpt-x\"'",
            "mcp_servers.omar.command=",
            NO_MEMORIES.trim(),
        ] {
            assert!(command.contains(part), "{part} missing from {command}");
        }
        assert!(!command.contains("check_for_update"), "{command}");
        assert_eq!(
            std::fs::read_to_string(&config.prompt_file).unwrap(),
            "be helpful"
        );
        // OMAR reads the thread back from the runner, and the runner has
        // shown it new.
        let stamp = managed::stamp(&line).unwrap();
        let target = super::super::Target {
            name: "t",
            pane_pid: std::process::id(),
            stamp: Some(&stamp),
        };
        assert_eq!(Codex.conversation_id(&target), None);
        std::fs::write(crate::backend::runner::session_file(&socket), "thread-1").unwrap();
        assert_eq!(Codex.conversation_id(&target).as_deref(), Some("thread-1"));
        // Shown new from what `thread/start` said of it, as a TUI's thread
        // is from `thread/read`.
        let since = std::time::SystemTime::now() - Duration::from_secs(5);
        assert!(Codex.prove_fresh(&target, "thread-1", since).is_err());
        let started = |preview: &str| {
            let thread = serde_json::json!({
                "id": "thread-1", "forkedFromId": null, "parentThreadId": null,
                "preview": preview,
                "createdAt": std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH).unwrap().as_secs(),
            });
            std::fs::write(thread_file(&socket), thread.to_string()).unwrap();
        };
        started("");
        Codex.prove_fresh(&target, "thread-1", since).unwrap();
        assert!(Codex.prove_fresh(&target, "thread-2", since).is_err());
        started("an earlier message");
        let error = Codex.prove_fresh(&target, "thread-1", since).unwrap_err();
        assert!(error.to_string().contains("already holds"), "{error:#}");
        // A flag the app-server has no form of keeps the launch it had: for
        // an attempt, the exec runner's refusal.
        let profile = launch(&context, "codex --profile work");
        assert!(!profile.contains("backend-runner"), "{profile}");
        assert!(profile.contains("(per lifetime)"), "{profile}");
        let _ = std::fs::remove_dir_all(socket.parent().unwrap());
    }

    /// The TUI's flags, in the form the app-server takes them.
    #[test]
    fn a_worker_line_becomes_its_app_server_line() {
        let dir = short_tempdir();
        let context = test_mcp_context(dir.path());
        let overrides = codex_mcp_overrides(&context).unwrap();
        let line = |base: &str| app_server_command(base, &context);
        assert_eq!(
            line("FOO=a\\ b codex --dangerously-bypass-approvals-and-sandbox --model=o3 -c model_reasoning_effort='\"high\"' --enable x --strict-config --dangerously-bypass-hook-trust --no-alt-screen").unwrap(),
            format!(
                "FOO='a b' 'codex' {HOOK_TRUST} app-server {NO_APPROVALS} -c 'model=\"o3\"' \
                 -c 'model_reasoning_effort=\"high\"' --enable 'x' --strict-config {overrides} \
                 -c {NO_PLUGIN_OFFERS}"
            )
        );
        for refused in [
            "codex --profile p",
            "codex -p p",
            "codex --search",
            "codex -C /tmp",
            "codex resume abc",
            "wrapper.sh codex",
            "codex -m",
            "codex -cx=1",
        ] {
            assert_eq!(line(refused), None, "{refused}");
        }
    }

    /// The thread a new TUI opened: none older, forked, a subagent's, or
    /// already holding a message is taken for it.
    #[test]
    fn only_a_thread_opened_since_the_attempt_began_is_new() {
        let since = std::time::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let fresh = serde_json::json!({
            "id": "t", "forkedFromId": null, "parentThreadId": null, "preview": "",
            "createdAt": 1_800_000_000,
        });
        new_thread(&fresh, "t", since).unwrap();
        let mut bare = fresh.clone();
        bare.as_object_mut().unwrap().remove("forkedFromId");
        bare.as_object_mut().unwrap().remove("parentThreadId");
        new_thread(&bare, "t", since).unwrap();
        for (field, value, says) in [
            ("id", serde_json::json!("other"), "instead"),
            ("forkedFromId", serde_json::json!("old"), "forked from"),
            ("parentThreadId", serde_json::json!("lead"), "subagent"),
            ("preview", serde_json::json!("Step one"), "already holds"),
            ("preview", serde_json::Value::Null, "no preview"),
            (
                "createdAt",
                serde_json::json!(1_799_999_999),
                "before the attempt",
            ),
            ("createdAt", serde_json::Value::Null, "no createdAt"),
        ] {
            let mut thread = fresh.clone();
            thread[field] = value;
            let error = new_thread(&thread, "t", since).unwrap_err().to_string();
            assert!(error.contains(says), "{field}: {error}");
        }
    }

    /// Asked of the live app-server, metadata only: Codex refuses the turns
    /// of a paginated thread.
    #[test]
    fn freshness_is_read_back_from_the_app_server() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("fresh.sock");
        let stamp = format!("codex:{}", socket.display());
        let target = super::super::Target {
            name: "pane",
            pane_pid: 0,
            stamp: Some(&stamp),
        };
        let since = std::time::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        for (threads, id, ok) in [
            (vec!["thread-1"], "thread-1", true),
            (vec!["thread-2"], "thread-1", false),
            (vec!["thread-1", "thread-2"], "thread-1", false),
        ] {
            let listener = UnixListener::bind(&socket).unwrap();
            let server = std::thread::spawn(move || fake_app_server(listener, threads));
            assert_eq!(Codex.prove_fresh(&target, id, since).is_ok(), ok, "{id}");
            let asked: Vec<serde_json::Value> = server
                .join()
                .unwrap()
                .iter()
                .map(|body| serde_json::from_str(body).unwrap())
                .collect();
            let read = asked.iter().find(|r| r["method"] == "thread/read");
            if ok {
                assert_eq!(
                    read.unwrap()["params"],
                    serde_json::json!({"threadId": "thread-1", "includeTurns": false})
                );
            } else {
                assert!(read.is_none(), "{asked:?}");
            }
            std::fs::remove_file(&socket).unwrap();
        }
        assert!(Codex
            .prove_fresh(&target, "thread-1", since + Duration::from_secs(1))
            .is_err());
    }

    #[test]
    fn an_active_turn_accepts_one_event_without_injection_or_interrupt() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("active.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            fake_app_server_reply(
                listener,
                vec!["thread"],
                serde_json::json!({"result": {"turn": {"id": "already-active", "status": "inProgress", "items": [], "error": null}}}),
                Duration::ZERO,
            )
        });
        deliver_via_app_server(&socket, "event during a tool call").unwrap();
        let requests: Vec<serde_json::Value> = server
            .join()
            .unwrap()
            .iter()
            .map(|body| serde_json::from_str(body).unwrap())
            .collect();
        let writes: Vec<_> = requests
            .iter()
            .filter(|request| request["params"].get("threadId").is_some())
            .collect();
        assert_eq!(
            writes.len(),
            1,
            "start and inject together would duplicate the event"
        );
        assert_eq!(writes[0]["method"], "turn/start");
        assert_eq!(writes[0]["params"]["input"], serde_json::json!([]));
        assert_eq!(
            writes[0]["params"]["toolOutput"]["output"],
            "event during a tool call"
        );
    }

    #[test]
    fn interrupt_stops_the_running_turn_and_leaves_an_idle_thread_alone() {
        let interrupt = |status: &'static str| {
            let dir = tempfile::tempdir().unwrap();
            let socket = dir.path().join("interrupt.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let server = std::thread::spawn(move || {
                fake_app_server_reply(
                    listener,
                    vec!["thread"],
                    serde_json::json!({"result": {"turn": {"id": "turn-7", "status": status, "items": [], "error": null}}}),
                    Duration::ZERO,
                )
            });
            let outcome = interrupt_via_app_server(&socket).unwrap();
            let asked: Vec<serde_json::Value> = server
                .join()
                .unwrap()
                .iter()
                .map(|body| serde_json::from_str(body).unwrap())
                .collect();
            (outcome, asked)
        };

        let (outcome, asked) = interrupt("inProgress");
        assert_eq!(outcome, super::super::Interrupt::Stopped);
        let last = asked.last().unwrap();
        assert_eq!(last["method"], "turn/interrupt");
        assert_eq!(
            last["params"],
            serde_json::json!({"threadId": "thread", "turnId": "turn-7"})
        );

        let (outcome, asked) = interrupt("completed");
        assert_eq!(outcome, super::super::Interrupt::Idle);
        assert!(asked
            .iter()
            .all(|request| request["method"] != "turn/interrupt"));
    }

    #[test]
    fn a_rejected_turn_start_is_not_reported_as_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("rejected.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            fake_app_server_reply(
                listener,
                vec!["thread"],
                serde_json::json!({"error": {"code": -32602, "message": "tool output rejected"}}),
                Duration::ZERO,
            )
        });
        let error = deliver_via_app_server(&socket, "event").unwrap_err();
        assert!(error.to_string().contains("turn/start failed"));
        assert_eq!(
            server.join().unwrap().len(),
            4,
            "do not inject after a rejected wake"
        );
    }

    /// A busy app-server can take longer to answer than a write may take: the
    /// delivery waits for the answer instead of failing at `WRITE_TIMEOUT`.
    #[test]
    fn a_slow_app_server_still_takes_the_delivery() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("slow.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            fake_app_server_reply(
                listener,
                vec!["thread"],
                serde_json::json!({"result": {"turn": {"id": "new-turn", "status": "inProgress", "items": [], "error": null}}}),
                WRITE_TIMEOUT + Duration::from_secs(2),
            )
        });

        deliver_via_app_server(&socket, "standup in 5").expect("a slow answer is still an answer");
        server.join().unwrap();
    }

    #[test]
    fn a_dead_app_server_is_a_failed_delivery_rather_than_a_panic() {
        let dir = tempfile::tempdir().unwrap();
        assert!(deliver_via_app_server(&dir.path().join("gone.sock"), "standup in 5").is_err());
    }

    /// Provisioning retries `open` for 90s, so a bare "Interrupted handshake"
    /// would be 90s of identical lines that name neither the socket nor the
    /// timeout that produced them.
    #[test]
    fn a_silent_app_server_names_the_timeout_rather_than_the_symptom() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("mute.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        // Accept, then say nothing: the upgrade waits out the read timeout.
        let server = std::thread::spawn(move || {
            let held = listener.accept();
            std::thread::sleep(WRITE_TIMEOUT + Duration::from_secs(1));
            drop(held);
        });

        let error = deliver_via_app_server(&socket, "standup in 5")
            .expect_err("a server that never answers cannot take a delivery");
        let error = format!("{error:#}");
        assert!(
            error.contains("did not answer the websocket upgrade"),
            "want the timeout named, got: {error}"
        );
        server.join().unwrap();
    }

    #[test]
    fn a_codex_stamp_names_the_socket_to_inject_through() {
        assert_eq!(
            from_stamp("codex:/Users/ke/.omar/codex/ab12/app.sock"),
            Some(PathBuf::from("/Users/ke/.omar/codex/ab12/app.sock"))
        );
        assert_eq!(from_stamp("codex:"), None);
    }

    #[test]
    fn a_codex_home_is_read_back_out_of_a_launch_command() {
        assert_eq!(
            codex_launch_socket(
                "export CODEX_HOME='/Users/ke/.omar/codex/ab12'; codex --no-alt-screen"
            ),
            Some(codex_socket_path(Path::new("/Users/ke/.omar/codex/ab12")))
        );
        assert_eq!(codex_launch_socket("codex --no-alt-screen"), None);
        assert_eq!(codex_launch_socket("export CODEX_HOME=''; codex"), None);
    }

    #[test]
    fn explicit_codex_socket_wins_over_an_inherited_home() {
        for path in ["/tmp/my sockets/app.sock", "/tmp/it's mine/app.sock"] {
            let command = format!(
                "export CODEX_HOME='/user/home'; export OMAR_CODEX_SOCKET={}; codex",
                crate::manager::shell_single_quote(path)
            );
            assert_eq!(codex_launch_socket(&command), Some(PathBuf::from(path)));
        }
    }

    #[test]
    fn a_home_under_a_directory_with_a_space_comes_back_whole() {
        // Read back through the quoting rather than split on whitespace. Half
        // a path parses as a plausible home, and provisioning would then claim
        // and poll somewhere the pane never was — while the pane's real home,
        // never claimed, ages into the prune.
        for home in [
            "/Users/ke/My Home/.omar/codex/ab12",
            "/Users/ke/it's mine/.omar/codex/ab12",
            "/Users/ke/two  spaces/ab12",
        ] {
            let command = format!(
                "export CODEX_HOME={}; codex app-server --listen unix://",
                crate::manager::shell_single_quote(home)
            );
            assert_eq!(
                codex_launch_socket(&command),
                Some(codex_socket_path(Path::new(home))),
                "in {command}"
            );
        }
        // A word that never closes is not a path worth guessing at.
        assert_eq!(
            codex_launch_socket("export CODEX_HOME='/Users/ke/unterminated"),
            None
        );
    }

    #[test]
    fn an_event_goes_only_to_a_thread_there_is_no_doubt_about() {
        let listed = serde_json::json!({ "data": ["01a0204b-f2e8-73e3-b95a-09abf7616b22"], "nextCursor": null });
        assert_eq!(
            only_thread(&listed).as_deref(),
            Some("01a0204b-f2e8-73e3-b95a-09abf7616b22")
        );

        // Two loaded threads and the app-server will not say which the pane is
        // showing. Creation order does not settle it: `/new` moves the pane to
        // the newer id, `/resume` moves it back to the older one while the
        // abandoned new thread stays loaded. Guessing wrong is delivered,
        // acknowledged, and never read — so OMAR declines and the event goes
        // pending instead.
        let ambiguous = serde_json::json!({
            "data": ["01a0204b-f2e8-73e3-b95a-09abf7616b22", "01a02051-f65b-7260-9afe-13ffe5229bf6"],
        });
        assert_eq!(only_thread(&ambiguous), None);

        // A pane whose TUI has not opened a thread yet is not a channel.
        assert_eq!(only_thread(&serde_json::json!({ "data": [] })), None);
        assert_eq!(only_thread(&serde_json::json!({})), None);
    }

    #[test]
    fn an_ambiguous_pane_reports_a_failure_rather_than_injecting_somewhere() {
        // The caller's cue to retain pending work is an error. Returning `Ok` after
        // injecting into a thread nobody is reading would lose the event with
        // no sign that anything went wrong.
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("app-server-control.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            fake_app_server(
                listener,
                vec![
                    "01a0204b-f2e8-73e3-b95a-09abf7616b22",
                    "01a02051-f65b-7260-9afe-13ffe5229bf6",
                ],
            )
        });

        let failure = deliver_via_app_server(&socket, "CI went red")
            .expect_err("two loaded threads must not be guessed between");
        assert!(
            failure.to_string().contains("no single loaded thread"),
            "unexpected error: {failure}"
        );
        assert_eq!(server.join().unwrap().len(), 3);
    }

    #[test]
    fn a_pane_that_is_gone_takes_its_app_server_with_it() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("app.sock");
        let stamp = format!("codex:{}", socket.display());
        let target = super::super::Target {
            name: "pane",
            pane_pid: 0,
            stamp: Some(&stamp),
        };
        let gone = Codex.deliver(&target, "event").unwrap_err();
        assert!(gone.is::<NotReady>(), "{gone}");

        let listener = UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || fake_app_server(listener, vec!["thread"]));
        Codex.deliver(&target, "event").unwrap();
        server.join().unwrap();
    }
}
