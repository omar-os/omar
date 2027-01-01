//! Claude Code: a system prompt on the line, hooks and the peer socket
//! through one `--settings`, and OMAR's tools over MCP.

pub(crate) mod driver;
pub(crate) mod events;
use std::path::{Path, PathBuf};

use super::{connection, managed, Connection, Login};
use super::{delivery_failed, NotReady, PaneSetup, Target, MCP_TOOL_TIMEOUT_SEC, WRITE_TIMEOUT};
use super::{detect, detect_token, Backend, Kind, Launch};
use crate::manager::{
    actor_file, backend_native_disallowed_tools_csv, managed_agent_command,
    materialize_mcp_context_file, materialize_prompt_file, mcp_ea_dir, omar_server_exe,
    shell_single_quote, write_private_file, McpLaunchContext,
};
use anyhow::{Context, Result};
use std::io::Write;
use std::os::unix::net::UnixStream;
use std::process::Command;

pub struct Claude;

impl Backend for Claude {
    fn has_startup_gates(&self) -> bool {
        true
    }
    fn startup_gate(&self, screen: &str) -> Option<super::StartupGate> {
        // The workspace trust dialog is distinct from tool/command approvals.
        // The bypass-permissions warning follows it on a machine that has never
        // accepted it; OMAR launched with `--dangerously-skip-permissions`, so
        // it is OMAR's choice to accept. Until accepted, Claude Code registers
        // no peer socket.
        //
        // Known headlines: "Accessing workspace:" (through v2.1.352), then
        // "Trust this folder?", "Trust this repository?" (a git worktree: it
        // names the common dir) and "Trust this repository and your home
        // folder?" (v2.1.353). The yes option starts "Yes, I trust this" in
        // all of them. "Trust every worktree…" and "Add and trust this
        // folder?" are other dialogs and are not matched.
        let trust_headline = |line: &str| line.starts_with("Trust this ") && line.ends_with('?');
        let (id, yes) = if screen.contains("Accessing workspace:")
            || screen.lines().map(str::trim).any(trust_headline)
        {
            ("workspace-trust", "Yes, I trust this")
        } else if screen.contains("Bypass Permissions mode") {
            ("bypass-permissions", "Yes, I accept")
        } else {
            return None;
        };
        let keys = (|| -> Option<&'static [&'static str]> {
            if !screen.to_ascii_lowercase().contains("enter to confirm") {
                return None;
            }
            let lines: Vec<_> = screen.lines().map(str::trim).collect();
            // An option's label, without its selection marker or "1." number.
            // Matched by prefix, so a known label with words added after it
            // still matches. Known wordings:
            // - "Yes, I trust this folder": the versions this gate was first
            //   written against (#270).
            // - "Yes, I trust this folder and its repository": v2.1.334.
            // - "Yes, I trust this repository" and "Yes, I trust this
            //   repository and my home folder": v2.1.353.
            let label = |line: &str| {
                let line = line.trim_start_matches(['❯', '›', '>']).trim_start();
                let unnumbered = line.trim_start_matches(|c: char| c.is_ascii_digit());
                match unnumbered.strip_prefix('.') {
                    Some(rest) if unnumbered.len() < line.len() => rest.trim_start(),
                    _ => line,
                }
                .to_owned()
            };
            let yes = lines.iter().position(|line| label(line).starts_with(yes))?;
            let no = lines
                .iter()
                .position(|line| label(line).starts_with("No, exit"))?;
            let selected = |line: &str| line.starts_with(['❯', '›', '>']);
            if selected(lines[yes]) {
                Some(&["Enter"])
            } else if selected(lines[no]) {
                // Wait for the selection to repaint before confirming it.
                Some(if yes > no { &["Down"] } else { &["Up"] })
            } else {
                None
            }
        })()
        .unwrap_or(&[]);
        Some(super::StartupGate {
            id,
            confirms: keys == ["Enter"],
            keys,
        })
    }

    fn kind(&self) -> Kind {
        Kind::Claude
    }
    fn aliases(&self) -> &'static [&'static str] {
        &["claude", "claude-code", "claude_code", "claudecode"]
    }
    fn executables(&self) -> &'static [&'static str] {
        // Homebrew ships Claude Code as a single-file executable named
        // `claude.exe`, which is what the pane reports it is running.
        &["claude", "claude.exe"]
    }
    /// CI pins and tests these; `max` is tests/ci/backend_versions.json's newest
    /// compatible (`version::tests::ci_pins_stay_in_each_backends_tested_range`).
    fn tested(&self) -> Option<super::version::Tested> {
        Some(super::version::Tested {
            min: "2.1.274",
            max: "2.1.353",
        })
    }
    fn default_command(&self) -> &'static str {
        "claude --dangerously-skip-permissions"
    }
    fn connection(&self, program: &str) -> Connection {
        match connection::run(program, &["auth", "status"]) {
            Some(output) => auth_status(&output.stdout),
            None => Connection::unknown("`claude auth status` did not answer"),
        }
    }
    fn install_command(&self) -> Option<&'static str> {
        Some("curl -fsSL https://claude.ai/install.sh | bash")
    }
    /// Without a browser it prints a link and takes the code back pasted.
    fn login(&self, _headless: bool) -> Option<Login> {
        Some(Login {
            args: &["auth", "login"],
            note: None,
        })
    }
    fn credential_vars(&self) -> &'static [&'static str] {
        &[
            "ANTHROPIC_API_KEY",
            "ANTHROPIC_AUTH_TOKEN",
            "CLAUDE_CODE_OAUTH_TOKEN",
        ]
    }
    fn logout(&self) -> Option<Login> {
        Some(Login {
            args: &["auth", "logout"],
            note: None,
        })
    }
    fn sign_in_check(&self, _program: &str) -> Option<Vec<&'static str>> {
        Some(vec!["-p", connection::CHECK_PROMPT])
    }
    /// A status line (`⏺`) or a turn's result (`⎿`) ending in "Please run
    /// /login", as every expired, revoked or missing sign-in does, e.g.
    /// "⏺ Login reached its time limit · Please run /login".
    fn signed_out_line(&self, line: &str) -> bool {
        let line = line.trim();
        (line.starts_with('⏺') || line.starts_with('⎿')) && line.ends_with("Please run /login")
    }
    fn reports_signed_out(&self) -> bool {
        true
    }
    /// Under the protocol runner, the conversation the runner opened; in a
    /// terminal UI, the one Claude Code registered for its process.
    fn conversation_id(&self, target: &Target<'_>) -> Option<String> {
        if let Some(stamp) = target.stamp.filter(|s| managed::from_stamp(s).is_some()) {
            return managed::conversation_id(stamp);
        }
        let directory = claude_sessions_dir()?;
        std::iter::once(target.pane_pid)
            .chain(child_pids(target.pane_pid))
            .find_map(|pid| {
                let value: serde_json::Value = serde_json::from_slice(
                    &std::fs::read(directory.join(format!("{pid}.json"))).ok()?,
                )
                .ok()?;
                value["sessionId"].as_str().map(str::to_owned)
            })
    }
    fn readiness_markers(&self) -> &'static [&'static str] {
        &["Claude Code", "❯"]
    }
    /// A resumed conversation repaints its history and no banner, so a live
    /// peer socket counts too. Claude opens it only once the workspace trust
    /// dialog is answered.
    fn startup_finished(&self, screen: &str, pane_pid: u32) -> bool {
        self.readiness_markers()
            .iter()
            .all(|marker| screen.contains(marker))
            || resolve_peer(pane_pid).is_some()
    }
    /// Launched with OMAR's hooks, Claude Code says it is through its
    /// startup dialogs by running the SessionStart hook, which it does only
    /// then (checked on 2.1.274 and 2.1.353, past trust, MCP server and
    /// external import dialogs): until then, not started. Its peer socket is
    /// no sign, as it listens from the first screen on. Launched with the
    /// operator's own `--settings`, it gives no sign; the banner is all.
    fn launch_confirmed(&self, target: &Target<'_>) -> Option<bool> {
        claude_pids(target.pane_pid)
            .any(|pid| process_argv(pid).is_some_and(|argv| argv.contains(" agent-hook ")))
            .then_some(false)
    }
    /// `--session-id` names the conversation a launch opens, and Claude Code
    /// refuses one it already has, so a new id is a new conversation. Auto
    /// memory would hand it what an earlier one saved, so an attempt runs
    /// with it off.
    fn fresh_conversation(&self) -> bool {
        true
    }
    /// `--model`, which takes a full name or an alias.
    fn model_flag(&self, model: &str) -> Option<String> {
        Some(format!(
            "--model {}",
            crate::manager::shell_single_quote(model)
        ))
    }
    /// Every agent runs under OMAR's protocol runner in print mode's
    /// stream-json protocol: no dialog Claude Code paints can hold it, and
    /// Mission Control sees everything it does. The terminal UI is the
    /// fallback (`protocol_agents`).
    fn launch_command(&self, launch: &Launch<'_>) -> String {
        if super::protocol_agents(Kind::Claude, launch.context) {
            return protocol_launch(launch).unwrap_or_else(|error| super::launch_failed(&error));
        }
        tui_launch(launch)
    }
    /// The prompt goes in by file, so it never touches argv and is unbounded;
    /// the placeholders are resolved on disk since nothing pipes it through
    /// sed at launch.
    fn ea_launch_command(
        &self,
        base_command: &str,
        prompt_file: &Path,
        prompt: &str,
        context: &McpLaunchContext,
    ) -> Option<String> {
        std::fs::write(prompt_file, prompt).ok();
        if super::protocol_agents(Kind::Claude, context) {
            return Some(
                ea_protocol_launch(base_command, prompt_file, context)
                    .unwrap_or_else(|error| super::launch_failed(&error)),
            );
        }
        let base_command = with_coordination_hooks(base_command, context);
        // Use a known ID from the first launch, so even an interrupted first
        // turn can be resumed without guessing from the operator's global history.
        let saved = super::saved_conversation(context, "claude");
        let native = saved
            .clone()
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let managed = context.serve.is_some();
        if managed {
            let _ = super::remember_conversation(context, "claude", &native);
        }
        let launch_base = if managed {
            format!(
                "{base_command} {} {}",
                if saved.is_some() {
                    "--resume"
                } else {
                    "--session-id"
                },
                shell_single_quote(&native)
            )
        } else {
            base_command.to_owned()
        };
        let base_command = launch_base.as_str();
        let launch = match materialize_claude_mcp_config(context) {
            Some(mcp_config) => format!(
                "{} --append-system-prompt-file {} --mcp-config {} --disallowedTools {}{}",
                base_command,
                shell_single_quote(&prompt_file.display().to_string()),
                shell_single_quote(&mcp_config.display().to_string()),
                shell_single_quote(&ea_disallowed_tools_csv()),
                omar_agent_flag(context).unwrap_or_default(),
            ),
            None => format!(
                "{} --append-system-prompt-file {}",
                base_command,
                shell_single_quote(&prompt_file.display().to_string()),
            ),
        };
        Some(if saved.is_some() {
            let fresh = launch.replace(
                &format!("--resume {}", shell_single_quote(&native)),
                &format!("--session-id {}", shell_single_quote(&native)),
            );
            format!("{launch} || {fresh}")
        } else {
            launch
        })
    }

    /// Every launch passes through here, so this is where a claude pane is
    /// told to take OMAR's events over its peer socket.
    fn prepare_pane(&self, _session: &str, command: &str) -> Result<PaneSetup> {
        if managed::managed_launch_socket(command).is_some() {
            return Ok(PaneSetup {
                command: command.to_string(),
                ..PaneSetup::default()
            });
        }
        Ok(PaneSetup::interactive(&ensure_claude_inbound_settings(
            command,
        )))
    }
    /// The peer socket is found from the process, not from a stamp: a pane
    /// whose backend has restarted has a new registry entry.
    fn discover_and_deliver(&self, target: &Target<'_>, text: &str) -> Result<()> {
        let Some(peer) = resolve_peer(target.pane_pid) else {
            return Err(NotReady("no claude peer socket accepts messages").into());
        };
        peer.deliver(text)
            .with_context(|| delivery_failed(target, "claude peer socket"))
    }
    /// Esc, as the operator would press it. A working turn's footer offers
    /// "esc to interrupt"; an idle one does not, and Esc there could edit a draft.
    fn discover_and_interrupt(
        &self,
        _target: &Target<'_>,
        screen: &str,
    ) -> Result<super::Interrupt> {
        Ok(super::key_while_offered(
            screen,
            "esc to interrupt",
            "Escape",
        ))
    }
}

/// Environment a worker's Claude Code starts with, on either launch path.
fn worker_env(context: &McpLaunchContext) -> String {
    // With no Claude Code transcript a worker stays out of the Claude app
    // sidebar.
    let skip_history = if super::ephemeral_worker(context) {
        "CLAUDE_CODE_SKIP_PROMPT_HISTORY=1 "
    } else {
        ""
    };
    // Auto memory (with the team and subagent memory it gates) lives
    // outside the workspace and outlives the run, and org memory stores
    // are shared by every conversation that syncs them: either would
    // carry one attempt's notes into the next. Env vars, since Claude
    // keeps only the last `--settings`, which the hooks may use.
    let no_memory = if context
        .topology
        .as_ref()
        .is_some_and(|t| t.attempt.is_some())
    {
        "CLAUDE_CODE_DISABLE_AUTO_MEMORY=1 CLAUDE_CODE_DISABLE_ORG_MEMORY=1 "
    } else {
        ""
    };
    // A prompt suggestion is one more model request after every turn,
    // for a hint that no one reads in a worker's terminal.
    let no_suggestions = if context.agent_name.is_some() || context.topology.is_some() {
        "CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION=false "
    } else {
        ""
    };
    format!("{no_memory}{skip_history}{no_suggestions}")
}

/// A worker's terminal-UI launch: the fallback for a workflow agent, and how
/// every agent a person may chat with runs.
fn tui_launch(launch: &Launch<'_>) -> String {
    let base_command = with_coordination_hooks(launch.base_command, launch.context);
    let attempt = launch
        .context
        .topology
        .as_ref()
        .and_then(|topology| topology.attempt.as_ref());
    let base_command = match attempt {
        Some(attempt) => format!(
            "{base_command} --session-id {}",
            shell_single_quote(&attempt.native_session)
        ),
        None => base_command,
    };
    let command = match materialize_claude_mcp_config(launch.context) {
        Some(mcp_config) => format!(
            "{} --append-system-prompt \"{}\" --mcp-config {} --disallowedTools {}",
            base_command,
            launch.shell_expr,
            shell_single_quote(&mcp_config.display().to_string()),
            // Only workers lose Workflow; the OMAR agent runs Claude workflows.
            shell_single_quote(&format!(
                "{},Workflow",
                backend_native_disallowed_tools_csv()
            )),
        ),
        None => format!(
            "{} --append-system-prompt \"{}\"",
            base_command, launch.shell_expr
        ),
    };
    format!("{}{command}", worker_env(launch.context))
}

/// The OMAR agent asks its operator with `omar_reply`. Claude Code's own
/// question reaches Mission Control as a permission to grant, and granting it
/// answers nothing.
fn ea_disallowed_tools_csv() -> String {
    format!("{},AskUserQuestion", backend_native_disallowed_tools_csv())
}

/// The OMAR agent's launch under the protocol runner: its line as the
/// terminal UI would take it, minus the conversation flags, which the runner
/// chooses (resuming the chat's saved conversation when it still exists).
fn ea_protocol_launch(
    base_command: &str,
    prompt_file: &Path,
    context: &McpLaunchContext,
) -> Result<String> {
    let mcp_config =
        materialize_claude_mcp_config(context).context("cannot write Claude's MCP config")?;
    let command = format!(
        "{} --append-system-prompt-file {} --mcp-config {} --disallowedTools {}{}",
        with_coordination_hooks(base_command, context),
        shell_single_quote(&prompt_file.display().to_string()),
        shell_single_quote(&mcp_config.display().to_string()),
        shell_single_quote(&ea_disallowed_tools_csv()),
        omar_agent_flag(context).unwrap_or_default(),
    );
    managed_agent_command("claude", &command, prompt_file, context, None)
}

/// A worker's or workflow agent's launch: the worker's line, which the runner puts in
/// print mode on the conversation it chooses (see `backend::claude::driver`).
/// The instructions go in by file, as the system prompt; each turn carries
/// only its message.
fn protocol_launch(launch: &Launch<'_>) -> Result<String> {
    let rendered = materialize_prompt_file(launch.prompt_file, launch.substitutions);
    let mcp_config = materialize_claude_mcp_config(launch.context)
        .context("cannot write Claude's MCP config")?;
    let command = format!(
        "{}{} --append-system-prompt-file {} --mcp-config {} --disallowedTools {}",
        worker_env(launch.context),
        with_coordination_hooks(launch.base_command, launch.context),
        shell_single_quote(&rendered.display().to_string()),
        shell_single_quote(&mcp_config.display().to_string()),
        shell_single_quote(&format!(
            "{},Workflow",
            backend_native_disallowed_tools_csv()
        )),
    );
    managed_agent_command("claude", &command, &rendered, launch.context, None)
}

/// `--settings '{"crossSessionInbound":"accept"}'`, as it goes on a launch line.
///
/// It lets OMAR deliver events over Claude Code's cross-session peer socket.
/// Without it the session holds an inbound message behind an approval dialog —
/// OMAR does not attest a permission mode, and an agent launched with
/// `--dangerously-skip-permissions` distrusts a sender that has not. The dialog
/// covers the composer, so the held message is worse than no channel at all.
/// `channel` looks for the same setting before it uses the socket.
pub(crate) fn claude_inbound_settings() -> String {
    format!("--settings {}", shell_single_quote(CLAUDE_INBOUND_ACCEPT))
}

/// Put the inbound-peer setting on a claude launch line that has none.
///
/// It goes right after the `claude` token: order means nothing to claude, and
/// the end of the line may belong to a pipe or to a second command. A line
/// that already carries `--settings` is the operator's and is left alone —
/// Claude Code keeps only the last one it is given, so adding another would
/// replace theirs. Other backends' lines come back unchanged.
pub fn ensure_claude_inbound_settings(command: &str) -> String {
    if !detect(command).is_some_and(|b| b.kind() == Kind::Claude)
        || command
            .split_whitespace()
            .any(|token| token == "--settings" || token.starts_with("--settings="))
    {
        return command.to_string();
    }
    let mut end = 0;
    for token in command.split_whitespace() {
        let start = end + command[end..].find(token).expect("token was cut from here");
        end = start + token.len();
        if detect_token(token).is_some_and(|b| b.kind() == Kind::Claude) {
            break;
        }
    }
    format!(
        "{} {}{}",
        &command[..end],
        claude_inbound_settings(),
        &command[end..]
    )
}

/// ` --agents '<json>'`: the `omar` agent a Workflow `agent()` is routed to. It
/// holds its own `--hold` MCP server, named `omar-hold` so it cannot collide
/// with the OMAR agent's `omar` server. `mcpServers` is set here because Claude Code
/// ignores it in plugin agents. The workflow guard hook (see
/// `with_coordination_hooks`) denies scripts that skip this agent. Workers
/// run ephemeral: Omar clears their session history at teardown.
fn omar_agent_flag(context: &McpLaunchContext) -> Option<String> {
    let prompt = include_str!("../../../prompts/claude-workflow-agent.md");
    let tools: Vec<_> = crate::mcp::HOLD_TOOLS
        .iter()
        .map(|tool| format!("mcp__omar-hold__{tool}"))
        .collect();
    let agents = serde_json::json!({"omar": {
        "description": "Runs one workflow agent as an Omar-managed worker; route every Workflow agent() here.",
        "prompt": prompt,
        "model": "haiku",
        "tools": tools,
        "mcpServers": [{"omar-hold": {
            "command": omar_server_exe()?,
            "args": ["mcp-server", "--context-file", materialize_mcp_context_file(context)?, "--hold"],
        }}],
    }});
    Some(format!(
        " --agents {}",
        shell_single_quote(&agents.to_string())
    ))
}

/// Keep caller-supplied settings intact. The durable scheduler and MCP
/// projections still supervise sessions whose custom settings own their hooks.
pub(crate) fn with_coordination_hooks(command: &str, context: &McpLaunchContext) -> String {
    if command
        .split_whitespace()
        .any(|t| t == "--settings" || t.starts_with("--settings="))
    {
        return command.to_owned();
    }
    if context.topology.is_some() {
        return with_completion_hook(command, context);
    }
    let Some(context_file) = materialize_mcp_context_file(context) else {
        return command.to_owned();
    };
    let Some(exe) = omar_server_exe() else {
        return command.to_owned();
    };
    let exe = shell_single_quote(&exe.display().to_string());
    let hook = format!(
        "{exe} agent-hook --context-file {}",
        shell_single_quote(&context_file.display().to_string())
    );
    let guard = format!("{exe} claude-hook workflow-guard");
    let handler = serde_json::json!([{"hooks":[{"type":"command","command":hook,"timeout":5}]}]);
    // The events that say only whether a dialog waits on the user: see
    // `tmux::prompt`. SessionStart, UserPromptSubmit and Stop say it too.
    let signal = serde_json::json!({"hooks":[{"type":"command","command":format!("{hook} --prompt-only"),"timeout":5}]});
    // Thinking summaries make Claude Code put its thinking's text in the
    // stream (and the TUI), where Mission Control shows it collapsed.
    let mut settings = serde_json::json!({"crossSessionInbound":"accept","showThinkingSummaries":true,"hooks":{
        "SessionStart":handler,"UserPromptSubmit":handler,"Stop":handler,
        "PreToolUse":[signal,{"matcher":"Workflow","hooks":[{"type":"command","command":guard,"timeout":5}]}],
        "Notification":[signal],"PostToolUse":[signal],"PostToolUseFailure":[signal],
        "SubagentStop":[signal],"SessionEnd":[signal]
    }});
    // Only an OMAR agent under `serve` has an operator to answer.
    if context.serve.is_some() {
        settings["hooks"]["PostToolBatch"] = handler;
    }
    format!(
        "{command} --settings {}",
        shell_single_quote(&settings.to_string())
    )
}

/// A topology agent's task is over once OMAR accepts its completion, so its
/// turn ends there. Left to run on, the model is called once more, to write a
/// closing line nobody reads. Claude Code runs PostToolUse only after a call
/// that succeeded: a refused completion leaves the turn open to correct it.
/// A turn that ends with the task still open is another matter, which Stop
/// tells OMAR of (`supervision::hook_response`).
fn with_completion_hook(command: &str, context: &McpLaunchContext) -> String {
    let Some(exe) = omar_server_exe() else {
        return command.to_owned();
    };
    let exe = shell_single_quote(&exe.display().to_string());
    let run =
        |command: String| serde_json::json!([{"type":"command","command":command,"timeout":5}]);
    let mut settings = serde_json::json!({"crossSessionInbound":"accept","showThinkingSummaries":true,"hooks":{
        "PostToolUse":[{"matcher":"mcp__omar__omar_complete","hooks":run(format!("{exe} claude-hook task-complete"))}]
    }});
    if let Some(file) = materialize_mcp_context_file(context) {
        let file = shell_single_quote(&file.display().to_string());
        settings["hooks"]["Stop"] =
            serde_json::json!([{"hooks":run(format!("{exe} agent-hook --context-file {file}"))}]);
    }
    format!(
        "{command} --settings {}",
        shell_single_quote(&settings.to_string())
    )
}

pub(crate) fn materialize_claude_mcp_config(context: &McpLaunchContext) -> Option<PathBuf> {
    let server_exe = omar_server_exe()?;
    let context_file = materialize_mcp_context_file(context)?;
    let json = serde_json::json!({
        "mcpServers": {
            "omar": {
                "type": "stdio",
                "command": server_exe,
                "args": ["mcp-server", "--context-file", context_file],
                // Per-server tool-call timeout in ms; overrides
                // MCP_TOOL_TIMEOUT, which the operator's env may shorten.
                "timeout": MCP_TOOL_TIMEOUT_SEC * 1000,
                // Otherwise every agent spends a model call on searching for
                // the tool it hands its work in with.
                "alwaysLoad": context.topology.is_some() || context.serve.is_some(),
            }
        }
    });

    let dir = mcp_ea_dir(context)?;
    let path = match &context.topology {
        Some(topology) => dir.join(format!(
            "claude-mcp-topology-{}-{}.json",
            topology.team, topology.agent
        )),
        None => dir.join(actor_file(context.agent_name.as_deref(), "claude-mcp")),
    };
    write_private_file(&path, &serde_json::to_vec(&json).ok()?).ok()?;
    Some(path)
}

/// The setting a Claude Code session must be launched with before a peer
/// message reaches the model instead of an approval dialog. This is how it
/// appears in the process's argv, once the shell has stripped the quotes the
/// launch command put around it.
pub(crate) const CLAUDE_INBOUND_ACCEPT: &str = r#"{"crossSessionInbound":"accept"}"#;

/// Claude Code's cross-session peer socket. The message is appended to the
/// session's command queue, which is a separate structure from the input
/// buffer, so a draft in the composer is untouched.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Peer {
    pub(crate) socket: PathBuf,
    pub(crate) token: String,
}

impl Peer {
    pub(crate) fn deliver(&self, text: &str) -> Result<()> {
        let mut stream = UnixStream::connect(&self.socket)
            .with_context(|| format!("connect to {}", self.socket.display()))?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        stream
            .write_all(claude_peer_frames(&self.token, text).as_bytes())
            .context("write peer message")?;
        stream.flush().context("flush peer message")?;
        Ok(())
    }
}

/// The peer of a pane, if its backend offers one.
///
/// `pane_pid` is the pane's own process. The backend may be a child of it
/// when the pane runs a shell, so its children are checked too.
pub(crate) fn resolve_peer(pane_pid: u32) -> Option<Peer> {
    let sessions = claude_sessions_dir()?;
    std::iter::once(pane_pid)
        .chain(child_pids(pane_pid))
        .find_map(|pid| claude_peer(&sessions, pid).filter(|_| accepts_peer_messages(pid)))
}

/// The processes a pane's Claude Code may be: the pane's own, or a child.
fn claude_pids(pane_pid: u32) -> impl Iterator<Item = u32> {
    std::iter::once(pane_pid).chain(child_pids(pane_pid))
}

/// The two newline-delimited JSON frames a peer sends: authenticate, then the
/// message itself.
///
/// `priority: "next"` queues the event behind any turn already running instead
/// of preempting it — an event is news, not an interrupt.
pub(crate) fn claude_peer_frames(token: &str, text: &str) -> String {
    let auth = serde_json::json!({ "type": "auth", "token": token });
    let message = serde_json::json!({
        "type": "user",
        "priority": "next",
        "message": { "role": "user", "content": text },
    });
    format!("{}\n{}\n", auth, message)
}

pub(crate) fn claude_sessions_dir() -> Option<PathBuf> {
    Some(dirs::home_dir()?.join(".claude").join("sessions"))
}

/// Read one session's registry entry and its peer token.
///
/// Claude Code writes `<pid>.json` describing the session and a sibling
/// `<pid>.<hash>.key` holding the token a peer must present.
pub(crate) fn claude_peer(sessions: &Path, pid: u32) -> Option<Peer> {
    let registry = std::fs::read_to_string(sessions.join(format!("{}.json", pid))).ok()?;
    let registry: serde_json::Value = serde_json::from_str(&registry).ok()?;
    let socket = PathBuf::from(registry.get("messagingSocketPath")?.as_str()?);
    if !socket.exists() {
        return None;
    }

    let prefix = format!("{}.", pid);
    let token = std::fs::read_dir(sessions)
        .ok()?
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .find(|path| {
            path.extension().is_some_and(|ext| ext == "key")
                && path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(&prefix))
        })
        .and_then(|path| std::fs::read_to_string(path).ok())
        .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
        .and_then(|key| key.get("peerToken")?.as_str().map(str::to_string))?;

    Some(Peer { socket, token })
}

/// Will this Claude Code session take a peer message, rather than hold it?
///
/// A session that bypasses permission prompts holds a peer message behind an
/// approval dialog unless it was told to accept them — on its launch line, or
/// in the operator's own settings. The socket takes the bytes either way, so
/// the delivery looks successful while the event sits unread until a human
/// approves it. A session told neither way — started by an older OMAR, or by
/// hand — has no available channel until configured to accept peer messages.
pub(crate) fn accepts_peer_messages(pid: u32) -> bool {
    launched_to_accept(pid) || settings_accept(&claude_user_settings())
}

/// Was `--settings` with [`CLAUDE_INBOUND_ACCEPT`] on the process's launch line?
fn launched_to_accept(pid: u32) -> bool {
    process_argv(pid).is_some_and(|argv| argv_settings_accept(&argv))
}

fn argv_settings_accept(argv: &str) -> bool {
    // OMAR may combine inbound acceptance with lifecycle hooks in one native
    // settings object. Compare the setting, not one exact JSON serialization.
    let Some((_, tail)) = argv.rsplit_once("--settings") else {
        return false;
    };
    let Some(settings) = tail.strip_prefix('=').or_else(|| tail.strip_prefix(' ')) else {
        return false;
    };
    serde_json::Deserializer::from_str(settings.trim_start())
        .into_iter::<serde_json::Value>()
        .next()
        .and_then(Result::ok)
        .is_some_and(|value| value["crossSessionInbound"] == "accept")
}

/// A process's arguments, space-joined. `/proc` is exact and needs no other
/// tool; `ps` covers macOS.
fn process_argv(pid: u32) -> Option<String> {
    if let Ok(raw) = std::fs::read(format!("/proc/{}/cmdline", pid)) {
        return Some(String::from_utf8_lossy(&raw).replace('\0', " "));
    }
    Command::new("ps")
        .args(["-ww", "-o", "command=", "-p", &pid.to_string()])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).into_owned())
}

/// Does a Claude Code settings file accept inbound peer messages?
///
/// A managed or repository setting can still tighten this to `hold`. That is
/// the operator's stated wish, and the message is then shown to them.
fn settings_accept(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|body| serde_json::from_str::<serde_json::Value>(&body).ok())
        .is_some_and(|settings| {
            settings
                .get("crossSessionInbound")
                .and_then(|value| value.as_str())
                == Some("accept")
        })
}

fn claude_user_settings() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".claude")
        .join("settings.json")
}

pub(crate) fn child_pids(parent: u32) -> Vec<u32> {
    Command::new("pgrep")
        .args(["-P", &parent.to_string()])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| {
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .filter_map(|line| line.trim().parse().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// `claude auth status` prints JSON, and exits 1 when signed out.
fn auth_status(stdout: &str) -> Connection {
    let Ok(status) = serde_json::from_str::<serde_json::Value>(stdout) else {
        return Connection::unknown("`claude auth status` needs a newer Claude Code");
    };
    if status["loggedIn"] != true {
        return Connection::SignedOut;
    }
    let via = match (
        status["authMethod"].as_str(),
        status["subscriptionType"].as_str(),
    ) {
        (Some("claude.ai"), Some(plan)) => {
            let mut plan = plan.chars();
            let first = plan.next().map(|c| c.to_uppercase().collect::<String>());
            format!("Claude {}{}", first.unwrap_or_default(), plan.as_str())
        }
        (Some("api_key"), _) => match status["apiKeySource"].as_str() {
            Some(source) => format!("API key ({source})"),
            None => "API key".to_string(),
        },
        (Some(method), _) => method.to_string(),
        (None, _) => return Connection::Connected { via: None },
    };
    Connection::connected(via)
}

#[cfg(test)]
mod tests {
    #[test]
    fn auth_status_names_the_plan_or_the_key_it_signed_in_with() {
        use super::{auth_status, Connection};
        assert_eq!(
            auth_status(
                r#"{"loggedIn": true, "authMethod": "claude.ai", "subscriptionType": "max"}"#
            ),
            Connection::connected("Claude Max")
        );
        assert_eq!(
            auth_status(
                r#"{"loggedIn": true, "authMethod": "api_key", "apiKeySource": "ANTHROPIC_API_KEY"}"#
            ),
            Connection::connected("API key (ANTHROPIC_API_KEY)")
        );
        assert_eq!(
            auth_status(r#"{"loggedIn": false, "authMethod": "none"}"#),
            Connection::SignedOut
        );
        assert!(matches!(
            auth_status("error: unknown command 'auth'"),
            Connection::Unknown { .. }
        ));
    }

    #[test]
    fn a_lost_sign_in_is_its_own_status_line_not_text_it_shows() {
        use super::Backend;
        let claude = super::Claude;
        for line in [
            "⏺ Login expired · Please run /login",
            "⏺ Login reached its time limit · Please run /login",
            "  ⎿  OAuth token has expired · Please run /login",
        ] {
            assert!(claude.signed_out_line(line), "{line}");
        }
        for line in [
            "The log says Login expired · Please run /login",
            "⏺ Users see \"Please run /login\" when the token expires.",
            "❯ /login",
        ] {
            assert!(!claude.signed_out_line(line), "{line}");
        }
    }

    #[test]
    fn startup_trust_gate_handles_both_option_orders_and_current_selection() {
        use super::Backend;
        for (options, expected) in [
            ("❯ No, exit\n  Yes, I trust this folder", vec!["Down"]),
            ("  Yes, I trust this folder\n❯ No, exit", vec!["Up"]),
            (
                "❯ 1. Yes, I trust this folder\n  2. No, exit",
                vec!["Enter"],
            ),
            ("  No, exit\n  Yes, I trust this folder", vec![]),
            (
                "❯ No, exit\n  Yes, I trust this folder and its repository",
                vec!["Down"],
            ),
            (
                "  No, exit\n❯ Yes, I trust this folder and its repository",
                vec!["Enter"],
            ),
            (
                "› 2. Yes, I trust this folder and its repository\n  1. No, exit",
                vec!["Enter"],
            ),
            // Prose naming the option is not the option.
            ("Pick Yes, I trust this folder to go on\n❯ No, exit", vec![]),
        ] {
            for hint in ["Enter to confirm", "enter to confirm", "ENTER TO CONFIRM"] {
                let screen = format!(
                    "Accessing workspace:\n/tmp/team/worktree\n{options}\n{hint} · Esc to cancel"
                );
                assert_eq!(
                    super::Claude.startup_gate(&screen).unwrap().keys,
                    expected,
                    "{hint}"
                );
            }
        }
        let partial = super::Claude
            .startup_gate("Accessing workspace:\nClaude Code\n❯")
            .unwrap();
        assert!(partial.keys.is_empty());
        assert!(!partial.confirms);
        assert!(super::Claude
            .startup_gate("Allow Bash?\n❯ Yes\nNo")
            .is_none());
        assert!(super::Claude
            .startup_gate("Claude Code\n❯ Describe workspace trust")
            .is_none());
    }

    /// The v2.1.353 dialogs, as captured from a real pane.
    #[test]
    fn startup_trust_gate_recognizes_v2_1_353_headlines() {
        use super::Backend;
        let dialog = |headline: &str, path: &str, yes: &str| {
            format!(
                " {headline}\n\n {path}\n\n Files here can run code without asking. Learn more\n\n \
                 ❯ No, exit\n   {yes}\n\n enter to confirm · esc to cancel"
            )
        };
        for (headline, path, yes) in [
            (
                "Trust this repository?",
                "/s/workspace-history/u1/repository.git\n Opened from /s/workspaces/u1/worktree",
                "Yes, I trust this repository",
            ),
            ("Trust this folder?", "/s/plain", "Yes, I trust this folder"),
            (
                "Trust this repository and your home folder?",
                "/home/alice/.git",
                "Yes, I trust this repository and my home folder",
            ),
        ] {
            let screen = dialog(headline, path, yes);
            let gate = super::Claude.startup_gate(&screen).expect(headline);
            assert_eq!(gate.id, "workspace-trust");
            assert_eq!(gate.keys, ["Down"], "{headline}");
            let selected = screen
                .replace("❯ No, exit", "  No, exit")
                .replace(&format!("  {yes}"), &format!("❯ {yes}"));
            assert_eq!(
                super::Claude.startup_gate(&selected).unwrap().keys,
                ["Enter"]
            );
        }
        // Other trust dialogs are not this one, and are left to the operator.
        for (headline, yes) in [
            (
                "Trust every worktree listed in this folder, now or later?",
                "Yes, trust every listed worktree",
            ),
            ("Add and trust this folder?", "Yes, add it"),
        ] {
            assert!(super::Claude
                .startup_gate(&dialog(headline, "/s", yes))
                .is_none());
        }
    }

    #[test]
    fn startup_bypass_permissions_warning_is_accepted() {
        use super::Backend;
        for (options, expected) in [
            ("❯ No, exit\n  Yes, I accept", vec!["Down"]),
            ("❯ 1. No, exit\n  2. Yes, I accept", vec!["Down"]),
            ("  No, exit\n❯ Yes, I accept", vec!["Enter"]),
            ("  No, exit\n  Yes, I accept", vec![]),
        ] {
            for hint in ["Enter to confirm", "enter to confirm", "ENTER TO CONFIRM"] {
                let screen = format!(
                    "WARNING: Claude Code running in Bypass Permissions mode\n{options}\n{hint} · Esc to cancel"
                );
                let gate = super::Claude.startup_gate(&screen).unwrap();
                assert_eq!(gate.id, "bypass-permissions");
                assert_eq!(gate.keys, expected, "{hint}");
                assert_eq!(gate.confirms, expected == ["Enter"]);
            }
        }
        // Its own words on screen are not a dialog without the confirm hint.
        let partial = super::Claude
            .startup_gate("Claude Code running in Bypass Permissions mode\n❯")
            .unwrap();
        assert!(partial.keys.is_empty());
    }

    use super::*;
    use crate::manager::tests::*;
    use crate::manager::TopologyMcpContext;
    use std::io::Read;
    use std::os::unix::net::UnixListener;

    /// omar_complete waits on a task's check; Claude's per-server timeout
    /// (ms) must outlast it, whatever MCP_TOOL_TIMEOUT the operator set.
    #[test]
    fn the_omar_server_outwaits_a_long_check() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::manager::tests::test_mcp_context(dir.path());
        let path = materialize_claude_mcp_config(&context).unwrap();
        let config: serde_json::Value =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert_eq!(config["mcpServers"]["omar"]["timeout"], 86_400_000);
    }

    #[test]
    fn workflow_agents_and_the_omar_agent_start_with_their_tools() {
        let dir = tempfile::tempdir().unwrap();
        let always = |context: &McpLaunchContext| {
            let path = materialize_claude_mcp_config(context).unwrap();
            let config: serde_json::Value =
                serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
            config["mcpServers"]["omar"]["alwaysLoad"] == true
        };
        let plain = || crate::manager::tests::test_mcp_context(dir.path());
        assert!(!always(&plain()));
        assert!(always(&McpLaunchContext {
            serve: Some(crate::manager::ServeMcpContext {
                endpoint: "127.0.0.1:1".into(),
                token: "t".into(),
                main: false,
            }),
            ..plain()
        }));
        assert!(always(&McpLaunchContext {
            topology: Some(crate::manager::TopologyMcpContext {
                team: "T".into(),
                agent: "a".into(),
                endpoint: "127.0.0.1:1".into(),
                token: "t".into(),
                effect_schemas: Default::default(),
                attempt: None,
                run: None,
            }),
            ..plain()
        }));
    }

    #[test]
    fn only_the_ea_runs_workflows_and_routes_agents_to_a_held_omar_server() {
        let dir = tempfile::tempdir().unwrap();
        let mut context = crate::manager::tests::test_mcp_context(dir.path());
        let prompt = dir.path().join("prompt.md");
        let ea = Claude
            .ea_launch_command("claude", &prompt, "hi", &context)
            .unwrap();
        // The OMAR agent runs under the runner; its backend line is the
        // runner's.
        let ea = super::managed::runner_command(&ea);
        let denied = |line: &str| {
            line.split("--disallowedTools '")
                .nth(1)
                .unwrap()
                .split('\'')
                .next()
                .unwrap()
                .to_owned()
        };
        assert!(!denied(&ea).contains("Workflow"), "{ea}");
        assert!(denied(&ea).ends_with(",ListAgents,SendMessage,ReportFindings,AskUserQuestion"));
        let words = shlex::split(&ea).unwrap();
        let agents = words.iter().position(|w| w == "--agents").unwrap() + 1;
        let agent: serde_json::Value = serde_json::from_str(&words[agents]).unwrap();
        let agent = &agent["omar"];
        let body = agent["prompt"].as_str().unwrap();
        assert!(body.starts_with("You never do the task yourself"), "{body}");
        assert_eq!(agent["model"], "haiku");
        let server = &agent["mcpServers"][0]["omar-hold"];
        assert_eq!(server["args"][0], "mcp-server");
        assert_eq!(server["args"][3], "--hold");
        for tool in agent["tools"].as_array().unwrap() {
            assert!(tool.as_str().unwrap().starts_with("mcp__omar-hold__"));
        }
        assert!(ea.contains("claude-hook workflow-guard"));

        context.agent_name = Some("worker".into());
        let launch = |context: &McpLaunchContext| {
            tui_launch(&Launch {
                base_command: "claude",
                prompt_file: &prompt,
                substitutions: &[],
                shell_expr: "$(cat p)",
                context,
            })
        };
        let worker = launch(&context);
        assert!(denied(&worker).contains("Workflow"), "{worker}");
        assert!(!worker.contains("--agents"));
        assert!(worker.starts_with(
            "CLAUDE_CODE_SKIP_PROMPT_HISTORY=1 CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION=false claude"
        ));
        context.agent_name = None;
        assert!(launch(&context).starts_with("claude"));
    }

    #[test]
    fn a_claude_launch_line_is_told_to_accept_peer_messages_once() {
        // Without this the session holds OMAR's messages behind an approval
        // dialog that covers the composer, and no event is ever delivered.
        let flag = r#"--settings '{"crossSessionInbound":"accept"}'"#;
        let once = ensure_claude_inbound_settings("claude --dangerously-skip-permissions");
        assert_eq!(
            once,
            format!("claude {flag} --dangerously-skip-permissions")
        );
        assert_eq!(ensure_claude_inbound_settings(&once), once);
        // By the executable: the tail of a line may belong to another program.
        assert_eq!(
            ensure_claude_inbound_settings("TERM=xterm claude -p hi 2>&1 | tee run.log"),
            format!("TERM=xterm claude {flag} -p hi 2>&1 | tee run.log")
        );
        // The delivery side looks for exactly this pair in the pane's argv.
        assert!(once.contains(&format!("--settings '{}'", CLAUDE_INBOUND_ACCEPT)));
    }

    #[test]
    fn an_operators_own_settings_are_not_replaced() {
        // Claude Code keeps only the last `--settings`; adding ours after the
        // operator's would silently drop theirs.
        for line in [
            "claude --settings ~/team.json",
            "claude --settings=~/team.json --dangerously-skip-permissions",
        ] {
            assert_eq!(ensure_claude_inbound_settings(line), line);
        }
    }

    #[test]
    fn only_claude_is_told_about_inbound_peer_messages() {
        // The flag is Claude Code's; handing it to another backend would be an
        // unrecognised argument at launch.
        for base in [
            "codex",
            "opencode",
            "cursor agent --yolo",
            "agy --dangerously-skip-permissions",
            "bash",
        ] {
            let cmd = ensure_claude_inbound_settings(base);
            assert!(
                !cmd.contains("crossSessionInbound"),
                "{base} must not receive a Claude-only flag: {cmd}"
            );
        }
    }

    /// A worker of a `per` lifetime opens the conversation its attempt names;
    /// every other worker opens one of Claude's choosing, as before.
    #[test]
    fn an_attempt_names_the_conversation_its_worker_opens() {
        let dir = tempfile::tempdir().unwrap();
        let mut context = test_mcp_context(dir.path());
        let topology = TopologyMcpContext {
            team: "Scoped".into(),
            agent: "t.coder".into(),
            endpoint: "localhost:1".into(),
            token: "t".into(),
            effect_schemas: Default::default(),
            attempt: None,
            run: None,
        };
        context.topology = Some(topology.clone());
        let launch = |context: &McpLaunchContext| {
            tui_launch(&Launch {
                base_command: "claude --dangerously-skip-permissions",
                prompt_file: Path::new("/tmp/system.md"),
                substitutions: &[],
                shell_expr: "$(cat '/tmp/system.md')",
                context,
            })
        };
        assert!(!launch(&context).contains("--session-id"));
        assert!(launch(&context).contains("CLAUDE_CODE_ENABLE_PROMPT_SUGGESTION=false "));
        assert!(!launch(&context).contains("CLAUDE_CODE_DISABLE_AUTO_MEMORY"));
        assert!(!launch(&context).contains("CLAUDE_CODE_DISABLE_ORG_MEMORY"));
        context.topology = Some(TopologyMcpContext {
            effect_schemas: Default::default(),
            attempt: Some(crate::manager::TopologyAttempt {
                id: "attempt".into(),
                key: "key".into(),
                native_session: "11111111-1111-4111-8111-111111111111".into(),
            }),
            ..topology
        });
        let line = launch(&context);
        assert!(line.contains("--session-id '11111111-1111-4111-8111-111111111111'"));
        assert!(
            line.starts_with("CLAUDE_CODE_DISABLE_AUTO_MEMORY=1 CLAUDE_CODE_DISABLE_ORG_MEMORY=1 "),
            "an attempt must not read an earlier one's memory: {line}"
        );
        assert!(!line.contains("--resume"));
        assert!(Claude.fresh_conversation());
        assert_eq!(
            super::super::fresh_conversation_backends(),
            ["claude", "codex", "opencode", "pi", "jev", "stub"]
        );
    }

    /// A workflow agent runs under the protocol runner, never in the TUI:
    /// the pane runs `omar backend-runner`, whose config carries the
    /// worker's whole line, and the runner picks the conversation.
    #[test]
    fn a_workflow_agent_launches_under_the_protocol_runner() {
        let dir = tempfile::tempdir().unwrap();
        let mut context = test_mcp_context(dir.path());
        let prompt = dir.path().join("system.md");
        std::fs::write(&prompt, "instructions").unwrap();
        let launch = |context: &McpLaunchContext| {
            Claude.launch_command(&Launch {
                base_command: "claude --dangerously-skip-permissions --model 'haiku'",
                prompt_file: &prompt,
                substitutions: &[],
                shell_expr: "$(cat system.md)",
                context,
            })
        };
        // An agent a person may chat with runs under the runner too; only
        // the fallback keeps the terminal UI.
        assert!(launch(&context).contains("backend-runner"));
        {
            let _tui = crate::backend::TuiForTest::new();
            assert!(!launch(&context).contains("backend-runner"));
        }
        context.topology = Some(TopologyMcpContext {
            run: None,
            team: "Scoped".into(),
            agent: "t.coder".into(),
            endpoint: "localhost:1".into(),
            token: "t".into(),
            effect_schemas: Default::default(),
            attempt: Some(crate::manager::TopologyAttempt {
                id: "attempt".into(),
                key: "key".into(),
                native_session: "11111111-1111-4111-8111-111111111111".into(),
            }),
        });
        let line = launch(&context);
        assert!(line.contains("backend-runner --backend claude"), "{line}");
        let socket = managed::managed_launch_socket(&line).expect("a runner socket");
        assert_eq!(Claude.readiness(&line), super::super::Readiness::Channel);
        let config = line.rsplit_once("--config-file ").unwrap().1;
        let config = managed::unquote_single(config).unwrap();
        let config: crate::backend::runner::Config =
            serde_json::from_slice(&std::fs::read(config).unwrap()).unwrap();
        assert_eq!(config.backend, "claude");
        assert_eq!(config.socket, socket);
        let command = &config.command;
        assert!(
            command
                .starts_with("CLAUDE_CODE_DISABLE_AUTO_MEMORY=1 CLAUDE_CODE_DISABLE_ORG_MEMORY=1 "),
            "{command}"
        );
        for part in [
            "claude --dangerously-skip-permissions --model 'haiku'",
            "claude-hook task-complete",
            "--append-system-prompt-file",
            "--mcp-config",
            "Workflow'",
        ] {
            assert!(command.contains(part), "{part} missing from {command}");
        }
        // The runner names the conversation, and prompts in print mode.
        assert!(!command.contains("--session-id") && !command.contains(" -p "));
        // OMAR reads the conversation back from the runner, not the process.
        let stamp = managed::stamp(&line).unwrap();
        let target = Target {
            name: "t",
            pane_pid: std::process::id(),
            stamp: Some(&stamp),
        };
        assert_eq!(Claude.conversation_id(&target), None);
        std::fs::write(crate::backend::runner::session_file(&socket), "abc").unwrap();
        assert_eq!(Claude.conversation_id(&target).as_deref(), Some("abc"));
        let _ = std::fs::remove_dir_all(socket.parent().unwrap());
    }

    #[test]
    fn coordination_hooks_preserve_explicit_settings_and_skip_topology() {
        let dir = tempfile::tempdir().unwrap();
        let context = test_mcp_context(dir.path());
        let custom = "claude --settings '/tmp/my settings.json'";
        assert_eq!(with_coordination_hooks(custom, &context), custom);
        let hooked = with_coordination_hooks("claude", &context);
        for event in ["SessionStart", "UserPromptSubmit", "Stop"] {
            assert!(hooked.contains(event));
        }
        let mut topology = context;
        topology.topology = Some(TopologyMcpContext {
            team: "t".into(),
            agent: "a".into(),
            endpoint: "localhost:1".into(),
            token: "t".into(),
            effect_schemas: Default::default(),
            attempt: None,
            run: None,
        });
        assert_eq!(with_coordination_hooks(custom, &topology), custom);
        let task = with_coordination_hooks("claude", &topology);
        for event in ["SessionStart", "UserPromptSubmit"] {
            assert!(!task.contains(event), "{task}");
        }
        // What a topology agent gets instead ends its turn at an accepted
        // completion, and tells OMAR of one that ends without.
        assert!(task.contains(r#""Stop":[{"#), "{task}");
        assert!(task.contains(r#""crossSessionInbound":"accept""#), "{task}");
        assert!(task.contains(r#""PostToolUse":[{"#), "{task}");
        assert!(
            task.contains(r#""matcher":"mcp__omar__omar_complete""#),
            "{task}"
        );
        assert!(task.contains("claude-hook task-complete"), "{task}");
    }

    /// The events that tell the prompt watch a dialog waits on the user, or
    /// is over, run OMAR's hook to say only that: PostToolUse answers
    /// nothing, as the coordination state is no news after every tool.
    #[test]
    fn claude_tells_omar_of_its_dialogs_through_its_coordination_hook() {
        let dir = tempfile::tempdir().unwrap();
        let mut context = test_mcp_context(dir.path());
        assert!(!with_coordination_hooks("claude", &context).contains("PostToolBatch"));
        context.serve = Some(crate::manager::ServeMcpContext {
            endpoint: "localhost:1".into(),
            token: "t".into(),
            main: false,
        });
        let hooked = with_coordination_hooks("claude", &context);
        let words = shlex::split(&hooked).unwrap();
        let settings: serde_json::Value = serde_json::from_str(&words[2]).unwrap();
        assert_eq!(words[..2], ["claude", "--settings"]);
        let commands = |event: &str| -> Vec<String> {
            settings["hooks"][event]
                .as_array()
                .unwrap_or_else(|| panic!("no {event} hook: {settings}"))
                .iter()
                .flat_map(|group| group["hooks"].as_array().unwrap().clone())
                .map(|hook| hook["command"].as_str().unwrap().to_owned())
                .collect()
        };
        for event in [
            "Notification",
            "PreToolUse",
            "PostToolUse",
            "PostToolUseFailure",
            "SubagentStop",
            "SessionEnd",
        ] {
            let signal = &commands(event)[0];
            assert!(signal.contains(" agent-hook --context-file "), "{signal}");
            assert!(signal.ends_with(" --prompt-only"), "{signal}");
        }
        // No matcher: it must see every tool, and every notification type.
        assert!(settings["hooks"]["PreToolUse"][0].get("matcher").is_none());
        assert!(commands("PreToolUse")[1].contains("workflow-guard"));
        for event in ["SessionStart", "UserPromptSubmit", "Stop", "PostToolBatch"] {
            assert!(!commands(event)[0].contains("--prompt-only"));
        }
    }

    #[test]
    fn combined_claude_hook_settings_still_allow_peer_delivery() {
        for separator in [" ", "="] {
            let argv = format!(
                "claude --settings{separator}{} --append-system-prompt instructions",
                serde_json::json!({
                    "hooks":{"Stop":[{"hooks":[{"type":"command","command":"omar agent-hook --context-file /tmp/a b.json"}]}]},
                    "crossSessionInbound":"accept"
                })
            );
            assert!(argv_settings_accept(&argv));
        }
        assert!(!argv_settings_accept("claude --settings {}"));
        assert!(!argv_settings_accept(
            "claude --settings {\"crossSessionInbound\":\"hold\"}"
        ));
    }

    #[test]
    fn a_peer_message_is_two_json_frames_and_never_touches_the_composer() {
        let frames = claude_peer_frames("deadbeef", "standup in 5 minutes");
        let mut lines = frames.lines();

        let auth: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(auth["type"], "auth");
        assert_eq!(auth["token"], "deadbeef");

        let message: serde_json::Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(message["type"], "user");
        assert_eq!(message["message"]["role"], "user");
        assert_eq!(message["message"]["content"], "standup in 5 minutes");
        // Queued behind a running turn rather than preempting it.
        assert_eq!(message["priority"], "next");

        assert!(lines.next().is_none());
        assert!(frames.ends_with('\n'), "frames are newline-delimited");
    }

    #[test]
    fn delivery_writes_both_frames_to_the_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("peer.sock");
        let listener = UnixListener::bind(&socket).unwrap();

        let reader = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut received = String::new();
            let _ = stream.read_to_string(&mut received);
            received
        });

        Peer {
            socket: socket.clone(),
            token: "t0ken".to_string(),
        }
        .deliver("ship it")
        .expect("deliver over the peer socket");

        let received = reader.join().unwrap();
        assert_eq!(received, claude_peer_frames("t0ken", "ship it"));
    }

    #[test]
    fn a_session_whose_socket_is_gone_is_not_offered_as_a_channel() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("4242.json"),
            r#"{"pid":4242,"messagingSocketPath":"/tmp/does-not-exist-omar.sock"}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("4242.abc.key"), r#"{"peerToken":"unused"}"#).unwrap();

        assert_eq!(claude_peer(dir.path(), 4242), None);
    }

    /// Guards against the real registry drifting from the shape we parse.
    /// Skips when no Claude Code session is running, so CI stays green.
    #[test]
    fn a_live_claude_session_resolves_to_a_channel() {
        let Some(sessions) = claude_sessions_dir().filter(|dir| dir.is_dir()) else {
            eprintln!("Skipping test: no Claude Code sessions directory");
            return;
        };

        let live: Vec<u32> = std::fs::read_dir(&sessions)
            .into_iter()
            .flatten()
            .filter_map(|entry| entry.ok())
            .filter_map(|entry| {
                let name = entry.file_name().to_string_lossy().to_string();
                name.strip_suffix(".json")?.parse::<u32>().ok()
            })
            .filter(|pid| claude_peer(&sessions, *pid).is_some())
            .collect();

        if live.is_empty() {
            eprintln!("Skipping test: no running Claude Code session to resolve");
            return;
        }

        for pid in live {
            // A session can exit between listing and reading it; that is the
            // registry behaving correctly, not a parse failure.
            let Some(Peer { socket, token }) = claude_peer(&sessions, pid) else {
                continue;
            };
            assert!(!token.is_empty(), "peer token for {pid} must be non-empty");
            assert!(
                socket.to_string_lossy().ends_with(".sock"),
                "peer socket path looks wrong: {}",
                socket.display()
            );
        }
    }

    #[test]
    fn a_launch_line_that_accepts_peer_messages_is_read_back_off_the_process() {
        // Stand-ins for a claude process: what matters is the argv, and a
        // shell's arguments are read the way claude's are. `; :` keeps sh
        // from exec'ing sleep in its place, which would replace the argv.
        let mut accepting = Command::new("sh")
            .args([
                "-c",
                "sleep 30; :",
                "sh",
                "--settings",
                CLAUDE_INBOUND_ACCEPT,
            ])
            .spawn()
            .unwrap();
        let mut holding = Command::new("sh")
            .args(["-c", "sleep 30; :", "sh", "--dangerously-skip-permissions"])
            .spawn()
            .unwrap();
        // spawn returns once exec swaps the child's memory, which can be
        // before the kernel records its new argv; /proc then reads it empty.
        for pid in [accepting.id(), holding.id()] {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while process_argv(pid).is_none_or(|argv| argv.is_empty())
                && std::time::Instant::now() < deadline
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }

        assert!(launched_to_accept(accepting.id()));
        assert!(!launched_to_accept(holding.id()));

        let _ = accepting.kill();
        let _ = holding.kill();
        let _ = accepting.wait();
        let _ = holding.wait();
    }

    #[test]
    fn an_operator_who_accepts_peer_messages_in_their_settings_is_believed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(&path, r#"{"theme":"dark","crossSessionInbound":"accept"}"#).unwrap();
        assert!(settings_accept(&path));
        std::fs::write(&path, r#"{"crossSessionInbound":"hold"}"#).unwrap();
        assert!(!settings_accept(&path));
        assert!(!settings_accept(&dir.path().join("missing.json")));
    }

    #[test]
    fn a_registry_entry_and_its_key_resolve_to_a_channel() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("live.sock");
        let _listener = UnixListener::bind(&socket).unwrap();

        std::fs::write(
            dir.path().join("77.json"),
            serde_json::json!({ "pid": 77, "messagingSocketPath": socket }).to_string(),
        )
        .unwrap();
        std::fs::write(
            dir.path().join("77.9f3.key"),
            r#"{"peerToken":"s3cret","procStart":"now"}"#,
        )
        .unwrap();

        assert_eq!(
            claude_peer(dir.path(), 77),
            Some(Peer {
                socket,
                token: "s3cret".to_string()
            })
        );
    }
}
