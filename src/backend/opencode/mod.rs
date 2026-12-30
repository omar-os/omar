//! opencode: launched bare on a port, configured through the environment,
//! and given its prompt as the first message over HTTP.

pub(crate) mod driver;
pub(crate) mod events;

use super::managed;
use super::{connection, Connection, Login};
use super::{Backend, Kind, Launch};
use crate::manager::{
    actor_file, managed_agent_command, materialize_mcp_context_file, materialize_prompt_file,
    mcp_ea_dir, omar_server_exe, shell_single_quote, write_private_file, McpLaunchContext,
    BACKEND_NATIVE_AGENT_TOOLS, BACKEND_NATIVE_WAKE_TOOLS,
};
use anyhow::{Context, Result};
use std::io::Write;
use std::time::Duration;

pub struct Opencode;

impl Backend for Opencode {
    fn kind(&self) -> Kind {
        Kind::Opencode
    }
    fn aliases(&self) -> &'static [&'static str] {
        &["opencode"]
    }
    fn executables(&self) -> &'static [&'static str] {
        &["opencode"]
    }
    /// CI pins and tests these; `max` is tests/ci/backend_versions.json's newest
    /// compatible (`version::tests::ci_pins_stay_in_each_backends_tested_range`).
    fn tested(&self) -> Option<super::version::Tested> {
        Some(super::version::Tested {
            min: "1.18.31",
            max: "1.19.5",
        })
    }
    fn default_command(&self) -> &'static str {
        // opencode has no permission-skip flag.
        "opencode"
    }
    /// `--standalone` keeps a running opencode daemon, whose environment may
    /// not be ours, from answering. Both attempts share one deadline.
    fn connection(&self, program: &str) -> Connection {
        let deadline = connection::status_deadline();
        let args = ["auth", "list", "--format", "json", "--standalone"];
        let Some(output) = connection::run_until(program, &args, deadline) else {
            return Connection::unknown("`opencode auth list` did not answer");
        };
        if let Some(connection) = auth_list(&output.stdout) {
            return connection;
        }
        // opencode 1 has no JSON, only its table.
        match connection::run_until(program, &["auth", "list"], deadline) {
            Some(output) => auth_table(&output.stdout),
            None => Connection::unknown("`opencode auth list` did not answer"),
        }
    }
    fn install_command(&self) -> Option<&'static str> {
        Some("curl -fsSL https://opencode.ai/install | bash")
    }
    fn login(&self, _headless: bool) -> Option<Login> {
        Some(Login {
            args: &["auth", "login"],
            note: None,
        })
    }
    fn credential_vars(&self) -> &'static [&'static str] {
        connection::PROVIDER_KEYS
    }
    fn logout(&self) -> Option<Login> {
        Some(Login {
            args: &["auth", "logout"],
            note: None,
        })
    }
    fn sign_in_check(&self, _program: &str) -> Option<Vec<&'static str>> {
        Some(vec!["run", connection::CHECK_PROMPT])
    }
    /// Under the protocol runner, the session the runner opened; in a
    /// terminal UI, the one launch provisioned.
    fn conversation_id(&self, target: &super::Target<'_>) -> Option<String> {
        let stamp = target.stamp?;
        if managed::from_stamp(stamp).is_some() {
            return managed::conversation_id(stamp);
        }
        from_stamp(stamp).map(|(_, session)| session)
    }
    /// The attempt's id is created over `/api/session`, which takes the id
    /// it is given, only once the server says it has no such session, and
    /// is used only once it holds no message.
    fn fresh_conversation(&self) -> bool {
        true
    }
    /// The form `/api/session` takes.
    fn new_conversation_id(&self) -> String {
        format!("ses_{}", uuid::Uuid::new_v4().simple())
    }
    /// Asked of the live server just before delivery, not only the stamp:
    /// it is this worker's own, and the conversation is there, still empty.
    /// The protocol runner asks the same of its own server before it records
    /// the session (`backend::opencode::driver`).
    fn prove_fresh(
        &self,
        target: &super::Target<'_>,
        id: &str,
        _since: std::time::SystemTime,
    ) -> Result<()> {
        if target.stamp.and_then(managed::from_stamp).is_some() {
            return Ok(());
        }
        let (port, _) = target
            .stamp
            .and_then(from_stamp)
            .context("no opencode delivery channel")?;
        served_by_worker(port, target.pane_pid)?;
        empty_session(port, id)
    }
    fn forget(&self, target: &super::Target<'_>) {
        if let Some((port, session)) = target.stamp.and_then(from_stamp) {
            let _ = http_json(port, "DELETE", &format!("/session/{session}"), None);
        }
    }
    /// Single words: a long workspace path wraps the footer and splits
    /// "tab agents" and "ctrl+p commands" across lines.
    fn readiness_markers(&self) -> &'static [&'static str] {
        &["tab", "agents", "ctrl+p", "commands"]
    }
    /// opencode has no `--append-system-prompt`, and `--prompt` is treated
    /// as the first user message, which makes the model read the agent
    /// prompt descriptively and ask back "What is your agent name?". So the
    /// prompt rides in the first message instead.
    fn takes_prompt_in_first_message(&self) -> bool {
        true
    }
    /// `--model provider/model`; the launch also writes it to the config `model` key, which is what prompts sent over HTTP use.
    fn model_flag(&self, model: &str) -> Option<String> {
        Some(format!(
            "--model {}",
            crate::manager::shell_single_quote(model)
        ))
    }
    /// A workflow agent, which nobody types into, runs under OMAR's protocol
    /// runner on `opencode serve`: no banner to wait for. Everyone else gets
    /// the terminal UI.
    fn launch_command(&self, launch: &Launch<'_>) -> String {
        if super::protocol_agents(Kind::Opencode, launch.context) {
            return protocol_launch(launch).unwrap_or_else(|error| super::launch_failed(&error));
        }
        tui_launch(launch)
    }
    /// The HTTP server needs a session created and selected in the TUI before
    /// an event can be addressed to it. Waited for here, so the launcher
    /// cannot return with a pane nothing can reach.
    fn provision(&self, _session: &str, command: &str) -> Result<Option<String>> {
        if let Some(stamp) = managed::stamp(command) {
            return Ok(Some(stamp));
        }
        let words = shlex::split(command).unwrap_or_default();
        if let Some(id) = words
            .iter()
            .find_map(|word| word.strip_prefix(&format!("{ATTEMPT_SESSION}=")))
        {
            let port = opencode_port(command)
                .context("an opencode agent that resets its conversation (per lifetime) needs a port to reach")?;
            return provision_fresh_session(port, id, PROVISION_TIMEOUT).map(Some);
        }
        match opencode_port(command) {
            Some(port) => Ok(Some(
                provision_opencode_session(
                    port,
                    shlex::split(command).and_then(|words| {
                        words
                            .windows(2)
                            .find(|pair| pair[0] == "--session")
                            .map(|pair| pair[1].clone())
                    }),
                )
                .context("OpenCode delivery channel did not become ready before launch timeout")?,
            )),
            None => Ok(None),
        }
    }
}

/// Spawned bare, with a port so OMAR can reach it without the input box;
/// the prompt arrives through that channel as synthetic context.
fn tui_launch(launch: &Launch<'_>) -> String {
    let resumed = super::saved_conversation(launch.context, "opencode").map(|id| {
        format!(
            "{} --session {}",
            launch.base_command,
            shell_single_quote(&id)
        )
    });
    let base_command = with_opencode_port(resumed.as_deref().unwrap_or(launch.base_command));
    // Prompts OMAR posts over HTTP name no model, so they get the server's
    // default: `--model` alone would change only the TUI's picker.
    let model = command_model(&base_command);
    let base_command = match opencode_config_env(launch.context, model.as_deref()) {
        Some(config) => format!(
            "OPENCODE_CONFIG_CONTENT={} {}",
            shell_single_quote(&config),
            base_command
        ),
        None => base_command,
    };
    // An attempt's conversation is the one `provision` creates with this
    // id; opencode has no flag that opens a new one by id.
    match launch
        .context
        .topology
        .as_ref()
        .and_then(|t| t.attempt.as_ref())
    {
        Some(attempt) => format!(
            "{ATTEMPT_SESSION}={} {base_command}",
            shell_single_quote(&attempt.native_session)
        ),
        None => base_command,
    }
}

/// A workflow agent's launch: `opencode serve`, configured as the TUI is, on
/// a port and session the runner chooses (see `backend::opencode::driver`).
/// The instructions go in by file, as each message's system prompt.
fn protocol_launch(launch: &Launch<'_>) -> Result<String> {
    let rendered = materialize_prompt_file(launch.prompt_file, launch.substitutions);
    // `serve` takes no `--model`: the config's `model` key is what it uses.
    let model = command_model(launch.base_command);
    let config = opencode_config_env(launch.context, model.as_deref())
        .context("cannot write OpenCode's MCP config")?;
    let command = format!(
        "OPENCODE_CONFIG_CONTENT={} {}",
        shell_single_quote(&config),
        serve_command(launch.base_command)?
    );
    managed_agent_command("opencode", &command, &rendered, launch.context, None)
}

/// The worker's opencode line as `opencode serve`: the subcommand right after
/// the program, and no `--model`, which `serve` refuses.
fn serve_command(base_command: &str) -> Result<String> {
    let words = shlex::split(base_command).context("cannot read the opencode command")?;
    let program = words
        .iter()
        .position(|word| super::detect_token(word).is_some_and(|b| b.kind() == Kind::Opencode))
        .context("no opencode program in the command")?;
    let mut serve: Vec<&str> = words[..=program].iter().map(String::as_str).collect();
    serve.push("serve");
    let mut rest = words[program + 1..].iter();
    while let Some(word) = rest.next() {
        match word.as_str() {
            "--model" | "-m" => {
                rest.next();
            }
            word if word.starts_with("--model=") => {}
            word => serve.push(word),
        }
    }
    shlex::try_join(serve).context("cannot quote the opencode command")
}

/// Give opencode a port so OMAR can reach it without the input box.
///
/// opencode only listens when it is told a port: with none it talks to an
/// in-process worker over a fake hostname, and there is nothing to connect to.
/// Nothing is broken if the port cannot be claimed — the pane simply launches
/// without a side channel and events go through the composer.
pub(crate) fn with_opencode_port(base_command: &str) -> String {
    if base_command
        .split_whitespace()
        .any(|token| token == "--port" || token.starts_with("--port=") || token == "--hostname")
    {
        return base_command.to_string();
    }
    match free_port() {
        Some(port) => format!("{} --port {}", base_command, port),
        None => base_command.to_string(),
    }
}

pub(crate) fn materialize_opencode_coordination_plugin(
    context: &McpLaunchContext,
) -> Option<String> {
    if context.topology.is_some() {
        return None;
    }
    let exe = omar_server_exe()?;
    let context_file = materialize_mcp_context_file(context)?;
    let path = mcp_ea_dir(context)?
        .join(actor_file(context.agent_name.as_deref(), "coordination").replace(".json", ".mjs"));
    let body = format!(
        "const exe = {};\nconst contextFile = {};\n{}",
        serde_json::to_string(&exe).ok()?,
        serde_json::to_string(&context_file).ok()?,
        include_str!("plugin.mjs")
    );
    write_private_file(&path, body.as_bytes()).ok()?;
    let encoded: String = path
        .to_str()?
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"/-._~".contains(&b) {
                (b as char).to_string()
            } else {
                format!("%{b:02X}")
            }
        })
        .collect();
    Some(format!("file://{encoded}"))
}

/// The value of `--model` / `-m` on an opencode command line, if any. The
/// last one wins, as it does for opencode.
fn command_model(command: &str) -> Option<String> {
    let words = shlex::split(command)?;
    words
        .windows(2)
        .rfind(|pair| pair[0] == "--model" || pair[0] == "-m")
        .map(|pair| pair[1].clone())
}

/// Nobody answers a permission prompt in a worker, so no rule may be left at
/// opencode's `ask` default: `external_directory` (paths outside the
/// workspace) and `read` of `*.env` files. `doom_loop` is denied, not asked.
fn permission_rules() -> serde_json::Value {
    serde_json::json!({
        "doom_loop": "deny",
        "external_directory": "allow",
        "read": "allow"
    })
}

pub(crate) fn opencode_config_env(
    context: &McpLaunchContext,
    model: Option<&str>,
) -> Option<String> {
    let server_exe = omar_server_exe()?;
    let context_file = materialize_mcp_context_file(context)?;
    // Disable every backend-native tool that overlaps an OMAR MCP tool so
    // delegation/scheduling can only flow through OMAR and stays visible in
    // the dashboard. Names that opencode does not expose are no-ops.
    let mut tools = serde_json::Map::new();
    for name in BACKEND_NATIVE_WAKE_TOOLS
        .iter()
        .chain(BACKEND_NATIVE_AGENT_TOOLS.iter())
    {
        tools.insert((*name).to_string(), serde_json::Value::Bool(false));
    }
    let mut config = serde_json::json!({
        "mcp": {
            "omar": {
                "type": "local",
                "enabled": true,
                // Per-call request timeout in ms; opencode's default is 5 s,
                // which would cut omar_complete off while its check runs.
                "timeout": u64::from(super::MCP_TOOL_TIMEOUT_SEC) * 1000,
                // opencode lists MCP tools as `<server>_<tool>`. Bare names
                // make that `omar_set_port`, the name OMAR's prompts use,
                // rather than `omar_omar_set_port`, which literal-minded
                // models never find.
                "command": [
                    server_exe.display().to_string(),
                    "mcp-server",
                    "--context-file",
                    context_file.display().to_string(),
                    "--bare-tool-names"
                ]
            }
        },
        "tools": tools,
        "permission": permission_rules()
    });
    if let Some(plugin) = materialize_opencode_coordination_plugin(context) {
        config["plugin"] = serde_json::json!([plugin]);
    }
    if let Some(model) = model {
        config["model"] = serde_json::json!(model);
    }
    Some(config.to_string())
}

/// Parse a stamp written at launch, e.g. `opencode:47455:ses_abc`.
pub(crate) fn from_stamp(stamp: &str) -> Option<(u16, String)> {
    let rest = stamp.strip_prefix("opencode:")?;
    let (port, session) = rest.split_once(':')?;
    (!session.is_empty()).then_some((port.parse().ok()?, session.to_string()))
}

pub(crate) fn deliver_over_http(port: u16, session: &str, text: &str) -> Result<()> {
    let body = serde_json::json!({
        "parts": [{ "type": "text", "text": text, "synthetic": true }],
    })
    .to_string();
    let (status, _) = http_json(
        port,
        "POST",
        &format!("/session/{}/prompt_async", session),
        Some(&body),
    )
    .context("post message to opencode")?;
    if status != 204 {
        anyhow::bail!("opencode answered {}", status);
    }
    Ok(())
}

/// Stop the session's running turn, as the TUI's interrupt does; the TUI
/// marks it "interrupted". An idle session answers `true` and is unchanged.
pub(crate) fn abort_over_http(port: u16, session: &str) -> Result<super::Interrupt> {
    let (status, _) = http_json(port, "POST", &format!("/session/{}/abort", session), None)
        .context("abort the opencode session")?;
    anyhow::ensure!(status == 200, "opencode answered {}", status);
    Ok(super::Interrupt::Stopped)
}

/// Loopback HTTP is either immediate or wedged; nothing in between.
const HTTP_TIMEOUT: Duration = Duration::from_secs(5);

/// How long to keep waiting for a freshly launched backend to open its port.
/// opencode takes several seconds to boot; past this it is not coming up.
pub(crate) const PROVISION_TIMEOUT: Duration = Duration::from_secs(90);

/// Claim a free loopback port for a backend that must be told one at launch.
///
/// The socket is closed immediately, so this reserves nothing — it only picks
/// a number the OS was willing to hand out. If something else takes it first
/// opencode cannot bind; observed behaviour is that it keeps running without a
/// listener, so provisioning times out and launch reports the channel failure.
pub(crate) fn free_port() -> Option<u16> {
    std::net::TcpListener::bind(("127.0.0.1", 0))
        .ok()?
        .local_addr()
        .ok()
        .map(|addr| addr.port())
}

/// `--port N` as it appears in a launch command.
pub(crate) fn opencode_port(command: &str) -> Option<u16> {
    let mut tokens = command.split_whitespace();
    while let Some(token) = tokens.next() {
        if token == "--port" {
            return tokens.next()?.parse().ok();
        }
        if let Some(value) = token.strip_prefix("--port=") {
            return value.parse().ok();
        }
    }
    None
}

/// Create a session on a running opencode server and point its TUI at it.
///
/// opencode's API cannot say which session a given pane is showing, and a pane
/// only creates one once the user speaks. So OMAR makes the session itself:
/// the id it gets back is then unambiguously this pane's, even when several
/// agents share a directory.
fn provision_opencode_session(port: u16, previous: Option<String>) -> Option<String> {
    let deadline = std::time::Instant::now() + PROVISION_TIMEOUT;
    let mut session = previous;
    let mut verified = session.is_none();
    while std::time::Instant::now() < deadline {
        if !verified {
            let id = session.as_ref()?;
            match http_json(port, "GET", &format!("/session/{id}"), None) {
                Ok((200, _)) => verified = true,
                Ok((404, _)) => {
                    session = None;
                    verified = true;
                }
                _ => {
                    // A server still booting is not a missing conversation.
                    std::thread::sleep(Duration::from_millis(250));
                    continue;
                }
            }
        }
        if session.is_none() {
            if let Ok((200, body)) = http_json(port, "POST", "/session", Some("{}")) {
                session = serde_json::from_str::<serde_json::Value>(&body)
                    .ok()
                    .and_then(|value| value.get("id")?.as_str().map(str::to_string));
            }
        }
        if let Some(id) = &session {
            let select = serde_json::json!({ "sessionID": id }).to_string();
            if let Ok((200, _)) = http_json(port, "POST", "/tui/select-session", Some(&select)) {
                return Some(format!("opencode:{}:{}", port, id));
            }
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    None
}

/// The launch word naming the session an attempt's `provision` creates.
const ATTEMPT_SESSION: &str = "OMAR_OPENCODE_SESSION";

/// Create the attempt's session `id` on a newly started server and point its
/// TUI at it.
fn provision_fresh_session(port: u16, id: &str, timeout: Duration) -> Result<String> {
    let deadline = create_session(port, id, timeout)?;
    let select = serde_json::json!({ "sessionID": id }).to_string();
    while !matches!(
        http_json(port, "POST", "/tui/select-session", Some(&select)),
        Ok((200, _))
    ) {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "opencode on port {port} did not answer within {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(250));
    }
    Ok(format!("opencode:{port}:{id}"))
}

/// Create session `id`, new and empty, on a newly started server, and return
/// the deadline `timeout` set. `/api/session` hands back an existing session
/// of that id rather than refuse, so the id must be unknown before and the
/// session empty after. Nothing falls back to `/session`, where opencode picks
/// the id: an opencode without `/api/session` cannot run an attempt.
pub(crate) fn create_session(port: u16, id: &str, timeout: Duration) -> Result<std::time::Instant> {
    let deadline = std::time::Instant::now() + timeout;
    let wait = || {
        anyhow::ensure!(
            std::time::Instant::now() < deadline,
            "opencode on port {port} did not answer within {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(250));
        Ok(())
    };
    loop {
        match http_json(port, "GET", &format!("/session/{id}"), None) {
            Ok((404, _)) => break,
            Ok((200, _)) => anyhow::bail!("opencode already has a session {id}"),
            // A server still booting is not yet an answer.
            _ => wait()?,
        }
    }
    let body = serde_json::json!({ "id": id }).to_string();
    let (status, created) = http_json(port, "POST", "/api/session", Some(&body))?;
    let created: Option<serde_json::Value> = serde_json::from_str(&created).ok();
    let created = created.as_ref().and_then(|v| v["data"]["id"].as_str());
    anyhow::ensure!(
        status == 200 && created == Some(id),
        "opencode did not create session {id} through /api/session (HTTP {status}, got {created:?}); \
         a `per` lifetime needs an opencode that has it"
    );
    empty_session(port, id)?;
    Ok(deadline)
}

/// Only processes of the worker in pane `pane_pid` listen on `port`: the
/// port was free when it was picked, not held, so another server may have
/// taken it first, and that one's session is neither new nor stopped with
/// the worker.
pub(crate) fn served_by_worker(port: u16, pane_pid: u32) -> Result<()> {
    let listeners = crate::process::tcp_listeners(port)?;
    let worker: std::collections::BTreeSet<u32> = crate::process::process_tree(pane_pid)
        .into_iter()
        .map(|(pid, _)| pid)
        .collect();
    anyhow::ensure!(
        !listeners.is_empty() && listeners.is_subset(&worker),
        "port {port} is served by {listeners:?}, not by this worker's opencode"
    );
    Ok(())
}

/// The server has session `id`, and it holds no message.
fn empty_session(port: u16, id: &str) -> Result<()> {
    let (status, session) = http_json(port, "GET", &format!("/session/{id}"), None)?;
    let session: Option<serde_json::Value> = serde_json::from_str(&session).ok();
    anyhow::ensure!(
        status == 200 && session.as_ref().and_then(|v| v["id"].as_str()) == Some(id),
        "opencode does not have session {id} (HTTP {status})"
    );
    let (status, messages) = http_json(port, "GET", &format!("/session/{id}/message"), None)?;
    let messages: Option<Vec<serde_json::Value>> = serde_json::from_str(&messages).ok();
    match messages {
        Some(messages) if status == 200 && messages.is_empty() => Ok(()),
        Some(messages) if status == 200 => anyhow::bail!(
            "opencode session {id} already holds {} messages",
            messages.len()
        ),
        _ => anyhow::bail!("opencode did not list session {id}'s messages (HTTP {status})"),
    }
}

/// POST JSON to opencode's loopback server and return the status code.
///
/// Hand-rolled rather than pulling in an HTTP stack: the server is on
/// 127.0.0.1, the request shape is fixed, and the response is discarded.
pub(crate) fn http_json(
    port: u16,
    method: &str,
    path: &str,
    body: Option<&str>,
) -> Result<(u16, String)> {
    let mut stream = std::net::TcpStream::connect(("127.0.0.1", port))
        .with_context(|| format!("connect to 127.0.0.1:{}", port))?;
    stream.set_read_timeout(Some(HTTP_TIMEOUT))?;
    stream.set_write_timeout(Some(HTTP_TIMEOUT))?;

    let body = body.unwrap_or("");
    let request = format!(
        "{} {} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        method,
        path,
        port,
        body.len(),
        body
    );
    stream.write_all(request.as_bytes())?;
    stream.flush()?;

    let mut response = Vec::new();
    std::io::Read::read_to_end(&mut stream, &mut response)?;
    let response = String::from_utf8_lossy(&response).into_owned();
    let (status, body) = split_response(&response).context("parse opencode response")?;
    Ok((status, body))
}

/// Split an HTTP/1.x response into its status code and body.
pub(crate) fn split_response(response: &str) -> Option<(u16, String)> {
    let status = response.split_whitespace().nth(1)?.parse().ok()?;
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body.to_string())
        .unwrap_or_default();
    Some((status, body))
}

/// opencode 2 lists every provider it can use, with how it signed in.
fn auth_list(stdout: &str) -> Option<Connection> {
    let Ok(serde_json::Value::Array(integrations)) = serde_json::from_str(stdout) else {
        return None;
    };
    let names: Vec<&str> = integrations
        .iter()
        .filter(|integration| {
            integration["connections"]
                .as_array()
                .is_some_and(|connections| !connections.is_empty())
        })
        .filter_map(|integration| integration["name"].as_str())
        .collect();
    Some(signed_in(&names))
}

/// opencode 1 marks each stored or environment credential with `●`, its
/// provider name ending where the dimmed source begins. With CI set it colors
/// the `●` too, leaving that color's reset before the name.
fn auth_table(stdout: &str) -> Connection {
    if !stdout.contains("Credentials") {
        return Connection::unknown("`opencode auth list` gave no answer OMAR knows");
    }
    let names: Vec<&str> = stdout
        .lines()
        .filter_map(|line| line.split_once('●'))
        .filter_map(|(_, rest)| rest.trim_start_matches("\x1b[39m").split('\x1b').next())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .collect();
    signed_in(&names)
}

fn signed_in(providers: &[&str]) -> Connection {
    if providers.is_empty() {
        Connection::SignedOut
    } else {
        Connection::connected(providers.join(", "))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn auth_list_names_the_providers_with_a_connection() {
        use super::{auth_list, auth_table, Connection};
        let listed = r#"[
            {"id":"anthropic","name":"Anthropic","connections":[{"type":"env","name":"ANTHROPIC_API_KEY"}]},
            {"id":"openai","name":"OpenAI","connections":[{"type":"credential","id":"c1","label":"me","method":"oauth"}]},
            {"id":"xai","name":"xAI","connections":[]}
        ]"#;
        assert_eq!(
            auth_list(listed),
            Some(Connection::connected("Anthropic, OpenAI"))
        );
        assert_eq!(auth_list("[]"), Some(Connection::SignedOut));
        assert_eq!(auth_list("Usage: opencode auth list"), None);

        // opencode 1's table, as printed with no credentials, then with one
        // stored and one from the environment.
        let empty = "\x1b[0m\n┌  Credentials \x1b[90m~/.local/share/opencode/auth.json\n│\n└  0 credentials\n";
        assert_eq!(auth_table(empty), Connection::SignedOut);
        let two = "┌  Credentials \x1b[90m~/.local/share/opencode/auth.json\n│\n\
                   ●  OpenAI \x1b[90mapi\n│\n└  1 credentials\n\n┌  Environment\n│\n\
                   ●  Google Vertex \x1b[90mGOOGLE_CLOUD_PROJECT\n│\n└  1 environment variable\n";
        assert_eq!(
            auth_table(two),
            Connection::connected("OpenAI, Google Vertex")
        );

        // The same with CI set, which colors the bullets and borders too.
        let empty = "\x1b[90m┌\x1b[39m  Credentials \x1b[90m~/.local/share/opencode/auth.json\n\
                     \x1b[90m│\x1b[39m\n\x1b[90m└\x1b[39m  0 credentials\n";
        assert_eq!(auth_table(empty), Connection::SignedOut);
        let one = "\x1b[90m┌\x1b[39m  Credentials \x1b[90m~/.local/share/opencode/auth.json\n\
                   \x1b[90m│\x1b[39m\n\x1b[34m●\x1b[39m  OpenAI \x1b[90moauth\n\
                   \x1b[90m│\x1b[39m\n\x1b[90m└\x1b[39m  1 credentials\n";
        assert_eq!(auth_table(one), Connection::connected("OpenAI"));
        let environment = "\n\x1b[90m┌\x1b[39m  Environment\n\x1b[90m│\x1b[39m\n\
                           \x1b[34m●\x1b[39m  Google Vertex \x1b[90mGOOGLE_CLOUD_PROJECT\n\
                           \x1b[90m│\x1b[39m\n\x1b[90m└\x1b[39m  1 environment variable\n";
        assert_eq!(
            auth_table(&format!("{empty}{environment}")),
            Connection::connected("Google Vertex")
        );
        assert_eq!(
            auth_table(&format!("{one}{environment}")),
            Connection::connected("OpenAI, Google Vertex")
        );
        assert!(matches!(
            auth_table("Error: boom"),
            Connection::Unknown { .. }
        ));
    }

    use super::*;
    use std::io::Read;

    #[test]
    fn the_last_model_flag_on_the_command_line_wins() {
        assert_eq!(
            command_model("opencode --model a/b -m c/d").as_deref(),
            Some("c/d")
        );
        assert_eq!(
            command_model("opencode -m x --model 'y z'").as_deref(),
            Some("y z")
        );
        assert_eq!(command_model("opencode"), None);
    }

    #[test]
    fn config_never_leaves_a_blocking_permission_at_ask() {
        let rules = permission_rules();
        assert_eq!(rules["external_directory"], "allow");
        assert_eq!(rules["read"], "allow");
        assert!(rules
            .as_object()
            .unwrap()
            .values()
            .all(|action| action != "ask"));
    }

    #[test]
    fn a_footer_wrapped_by_a_long_path_still_reads_as_ready() {
        let screen = "  ┃  Build · GPT-5.6 Terra Fast OpenAI\n\
            \x20  /tmp/omar/sessions/cosmic- tab      ctrl+p\n\
            \x20  badger/workspaces/0c4c37e5agents   commands\n";
        assert!(Opencode
            .readiness_markers()
            .iter()
            .all(|marker| screen.contains(marker)));
    }

    #[test]
    fn native_resume_waits_for_startup_and_only_creates_when_history_is_missing() {
        use std::io::{BufRead, BufReader};
        for missing in [false, true] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let port = listener.local_addr().unwrap().port();
            let server = std::thread::spawn(move || {
                let script = if missing {
                    vec![
                        ("GET /session/saved ", 404, "{}"),
                        ("POST /session ", 200, r#"{"id":"fresh"}"#),
                        ("POST /tui/select-session ", 200, "{}"),
                    ]
                } else {
                    vec![
                        ("GET /session/saved ", 503, "{}"),
                        ("GET /session/saved ", 200, r#"{"id":"saved"}"#),
                        ("POST /tui/select-session ", 200, "{}"),
                    ]
                };
                for (expected, status, body) in script {
                    let (mut stream, _) = listener.accept().unwrap();
                    let mut reader = BufReader::new(stream.try_clone().unwrap());
                    let mut first = String::new();
                    reader.read_line(&mut first).unwrap();
                    assert!(first.starts_with(expected), "{first}");
                    let mut length = 0;
                    loop {
                        let mut header = String::new();
                        reader.read_line(&mut header).unwrap();
                        if header == "\r\n" {
                            break;
                        }
                        if let Some(value) = header.strip_prefix("Content-Length:") {
                            length = value.trim().parse().unwrap();
                        }
                    }
                    let mut request_body = vec![0; length];
                    reader.read_exact(&mut request_body).unwrap();
                    if expected.starts_with("POST /tui") {
                        let value: serde_json::Value =
                            serde_json::from_slice(&request_body).unwrap();
                        assert_eq!(value["sessionID"], if missing { "fresh" } else { "saved" });
                    }
                    write!(stream, "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
            });
            assert_eq!(
                provision_opencode_session(port, Some("saved".into())),
                Some(format!(
                    "opencode:{port}:{}",
                    if missing { "fresh" } else { "saved" }
                ))
            );
            server.join().unwrap();
        }
    }

    /// A loopback server that answers each request in turn from `script`
    /// and hands back every request line with its body.
    fn scripted(
        script: Vec<(u16, &'static str)>,
    ) -> (u16, std::thread::JoinHandle<Vec<(String, String)>>) {
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for (status, body) in script {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    reader.read_line(&mut header).unwrap();
                    if header == "\r\n" {
                        break;
                    }
                    if let Some(value) = header.strip_prefix("Content-Length:") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut request_body = vec![0; length];
                reader.read_exact(&mut request_body).unwrap();
                write!(
                    stream,
                    "HTTP/1.1 {status} OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
                seen.push((
                    first.trim_end().to_string(),
                    String::from_utf8(request_body).unwrap(),
                ));
            }
            seen
        });
        (port, server)
    }

    /// An attempt's session is created with the id it was given, once the
    /// server is up and has none of that id, and taken only empty.
    #[test]
    fn an_attempt_creates_its_session_by_id_and_takes_it_only_new_and_empty() {
        let created = r#"{"data":{"id":"ses_new"}}"#;
        let (port, server) = scripted(vec![
            (503, "{}"),
            (404, r#"{"name":"NotFoundError"}"#),
            (200, created),
            (200, r#"{"id":"ses_new"}"#),
            (200, "[]"),
            (200, "true"),
        ]);
        assert_eq!(
            provision_fresh_session(port, "ses_new", Duration::from_secs(10)).unwrap(),
            format!("opencode:{port}:ses_new")
        );
        let seen = server.join().unwrap();
        let lines: Vec<&str> = seen.iter().map(|(line, _)| line.as_str()).collect();
        assert_eq!(
            lines,
            [
                "GET /session/ses_new HTTP/1.1",
                "GET /session/ses_new HTTP/1.1",
                "POST /api/session HTTP/1.1",
                "GET /session/ses_new HTTP/1.1",
                "GET /session/ses_new/message HTTP/1.1",
                "POST /tui/select-session HTTP/1.1",
            ]
        );
        assert_eq!(seen[2].1, r#"{"id":"ses_new"}"#);

        // Every way it could be some other conversation fails, and nothing
        // falls back to a session opencode names.
        for (script, expected) in [
            (vec![(200, r#"{"id":"ses_new"}"#)], "already has a session"),
            (
                vec![(404, "{}"), (200, r#"{"data":{"id":"ses_old"}}"#)],
                "did not create session",
            ),
            (
                vec![(404, "{}"), (404, "Not Found")],
                "did not create session",
            ),
            (
                vec![
                    (404, "{}"),
                    (200, created),
                    (200, r#"{"id":"ses_new"}"#),
                    (200, r#"[{"info":{}}]"#),
                ],
                "already holds 1 messages",
            ),
        ] {
            let (port, server) = scripted(script);
            let error = provision_fresh_session(port, "ses_new", Duration::from_secs(10))
                .unwrap_err()
                .to_string();
            assert!(error.contains(expected), "{error}");
            let seen = server.join().unwrap();
            assert!(
                seen.iter()
                    .all(|(line, _)| !line.starts_with("POST /session ")),
                "{seen:?}"
            );
        }
    }

    /// The session is proved new only on the worker's own server: one that
    /// some other process listens on is refused before it is asked anything.
    #[test]
    fn a_session_is_proved_only_on_the_workers_own_server() {
        let (port, server) = scripted(vec![(200, r#"{"id":"ses_new"}"#), (200, "[]")]);
        let stamp = format!("opencode:{port}:ses_new");
        let prove = |pane_pid| {
            Opencode.prove_fresh(
                &super::super::Target {
                    name: "t",
                    pane_pid,
                    stamp: Some(&stamp),
                },
                "ses_new",
                std::time::SystemTime::now(),
            )
        };
        let mut other = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let error = prove(other.id()).unwrap_err().to_string();
        other.kill().unwrap();
        other.wait().unwrap();
        assert!(error.contains("not by this worker's opencode"), "{error}");
        // This process listens, so as its own worker it passes.
        prove(std::process::id()).unwrap();
        server.join().unwrap();
    }

    /// opencode times each call out at 5 s unless the server says otherwise;
    /// omar_complete waits on a task's check.
    #[test]
    fn the_omar_server_outwaits_a_long_check() {
        let dir = tempfile::tempdir().unwrap();
        let context = crate::manager::tests::test_mcp_context(dir.path());
        let config: serde_json::Value =
            serde_json::from_str(&opencode_config_env(&context, None).unwrap()).unwrap();
        assert_eq!(config["mcp"]["omar"]["timeout"], 86_400_000);
    }

    /// On the terminal path (`OMAR_TUI_WORKFLOW_AGENTS=opencode`), an
    /// attempt's launch names its session only to `provision`, which creates
    /// it; it never resumes one.
    #[test]
    fn an_attempt_launch_names_the_session_to_create() {
        let dir = tempfile::tempdir().unwrap();
        let mut context = crate::manager::tests::test_mcp_context(dir.path());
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
                native_session: "ses_abc".into(),
            }),
        });
        let line = tui_launch(&Launch {
            base_command: "opencode",
            prompt_file: std::path::Path::new("/tmp/system.md"),
            substitutions: &[],
            shell_expr: "$(cat '/tmp/system.md')",
            context: &context,
        });
        assert!(
            line.starts_with("OMAR_OPENCODE_SESSION='ses_abc' "),
            "{line}"
        );
        assert!(!line.contains("--session"), "{line}");
        assert!(opencode_port(&line).is_some(), "{line}");
        assert!(Opencode.new_conversation_id().starts_with("ses_"));
        context.topology.as_mut().unwrap().attempt = None;
        let line = tui_launch(&Launch {
            base_command: "opencode",
            prompt_file: std::path::Path::new("/tmp/system.md"),
            substitutions: &[],
            shell_expr: "$(cat '/tmp/system.md')",
            context: &context,
        });
        assert!(!line.contains("OMAR_OPENCODE_SESSION"), "{line}");
    }

    /// A workflow agent's pane runs `omar backend-runner`, whose config
    /// carries `opencode serve` configured as the TUI would be, with the
    /// model moved into the config; the runner picks the port and session.
    #[test]
    fn a_workflow_agent_launches_under_the_protocol_runner() {
        use super::super::{managed, Readiness, Target};
        let dir = tempfile::tempdir().unwrap();
        let mut context = crate::manager::tests::test_mcp_context(dir.path());
        let prompt = dir.path().join("system.md");
        std::fs::write(&prompt, "instructions").unwrap();
        let launch = |context: &McpLaunchContext| {
            Opencode.launch_command(&Launch {
                base_command: "opencode --model 'omar_mock/mock' --print-logs",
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
                native_session: "ses_abc".into(),
            }),
        });
        let line = launch(&context);
        assert!(line.contains("backend-runner --backend opencode"), "{line}");
        assert_eq!(Opencode.readiness(&line), Readiness::Channel);
        let socket = managed::managed_launch_socket(&line).expect("a runner socket");
        let config = line.rsplit_once("--config-file ").unwrap().1;
        let config: crate::backend::runner::Config = serde_json::from_slice(
            &std::fs::read(managed::unquote_single(config).unwrap()).unwrap(),
        )
        .unwrap();
        assert_eq!(
            (config.backend.as_str(), &config.socket),
            ("opencode", &socket)
        );
        assert_eq!(config.prompt_file, prompt);
        let words = shlex::split(&config.command).unwrap();
        let settings = words[0].strip_prefix("OPENCODE_CONFIG_CONTENT=").unwrap();
        let settings: serde_json::Value = serde_json::from_str(settings).unwrap();
        assert_eq!(settings["model"], "omar_mock/mock");
        assert!(settings["mcp"]["omar"]["command"].is_array());
        assert_eq!(words[1..], ["opencode", "serve", "--print-logs"]);
        // Nothing of the TUI path: no port, session or attempt word.
        assert!(
            !config.command.contains("OMAR_OPENCODE_SESSION"),
            "{}",
            config.command
        );
        assert!(opencode_port(&config.command).is_none());
        // OMAR reads the session back from the runner, and the runner proved
        // it new on its own server.
        let stamp = managed::stamp(&line).unwrap();
        let target = Target {
            name: "t",
            pane_pid: std::process::id(),
            stamp: Some(&stamp),
        };
        assert_eq!(Opencode.conversation_id(&target), None);
        std::fs::write(crate::backend::runner::session_file(&socket), "ses_abc").unwrap();
        assert_eq!(
            Opencode.conversation_id(&target).as_deref(),
            Some("ses_abc")
        );
        assert!(Opencode
            .prove_fresh(&target, "ses_abc", std::time::SystemTime::now())
            .is_ok());
        let _ = std::fs::remove_dir_all(socket.parent().unwrap());
    }

    #[test]
    fn serve_takes_the_words_of_the_line_but_the_model() {
        assert_eq!(serve_command("opencode").unwrap(), "opencode serve");
        assert_eq!(
            serve_command("X=1 /opt/bin/opencode -m a/b --model=c/d --log-level DEBUG").unwrap(),
            // Quoted, still an assignment: the runner starts it through `env`.
            "'X=1' /opt/bin/opencode serve --log-level DEBUG"
        );
        assert!(serve_command("claude").is_err());
    }

    #[test]
    fn opencode_wakes_with_synthetic_context_without_a_user_prompt() {
        use std::io::BufRead;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line, "POST /session/session_test/prompt_async HTTP/1.1\r\n");
            let mut length = 0;
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse::<usize>().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert!(body.get("noReply").is_none());
            assert_eq!(body["parts"][0]["synthetic"], true);
            assert_eq!(body["parts"][0]["text"], "agent event");
            stream
                .write_all(
                    b"HTTP/1.1 204 No Content\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
        });
        deliver_over_http(port, "session_test", "agent event").unwrap();
        server.join().unwrap();
    }

    #[test]
    fn forgetting_a_worker_deletes_its_session_over_http() {
        use std::io::BufRead;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stamp = format!("opencode:{}:ses_abc", listener.local_addr().unwrap().port());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            std::io::BufReader::new(stream.try_clone().unwrap())
                .read_line(&mut line)
                .unwrap();
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\ntrue")
                .unwrap();
            line
        });
        Opencode.forget(&super::super::Target {
            name: "pane",
            pane_pid: 0,
            stamp: Some(&stamp),
        });
        assert_eq!(
            server.join().unwrap(),
            "DELETE /session/ses_abc HTTP/1.1\r\n"
        );
    }

    #[test]
    fn a_launch_stamp_names_the_port_and_session_to_address() {
        assert_eq!(
            from_stamp("opencode:47455:ses_abc"),
            Some((47455, "ses_abc".to_string()))
        );
        // A stamp wins over backend sniffing, so a malformed one must not be
        // silently treated as a working channel.
        for bad in [
            "opencode:47455:",
            "opencode:notaport:ses_abc",
            "opencode:47455",
            "something-else:1:2",
            "",
        ] {
            assert_eq!(from_stamp(bad), None, "stamp {bad:?} must not parse");
        }
    }

    #[test]
    fn a_port_is_read_back_out_of_a_launch_command() {
        assert_eq!(opencode_port("opencode --port 47455"), Some(47455));
        assert_eq!(opencode_port("FOO=1 opencode --port=47455"), Some(47455));
        assert_eq!(opencode_port("opencode"), None);
        assert_eq!(opencode_port("opencode --port bogus"), None);
    }

    #[test]
    fn an_http_response_yields_its_status_and_body() {
        assert_eq!(
            split_response("HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n{}"),
            Some((200, "{}".to_string()))
        );
        assert_eq!(
            split_response("HTTP/1.1 404 Not Found\r\n\r\n").map(|(status, _)| status),
            Some(404)
        );
    }
}
