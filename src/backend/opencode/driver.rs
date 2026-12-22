//! OpenCode: `opencode serve`, its headless HTTP server. One long-lived
//! server, a message posted per turn (`/session/:id/prompt_async`), the turn
//! read off the `/event` stream and ended by `session.idle`. The server paints
//! no screen, so no banner or dialog can hold a workflow agent.

use std::ops::ControlFlow;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::backend::driver::Driver;
use crate::backend::driver::{Capabilities, Kind, MidTurn, Support};
use crate::backend::opencode::{
    create_session, free_port, http_json, served_by_worker, PROVISION_TIMEOUT,
};
use crate::backend::runner::{start_server, Config, Sessions, Started};
use crate::backend::tool_line::{first_line, summary, Calls};
use crate::manager::McpLaunchContext;

pub(crate) struct Opencode {
    child: tokio::process::Child,
    port: u16,
    /// The conversation every turn goes to.
    session: String,
    /// The agent's instructions, sent as each message's system prompt.
    instructions: String,
    /// Whether permission prompts go to Mission Control: only for agents
    /// an operator chats with. A workflow agent's are refused, as always
    /// (its config leaves none at `ask`).
    host_approvals: bool,
    /// The turn in progress.
    turn: Option<Turn>,
}

/// One turn: its event stream, and what it has seen so far.
struct Turn {
    events: Events,
    mapper: super::events::Mapper,
    /// Whether the session went busy with this message.
    busy: bool,
    /// The first error opencode reported.
    error: Option<Value>,
    interrupted: bool,
    calls: Calls,
    /// Permissions waiting for the operator.
    asked: std::collections::HashSet<String>,
}

/// `opencode serve`, as audited.
pub(crate) const OPENCODE: Capabilities = Capabilities {
    backend: "opencode",
    audited: "1.19.5, 1.18.31",
    stream: &Kind::ALL,
    stream_gaps: "reasoning needs `reasoningSummary`; 1.18.31 showed no reasoning",
    mid_turn: MidTurn::Steer("a message posted while the session is busy (`prompt_async`) joins the running turn at its next step (1.19.5)"),
    interrupt: Support::Yes("`POST /session/:id/abort`"),
    approvals: Support::Yes("`permission.asked` (with `ask` rules), answered at `/permission/:id/reply`"),
    resume: Support::Yes("the session id"),
    mcp: Support::Yes(""),
    hooks: Support::No("no command hooks: JS plugins only"),
    sign_in: Support::Partial("`opencode auth login` is a TTY prompt; the server's `/auth` and OAuth endpoints, and env keys, work"),
};

/// The runner's whole command: the worker's `opencode serve` line, on a
/// loopback port the runner picked.
pub(crate) fn launch_line(command: &str, port: u16) -> String {
    format!("{command} --hostname 127.0.0.1 --port {port}")
}

/// `http_json` off the runtime's threads: it blocks, briefly, on loopback.
async fn http(
    port: u16,
    method: &'static str,
    path: String,
    body: Option<Value>,
) -> Result<(u16, String)> {
    tokio::task::spawn_blocking(move || {
        http_json(port, method, &path, body.map(|b| b.to_string()).as_deref())
    })
    .await?
}

/// Why a server that was started never answered.
enum Unanswered {
    Exited(std::process::ExitStatus),
    Silent,
}
use Unanswered::{Exited, Silent};

/// Wait for the server `child` started on `port` to answer its health check,
/// then pass its notes ("listening on …") to the pane, marked.
async fn answered(child: &mut tokio::process::Child, port: u16) -> Result<(), Unanswered> {
    let deadline = Instant::now() + PROVISION_TIMEOUT;
    while !matches!(
        http(port, "GET", "/global/health".into(), None).await,
        Ok((200, _))
    ) {
        if let Ok(Some(status)) = child.try_wait() {
            return Err(Exited(status));
        }
        if Instant::now() >= deadline {
            return Err(Silent);
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    if let Some(stdout) = child.stdout.take() {
        let mut notes = BufReader::new(stdout).lines();
        tokio::spawn(async move {
            while let Ok(Some(line)) = notes.next_line().await {
                eprintln!("[opencode] {line}");
            }
        });
    }
    Ok(())
}

impl Opencode {
    pub(crate) async fn start(
        config: &Config,
        context: &McpLaunchContext,
        sessions: &Sessions<'_>,
    ) -> Result<Self> {
        // Servers started together on a data directory no opencode has used
        // yet race to set it up, and the losers exit at once ("Unexpected
        // error"): one that exits before it answers is started again.
        let (child, port) = start_server("opencode", async || {
            let port = free_port().context("no free loopback port for opencode serve")?;
            let mut child = crate::backend::runner::spawn(
                &launch_line(&config.command, port),
                config,
                context,
            )?;
            match answered(&mut child, port).await {
                Ok(()) => Ok(Started::Up((child, port))),
                Err(Exited(status)) => Ok(Started::Exited(anyhow::anyhow!(
                    "opencode serve exited before it answered: {status}"
                ))),
                Err(Silent) => bail!(
                    "opencode serve did not answer on port {port} within {PROVISION_TIMEOUT:?}"
                ),
            }
        })
        .await?;
        // The port was free when picked, not held: the server answering must
        // be this runner's own.
        tokio::task::spawn_blocking(move || served_by_worker(port, std::process::id())).await??;
        // Caught here, before the inbox opens, the launch fails with it and
        // the operator sees it; a failed turn later ends the pane.
        let (_, settings) = http(port, "GET", "/config".into(), None).await?;
        let (_, providers) = http(port, "GET", "/config/providers".into(), None).await?;
        let settings: Value = serde_json::from_str(&settings).unwrap_or_default();
        if let Some(said) = unavailable(
            settings["model"].as_str(),
            &serde_json::from_str(&providers).unwrap_or_default(),
        ) {
            bail!(failure(
                &json!({"name": "ProviderAuthError", "data": {"message": said}})
            ));
        }
        let session = match (sessions.attempt(), sessions.current().await) {
            // A restarted attempt would resume what it already said.
            (Some(_), Some(_)) => bail!("an attempt's protocol runner cannot restart"),
            (Some(attempt), None) => {
                let id = attempt.native_session.clone();
                tokio::task::spawn_blocking(move || {
                    create_session(port, &id, PROVISION_TIMEOUT).map(|_| id)
                })
                .await??
            }
            (None, saved) => {
                let saved = match saved {
                    Some(id) => match http(port, "GET", format!("/session/{id}"), None).await? {
                        (200, _) => Some(id),
                        _ => None,
                    },
                    None => None,
                };
                match saved {
                    Some(id) => id,
                    None => {
                        let (status, body) =
                            http(port, "POST", "/session".into(), Some(json!({}))).await?;
                        serde_json::from_str::<Value>(&body)
                            .ok()
                            .and_then(|v| v["id"].as_str().map(str::to_owned))
                            .filter(|_| status == 200)
                            .with_context(|| {
                                format!("opencode did not open a session (HTTP {status}): {body}")
                            })?
                    }
                }
            }
        };
        sessions.record(&session).await?;
        Ok(Self {
            child,
            port,
            session,
            instructions: std::fs::read_to_string(&config.prompt_file)?,
            host_approvals: context.topology.is_none(),
            turn: None,
        })
    }
}

/// Why no turn could run: opencode loads only the providers it holds a
/// credential for (`/config/providers`), so a configured `model` none of them
/// offers, or no provider at all, means it is not signed in.
pub(crate) fn unavailable(model: Option<&str>, providers: &Value) -> Option<String> {
    let loaded = providers["providers"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    match model {
        Some(model) => {
            let (provider, id) = model.split_once('/').unwrap_or((model, ""));
            let offered = loaded
                .iter()
                .any(|p| p["id"] == provider && !p["models"][id].is_null());
            (!offered).then(|| format!("no signed-in provider offers {model}"))
        }
        None => loaded
            .is_empty()
            .then(|| "no provider is signed in".to_owned()),
    }
}

/// The server's `/event` stream, as one JSON event per `data:` line.
struct Events {
    lines: tokio::io::Lines<BufReader<tokio::net::TcpStream>>,
}

impl Events {
    /// Subscribe, and wait until the server says it is listening, so nothing
    /// posted afterwards can be missed. HTTP/1.0, so the body is not chunked.
    async fn connect(port: u16) -> Result<Self> {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .context("opencode serve is gone")?;
        stream
            .write_all(
                b"GET /event HTTP/1.0\r\nHost: 127.0.0.1\r\nAccept: text/event-stream\r\n\r\n",
            )
            .await?;
        let mut events = Self {
            lines: BufReader::new(stream).lines(),
        };
        while events.next().await?["type"] != "server.connected" {}
        Ok(events)
    }
    async fn next(&mut self) -> Result<Value> {
        loop {
            let line = self
                .lines
                .next_line()
                .await?
                .context("opencode's event stream closed")?;
            if let Some(data) = line.strip_prefix("data:") {
                if let Ok(event) = serde_json::from_str(data.trim()) {
                    return Ok(event);
                }
            }
        }
    }
}

/// What one event means to the turn in progress on `session`.
#[derive(Debug, PartialEq)]
pub(crate) enum Step {
    /// The session started working.
    Busy,
    /// Text the model finished writing.
    Say(String),
    /// A tool call's state: `pending`, `running`, `completed` or `error`,
    /// with its input's summary (none while pending) and its error's first
    /// line.
    Tool {
        id: String,
        name: String,
        status: String,
        input: String,
        error: String,
    },
    /// A model step finished: its model and usage.
    Usage(Value),
    /// The server waits on an answer nobody in a workflow gives.
    Ask { id: String, question: bool },
    /// `session.error`: the turn's `session.idle` follows.
    Error(Value),
    /// `session.idle`: the session stopped working.
    Idle,
}

/// The steps in one event. Other sessions' events, and kinds that say nothing
/// about the turn (diffs, titles, heartbeats), mean nothing.
pub(crate) fn steps(event: &Value, session: &str) -> Vec<Step> {
    let properties = &event["properties"];
    if properties["sessionID"] != session {
        return Vec::new();
    }
    let part = &properties["part"];
    let info = &properties["info"];
    let step = match event["type"].as_str() {
        Some("session.status") if properties["status"]["type"] == "busy" => Step::Busy,
        Some("session.idle") => Step::Idle,
        Some("session.error") => Step::Error(properties["error"].clone()),
        Some("permission.asked" | "question.asked") => Step::Ask {
            id: properties["id"].as_str().unwrap_or_default().to_owned(),
            question: event["type"] == "question.asked",
        },
        // A user part has no end time; the model's text has one once written.
        Some("message.part.updated")
            if part["type"] == "text" && !part["time"]["end"].is_null() =>
        {
            match part["text"].as_str().filter(|text| !text.is_empty()) {
                Some(text) => Step::Say(text.to_owned()),
                None => return Vec::new(),
            }
        }
        Some("message.part.updated") if part["type"] == "tool" => {
            let name = part["tool"].as_str().unwrap_or("tool");
            let state = &part["state"];
            Step::Tool {
                id: part["callID"].as_str().unwrap_or_default().to_owned(),
                name: name.to_owned(),
                status: state["status"].as_str().unwrap_or("pending").to_owned(),
                input: summary(name, &state["input"]),
                error: first_line(state["error"].as_str().unwrap_or_default()),
            }
        }
        Some("message.updated")
            if info["role"] == "assistant" && !info["time"]["completed"].is_null() =>
        {
            Step::Usage(json!({
                "model": info["modelID"],
                "usage": {
                    "input_tokens": info["tokens"]["input"],
                    "cached_input_tokens": info["tokens"]["cache"]["read"],
                    "output_tokens": info["tokens"]["output"],
                },
                "cost_usd": info["cost"],
            }))
        }
        _ => return Vec::new(),
    };
    vec![step]
}

/// The failure a turn ends with, worded for the operator who reads the pane.
/// A provider refusing its key, or a model no signed-in provider offers (how
/// opencode answers for a provider with no credential), is a sign-in problem.
pub(crate) fn failure(error: &Value) -> String {
    let name = error["name"].as_str().unwrap_or("error");
    let said = error["data"]["message"]
        .as_str()
        .and_then(|message| message.lines().next())
        .unwrap_or("no message");
    let refused = matches!(error["data"]["statusCode"].as_u64(), Some(401 | 403));
    if name == "ProviderAuthError" || refused || said.contains("Model not found") {
        format!(
            "OpenCode is not signed in for its model ({said}); sign it in with `omar connect opencode`, then relaunch the agent"
        )
    } else {
        format!("OpenCode turn failed: {name}: {said}")
    }
}

impl Opencode {
    /// Post `text` to the session: a new turn when it is idle, joined to the
    /// running turn at its next step when it is busy.
    async fn post(&self, text: &str) -> Result<()> {
        let (status, said) = http(
            self.port,
            "POST",
            format!("/session/{}/prompt_async", self.session),
            Some(json!({
                "system": self.instructions,
                "parts": [{"type": "text", "text": text}],
            })),
        )
        .await?;
        anyhow::ensure!(
            status == 204,
            "opencode refused the message (HTTP {status}): {said}"
        );
        Ok(())
    }

    async fn reply(&self, id: &str, allow: bool) -> Result<()> {
        let body = if allow {
            json!({"reply": "once"})
        } else {
            // With a message the model is told and goes on; without one the
            // rejection ends the turn.
            json!({"reply": "reject", "message": "The operator denied this in Mission Control."})
        };
        http(
            self.port,
            "POST",
            format!("/permission/{id}/reply"),
            Some(body),
        )
        .await?;
        Ok(())
    }
}

impl Driver for Opencode {
    type Event = Value;
    fn capabilities(&self) -> &'static Capabilities {
        &OPENCODE
    }
    fn instructions_at_launch(&self) -> bool {
        true
    }
    async fn begin(&mut self, prompt: &str, _sessions: &Sessions<'_>) -> Result<()> {
        let events = Events::connect(self.port).await?;
        self.post(prompt).await?;
        self.turn = Some(Turn {
            events,
            mapper: super::events::Mapper::new(&self.session),
            busy: false,
            error: None,
            interrupted: false,
            calls: Calls::default(),
            asked: Default::default(),
        });
        Ok(())
    }
    async fn receive(&mut self) -> Result<Value> {
        let turn = self.turn.as_mut().context("no turn runs")?;
        turn.events
            .next()
            .await
            .context("opencode serve stopped mid-turn")
    }
    async fn handle(
        &mut self,
        event: Value,
        _sessions: &Sessions<'_>,
        mut trace: Option<&mut crate::trace::ProviderTurn>,
        io: &mut crate::backend::runner::TurnIo,
    ) -> Result<ControlFlow<()>> {
        use crate::backend::events::Event;
        let turn = self.turn.as_mut().context("no turn runs")?;
        // An idle from before this message took is not its end, nor are
        // its events this turn's.
        if turn.busy || event["type"] != "session.idle" {
            io.emit_all(turn.mapper.map(&event));
        }
        for step in steps(&event, &self.session) {
            match step {
                Step::Busy => turn.busy = true,
                Step::Say(text) => println!("{text}"),
                Step::Tool {
                    id,
                    name,
                    status,
                    input,
                    error,
                } => {
                    // A pending call's input is still empty.
                    if status != "pending" {
                        turn.calls.start(&id, &name, &input, trace.as_deref_mut());
                    }
                    match status.as_str() {
                        "completed" => turn.calls.end(&id, &name, Ok(()), trace.as_deref_mut()),
                        "error" => turn.calls.end(&id, &name, Err(error), trace.as_deref_mut()),
                        _ => {}
                    }
                }
                Step::Usage(usage) => {
                    if let Some(turn) = trace.as_deref_mut() {
                        turn.usage(&usage);
                    }
                }
                Step::Ask {
                    id,
                    question: false,
                } if self.host_approvals && !turn.interrupted => {
                    println!("? opencode asks for permission; answer it in Mission Control");
                    turn.asked.insert(id);
                }
                // OMAR leaves no permission at `ask` for a workflow agent;
                // one that comes anyway is refused, so the model is told
                // and the turn goes on rather than waiting on nobody. A
                // question is not a yes or no, and is refused too.
                Step::Ask { id, question } => {
                    let (path, body) = if question {
                        (format!("/question/{id}/reject"), json!({}))
                    } else {
                        io.emit(Event::ApprovalResolution {
                            id: id.clone(),
                            decision: "deny".into(),
                            by: "policy".into(),
                        });
                        (
                            format!("/permission/{id}/reply"),
                            json!({"reply": "reject", "message": "No one answers permission prompts in an OMAR workflow agent."}),
                        )
                    };
                    println!(
                        "› refused {} {id}",
                        if question { "question" } else { "permission" }
                    );
                    http(self.port, "POST", path, Some(body)).await?;
                }
                // The first error is the cause; opencode may repeat it.
                Step::Error(said) => {
                    if said["name"] != "MessageAbortedError" {
                        turn.error.get_or_insert(said);
                    }
                }
                Step::Idle if turn.busy || turn.error.is_some() => {
                    for id in turn.asked.drain() {
                        io.emit(Event::ApprovalResolution {
                            id,
                            decision: "deny".into(),
                            by: "cancelled".into(),
                        });
                    }
                    let turn = self.turn.take().context("no turn runs")?;
                    if turn.interrupted {
                        println!("[interrupted]");
                        io.emit(Event::status("idle", Some("interrupted".into())));
                        return Ok(ControlFlow::Break(()));
                    }
                    return match turn.error {
                        Some(error) => bail!(failure(&error)),
                        None => Ok(ControlFlow::Break(())),
                    };
                }
                Step::Idle => {}
            }
        }
        Ok(ControlFlow::Continue(()))
    }
    /// A message posted while the session is busy joins the running turn
    /// at its next step.
    async fn steer(&mut self, text: &str) -> Result<()> {
        self.post(text).await
    }
    async fn interrupt(&mut self, io: &mut crate::backend::runner::TurnIo) -> Result<()> {
        use crate::backend::events::Event;
        let asked = match self.turn.as_mut() {
            Some(turn) => {
                turn.interrupted = true;
                std::mem::take(&mut turn.asked)
            }
            None => Default::default(),
        };
        for id in asked {
            self.reply(&id, false).await?;
            io.emit(Event::ApprovalResolution {
                id,
                decision: "deny".into(),
                by: "cancelled".into(),
            });
        }
        http(
            self.port,
            "POST",
            format!("/session/{}/abort", self.session),
            Some(json!({})),
        )
        .await?;
        Ok(())
    }
    async fn answer_approval(&mut self, id: &str, allow: bool) -> Result<bool> {
        if !self.turn.as_mut().is_some_and(|turn| turn.asked.remove(id)) {
            return Ok(false);
        }
        self.reply(id, allow).await?;
        Ok(true)
    }
    async fn exited(&mut self) -> Result<std::process::ExitStatus> {
        Ok(self.child.wait().await?)
    }
    async fn idle(
        &mut self,
        _io: &mut crate::backend::runner::TurnIo,
    ) -> Result<std::process::ExitStatus> {
        self.exited().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A recorded `/event` stream: every `data:` line, through `steps`.
    fn replay(fixture: &str) -> Vec<Step> {
        let events: Vec<Value> = fixture
            .lines()
            .filter_map(|line| line.strip_prefix("data: "))
            .map(|data| serde_json::from_str(data).unwrap())
            .collect();
        let session = events
            .iter()
            .find_map(|e| e["properties"]["sessionID"].as_str())
            .unwrap()
            .to_owned();
        events.iter().flat_map(|e| steps(e, &session)).collect()
    }

    /// The steps that say what the turn did, without its usage.
    fn said(steps: &[Step]) -> Vec<&Step> {
        steps
            .iter()
            .filter(|s| !matches!(s, Step::Busy | Step::Usage(_)))
            .collect()
    }

    /// Recorded from opencode 1.19.5 serve: two messages on one session. The
    /// model's text, once per turn, each turn ended by `session.idle`; the
    /// user's own message is not echoed.
    #[test]
    fn two_turns_say_the_text_and_end_idle_each() {
        let steps = replay(include_str!(
            "../../../tests/fixtures/protocol/opencode/two_turns.sse"
        ));
        assert_eq!(
            said(&steps),
            [
                &Step::Say("REPLY2".into()),
                &Step::Idle,
                &Step::Say("REPLY3".into()),
                &Step::Idle,
            ]
        );
        assert!(steps.contains(&Step::Usage(json!({
            "model": "mock",
            "usage": {"input_tokens": 3, "cached_input_tokens": 0, "output_tokens": 1},
            "cost_usd": 0,
        }))));
    }

    /// Recorded from opencode 1.19.5 serve: a tool call (bash) and its end.
    #[test]
    fn a_tool_call_is_reported_through_to_its_end() {
        let steps = replay(include_str!(
            "../../../tests/fixtures/protocol/opencode/tool_call.sse"
        ));
        let tool: Vec<_> = steps
            .iter()
            .filter_map(|s| match s {
                Step::Tool {
                    id,
                    name,
                    status,
                    input,
                    ..
                } => Some((id.as_str(), name.as_str(), status.as_str(), input.as_str())),
                _ => None,
            })
            .collect();
        assert_eq!(tool.first(), Some(&("call_1", "bash", "pending", "")));
        assert_eq!(
            tool.last(),
            Some(&("call_1", "bash", "completed", "echo hi (say hi)"))
        );
        assert_eq!(steps.last(), Some(&Step::Idle));
    }

    /// Recorded from opencode 1.19.5 serve with bash left at `ask`: the
    /// request is reported, and once refused the call fails and the turn ends.
    #[test]
    fn a_permission_request_is_reported_for_refusal() {
        let steps = replay(include_str!(
            "../../../tests/fixtures/protocol/opencode/permission_rejected.sse"
        ));
        assert!(steps.contains(&Step::Ask {
            id: "per_2916c3bca001TA4Trzt2pGGmGi".into(),
            question: false
        }));
        assert!(steps.contains(&Step::Tool {
            id: "call_1".into(),
            name: "bash".into(),
            status: "error".into(),
            input: "echo hi (say hi)".into(),
            error: "The user rejected permission to use this specific tool call with the following feedback: no operator".into(),
        }));
        assert_eq!(steps.last(), Some(&Step::Idle));
    }

    /// Recorded from opencode 1.19.5 serve: the provider answering 401.
    #[test]
    fn a_refused_key_fails_the_turn_with_a_sign_in_hint() {
        let steps = replay(include_str!(
            "../../../tests/fixtures/protocol/opencode/unauthorized.sse"
        ));
        let Some(Step::Error(error)) = steps.iter().find(|s| matches!(s, Step::Error(_))) else {
            panic!("no error in {steps:?}");
        };
        let message = failure(error);
        assert!(message.contains("not signed in"), "{message}");
        assert!(message.contains("Incorrect API key provided"), "{message}");
        assert!(message.contains("omar connect opencode"), "{message}");
    }

    /// Recorded from opencode 1.19.5 serve with an Anthropic model and no
    /// Anthropic credential: opencode does not load the provider, and says
    /// the model is not found.
    #[test]
    fn a_model_without_a_signed_in_provider_fails_with_a_sign_in_hint() {
        let steps = replay(include_str!(
            "../../../tests/fixtures/protocol/opencode/model_not_found.sse"
        ));
        let errors: Vec<_> = steps
            .iter()
            .filter_map(|s| match s {
                Step::Error(error) => Some(failure(error)),
                _ => None,
            })
            .collect();
        assert_eq!(
            errors[0],
            "OpenCode is not signed in for its model (Model not found: anthropic/claude-haiku-4-5. \
             Did you mean: claude-haiku-4-5, claude-haiku-4-5-20251001?); sign it in with \
             `omar connect opencode`, then relaunch the agent"
        );
        // A turn ends at its idle, whatever follows it.
        let idle = steps.iter().position(|s| *s == Step::Idle).unwrap();
        assert!(matches!(steps[idle - 1], Step::Error(_)));
    }

    /// Recorded from opencode 1.19.5 serve: `/config/providers` with the
    /// mock provider configured, and with an Anthropic model and no key.
    #[test]
    fn a_model_no_loaded_provider_offers_is_caught_before_any_turn() {
        let signed_in: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/protocol/opencode/providers_signed_in.json"
        ))
        .unwrap();
        let signed_out: Value = serde_json::from_str(include_str!(
            "../../../tests/fixtures/protocol/opencode/providers_signed_out.json"
        ))
        .unwrap();
        assert_eq!(unavailable(Some("omar_mock/mock"), &signed_in), None);
        assert_eq!(unavailable(None, &signed_in), None);
        assert_eq!(
            unavailable(Some("omar_mock/other"), &signed_in).as_deref(),
            Some("no signed-in provider offers omar_mock/other")
        );
        let said = unavailable(Some("anthropic/claude-haiku-4-5"), &signed_out).unwrap();
        let message = failure(&json!({"name": "ProviderAuthError", "data": {"message": said}}));
        assert_eq!(
            message,
            "OpenCode is not signed in for its model (no signed-in provider offers \
             anthropic/claude-haiku-4-5); sign it in with `omar connect opencode`, then \
             relaunch the agent"
        );
        assert!(unavailable(None, &signed_out).is_some());
    }

    #[test]
    fn other_failures_say_what_opencode_said() {
        let error =
            json!({"name": "MessageOutputLengthError", "data": {"message": "too long\nat …"}});
        assert_eq!(
            failure(&error),
            "OpenCode turn failed: MessageOutputLengthError: too long"
        );
    }

    #[test]
    fn another_sessions_events_are_not_this_turns() {
        let idle = json!({"type": "session.idle", "properties": {"sessionID": "ses_other"}});
        assert_eq!(steps(&idle, "ses_mine"), []);
        assert_eq!(steps(&idle, "ses_other"), [Step::Idle]);
    }

    #[test]
    fn the_launch_line_serves_on_loopback_at_the_chosen_port() {
        assert_eq!(
            launch_line("X=1 opencode serve", 4242),
            "X=1 opencode serve --hostname 127.0.0.1 --port 4242"
        );
    }
}
