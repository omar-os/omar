//! Claude Code: print mode's stream-json protocol (`claude -p --input-format
//! stream-json --output-format stream-json --verbose`). One long-lived
//! process, a user message per turn, each turn ended by a `result` event.
//! Print mode shows no dialog (workspace trust, bypass-permissions warning),
//! so nothing on screen can hold a workflow agent.

use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::backend::driver::Driver;
use crate::backend::driver::{Capabilities, Kind, MidTurn, Support};
use crate::backend::runner::{Config, Engine, Sessions};
use crate::backend::tool_line::{first_line, summary, text_of, Calls};
use crate::manager::{shell_single_quote, McpLaunchContext};

/// The flags that put Claude Code in its machine protocol, appended to the
/// launch line `Claude::launch_command` built.
pub(crate) const PROTOCOL_FLAGS: &str =
    "-p --input-format stream-json --output-format stream-json --verbose --include-partial-messages";

/// Asks Claude Code to route its permission prompts to the runner, which
/// shows them in Mission Control. Only for agents an operator chats with: a
/// workflow agent nobody watches keeps print mode's default, a refusal.
pub(crate) const HOST_APPROVALS: &str = "--permission-prompt-tool stdio";

pub(crate) struct Claude {
    engine: Engine,
    mapper: super::events::Mapper,
    /// The conversation this process was opened on.
    session: String,
    /// Whether the conversation must stay the one OMAR chose: an attempt's.
    pinned: bool,
    /// The turn in progress.
    turn: Turn,
}

/// What one turn has seen so far.
#[derive(Default)]
struct Turn {
    /// Claude Code's own error on an assistant message.
    error: Option<String>,
    calls: Calls,
    interrupted: bool,
    /// Approvals asked and not yet answered: request id → the tool input.
    asked: std::collections::HashMap<String, Value>,
}

/// Claude Code in print mode's stream-json protocol, as audited.
pub(crate) const CLAUDE: Capabilities = Capabilities {
    backend: "claude",
    audited: "2.1.353, 2.1.274",
    stream: &[Kind::Message, Kind::ToolCall, Kind::ToolResult, Kind::FileChange, Kind::Usage],
    stream_gaps: "thinking text only with `showThinkingSummaries`, which OMAR sets (seen live, not in the 2.1.353 recording); 2.1.274 gives thinking as token counts only",
    mid_turn: MidTurn::Steer("a stream-json user message written mid-turn joins it at the next step (2.1.353)"),
    interrupt: Support::Yes("`control_request` `interrupt`"),
    approvals: Support::Yes("`--permission-prompt-tool stdio`: `can_use_tool` control requests"),
    resume: Support::Yes("`--resume <session>`"),
    mcp: Support::Yes(""),
    hooks: Support::Yes("settings hooks run in print mode"),
    sign_in: Support::Yes("`claude auth login` prints a URL and reads the code from stdin"),
};

impl Claude {
    pub(crate) async fn start(
        config: &Config,
        context: &McpLaunchContext,
        sessions: &Sessions<'_>,
    ) -> Result<Self> {
        let home = config_dir();
        let saved = sessions.current().await;
        let (session, resume) = match (sessions.attempt(), saved) {
            // A restarted attempt would resume what it already said, which
            // the attempt's own check cannot tell from a new conversation.
            (Some(_), Some(_)) => bail!("an attempt's protocol runner cannot restart"),
            (Some(attempt), None) => (attempt.native_session.clone(), false),
            // An ephemeral worker keeps no transcript, so there may be
            // nothing to resume.
            (None, Some(saved)) if transcript(home.as_deref(), &saved).is_some() => (saved, true),
            (None, _) => (uuid::Uuid::new_v4().to_string(), false),
        };
        // Print mode reopens an id it already has instead of refusing it, so
        // a new conversation is proven here: no transcript carries its id.
        if !resume {
            if let Some(path) = transcript(home.as_deref(), &session) {
                bail!(
                    "Claude conversation {session} already exists ({}); refusing to reuse it",
                    path.display()
                );
            }
        }
        sessions.record(&session).await?;
        let mut command = launch_line(&config.command, &session, resume);
        if context.topology.is_none() {
            command = format!("{command} {HOST_APPROVALS}");
        }
        Ok(Self {
            engine: Engine::start(&command, config, context)?,
            // A new conversation's running cost starts at nothing; a resumed
            // one's is not known until its first turn reports it.
            mapper: super::events::Mapper::starting_at((!resume).then_some(0.0)),
            session,
            pinned: sessions.attempt().is_some(),
            turn: Turn::default(),
        })
    }
}

/// The runner's whole command: the worker's line, in print mode, on `session`.
pub(crate) fn launch_line(command: &str, session: &str, resume: bool) -> String {
    format!(
        "{command} {PROTOCOL_FLAGS} {} {}",
        if resume { "--resume" } else { "--session-id" },
        shell_single_quote(session)
    )
}

/// Claude Code's configuration directory, where its transcripts are.
fn config_dir() -> Option<PathBuf> {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(dirs::home_dir()?.join(".claude")))
}

/// A conversation's transcript, under whichever project directory holds it.
fn transcript(home: Option<&Path>, session: &str) -> Option<PathBuf> {
    let projects = std::fs::read_dir(home?.join("projects")).ok()?;
    projects
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path().join(format!("{session}.jsonl")))
        .find(|path| path.is_file())
}

/// What one stream-json event means to the turn in progress.
#[derive(Debug, PartialEq)]
pub(crate) enum Step {
    /// `system/init`: the conversation this turn runs in, and its model.
    Session { id: String, model: Option<String> },
    /// Text the model wrote.
    Say(String),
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
    /// Claude Code's own error on an assistant message, such as
    /// `authentication_failed`: the turn's `result` follows.
    Error(String),
    /// `result`: the turn is over. `Err` holds what Claude Code said.
    End(Result<(), String>),
}

/// The steps in one event. Unknown events (rate limits, hook progress,
/// thinking-token counts) mean nothing to the turn.
pub(crate) fn steps(event: &Value) -> Vec<Step> {
    let content = || event["message"]["content"].as_array().into_iter().flatten();
    match event["type"].as_str() {
        Some("system") if event["subtype"] == "init" => event["session_id"]
            .as_str()
            .map(|id| Step::Session {
                id: id.to_owned(),
                model: event["model"].as_str().map(str::to_owned),
            })
            .into_iter()
            .collect(),
        Some("assistant") => {
            let mut steps: Vec<_> = event["error"]
                .as_str()
                .map(|error| Step::Error(error.to_owned()))
                .into_iter()
                .collect();
            for block in content() {
                match block["type"].as_str() {
                    Some("text") => steps.extend(
                        block["text"]
                            .as_str()
                            .filter(|text| !text.is_empty())
                            .map(|text| Step::Say(text.to_owned())),
                    ),
                    Some("tool_use") => {
                        let name = block["name"].as_str().unwrap_or("tool");
                        steps.push(Step::Tool {
                            id: block["id"].as_str().unwrap_or_default().to_owned(),
                            name: name.to_owned(),
                            input: summary(name, &block["input"]),
                        })
                    }
                    _ => {}
                }
            }
            steps
        }
        Some("user") => content()
            .filter(|block| block["type"] == "tool_result")
            .map(|block| Step::ToolDone {
                id: block["tool_use_id"].as_str().unwrap_or_default().to_owned(),
                outcome: if block["is_error"] == true {
                    Err(first_line(&text_of(&block["content"])))
                } else {
                    Ok(())
                },
            })
            .collect(),
        Some("result") => vec![Step::End(if event["is_error"] == true {
            Err(event["result"]
                .as_str()
                .map(str::to_owned)
                .or_else(|| event["errors"].as_array().map(|e| json!(e).to_string()))
                .unwrap_or_else(|| {
                    format!(
                        "{} ({})",
                        event["subtype"].as_str().unwrap_or("error"),
                        event["terminal_reason"].as_str().unwrap_or("unknown")
                    )
                }))
        } else {
            Ok(())
        })],
        _ => Vec::new(),
    }
}

/// The failure a turn ends with, worded for the operator who reads the pane.
pub(crate) fn failure(error: Option<&str>, said: &str) -> String {
    match error {
        Some("authentication_failed") => format!(
            "Claude Code is not signed in ({said}); sign it in with `omar connect`, then relaunch the agent"
        ),
        Some(error) => format!("Claude Code turn failed: {error}: {said}"),
        None => format!("Claude Code turn failed: {said}"),
    }
}

impl Claude {
    /// Answer the approval `id` asked over the control protocol.
    async fn answer(&mut self, id: &str, allow: bool, input: Value) -> Result<()> {
        let response = if allow {
            json!({"behavior":"allow","updatedInput":input})
        } else {
            json!({"behavior":"deny","message":"The operator denied this in Mission Control."})
        };
        self.engine
            .write(json!({"type":"control_response","response":{"subtype":"success","request_id":id,"response":response}}))
            .await
    }
}

impl Driver for Claude {
    type Event = Value;
    fn capabilities(&self) -> &'static Capabilities {
        &CLAUDE
    }
    fn instructions_at_launch(&self) -> bool {
        true
    }
    async fn begin(&mut self, prompt: &str, _sessions: &Sessions<'_>) -> Result<()> {
        self.turn = Turn::default();
        self.engine
            .write(json!({"type":"user","message":{"role":"user","content":prompt}}))
            .await
    }
    async fn receive(&mut self) -> Result<Value> {
        self.engine
            .next()
            .await
            .context("Claude Code exited mid-turn")
    }
    async fn handle(
        &mut self,
        event: Value,
        sessions: &Sessions<'_>,
        mut trace: Option<&mut crate::trace::ProviderTurn>,
        io: &mut crate::backend::runner::TurnIo,
    ) -> Result<ControlFlow<()>> {
        use crate::backend::events::Event;
        for mapped in self.mapper.map(&event) {
            if let Event::ApprovalRequest {
                id, input, tool, ..
            } = &mapped
            {
                println!("? {tool} asks for approval; answer it in Mission Control");
                self.turn.asked.insert(id.clone(), input.clone());
            }
            io.emit(mapped);
        }
        for step in steps(&event) {
            match step {
                Step::Session { id, model } => {
                    if id != self.session {
                        anyhow::ensure!(
                            !self.pinned,
                            "Claude Code opened conversation {id}, not {}",
                            self.session
                        );
                        sessions.record(&id).await?;
                        self.session = id;
                    }
                    if let (Some(turn), Some(model)) = (trace.as_deref_mut(), model) {
                        turn.usage(&json!({ "model": model }));
                    }
                }
                Step::Say(text) => println!("{text}"),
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
                Step::Error(kind) => self.turn.error = Some(kind),
                Step::End(outcome) => {
                    if let Some(turn) = trace.as_deref_mut() {
                        turn.usage(&event);
                    }
                    if self.turn.interrupted {
                        io.interrupted();
                        return Ok(ControlFlow::Break(()));
                    }
                    return outcome.map(ControlFlow::Break).map_err(|said| {
                        anyhow::anyhow!(failure(self.turn.error.as_deref(), &said))
                    });
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    }
    async fn steer(&mut self, text: &str) -> Result<()> {
        self.engine
            .write(json!({"type":"user","message":{"role":"user","content":text}}))
            .await
    }
    async fn interrupt(&mut self) -> Result<()> {
        self.turn.interrupted = true;
        for (id, _) in std::mem::take(&mut self.turn.asked) {
            self.answer(&id, false, Value::Null).await?;
        }
        self.engine
            .write(json!({"type":"control_request","request_id":uuid::Uuid::new_v4().to_string(),"request":{"subtype":"interrupt"}}))
            .await
    }
    async fn answer_approval(&mut self, id: &str, allow: bool) -> Result<bool> {
        let Some(input) = self.turn.asked.remove(id) else {
            return Ok(false);
        };
        self.answer(id, allow, input).await?;
        Ok(true)
    }
    /// A background task (a Workflow, a backgrounded command) that finishes
    /// while no turn runs makes Claude Code start a turn of its own: shown
    /// like any other, and over by its `result`.
    async fn idle(
        &mut self,
        io: &mut crate::backend::runner::TurnIo,
    ) -> Result<std::process::ExitStatus> {
        use crate::backend::events::Event;
        let mut busy = false;
        loop {
            let event = match self.engine.next().await {
                Ok(event) => event,
                Err(_) => return Ok(self.engine.child.wait().await?),
            };
            // Startup's `system` and hook events are no turn: output is.
            if !busy
                && matches!(
                    event["type"].as_str(),
                    Some("assistant" | "stream_event" | "user")
                )
            {
                busy = true;
                io.emit(Event::status("busy", Some("continuing on its own".into())));
                io.mark_turn(true);
            }
            for mapped in self.mapper.map(&event) {
                io.emit(mapped);
            }
            if let Some(text) = steps(&event).into_iter().find_map(|step| match step {
                Step::Say(text) => Some(text),
                _ => None,
            }) {
                println!("{text}");
            }
            if event["type"] == "result" {
                busy = false;
                io.emit(Event::status("idle", None));
                io.mark_turn(false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A recorded stream: every line, through `steps`, in order.
    fn replay(fixture: &str) -> Vec<Step> {
        fixture
            .lines()
            .flat_map(|line| steps(&serde_json::from_str(line).unwrap()))
            .collect()
    }

    /// Recorded from Claude Code 2.1.353: two turns on one process.
    #[test]
    fn two_turns_report_the_session_text_and_a_clean_end_each() {
        let steps = replay(include_str!(
            "../../../tests/fixtures/protocol/claude/two_turns.jsonl"
        ));
        let session = Step::Session {
            id: "85eb3bcd-02fb-45cf-ad09-a6068fe88325".into(),
            model: Some("claude-haiku-5-5".into()),
        };
        assert_eq!(
            steps,
            vec![
                session,
                Step::Say("ONE".into()),
                Step::End(Ok(())),
                Step::Session {
                    id: "85eb3bcd-02fb-45cf-ad09-a6068fe88325".into(),
                    model: Some("claude-haiku-5-5".into()),
                },
                Step::Say("TWO".into()),
                Step::End(Ok(())),
            ]
        );
    }

    /// Recorded from Claude Code 2.1.353: a PostToolUse hook answering
    /// `continue: false` (OMAR's task-complete hook) ends the turn as a
    /// success, and the process takes the next turn.
    #[test]
    fn a_hook_stopped_turn_is_a_clean_end() {
        let steps = replay(include_str!(
            "../../../tests/fixtures/protocol/claude/hook_stopped.jsonl"
        ));
        let ends: Vec<_> = steps.iter().filter(|s| matches!(s, Step::End(_))).collect();
        assert_eq!(ends, [&Step::End(Ok(())), &Step::End(Ok(()))]);
        assert!(steps.contains(&Step::Tool {
            id: "toolu_01Hook".into(),
            name: "Bash".into(),
            input: "echo hi (Print hi)".into(),
        }));
        assert!(steps.contains(&Step::ToolDone {
            id: "toolu_01Hook".into(),
            outcome: Ok(())
        }));
    }

    /// A failed call ends with its error's first line, text or text blocks.
    #[test]
    fn a_failed_tool_result_carries_its_error_first_line() {
        let result = |content: Value| {
            steps(&json!({"type": "user", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t", "is_error": true, "content": content}
            ]}}))
        };
        let failed = Step::ToolDone {
            id: "t".into(),
            outcome: Err("Exit code 2".into()),
        };
        assert_eq!(result(json!("Exit code 2\nls: cannot access")), [failed]);
        let blocks = json!([{"type": "text", "text": "\nExit code 2"}]);
        assert_eq!(
            result(blocks),
            [Step::ToolDone {
                id: "t".into(),
                outcome: Err("Exit code 2".into()),
            }]
        );
    }

    /// Recorded from Claude Code 2.1.353 under an empty config directory: no
    /// sign-in is an error the operator can act on, not a silent hang.
    #[test]
    fn a_signed_out_cli_fails_the_turn_with_a_sign_in_hint() {
        let steps = replay(include_str!(
            "../../../tests/fixtures/protocol/claude/signed_out.jsonl"
        ));
        assert!(steps.contains(&Step::Error("authentication_failed".into())));
        let said = match steps.last() {
            Some(Step::End(Err(said))) => said.clone(),
            other => panic!("expected a failed end, got {other:?}"),
        };
        assert_eq!(said, "Not logged in · Please run /login");
        let message = failure(Some("authentication_failed"), &said);
        assert!(message.contains("not signed in") && message.contains("omar connect"));
    }

    /// A workflow agent whose limit is nearly spent is told, once, to save
    /// its work and end its task; the reading is kept for the run.
    #[tokio::test]
    async fn a_nearly_spent_limit_tells_a_workflow_agent_to_wrap_up_once() {
        use crate::backend::events::Event;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("config.toml"),
            "[limits]\npause_at = 85\nwrap_up_at = 95\n",
        )
        .unwrap();
        let script = dir.path().join("claude.sh");
        let seen = dir.path().join("seen");
        let limit = |used: &str| {
            format!(
                r#"printf '%s\n' '{{"type":"rate_limit_event","rate_limit_info":{{"status":"allowed","unifiedWindows":{{"five_hour":{{"utilization":{used},"resetsAt":99999999999}}}}}}}}'"#
            )
        };
        std::fs::write(
            &script,
            format!(
                r#"read line
{}
{}
read told; printf '%s\n' "$told" >> {seen}
{}
printf '%s\n' '{{"type":"result","subtype":"success"}}'
read more; printf '%s\n' "$more" >> {seen}
"#,
                limit("0.94"),
                limit("0.96"),
                limit("0.97"),
                seen = shell_single_quote(&seen.to_string_lossy())
            ),
        )
        .unwrap();
        let mut fake = crate::backend::runner::Fake::new(
            dir.path(),
            "claude",
            crate::backend::runner::sh(&script),
        );
        fake.context.topology = Some(
            serde_json::from_value(
                json!({"team": "T", "agent": "t.a", "endpoint": "", "token": ""}),
            )
            .unwrap(),
        );
        let sessions = fake.sessions();
        let mut claude = Claude {
            engine: fake.engine(),
            mapper: Default::default(),
            session: "chosen".into(),
            pinned: true,
            turn: Turn::default(),
        };
        let (mut io, _control, _log) = crate::backend::runner::TurnIo::test();
        io.limits = Some(crate::limits::Watch::new("claude", &fake.context));
        tokio::time::timeout(
            std::time::Duration::from_secs(20),
            crate::backend::runner::turn(&mut claude, "hi", &sessions, None, &mut io),
        )
        .await
        .unwrap()
        .unwrap();
        let _ = claude.engine.child.kill().await;
        let told: Vec<_> = io
            .recorded()
            .into_iter()
            .filter_map(|event| match event {
                Event::User { text, origin, .. } if origin == "steer" => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(told.len(), 1, "{told:?}");
        assert!(told[0].contains("5-hour limit is 96% used") && told[0].contains("Wrap up now"));
        let wire = std::fs::read_to_string(&seen).unwrap();
        assert_eq!(wire.lines().count(), 1, "{wire}");
        assert!(wire.contains("Wrap up now"));
        let policy = crate::limits::Policy::load(dir.path()).unwrap();
        assert!(crate::limits::pause_reason(
            policy,
            dir.path(),
            [&crate::limits::workflow_scope("claude", "", "t.a")],
            0
        )
        .unwrap()
        .contains("97%"));
    }

    /// The operator answers an approval, steers the running turn and then
    /// interrupts it: each reaches Claude Code over its protocol, and each
    /// is in the agent's events.
    #[tokio::test]
    async fn approvals_steering_and_an_interrupt_reach_a_running_turn() {
        use crate::backend::events::Event;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("claude.sh");
        let seen = dir.path().join("seen");
        std::fs::write(
            &script,
            format!(
                r#"read line
printf '%s\n' '{{"type":"system","subtype":"init","session_id":"chosen"}}'
printf '%s\n' '{{"type":"control_request","request_id":"r1","request":{{"subtype":"can_use_tool","tool_name":"Write","input":{{"file_path":"n"}}}}}}'
read answer; printf '%s\n' "$answer" >> {seen}
printf '%s\n' '{{"type":"assistant","message":{{"id":"m1","content":[{{"type":"text","text":"allowed"}}]}}}}'
read steer; printf '%s\n' "$steer" >> {seen}
printf '%s\n' '{{"type":"assistant","message":{{"id":"m2","content":[{{"type":"text","text":"steered"}}]}}}}'
read stop; printf '%s\n' "$stop" >> {seen}
printf '%s\n' '{{"type":"result","subtype":"error_during_execution","is_error":true}}'
sleep 5
"#,
                seen = shell_single_quote(&seen.to_string_lossy())
            ),
        )
        .unwrap();
        let fake = crate::backend::runner::Fake::new(
            dir.path(),
            "claude",
            crate::backend::runner::sh(&script),
        );
        let sessions = fake.sessions();
        let mut claude = Claude {
            engine: fake.engine(),
            mapper: Default::default(),
            session: "chosen".into(),
            pinned: true,
            turn: Turn::default(),
        };
        let (mut io, control, log_dir) = crate::backend::runner::TurnIo::test();
        let log = log_dir.path().join("events.jsonl");
        let events = || {
            crate::backend::events::read_all(&log)
                .into_iter()
                .map(|r| r.event)
                .collect::<Vec<_>>()
        };
        let operator = async {
            let wait_for = |want: &dyn Fn(&Event) -> bool| {
                let found = events().iter().any(want);
                found
            };
            while !wait_for(&|e| matches!(e, Event::ApprovalRequest { id, .. } if id == "r1")) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            control
                .send(crate::backend::runner::Control::approve("r1", true))
                .unwrap();
            while !wait_for(&|e| matches!(e, Event::Message { text, .. } if text == "allowed")) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            control
                .send(crate::backend::runner::Control::steer("s1", "go left"))
                .unwrap();
            while !wait_for(&|e| matches!(e, Event::Message { text, .. } if text == "steered")) {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            control
                .send(crate::backend::runner::Control::interrupt())
                .unwrap();
        };
        let (outcome, ()) = tokio::time::timeout(std::time::Duration::from_secs(20), async {
            tokio::join!(
                crate::backend::runner::turn(&mut claude, "hi", &sessions, None, &mut io),
                operator
            )
        })
        .await
        .unwrap();
        // An interrupted turn ends cleanly.
        outcome.unwrap();
        let _ = claude.engine.child.kill().await;
        let wire = std::fs::read_to_string(&seen).unwrap();
        let wire: Vec<Value> = wire
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(wire[0]["type"], "control_response");
        assert_eq!(wire[0]["response"]["request_id"], "r1");
        assert_eq!(wire[0]["response"]["response"]["behavior"], "allow");
        assert_eq!(wire[1]["type"], "user");
        assert_eq!(wire[1]["message"]["content"], "go left");
        assert_eq!(wire[2]["request"]["subtype"], "interrupt");
        let recorded = io.recorded();
        assert!(recorded.contains(&Event::resolution("r1", true, "operator")));
        assert!(recorded.contains(&Event::User {
            id: "s1".into(),
            text: "go left".into(),
            origin: "steer".into()
        }));
        assert!(recorded.contains(&Event::status("idle", Some("interrupted".into()))));
    }

    /// A turn Claude Code starts on its own between turns (a background
    /// Workflow finished) is shown, and the next turn ends at its own result.
    #[tokio::test]
    async fn a_turn_claude_starts_on_its_own_is_shown_and_not_taken_for_the_next() {
        use crate::backend::events::Event;
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("claude.sh");
        std::fs::write(
            &script,
            r#"read line
printf '%s\n' '{"type":"result","subtype":"success"}'
printf '%s\n' '{"type":"system","subtype":"hook_response"}'
sleep 0.2
printf '%s\n' '{"type":"assistant","message":{"id":"bg","content":[{"type":"text","text":"background done"}]}}'
printf '%s\n' '{"type":"result","subtype":"success"}'
read line
printf '%s\n' '{"type":"assistant","message":{"id":"two","content":[{"type":"text","text":"second answer"}]}}'
printf '%s\n' '{"type":"result","subtype":"success"}'
sleep 5
"#,
        )
        .unwrap();
        let fake = crate::backend::runner::Fake::new(
            dir.path(),
            "claude",
            crate::backend::runner::sh(&script),
        );
        let sessions = fake.sessions();
        let mut claude = Claude {
            engine: fake.engine(),
            mapper: Default::default(),
            session: "chosen".into(),
            pinned: false,
            turn: Turn::default(),
        };
        let (mut io, _control, _log) = crate::backend::runner::TurnIo::test();
        crate::backend::runner::turn(&mut claude, "one", &sessions, None, &mut io)
            .await
            .unwrap();
        // Idle for a while, as the runner is between messages.
        tokio::select! {
            _ = claude.idle(&mut io) => panic!("the backend exited"),
            _ = tokio::time::sleep(std::time::Duration::from_millis(800)) => {}
        }
        crate::backend::runner::turn(&mut claude, "two", &sessions, None, &mut io)
            .await
            .unwrap();
        let _ = claude.engine.child.kill().await;
        let texts: Vec<String> = io
            .recorded()
            .into_iter()
            .filter_map(|e| match e {
                Event::Message { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        assert_eq!(texts, ["background done", "second answer"]);
        let busy = io
            .recorded()
            .into_iter()
            .filter(|e| matches!(e, Event::Status { state, .. } if state == "busy"))
            .count();
        assert_eq!(busy, 1, "only the background turn's output says it is busy");
    }

    /// An attempt's Claude that reports some other conversation in its
    /// `system/init` fails the turn; the runner never takes its word.
    #[tokio::test]
    async fn an_attempt_in_another_conversation_fails_its_turn() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("claude.sh");
        std::fs::write(
            &script,
            "read line\nprintf '%s\\n' '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"other\"}'\n",
        )
        .unwrap();
        let fake = crate::backend::runner::Fake::new(
            dir.path(),
            "claude",
            crate::backend::runner::sh(&script),
        );
        let sessions = fake.sessions();
        let mut claude = Claude {
            engine: fake.engine(),
            mapper: Default::default(),
            session: "chosen".into(),
            pinned: true,
            turn: Turn::default(),
        };
        let error = crate::backend::runner::turn(
            &mut claude,
            "hi",
            &sessions,
            None,
            &mut crate::backend::runner::TurnIo::test().0,
        )
        .await
        .unwrap_err();
        // Reaped here, not left to tokio's orphan queue.
        let _ = claude.engine.child.kill().await;
        assert!(
            error
                .to_string()
                .contains("opened conversation other, not chosen"),
            "{error:#}"
        );
    }

    #[test]
    fn the_launch_line_opens_or_resumes_exactly_the_chosen_conversation() {
        let fresh = launch_line("claude --model 'haiku'", "abc", false);
        assert_eq!(
            fresh,
            format!("claude --model 'haiku' {PROTOCOL_FLAGS} --session-id 'abc'")
        );
        assert!(launch_line("claude", "abc", true).ends_with("--resume 'abc'"));
    }

    #[test]
    fn a_transcript_anywhere_under_projects_is_found() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(transcript(Some(dir.path()), "abc"), None);
        let project = dir.path().join("projects").join("-tmp-ws");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("abc.jsonl"), "{}").unwrap();
        assert_eq!(
            transcript(Some(dir.path()), "abc"),
            Some(project.join("abc.jsonl"))
        );
        assert_eq!(transcript(Some(dir.path()), "abd"), None);
    }
}
