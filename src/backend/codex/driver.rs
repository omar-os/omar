//! Codex: `codex app-server`'s JSON-RPC protocol on stdio, the one Codex's
//! own TUI and IDE extensions speak. One long-lived server holding one
//! thread, a `turn/start` per message, each turn ended by its
//! `turn/completed`. No terminal UI runs, so no update prompt or trust dialog
//! can hold a workflow agent.

use std::ops::ControlFlow;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use crate::backend::codex::{api_key_flags, thread_file, API_KEY_VAR};
use crate::backend::driver::Driver;
use crate::backend::driver::{Capabilities, Kind, MidTurn, Support};
use crate::backend::runner::{start_server, Config, Engine, Sessions, Started};
use crate::backend::tool_line::{first_line, summary, text_of, Calls};
use crate::manager::McpLaunchContext;

/// Whether a runner's Codex line starts its app-server (this driver), rather
/// than `codex exec` turn by turn (`exec`).
pub(crate) fn is_app_server(command: &str) -> bool {
    command.split_whitespace().any(|word| word == "app-server")
}

/// The runner's whole command: the line `Codex::launch_command` built, with
/// the vault key's provider when the pane was given one.
pub(crate) fn launch_line(command: &str, api_key: bool) -> String {
    if api_key {
        format!("{command} {}", api_key_flags())
    } else {
        command.to_string()
    }
}

pub(crate) struct Codex {
    engine: Engine,
    /// The thread every turn runs in.
    thread: String,
    mapper: super::events::Mapper,
    /// Whether approvals the server asks go to Mission Control: only for
    /// agents an operator chats with. A workflow agent nobody watches is
    /// refused, as it always was (its launch bypasses approvals anyway).
    host_approvals: bool,
    /// The turn in progress.
    turn: Turn,
}

/// What one turn has seen so far.
#[derive(Default)]
struct Turn {
    /// `turn/start`'s request id.
    request: u64,
    /// The running turn's id, once the server gives it.
    id: Option<String>,
    /// Token use reported so far: input, cached input, output.
    used: [u64; 3],
    calls: Calls,
    /// Asked before the turn had an id.
    early_steers: Vec<String>,
    early_interrupt: bool,
    interrupted: bool,
    /// Steers sent and not yet answered: request id → text.
    steering: std::collections::HashMap<u64, String>,
    /// Approvals asked and not yet answered: approval id → request id.
    asked: std::collections::HashMap<String, Value>,
}

/// `codex app-server`, as audited.
pub(crate) const CODEX: Capabilities = Capabilities {
    backend: "codex",
    audited: "0.163.0, 0.154.0",
    stream: &Kind::ALL,
    stream_gaps: "",
    mid_turn: MidTurn::Steer(
        "`turn/steer` adds to the running turn; the model reads it at its next step (0.163.0)",
    ),
    interrupt: Support::Yes("`turn/interrupt`"),
    approvals: Support::Yes("`item/*/requestApproval` server requests"),
    resume: Support::Yes("`thread/resume`"),
    mcp: Support::Yes("needs `default_tools_approval_mode`"),
    hooks: Support::Yes(
        "needs `bypass_hook_trust` in the thread config; 0.154.0 via `features.codex_hooks`",
    ),
    sign_in: Support::Yes("`codex login --device-auth`, or an API key"),
};

impl Codex {
    pub(crate) async fn start(
        config: &Config,
        context: &McpLaunchContext,
        sessions: &Sessions<'_>,
    ) -> Result<Self> {
        let instructions = std::fs::read_to_string(&config.prompt_file)?;
        let api_key = std::env::var_os(API_KEY_VAR).is_some_and(|key| !key.is_empty());
        let line = launch_line(&config.command, api_key);
        // Servers starting together on a new CODEX_HOME race to create its
        // state database, and the loser exits ("failed to initialize sqlite
        // state runtime", codex-cli 0.163): the next start finds it made.
        let mut engine = start_server("codex", async || {
            let mut engine = Engine::start(&line, config, context)?;
            Ok(match engine.rpc("initialize", json!({"clientInfo": {"name": "omar", "title": "omar", "version": env!("CARGO_PKG_VERSION")}})).await {
                Ok(_) => Started::Up(engine),
                Err(error) => {
                    let _ = engine.child.kill().await;
                    Started::Exited(error.context("Codex app-server did not start"))
                }
            })
        })
        .await?;
        engine
            .write(json!({"jsonrpc": "2.0", "method": "initialized", "params": {}}))
            .await?;
        if let Some(error) = signed_out(&engine.rpc("account/read", json!({})).await?) {
            bail!(error);
        }
        let saved = sessions.current().await;
        let mut model = None;
        let resumed = match (sessions.attempt(), saved) {
            // A restarted attempt would resume what it already said.
            (Some(_), Some(_)) => bail!("an attempt's protocol runner cannot restart"),
            (None, Some(saved)) => {
                let reply = engine
                    .rpc(
                        "thread/resume",
                        json!({"threadId": saved, "developerInstructions": instructions, "config": thread_config(&config.command)}),
                    )
                    .await;
                match reply {
                    Ok(reply) => {
                        model = reply["model"].as_str().map(str::to_owned);
                        Some(thread_id(&reply)?)
                    }
                    // An ephemeral worker's thread ends with its server.
                    Err(error) => {
                        eprintln!(
                            "Cannot resume Codex thread {saved} ({error:#}); starting a new one"
                        );
                        None
                    }
                }
            }
            (_, None) => None,
        };
        let thread = match resumed {
            Some(thread) => thread,
            None => {
                // An ephemeral thread keeps no rollout, so an ephemeral
                // worker leaves nothing behind to forget.
                let reply = engine
                    .rpc(
                        "thread/start",
                        json!({
                            "developerInstructions": instructions,
                            "ephemeral": crate::backend::ephemeral_worker(context),
                            "config": thread_config(&config.command),
                        }),
                    )
                    .await?;
                // What the server said of the thread, for OMAR to show it
                // new (`Codex::prove_fresh`) once it reads the id.
                crate::manager::write_private_file(
                    &thread_file(&config.socket),
                    reply["thread"].to_string().as_bytes(),
                )?;
                model = reply["model"].as_str().map(str::to_owned);
                thread_id(&reply)?
            }
        };
        sessions.record(&thread).await?;
        Ok(Self {
            engine,
            mapper: super::events::Mapper::new(&thread, model),
            thread,
            host_approvals: context.topology.is_none(),
            turn: Turn::default(),
        })
    }
}

/// The thread's config overrides. The app-server ignores the top-level
/// `--dangerously-bypass-hook-trust` (and `-c bypass_hook_trust`), and runs
/// the project's hooks only when the thread itself is told so (codex-cli
/// 0.154 and 0.163).
fn thread_config(command: &str) -> Value {
    if command
        .split_whitespace()
        .any(|word| word == crate::backend::codex::HOOK_TRUST)
    {
        json!({"bypass_hook_trust": true})
    } else {
        json!({})
    }
}

fn thread_id(reply: &Value) -> Result<String> {
    Ok(reply["thread"]["id"]
        .as_str()
        .filter(|id| !id.is_empty())
        .context("Codex app-server gave no thread id")?
        .to_owned())
}

const SIGN_IN: &str = "sign it in with `omar connect codex`, then relaunch the agent";

/// `account/read`'s answer, when it says Codex cannot reach its model: no
/// account where the provider needs OpenAI's sign-in. A provider with its own
/// key (the vault's, a local model) needs none.
pub(crate) fn signed_out(account: &Value) -> Option<String> {
    (account["account"].is_null() && account["requiresOpenaiAuth"] == true)
        .then(|| format!("Codex is not signed in; {SIGN_IN}"))
}

/// What one app-server message means to the turn in progress on `thread`.
#[derive(Debug, PartialEq)]
pub(crate) enum Step {
    /// The model's text, as a finished message.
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
        name: String,
        outcome: Result<(), String>,
    },
    /// One model call's tokens: input, cached input, output.
    Usage([u64; 3]),
    /// `turn/completed`: the turn is over. `Err` holds Codex's error.
    End(Result<(), Value>),
}

/// The name a tool item is traced and shown under, `None` for an item that
/// is no tool call.
fn tool(item: &Value) -> Option<String> {
    let kind = item["type"].as_str()?;
    match kind {
        "mcpToolCall" | "dynamicToolCall" => Some(item["tool"].as_str().unwrap_or(kind).to_owned()),
        "commandExecution"
        | "fileChange"
        | "collabAgentToolCall"
        | "webSearch"
        | "imageGeneration" => Some(kind.to_owned()),
        _ => None,
    }
}

/// What a tool item was asked, in the shape `summary` reads.
fn input(item: &Value) -> Value {
    match item["type"].as_str() {
        Some("mcpToolCall" | "dynamicToolCall") => item["arguments"].clone(),
        Some("commandExecution") => json!({"command": item["command"]}),
        Some("webSearch") => json!({"query": item["query"]}),
        Some("fileChange") => json!({"path": item["changes"][0]["path"]}),
        _ => Value::Null,
    }
}

/// A failed tool item's error: its message, its result, or a command's
/// output or exit code.
fn error(item: &Value) -> String {
    let said = [
        item["error"]["message"].as_str().map(str::to_owned),
        item["error"].as_str().map(str::to_owned),
        Some(text_of(&item["result"]["content"])),
        item["aggregatedOutput"].as_str().map(str::to_owned),
        item["exitCode"].as_i64().map(|code| format!("exit {code}")),
    ];
    first_line(
        &said
            .into_iter()
            .flatten()
            .find(|text| !text.trim().is_empty())
            .unwrap_or_default(),
    )
}

/// The steps in one notification. Others (status changes, MCP startup,
/// deltas, another thread's events) mean nothing to the turn.
pub(crate) fn steps(message: &Value, thread: &str) -> Vec<Step> {
    let params = &message["params"];
    if params["threadId"] != thread {
        return Vec::new();
    }
    let item = &params["item"];
    match message["method"].as_str() {
        Some("item/started") => tool(item)
            .map(|name| Step::Tool {
                id: item["id"].as_str().unwrap_or_default().to_owned(),
                input: summary(&name, &input(item)),
                name,
            })
            .into_iter()
            .collect(),
        Some("item/completed") if item["type"] == "agentMessage" => item["text"]
            .as_str()
            .filter(|text| !text.is_empty())
            .map(|text| Step::Say(text.to_owned()))
            .into_iter()
            .collect(),
        Some("item/completed") => tool(item)
            .map(|name| Step::ToolDone {
                id: item["id"].as_str().unwrap_or_default().to_owned(),
                name,
                outcome: match item["status"].as_str() {
                    Some("failed" | "declined") => Err(error(item)),
                    _ => Ok(()),
                },
            })
            .into_iter()
            .collect(),
        Some("thread/tokenUsage/updated") => {
            let last = &params["tokenUsage"]["last"];
            vec![Step::Usage(
                ["inputTokens", "cachedInputTokens", "outputTokens"]
                    .map(|key| last[key].as_u64().unwrap_or(0)),
            )]
        }
        Some("turn/completed") => {
            let turn = &params["turn"];
            vec![Step::End(match turn["status"].as_str() {
                // Interrupted by the operator: the turn is over, not failed.
                Some("completed" | "interrupted") => Ok(()),
                _ => Err(turn["error"].clone()),
            })]
        }
        _ => Vec::new(),
    }
}

/// The failure a turn ends with, worded for the operator who reads the pane.
pub(crate) fn failure(error: &Value) -> String {
    let said = error["message"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| error.to_string());
    let info = &error["codexErrorInfo"];
    let unauthorized = info == "unauthorized"
        || info
            .as_object()
            .into_iter()
            .flat_map(|variants| variants.values())
            .any(|variant| variant["httpStatusCode"] == 401);
    if unauthorized {
        format!("Codex is not signed in ({said}); {SIGN_IN}")
    } else {
        format!("Codex turn failed: {said}")
    }
}

/// Approval requests the host can answer, by method: their answer is a
/// `decision` of `accept` or `decline`.
const APPROVALS: &[&str] = &[
    "item/commandExecution/requestApproval",
    "item/fileChange/requestApproval",
];

impl Codex {
    /// Send a request whose answer the turn loop reads, by its id.
    async fn request(&mut self, method: &str, params: Value) -> Result<u64> {
        self.engine.next_id += 1;
        let id = self.engine.next_id;
        self.engine
            .write(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;
        Ok(id)
    }

    async fn answer(&mut self, id: &Value, allow: bool) -> Result<()> {
        let decision = if allow { "accept" } else { "decline" };
        self.engine
            .write(json!({"jsonrpc": "2.0", "id": id, "result": {"decision": decision}}))
            .await
    }

    /// `turn/steer` on the running turn `turn`, remembered until answered.
    async fn send_steer(&mut self, turn: &str, text: String) -> Result<()> {
        let sent = self.request(
            "turn/steer",
            json!({"threadId": self.thread, "expectedTurnId": turn, "input": [{"type": "text", "text": text}]}),
        )
        .await?;
        self.turn.steering.insert(sent, text);
        Ok(())
    }
}

impl Driver for Codex {
    type Event = Value;
    fn capabilities(&self) -> &'static Capabilities {
        &CODEX
    }
    fn instructions_at_launch(&self) -> bool {
        true
    }
    async fn begin(&mut self, prompt: &str, _sessions: &Sessions<'_>) -> Result<()> {
        let request = self
            .request(
                "turn/start",
                json!({"threadId": self.thread, "input": [{"type": "text", "text": prompt}]}),
            )
            .await?;
        self.turn = Turn {
            request,
            ..Default::default()
        };
        Ok(())
    }
    async fn receive(&mut self) -> Result<Value> {
        self.engine
            .next()
            .await
            .context("Codex app-server exited mid-turn")
    }
    async fn handle(
        &mut self,
        message: Value,
        sessions: &Sessions<'_>,
        mut trace: Option<&mut crate::trace::ProviderTurn>,
        io: &mut crate::backend::runner::TurnIo,
    ) -> Result<ControlFlow<()>> {
        use crate::backend::events::Event;
        if message.get("method").is_none() {
            let id = message["id"].as_u64();
            if id == Some(self.turn.request) {
                if let Some(error) = message.get("error") {
                    bail!("Codex refused the turn: {error}");
                }
                if self.turn.id.is_none() {
                    self.turn.id = message["result"]["turn"]["id"].as_str().map(str::to_owned);
                }
            } else if let Some(text) = id.and_then(|id| self.turn.steering.remove(&id)) {
                // The turn ended before the steer reached it: it waits
                // for the next turn instead.
                if let Some(error) = message.get("error") {
                    eprintln!("[codex] steer not delivered ({error}); queued for the next turn");
                    sessions.queue.push(text, true).await?;
                }
            }
            if let Some(turn) = self.turn.id.clone() {
                for text in std::mem::take(&mut self.turn.early_steers) {
                    self.send_steer(&turn, text).await?;
                }
                if std::mem::take(&mut self.turn.early_interrupt) {
                    self.request(
                        "turn/interrupt",
                        json!({"threadId": self.thread, "turnId": turn}),
                    )
                    .await?;
                }
            }
            return Ok(ControlFlow::Continue(()));
        }
        if message["method"] == "turn/started"
            && message["params"]["threadId"] == self.thread.as_str()
            && self.turn.id.is_none()
        {
            self.turn.id = message["params"]["turn"]["id"].as_str().map(str::to_owned);
        }
        let mapped = self.mapper.map(&message);
        if let Some(id) = message.get("id") {
            let method = message["method"].as_str().unwrap_or("?");
            let approval = mapped.iter().find_map(|event| match event {
                Event::ApprovalRequest { id, tool, .. } => Some((id.clone(), tool.clone())),
                _ => None,
            });
            match approval {
                Some((key, tool))
                    if self.host_approvals
                        && APPROVALS.contains(&method)
                        && !self.turn.interrupted =>
                {
                    println!("? {tool} asks for approval; answer it in Mission Control");
                    io.emit_all(mapped);
                    self.turn.asked.insert(key, id.clone());
                }
                _ => {
                    // Approvals and questions are for a person. A workflow agent
                    // is launched not to need them; whatever asks is refused.
                    println!("[OMAR refused Codex request {method}]");
                    io.emit_all(mapped);
                    if let Some((key, _)) = approval {
                        self.answer(id, false).await?;
                        io.emit(Event::ApprovalResolution {
                            id: key,
                            decision: "deny".into(),
                            by: "policy".into(),
                        });
                    } else {
                        self.engine
                            .write(json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32601, "message": "OMAR workflow agents answer no requests"}}))
                            .await?;
                    }
                }
            }
            return Ok(ControlFlow::Continue(()));
        }
        io.emit_all(mapped);
        for step in steps(&message, &self.thread) {
            match step {
                Step::Say(text) => println!("{text}"),
                Step::Tool { id, name, input } => {
                    self.turn
                        .calls
                        .start(&id, &name, &input, trace.as_deref_mut());
                }
                Step::ToolDone { id, name, outcome } => {
                    self.turn
                        .calls
                        .end(&id, &name, outcome, trace.as_deref_mut());
                }
                Step::Usage(call) => {
                    for (sum, n) in self.turn.used.iter_mut().zip(call) {
                        *sum += n;
                    }
                }
                Step::End(outcome) => {
                    if let Some(turn) = trace.as_deref_mut() {
                        let [input, cached, output] = self.turn.used;
                        turn.usage(&json!({"usage": {"input_tokens": input, "cached_input_tokens": cached, "output_tokens": output}}));
                    }
                    // Approvals the turn ended without: nobody can answer them now.
                    for (id, _) in self.turn.asked.drain() {
                        io.emit(Event::ApprovalResolution {
                            id,
                            decision: "deny".into(),
                            by: "cancelled".into(),
                        });
                    }
                    if self.turn.interrupted || message["params"]["turn"]["status"] == "interrupted"
                    {
                        println!("[interrupted]");
                        io.emit(Event::status("idle", Some("interrupted".into())));
                    }
                    return outcome
                        .map(ControlFlow::Break)
                        .map_err(|error| anyhow::anyhow!(failure(&error)));
                }
            }
        }
        Ok(ControlFlow::Continue(()))
    }
    /// `turn/steer` on the running turn, or once the server names it.
    async fn steer(&mut self, text: &str) -> Result<()> {
        match self.turn.id.clone() {
            Some(turn) => self.send_steer(&turn, text.to_owned()).await,
            None => {
                self.turn.early_steers.push(text.to_owned());
                Ok(())
            }
        }
    }
    async fn interrupt(&mut self, io: &mut crate::backend::runner::TurnIo) -> Result<()> {
        use crate::backend::events::Event;
        self.turn.interrupted = true;
        for (id, request) in std::mem::take(&mut self.turn.asked) {
            self.answer(&request, false).await?;
            io.emit(Event::ApprovalResolution {
                id,
                decision: "deny".into(),
                by: "cancelled".into(),
            });
        }
        match self.turn.id.clone() {
            Some(turn) => {
                self.request(
                    "turn/interrupt",
                    json!({"threadId": self.thread, "turnId": turn}),
                )
                .await?;
            }
            None => self.turn.early_interrupt = true,
        }
        Ok(())
    }
    async fn answer_approval(&mut self, id: &str, allow: bool) -> Result<bool> {
        let Some(request) = self.turn.asked.remove(id) else {
            return Ok(false);
        };
        self.answer(&request, allow).await?;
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

    const THREAD: &str = "01a2916a-aba3-7cc2-a6cf-86078f8283fc";

    /// A recorded stream: every line, through `steps`, in order.
    fn replay(fixture: &str, thread: &str) -> Vec<Step> {
        fixture
            .lines()
            .flat_map(|line| steps(&serde_json::from_str(line).unwrap(), thread))
            .collect()
    }

    fn usage(input: u64, output: u64) -> Step {
        Step::Usage([input, 0, output])
    }

    /// Recorded from codex-cli 0.163.0: two turns on one thread.
    #[test]
    fn two_turns_say_their_text_and_end_cleanly_each() {
        let steps = replay(
            include_str!("../../../tests/fixtures/protocol/codex/two_turns.jsonl"),
            THREAD,
        );
        assert_eq!(
            steps,
            vec![
                Step::Say("ONE".into()),
                usage(5, 3),
                Step::End(Ok(())),
                Step::Say("TWO".into()),
                usage(5, 3),
                Step::End(Ok(())),
            ]
        );
        // Another thread's events (a subagent's) never end this turn.
        assert_eq!(
            replay(
                include_str!("../../../tests/fixtures/protocol/codex/two_turns.jsonl"),
                "other"
            ),
            vec![]
        );
    }

    /// Recorded from codex-cli 0.163.0: an MCP tool call, then a shell
    /// command, each shown and traced under its name.
    #[test]
    fn tool_calls_start_and_finish_under_their_names() {
        let steps = replay(
            include_str!("../../../tests/fixtures/protocol/codex/tools.jsonl"),
            "01a2916a-d215-7872-8071-c28faa955f11",
        );
        let tools: Vec<_> = steps
            .iter()
            .filter(|s| matches!(s, Step::Tool { .. } | Step::ToolDone { .. }))
            .collect();
        assert_eq!(
            tools,
            [
                &Step::Tool {
                    id: "call_3".into(),
                    name: "echo".into(),
                    input: "hi".into(),
                },
                &Step::ToolDone {
                    id: "call_3".into(),
                    name: "echo".into(),
                    outcome: Ok(())
                },
                &Step::Tool {
                    id: "call_5".into(),
                    name: "commandExecution".into(),
                    input: "/bin/bash -lc 'echo shell-ok'".into(),
                },
                &Step::ToolDone {
                    id: "call_5".into(),
                    name: "commandExecution".into(),
                    outcome: Ok(())
                },
            ]
        );
        let ends = steps.iter().filter(|s| matches!(s, Step::End(_))).count();
        assert_eq!(ends, 2);
    }

    /// A failed item ends with its error, or a command's output or exit code.
    #[test]
    fn a_failed_tool_item_carries_its_error_first_line() {
        let done = |item: Value| {
            steps(
                &json!({"method": "item/completed", "params": {"threadId": THREAD, "item": item}}),
                THREAD,
            )
        };
        let outcome = |item: Value| match done(item).pop() {
            Some(Step::ToolDone { outcome, .. }) => outcome,
            other => panic!("expected a tool end, got {other:?}"),
        };
        assert_eq!(
            outcome(
                json!({"type": "mcpToolCall", "id": "c", "tool": "echo", "status": "failed", "error": {"message": "no such server\nretry"}})
            ),
            Err("no such server".into())
        );
        assert_eq!(
            outcome(
                json!({"type": "commandExecution", "id": "c", "status": "failed", "aggregatedOutput": "ls: nope\n", "exitCode": 2})
            ),
            Err("ls: nope".into())
        );
        assert_eq!(
            outcome(
                json!({"type": "commandExecution", "id": "c", "status": "failed", "aggregatedOutput": "", "exitCode": 2})
            ),
            Err("exit 2".into())
        );
    }

    /// Recorded from codex-cli 0.163.0 under an empty CODEX_HOME: the server
    /// says so before any turn, and a turn sent anyway fails, after its
    /// retries, with OpenAI's 401. Both read as a sign-in to do.
    #[test]
    fn a_signed_out_codex_fails_with_a_sign_in_hint() {
        let recorded =
            json!({"account": null, "requiresOpenaiAuth": true, "workspaceRouting": null});
        let said = signed_out(&recorded).unwrap();
        assert!(said.contains("not signed in") && said.contains("omar connect codex"));
        // A provider with its own key needs no account.
        assert_eq!(
            signed_out(&json!({"account": null, "requiresOpenaiAuth": false})),
            None
        );
        let steps = replay(
            include_str!("../../../tests/fixtures/protocol/codex/signed_out.jsonl"),
            "01a2916a-e0fd-75b0-9a87-7574154dafa1",
        );
        let error = match steps.last() {
            Some(Step::End(Err(error))) => error.clone(),
            other => panic!("expected a failed end, got {other:?}"),
        };
        let message = failure(&error);
        assert!(
            message.contains("not signed in") && message.contains("omar connect codex"),
            "{message}"
        );
        assert_eq!(
            failure(&json!({"message": "boom", "codexErrorInfo": "serverOverloaded"})),
            "Codex turn failed: boom"
        );
    }

    /// A server that exits before it answers `initialize` (one that lost
    /// the race to create a new CODEX_HOME's state database) is started
    /// again, and the runner goes on to open its thread.
    #[tokio::test]
    async fn a_server_that_exits_at_startup_is_started_again() {
        let dir = tempfile::tempdir().unwrap();
        let lost = dir.path().join("lost");
        let script = dir.path().join("codex.sh");
        std::fs::write(
            &script,
            format!(
                "[ -e '{lost}' ] || {{ touch '{lost}'; echo 'failed to initialize sqlite state runtime' >&2; exit 1; }}
read l; echo '{{\"id\":1,\"result\":{{}}}}'
read l; read l; echo '{{\"id\":2,\"result\":{{\"account\":null,\"requiresOpenaiAuth\":false}}}}'
read l; echo '{{\"id\":3,\"result\":{{\"thread\":{{\"id\":\"t-1\"}}}}}}'
cat >/dev/null
",
                lost = lost.display()
            ),
        )
        .unwrap();
        std::fs::write(dir.path().join("prompt"), "instructions").unwrap();
        let context: McpLaunchContext = serde_json::from_value(json!({
            "omar_dir": dir.path(), "ea_id": 0, "session_prefix": "test",
            "default_command": "", "default_workdir": dir.path(), "health_idle_warning": 0
        }))
        .unwrap();
        let config = Config {
            backend: "codex".into(),
            command: format!(
                "sh {} app-server",
                crate::manager::shell_single_quote(&script.to_string_lossy())
            ),
            context_file: dir.path().join("context"),
            prompt_file: dir.path().join("prompt"),
            socket: dir.path().join("socket"),
            initial_session: None,
            events: None,
        };
        let queue = crate::backend::runner::Queue {
            path: dir.path().join("inbox"),
            state: tokio::sync::Mutex::new(Default::default()),
            changed: tokio::sync::Notify::new(),
        };
        let sessions = Sessions {
            queue: &queue,
            context: &context,
            backend: "codex",
            file: dir.path().join("session"),
        };
        let mut codex = Codex::start(&config, &context, &sessions).await.unwrap();
        let _ = codex.engine.child.kill().await;
        assert!(lost.exists());
        assert_eq!(codex.thread, "t-1");
        assert_eq!(sessions.current().await.as_deref(), Some("t-1"));
        assert_eq!(
            std::fs::read_to_string(thread_file(&config.socket)).unwrap(),
            r#"{"id":"t-1"}"#
        );
    }

    /// A fake app-server running `script` (which logs what it reads to
    /// `log`), and the turn's io: for the controls' tests.
    fn fake(dir: &std::path::Path, script: &str, host_approvals: bool) -> (Codex, Config) {
        let path = dir.join("codex.sh");
        std::fs::write(&path, script).unwrap();
        let context: McpLaunchContext = serde_json::from_value(json!({
            "omar_dir": dir, "ea_id": 0, "session_prefix": "test",
            "default_command": "", "default_workdir": dir, "health_idle_warning": 0
        }))
        .unwrap();
        let config = Config {
            backend: "codex".into(),
            command: format!(
                "sh {}",
                crate::manager::shell_single_quote(&path.to_string_lossy())
            ),
            context_file: dir.join("context"),
            prompt_file: dir.join("prompt"),
            socket: dir.join("socket"),
            initial_session: None,
            events: None,
        };
        let codex = Codex {
            engine: Engine::start(&config.command, &config, &context).unwrap(),
            thread: "t-1".into(),
            mapper: super::super::events::Mapper::new("t-1", Some("gpt".into())),
            host_approvals,
            turn: Turn::default(),
        };
        (codex, config)
    }

    fn lines(log: &std::path::Path) -> Vec<Value> {
        std::fs::read_to_string(log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    /// The operator's steer goes out as `turn/steer` on the running turn,
    /// an approval waits for the operator's answer, and an interrupt is
    /// `turn/interrupt`, after which the turn ends cleanly.
    #[tokio::test]
    async fn steer_approval_and_interrupt_use_the_protocol() {
        use crate::backend::events::Event;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let script = format!(
            r#"read l; echo "$l" >> '{log}'
echo '{{"id":1,"result":{{"turn":{{"id":"T"}}}}}}'
echo '{{"method":"turn/started","params":{{"threadId":"t-1","turn":{{"id":"T"}}}}}}'
echo '{{"id":0,"method":"item/commandExecution/requestApproval","params":{{"threadId":"t-1","itemId":"c","command":"touch x","cwd":"/w","reason":"writes"}}}}'
read l; echo "$l" >> '{log}'
echo '{{"id":2,"result":{{"turnId":"T"}}}}'
read l; echo "$l" >> '{log}'
read l; echo "$l" >> '{log}'
echo '{{"method":"turn/completed","params":{{"threadId":"t-1","turn":{{"id":"T","status":"interrupted"}}}}}}'
cat >/dev/null
"#,
            log = log.display()
        );
        let (mut codex, _config) = fake(dir.path(), &script, true);
        let queue = crate::backend::runner::Queue {
            path: dir.path().join("inbox"),
            state: tokio::sync::Mutex::new(Default::default()),
            changed: tokio::sync::Notify::new(),
        };
        let context: McpLaunchContext = serde_json::from_value(json!({
            "omar_dir": dir.path(), "ea_id": 0, "session_prefix": "test",
            "default_command": "", "default_workdir": dir.path(), "health_idle_warning": 0
        }))
        .unwrap();
        let sessions = Sessions {
            queue: &queue,
            context: &context,
            backend: "codex",
            file: dir.path().join("session"),
        };
        let (mut io, controls, _events) = crate::backend::runner::TurnIo::test();
        let pause = || tokio::time::sleep(std::time::Duration::from_millis(300));
        let (result, ()) = tokio::join!(
            crate::backend::runner::turn(&mut codex, "go", &sessions, None, &mut io),
            async {
                pause().await;
                controls
                    .send(crate::backend::runner::Control::steer("s1", "also X"))
                    .unwrap();
                pause().await;
                controls
                    .send(crate::backend::runner::Control::approve("0", true))
                    .unwrap();
                pause().await;
                controls
                    .send(crate::backend::runner::Control::interrupt())
                    .unwrap();
            }
        );
        let _ = codex.engine.child.kill().await;
        result.unwrap();
        let sent = lines(&log);
        assert_eq!(sent[0]["method"], "turn/start");
        assert_eq!(sent[1]["method"], "turn/steer");
        assert_eq!(sent[1]["params"]["expectedTurnId"], "T");
        assert_eq!(sent[1]["params"]["input"][0]["text"], "also X");
        assert_eq!(
            sent[2],
            json!({"jsonrpc":"2.0","id":0,"result":{"decision":"accept"}})
        );
        assert_eq!(sent[3]["method"], "turn/interrupt");
        assert_eq!(sent[3]["params"], json!({"threadId":"t-1","turnId":"T"}));
        let events = io.recorded();
        let position = |wanted: &Event| events.iter().position(|e| e == wanted);
        let steer = position(&Event::User {
            id: "s1".into(),
            text: "also X".into(),
            origin: "steer".into(),
        });
        let asked = position(&Event::ApprovalRequest {
            id: "0".into(),
            tool: "commandExecution".into(),
            input: json!({"command":"touch x","cwd":"/w","commandActions":null}),
            reason: Some("writes".into()),
        });
        let answered = position(&Event::ApprovalResolution {
            id: "0".into(),
            decision: "allow".into(),
            by: "operator".into(),
        });
        let idle = position(&Event::status("idle", Some("interrupted".into())));
        assert!(asked.is_some(), "{events:?}");
        assert!(
            asked < steer && steer < answered && answered < idle,
            "{events:?}"
        );
    }

    /// A workflow agent's server that asks anyway is refused, and the log
    /// says so.
    #[tokio::test]
    async fn a_workflow_agents_approval_is_declined_by_policy() {
        use crate::backend::events::Event;
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("log");
        let script = format!(
            r#"read l
echo '{{"id":1,"result":{{"turn":{{"id":"T"}}}}}}'
echo '{{"id":7,"method":"item/commandExecution/requestApproval","params":{{"threadId":"t-1","itemId":"c","command":"rm x"}}}}'
read l; echo "$l" >> '{log}'
echo '{{"method":"turn/completed","params":{{"threadId":"t-1","turn":{{"id":"T","status":"completed"}}}}}}'
cat >/dev/null
"#,
            log = log.display()
        );
        let (mut codex, _config) = fake(dir.path(), &script, false);
        let queue = crate::backend::runner::Queue {
            path: dir.path().join("inbox"),
            state: tokio::sync::Mutex::new(Default::default()),
            changed: tokio::sync::Notify::new(),
        };
        let context: McpLaunchContext = serde_json::from_value(json!({
            "omar_dir": dir.path(), "ea_id": 0, "session_prefix": "test",
            "default_command": "", "default_workdir": dir.path(), "health_idle_warning": 0
        }))
        .unwrap();
        let sessions = Sessions {
            queue: &queue,
            context: &context,
            backend: "codex",
            file: dir.path().join("session"),
        };
        let (mut io, _controls, _events) = crate::backend::runner::TurnIo::test();
        crate::backend::runner::turn(&mut codex, "go", &sessions, None, &mut io)
            .await
            .unwrap();
        let _ = codex.engine.child.kill().await;
        assert_eq!(
            lines(&log),
            [json!({"jsonrpc":"2.0","id":7,"result":{"decision":"decline"}})]
        );
        assert!(io.recorded().contains(&Event::ApprovalResolution {
            id: "7".into(),
            decision: "deny".into(),
            by: "policy".into(),
        }));
    }

    #[test]
    fn the_vault_key_selects_its_provider_and_nothing_else_changes() {
        let line = "codex app-server -c 'x=1'";
        assert_eq!(launch_line(line, false), line);
        let keyed = launch_line(line, true);
        assert!(keyed.starts_with(line) && keyed.contains("env_key=\"CODEX_API_KEY\""));
        assert!(is_app_server(line) && !is_app_server("codex exec 'app-server'"));
    }
}
