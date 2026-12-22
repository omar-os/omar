//! Codex's fallback when its TUI cannot attach to an app-server: one
//! `codex exec --json` process per turn, resuming the thread the first opened.

use std::ops::ControlFlow;

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use crate::backend::driver::Driver;
use crate::backend::driver::{Capabilities, Kind, MidTurn, Support};
use crate::backend::runner::{spawn, Config, Sessions};
use crate::manager::McpLaunchContext;

pub(crate) struct CodexExec<'a> {
    config: &'a Config,
    context: &'a McpLaunchContext,
    /// The turn in progress.
    turn: Option<Turn>,
}

/// One turn: its process, and whether it said it completed.
struct Turn {
    child: tokio::process::Child,
    output: tokio::io::Lines<BufReader<tokio::process::ChildStdout>>,
    completed: bool,
}

/// `codex exec --json`, Codex's fallback when no app-server runs: one
/// process per turn, so nothing reaches a turn once it started.
pub(crate) const CODEX_EXEC: Capabilities = Capabilities {
    backend: "codex exec",
    audited: "0.163.0",
    stream: &[Kind::Message, Kind::ToolCall, Kind::ToolResult, Kind::FileChange, Kind::Usage],
    stream_gaps: "reasoning is mapped but was not in the recording; a file change is its path only, no diff; usage names no model",
    mid_turn: MidTurn::Queue("`codex exec` reads its whole prompt from stdin, then closes it: nothing reaches a running turn"),
    interrupt: Support::No("`codex exec --json` takes no interrupt request"),
    approvals: Support::No("`codex exec --json` has no channel to ask the host; its launch's approval policy decides"),
    resume: Support::Yes("`codex exec resume <thread>`"),
    mcp: Support::Unaudited("same `config.toml` as the app-server"),
    hooks: Support::Unaudited("same `config.toml` as the app-server"),
    sign_in: Support::Yes("`codex login --device-auth`, or an API key"),
};

impl<'a> CodexExec<'a> {
    /// Each turn resumes the thread the first opened, which a `per`
    /// lifetime's attempt cannot be shown fresh.
    pub(crate) fn start(
        config: &'a Config,
        context: &'a McpLaunchContext,
        sessions: &Sessions<'_>,
    ) -> Result<Self> {
        if sessions.attempt().is_some() {
            crate::backend::runner::fresh_start()?;
        }
        Ok(Self {
            config,
            context,
            turn: None,
        })
    }
}

impl Driver for CodexExec<'_> {
    type Event = Option<String>;
    fn capabilities(&self) -> &'static Capabilities {
        &CODEX_EXEC
    }
    fn instructions_at_launch(&self) -> bool {
        false
    }
    async fn begin(&mut self, prompt: &str, sessions: &Sessions<'_>) -> Result<()> {
        let resume = sessions
            .current()
            .await
            .map(|session| format!(" resume {}", crate::manager::shell_single_quote(&session)))
            .unwrap_or_default();
        let command = format!("{} --json{resume} -", self.config.command);
        let mut child = spawn(&command, self.config, self.context)?;
        let mut input = child.stdin.take().context("codex stdin")?;
        input.write_all(prompt.as_bytes()).await?;
        input.shutdown().await?;
        drop(input);
        let output = BufReader::new(child.stdout.take().context("codex stdout")?).lines();
        self.turn = Some(Turn {
            child,
            output,
            completed: false,
        });
        Ok(())
    }
    /// A line of the turn's output; `None` once the process closed it.
    async fn receive(&mut self) -> Result<Option<String>> {
        let turn = self.turn.as_mut().context("no turn runs")?;
        Ok(turn.output.next_line().await?)
    }
    async fn handle(
        &mut self,
        line: Option<String>,
        sessions: &Sessions<'_>,
        trace: Option<&mut crate::trace::ProviderTurn>,
        io: &mut crate::backend::runner::TurnIo,
    ) -> Result<ControlFlow<()>> {
        let Some(line) = line else {
            let mut turn = self.turn.take().context("no turn runs")?;
            anyhow::ensure!(
                turn.child.wait().await?.success() && turn.completed,
                "Codex exec exited without completing its turn"
            );
            return Ok(ControlFlow::Break(()));
        };
        let event: Value = serde_json::from_str(&line).context("invalid Codex exec JSON")?;
        io.emit_all(map(&event));
        if let Some(turn) = trace {
            turn.codex_event(&event);
        }
        match event["type"].as_str() {
            Some("thread.started") => {
                let session = event["thread_id"]
                    .as_str()
                    .context("Codex omitted thread_id")?;
                sessions.record(session).await?;
            }
            Some("item.completed") if event["item"]["type"] == "agent_message" => {
                if let Some(text) = event["item"]["text"].as_str() {
                    println!("{text}");
                }
            }
            Some("turn.completed") => {
                if let Some(turn) = self.turn.as_mut() {
                    turn.completed = true;
                }
            }
            Some("turn.failed" | "error") => bail!("Codex exec turn failed: {event}"),
            _ => {}
        }
        Ok(ControlFlow::Continue(()))
    }
    /// Cannot steer: see [`CODEX_EXEC`]'s `mid_turn`.
    async fn steer(&mut self, _text: &str) -> Result<()> {
        Err(CODEX_EXEC.mid_turn.unsupported().into())
    }
    /// Cannot interrupt: see [`CODEX_EXEC`]'s `interrupt`.
    async fn interrupt(&mut self, _io: &mut crate::backend::runner::TurnIo) -> Result<()> {
        Err(CODEX_EXEC.interrupt.unsupported().into())
    }
    /// Never asked: see [`CODEX_EXEC`]'s `approvals`.
    async fn answer_approval(&mut self, _id: &str, _allow: bool) -> Result<bool> {
        Err(CODEX_EXEC.approvals.unsupported().into())
    }
    async fn exited(&mut self) -> Result<std::process::ExitStatus> {
        std::future::pending().await
    }
    async fn idle(
        &mut self,
        _io: &mut crate::backend::runner::TurnIo,
    ) -> Result<std::process::ExitStatus> {
        self.exited().await
    }
}

/// `codex exec --json` events deliberately not mapped.
#[cfg(test)]
const IGNORED: &[(&str, &str)] = &[
    ("thread.started", "the runner records the thread"),
    ("turn.started", "the runner reports the turn busy"),
    (
        "item.started/agent_message",
        "exec sends no deltas: the completed item carries the text",
    ),
    (
        "item.started/reasoning",
        "the completed item carries the text",
    ),
    ("item.updated/todo_list", "the completed list is reported"),
];

/// One `codex exec --json` event as OMAR [`Event`]s. Exec streams no deltas
/// and reports a file change by path and kind only (no content), so a
/// change's diff is its headers.
///
/// [`Event`]: crate::backend::events::Event
fn map(event: &Value) -> Vec<crate::backend::events::Event> {
    use crate::backend::events::Event;
    let item = &event["item"];
    let id = item["id"].as_str().unwrap_or_default();
    let text = |key: &str| item[key].as_str().unwrap_or_default().to_owned();
    match (
        event["type"].as_str().unwrap_or_default(),
        item["type"].as_str(),
    ) {
        ("item.completed", Some("agent_message")) => vec![Event::Message {
            id: id.into(),
            text: text("text"),
            delta: false,
        }],
        ("item.completed", Some("reasoning")) => vec![Event::Thinking {
            id: id.into(),
            text: text("text"),
            delta: false,
        }],
        ("item.started", Some("command_execution")) => vec![Event::ToolCall {
            id: id.into(),
            name: "commandExecution".into(),
            input: json!({"command": item["command"]}),
        }],
        ("item.completed", Some("command_execution")) => {
            let exit = item["exit_code"].as_i64();
            vec![Event::tool_result(
                id,
                &text("aggregated_output"),
                exit,
                item["status"] != "completed" || exit.is_some_and(|code| code != 0),
            )]
        }
        ("item.started", Some("file_change")) => vec![Event::ToolCall {
            id: id.into(),
            name: "fileChange".into(),
            input: json!({"changes": item["changes"]}),
        }],
        ("item.completed", Some("file_change")) => {
            let failed = item["status"] != "completed";
            let mut events = vec![Event::tool_result(id, &text("status"), None, failed)];
            if !failed {
                for change in item["changes"].as_array().into_iter().flatten() {
                    let path = change["path"].as_str().unwrap_or_default();
                    let diff = match change["kind"].as_str() {
                        Some("add") => format!("--- /dev/null\n+++ b/{path}\n"),
                        Some("delete") => format!("--- a/{path}\n+++ /dev/null\n"),
                        _ => format!("--- a/{path}\n+++ b/{path}\n"),
                    };
                    events.push(Event::file_change(Some(id), path, &diff));
                }
            }
            events
        }
        ("item.started", Some("mcp_tool_call")) => vec![Event::ToolCall {
            id: id.into(),
            name: format!(
                "mcp__{}__{}",
                item["server"].as_str().unwrap_or_default(),
                item["tool"].as_str().unwrap_or_default()
            ),
            input: item["arguments"].clone(),
        }],
        ("item.completed", Some("mcp_tool_call")) => {
            let output = match item["error"]["message"].as_str() {
                Some(error) => error.to_owned(),
                None => item["result"]["content"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|c| c["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n"),
            };
            vec![Event::tool_result(
                id,
                &output,
                None,
                item["status"] != "completed",
            )]
        }
        ("item.started", Some("web_search")) => vec![Event::ToolCall {
            id: id.into(),
            name: "webSearch".into(),
            input: json!({"query": item["query"]}),
        }],
        ("item.completed", Some("web_search")) => {
            vec![Event::tool_result(id, &text("query"), None, false)]
        }
        ("item.started" | "item.completed", Some("todo_list")) => {
            let plan: Vec<String> = item["items"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|t| {
                    let mark = if t["completed"] == true { "[x]" } else { "[ ]" };
                    format!("{mark} {}", t["text"].as_str().unwrap_or_default())
                })
                .collect();
            vec![Event::status("busy", Some(plan.join("\n")))]
        }
        ("item.completed", Some("error")) => vec![Event::Error {
            message: text("message"),
        }],
        ("turn.completed", _) => {
            let usage = &event["usage"];
            vec![Event::Usage {
                model: None,
                input_tokens: usage["input_tokens"].as_u64(),
                output_tokens: usage["output_tokens"].as_u64(),
                cost_usd: None,
            }]
        }
        ("turn.failed", _) => vec![Event::Error {
            message: event["error"]["message"]
                .as_str()
                .map_or_else(|| event["error"].to_string(), str::to_owned),
        }],
        ("error", _) => vec![Event::Error {
            message: event["message"].as_str().unwrap_or_default().to_owned(),
        }],
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::events::Event;

    fn kind(event: &Value) -> String {
        match event["item"]["type"].as_str() {
            Some(item) => format!("{}/{item}", event["type"].as_str().unwrap_or("?")),
            None => event["type"].as_str().unwrap_or("?").to_owned(),
        }
    }

    /// Recorded from `codex exec --json` (codex-cli 0.163.0): a message, a
    /// command, a file added with apply_patch, the answer and usage.
    #[test]
    fn a_recorded_exec_turn_loses_nothing() {
        let (unmapped, events) = crate::backend::runner::unmapped(
            include_str!("../../../tests/fixtures/protocol/codex/exec_full_detail.jsonl"),
            kind,
            IGNORED,
            map,
        );
        assert!(unmapped.is_empty(), "unmapped: {unmapped:?}");
        crate::backend::driver::assert_stream(&CODEX_EXEC, &events);
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolCall { name, input, .. } if name == "commandExecution" && input["command"].as_str().is_some_and(|c| c.contains("echo hi")))));
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolResult { output, exit_code: Some(0), error: false, .. } if output == "hi\n")));
        assert!(events.iter().any(|e| matches!(e,
            Event::FileChange { path, diff, .. } if path.ends_with("note.txt") && diff.starts_with("--- /dev/null"))));
        assert!(events.iter().any(|e| matches!(e,
            Event::Message { text, delta: false, .. } if text == "done")));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Usage {
                input_tokens: Some(47705),
                output_tokens: Some(83),
                ..
            }
        )));
    }

    #[test]
    fn a_failed_mcp_call_and_turn_are_errors() {
        let call = json!({"type":"item.completed","item":{"id":"i","type":"mcp_tool_call","server":"s","tool":"t",
            "arguments":{},"error":{"message":"boom"},"status":"failed"}});
        assert_eq!(map(&call), [Event::tool_result("i", "boom", None, true)]);
        let failed = json!({"type":"turn.failed","error":{"message":"quota"}});
        assert_eq!(
            map(&failed),
            [Event::Error {
                message: "quota".into()
            }]
        );
    }
}
