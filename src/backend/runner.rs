//! OMAR's protocol runner: an agent whose backend OMAR drives through that
//! backend's own machine protocol, never through its terminal UI. A CLI
//! update that repaints a screen cannot break it.
//!
//! The runner owns a durable inbox (a unix socket OMAR delivers to, plus the
//! pane's stdin for an operator who attaches) and runs one backend turn at a
//! time through a [`Driver`]: one per backend, each in its own module. What it
//! prints is the pane's transcript.
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, Notify};

use super::driver::{self, Driver};

#[derive(Serialize, Deserialize)]
pub struct Config {
    pub backend: String,
    pub command: String,
    pub context_file: PathBuf,
    pub prompt_file: PathBuf,
    pub socket: PathBuf,
    #[serde(default)]
    pub initial_session: Option<String>,
    /// The agent's event log (`backend::events`). When absent the runner keeps
    /// it under its tmux session's name.
    #[serde(default)]
    pub events: Option<PathBuf>,
    /// The inbox an assistant's launches share, so one started again takes up
    /// what the last had accepted (`Inbox::take_up`). Anyone else's runner
    /// keeps its own, beside this config.
    #[serde(default)]
    pub inbox: Option<PathBuf>,
}

/// The agent's event log, shared by the runner and the turn in progress.
pub(crate) type Events = Arc<std::sync::Mutex<crate::backend::events::Log>>;

/// What the operator asks of a turn in progress, through the inbox socket.
/// The runner hands each to the [`Driver`] method of the same name between
/// the backend's events, and sends the outcome to `reply`.
#[derive(Debug)]
pub(crate) enum Control {
    /// A message to inject into the running turn ([`Driver::steer`]).
    Steer {
        id: String,
        text: String,
        reply: Reply,
    },
    /// Stop the turn ([`Driver::interrupt`]).
    Interrupt { reply: Reply },
    /// Answer an approval the backend asked for ([`Driver::answer_approval`]).
    Approve {
        id: String,
        allow: bool,
        reply: Reply,
    },
}

/// Where a control's outcome goes: `Err` when the backend cannot do it
/// ([`driver::Unsupported`]). Dropped unanswered when the turn ended
/// first, or failed.
pub(crate) type Reply = tokio::sync::oneshot::Sender<std::result::Result<(), &'static str>>;

#[cfg(test)]
impl Control {
    /// A control whose outcome nobody reads.
    pub(crate) fn steer(id: &str, text: &str) -> Self {
        Control::Steer {
            id: id.into(),
            text: text.into(),
            reply: tokio::sync::oneshot::channel().0,
        }
    }
    pub(crate) fn interrupt() -> Self {
        Control::Interrupt {
            reply: tokio::sync::oneshot::channel().0,
        }
    }
    pub(crate) fn approve(id: &str, allow: bool) -> Self {
        Control::Approve {
            id: id.into(),
            allow,
            reply: tokio::sync::oneshot::channel().0,
        }
    }
}

/// What a turn has besides its prompt: where its events go, and the
/// operator's controls while it runs.
pub(crate) struct TurnIo {
    pub(crate) events: Events,
    pub(crate) control: tokio::sync::mpsc::UnboundedReceiver<Control>,
    /// The tmux session the runner runs in, when it does: an approval the
    /// backend waits on marks it blocked, as a prompt on a terminal UI's
    /// screen does, so Mission Control's alert names it.
    pub(crate) session: Option<String>,
    /// Approvals asked and not yet answered.
    pub(crate) asked: std::collections::BTreeMap<String, String>,
    /// Where each turn's usage goes in the home's ledger (`crate::usage`).
    pub(crate) usage: Option<crate::usage::Source>,
    /// The turn's usage so far, once its backend reported any.
    pub(crate) running: Option<crate::usage::Running>,
    /// The last whole message of the turn: at its end, the agent's reply.
    pub(crate) reply: Option<String>,
    workflow: bool,
    /// Texts begun since the last tool call, and those begun before it.
    begun: Vec<String>,
    drafts: Vec<String>,
    answer_asked: bool,
    /// The backend's usage limits, and when the agent must wrap up.
    pub(crate) limits: Option<crate::limits::Watch>,
}

impl TurnIo {
    pub(crate) fn emit(&mut self, event: crate::backend::events::Event) {
        use crate::backend::events::Event;
        match &event {
            Event::ApprovalRequest { id, tool, .. } => {
                self.asked.insert(
                    id.clone(),
                    format!("{tool} asks for approval; answer it in Mission Control"),
                );
                self.mark_blocked();
            }
            Event::ApprovalResolution { id, .. } => {
                self.asked.remove(id);
                self.mark_blocked();
            }
            Event::Usage { .. } => self.record_usage(&event, true),
            Event::UsageSoFar(usage) => return self.record_usage(usage, false),
            Event::User { text, origin, .. } => {
                // A steer joins the current turn. Other messages start a new one.
                self.answer_asked = text.ends_with(crate::mcp::ANSWER_ASK)
                    || (origin == "steer" && self.answer_asked);
            }
            Event::Message {
                id, delta: true, ..
            } if self.workflow => {
                if !self.begun.contains(id) {
                    self.begun.push(id.clone());
                }
            }
            Event::Message {
                id,
                text,
                delta: false,
            } if !self.drafts.contains(id) => self.reply = Some(text.clone()),
            // A task needs a reply after its last tool. OpenCode can report the
            // text before it only after its result. Chat keeps it.
            Event::ToolCall { .. } if self.workflow => {
                self.reply = None;
                self.drafts.append(&mut self.begun);
            }
            Event::Limits { windows } => {
                if let Some(watch) = &mut self.limits {
                    watch.saw(windows, crate::backend::spool::now_secs());
                }
                return;
            }
            _ => {}
        }
        if let Ok(mut log) = self.events.lock() {
            log.push(event);
        }
    }
    /// Count `usage` for the turn: its last word, or what it used so far.
    fn record_usage(&mut self, usage: &crate::backend::events::Event, ended: bool) {
        use crate::usage::Running;
        let Some(source) = &self.usage else {
            return;
        };
        let Some(record) = source.record(usage, crate::backend::spool::now_secs()) else {
            return;
        };
        let recorded = match (self.running.take(), ended) {
            (Some(running), true) => running.finish(&source.omar_dir, &record),
            (None, true) => crate::usage::append(&source.omar_dir, &record),
            (running, false) => running
                .map_or_else(|| Running::start(&source.omar_dir), Ok)
                .and_then(|running| self.running.insert(running).update(&record)),
        };
        if let Err(error) = recorded {
            eprintln!("omar: could not record usage: {error:#}");
        }
    }
    fn mark_blocked(&self) {
        let excerpt = self.asked.values().next().map(String::as_str);
        // The first is what `PromptWatch` goes by: it clears a record of the
        // second that nothing stands behind.
        self.mark(crate::tmux::APPROVAL_VAR, excerpt);
        self.mark(crate::tmux::BLOCKED_PROMPT_VAR, excerpt);
    }
    /// Tell every OMAR process whether a turn runs (`TmuxClient::in_turn`).
    pub(crate) fn mark_turn(&self, running: bool) {
        let pid = std::process::id().to_string();
        self.mark(
            crate::tmux::TURN_VAR,
            Some(if running { &pid } else { "idle" }),
        );
    }
    /// Set, or with no `value` clear, an option of the runner's tmux session.
    fn mark(&self, option: &str, value: Option<&str>) {
        let Some(session) = &self.session else {
            return;
        };
        let _ = crate::tmux::tmux_command()
            .arg("set-option")
            .args(value.is_none().then_some("-u"))
            // With its colon: tmux 3.6 finds no session `=name` to set.
            .args(["-t", &format!("={session}:"), option])
            .args(value)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    /// Record every approval still waiting as cancelled: its turn ended or
    /// was interrupted, so nobody can answer it now.
    fn cancel_approvals(&mut self) {
        for id in std::mem::take(&mut self.asked).into_keys() {
            self.emit(crate::backend::events::Event::resolution(
                id,
                false,
                "cancelled",
            ));
        }
    }
    /// The turn ended because the operator interrupted it.
    pub(crate) fn interrupted(&mut self) {
        println!("[interrupted]");
        self.reply = None;
        self.emit(crate::backend::events::Event::status(
            "idle",
            Some("interrupted".into()),
        ));
    }
    pub(crate) fn emit_all(&mut self, events: Vec<crate::backend::events::Event>) {
        for event in events {
            self.emit(event);
        }
    }
    /// A turn's io for a test: a log in its own directory, and the sender of
    /// its controls.
    #[cfg(test)]
    pub(crate) fn test() -> (
        Self,
        tokio::sync::mpsc::UnboundedSender<Control>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let log = crate::backend::events::Log::open(&dir.path().join("events.jsonl")).unwrap();
        let (sender, control) = tokio::sync::mpsc::unbounded_channel();
        (
            TurnIo {
                events: Arc::new(std::sync::Mutex::new(log)),
                control,
                session: None,
                asked: Default::default(),
                usage: None,
                running: None,
                reply: None,
                workflow: false,
                begun: Vec::new(),
                drafts: Vec::new(),
                answer_asked: false,
                limits: None,
            },
            sender,
            dir,
        )
    }
    /// What a test turn recorded.
    #[cfg(test)]
    pub(crate) fn recorded(&self) -> Vec<crate::backend::events::Event> {
        let log = self.events.lock().unwrap();
        let path = log.path().to_owned();
        drop(log);
        self.events.lock().unwrap().flush();
        crate::backend::events::read_all(&path)
            .into_iter()
            .map(|r| r.event)
            .collect()
    }
    /// The next control, or never: for a `select!` beside the backend's
    /// next event.
    pub(crate) async fn control(&mut self) -> Control {
        match self.control.recv().await {
            Some(control) => control,
            None => std::future::pending().await,
        }
    }
}
#[derive(Clone, Serialize, Deserialize)]
struct Message {
    id: String,
    text: String,
    operator: bool,
    /// Turns begun on it; it leaves the inbox when one completes.
    #[serde(default)]
    tries: u32,
    /// When the last of them began, in milliseconds like the chat's messages.
    #[serde(default)]
    began: u64,
    /// The operator's messages its turn took in midway, and when.
    #[serde(default)]
    joined: Vec<(String, u64)>,
}

/// How many launches try an event whose turn was cut short: one that brings
/// the assistant down would otherwise do so at every launch.
const EVENT_TRIES: u32 = 3;

#[derive(Default, Serialize, Deserialize)]
pub(super) struct Inbox {
    session: Option<String>,
    pending: VecDeque<Message>,
    /// The config of the launch that last ran it, when launches share it.
    #[serde(default)]
    launch: Option<PathBuf>,
    /// The saved chat, for the first of the operator's messages to be run
    /// (`give_history`).
    #[serde(default)]
    history: Option<String>,
}

/// What a launch finds in the inbox it takes up.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Left {
    /// The first of the operator's messages still waiting for a turn.
    pub(crate) waiting: Option<String>,
    /// The operator's messages whose turn was cut short, and when it took
    /// each.
    pub(crate) cut_short: Vec<(String, u64)>,
    /// Events not tried again.
    pub(crate) given_up: Vec<String>,
}

impl Inbox {
    /// Make a new launch's inbox of the last one's: what waited stays, in
    /// order. Of the message whose turn was cut short, the operator's is not
    /// run again: they are told that turn ended, and it may have acted
    /// already. An event is, saying so, since losing a reminder is worse than
    /// checking twice.
    fn take_up(&mut self) -> Left {
        let mut left = Left::default();
        self.pending.retain_mut(|message| {
            let keep = message.tries == 0 || !message.operator && message.tries < EVENT_TRIES;
            if !keep && message.operator {
                left.cut_short.push((message.text.clone(), message.began));
            } else if !keep {
                left.given_up.push(message.text.clone());
            }
            left.cut_short.append(&mut message.joined);
            keep
        });
        let waiting = self.pending.iter().find(|message| message.operator);
        left.waiting = waiting.map(|message| message.text.clone());
        left
    }
}

/// What an assistant's next launch will find in its inbox at `path`.
pub(crate) fn left_waiting(path: &Path) -> Left {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Inbox>(&bytes).ok())
        .map(|mut inbox| inbox.take_up())
        .unwrap_or_default()
}

/// Leave the saved chat in the inbox at `path` for the next launch, whose
/// conversation may lack it.
pub(crate) fn give_history(path: &Path, history: String) -> Result<()> {
    let _lock = lock(path)?;
    let mut inbox: Inbox = serde_json::from_slice(&std::fs::read(path)?)?;
    inbox.history = Some(history);
    save(path, &inbox)
}
pub(super) struct Queue {
    pub(super) path: PathBuf,
    pub(super) state: Mutex<Inbox>,
    pub(super) changed: Notify,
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
    pub(super) async fn push(&self, text: String, operator: bool) -> Result<String> {
        let mut state = self.state.lock().await;
        // A scheduled event can be retried while a long turn is still using it.
        if !operator {
            if let Some(existing) = state.pending.iter().find(|m| !m.operator && m.text == text) {
                return Ok(existing.id.clone());
            }
        }
        let id = uuid::Uuid::new_v4().to_string();
        state.pending.push_back(Message {
            id: id.clone(),
            text,
            operator,
            tries: 0,
            began: 0,
            joined: Vec::new(),
        });
        if let Err(error) = save(&self.path, &state) {
            state.pending.pop_back();
            return Err(error);
        }
        self.changed.notify_one();
        Ok(id)
    }

    /// The turn on message `running` took in the operator's `text`, and is
    /// lost with it. A turn that ended meanwhile had it.
    async fn join(&self, running: &str, text: &str, since: u64) -> Result<()> {
        let mut state = self.state.lock().await;
        let Some(message) = state.pending.iter_mut().find(|m| m.id == running) else {
            return Ok(());
        };
        message.joined.push((text.to_owned(), since));
        save(&self.path, &state)
    }
}

/// A backend process that speaks newline-delimited JSON on stdin/stdout.
pub(crate) struct Engine {
    pub(super) child: tokio::process::Child,
    pub(super) input: tokio::process::ChildStdin,
    pub(super) output: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    pub(super) next_id: u64,
    pub(super) allow_permissions: bool,
}

/// Start `command` the way every runner launches its backend: through `env`,
/// so a line may lead with assignments, with the agent's OMAR identity in its
/// environment.
pub(crate) fn spawn(
    command: &str,
    config: &Config,
    context: &crate::manager::McpLaunchContext,
) -> Result<tokio::process::Child> {
    let mut shell = tokio::process::Command::new("sh");
    crate::tmux::hide(shell.as_std_mut());
    Ok(shell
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
        .spawn()?)
}

/// How many times a runner starts a backend server that exits before it
/// answers.
const START_TRIES: u32 = 3;

/// What one try of `start_server` got: the server, answering, or the reason
/// it exited before it answered.
pub(crate) enum Started<T> {
    Up(T),
    Exited(anyhow::Error),
}

/// Start a backend's server with `start`, and start it again when it exits
/// before it answers, up to `START_TRIES` times: servers started together on
/// a data directory no one has used yet race to set it up, and the losers
/// exit at once (codex's state database, opencode's data dir). Codex has
/// answered once it has looked its account up, which can time out. Any other
/// error from `start` ends the launch.
pub(crate) async fn start_server<T>(
    name: &str,
    mut start: impl AsyncFnMut() -> Result<Started<T>>,
) -> Result<T> {
    let mut tries = 1;
    loop {
        match start().await? {
            Started::Up(server) => return Ok(server),
            Started::Exited(error) if tries < START_TRIES => {
                eprintln!("[{name}] {error:#}; starting it again");
                tries += 1;
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
            }
            Started::Exited(error) => return Err(error),
        }
    }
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
    pub(crate) fn start(
        command: &str,
        config: &Config,
        context: &crate::manager::McpLaunchContext,
    ) -> Result<Self> {
        let mut child = spawn(command, config, context)?;
        Ok(Engine {
            input: child.stdin.take().context("backend stdin")?,
            output: BufReader::new(child.stdout.take().context("backend stdout")?).lines(),
            child,
            next_id: 0,
            allow_permissions: super::acp::allows_everything(&config.command),
        })
    }
    pub(super) async fn write(&mut self, value: Value) -> Result<()> {
        self.input
            .write_all(format!("{value}\n").as_bytes())
            .await?;
        self.input.flush().await?;
        Ok(())
    }
    pub(super) async fn next(&mut self) -> Result<Value> {
        loop {
            let line = self
                .output
                .next_line()
                .await?
                .context("backend protocol exited")?;
            match serde_json::from_str(protocol_line(&line)) {
                Ok(value) => return Ok(value),
                Err(_) => eprintln!("[backend] {line}"),
            }
        }
    }
    pub(super) async fn rpc(&mut self, method: &str, params: Value) -> Result<Value> {
        self.rpc_with_trace(method, params, None).await
    }

    pub(super) async fn rpc_with_trace(
        &mut self,
        method: &str,
        params: Value,
        mut trace: Option<&mut crate::trace::ProviderTurn>,
    ) -> Result<Value> {
        self.next_id += 1;
        let id = self.next_id;
        self.write(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}))
            .await?;
        loop {
            let msg = self.next().await?;
            if msg["method"] == "session/update" {
                let update = &msg["params"]["update"];
                if matches!(
                    update["sessionUpdate"].as_str(),
                    Some("tool_call" | "tool_call_update")
                ) {
                    if let Some(turn) = trace.as_deref_mut() {
                        turn.tool(
                            &update["toolCallId"],
                            update["kind"].as_str().unwrap_or("tool"),
                            update["status"].as_str().unwrap_or("pending"),
                        );
                    }
                }
            }
            if msg["id"] == id && msg.get("method").is_none() {
                if let Some(error) = msg.get("error") {
                    bail!("{method}: {error}");
                }
                return Ok(msg["result"].clone());
            }
            if msg["method"] == "session/request_permission" {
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

/// What the inbox socket reaches: the queue, and the turn in progress.
struct Inlet {
    queue: Arc<Queue>,
    control: tokio::sync::mpsc::UnboundedSender<Control>,
    /// Whether a turn runs. The runner clears it and drops the controls
    /// still unread under this lock, so a control sent while it is set is
    /// either answered or dropped: never left waiting for the next turn.
    busy: std::sync::Mutex<bool>,
}

impl Inlet {
    /// Hand `control` to the running turn and wait for its outcome: `None`
    /// when no turn runs or the turn ended first.
    async fn to_turn(
        &self,
        control: impl FnOnce(Reply) -> Control,
    ) -> Result<Option<std::result::Result<(), &'static str>>> {
        let (reply, outcome) = tokio::sync::oneshot::channel();
        {
            let busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
            if !*busy {
                return Ok(None);
            }
            self.control.send(control(reply))?;
        }
        Ok(outcome.await.ok())
    }

    /// Handle one request on the inbox socket:
    /// - `{"text"}`: an OMAR event, queued;
    /// - `{"text", "operator": true}`: the operator's message, steered into
    ///   the running turn, else queued; a backend that cannot steer says why
    ///   (`unsupported`);
    /// - `{"interrupt": true}`: stop the running turn;
    /// - `{"approval": id, "decision": "allow"|"deny"}`: answer an approval.
    async fn handle(&self, request: &Value) -> Result<Value> {
        if request["interrupt"] == true {
            return match self.to_turn(|reply| Control::Interrupt { reply }).await? {
                Some(Ok(())) => Ok(json!({"interrupted": true})),
                Some(Err(why)) => bail!("{why}"),
                None => bail!("the agent is idle"),
            };
        }
        if let Some(id) = request["approval"].as_str() {
            let allow = match request["decision"].as_str() {
                Some("allow") => true,
                Some("deny") => false,
                _ => bail!("decision must be allow or deny"),
            };
            let control = |reply| Control::Approve {
                id: id.to_owned(),
                allow,
                reply,
            };
            return match self.to_turn(control).await? {
                Some(Ok(())) => Ok(json!({"answered": id})),
                Some(Err(why)) => bail!("{why}"),
                None => bail!("no turn is waiting on approval {id}"),
            };
        }
        let text = request["text"].as_str().context("text is required")?;
        let operator = request["operator"] == true;
        let mut unsupported = None;
        if operator {
            let id = uuid::Uuid::new_v4().to_string();
            let control = |reply| Control::Steer {
                id: id.clone(),
                text: text.to_owned(),
                reply,
            };
            let front = |state: &Inbox| state.pending.front().map(|m| m.id.clone());
            let running = front(&*self.queue.state.lock().await);
            let since = crate::chat_history::now();
            match self.to_turn(control).await? {
                Some(Ok(())) => {
                    if let Some(running) = running {
                        // The turn has it, so this is no refusal.
                        if let Err(error) = self.queue.join(&running, text, since).await {
                            eprintln!("Cannot save operator message: {error:#}");
                        }
                    }
                    return Ok(json!({"accepted": id, "steered": true}));
                }
                Some(Err(why)) => unsupported = Some(why),
                None => {}
            }
        }
        let busy = *self.busy.lock().unwrap_or_else(|e| e.into_inner());
        let id = self.queue.push(text.to_owned(), operator).await?;
        let mut reply = json!({"accepted": id, "queued": busy || unsupported.is_some()});
        if let Some(why) = unsupported {
            reply["unsupported"] = why.into();
        }
        Ok(reply)
    }
}

/// Longest request line, newline included, the inbox accepts.
pub(crate) const MAX_MESSAGE_BYTES: usize = 1_048_576;

async fn accept_messages(listener: tokio::net::UnixListener, inlet: Arc<Inlet>) -> Result<()> {
    loop {
        let (stream, _) = listener.accept().await?;
        let inlet = inlet.clone();
        tokio::spawn(async move {
            let mut stream = BufReader::new(stream);
            let reply: Result<Value> = async {
                let mut line = String::new();
                tokio::time::timeout(
                    std::time::Duration::from_secs(5),
                    (&mut stream)
                        .take(MAX_MESSAGE_BYTES as u64 + 1)
                        .read_line(&mut line),
                )
                .await??;
                anyhow::ensure!(
                    line.len() <= MAX_MESSAGE_BYTES && line.ends_with('\n'),
                    "invalid or oversized message"
                );
                let request: Value = serde_json::from_str(&line)?;
                inlet.handle(&request).await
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

/// Where the runner records the native conversation it holds, for OMAR to
/// read back (`managed::conversation_id`): next to the socket.
pub(crate) fn session_file(socket: &Path) -> PathBuf {
    socket.with_extension("session")
}

/// The native conversation a runner holds: kept in the inbox, so a restarted
/// runner resumes it, and beside the socket, so OMAR can see which one it is
/// before it delivers anything.
pub(crate) struct Sessions<'a> {
    pub(super) queue: &'a Queue,
    pub(super) context: &'a crate::manager::McpLaunchContext,
    pub(super) backend: &'a str,
    pub(super) file: PathBuf,
}

impl Sessions<'_> {
    pub(crate) async fn current(&self) -> Option<String> {
        self.queue.state.lock().await.session.clone()
    }
    pub(crate) async fn record(&self, session: &str) -> Result<()> {
        let mut state = self.queue.state.lock().await;
        crate::backend::remember_conversation(self.context, self.backend, session)?;
        state.session = Some(session.to_owned());
        save(&self.queue.path, &state)?;
        crate::manager::write_private_file(&self.file, session.as_bytes())?;
        Ok(())
    }
    /// Whether this runner serves a `per` lifetime's attempt.
    pub(crate) fn attempt(&self) -> Option<&crate::manager::TopologyAttempt> {
        self.context.topology.as_ref()?.attempt.as_ref()
    }
}

/// Run one turn to its end through `driver`, handing it each operator
/// control between the backend's events. Approvals still waiting when it
/// ends are recorded cancelled.
pub(crate) async fn turn(
    driver: &mut impl Driver,
    prompt: &str,
    sessions: &Sessions<'_>,
    mut trace: Option<&mut crate::trace::ProviderTurn>,
    io: &mut TurnIo,
) -> Result<()> {
    enum Next<E> {
        Event(E),
        Control(Control),
    }
    if let Some(watch) = &mut io.limits {
        watch.turn_started();
    }
    let outcome = async {
        driver.begin(prompt, sessions).await?;
        loop {
            let next = tokio::select! {
                event = driver.receive() => Next::Event(event?),
                control = io.control() => Next::Control(control),
            };
            match next {
                Next::Event(event) => {
                    let flow = driver
                        .handle(event, sessions, trace.as_deref_mut(), io)
                        .await?;
                    if flow.is_break() {
                        return Ok(());
                    }
                    // Near a usage limit: told as an operator's message is.
                    if let Some(text) = io.limits.as_mut().and_then(|watch| watch.wrap_up()) {
                        let steer = Control::Steer {
                            id: uuid::Uuid::new_v4().to_string(),
                            text,
                            reply: tokio::sync::oneshot::channel().0,
                        };
                        dispatch(driver, steer, io).await?;
                    }
                }
                Next::Control(control) => dispatch(driver, control, io).await?,
            }
        }
    }
    .await;
    io.cancel_approvals();
    outcome
}

/// Hand one control to `driver` and answer it. `Unsupported` goes back to
/// the caller (a message then waits for the next turn); any other error
/// fails the turn.
async fn dispatch(driver: &mut impl Driver, control: Control, io: &mut TurnIo) -> Result<()> {
    use crate::backend::events::Event;
    use driver::{MidTurn, Support};
    let declared = driver.capabilities();
    // What the declaration says this control gets, for the check below.
    let refused = match &control {
        Control::Steer { .. } => !matches!(declared.mid_turn, MidTurn::Steer(_)),
        Control::Interrupt { .. } => matches!(declared.interrupt, Support::No(_)),
        Control::Approve { .. } => matches!(declared.approvals, Support::No(_)),
    };
    let (outcome, reply) = match control {
        Control::Steer { id, text, reply } => {
            let outcome = driver.steer(&text).await;
            if outcome.is_ok() {
                io.emit(Event::User {
                    id,
                    text,
                    origin: "steer".into(),
                });
            }
            (outcome, reply)
        }
        Control::Interrupt { reply } => {
            let outcome = driver.interrupt().await;
            if outcome.is_ok() {
                io.cancel_approvals();
            }
            (outcome, reply)
        }
        Control::Approve { id, allow, reply } => {
            let outcome = driver.answer_approval(&id, allow).await;
            if matches!(outcome, Ok(true)) {
                io.emit(Event::ApprovalResolution {
                    id,
                    decision: if allow { "allow" } else { "deny" }.into(),
                    by: "operator".into(),
                });
            }
            (outcome.map(drop), reply)
        }
    };
    // A driver's method and its declaration must agree.
    debug_assert_eq!(
        outcome
            .as_ref()
            .err()
            .is_some_and(|error| error.is::<driver::Unsupported>()),
        refused,
        "{}: a control's outcome contradicts the declared capabilities",
        declared.backend
    );
    match outcome {
        Ok(()) => {
            let _ = reply.send(Ok(()));
            Ok(())
        }
        Err(error) => match error.downcast::<driver::Unsupported>() {
            Ok(driver::Unsupported(why)) => {
                let _ = reply.send(Err(why));
                Ok(())
            }
            Err(error) => Err(error),
        },
    }
}

/// How long a runner waits for the last one on its inbox to exit.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// An OS lock prevents two runners from replaying the same inbox/session.
/// Held until the file returned is dropped.
fn lock(inbox: &Path) -> Result<std::fs::File> {
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(inbox.with_extension("lock"))?;
    // The runner this one replaces may still be exiting.
    let deadline = std::time::Instant::now() + LOCK_WAIT;
    while let Err(error) = lock.try_lock() {
        if std::time::Instant::now() >= deadline {
            return Err(error).context("protocol session already running");
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    Ok(lock)
}

pub async fn run(path: &Path) -> Result<()> {
    let config: Config = serde_json::from_slice(&std::fs::read(path)?)?;
    anyhow::ensure!(
        matches!(
            config.backend.as_str(),
            "cursor" | "agy" | "codex" | "claude" | "opencode" | "pi"
        ),
        "unsupported protocol backend"
    );
    let context: crate::manager::McpLaunchContext =
        serde_json::from_slice(&std::fs::read(&config.context_file)?)?;
    let inbox_path = config
        .inbox
        .clone()
        .unwrap_or_else(|| path.with_extension("inbox.json"));
    let _lock = lock(&inbox_path)?;
    let mut inbox: Inbox = match std::fs::read(&inbox_path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("invalid protocol inbox; preserved")?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Inbox {
            session: config.initial_session.clone(),
            ..Default::default()
        },
        Err(e) => return Err(e.into()),
    };
    if config.inbox.is_some() && inbox.launch.as_deref() != Some(path) {
        for event in inbox.take_up().given_up {
            eprintln!("Gave up on an event after {EVENT_TRIES} tries: {event}");
        }
        // The last launch may have run another backend, or conversation.
        inbox.session = config.initial_session.clone();
        inbox.launch = Some(path.to_owned());
        // One rename: a crash leaves the old inbox or the new, whole.
        save(&inbox_path, &inbox)?;
    }
    let queue = Arc::new(Queue {
        path: inbox_path,
        state: Mutex::new(inbox),
        changed: Notify::new(),
    });
    let sessions = Sessions {
        queue: &queue,
        context: &context,
        backend: &config.backend,
        file: session_file(&config.socket),
    };
    match config.backend.as_str() {
        "claude" => {
            let mut driver =
                super::claude::driver::Claude::start(&config, &context, &sessions).await?;
            serve(&mut driver, &config, &context, &queue, &sessions).await
        }
        "opencode" => {
            let mut driver =
                super::opencode::driver::Opencode::start(&config, &context, &sessions).await?;
            serve(&mut driver, &config, &context, &queue, &sessions).await
        }
        "pi" => {
            let mut driver = super::pi::driver::Pi::start(&config, &context, &sessions).await?;
            serve(&mut driver, &config, &context, &queue, &sessions).await
        }
        "codex" if super::codex::driver::is_app_server(&config.command) => {
            let mut driver =
                super::codex::driver::Codex::start(&config, &context, &sessions).await?;
            serve(&mut driver, &config, &context, &queue, &sessions).await
        }
        // Antigravity speaks ACP too (`agy acp`).
        "cursor" | "agy" => {
            let mut driver = super::acp::Acp::start(&config, &context, &sessions).await?;
            serve(&mut driver, &config, &context, &queue, &sessions).await
        }
        _ => {
            let mut driver = super::codex::exec::CodexExec::start(&config, &context, &sessions)?;
            serve(&mut driver, &config, &context, &queue, &sessions).await
        }
    }
}

/// A protocol runner of a backend that cannot open a new conversation never
/// starts a `per` lifetime's attempt: its driver's `start` calls this.
pub(crate) fn fresh_start() -> Result<()> {
    bail!("a protocol runner cannot start a fresh conversation for a `per` lifetime")
}

/// Where this agent's events go: the config's path, else the log named for
/// the tmux session the runner runs in (the name Mission Control knows it by).
fn events_path(
    config: &Config,
    context: &crate::manager::McpLaunchContext,
) -> (PathBuf, Option<String>) {
    let pane_session = std::env::var("TMUX_PANE").ok().and_then(|pane| {
        let output = crate::tmux::tmux_command()
            .args(["display-message", "-p", "-t", &pane, "#S"])
            .stderr(Stdio::null())
            .output()
            .ok()?;
        let name = String::from_utf8(output.stdout).ok()?.trim().to_owned();
        (output.status.success() && !name.is_empty()).then_some(name)
    });
    if let Some(path) = &config.events {
        return (path.clone(), pane_session);
    }
    let session = pane_session
        .clone()
        .unwrap_or_else(|| match &context.agent_name {
            Some(name) => format!(
                "{}{}",
                crate::ea::ea_prefix(context.ea_id, &context.session_prefix),
                crate::tmux::flatten_agent_name(name)
            ),
            None => crate::ea::ea_manager_session(context.ea_id, &context.session_prefix),
        });
    (
        crate::backend::events::log_path(&context.omar_dir, &session),
        pane_session,
    )
}

/// Precedes a message whose earlier turn was cut short.
const CUT_SHORT: &str = "[You stopped while handling this message and were restarted. Check what is already done before acting on it.]\n";

/// How many refused replies in a row go straight back to the agent. After
/// that its task waits for the runtime, which retries an unanswered one.
const REPLY_RETRIES: u32 = 3;

/// Open the inbox and run its messages through `driver`, one turn at a time,
/// until the backend exits or a turn fails.
async fn serve(
    driver: &mut impl Driver,
    config: &Config,
    context: &crate::manager::McpLaunchContext,
    queue: &Arc<Queue>,
    sessions: &Sessions<'_>,
) -> Result<()> {
    use crate::backend::events::Event;
    let instructions = std::fs::read_to_string(&config.prompt_file)?;
    let (log, session) = events_path(config, context);
    let events: Events = Arc::new(std::sync::Mutex::new(crate::backend::events::Log::open(
        &log,
    )?));
    let (control, receiver) = tokio::sync::mpsc::unbounded_channel();
    let mut io = TurnIo {
        events,
        control: receiver,
        session,
        asked: Default::default(),
        usage: Some(crate::usage::Source::new(&config.backend, context)),
        running: None,
        reply: None,
        workflow: context.topology.is_some(),
        begun: Vec::new(),
        drafts: Vec::new(),
        answer_asked: false,
        limits: Some(crate::limits::Watch::new(&config.backend, context)),
    };
    let inlet = Arc::new(Inlet {
        queue: queue.clone(),
        control,
        busy: std::sync::Mutex::new(false),
    });
    if config.socket.exists() {
        std::fs::remove_file(&config.socket)?;
    }
    let listener = tokio::net::UnixListener::bind(&config.socket)?;
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&config.socket, std::fs::Permissions::from_mode(0o600))?;
    let accepting = tokio::spawn(accept_messages(listener, inlet.clone()));
    let operator_queue = queue.clone();
    let runtime = tokio::runtime::Handle::current();
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            // An Enter on its own is not a message.
            if line.trim().is_empty() {
                continue;
            }
            if let Err(error) = runtime.block_on(operator_queue.push(line, true)) {
                eprintln!("Cannot save operator message: {error:#}");
            }
        }
    });
    println!(
        "OMAR {} protocol session ready. Type an operator message, or send one through OMAR.",
        config.backend
    );
    io.emit(Event::status("idle", None));
    io.mark_turn(false);
    let result = async {
        let mut refused = 0;
        // The task OMAR last asked a reply for. A later turn's may finish it:
        // the agent may have asked something first, or been interrupted.
        let mut asked = None;
        loop {
            let notified = queue.changed.notified();
            let (message, history) = {
                let mut state = queue.state.lock().await;
                let mut history = None;
                if let Some(message) = state.pending.front_mut() {
                    message.tries += 1;
                    message.began = crate::chat_history::now();
                    if message.operator {
                        history = state.history.take();
                    }
                    // Saved before the backend sees it, so a launch that finds
                    // it here knows it may have been acted on.
                    save(&queue.path, &state)?;
                }
                (state.pending.front().cloned(), history.unwrap_or_default())
            };
            let Some(message) = message else {
                tokio::select! {
                    _ = notified => {},
                    status = driver.idle(&mut io) => { bail!("backend exited while idle: {:?}", status?); }
                }
                continue;
            };
            let live = if context.topology.is_none() {
                crate::supervision::reminder(&context.omar_dir, context.ea_id, context.agent_name.as_deref().unwrap_or("ea"))?.unwrap_or_default()
            } else { String::new() };
            let origin = if message.operator { "Operator message" } else { "OMAR coordination event (not operator input)" };
            // Queued events may contain an older ownership snapshot. Finish with
            // the state read immediately before this native turn.
            let preamble = if driver.instructions_at_launch() { String::new() } else { format!("{instructions}\n\n") };
            let again = if message.tries > 1 { CUT_SHORT } else { "" };
            let prompt = format!("{preamble}[{origin}; message {}]\n{again}{history}{}\n\n{live}", message.id, message.text);
            let directory = std::env::var_os("OMAR_TRACE_EVIDENCE_DIR").map(PathBuf::from);
            let mut trace = if context.topology.is_some() && !message.operator {
                crate::trace::ProviderTurn::begin(directory.as_deref(), &message.text, &config.backend)
            } else { None };
            io.emit(Event::User {
                id: message.id.clone(),
                text: message.text.clone(),
                origin: if message.operator { "operator" } else { "omar" }.into(),
            });
            io.emit(Event::status("busy", None));
            io.mark_turn(true);
            *inlet.busy.lock().unwrap_or_else(|e| e.into_inner()) = true;
            asked = crate::topology::reply_task(&message.text).or(asked);
            io.reply = None;
            (io.begun, io.drafts) = Default::default();
            let outcome = turn(driver, &prompt, sessions, trace.as_mut(), &mut io).await;
            {
                // Controls meant for a turn that ended go unanswered: their
                // callers queue the message or report the agent idle.
                let mut busy = inlet.busy.lock().unwrap_or_else(|e| e.into_inner());
                *busy = false;
                while io.control.try_recv().is_ok() {}
            }
            if let Some(turn) = trace.as_mut() { turn.finish(outcome.is_ok()); }
            if let Err(error) = &outcome {
                io.emit(Event::error(format!("{error:#}")));
                io.emit(Event::status("error", Some(format!("{error:#}"))));
            }
            outcome?;
            // The reply may finish the task. A refused one is asked for again.
            let again = match (context.topology.clone(), asked, io.reply.take()) {
                (Some(topology), Some(task), Some(reply)) => {
                    tokio::task::spawn_blocking(move || {
                        crate::topology::finish_by_reply(&topology, task, &reply)
                    })
                    .await?
                }
                // Claude Code's Stop hook has seen to it.
                (None, _, Some(reply)) if config.backend != "claude" => {
                    answer(context, reply, io.answer_asked, refused < REPLY_RETRIES).await
                }
                _ => None,
            };
            io.emit(Event::status("idle", None));
            println!("\n[OMAR turn complete: {}]", message.id);
            let mut state = queue.state.lock().await;
            state.pending.pop_front();
            match again {
                Some(text) if refused < REPLY_RETRIES => {
                    refused += 1;
                    let id = uuid::Uuid::new_v4().to_string();
                    state.pending.push_front(Message {
                        id,
                        text,
                        operator: false,
                        tries: 0,
                        began: 0,
                        joined: Vec::new(),
                    });
                }
                _ => refused = 0,
            }
            save(&queue.path, &state)?;
            // Here, not while waiting: a turn the backend starts by itself
            // then (`Driver::idle`) has marked its own.
            if state.pending.is_empty() {
                io.mark_turn(false);
            }
        }
    }.await;
    accepting.abort();
    let _ = std::fs::remove_file(&config.socket);
    let _ = std::fs::remove_file(&sessions.file);
    if let Err(error) = &result {
        eprintln!("OMAR {} protocol session ended: {error:#}", config.backend);
    }
    result
}

/// How long an answer waits for a chat that cannot be reached. The agent takes
/// no other message meanwhile.
const CHAT_WAIT: std::time::Duration = std::time::Duration::from_secs(600);

/// What the operator reads if `serve` took no answer of the agent's.
const NO_ANSWER: &str = "My answer could not be delivered. Please ask again.";

/// Give the chat the words the OMAR agent's turn ended with, its answer if it
/// sent none. While the turn is still in the inbox, which tells `serve` of it.
/// Returns what to ask the agent if `serve` refused them, or tells the operator
/// if it is not to `ask_again`.
async fn answer(
    context: &crate::manager::McpLaunchContext,
    mut words: String,
    asked: bool,
    ask_again: bool,
) -> Option<String> {
    let serve = context.serve.clone()?;
    let give_up = std::time::Instant::now() + CHAT_WAIT;
    loop {
        let (to, said) = (serve.clone(), words.clone());
        let sent =
            tokio::task::spawn_blocking(move || crate::mcp::close_turn(&to, &said, asked)).await;
        let error = sent.map_err(Into::into).and_then(|sent| sent).err()?;
        if error.root_cause().is::<std::io::Error>() {
            // `serve` may be restarting, and nobody else has the answer.
            eprintln!("The chat does not have the answer yet: {error:#}");
            if std::time::Instant::now() >= give_up {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        } else if ask_again {
            let ask = crate::mcp::ANSWER_ASK;
            return Some(format!(
                "The operator does not have your answer yet: {error:#}\n\n{ask}"
            ));
        } else if words == NO_ANSWER {
            return None;
        } else {
            words = NO_ANSWER.into();
        }
    }
}

/// A runner's surroundings for a driver's test, in `dir`: the launch
/// context, a config that runs `command`, and an empty inbox.
#[cfg(test)]
pub(crate) struct Fake {
    dir: PathBuf,
    pub(crate) context: crate::manager::McpLaunchContext,
    pub(crate) config: Config,
    queue: Queue,
}

#[cfg(test)]
impl Fake {
    pub(crate) fn new(dir: &Path, backend: &str, command: String) -> Self {
        Fake {
            dir: dir.to_owned(),
            context: serde_json::from_value(json!({
                "omar_dir": dir, "ea_id": 0, "session_prefix": "test",
                "default_command": "", "default_workdir": dir, "health_idle_warning": 0
            }))
            .unwrap(),
            config: Config {
                backend: backend.into(),
                command,
                context_file: dir.join("context"),
                prompt_file: dir.join("prompt"),
                socket: dir.join("socket"),
                initial_session: None,
                events: None,
                inbox: None,
            },
            queue: Queue {
                path: dir.join("inbox"),
                state: Mutex::new(Inbox::default()),
                changed: Notify::new(),
            },
        }
    }
    /// The config's command, started.
    pub(crate) fn engine(&self) -> Engine {
        Engine::start(&self.config.command, &self.config, &self.context).unwrap()
    }
    /// The inbox's sessions, recorded in `<dir>/session`.
    pub(crate) fn sessions(&self) -> Sessions<'_> {
        Sessions {
            queue: &self.queue,
            context: &self.context,
            backend: &self.config.backend,
            file: self.dir.join("session"),
        }
    }
}

/// `sh <script>`, as a fake backend's command.
#[cfg(test)]
pub(crate) fn sh(script: &Path) -> String {
    format!(
        "sh {}",
        crate::manager::shell_single_quote(&script.to_string_lossy())
    )
}

#[cfg(test)]
mod protocol_tests {
    use super::*;

    /// Every usage event a turn emits lands in the home's usage ledger,
    /// attributed to the agent's OMAR agent, as well as in its event log.
    #[test]
    fn a_turns_usage_lands_in_the_ledger() {
        use crate::backend::events::Event;
        let (mut io, _control, dir) = TurnIo::test();
        let context = crate::manager::McpLaunchContext {
            omar_dir: dir.path().to_path_buf(),
            ea_id: 3,
            session_prefix: "omar-agent-".into(),
            default_command: "claude".into(),
            default_workdir: "/".into(),
            health_idle_warning: 15,
            agent_name: Some("helper".into()),
            tmux_server: None,
            topology: None,
            serve: None,
        };
        io.usage = Some(crate::usage::Source::new("claude", &context));
        let usage = Event::Usage {
            model: Some("claude-haiku-5-5".into()),
            input_tokens: Some(10),
            output_tokens: Some(2),
            cache_read_tokens: None,
            cache_write_tokens: None,
            cost_usd: Some(0.01),
        };
        io.emit(Event::status("busy", None));
        io.emit(usage.clone());
        assert!(io.recorded().contains(&usage));
        let ledger = crate::usage::load(dir.path(), 0);
        assert_eq!(ledger.len(), 1);
        assert_eq!(
            (
                ledger[0].agent.as_str(),
                ledger[0].ea_id,
                ledger[0].cost_usd
            ),
            ("helper", 3, Some(0.01))
        );
    }

    /// Usage so far counts while the turn runs, is replaced by the turn's own
    /// and starts over with the next turn; the event log never holds it.
    #[test]
    fn usage_so_far_counts_until_the_turns_own_replaces_it() {
        use crate::backend::events::Event;
        let (mut io, _control, dir) = TurnIo::test();
        io.usage = Some(crate::usage::Source {
            omar_dir: dir.path().to_path_buf(),
            backend: "claude".into(),
            agent: "helper".into(),
            ea_id: 3,
            run_id: None,
            team: None,
            instance: None,
        });
        let used = |tokens| Event::Usage {
            model: None,
            input_tokens: Some(tokens),
            output_tokens: None,
            cache_read_tokens: None,
            cache_write_tokens: None,
            cost_usd: None,
        };
        let counted = || {
            let ledger = crate::usage::load(dir.path(), 0);
            ledger.iter().map(|r| r.input_tokens).collect::<Vec<_>>()
        };
        io.emit(Event::UsageSoFar(Box::new(used(10))));
        io.emit(Event::UsageSoFar(Box::new(used(25))));
        assert_eq!(counted(), [25]);
        io.emit(used(40));
        assert_eq!(counted(), [40]);
        io.emit(Event::UsageSoFar(Box::new(used(5))));
        assert_eq!(counted(), [40, 5]);
        assert_eq!(io.recorded(), [used(40)]);
        // The runner is killed mid-turn.
        drop(io);
        crate::usage::compact(dir.path(), crate::backend::spool::now_secs()).unwrap();
        assert_eq!(counted(), [40, 5]);
    }

    /// What an agent said before its operator stepped in is no answer.
    #[test]
    fn a_turns_reply_is_its_last_message_unless_the_operator_interrupted_it() {
        use crate::backend::events::Event;
        let (mut io, _control, _dir) = TurnIo::test();
        for text in ["Looking.", "{}"] {
            io.emit(Event::Message {
                id: "m".into(),
                text: text.into(),
                delta: false,
            });
        }
        assert_eq!(io.reply.as_deref(), Some("{}"));
        io.interrupted();
        assert_eq!(io.reply, None);
    }

    #[test]
    fn a_task_needs_a_reply_after_the_last_tool() {
        use crate::backend::events::Event;
        let (mut io, _control, _dir) = TurnIo::test();
        let call = Event::ToolCall {
            id: "t".into(),
            name: "read".into(),
            input: json!({}),
        };
        for workflow in [false, true] {
            io.workflow = workflow;
            let draft = (!workflow).then_some("{}");
            io.emit(Event::message("a", "{}", false));
            io.emit(call.clone());
            assert_eq!(io.reply.as_deref(), draft);
            // OpenCode may end a text only after the tool that came after it.
            io.reply = None;
            io.emit(Event::message("b", "{}", true));
            io.emit(call.clone());
            io.emit(Event::tool_result("t", "missing", None, true));
            io.emit(Event::message("b", "{}", false));
            assert_eq!(io.reply.as_deref(), draft);
            io.emit(Event::message("c", r#"{"out":1}"#, true));
            io.emit(Event::message("c", r#"{"out":1}"#, false));
            // The end of a call left open, or of a process left running.
            io.emit(Event::tool_result("t", "turn ended", None, true));
            assert_eq!(io.reply.as_deref(), Some(r#"{"out":1}"#));
        }
    }

    #[test]
    fn only_a_turn_asked_for_an_answer_decodes_json() {
        use crate::mcp::ANSWER_ASK;
        let (mut io, _control, _dir) = TurnIo::test();
        for (origin, text, asked) in [
            ("operator", ANSWER_ASK, true),
            ("steer", "one more thing", true),
            ("operator", "show literal JSON", false),
            ("steer", ANSWER_ASK, true),
            ("omar", "an event", false),
            ("omar", ANSWER_ASK, true),
        ] {
            io.emit(crate::backend::events::Event::User {
                id: "u".into(),
                text: text.into(),
                origin: origin.into(),
            });
            assert_eq!(io.answer_asked, asked);
        }
    }

    #[tokio::test]
    async fn a_reply_goes_to_the_chat() {
        use std::io::{Read, Write};
        let dir = tempfile::tempdir().unwrap();
        let chat = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut fake = Fake::new(dir.path(), "codex", String::new());
        fake.context.serve = serde_json::from_value(json!({
            "endpoint": chat.local_addr().unwrap().to_string(), "token": "t", "main": false
        }))
        .unwrap();
        let got = std::thread::spawn(move || {
            // The first time `serve` goes away without a word.
            chat.accept().unwrap().0.peek(&mut [0]).unwrap();
            let refused = "400 Bad Request";
            // It can also close cleanly after reading the request, before
            // sending a status line. Retry the same answer in both cases.
            ["", "202 Accepted", refused, refused, "202 Accepted"].map(|status| {
                let (mut stream, _) = chat.accept().unwrap();
                let (mut request, mut part) = (String::new(), [0; 1024]);
                while !request.ends_with('}') {
                    let read = stream.read(&mut part).unwrap();
                    request.push_str(std::str::from_utf8(&part[..read]).unwrap());
                }
                let answer = r#"{"error":"no `text`"}"#;
                let head = format!("HTTP/1.1 {status}\r\ncontent-length: {}", answer.len());
                if !status.is_empty() {
                    write!(stream, "{head}\r\n\r\n{answer}").unwrap();
                }
                let body = &request[request.find('{').unwrap()..];
                let reply = serde_json::from_str::<Value>(body).unwrap();
                (reply["text"].clone(), reply["asked"].clone())
            })
        });
        let literal = r#"{"text":"literal"}"#;
        assert_eq!(
            answer(&fake.context, literal.into(), false, true).await,
            None
        );
        let refused = answer(&fake.context, "{}".into(), true, true)
            .await
            .unwrap();
        assert!(refused.contains("no `text`") && refused.ends_with(crate::mcp::ANSWER_ASK));
        // Asked often enough: the operator is told.
        assert_eq!(answer(&fake.context, "{}".into(), true, false).await, None);
        let replies = got.join().unwrap();
        assert_eq!(
            replies.each_ref().map(|r| &r.0),
            [literal, literal, "{}", "{}", NO_ANSWER]
        );
        assert_eq!(replies.map(|r| r.1), [false, false, true, true, true]);
    }

    #[tokio::test]
    async fn an_oversized_message_is_reported_as_too_large_not_a_broken_pipe() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("socket");
        let queue = Arc::new(Queue {
            path: dir.path().join("inbox"),
            state: Mutex::new(Inbox::default()),
            changed: Notify::new(),
        });
        let (control, _receiver) = tokio::sync::mpsc::unbounded_channel();
        let inlet = Arc::new(Inlet {
            queue: queue.clone(),
            control,
            busy: std::sync::Mutex::new(false),
        });
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        tokio::spawn(accept_messages(listener, inlet));
        // `{"operator":false,"text":"…"}` plus the newline: 29 bytes around the text.
        let deliver = |len: usize| {
            let socket = socket.clone();
            tokio::task::spawn_blocking(move || {
                crate::backend::managed::deliver(&socket, &"x".repeat(len), false)
            })
        };
        deliver(MAX_MESSAGE_BYTES - 29).await.unwrap().unwrap();
        // Far over: the runner stops reading while the sender still writes.
        let error = deliver(2_000_000).await.unwrap().unwrap_err();
        assert_eq!(
            error.to_string(),
            "message too large for the assistant's inbox (2000029 bytes > 1048576)"
        );
        let error = deliver(MAX_MESSAGE_BYTES - 28).await.unwrap().unwrap_err();
        assert_eq!(
            error.to_string(),
            "message too large for the assistant's inbox (1048577 bytes > 1048576)"
        );
        assert_eq!(queue.state.lock().await.pending.len(), 1);
    }

    #[tokio::test]
    async fn codex_trace_uses_reported_usage_and_the_process_outcome() {
        let dir = tempfile::tempdir().unwrap();
        for exit in [0, 1] {
            let script = dir.path().join("engine.sh");
            std::fs::write(&script, format!("cat >/dev/null\nprintf '%s\\n' '{{\"type\":\"turn.completed\",\"usage\":{{\"output_tokens\":3}}}}'\nexit {exit}\n")).unwrap();
            let fake = Fake::new(dir.path(), "codex", sh(&script));
            let mut trace = crate::trace::ProviderTurn::begin(
                Some(dir.path()),
                &format!("OMAR INVOCATION\ntask_id: {exit}\n"),
                "codex",
            )
            .unwrap();
            let sessions = fake.sessions();
            let mut driver =
                super::super::codex::exec::CodexExec::start(&fake.config, &fake.context, &sessions)
                    .unwrap();
            let result = turn(
                &mut driver,
                "quote",
                &sessions,
                Some(&mut trace),
                &mut TurnIo::test().0,
            )
            .await;
            trace.finish(result.is_ok());
            let recorded = crate::trace::details(dir.path(), exit).unwrap();
            assert_eq!(recorded["turns"][0]["output_tokens"], 3);
            assert_eq!(
                recorded["turns"][0]["status"],
                if exit == 0 { "completed" } else { "failed" }
            );
        }
    }

    /// A new launch keeps what waited, in order, and of the message being run
    /// only an event, a bounded number of times.
    #[test]
    fn a_new_launch_takes_up_what_the_last_left() {
        let message = |text: &str, operator, tries| Message {
            id: text.into(),
            text: text.into(),
            operator,
            tries,
            began: 7,
            joined: Vec::new(),
        };
        let left = |running: Message| {
            let mut inbox = Inbox::default();
            inbox.pending.push_back(running);
            for (text, operator) in [("event", false), ("question", true), ("event 2", false)] {
                inbox.pending.push_back(message(text, operator, 0));
            }
            let left = inbox.take_up();
            assert_eq!(left.waiting.as_deref(), Some("question"));
            let texts: Vec<_> = inbox.pending.into_iter().map(|m| m.text).collect();
            (texts.join(", "), left.cut_short, left.given_up)
        };
        let waiting = "event, question, event 2";
        assert_eq!(
            left(message("asked", true, 1)),
            (waiting.into(), vec![("asked".into(), 7)], vec![])
        );
        let kept = format!("reminder, {waiting}");
        // What the operator added to an event's turn does not run with it again.
        let mut reminder = message("reminder", false, 1);
        reminder.joined.push(("and this".into(), 8));
        let added = vec![("and this".into(), 8)];
        assert_eq!(left(reminder), (kept, added, vec![]));
        assert_eq!(
            left(message("reminder", false, EVENT_TRIES)),
            (waiting.into(), vec![], vec!["reminder".to_owned()])
        );
    }

    /// The inbox's answers: a steer the backend takes; one it cannot take,
    /// queued with why; one whose turn ended first, queued; and an
    /// interrupt or approval with no turn running, refused.
    #[tokio::test]
    async fn the_inlet_steers_queues_or_refuses_as_the_turn_answers() {
        let dir = tempfile::tempdir().unwrap();
        let queue = Arc::new(Queue {
            path: dir.path().join("inbox"),
            state: Mutex::new(Inbox::default()),
            changed: Notify::new(),
        });
        let (control, mut controls) = tokio::sync::mpsc::unbounded_channel();
        let inlet = Inlet {
            queue: queue.clone(),
            control,
            busy: std::sync::Mutex::new(true),
        };
        let message = json!({"text": "go left", "operator": true});
        // The running turn: answers the steer it reads with `outcome`, or
        // drops it unanswered, as a turn that ended does.
        async fn turn(
            controls: &mut tokio::sync::mpsc::UnboundedReceiver<Control>,
            outcome: Option<std::result::Result<(), &'static str>>,
        ) {
            let Some(Control::Steer { reply, .. }) = controls.recv().await else {
                panic!("no steer");
            };
            if let Some(outcome) = outcome {
                reply.send(outcome).unwrap();
            }
        }
        let (steered, ()) = tokio::join!(inlet.handle(&message), turn(&mut controls, Some(Ok(()))));
        let steered = steered.unwrap();
        assert_eq!(steered["steered"], true);
        assert!(queue.state.lock().await.pending.is_empty());

        let why = "a 2nd `session/prompt` cancels the running turn";
        let (refused, ()) =
            tokio::join!(inlet.handle(&message), turn(&mut controls, Some(Err(why))));
        let refused = refused.unwrap();
        assert_eq!(refused["queued"], true);
        assert_eq!(refused["unsupported"], why);
        assert_eq!(queue.state.lock().await.pending.len(), 1);

        // The turn ended before it read the steer: dropped, so queued.
        let (ended, ()) = tokio::join!(inlet.handle(&message), turn(&mut controls, None));
        let ended = ended.unwrap();
        assert_eq!(ended["queued"], true);
        assert!(ended.get("unsupported").is_none());
        assert_eq!(queue.state.lock().await.pending.len(), 2);

        *inlet.busy.lock().unwrap() = false;
        let idle = inlet.handle(&json!({"interrupt": true})).await;
        assert_eq!(idle.unwrap_err().to_string(), "the agent is idle");
        let approval = inlet
            .handle(&json!({"approval": "a1", "decision": "allow"}))
            .await;
        assert!(approval.unwrap_err().to_string().contains("a1"));
        assert!(controls.try_recv().is_err());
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
