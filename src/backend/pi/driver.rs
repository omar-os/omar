//! Pi: its RPC mode (`pi --mode rpc`). One long-lived process, a `prompt`
//! command per turn, each turn ended by `agent_settled` (Pi will not go on by
//! itself: no retry, compaction or queued message left). OMAR's tools come
//! from OMAR's Pi extension (`-e`), as in the terminal UI; the runner's inbox
//! replaces the extension's delivery socket.

use std::ops::ControlFlow;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::backend::driver::Driver;
use crate::backend::driver::{Capabilities, Kind, MidTurn, Support};
use crate::backend::runner::{Config, Engine, Sessions};
use crate::backend::tool_line::{first_line, summary, text_of, Calls};
use crate::manager::McpLaunchContext;

/// The flag that puts Pi in its machine protocol, appended to the launch
/// line `Pi::launch_command` built.
pub(crate) const PROTOCOL_FLAGS: &str = "--mode rpc";

pub(crate) struct Pi {
    engine: Engine,
    next_id: u64,
    /// Why no turn may run: an attempt's Pi opened some other conversation.
    refused: Option<String>,
    mapper: super::events::Mapper,
    /// Whether an extension's confirm dialog goes to Mission Control: only
    /// for agents an operator chats with. A workflow agent's is cancelled,
    /// as it always was.
    host_approvals: bool,
    /// The turn in progress.
    turn: Turn,
}

/// What one turn has seen so far.
#[derive(Default)]
struct Turn {
    /// The `prompt` command's id.
    id: String,
    /// The last answer's error: a retry that succeeds clears it.
    error: Option<String>,
    /// Token use so far: input, cached input, output; and cost, model.
    used: [u64; 3],
    cost: f64,
    model: Option<String>,
    calls: Calls,
    interrupted: bool,
    /// Steers sent and not yet acknowledged: command id → text.
    steering: std::collections::HashMap<String, String>,
    /// Confirm dialogs waiting for the operator.
    asked: std::collections::HashSet<String>,
}

/// Pi's RPC mode, as audited (a stand-in model: Pi's own sign-in failed).
pub(crate) const PI: Capabilities = Capabilities {
    backend: "pi",
    audited: "1.4.0, 0.85.1",
    stream: &Kind::ALL,
    stream_gaps: "0.85.1 reports no exit code",
    mid_turn: MidTurn::Steer("rpc `steer` lands after the current tool calls, before the model's next call; a `prompt` while busy is refused (1.4.0)"),
    interrupt: Support::Yes("rpc `abort`"),
    approvals: Support::Partial("only extensions' `ctx.ui.confirm` dialogs"),
    resume: Support::Yes("the session file"),
    mcp: Support::Partial("1.4.0 through OMAR's extension; 0.85.1 has none"),
    hooks: Support::Partial("extensions only"),
    sign_in: Support::No("`/login` is TUI-only; env or `models.json` keys work"),
};

/// The runner's whole command: the worker's line, in RPC mode.
pub(crate) fn launch_line(command: &str) -> String {
    format!("{command} {PROTOCOL_FLAGS}")
}

impl Pi {
    /// Start Pi and ask its state, which it answers only once every
    /// extension's `session_start` ran: OMAR's tools are registered, and the
    /// conversation is known before anything is delivered.
    pub(crate) async fn start(
        config: &Config,
        context: &McpLaunchContext,
        sessions: &Sessions<'_>,
    ) -> Result<Self> {
        // A restarted attempt would hold a new, empty conversation under the
        // attempt's id while its inbox replays what was already handed over.
        if sessions.attempt().is_some() && sessions.current().await.is_some() {
            bail!("an attempt's protocol runner cannot restart");
        }
        // A restarted runner reopens the conversation it held, when its line
        // names none (OMAR adds `--session` only to the line it launched).
        let mut line = launch_line(&config.command);
        if sessions.attempt().is_none() && !opens_a_session(&config.command) {
            let saved = sessions.current().await.or(config.initial_session.clone());
            if let Some(file) = saved.filter(|file| std::path::Path::new(file).is_file()) {
                eprintln!("[pi] resuming conversation {file}");
                line = format!(
                    "{line} --session {}",
                    crate::manager::shell_single_quote(&file)
                );
            }
        }
        let mut pi = Self {
            engine: Engine::start(&line, config, context)?,
            next_id: 0,
            refused: None,
            mapper: Default::default(),
            host_approvals: context.topology.is_none(),
            turn: Turn::default(),
        };
        let state = pi.command(json!({"type":"get_state"})).await?;
        let (conversation, model) = conversation(&state)?;
        if model.is_none() {
            bail!("{}", failure("No model is available"));
        }
        // What Pi reports is recorded either way: OMAR checks it before it
        // delivers anything, and refuses an attempt's worker in another.
        sessions.record(&conversation).await?;
        if let Some(attempt) = sessions.attempt() {
            // `--no-session --session-id <id>`: in memory, with that id. A
            // Pi that ignores the id, or keeps a file, takes no turn.
            if conversation != attempt.native_session || !state["sessionFile"].is_null() {
                pi.refused = Some(format!(
                    "Pi opened conversation {conversation}, not {} in memory",
                    attempt.native_session
                ));
            }
        }
        Ok(pi)
    }

    /// Send a command that runs no turn, and wait for its response.
    async fn command(&mut self, mut command: Value) -> Result<Value> {
        let id = self.send(&mut command).await?;
        loop {
            let event = self.engine.next().await.context("Pi exited")?;
            match step(&event) {
                Some(Step::Response { id: of, outcome }) if of == id => {
                    return outcome.map_err(|error| anyhow::anyhow!("Pi refused: {error}"));
                }
                Some(step) => self.show(step).await?,
                None => {}
            }
        }
    }

    async fn send(&mut self, command: &mut Value) -> Result<String> {
        self.next_id += 1;
        let id = format!("omar-{}", self.next_id);
        command["id"] = json!(id);
        self.engine.write(command.take()).await?;
        Ok(id)
    }

    /// What needs no turn: the transcript of extension notices, and a
    /// dialog, which nobody is there to answer.
    async fn show(&mut self, step: Step) -> Result<()> {
        match step {
            Step::Notice(text) => println!("[pi] {text}"),
            Step::Dialog(id) => {
                self.engine
                    .write(json!({"type":"extension_ui_response","id":id,"cancelled":true}))
                    .await?
            }
            _ => {}
        }
        Ok(())
    }
}

/// Whether a Pi line already opens a conversation of its own.
fn opens_a_session(command: &str) -> bool {
    shlex::split(command)
        .unwrap_or_default()
        .iter()
        .any(|word| {
            matches!(
                word.as_str(),
                "--session"
                    | "--resume"
                    | "-r"
                    | "--continue"
                    | "-c"
                    | "--no-session"
                    | "--session-id"
            ) || word.starts_with("--session=")
                || word.starts_with("--session-id=")
        })
}

/// The conversation `get_state` reports: its file, which `--session` reopens,
/// or with none (`--no-session`) its id; and the model, if Pi has one.
pub(crate) fn conversation(state: &Value) -> Result<(String, Option<String>)> {
    let conversation = [&state["sessionFile"], &state["sessionId"]]
        .into_iter()
        .find_map(|value| value.as_str().filter(|s| !s.is_empty()))
        .context("Pi reported no conversation")?;
    let model = &state["model"];
    let model = match (model["provider"].as_str(), model["id"].as_str()) {
        (Some(provider), Some(id)) if provider != "unknown" => Some(format!("{provider}/{id}")),
        _ => None,
    };
    Ok((conversation.to_owned(), model))
}

/// What one RPC record means to the turn in progress.
#[derive(Debug, PartialEq)]
pub(crate) enum Step {
    /// A command's response. `Ok` holds its data; a prompt Pi consumed
    /// itself (`disposition: handled`) starts no run.
    Response {
        id: String,
        outcome: Result<Value, String>,
    },
    /// An assistant message ended. `Err` holds the provider's error.
    Said {
        text: Vec<String>,
        model: Option<String>,
        usage: Value,
        outcome: Result<(), String>,
    },
    /// A tool call started, with its input's summary.
    Tool {
        id: String,
        name: String,
        input: String,
    },
    /// A tool call finished. `Err` holds its error's first line.
    ToolDone {
        id: String,
        outcome: Result<(), String>,
    },
    /// An extension's notification or error, for the transcript.
    Notice(String),
    /// An extension asked a question; it is answered `cancelled`.
    Dialog(String),
    /// `agent_settled`: the turn is over.
    Settled { aborted: bool },
}

/// The step one record is. Streaming deltas, queue and retry events mean
/// nothing to the turn: `message_end` carries the whole message.
pub(crate) fn step(event: &Value) -> Option<Step> {
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    Some(match event["type"].as_str()? {
        "response" => Step::Response {
            id: text(&event["id"]),
            outcome: if event["success"] == true {
                Ok(event["data"].clone())
            } else {
                Err(text(&event["error"]))
            },
        },
        "message_end" if event["message"]["role"] == "assistant" => {
            let message = &event["message"];
            Step::Said {
                text: message["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|block| block["type"] == "text")
                    .map(|block| text(&block["text"]))
                    .filter(|said| !said.is_empty())
                    .collect(),
                model: message["model"].as_str().map(str::to_owned),
                usage: message["usage"].clone(),
                outcome: match message["stopReason"].as_str() {
                    Some("error" | "aborted") => Err(message["errorMessage"]
                        .as_str()
                        .or(message["stopReason"].as_str())
                        .unwrap_or_default()
                        .to_owned()),
                    _ => Ok(()),
                },
            }
        }
        "tool_execution_start" => {
            let name = event["toolName"].as_str().unwrap_or("tool");
            Step::Tool {
                id: text(&event["toolCallId"]),
                name: name.to_owned(),
                input: summary(name, &event["args"]),
            }
        }
        "tool_execution_end" => Step::ToolDone {
            id: text(&event["toolCallId"]),
            outcome: if event["isError"] == true {
                Err(first_line(&text_of(&event["result"]["content"])))
            } else {
                Ok(())
            },
        },
        "extension_ui_request" => match event["method"].as_str()? {
            "notify" => Step::Notice(text(&event["message"])),
            "select" | "confirm" | "input" | "editor" => Step::Dialog(text(&event["id"])),
            _ => return None,
        },
        "extension_error" => Step::Notice(format!(
            "extension error ({}): {}",
            text(&event["event"]),
            text(&event["error"])
        )),
        "agent_settled" => Step::Settled {
            aborted: event["aborted"] == true,
        },
        _ => return None,
    })
}

/// The failure a turn ends with, worded for the operator who reads the pane.
/// Pi has no error code for a missing or rejected sign-in, so its words are
/// matched: no key or model at all, or a provider's 401/403.
pub(crate) fn failure(said: &str) -> String {
    let lower = said.to_lowercase();
    let signed_out = [
        "no api key",
        "no model",
        "/login",
        "(401)",
        "(403)",
        "unauthorized",
        "invalid_api_key",
        "authentication",
    ]
    .iter()
    .any(|marker| lower.contains(marker));
    let said = said.lines().next().unwrap_or_default();
    if signed_out {
        format!("Pi is not signed in ({said}); sign it in with `omar connect pi`, then relaunch the agent")
    } else {
        format!("Pi turn failed: {said}")
    }
}

impl Driver for Pi {
    type Event = Value;
    fn capabilities(&self) -> &'static Capabilities {
        &PI
    }
    fn instructions_at_launch(&self) -> bool {
        true
    }
    async fn begin(&mut self, prompt: &str, _sessions: &Sessions<'_>) -> Result<()> {
        if let Some(refused) = &self.refused {
            bail!("{refused}");
        }
        // Pi is idle between turns; `followUp` only matters if an extension
        // started a run of its own, which this message then waits behind.
        let id = self
            .send(&mut json!({"type":"prompt","message":prompt,"streamingBehavior":"followUp"}))
            .await?;
        self.turn = Turn {
            id,
            ..Default::default()
        };
        Ok(())
    }
    async fn receive(&mut self) -> Result<Value> {
        self.engine.next().await.context("Pi exited mid-turn")
    }
    async fn handle(
        &mut self,
        event: Value,
        sessions: &Sessions<'_>,
        mut trace: Option<&mut crate::trace::ProviderTurn>,
        io: &mut crate::backend::runner::TurnIo,
    ) -> Result<ControlFlow<()>> {
        use crate::backend::events::Event;
        let mapped = self.mapper.map(&event);
        let confirm = (event["type"] == "extension_ui_request" && event["method"] == "confirm")
            .then(|| event["id"].as_str().unwrap_or_default().to_owned());
        io.emit_all(mapped);
        if let Some(dialog) = confirm {
            if self.host_approvals && !self.turn.interrupted {
                println!("? an extension asks for confirmation; answer it in Mission Control");
                self.turn.asked.insert(dialog);
            } else {
                self.engine
                    .write(json!({"type":"extension_ui_response","id":dialog,"cancelled":true}))
                    .await?;
                io.emit(Event::ApprovalResolution {
                    id: dialog,
                    decision: "deny".into(),
                    by: "policy".into(),
                });
            }
            return Ok(ControlFlow::Continue(()));
        }
        let Some(step) = step(&event) else {
            return Ok(ControlFlow::Continue(()));
        };
        match step {
            Step::Response { id: of, outcome } if of == self.turn.id => match outcome {
                Err(said) => bail!("{}", failure(&said)),
                Ok(data) if data["disposition"] == "handled" => return Ok(ControlFlow::Break(())),
                Ok(_) => {}
            },
            Step::Response { id: of, outcome } => {
                // A steer Pi would not take waits for the next turn.
                if let (Some(text), Err(said)) = (self.turn.steering.remove(&of), outcome) {
                    eprintln!("[pi] steer not delivered ({said}); queued for the next turn");
                    sessions.queue.push(text, true).await?;
                }
            }
            Step::Said {
                text,
                model: by,
                usage,
                outcome,
            } => {
                for said in text {
                    println!("{said}");
                }
                let turn = &mut self.turn;
                turn.model = by.or(turn.model.take());
                turn.used[0] += usage["input"].as_u64().unwrap_or(0);
                turn.used[1] += usage["cacheRead"].as_u64().unwrap_or(0);
                turn.used[2] += usage["output"].as_u64().unwrap_or(0);
                turn.cost += usage["cost"]["total"].as_f64().unwrap_or(0.0);
                // A retry that succeeds clears an earlier error.
                turn.error = outcome.err();
            }
            Step::Tool { id, name, input } => {
                self.turn
                    .calls
                    .start(&id, &name, &input, trace.as_deref_mut());
            }
            // The name was recorded when the call started.
            Step::ToolDone { id, outcome } => {
                self.turn
                    .calls
                    .end(&id, "tool", outcome, trace.as_deref_mut());
            }
            Step::Settled { aborted } => {
                let turn = std::mem::take(&mut self.turn);
                if let Some(trace) = trace {
                    let [input, cached, output] = turn.used;
                    trace.usage(&json!({
                        "model": turn.model,
                        "usage": {"input_tokens": input, "cached_input_tokens": cached, "output_tokens": output},
                        "cost_usd": turn.cost,
                    }));
                }
                for id in turn.asked {
                    io.emit(Event::ApprovalResolution {
                        id,
                        decision: "deny".into(),
                        by: "cancelled".into(),
                    });
                }
                if turn.interrupted {
                    println!("[interrupted]");
                    io.emit(Event::status("idle", Some("interrupted".into())));
                    return Ok(ControlFlow::Break(()));
                }
                return match turn.error {
                    Some(said) => Err(anyhow::anyhow!(failure(&said))),
                    None if aborted => bail!("Pi turn was aborted"),
                    None => Ok(ControlFlow::Break(())),
                };
            }
            step => self.show(step).await?,
        }
        Ok(ControlFlow::Continue(()))
    }
    /// `steer` reaches the running turn after its current tool calls,
    /// before the model's next call.
    async fn steer(&mut self, text: &str) -> Result<()> {
        let sent = self
            .send(&mut json!({"type":"steer","message":text}))
            .await?;
        self.turn.steering.insert(sent, text.to_owned());
        Ok(())
    }
    async fn interrupt(&mut self, io: &mut crate::backend::runner::TurnIo) -> Result<()> {
        use crate::backend::events::Event;
        self.turn.interrupted = true;
        for id in std::mem::take(&mut self.turn.asked) {
            self.engine
                .write(json!({"type":"extension_ui_response","id":id,"cancelled":true}))
                .await?;
            io.emit(Event::ApprovalResolution {
                id,
                decision: "deny".into(),
                by: "cancelled".into(),
            });
        }
        self.send(&mut json!({"type":"abort"})).await?;
        Ok(())
    }
    async fn answer_approval(&mut self, id: &str, allow: bool) -> Result<bool> {
        if !self.turn.asked.remove(id) {
            return Ok(false);
        }
        self.engine
            .write(json!({"type":"extension_ui_response","id":id,"confirmed":allow}))
            .await?;
        Ok(true)
    }
    async fn exited(&mut self) -> Result<std::process::ExitStatus> {
        Ok(self.engine.child.wait().await?)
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
    use crate::manager::shell_single_quote;

    /// A recorded stream: every record, through `step`, in order. The
    /// fixtures are Pi 1.4.0's own output, with the system prompt it echoes
    /// left out.
    fn replay(fixture: &str) -> Vec<Step> {
        fixture
            .lines()
            .filter_map(|line| step(&serde_json::from_str(line).unwrap()))
            .collect()
    }

    fn response<'a>(steps: &'a [Step], of: &str) -> &'a Result<Value, String> {
        steps
            .iter()
            .find_map(|step| match step {
                Step::Response { id, outcome } if id == of => Some(outcome),
                _ => None,
            })
            .unwrap()
    }

    /// Recorded from Pi 1.4.0 against a local model: the extension's notice,
    /// the state, then two prompts on one process, the first calling a tool.
    #[test]
    fn two_turns_each_run_to_their_own_settled_end() {
        let steps = replay(include_str!(
            "../../../tests/fixtures/protocol/pi/two_turns.jsonl"
        ));
        assert_eq!(steps[0], Step::Notice("OMAR: loaded 3 MCP tools".into()));
        let state = response(&steps, "s").clone().unwrap();
        assert_eq!(
            conversation(&state).unwrap(),
            (
                "22222222-2222-4222-8222-222222222222".into(),
                Some("omar-pi-e2e/tree".into())
            )
        );
        for id in ["omar-1", "omar-2"] {
            assert_eq!(
                response(&steps, id).clone().unwrap()["disposition"],
                "started"
            );
        }
        let settled: Vec<_> = steps
            .iter()
            .filter(|s| matches!(s, Step::Settled { .. }))
            .collect();
        assert_eq!(settled, [&Step::Settled { aborted: false }; 2]);
        let tool = steps
            .iter()
            .find_map(|s| match s {
                Step::Tool { id, name, input } => Some((id.clone(), name.clone(), input.clone())),
                _ => None,
            })
            .unwrap();
        assert_eq!((tool.1.as_str(), tool.2.as_str()), ("bash", "echo hi"));
        assert!(steps.contains(&Step::ToolDone {
            id: tool.0,
            outcome: Ok(())
        }));
        let said: Vec<_> = steps
            .iter()
            .filter_map(|s| match s {
                Step::Said { text, outcome, .. } => Some((text.clone(), outcome.clone())),
                _ => None,
            })
            .collect();
        // The tool call, then a text answer per turn; none failed.
        assert_eq!(said.len(), 3);
        assert!(said.iter().all(|(_, outcome)| outcome.is_ok()));
        assert_eq!(said[1].0, ["TWO"]);
    }

    /// A failed call ends with its result's first line.
    #[test]
    fn a_failed_tool_execution_carries_its_error_first_line() {
        let end = json!({"type": "tool_execution_end", "toolCallId": "c", "toolName": "bash", "isError": true,
            "result": {"content": [{"type": "text", "text": "Command exited with code 2\nls: nope"}]}});
        assert_eq!(
            step(&end),
            Some(Step::ToolDone {
                id: "c".into(),
                outcome: Err("Command exited with code 2".into()),
            })
        );
    }

    /// Recorded from Pi 1.4.0 under an empty HOME: no model, and the prompt
    /// refused with a sign-in hint.
    #[test]
    fn a_signed_out_pi_is_refused_with_a_sign_in_hint() {
        let steps = replay(include_str!(
            "../../../tests/fixtures/protocol/pi/signed_out.jsonl"
        ));
        let state = response(&steps, "s").clone().unwrap();
        let (id, model) = conversation(&state).unwrap();
        assert_eq!(id, "33333333-3333-4333-8333-333333333333");
        assert_eq!(model, None);
        let said = response(&steps, "omar-1").clone().unwrap_err();
        assert!(said.starts_with("No API key found"), "{said}");
        let message = failure(&said);
        assert!(
            message.contains("not signed in") && message.contains("omar connect pi"),
            "{message}"
        );
        assert!(failure("No model is available").contains("omar connect pi"));
    }

    /// Recorded from Pi 1.4.0 against a provider answering 401: the
    /// assistant message carries the error, and the turn still settles.
    #[test]
    fn a_rejected_key_fails_the_turn_with_a_sign_in_hint() {
        let steps = replay(include_str!(
            "../../../tests/fixtures/protocol/pi/unauthorized.jsonl"
        ));
        let error = steps
            .iter()
            .find_map(|s| match s {
                Step::Said {
                    outcome: Err(e), ..
                } => Some(e.clone()),
                _ => None,
            })
            .unwrap();
        assert!(error.contains("(401)"), "{error}");
        assert_eq!(steps.last(), Some(&Step::Settled { aborted: false }));
        assert!(failure(&error).contains("omar connect pi"));
        assert!(failure("overloaded").starts_with("Pi turn failed: overloaded"));
    }

    fn fake(dir: &std::path::Path, script: &str) -> (Config, McpLaunchContext) {
        let path = dir.join("pi.sh");
        std::fs::write(&path, script).unwrap();
        let context: McpLaunchContext = serde_json::from_value(json!({
            "omar_dir": dir, "ea_id": 0, "session_prefix": "test",
            "default_command": "", "default_workdir": dir, "health_idle_warning": 0
        }))
        .unwrap();
        let config = Config {
            backend: "pi".into(),
            command: format!("sh {}", shell_single_quote(&path.to_string_lossy())),
            context_file: dir.join("context"),
            prompt_file: dir.join("prompt"),
            socket: dir.join("socket"),
            initial_session: None,
            events: None,
        };
        (config, context)
    }

    fn queue(dir: &std::path::Path) -> crate::backend::runner::Queue {
        crate::backend::runner::Queue {
            path: dir.join("inbox"),
            state: tokio::sync::Mutex::new(Default::default()),
            changed: tokio::sync::Notify::new(),
        }
    }

    const STATE: &str = r#"{"id":"omar-1","type":"response","command":"get_state","success":true,"data":{"model":{"provider":"p","id":"m"},"sessionId":"other"}}"#;

    /// An attempt's Pi that reports some other conversation is never handed
    /// a turn: nothing reaches its stdin after `get_state`. What it reported
    /// is recorded, for OMAR's own check to refuse.
    #[tokio::test]
    async fn an_attempt_in_another_conversation_takes_no_turn() {
        let dir = tempfile::tempdir().unwrap();
        let handed = dir.path().join("handed");
        let (config, mut context) = fake(
            dir.path(),
            &format!(
                "read line\nprintf '%s\\n' '{STATE}'\ncat > {}\n",
                shell_single_quote(&handed.to_string_lossy())
            ),
        );
        context.topology = Some(crate::manager::TopologyMcpContext {
            team: "T".into(),
            agent: "t.coder".into(),
            endpoint: "localhost:1".into(),
            token: "t".into(),
            attempt: Some(crate::manager::TopologyAttempt {
                id: "attempt".into(),
                key: "key".into(),
                native_session: "chosen".into(),
            }),
        });
        let queue = queue(dir.path());
        let sessions = Sessions {
            queue: &queue,
            context: &context,
            backend: "pi",
            file: dir.path().join("session"),
        };
        let mut pi = Pi::start(&config, &context, &sessions).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("session")).unwrap(),
            "other"
        );
        let error = crate::backend::runner::turn(
            &mut pi,
            "secret",
            &sessions,
            None,
            &mut crate::backend::runner::TurnIo::test().0,
        )
        .await
        .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("opened conversation other, not chosen"),
            "{error:#}"
        );
        drop(pi.engine.input);
        let _ = pi.engine.child.wait().await;
        assert_eq!(std::fs::read_to_string(&handed).unwrap(), "");
    }

    /// The prompt goes in as a `prompt` command; the turn waits for
    /// `agent_settled`, past `agent_end`, and a provider error at the end
    /// fails it.
    #[tokio::test]
    async fn a_turn_ends_at_settled_and_takes_the_last_answers_outcome() {
        let dir = tempfile::tempdir().unwrap();
        let said = |reason: &str| {
            format!(
                r#"{{"type":"message_end","message":{{"role":"assistant","content":[{{"type":"text","text":"hi"}}],"stopReason":"{reason}","errorMessage":"boom (401)"}}}}"#
            )
        };
        let script = format!(
            "read line\nprintf '%s\\n' '{STATE}'\nread line\nprintf '%s\\n' '{{\"id\":\"omar-2\",\"type\":\"response\",\"command\":\"prompt\",\"success\":true,\"data\":{{\"disposition\":\"started\"}}}}' '{}' '{{\"type\":\"agent_end\"}}' '{}' '{{\"type\":\"agent_settled\",\"aborted\":false}}'\nread line\nprintf '%s\\n' '{}' '{{\"type\":\"agent_settled\",\"aborted\":false}}'\ncat >/dev/null\n",
            said("error"),
            said("stop"),
            said("error"),
        );
        let (config, context) = fake(dir.path(), &script);
        let queue = queue(dir.path());
        let sessions = Sessions {
            queue: &queue,
            context: &context,
            backend: "pi",
            file: dir.path().join("session"),
        };
        let mut pi = Pi::start(&config, &context, &sessions).await.unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.path().join("session")).unwrap(),
            "other"
        );
        // A retried error that then succeeds is a clean turn.
        crate::backend::runner::turn(
            &mut pi,
            "one",
            &sessions,
            None,
            &mut crate::backend::runner::TurnIo::test().0,
        )
        .await
        .unwrap();
        let error = crate::backend::runner::turn(
            &mut pi,
            "two",
            &sessions,
            None,
            &mut crate::backend::runner::TurnIo::test().0,
        )
        .await
        .unwrap_err();
        let _ = pi.engine.child.kill().await;
        assert!(error.to_string().contains("omar connect pi"), "{error:#}");
    }

    /// A steer goes out as `steer`, an extension's confirm waits for the
    /// operator's answer, and an interrupt is `abort`, after which the
    /// settled turn ends cleanly.
    #[tokio::test]
    async fn steer_confirm_and_abort_use_the_protocol() {
        use crate::backend::events::Event;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let log = shell_single_quote(&log.to_string_lossy());
        let script = format!(
            r#"read l; echo "$l" >> {log}
echo '{{"id":"omar-1","type":"response","command":"prompt","success":true,"data":{{"disposition":"started"}}}}'
echo '{{"type":"extension_ui_request","id":"u1","method":"confirm","title":"Allow bash?","message":"rm x"}}'
read l; echo "$l" >> {log}
echo '{{"id":"omar-2","type":"response","command":"steer","success":true}}'
read l; echo "$l" >> {log}
read l; echo "$l" >> {log}
echo '{{"type":"agent_settled","aborted":true}}'
cat >/dev/null
"#
        );
        let (config, context) = fake(dir.path(), &script);
        let queue = queue(dir.path());
        let sessions = Sessions {
            queue: &queue,
            context: &context,
            backend: "pi",
            file: dir.path().join("session"),
        };
        let mut pi = Pi {
            engine: Engine::start(&config.command, &config, &context).unwrap(),
            next_id: 0,
            refused: None,
            mapper: Default::default(),
            host_approvals: true,
            turn: Turn::default(),
        };
        let (mut io, controls, _events) = crate::backend::runner::TurnIo::test();
        let pause = || tokio::time::sleep(std::time::Duration::from_millis(300));
        let (result, ()) = tokio::join!(
            crate::backend::runner::turn(&mut pi, "go", &sessions, None, &mut io),
            async {
                pause().await;
                controls
                    .send(crate::backend::runner::Control::steer("s1", "also X"))
                    .unwrap();
                pause().await;
                controls
                    .send(crate::backend::runner::Control::approve("u1", true))
                    .unwrap();
                pause().await;
                controls
                    .send(crate::backend::runner::Control::interrupt())
                    .unwrap();
            }
        );
        let _ = pi.engine.child.kill().await;
        result.unwrap();
        let sent: Vec<Value> = std::fs::read_to_string(dir.path().join("log"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(sent[0]["type"], "prompt");
        assert_eq!(
            sent[1],
            json!({"type":"steer","message":"also X","id":"omar-2"})
        );
        assert_eq!(
            sent[2],
            json!({"type":"extension_ui_response","id":"u1","confirmed":true})
        );
        assert_eq!(sent[3], json!({"type":"abort","id":"omar-3"}));
        let events = io.recorded();
        for wanted in [
            Event::User {
                id: "s1".into(),
                text: "also X".into(),
                origin: "steer".into(),
            },
            Event::ApprovalResolution {
                id: "u1".into(),
                decision: "allow".into(),
                by: "operator".into(),
            },
            Event::status("idle", Some("interrupted".into())),
        ] {
            assert!(events.contains(&wanted), "{wanted:?} not in {events:?}");
        }
    }

    #[test]
    fn a_line_that_names_no_conversation_may_resume_the_saved_one() {
        assert!(!opens_a_session("pi --approve --session-dir /s -e x"));
        for line in [
            "pi --session /s/a.jsonl",
            "pi --session=/s/a.jsonl",
            "pi --no-session --session-id abc",
            "pi -c",
        ] {
            assert!(opens_a_session(line), "{line}");
        }
    }

    #[test]
    fn the_launch_line_adds_only_rpc_mode() {
        assert_eq!(
            launch_line("pi --approve -e 'x'"),
            "pi --approve -e 'x' --mode rpc"
        );
    }
}
