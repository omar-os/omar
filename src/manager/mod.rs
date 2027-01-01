//! Manager agent — prompt embedding, command building, and orchestration

use anyhow::{Context, Result};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
#[cfg(test)]
use std::thread;
#[cfg(test)]
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::ea::{self, EaId};
use crate::memory;
use crate::tmux::TmuxClient;

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct McpLaunchContext {
    pub omar_dir: PathBuf,
    pub ea_id: EaId,
    pub session_prefix: String,
    pub default_command: String,
    pub default_workdir: String,
    pub health_idle_warning: i64,
    #[serde(default)]
    pub agent_name: Option<String>,
    #[serde(default)]
    pub tmux_server: Option<String>,
    #[serde(default)]
    pub topology: Option<TopologyMcpContext>,
    #[serde(default)]
    pub serve: Option<ServeMcpContext>,
}

impl McpLaunchContext {
    /// Whether this is a Mission Control chat's assistant.
    pub(crate) fn is_assistant(&self) -> bool {
        self.serve.is_some() && self.agent_name.is_none() && self.topology.is_none()
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TopologyMcpContext {
    pub team: String,
    pub agent: String,
    pub endpoint: String,
    pub token: String,
    /// Generation hints for this agent's ports. Older context files stay generic;
    /// these schemas never grant permission to write an invocation's effects.
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub effect_schemas: std::collections::BTreeMap<String, serde_json::Value>,
    /// Set for a worker of an agent with a `per` lifetime, which exists for
    /// one window. Its calls carry the attempt, so a worker from an earlier
    /// attempt cannot answer for a later one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<TopologyAttempt>,
    /// The `omar serve` run the agent works for, so its usage is the run's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run: Option<String>,
}

/// One `per`-lifetime worker: the attempt OMAR started it for, and the
/// native conversation it was told to open, which no earlier worker used.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct TopologyAttempt {
    pub id: String,
    /// What the worker's calls carry, and the only thing that tells them from
    /// an earlier attempt's. Unlike `id`, which `attempts.jsonl` records, it
    /// is written only to the attempt's own files, removed when it stops.
    pub key: String,
    pub native_session: String,
}

/// Lets the OMAR agent talk back to whoever is driving `omar serve` — replies and
/// proposed programs. Present only when serve launched the manager session.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct ServeMcpContext {
    pub endpoint: String,
    pub token: String,
    /// Launched for the main chat: lists the tools that read other chats and
    /// start new ones. The server checks the token's chat as well.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub main: bool,
}

#[derive(Debug, Clone)]
pub struct ManagerRuntimeOptions {
    pub default_workdir: String,
    pub health_idle_warning: i64,
    /// Set by `omar serve` so the OMAR agent can reply and propose designs.
    pub serve: Option<ServeMcpContext>,
}

// Embed prompt files at compile time so they work regardless of CWD.
pub(crate) const PROMPT_EA: &str = include_str!("../../prompts/executive-assistant.md");
const PROMPT_AGENT: &str = include_str!("../../prompts/agent.md");

// Backend-native wake/reminder tools bypass OMAR's durable, OMAR-agent-scoped scheduler.
// Deny these names where a backend exposes per-session tool controls.
// (Names are a superset across backends; unrecognized names are no-ops.)
pub(crate) const BACKEND_NATIVE_WAKE_TOOLS: &[&str] = &[
    "ScheduleWakeup",
    "TaskReminder",
    "task_reminder",
    "scheduled_tasks",
];

// Backend-native subagent/dispatcher tools overlap with OMAR's `spawn_agent`
// and would let the OMAR agent delegate work outside OMAR's bookkeeping (no tmux
// session, no project tracking, no dashboard visibility, no durable scheduler
// hooks). Deny them so all delegation flows through OMAR's MCP `spawn_agent`.
// (Names are a superset across backends; unrecognized names are no-ops.)
pub(crate) const BACKEND_NATIVE_AGENT_TOOLS: &[&str] = &[
    "Task", // Claude Code subagent dispatcher
    "task", // lowercase variant used by some opencode/codex builds
    "Agent",
    "agent",
    "subagent",
    "dispatch_agent",
    // Claude Code's messages between sessions, the operator's own included.
    "ListAgents",
    "SendMessage",
];

// Shows a review's findings in Claude Code's own app, which nobody has open
// here. Denied, they are written out where OMAR's agents answer.
pub(crate) const BACKEND_NATIVE_SCREEN_TOOLS: &[&str] = &["ReportFindings"];

/// Embedded prompt files, keyed by filename.
const EMBEDDED_PROMPTS: &[(&str, &str)] = &[
    ("executive-assistant.md", PROMPT_EA),
    ("agent.md", PROMPT_AGENT),
];

/// The helper a Claude Code Workflow script routes every `agent()` through. It
/// fills `{{OMAR_WORKFLOW_HELPER}}` in the OMAR agent prompt and is quoted by the
/// workflow guard when it denies a script.
pub(crate) const OMAR_WORKFLOW_HELPER: &str = "const omar = (name, prompt, {backend, model, ...opts} = {}) => agent(`omar: name=${name} backend=${backend ?? ''} model=${model ?? ''}\\n` + prompt, {...opts, agentType: 'omar', label: backend ? `${name} · ${backend}` : name})";

/// Return the `{omar_dir}/prompts/` directory, writing embedded prompts into it.
///
/// Prompts are shared templates containing `{{EA_ID}}` placeholders.
/// Substitution happens at spawn time in `build_ea_command` / `build_agent_command`.
pub fn prompts_dir(omar_dir: &Path) -> PathBuf {
    let dir = omar_dir.join("prompts");
    std::fs::create_dir_all(&dir).ok();

    for (name, content) in EMBEDDED_PROMPTS {
        let path = dir.join(name);
        // Always overwrite so prompts stay in sync with the binary
        std::fs::write(&path, content).ok();
    }

    dir
}

/// Escape a string for use in a sed replacement (with `|` as delimiter).
///
/// The sed expression is wrapped in single quotes in the generated shell command
/// (e.g. `sed 's|PAT|REPL|g' file`), so any single quote in the replacement
/// must be closed, escaped, and reopened: `'` → `'\''`.
fn sed_escape(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('|', "\\|")
        .replace('&', "\\&")
        .replace('\n', "\\n")
        .replace('\'', "'\\''")
}

pub(crate) fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// CSV of every backend-native tool name OMAR wants denied (wake, subagent
/// dispatchers, screen). Used by `--disallowedTools` style flags that take a flat list.
pub(crate) fn backend_native_disallowed_tools_csv() -> String {
    BACKEND_NATIVE_WAKE_TOOLS
        .iter()
        .chain(BACKEND_NATIVE_AGENT_TOOLS.iter())
        .chain(BACKEND_NATIVE_SCREEN_TOOLS.iter())
        .copied()
        .collect::<Vec<_>>()
        .join(",")
}

fn current_tmux_server() -> Option<String> {
    std::env::var("OMAR_TMUX_SERVER")
        .ok()
        .map(|server| server.trim().to_string())
        .filter(|server| !server.is_empty())
}

#[cfg(test)]
pub(crate) fn global_home_env_lock() -> std::sync::MutexGuard<'static, ()> {
    crate::test_env_lock()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ManagerEnsureResult {
    AlreadyRunning,
    Started,
    ReplacedBackend,
}

pub(crate) fn materialize_prompt_file(
    prompt_file: &Path,
    substitutions: &[(&str, &str)],
) -> PathBuf {
    if substitutions.is_empty() {
        return prompt_file.to_path_buf();
    }

    let mut content = std::fs::read_to_string(prompt_file).unwrap_or_default();
    for (pattern, replacement) in substitutions {
        content = content.replace(pattern, replacement);
    }

    let stem = prompt_file
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("prompt");
    let ext = prompt_file
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or("md");

    // Backend reads this later, so no self-deleting guard; 0600 in the private dir.
    let rendered = match crate::paths::private_temp_dir() {
        Ok(dir) => dir.join(format!("{}-{}.{}", stem, Uuid::new_v4(), ext)),
        Err(_) => return prompt_file.to_path_buf(),
    };

    match crate::paths::create_private_file(&rendered) {
        Ok(mut file) => {
            if file.write_all(content.as_bytes()).is_ok() {
                rendered
            } else {
                let _ = std::fs::remove_file(&rendered);
                prompt_file.to_path_buf()
            }
        }
        Err(_) => prompt_file.to_path_buf(),
    }
}

/// MCP state directory for a given OMAR agent. Stable per-OMAR-agent path — avoids leaking
/// files into world-readable `/tmp` and prevents unbounded growth from
/// per-spawn UUID filenames.
/// Path of the MCP context an OMAR agent's sidecar reads, for callers that need to
/// check what the launched agent actually received.
pub fn ea_mcp_context_path(omar_dir: &Path, ea_id: EaId) -> PathBuf {
    omar_dir
        .join("mcp")
        .join(format!("ea-{ea_id}"))
        .join("context.json")
}

pub(crate) fn mcp_ea_dir(context: &McpLaunchContext) -> Option<PathBuf> {
    let attempt = context
        .topology
        .as_ref()
        .and_then(|topology| topology.attempt.as_ref());
    let dir = match attempt {
        Some(attempt) => attempt_mcp_dir(&context.omar_dir, context.ea_id, &attempt.id),
        None => context
            .omar_dir
            .join("mcp")
            .join(format!("ea-{}", context.ea_id)),
    };
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// Where a `per`-lifetime attempt's launch writes its context and
/// configs: its own, so a process left from an earlier attempt that rereads
/// its paths finds nothing of a later one's. Removed once the attempt stops.
pub(crate) fn attempt_mcp_dir(omar_dir: &Path, ea_id: EaId, attempt: &str) -> PathBuf {
    omar_dir
        .join("mcp")
        .join(format!("ea-{ea_id}"))
        .join(format!("attempt-{attempt}"))
}

/// Atomically write `bytes` to `path` with mode 0600 on Unix.
///
/// Caller-readable only, because these files embed workdirs and the omar
/// binary path which leak detail about the user's environment to other
/// accounts on shared hosts. These paths are shared by every worker under an
/// OMAR agent, so publishing through a temp file avoids launch-time MCP readers seeing
/// a truncated JSON file during rapid multi-agent spawns.
pub(crate) fn write_private_file(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if std::fs::read(path).is_ok_and(|current| current == bytes) {
        return Ok(());
    }

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let tmp = parent.join(format!(".{}.{}.tmp", file_name, Uuid::new_v4()));

    #[cfg(unix)]
    {
        use std::fs::OpenOptions;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }

    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err);
    }

    Ok(())
}

pub(crate) fn scope_agent_command(command: &str, ea_id: EaId, agent: &str, root: &Path) -> String {
    let context = root
        .join("mcp")
        .join(format!("ea-{ea_id}"))
        .join(actor_file(Some(agent), "context"));
    format!(
        "export OMAR_EA_ID={ea_id} OMAR_AGENT_NAME={} OMAR_MCP_CONTEXT_FILE={}; {command}",
        shell_single_quote(agent),
        shell_single_quote(&context.display().to_string())
    )
}

pub(crate) fn actor_file(actor: Option<&str>, stem: &str) -> String {
    match actor {
        None | Some("ea") => format!("{stem}.json"),
        Some(actor) => {
            let encoded: String = actor
                .as_bytes()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            format!("{stem}-agent-{encoded}.json")
        }
    }
}

pub(crate) fn materialize_shared_mcp_context_file(context: &McpLaunchContext) -> Option<PathBuf> {
    // User-global backend configs must not overwrite the OMAR agent's private context.
    // Each launched pane supplies its own full context through the environment.
    // Nor carry a topology agent's: every MCP server reading this file would
    // act as whichever agent, or attempt, launched last.
    let mut shared = context.clone();
    shared.agent_name = None;
    shared.serve = None;
    shared.topology = None;
    let path = mcp_ea_dir(context)?.join("context-shared.json");
    write_private_file(&path, &serde_json::to_vec(&shared).ok()?).ok()?;
    Some(path)
}

pub(crate) fn materialize_mcp_context_file(context: &McpLaunchContext) -> Option<PathBuf> {
    let dir = mcp_ea_dir(context)?;
    let path = match &context.topology {
        Some(topology) => dir.join(format!(
            "context-topology-{}-{}.json",
            topology.team, topology.agent
        )),
        None => dir.join(actor_file(context.agent_name.as_deref(), "context")),
    };
    let json = serde_json::to_vec(context).ok()?;
    write_private_file(&path, &json).ok()?;
    Some(path)
}

/// Strip a trailing " (deleted)" marker from an executable path.
///
/// On Linux, when a running binary's file is replaced or unlinked (e.g. a
/// rebuild/reinstall while omar keeps running), `/proc/self/exe` — and thus
/// `std::env::current_exe()` — resolves to the original path with a literal
/// " (deleted)" suffix appended. Only a trailing marker is removed; the same
/// substring elsewhere in the path is preserved.
fn strip_deleted_suffix(path: &Path) -> PathBuf {
    const MARKER: &str = " (deleted)";
    match path.to_str() {
        Some(s) => match s.strip_suffix(MARKER) {
            Some(stripped) => PathBuf::from(stripped),
            None => path.to_path_buf(),
        },
        None => path.to_path_buf(),
    }
}

/// Resolve the path to the running omar binary for use as a backend MCP server
/// command.
///
/// Uses `std::env::current_exe()`, but guards against the Linux "(deleted)"
/// case: if the binary was replaced after the process started, the raw path is
/// not runnable. We strip the marker and, if the result no longer exists on
/// disk, fall back to locating the same binary name on `PATH`. Writing an
/// unrunnable path into a backend MCP config makes the OMAR server silently
/// fail to launch, so every backend config builder must go through here.
pub(crate) fn omar_server_exe() -> Option<PathBuf> {
    let raw = std::env::current_exe().ok()?;
    let cleaned = strip_deleted_suffix(&raw);
    if cleaned.exists() {
        return Some(cleaned);
    }
    // The current binary was replaced/unlinked; find it again on PATH.
    let file_name = cleaned.file_name()?;
    let paths = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&paths) {
        let candidate = dir.join(file_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    // Last resort: return the cleaned path even if we could not confirm it.
    Some(cleaned)
}

/// Socket paths must stay short even when the project/state path is deeply nested.
pub(crate) fn short_protocol_dir() -> std::io::Result<PathBuf> {
    use std::os::unix::fs::DirBuilderExt;
    let path = PathBuf::from("/tmp").join(format!("omar-protocol-{}", Uuid::new_v4().simple()));
    std::fs::DirBuilder::new().mode(0o700).create(&path)?;
    Ok(path)
}

/// The inbox every launch of an OMAR agent's assistant shares.
pub(crate) fn assistant_inbox(omar_dir: &Path, ea_id: EaId) -> PathBuf {
    omar_dir
        .join("mcp")
        .join(format!("ea-{ea_id}"))
        .join("assistant.inbox.json")
}

pub(crate) fn managed_agent_command(
    backend: &str,
    command: &str,
    prompt: &Path,
    context: &McpLaunchContext,
    initial_session: Option<String>,
) -> Result<String> {
    let exe = omar_server_exe().context("OMAR executable is unavailable")?;
    let context_file =
        materialize_mcp_context_file(context).context("cannot write agent context")?;
    let directory = short_protocol_dir()?;
    let socket = directory.join("agent.sock");
    let config = crate::backend::runner::Config {
        backend: backend.into(),
        command: command.into(),
        context_file,
        prompt_file: prompt.to_path_buf(),
        socket: socket.clone(),
        initial_session: initial_session
            .or_else(|| crate::backend::saved_conversation(context, backend)),
        events: None,
        inbox: context
            .is_assistant()
            .then(|| assistant_inbox(&context.omar_dir, context.ea_id)),
    };
    let config_path = mcp_ea_dir(context)
        .context("missing OMAR agent context directory")?
        .join(format!("protocol-{}.json", Uuid::new_v4().simple()));
    write_private_file(&config_path, &serde_json::to_vec(&config)?)?;
    Ok(format!(
        "export OMAR_AGENT_SOCKET={}; {} backend-runner --backend {} --config-file {}",
        shell_single_quote(&socket.display().to_string()),
        shell_single_quote(&exe.display().to_string()),
        backend,
        shell_single_quote(&config_path.display().to_string())
    ))
}

/// A worker's launch line: scoped MCP, coordination instructions, and the
/// prompt, each the way its backend takes them. The backend decides; this
/// only assembles what every backend is given.
pub fn build_agent_command(
    base_command: &str,
    prompt_file: &Path,
    substitutions: &[(&str, &str)],
    mcp_context: &McpLaunchContext,
) -> String {
    let _ = materialize_mcp_context_file(mcp_context);
    let backend = crate::backend::detect(base_command);
    let base_command = match backend {
        Some(backend) => backend.normalize_command(base_command),
        None => base_command.to_string(),
    };
    let path_str = prompt_file.display().to_string();
    let prompt_path = shell_single_quote(&path_str);
    let shell_expr = if substitutions.is_empty() {
        format!("$(cat {})", prompt_path)
    } else {
        let sed_script: String = substitutions
            .iter()
            .map(|(pat, repl)| format!("s|{}|{}|g", pat, sed_escape(repl)))
            .collect::<Vec<_>>()
            .join("; ");
        format!("$(sed '{}' {})", sed_script, prompt_path)
    };
    match backend {
        Some(backend) => backend.launch_command(&crate::backend::Launch {
            base_command: &base_command,
            prompt_file,
            substitutions,
            shell_expr: &shell_expr,
            context: mcp_context,
        }),
        None => base_command,
    }
}

/// Build the manager (OMAR agent) command with memory + notes baked in, and return
/// the CLI command together with an optional cwd override the caller must
/// honor when launching the tmux session.
///
/// Manager prompts can be huge (template + memory + notes). On Linux any
/// single argv element above ~128 KB (`MAX_ARG_STRLEN`) makes `execve`
/// return `E2BIG` (`Argument list too long`), which manifests as a tmux
/// session dying inside `omar manager start` with an opaque "can't find
/// session" error. Two complementary defenses:
///
/// 1. **claude** uses the native `--append-system-prompt-file <path>` flag, so
///    the prompt never touches argv at all and is unbounded.
/// 2. **codex / agy / opencode** keep the legacy inline shell-expansion
///    path because their auto-loaded prompt/config files are anchored at the
///    agent's *working root*, not at the process cwd. Setting cwd = a per-OMAR-agent
///    workspace dir would either silently load the wrong project context (the
///    one at the user's working root) or force the manager to operate in a dir
///    that isn't the user's project. A bounded truncation cap in `memory.rs`
///    (see `truncate_for_prompt`) keeps the inlined prompt comfortably
///    under `MAX_ARG_STRLEN`.
///
/// Cursor was already file-based via `materialize_prompt_file` and is
/// unaffected. Unknown backends fall through to the inline path so the
/// manager still launches in a degraded but visible state.
///
/// The `Option<PathBuf>` in the return type is reserved for future
/// backends that gain a real workspace mode; currently only claude could
/// in principle benefit, and it doesn't need a cwd override either.
pub fn build_ea_command(
    base_command: &str,
    ea_id: EaId,
    ea_name: &str,
    omar_dir: &Path,
    mcp_context: &McpLaunchContext,
) -> (String, Option<PathBuf>) {
    let _ = materialize_mcp_context_file(mcp_context);
    let prompt_file = prompts_dir(omar_dir).join("executive-assistant.md");
    let state_dir = ea::ea_state_dir(ea_id, omar_dir);
    let mem = memory::load_memory_from(&state_dir);

    let notes = memory::load_manager_notes(omar_dir, ea_id);
    let prompt_content = std::fs::read_to_string(&prompt_file).unwrap_or_default();

    // Write combined prompt (template + memory) to OMAR-agent-scoped directory
    let combined_path = state_dir.join("ea_prompt_combined.md");
    std::fs::create_dir_all(&state_dir).ok();

    let mut combined = match (mem.is_empty(), notes.is_empty()) {
        (true, true) => prompt_content,
        (false, true) => format!(
            "{}\n\n---\n\n## Current OMAR State (from previous session)\n\n{}",
            prompt_content, mem
        ),
        (true, false) => format!(
            "{}\n\n---\n\n## Manager Notes (from previous session)\n\n{}",
            prompt_content, notes
        ),
        (false, false) => format!(
            "{}\n\n---\n\n## Current OMAR State (from previous session)\n\n{}\n\n## Manager Notes (from previous session)\n\n{}",
            prompt_content, mem, notes
        ),
    };
    if mcp_context.topology.is_none() && mcp_context.agent_name.as_deref().is_none_or(|a| a == "ea")
    {
        combined.push_str(&crate::knowledge::startup_context(omar_dir, ea_id));
    }
    // For claude (file flag) we resolve `{{EA_ID}}` / `{{EA_NAME}}` on
    // disk. The other backends still go through `build_agent_command`,
    // which pipes the file through sed at launch time, so we leave the
    // placeholders intact for them and write a separate, pre-resolved
    // file for claude.
    std::fs::write(&combined_path, &combined).ok();
    let resolved = combined
        .replace("{{EA_ID}}", &ea_id.to_string())
        .replace("{{EA_NAME}}", ea_name)
        .replace("{{OMAR_WORKFLOW_HELPER}}", OMAR_WORKFLOW_HELPER);
    let backend = crate::backend::detect(base_command);
    let normalized = match backend {
        Some(backend) => backend.normalize_command(base_command),
        None => base_command.to_string(),
    };
    if let Some(cmd) = backend.and_then(|backend| {
        backend.ea_launch_command(&normalized, &combined_path, &resolved, mcp_context)
    }) {
        return (cmd, None);
    }
    // Inline path for codex/agy/opencode/cursor/unknown. The truncation cap
    // in memory.rs keeps the rendered prompt under `MAX_ARG_STRLEN` even
    // when notes/memory grow large.
    let cmd = build_agent_command(
        base_command,
        &combined_path,
        &[
            ("{{EA_ID}}", &ea_id.to_string()),
            ("{{EA_NAME}}", ea_name),
            ("{{OMAR_WORKFLOW_HELPER}}", OMAR_WORKFLOW_HELPER),
        ],
        mcp_context,
    );
    (cmd, None)
}

/// Ensure the manager agent session for a specific OMAR agent exists, without
/// attaching to it. If the existing manager is live but running a different
/// known backend than requested, replace only that manager session.
pub fn ensure_manager_session(
    client: &TmuxClient,
    command: &str,
    ea_id: EaId,
    ea_name: &str,
    omar_dir: &Path,
    base_prefix: &str,
    options: &ManagerRuntimeOptions,
) -> Result<(String, ManagerEnsureResult)> {
    let session = ea::ea_manager_session(ea_id, base_prefix);
    let mut result = ManagerEnsureResult::Started;

    if client.has_session(&session)? {
        if client.session_has_live_pane(&session)? {
            let requested_backend = crate::backend::command_name(command);
            let existing_backend = client.session_backend(&session).or_else(|| {
                client
                    .get_pane_command(&session)
                    .ok()
                    .and_then(|command| crate::backend::command_name(&command).map(str::to_owned))
                    .or_else(|| {
                        client
                            .get_pane_process_command(&session)
                            .ok()
                            .and_then(|command| {
                                crate::backend::command_name(&command).map(str::to_owned)
                            })
                    })
            });

            if requested_backend.is_some()
                && existing_backend.is_some()
                && requested_backend != existing_backend.as_deref()
            {
                client.kill_session(&session)?;
                result = ManagerEnsureResult::ReplacedBackend;
            } else {
                return Ok((session, ManagerEnsureResult::AlreadyRunning));
            }
        } else {
            client.kill_session(&session)?;
        }
    }

    // Build command with OMAR agent system prompt + memory baked in. For backends
    // whose prompt is now loaded from a workspace file (codex/agy/opencode)
    // the build also returns the cwd that backend must be launched in for
    // auto-discovery to work.
    let (cmd, workspace_cwd) = build_ea_command(
        command,
        ea_id,
        ea_name,
        omar_dir,
        &McpLaunchContext {
            omar_dir: omar_dir.to_path_buf(),
            ea_id,
            session_prefix: base_prefix.to_string(),
            default_command: command.to_string(),
            default_workdir: options.default_workdir.clone(),
            health_idle_warning: options.health_idle_warning,
            agent_name: None,
            tmux_server: current_tmux_server(),
            topology: None,
            serve: options.serve.clone(),
        },
    );

    // Create manager session — system prompt set at process start
    println!("Starting manager agent (OMAR agent {})...", ea_id);
    let cwd = match workspace_cwd {
        Some(p) => p.to_string_lossy().into_owned(),
        None => std::env::current_dir()?.to_string_lossy().into_owned(),
    };
    client.launch_session(
        &session,
        &scope_agent_command(&cmd, ea_id, "ea", omar_dir),
        Some(&cwd),
        crate::backend::command_name(command),
    )?;

    // No wait for the backend here: delivery waits until it is ready
    // (`deliver_prompt`: startup gates, then its channel, with a timeout);
    // `omar up` and `ea start` wait in `wait_backend_ready`. Both report a
    // backend that exited, with what it printed.
    Ok((session, result))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn sibling_contexts_and_global_backend_config_cannot_overwrite_ea_identity() {
        let dir = tempfile::tempdir().unwrap();
        let mut ea = test_mcp_context(dir.path());
        ea.serve = Some(ServeMcpContext {
            endpoint: "127.0.0.1:1".into(),
            token: "test".into(),
            main: false,
        });
        let ea_path = materialize_mcp_context_file(&ea).unwrap();
        let mut a = ea.clone();
        a.agent_name = Some("worker/a".into());
        a.serve = None;
        let mut b = a.clone();
        b.agent_name = Some("worker-b".into());
        let a_path = materialize_mcp_context_file(&a).unwrap();
        let b_path = materialize_mcp_context_file(&b).unwrap();
        let shared_path = materialize_shared_mcp_context_file(&a).unwrap();
        assert_ne!(a_path, b_path);
        assert_ne!(ea_path, shared_path);
        assert_eq!(
            a_path.parent(),
            ea_path.parent(),
            "actor names cannot escape their directory"
        );
        let read =
            |p| serde_json::from_slice::<McpLaunchContext>(&std::fs::read(p).unwrap()).unwrap();
        assert!(read(ea_path).serve.is_some());
        assert_eq!(read(a_path).agent_name.as_deref(), Some("worker/a"));
        assert_eq!(read(b_path).agent_name.as_deref(), Some("worker-b"));
        assert!(read(shared_path).serve.is_none());
        // A topology agent's identity, and its attempt's, stay in its own file.
        let mut scoped = a.clone();
        scoped.topology = Some(TopologyMcpContext {
            run: None,
            team: "Scoped".into(),
            agent: "t.coder".into(),
            endpoint: "localhost:1".into(),
            token: "t".into(),
            effect_schemas: Default::default(),
            attempt: Some(TopologyAttempt {
                id: "attempt".into(),
                key: "key".into(),
                native_session: "unused".into(),
            }),
        });
        let shared_path = materialize_shared_mcp_context_file(&scoped).unwrap();
        assert!(read(shared_path).topology.is_none());
        let scoped_path = materialize_mcp_context_file(&scoped).unwrap();
        assert_eq!(read(scoped_path).topology.unwrap().agent, "t.coder");
    }

    // Exercise the real manager lifecycle: worktree/backend launchers can keep
    // a shell visible for the whole session, so process sniffing cannot decide
    // whether to reuse or replace it.
    fn check_stamped_pi_manager(shell: &str, replace: bool) {
        use std::os::unix::fs::PermissionsExt;

        if !crate::tmux::tmux_command()
            .arg("-V")
            .output()
            .is_ok_and(|output| output.status.success())
        {
            eprintln!("Skipping test: tmux not available");
            return;
        }
        // Other tests point OMAR_TMUX_SERVER at their own servers while they
        // hold this lock; without it this test's tmux calls, teardown
        // included, can land on theirs. Declared first, so it drops last.
        let _env = crate::test_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let prefix = format!("omar-test-pi-switch-{}-", Uuid::new_v4());
        let session = ea::ea_manager_session(0, &prefix);
        let sibling = ea::ea_manager_session(1, &prefix);
        let client = TmuxClient::new(&prefix);
        struct Sessions(Vec<String>);
        impl Drop for Sessions {
            fn drop(&mut self) {
                for session in &self.0 {
                    let _ = TmuxClient::new("").kill_session(session);
                }
            }
        }
        let _sessions = Sessions(vec![session.clone(), sibling.clone()]);
        client
            .new_session_with_backend(
                &session,
                &format!(
                    "exec {shell} -c 'printf WRAPPER_READY; while IFS= read -r line; do :; done'"
                ),
                Some(dir.path().to_str().unwrap()),
                Some("pi"),
            )
            .unwrap();
        client.new_session(&sibling, "exec cat", None).unwrap();
        // Wait for the wrapper to start, then prove neither legacy lookup can
        // identify Pi; the persisted OMAR_BACKEND must be authoritative.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if client
                .capture_pane(&session, 100)
                .unwrap()
                .contains("WRAPPER_READY")
            {
                break;
            }
            assert!(Instant::now() < deadline, "wrapper did not start");
            thread::sleep(Duration::from_millis(20));
        }
        assert!(matches!(
            client.get_pane_command(&session).unwrap().as_str(),
            "bash" | "sh"
        ));
        assert_eq!(
            crate::backend::command_name(&client.get_pane_process_command(&session).unwrap()),
            None
        );
        assert_eq!(client.session_backend(&session).as_deref(), Some("pi"));
        let pane_id = || {
            let output = crate::tmux::tmux_command()
                .args(["display-message", "-p", "-t", &session, "#{pane_id}"])
                .output()
                .unwrap();
            assert!(output.status.success());
            String::from_utf8(output.stdout).unwrap()
        };
        let original_pane = pane_id();
        // A harmless executable with a recognized backend basename receives
        // the normal generated launch flags without needing any real backend.
        let executable = dir.path().join(if replace { "claude" } else { "pi" });
        std::fs::write(&executable, "#!/bin/sh\nexec cat\n").unwrap();
        std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (actual_session, result) = ensure_manager_session(
            &client,
            &shell_single_quote(executable.to_str().unwrap()),
            0,
            "test",
            dir.path(),
            &prefix,
            &ManagerRuntimeOptions {
                default_workdir: dir.path().display().to_string(),
                health_idle_warning: 15,
                serve: None,
            },
        )
        .unwrap();
        assert_eq!(actual_session, session);
        assert!(client.session_has_live_pane(&session).unwrap());
        assert!(client.session_has_live_pane(&sibling).unwrap());
        if replace {
            assert_eq!(result, ManagerEnsureResult::ReplacedBackend);
            assert_ne!(pane_id(), original_pane);
            assert_eq!(client.session_backend(&session).as_deref(), Some("claude"));
        } else {
            assert_eq!(result, ManagerEnsureResult::AlreadyRunning);
            assert_eq!(pane_id(), original_pane);
            assert_eq!(client.session_backend(&session).as_deref(), Some("pi"));
        }
    }

    #[test]
    fn ensure_manager_replaces_stamped_pi_shell_wrappers() {
        // The terminal-UI fallback's launch.
        let _tui = crate::backend::TuiForTest::new();
        for shell in ["bash", "sh"] {
            check_stamped_pi_manager(shell, true);
        }
    }

    #[test]
    fn ensure_manager_reuses_stamped_pi_shell_wrappers() {
        for shell in ["bash", "sh"] {
            check_stamped_pi_manager(shell, false);
        }
    }

    #[test]
    fn strip_deleted_suffix_removes_trailing_marker() {
        // The Linux "(deleted)" marker on a replaced binary is stripped.
        assert_eq!(
            strip_deleted_suffix(Path::new("/home/u/.cargo/bin/omar (deleted)")),
            PathBuf::from("/home/u/.cargo/bin/omar")
        );
        // A clean path is returned unchanged.
        assert_eq!(
            strip_deleted_suffix(Path::new("/home/u/.cargo/bin/omar")),
            PathBuf::from("/home/u/.cargo/bin/omar")
        );
        // The marker is only stripped when it is a true suffix, not when the
        // same substring appears earlier in the path.
        assert_eq!(
            strip_deleted_suffix(Path::new("/home/u/omar (deleted)/bin/omar")),
            PathBuf::from("/home/u/omar (deleted)/bin/omar")
        );
    }

    #[test]
    fn omar_server_exe_returns_existing_binary() {
        // The running test binary exists, so resolution returns a real path
        // (never one carrying the "(deleted)" marker).
        let exe = omar_server_exe().expect("current exe should resolve");
        assert!(exe.exists(), "resolved exe should exist on disk: {exe:?}");
        assert!(
            !exe.to_string_lossy().ends_with(" (deleted)"),
            "resolved exe must not retain the (deleted) marker: {exe:?}"
        );
    }

    /// A minimal MCP context scoped to a caller-supplied temp dir. Tests that
    /// exercise only command-string shape (no filesystem assertions) can pass
    /// any path — the per-backend materializers return `None` silently on IO
    /// failure, which is part of what we're asserting on. Tests that also
    /// need the context files on disk must use a real `tempfile::tempdir()`.
    #[test]
    fn serve_context_survives_the_context_file_round_trip() {
        // The OMAR agent's MCP sidecar is a separate process that reads this file back,
        // so the serve endpoint and token have to serialise or the operator
        // tools silently never work.
        let omar_dir =
            std::env::temp_dir().join(format!("omar-serve-ctx-{}", uuid::Uuid::new_v4()));
        let context = McpLaunchContext {
            serve: Some(ServeMcpContext {
                endpoint: "127.0.0.1:7340".to_string(),
                token: "secret-token".to_string(),
                main: false,
            }),
            ..test_mcp_context(&omar_dir)
        };
        let encoded = serde_json::to_string(&context).expect("context serialises");
        let decoded: McpLaunchContext =
            serde_json::from_str(&encoded).expect("context deserialises");
        let serve = decoded.serve.expect("serve context survives");
        assert_eq!(serve.endpoint, "127.0.0.1:7340");
        assert_eq!(serve.token, "secret-token");

        // Contexts written before this field existed still load.
        let legacy = serde_json::to_value(&context)
            .map(|mut value| {
                value.as_object_mut().unwrap().remove("serve");
                value
            })
            .expect("legacy context");
        let decoded: McpLaunchContext =
            serde_json::from_value(legacy).expect("legacy context deserialises");
        assert!(decoded.serve.is_none());
    }

    pub(crate) fn test_mcp_context(omar_dir: &Path) -> McpLaunchContext {
        McpLaunchContext {
            omar_dir: omar_dir.to_path_buf(),
            ea_id: 0,
            session_prefix: "omar-agent-".to_string(),
            default_command: "claude".to_string(),
            default_workdir: ".".to_string(),
            health_idle_warning: 15,
            agent_name: None,
            tmux_server: None,
            topology: None,
            serve: None,
        }
    }

    pub(crate) struct EnvVarGuard {
        key: &'static str,
        previous: Option<std::ffi::OsString>,
    }

    impl EnvVarGuard {
        pub(crate) fn set(key: &'static str, value: &Path) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            match self.previous.as_ref() {
                Some(value) => std::env::set_var(self.key, value),
                None => std::env::remove_var(self.key),
            }
        }
    }

    /// The OMAR agent is told where the language reference is, and it is there.
    ///
    /// The prompt teaches a summary of the language and points past it at
    /// `lang/spec.md` on GitHub, because the summary does not cover the whole
    /// language and a proposal that misses is a compile error the operator
    /// waits through. Moving or renaming the spec would leave the OMAR agent fetching
    /// a 404 -- silently, since nothing else in the tree reads this URL.
    #[test]
    fn the_ea_is_pointed_at_a_language_spec_that_is_there() {
        const RAW: &str = "https://raw.githubusercontent.com/omar-os/omar/main/";
        let url = PROMPT_EA
            .split_whitespace()
            .find(|word| word.starts_with(RAW))
            .expect("the OMAR agent prompt names the language spec");
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join(url.trim_start_matches(RAW));
        assert!(
            path.exists(),
            "the OMAR agent prompt points at {url}, which is not {}",
            path.display()
        );
    }

    /// Older notes, memory files, tool names and env vars still say EA, so
    /// the prompt must tell the OMAR agent that EA was its former name.
    #[test]
    fn the_omar_agent_prompt_names_its_former_name() {
        let first = PROMPT_EA.lines().next().unwrap();
        assert!(first.starts_with("You are the OMAR agent"), "{first}");
        assert!(PROMPT_EA.contains("formerly called the Executive Assistant (EA)"));
    }

    #[test]
    fn embedded_prompts_delegate_lifecycle_to_runtime() {
        for prompt in [PROMPT_EA, PROMPT_AGENT] {
            assert!(prompt.contains("Do not create polling timers for child management"));
            assert!(prompt.contains("acknowledge_task"));
            assert!(prompt.contains("coordination_state"));
            assert!(prompt.contains("Do not substitute backend-native schedulers"));
        }
    }

    #[test]
    fn test_build_agent_command_claude() {
        // The terminal-UI fallback's launch.
        let _tui = crate::backend::TuiForTest::new();
        let dir = tempfile::tempdir().unwrap();
        let cmd = build_agent_command(
            "claude --some-flag",
            Path::new("/tmp/prompts/ea.md"),
            &[],
            &test_mcp_context(dir.path()),
        );
        assert!(
            cmd.starts_with("claude --some-flag ")
                && cmd.contains("--append-system-prompt \"$(cat '/tmp/prompts/ea.md')\""),
            "unexpected claude command: {cmd}"
        );
        assert!(cmd.contains("--mcp-config"));
        assert!(cmd.contains("--disallowedTools"));
        // Wake-tool denylist (overlap with schedule_omar_event).
        assert!(cmd.contains("ScheduleWakeup"));
        assert!(cmd.contains("scheduled_tasks"));
        // Subagent-dispatcher denylist (overlap with spawn_agent). The Claude
        // Code built-in `Task` tool is the canonical example.
        assert!(
            cmd.contains(",Task,") || cmd.contains("Task,task,"),
            "claude --disallowedTools must include the built-in Task tool: {cmd}"
        );
        assert!(cmd.contains("dispatch_agent"));
    }

    /// A tempdir short enough that a codex home under it can still bind a
    /// Unix socket. The default one lives under a long `/var/folders/...`
    /// path on macOS, which is over the `sun_path` limit before codex has
    /// added a single character of its own.
    pub(crate) fn short_tempdir() -> tempfile::TempDir {
        tempfile::Builder::new()
            .prefix("omar-test-")
            .tempdir_in("/tmp")
            .unwrap()
    }

    #[test]
    fn test_build_agent_command_codex() {
        // The terminal-UI fallback's launch.
        let _tui = crate::backend::TuiForTest::new();
        let dir = short_tempdir();
        let prompt = dir.path().join("ea.md");
        std::fs::write(&prompt, "be helpful, {{EA_NAME}}").unwrap();
        let context = test_mcp_context(dir.path());
        let first = build_agent_command("codex", &prompt, &[("{{EA_NAME}}", "CapX")], &context);
        let second = build_agent_command("codex", &prompt, &[], &context);
        assert!(!first.contains("CODEX_HOME="));
        assert!(!first.contains("--no-alt-screen"));
        assert!(first.contains("--remote 'unix://"));
        assert!(first.contains("mcp_servers.omar.command"));
        assert!(!first.contains("features.scheduled_tasks"));
        let socket = crate::backend::codex::codex_launch_socket(&first).unwrap();
        assert_ne!(
            Some(socket.clone()),
            crate::backend::codex::codex_launch_socket(&second)
        );
        let instructions =
            std::fs::read_to_string(socket.parent().unwrap().join("instructions.json")).unwrap();
        assert_eq!(
            serde_json::from_str::<String>(&instructions).unwrap(),
            "be helpful, CapX"
        );
        assert!(!dir.path().join("codex").exists());
        for effort in ["low", "medium", "high", "xhigh"] {
            let cmd = build_agent_command(
                &format!("codex -c model_reasoning_effort='\"{effort}\"'"),
                &prompt,
                &[],
                &context,
            );
            assert!(crate::backend::codex::codex_launch_socket(&cmd).is_some());
            assert!(cmd.contains(&format!("model_reasoning_effort=\"{effort}\"")));
            assert!(!cmd.contains("CODEX_HOME="));
        }
    }

    fn managed_config(command: &str) -> crate::backend::runner::Config {
        let words = shlex::split(command).unwrap();
        let index = words.iter().position(|v| v == "--config-file").unwrap();
        serde_json::from_slice(&std::fs::read(&words[index + 1]).unwrap()).unwrap()
    }

    #[test]
    fn codex_custom_flags_use_a_wake_capable_native_runner() {
        // The terminal-UI fallback's launch.
        let _tui = crate::backend::TuiForTest::new();
        let dir = short_tempdir();
        let prompt = dir.path().join("agent.md");
        std::fs::write(&prompt, "be helpful").unwrap();

        for base in [
            "codex -c arbitrary_config=true",
            "codex --profile work",
            "codex -p work",
            "codex -pwork",
            "codex -carbitrary_config=true",
            "codex --search",
            "codex --enable web_search",
            "codex --config model=\"o3\"",
        ] {
            let cmd = build_agent_command(base, &prompt, &[], &test_mcp_context(dir.path()));
            let config = managed_config(&cmd);
            assert_eq!(config.backend, "codex");
            assert!(crate::backend::managed::managed_launch_socket(&cmd).is_some());
            assert!(config.command.contains("exec --skip-git-repo-check"));
            assert!(config.command.contains("mcp_servers.omar.command"));
            assert!(!cmd.contains("CODEX_HOME="));
        }

        // The flags OMAR always adds are not on that list.
        for base in [
            "codex",
            "codex --dangerously-bypass-approvals-and-sandbox --model gpt-5.6-sol",
        ] {
            let cmd = build_agent_command(base, &prompt, &[], &test_mcp_context(dir.path()));
            assert!(
                crate::backend::codex::codex_launch_socket(&cmd).is_some(),
                "{base} should still get a home: {cmd}"
            );
        }
    }

    #[test]
    fn test_build_ea_command_codex() {
        // The terminal-UI fallback's launch.
        let _tui = crate::backend::TuiForTest::new();
        let dir = short_tempdir();
        let omar_dir = dir.path();
        let state_dir = ea::ea_state_dir(3, omar_dir);
        std::fs::create_dir_all(&state_dir).unwrap();
        let (cmd, workspace) = build_ea_command(
            "codex --dangerously-bypass-approvals-and-sandbox",
            3,
            "CapX",
            omar_dir,
            &test_mcp_context(omar_dir),
        );
        // codex keeps launching in the user's own project directory: its
        // `AGENTS.md` auto-discovery is anchored at the agent's working root
        // (`-C`), not the launch cwd, so a workspace-dir launch would either
        // load the wrong `AGENTS.md` or force the manager to operate outside
        // the user's project.
        let socket =
            crate::backend::codex::codex_launch_socket(&cmd).expect("command names its socket");
        let instructions =
            std::fs::read_to_string(socket.parent().unwrap().join("instructions.json")).unwrap();
        assert!(cmd.contains("mcp-server"));
        assert!(!cmd.contains("features.scheduled_tasks"));
        assert!(instructions.contains("CapX"));
        assert!(!cmd.contains("CODEX_HOME="));
        assert!(
            workspace.is_none(),
            "codex manager must not override the launch cwd"
        );
    }

    #[test]
    fn test_build_agent_command_cursor() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = build_agent_command(
            "cursor agent --yolo",
            Path::new("/tmp/prompts/ea.md"),
            &[],
            &test_mcp_context(dir.path()),
        );
        let config = managed_config(&cmd);
        assert_eq!(config.backend, "cursor");
        assert_eq!(config.command, "cursor agent --yolo");
        assert!(crate::backend::managed::managed_launch_socket(&cmd).is_some());
    }

    #[test]
    fn test_build_agent_command_agy() {
        let _env_lock = global_home_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let _home = EnvVarGuard::set("HOME", dir.path());
        let cmd = build_agent_command(
            "agy --dangerously-skip-permissions",
            Path::new("/tmp/prompts/ea.md"),
            &[],
            &test_mcp_context(dir.path()),
        );
        let config = managed_config(&cmd);
        assert_eq!(config.backend, "agy");
        assert_eq!(config.command, "agy --dangerously-skip-permissions");
        assert!(crate::backend::managed::managed_launch_socket(&cmd).is_some());
        let plugin = dir
            .path()
            .join(".gemini/config/plugins/omar-ea-0/plugin.json");
        let plugin = std::fs::read_to_string(plugin).unwrap();
        assert!(plugin.contains("\"omar-ea-0\""));
        let config = dir
            .path()
            .join(".gemini/config/plugins/omar-ea-0/mcp_config.json");
        let config = std::fs::read_to_string(config).unwrap();
        assert!(config.contains("\"omar-ea-0\""));
        assert!(config.contains("\"mcp-server\""));
        assert!(config.contains("\"--context-file\""));
        let manifest = dir.path().join(".gemini/config/import_manifest.json");
        let manifest = std::fs::read_to_string(manifest).unwrap();
        assert!(manifest.contains("\"omar-ea-0\""));
        assert!(manifest.contains("\"local-install\""));
        assert!(
            !cmd.contains("--allowed-mcp-server-names"),
            "agy does not advertise MCP config CLI flags"
        );
        assert!(
            !cmd.contains("--policy"),
            "agy does not advertise policy CLI flags"
        );
    }

    #[test]
    fn test_build_agent_command_opencode() {
        // The terminal-UI fallback's launch.
        let _tui = crate::backend::TuiForTest::new();
        let dir = tempfile::tempdir().unwrap();
        let cmd = build_agent_command(
            "opencode",
            Path::new("/tmp/prompts/pm.md"),
            &[],
            &test_mcp_context(dir.path()),
        );
        assert!(cmd.contains("OPENCODE_CONFIG_CONTENT="));
        assert!(cmd.contains("\"mcp\""));
        assert!(cmd.contains("\"omar\""));
        // opencode prefixes tools with the server name; the server must not.
        assert!(cmd.contains("--bare-tool-names"));
        assert!(cmd.contains("\"doom_loop\":\"deny\""));
        assert!(cmd.contains("\"ScheduleWakeup\":false"));
        // Subagent-dispatcher overlap with OMAR's spawn_agent.
        assert!(cmd.contains("\"Task\":false"));
        assert!(cmd.contains("\"dispatch_agent\":false"));
        // The prompt is still delivered via tmux after spawn, not as a flag.
        assert!(!cmd.contains("--prompt"));
        // ... but opencode is told a port, which is the only way it listens at
        // all — without one it talks to an in-process worker OMAR cannot reach.
        let port = cmd
            .split_whitespace()
            .skip_while(|token| *token != "--port")
            .nth(1)
            .expect("opencode must be given a port");
        assert!(
            port.parse::<u16>().is_ok_and(|port| port > 0),
            "port must be a real number: {port}"
        );
    }

    #[test]
    fn an_operators_own_opencode_port_is_left_alone() {
        // The terminal-UI fallback's launch.
        let _tui = crate::backend::TuiForTest::new();
        let dir = tempfile::tempdir().unwrap();
        for base in ["opencode --port 4096", "opencode --hostname 0.0.0.0"] {
            let cmd = build_agent_command(
                base,
                Path::new("/tmp/prompts/ea.md"),
                &[],
                &test_mcp_context(dir.path()),
            );
            assert_eq!(
                cmd.matches("--port").count(),
                usize::from(base.contains("--port")),
                "must not add a second port to {base}: {cmd}"
            );
        }
    }

    #[test]
    fn test_build_agent_command_env_wrapper_preserved() {
        // The terminal-UI fallback's launch.
        let _tui = crate::backend::TuiForTest::new();
        // Backend detection must look past shell-env prefixes like
        // `env FOO=bar <backend>` so per-backend flags still get added.
        let dir = tempfile::tempdir().unwrap();
        let cmd = build_agent_command(
            "env ANTHROPIC_API_KEY=test claude --yolo",
            Path::new("/tmp/prompts/ea.md"),
            &[],
            &test_mcp_context(dir.path()),
        );
        assert!(
            cmd.starts_with("env ANTHROPIC_API_KEY=test claude --yolo ")
                && cmd.contains("--append-system-prompt")
        );
    }

    /// Regression for the codex-OMAR-agent-manager-won't-start bug. With a very
    /// large notes file (here 200 KB), the legacy inline path generated a
    /// `-c "developer_instructions='''<huge>'''"` argv element that
    /// exceeded `MAX_ARG_STRLEN` (~128 KB) and crashed the manager spawn
    /// with `Argument list too long`. The file/workspace approach must
    /// keep every argv element comfortably under that limit regardless
    /// of prompt size.
    #[test]
    fn test_build_ea_command_handles_oversized_notes_for_all_backends() {
        // 200 KB of notes — well past MAX_ARG_STRLEN.
        let huge_notes: String = "x".repeat(200 * 1024);

        for kind in crate::backend::ASSISTANT {
            let backend = crate::backend::of(kind).default_command();
            let dir = tempfile::tempdir().unwrap();
            let omar_dir = dir.path();
            let state_dir = ea::ea_state_dir(7, omar_dir);
            std::fs::create_dir_all(&state_dir).unwrap();
            std::fs::write(memory::manager_notes_path(omar_dir, 7), &huge_notes).unwrap();
            std::fs::write(state_dir.join("memory.md"), &huge_notes).unwrap();
            for n in 0..20 {
                let action = serde_json::from_value(serde_json::json!({
                    "action":"save","scope":"ea","key":format!("format-{n}"),"kind":"preference",
                    "text":"K".repeat(500),"source":"operator request"
                }))
                .unwrap();
                crate::knowledge::operator(omar_dir, 7, action).unwrap();
            }

            let (cmd, _ws) =
                build_ea_command(backend, 7, "Big", omar_dir, &test_mcp_context(omar_dir));
            let combined =
                std::fs::read_to_string(state_dir.join("ea_prompt_combined.md")).unwrap();
            assert!(combined.contains("## Saved knowledge"));
            assert!(
                combined.len() < 124 * 1024,
                "combined prompt has {} bytes",
                combined.len()
            );

            // No single argv element (whitespace-separated token) may exceed
            // a safe ceiling — 96 KB leaves comfortable headroom under the
            // 128 KB MAX_ARG_STRLEN limit on Linux.
            const ARG_CEILING: usize = 96 * 1024;
            for tok in cmd.split_whitespace() {
                assert!(
                    tok.len() < ARG_CEILING,
                    "backend {backend}: argv token of {} bytes would risk \
                     exec(3) E2BIG (MAX_ARG_STRLEN ≈ 128 KB): {}",
                    tok.len(),
                    &tok[..tok.len().min(120)]
                );
            }
        }
    }

    #[test]
    fn saved_knowledge_startup_is_backend_portable_and_scoped() {
        let dir = tempfile::tempdir().unwrap();
        let action = serde_json::from_value(serde_json::json!({
            "action":"save","scope":"ea","key":"format","kind":"preference",
            "text":"PORTABLE_MEMORY_SENTINEL","source":"operator request"
        }))
        .unwrap();
        crate::knowledge::operator(dir.path(), 7, action).unwrap();
        for kind in crate::backend::ASSISTANT {
            let backend = crate::backend::of(kind).default_command();
            for ea in [7, 8] {
                build_ea_command(
                    backend,
                    ea,
                    "Test",
                    dir.path(),
                    &test_mcp_context(dir.path()),
                );
                let combined = std::fs::read_to_string(
                    ea::ea_state_dir(ea, dir.path()).join("ea_prompt_combined.md"),
                )
                .unwrap();
                assert_eq!(
                    combined.contains("PORTABLE_MEMORY_SENTINEL"),
                    ea == 7,
                    "{backend}"
                );
            }
        }
    }

    #[test]
    fn test_build_agent_command_unknown_backend() {
        let dir = tempfile::tempdir().unwrap();
        let cmd = build_agent_command(
            "vim",
            Path::new("/tmp/prompts/ea.md"),
            &[],
            &test_mcp_context(dir.path()),
        );
        assert_eq!(cmd, "vim");
    }

    #[test]
    fn test_build_agent_command_with_substitutions() {
        // The terminal-UI fallback's launch.
        let _tui = crate::backend::TuiForTest::new();
        let dir = tempfile::tempdir().unwrap();
        let cmd = build_agent_command(
            "claude",
            Path::new("/prompts/worker.md"),
            &[("{{TASK}}", "build it"), ("{{EA_ID}}", "0")],
            &test_mcp_context(dir.path()),
        );
        assert!(cmd.contains("s|{{TASK}}|build it|g"));
        assert!(cmd.contains("s|{{EA_ID}}|0|g"));
        assert!(cmd.contains("'/prompts/worker.md'"));
    }

    #[test]
    fn test_build_agent_command_with_ea_id() {
        // The terminal-UI fallback's launch.
        let _tui = crate::backend::TuiForTest::new();
        let dir = tempfile::tempdir().unwrap();
        let cmd = build_agent_command(
            "claude",
            Path::new("/prompts/agent.md"),
            &[("{{TASK}}", "do stuff"), ("{{EA_ID}}", "2")],
            &test_mcp_context(dir.path()),
        );
        assert!(cmd.contains("s|{{EA_ID}}|2|g"));
    }

    #[test]
    fn test_sed_escape() {
        assert_eq!(sed_escape("hello"), "hello");
        assert_eq!(sed_escape("a\\b"), "a\\\\b");
        assert_eq!(sed_escape("a|b"), "a\\|b");
        assert_eq!(sed_escape("a&b"), "a\\&b");
        assert_eq!(sed_escape("a\nb"), "a\\nb");
        // Combined
        assert_eq!(sed_escape("a\\|&\nb"), "a\\\\\\|\\&\\nb");
        // Single quotes must be escaped so they don't terminate the surrounding
        // shell single-quoted sed expression (BUG B fix).
        assert_eq!(sed_escape("it's"), "it'\\''s");
        assert_eq!(sed_escape("don't stop"), "don'\\''t stop");
    }

    #[test]
    fn test_build_ea_command_substitutes_ea_id() {
        // The terminal-UI fallback's launch.
        let _tui = crate::backend::TuiForTest::new();
        let dir = tempfile::tempdir().unwrap();
        let omar_dir = dir.path();

        // Create state dir for OMAR agent
        let state_dir = ea::ea_state_dir(0, omar_dir);
        std::fs::create_dir_all(&state_dir).unwrap();

        let (cmd, workspace) = build_ea_command(
            "claude",
            0,
            "Default",
            omar_dir,
            &test_mcp_context(omar_dir),
        );
        // claude manager now uses --append-system-prompt-file (no sed substitution
        // expression in the command). EA_ID/EA_NAME are pre-substituted on
        // disk in the combined prompt file.
        assert!(
            workspace.is_none(),
            "claude manager doesn't need workspace cwd"
        );
        assert!(
            cmd.contains("--append-system-prompt-file"),
            "claude must use file flag: {cmd}"
        );
        assert!(
            !cmd.contains("s|{{EA_ID}}|"),
            "no sed expression expected: {cmd}"
        );
        let combined = state_dir.join("ea_prompt_combined.md");
        let body = std::fs::read_to_string(&combined).unwrap();
        assert!(
            !body.contains("{{EA_ID}}"),
            "combined prompt should have EA_ID resolved"
        );
        assert!(
            !body.contains("{{EA_NAME}}"),
            "combined prompt should have EA_NAME resolved"
        );
        assert!(
            body.contains(OMAR_WORKFLOW_HELPER),
            "combined prompt should carry the workflow helper"
        );
    }

    #[test]
    fn test_build_ea_command_writes_to_ea_scoped_dir() {
        let dir = tempfile::tempdir().unwrap();
        let omar_dir = dir.path();

        let state_dir = ea::ea_state_dir(1, omar_dir);
        std::fs::create_dir_all(&state_dir).unwrap();

        let _ = build_ea_command(
            "claude",
            1,
            "Research",
            omar_dir,
            &McpLaunchContext {
                omar_dir: omar_dir.to_path_buf(),
                ea_id: 1,
                session_prefix: "omar-agent-".to_string(),
                default_command: "claude".to_string(),
                default_workdir: ".".to_string(),
                health_idle_warning: 15,
                agent_name: None,
                tmux_server: None,
                topology: None,
                serve: None,
            },
        );

        // Combined prompt should be in OMAR-agent-scoped directory, not global
        let combined = state_dir.join("ea_prompt_combined.md");
        assert!(combined.exists());
        let content = std::fs::read_to_string(&combined).unwrap();
        assert!(content.contains("OMAR agent"));
    }

    #[test]
    fn test_build_ea_command_includes_memory() {
        let dir = tempfile::tempdir().unwrap();
        let omar_dir = dir.path();

        let state_dir = ea::ea_state_dir(0, omar_dir);
        std::fs::create_dir_all(&state_dir).unwrap();
        std::fs::write(state_dir.join("memory.md"), "# Saved state\nSome memory").unwrap();

        let _ = build_ea_command(
            "claude",
            0,
            "Default",
            omar_dir,
            &test_mcp_context(omar_dir),
        );

        let combined = state_dir.join("ea_prompt_combined.md");
        let content = std::fs::read_to_string(&combined).unwrap();
        assert!(content.contains("Some memory"));
        assert!(content.contains("Current OMAR State"));
    }

    #[test]
    fn test_prompts_dir_creates_files() {
        let dir = tempfile::tempdir().unwrap();
        let pdir = prompts_dir(dir.path());
        assert!(pdir.join("executive-assistant.md").exists());
        assert!(pdir.join("agent.md").exists());
    }

    #[test]
    fn embedded_prompts_accept_namespaced_and_plain_omar_tool_names() {
        for prompt in [PROMPT_EA, PROMPT_AGENT] {
            assert!(prompt.contains("mcp__omar__<tool>"));
            assert!(prompt.contains("simply `<tool>`"));
            assert!(prompt.contains("`spawn_agent`"));
            assert!(prompt.contains("`schedule_omar_event`"));
        }
    }

    /// The launch lines as they are today, one fixture per backend, with the
    /// paths and ids that vary from run to run masked out. How a line is
    /// built may change; the line may not.
    fn masked_launch_lines(dir: &Path) -> Vec<(&'static str, String)> {
        let _home = EnvVarGuard::set("HOME", dir);
        let prompts = dir.join("prompts");
        std::fs::create_dir_all(&prompts).unwrap();
        let prompt = prompts.join("agent.md");
        std::fs::write(&prompt, "You are {{TASK}} for OMAR agent {{EA_ID}}.\n").unwrap();
        let ctx = test_mcp_context(dir);
        let exe = omar_server_exe().unwrap().display().to_string();
        let hex32 = regex::Regex::new(r"[0-9a-f]{32}").unwrap();
        let hex12 = regex::Regex::new(r"codex-runtime/[0-9a-f]{12}").unwrap();
        // A prompt rendered for a runner, in the runtime directory.
        let rendered = regex::Regex::new(r"'[^' ]*/agent-[0-9a-f-]{36}\.md'").unwrap();
        let mask = |line: String| {
            // A runner launch keeps the backend's own line in its config:
            // shown after it, so a change to that line shows here too.
            let line = match line.split("--config-file ").nth(1) {
                Some(path) => {
                    let path = crate::backend::managed::unquote_single(path).unwrap();
                    let config: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                    format!("{line}\n# runner: {}", config["command"].as_str().unwrap())
                }
                None => line,
            };
            let line = line.replace(&exe, "<EXE>");
            let line = line.replace(dir.to_str().unwrap(), "<DIR>");
            let line = hex32.replace_all(&line, "<HEX32>").into_owned();
            let line = rendered.replace_all(&line, "'<RENDERED>'").into_owned();
            hex12
                .replace_all(&line, "codex-runtime/<HEX12>")
                .into_owned()
        };
        let subs = [("{{TASK}}", "t1"), ("{{EA_ID}}", "0")];
        let mut lines = Vec::new();
        for (name, base) in [
            ("claude", "claude --some-flag"),
            ("codex", "codex"),
            ("codex-custom", "codex -c foo=bar"),
            ("codex-resume", "codex resume abc123"),
            ("cursor", "cursor agent --yolo"),
            ("agy", "agy --dangerously-skip-permissions"),
            ("opencode", "opencode --port 4444"),
            ("stub", "omar stub-agent"),
            ("unknown", "custom-agent --x"),
            ("env-wrapper", "FOO=bar claude"),
            // A topology agent with `model = "..."`: the backend's own words
            // for it, added after the operator's command.
            (
                "claude-model",
                "claude --some-flag --model 'claude-haiku-5-5'",
            ),
            ("codex-model", "codex -m 'gpt-5.1-codex'"),
            (
                "opencode-model",
                "opencode --port 4444 --model 'openrouter/nvidia/x:free'",
            ),
        ] {
            lines.push((name, mask(build_agent_command(base, &prompt, &subs, &ctx))));
        }
        for (name, base) in [
            ("ea-claude", "claude"),
            ("ea-codex", "codex"),
            ("ea-opencode", "opencode --port 4444"),
            ("ea-cursor", "cursor agent --yolo"),
        ] {
            lines.push((name, mask(build_ea_command(base, 7, "Seven", dir, &ctx).0)));
        }
        lines
    }

    /// What the topology launcher adds for `model = "..."` reaches each
    /// backend's real launch: on the line for the TUI backends, in the
    /// runner's saved command for the protocol ones.
    #[test]
    fn a_model_reaches_every_backends_launch() {
        let _env_lock = global_home_env_lock();
        let dir = short_tempdir();
        let prompt = dir.path().join("prompt.md");
        std::fs::write(&prompt, "You are a worker.\n").unwrap();
        let ctx = test_mcp_context(dir.path());
        for (name, base, model) in [
            ("claude", "claude", "claude-haiku-5-5"),
            ("codex", "codex", "gpt-5.1-codex"),
            (
                "opencode",
                "opencode --port 4444",
                "openrouter/nvidia/x:free",
            ),
            ("cursor", "cursor agent --yolo", "sonnet-4"),
            ("agy", "agy --dangerously-skip-permissions", "gemini-3-pro"),
        ] {
            let backend = crate::backend::by_name(name).unwrap();
            let flag = backend.model_flag(model).unwrap();
            assert!(flag.contains(model), "{name}: {flag}");
            let line = build_agent_command(&format!("{base} {flag}"), &prompt, &[], &ctx);
            // A protocol backend keeps its command in the runner's config.
            let saved = line
                .split("--config-file '")
                .nth(1)
                .and_then(|rest| rest.split('\'').next())
                .map(|path| std::fs::read_to_string(path).unwrap())
                .unwrap_or_default();
            assert!(
                line.contains(&flag)
                    || saved.contains(&flag.replace('\'', "'\\''"))
                    || saved.contains(model),
                "{name} lost its model: {line}\n{saved}"
            );
            if saved.is_empty() {
                continue;
            }
            let config: serde_json::Value = serde_json::from_str(&saved).unwrap();
            let command = config["command"].as_str().unwrap();
            // Codex's app-server takes the model as a config override.
            assert!(
                command.contains(&flag)
                    || command.contains(&format!("model=\"{model}\""))
                    || command.contains(&format!("\"model\":\"{model}\"")),
                "{name}: {command}"
            );
        }
        // The same names the model has in a pi launch.
        let pi = crate::backend::by_name("pi")
            .unwrap()
            .model_flag("openai/gpt-4o")
            .unwrap();
        assert_eq!(pi, "--model 'openai/gpt-4o'");
    }

    #[test]
    fn launch_lines_are_unchanged() {
        let _env_lock = global_home_env_lock();
        let dir = short_tempdir();
        for (name, actual) in masked_launch_lines(dir.path()) {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/launch")
                .join(format!("{name}.txt"));
            let expected = std::fs::read_to_string(&path).unwrap_or_default();
            assert_eq!(
                actual.trim_end(),
                expected.trim_end(),
                "launch line for {name} changed; regenerate {} only if the change is intended",
                path.display()
            );
        }
    }

    #[test]
    #[ignore]
    fn zz_regenerate_launch_fixtures() {
        let _env_lock = global_home_env_lock();
        let dir = short_tempdir();
        for (name, line) in masked_launch_lines(dir.path()) {
            let path = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures/launch")
                .join(format!("{name}.txt"));
            std::fs::write(path, format!("{line}\n")).unwrap();
        }
    }
}
