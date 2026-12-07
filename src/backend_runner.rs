//! Protocol-owned Cursor, Antigravity, and Codex exec sessions. The inbox is durable and never
//! writes to a terminal composer. One backend turn runs at a time.
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, Notify};

#[derive(Serialize, Deserialize)]
pub struct Config {
    pub backend: String,
    pub command: String,
    pub context_file: PathBuf,
    pub prompt_file: PathBuf,
    pub socket: PathBuf,
    #[serde(default)]
    pub initial_session: Option<String>,
}
#[derive(Clone, Serialize, Deserialize)]
struct Message {
    id: String,
    text: String,
    operator: bool,
}
#[derive(Default, Serialize, Deserialize)]
struct Inbox {
    session: Option<String>,
    pending: VecDeque<Message>,
    #[serde(default)]
    completed: Option<String>,
    #[serde(default)]
    usage_limit: Option<crate::backend::UsageLimit>,
    #[serde(default)]
    credit_error: Option<crate::backend::OutOfCredit>,
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    input_answer: Option<String>,
}
struct Queue {
    path: PathBuf,
    state: Mutex<Inbox>,
    changed: Notify,
    activity_path: PathBuf,
}
fn save(path: &Path, state: &Inbox) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("pending");
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(&serde_json::to_vec(state)?)?;
    file.sync_all()?;
    std::fs::rename(tmp, path)?;
    Ok(())
}
impl Queue {
    fn active(&self) {
        let _ = std::fs::write(&self.activity_path, uuid::Uuid::new_v4().to_string());
    }

    async fn push(&self, text: String, operator: bool) -> Result<String> {
        let mut state = self.state.lock().await;
        // A scheduled event can be retried while a long turn is still using it.
        if !operator {
            if let Some(existing) = state.pending.iter().find(|m| !m.operator && m.text == text) {
                return Ok(existing.id.clone());
            }
        }
        let id = uuid::Uuid::new_v4().to_string();
        state.usage_limit = None;
        state.pending.push_back(Message {
            id: id.clone(),
            text,
            operator,
        });
        if let Err(error) = save(&self.path, &state) {
            state.pending.pop_back();
            return Err(error);
        }
        self.changed.notify_one();
        Ok(id)
    }
}

struct Engine {
    child: tokio::process::Child,
    input: tokio::process::ChildStdin,
    output: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    next_id: u64,
    allow_permissions: bool,
    queue: Arc<Queue>,
    topology: bool,
    reminder_cancelled: bool,
}

fn protocol_line(mut line: &str) -> &str {
    // Native Cursor ACP can prefix its initialize reply with ESC M ESC [ K
    // while clearing a startup spinner. Remove only leading terminal controls;
    // never search for a JSON object inside arbitrary diagnostic text.
    loop {
        line = line.trim_start();
        let bytes = line.as_bytes();
        if bytes.first() != Some(&0x1b) {
            return line;
        }
        match bytes.get(1) {
            Some(b'[') => {
                let end = bytes
                    .iter()
                    .skip(2)
                    .position(|b| !(0x20..=0x3f).contains(b));
                match end.map(|n| n + 2) {
                    Some(n) if (0x40..=0x7e).contains(&bytes[n]) => line = &line[n + 1..],
                    _ => return line,
                }
            }
            Some(b'M' | b'D' | b'E' | b'7' | b'8') => line = &line[2..],
            _ => return line,
        }
    }
}

impl Engine {
    async fn write(&mut self, value: Value) -> Result<()> {
        self.input
            .write_all(format!("{value}\n").as_bytes())
            .await?;
        self.input.flush().await?;
        Ok(())
    }
    async fn next(&mut self) -> Result<Value> {
        loop {
            let line = self
                .output
                .next_line()
                .await?
                .context("backend protocol exited")?;
            match serde_json::from_str(protocol_line(&line)) {
                Ok(value) => {
                    if self.topology {
                        self.queue.active();
                    }
                    return Ok(value);
                }

                Err(_) => eprintln!("[backend] {line}"),
            }
        }
    }
    async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.write(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        loop {
            let msg = self.next().await?;
            if msg["id"] == id && msg.get("method").is_none() {
                if let Some(error) = msg.get("error") {
                    if let Some(credit) = crate::backend::OutOfCredit::from_error(error) {
                        return Err(credit.into());
                    }
                    if let Some(limit) = crate::backend::UsageLimit::from_error(error) {
                        return Err(limit.into());
                    }
                    bail!("{method}: {error}");
                }
                return Ok(msg["result"].clone());
            }
            if self.topology
                && method == "session/prompt"
                && (msg["method"] == "elicitation/create"
                    || msg["method"] == "cursor/ask_question"
                    || msg["method"] == "session/request_permission"
                        && (!self.allow_permissions
                            || !msg["params"]["options"].as_array().is_some_and(|options| {
                                options.iter().any(|o| o["kind"] == "allow_once")
                                    && !options
                                        .iter()
                                        .any(|o| o["optionId"] == "__ask_question_skip__")
                            })))
            {
                let cursor_question = msg["method"] == "cursor/ask_question";
                let key = uuid::Uuid::new_v4().to_string();
                {
                    let mut state = self.queue.state.lock().await;
                    anyhow::ensure!(
                        cursor_question
                            || msg["params"]["sessionId"].as_str() == state.session.as_deref(),
                        "input request belongs to another session"
                    );
                    state.input = Some(key);
                    state.input_answer = None;
                    save(&self.queue.path, &state)?;
                }
                let reminder = loop {
                    let changed = self.queue.changed.notified();
                    let mut state = self.queue.state.lock().await;
                    if let Some(text) = state.input_answer.take() {
                        state.input = None;
                        save(&self.queue.path, &state)?;
                        break text;
                    }
                    drop(state);
                    changed.await;
                };
                let result = if cursor_question {
                    json!({"outcome":{"outcome":"skipped","reason":reminder}})
                } else if msg["method"] == "elicitation/create" {
                    json!({"action":"decline"})
                } else {
                    json!({"outcome":{"outcome":"cancelled"}})
                };
                self.write(json!({"jsonrpc":"2.0","id":msg["id"],"result":result}))
                    .await?;
                if !cursor_question {
                    self.queue.push(reminder, false).await?;
                    self.write(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":msg["params"]["sessionId"]}})).await?;
                    self.reminder_cancelled = true;
                }
            } else if msg["method"] == "session/request_permission" {
                let chosen = msg["params"]["options"]
                    .as_array()
                    .and_then(|options| options.iter().find(|o| o["kind"] == "allow_once"))
                    .and_then(|o| o["optionId"].as_str());
                let outcome = match chosen.filter(|_| self.allow_permissions) {
                    Some(option) => json!({"outcome":"selected","optionId":option}),
                    None => {
                        eprintln!("Permission requested; use an explicitly authorized --yolo/--force launch to allow unattended tools.");
                        json!({"outcome":"cancelled"})
                    }
                };
                self.write(json!({"jsonrpc":"2.0","id":msg["id"],"result":{"outcome":outcome}}))
                    .await?;
            } else if msg.get("id").is_some() && msg.get("method").is_some() {
                self.write(json!({"jsonrpc":"2.0","id":msg["id"],"error":{"code":-32601,"message":"Unsupported client method"}})).await?;
            } else if let Some(text) = msg["params"]["update"]["content"]["text"].as_str() {
                print!("{text}");
                std::io::Write::flush(&mut std::io::stdout())?;
            }
        }
    }
}

async fn accept_messages(listener: tokio::net::UnixListener, queue: Arc<Queue>) -> Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let queue = queue.clone();
        tokio::spawn(async move {
            let mut stream = BufReader::new(stream);
            let reply: Result<Value> = async {
                let mut line = String::new();
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    (&mut stream).take(1_048_577).read_line(&mut line),
                )
                .await??;
                anyhow::ensure!(
                    line.len() <= 1_048_576 && line.ends_with('\n'),
                    "invalid or oversized message"
                );
                let request: Value = serde_json::from_str(&line)?;
                let text = request["text"].as_str().context("text is required")?;
                if let Some(id) = request["answer_input"].as_str() {
                    let mut state = queue.state.lock().await;
                    let answered =
                        state.input.as_deref() == Some(id) && state.input_answer.is_none();
                    if answered {
                        state.input_answer = Some(text.to_owned());
                        save(&queue.path, &state)?;
                        queue.changed.notify_one();
                    }
                    return Ok(json!({"answered":answered}));
                }
                let id = queue.push(text.to_owned(), false).await?;
                Ok(json!({"accepted":id}))
            }
            .await;
            let response = match reply {
                Ok(value) => value,
                Err(error) => json!({"error":error.to_string()}),
            };
            let _ = stream
                .get_mut()
                .write_all(format!("{response}\n").as_bytes())
                .await;
        });
    }
}

async fn codex_turn(
    config: &Config,
    context: &crate::manager::McpLaunchContext,
    queue: &Queue,
    prompt: &str,
) -> Result<()> {
    let previous = queue.state.lock().await.session.clone();
    let resume = previous
        .map(|session| format!(" resume {}", crate::manager::shell_single_quote(&session)))
        .unwrap_or_default();
    // Exec JSON omits async question metadata and cannot accept an answer.
    let questions = if context.topology.is_some() {
        " -c tools.experimental_request_user_input.enabled=false"
    } else {
        ""
    };
    let command = format!("exec env {}{questions} --json{resume} -", config.command);
    let mut child = tokio::process::Command::new("sh")
        .args(["-c", &command])
        .env("OMAR_MCP_CONTEXT_FILE", &config.context_file)
        .env("OMAR_EA_ID", context.ea_id.to_string())
        .env(
            "OMAR_AGENT_NAME",
            context.agent_name.as_deref().unwrap_or("ea"),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .kill_on_drop(true)
        .spawn()?;
    let mut input = child.stdin.take().unwrap();
    input.write_all(prompt.as_bytes()).await?;
    input.shutdown().await?;
    drop(input);
    let mut output = BufReader::new(child.stdout.take().unwrap()).lines();
    let mut completed = false;
    while let Some(line) = output.next_line().await? {
        let event: Value = serde_json::from_str(&line).context("invalid Codex exec JSON")?;
        if context.topology.is_some() {
            queue.active();
        }
        match event["type"].as_str() {
            Some("thread.started") => {
                let session = event["thread_id"]
                    .as_str()
                    .context("Codex omitted thread_id")?;
                let mut state = queue.state.lock().await;
                crate::backend::remember_conversation(context, "codex", session)?;
                state.session = Some(session.into());
                save(&queue.path, &state)?;
            }
            Some("item.completed") if event["item"]["type"] == "agent_message" => {
                if let Some(text) = event["item"]["text"].as_str() {
                    println!("{text}");
                }
            }
            Some("turn.completed") => completed = true,
            Some("turn.failed" | "error") => {
                if let Some(credit) = crate::backend::OutOfCredit::from_error(&event) {
                    return Err(credit.into());
                }
                if let Some(limit) = crate::backend::UsageLimit::from_error(&event) {
                    return Err(limit.into());
                }
                bail!("Codex exec turn failed: {event}")
            }
            _ => {}
        }
    }
    anyhow::ensure!(
        child.wait().await?.success() && completed,
        "Codex exec exited without completing its turn"
    );
    Ok(())
}

/// No protocol runner can show a conversation new to a `per`-lifetime
/// attempt (cursor-agent's chats find earlier transcripts; the others resume
/// one conversation), so omarc and the VM refuse such a launch. This fails
/// closed if one gets through.
fn fresh_start() -> Result<()> {
    bail!("a protocol runner cannot start a fresh conversation for a `per` lifetime")
}

pub async fn run(path: &Path) -> Result<()> {
    let config: Config = serde_json::from_slice(&std::fs::read(path)?)?;
    anyhow::ensure!(
        matches!(config.backend.as_str(), "cursor" | "agy" | "codex"),
        "unsupported protocol backend"
    );
    let context: crate::manager::McpLaunchContext =
        serde_json::from_slice(&std::fs::read(&config.context_file)?)?;
    let instructions = std::fs::read_to_string(&config.prompt_file)?;
    let inbox_path = path.with_extension("inbox.json");
    // An OS lock prevents two runners from replaying the same inbox/session.
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.try_lock()
        .context("protocol session already running")?;
    let attempt = context
        .topology
        .as_ref()
        .is_some_and(|topology| topology.scoped_attempt().is_some());
    if attempt {
        fresh_start()?;
    }
    let mut inbox: Inbox = match std::fs::read(&inbox_path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("invalid protocol inbox; preserved")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Inbox {
            session: config.initial_session.clone(),
            ..Default::default()
        },
        Err(e) => return Err(e.into()),
    };
    inbox.input = None;
    inbox.input_answer = None;
    let queue = Arc::new(Queue {
        path: inbox_path,
        state: Mutex::new(inbox),
        changed: Notify::new(),
        activity_path: config.socket.with_file_name("activity"),
    });
    // Workflow ACP sessions carry their MCP server without global registration.
    let acp = config.backend == "cursor" || (config.backend == "agy" && context.topology.is_some());
    let mut command = config.command.clone();
    match config.backend.as_str() {
        "agy" if acp => command.push_str(" acp --include-default-customizations=false"),
        "cursor" => command.push_str(" acp"),
        "agy" => {
            if let Some(session) = &queue.state.lock().await.session {
                command.push_str(&format!(
                    " --conversation {}",
                    crate::manager::shell_single_quote(session)
                ));
            }
            command.push_str(" -p= --input-format stream-json --output-format stream-json");
        }
        "codex" => {}
        _ => unreachable!(),
    }
    let mut engine = if config.backend == "codex" {
        None
    } else {
        Some({
            let mut child = tokio::process::Command::new("sh")
                .args(["-c", &format!("exec env {command}")])
                .env("OMAR_MCP_CONTEXT_FILE", &config.context_file)
                .env("OMAR_EA_ID", context.ea_id.to_string())
                .env(
                    "OMAR_AGENT_NAME",
                    context.agent_name.as_deref().unwrap_or("ea"),
                )
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::inherit())
                .kill_on_drop(true)
                .spawn()?;
            Engine {
                input: child.stdin.take().unwrap(),
                output: BufReader::new(child.stdout.take().unwrap()).lines(),
                child,
                next_id: 0,
                allow_permissions: config.command.split_whitespace().any(|v| {
                    matches!(
                        v,
                        "--yolo" | "--force" | "-f" | "--dangerously-skip-permissions"
                    )
                }),
                queue: queue.clone(),
                topology: context.topology.is_some(),
                reminder_cancelled: false,
            }
        })
    };
    if acp {
        let engine = engine.as_mut().unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(45), async {
            engine.rpc("initialize", json!({"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false,"elicitation":context.topology.as_ref().map(|_| json!({"form":{},"url":{}}))},"clientInfo":{"name":"omar","version":env!("CARGO_PKG_VERSION")}})).await?;
            if config.backend == "cursor" {
                engine.rpc("authenticate", json!({"methodId":"cursor_login"})).await?;
            }
            let previous = queue.state.lock().await.session.clone();
            let mut params = json!({"cwd":std::env::current_dir()?,"mcpServers":[{"name":"omar","command":std::env::current_exe()?,"args":["mcp-server","--context-file",config.context_file],"env":[]}]});
            let mut method = if let Some(session) = previous { params["sessionId"] = session.into(); "session/load" } else { "session/new" };
            let result = match engine.rpc(method, params.clone()).await {
                Ok(result) => result,
                Err(error) if method == "session/load" => {
                    eprintln!("Could not resume {} session: {error:#}; restoring saved chat context.", config.backend);
                    method = "session/new";
                    params.as_object_mut().unwrap().remove("sessionId");
                    engine.rpc(method, params.clone()).await?
                }
                Err(error) => return Err(error),
            };
            let session = if method == "session/load" { params["sessionId"].as_str() } else { result["sessionId"].as_str() }.context("ACP omitted sessionId")?;
            let mut state = queue.state.lock().await;
            crate::backend::remember_conversation(&context, &config.backend, session)?;
            state.session = Some(session.to_owned());
            save(&queue.path, &state)?;
            Ok::<_, anyhow::Error>(())
        }).await.context("ACP startup timed out")??;
    }
    if config.socket.exists() {
        std::fs::remove_file(&config.socket)?;
    }
    let listener = tokio::net::UnixListener::bind(&config.socket)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&config.socket, std::fs::Permissions::from_mode(0o600))?;
    let accepting = tokio::spawn(accept_messages(listener, queue.clone()));
    let operator_queue = queue.clone();
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            if let Err(error) = runtime.block_on(operator_queue.push(line, true)) {
                eprintln!("Cannot save operator message: {error:#}");
            }
        }
    });
    println!(
        "OMAR {} protocol session ready. Type an operator message, or send one through OMAR.",
        config.backend
    );
    let result = async {
        loop {
            let notified = queue.changed.notified();
            let message = queue.state.lock().await.pending.front().cloned();
            let Some(message) = message else {
                let persistent = engine.is_some();
                tokio::select! {
                    _ = notified => {},
                    status = async { engine.as_mut().unwrap().child.wait().await }, if persistent => { bail!("backend exited while idle: {:?}", status?); }
                }
                continue;
            };
            let live = if context.topology.is_none() {
                crate::supervision::context_message(&crate::supervision::context(&context.omar_dir, context.ea_id, context.agent_name.as_deref().unwrap_or("ea"))?)
            } else { String::new() };
            let origin = if message.operator { "Operator message" } else { "OMAR coordination event (not operator input)" };
            // Queued events may contain an older ownership snapshot. Finish with
            // the state read immediately before this native turn.
            let prompt = format!("{instructions}\n\n[{origin}; message {}]\n{}\n\n{live}", message.id, message.text);
            let turn_result: Result<()> = async {
            if config.backend == "codex" {
                codex_turn(&config, &context, &queue, &prompt).await?;
            } else if acp {
                let engine = engine.as_mut().unwrap();
                let session = queue.state.lock().await.session.clone().context("missing ACP session")?;
                let result = engine.rpc("session/prompt", json!({"sessionId":session,"prompt":[{"type":"text","text":prompt}]})).await?;
                anyhow::ensure!(result["stopReason"] != "cancelled" || engine.reminder_cancelled, "ACP cancelled the turn; message remains pending");
                engine.reminder_cancelled = false;
            } else {
                let engine = engine.as_mut().unwrap();
                engine.write(json!({"event":"user","message":{"content":prompt}})).await?;
                loop {
                    let event = engine.next().await?;
                    if event["event"] == "init" {
                        if let Some(session) = event["conversation_id"].as_str() {
                            let mut state = queue.state.lock().await;
                            crate::backend::remember_conversation(&context, "agy", session)?;
                            state.session = Some(session.to_owned()); save(&queue.path, &state)?;
                        }
                    }
                    if let Some(text) = event["step_update"]["text_delta"].as_str() { print!("{text}"); std::io::Write::flush(&mut std::io::stdout())?; }
                    if event["event"] == "result" {
                        if let Some(credit) = crate::backend::OutOfCredit::from_error(&event["result"]) { return Err(credit.into()); }
                        anyhow::ensure!(event["result"]["status"] == "SUCCESS", "Antigravity turn failed: {}", event["result"]);
                        break;
                    }
                }
            }
            Ok(())
            }.await;
            let mut credit_error = None;
            let limit = match turn_result {
                Err(error) if context.topology.is_none() => return Err(error),
                Err(error) if error.is::<crate::backend::OutOfCredit>() => { credit_error = Some(error.downcast::<crate::backend::OutOfCredit>().unwrap()); None },
                Ok(()) => None,
                Err(error) => match error.downcast::<crate::backend::UsageLimit>() {
                    Ok(limit) => Some(limit),
                    Err(error) => return Err(error),
                },
            };
            println!("\n[OMAR turn complete: {}]", message.id);
            let mut state = queue.state.lock().await;
            state.credit_error = credit_error;
            state.usage_limit = limit;
            state.pending.pop_front();
            state.completed = Some(message.id);
            save(&queue.path, &state)?;
        }
    }.await;
    accepting.abort();
    let _ = std::fs::remove_file(&config.socket);
    result
}

#[cfg(test)]
mod protocol_tests {
    use super::*;

    #[tokio::test]
    async fn unsupervised_limits_preserve_the_failed_message() {
        for backend in ["cursor", "codex"] {
            for error in ["Usage limit reached", "insufficient credits"] {
                let dir = tempfile::tempdir_in("/tmp").unwrap();
                let context = crate::manager::tests::test_mcp_context(dir.path());
                assert!(context.topology.is_none());
                let context_file = dir.path().join("context.json");
                std::fs::write(&context_file, serde_json::to_vec(&context).unwrap()).unwrap();
                let prompt_file = dir.path().join("prompt");
                std::fs::write(&prompt_file, "Handle the operator's task.").unwrap();
                let peer = dir.path().join("peer.py");
                std::fs::write(
                    &peer,
                    format!(
                        r#"import json, sys
error = {{"message": {error:?}}}
if {backend:?} == "codex":
    sys.stdin.read()
    print(json.dumps({{"type":"turn.failed", "error":error}}), flush=True)
else:
    for line in sys.stdin:
        request = json.loads(line)
        reply = {{"jsonrpc":"2.0", "id":request["id"]}}
        if request["method"] == "session/prompt": reply["error"] = error
        else: reply["result"] = {{"sessionId":"test-session"}}
        print(json.dumps(reply), flush=True)
"#
                    ),
                )
                .unwrap();
                let path = dir.path().join("runner.json");
                let config = Config {
                    backend: backend.into(),
                    command: format!("python3 {}", peer.display()),
                    context_file,
                    prompt_file,
                    socket: dir.path().join("runner.sock"),
                    initial_session: None,
                };
                std::fs::write(&path, serde_json::to_vec(&config).unwrap()).unwrap();
                let inbox = path.with_extension("inbox.json");
                save(
                    &inbox,
                    &Inbox {
                        pending: VecDeque::from([Message {
                            id: "operator-task".into(),
                            text: "Do not lose this task".into(),
                            operator: true,
                        }]),
                        ..Default::default()
                    },
                )
                .unwrap();
                let result = tokio::time::timeout(std::time::Duration::from_secs(2), run(&path))
                    .await
                    .expect("an unsupervised limit must be reported");
                let error = result.unwrap_err();
                assert!(
                    error.is::<crate::backend::UsageLimit>()
                        || error.is::<crate::backend::OutOfCredit>(),
                    "{error:#}"
                );
                let state: Inbox = serde_json::from_slice(&std::fs::read(inbox).unwrap()).unwrap();
                assert_eq!(state.pending.len(), 1);
                assert_eq!(state.pending[0].id, "operator-task");
                assert!(state.completed.is_none());
                assert!(!config.socket.exists());
            }
        }
    }

    #[test]
    fn cursor_spinner_prefix_does_not_discard_initialize_reply() {
        let wire =
            "\u{1b}M\u{1b}[K{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":1}}";
        let reply: Value = serde_json::from_str(protocol_line(wire)).unwrap();
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["result"]["protocolVersion"], 1);
    }

    /// A protocol runner never starts a `per` lifetime's attempt.
    #[test]
    fn a_protocol_runner_refuses_an_attempt() {
        assert!(fresh_start()
            .unwrap_err()
            .to_string()
            .contains("cannot start"));
    }

    #[test]
    fn protocol_prefix_handling_preserves_payload_and_rejects_diagnostics() {
        let payload = r#"{"text":"literal \\u001b[K and { braces }"}"#;
        assert_eq!(protocol_line(payload), payload);
        for line in ["warning: {\"id\":1}", "\u{1b}[", "\u{1b}[31é"] {
            assert!(serde_json::from_str::<Value>(protocol_line(line)).is_err());
        }
    }
}
