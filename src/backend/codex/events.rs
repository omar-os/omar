//! `codex app-server`'s notifications, mapped to OMAR's backend-neutral
//! [`Event`]s with nothing summarised away: message and reasoning text as
//! deltas then finals (keyed by the item id), every tool item with its full
//! input, a command's streamed output and its exit code, file changes as
//! unified diffs, approvals the server asks, the turn's summed usage, and
//! errors.
//!
//! The tests' `IGNORED` lists what the stream carries that the model leaves out, with
//! the reason; a recording's type that is in neither is a test failure.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::backend::events::{added_diff, deleted_diff, hunks_diff, plan_step, Event};
use crate::backend::tool_line::text_of;

/// The tool items, by `type`.
const TOOLS: &[&str] = &[
    "commandExecution",
    "fileChange",
    "mcpToolCall",
    "dynamicToolCall",
    "collabAgentToolCall",
    "subAgentActivity",
    "webSearch",
    "imageView",
    "imageGeneration",
    "functionCallOutput",
    "sleep",
];

/// A tool item's fields that describe its outcome, not its input.
const OUTCOME_FIELDS: &[&str] = &[
    "id",
    "type",
    "status",
    "result",
    "error",
    "durationMs",
    "aggregatedOutput",
    "exitCode",
    "processId",
    "contentItems",
    "success",
    "results",
    "savedPath",
    "failure",
    "output",
    "agentsStates",
];

/// Maps one thread's notifications. Another thread's (a subagent's) are not
/// this agent's turn.
pub(crate) struct Mapper {
    thread: String,
    pub(crate) model: Option<String>,
    /// Tokens since the turn began: input, output, cache read, cache write.
    used: [u64; 4],
    /// Changes of file items, by item id, for their approval requests.
    changes: HashMap<String, Value>,
    /// Tool calls started and not yet ended, in order.
    open: Vec<String>,
}

impl Mapper {
    pub(crate) fn new(thread: &str, model: Option<String>) -> Self {
        Mapper {
            thread: thread.to_owned(),
            model,
            used: [0; 4],
            changes: HashMap::new(),
            open: Vec::new(),
        }
    }

    /// The turn's usage so far.
    fn usage(&self) -> Event {
        let [input, output, read, write] = self.used;
        Event::Usage {
            model: self.model.clone(),
            input_tokens: Some(input),
            output_tokens: Some(output),
            cache_read_tokens: Some(read),
            cache_write_tokens: Some(write),
            cost_usd: None,
        }
    }

    pub(crate) fn map(&mut self, message: &Value) -> Vec<Event> {
        let params = &message["params"];
        let thread = params["threadId"]
            .as_str()
            .or(params["thread"]["id"].as_str());
        if thread.is_some_and(|thread| thread != self.thread) {
            return Vec::new();
        }
        let item = &params["item"];
        let id = || params["itemId"].as_str().unwrap_or_default().to_owned();
        let text = || params["delta"].as_str().unwrap_or_default().to_owned();
        match message["method"].as_str().unwrap_or_default() {
            "item/started" => self.started(item),
            "item/completed" => self.completed(item),
            "item/agentMessage/delta" | "item/plan/delta" => {
                vec![Event::message(id(), text(), true)]
            }
            "item/reasoning/summaryTextDelta" => vec![Event::thinking(id(), text(), true)],
            "item/reasoning/summaryPartAdded" if params["summaryIndex"].as_u64() > Some(0) => {
                vec![Event::thinking(id(), "\n\n", true)]
            }
            "item/reasoning/textDelta" => vec![Event::Thinking {
                id: format!("{}-content", id()),
                text: text(),
                delta: true,
            }],
            "item/commandExecution/outputDelta" | "item/fileChange/outputDelta" => {
                vec![Event::ToolOutput {
                    id: id(),
                    text: text(),
                }]
            }
            "item/mcpToolCall/progress" => vec![Event::ToolOutput {
                id: id(),
                text: format!("{}\n", params["message"].as_str().unwrap_or_default()),
            }],
            "item/commandExecution/terminalInteraction" => vec![Event::ToolOutput {
                id: id(),
                text: format!("> {}\n", params["stdin"].as_str().unwrap_or_default()),
            }],
            "account/rateLimits/updated" => {
                let windows = crate::limits::codex(&params["rateLimits"]);
                if windows.is_empty() {
                    return Vec::new();
                }
                vec![Event::Limits { windows }]
            }
            "thread/tokenUsage/updated" => {
                let last = &params["tokenUsage"]["last"];
                self.used[0] += last["inputTokens"].as_u64().unwrap_or(0);
                self.used[1] += last["outputTokens"].as_u64().unwrap_or(0);
                self.used[2] += last["cachedInputTokens"].as_u64().unwrap_or(0);
                self.used[3] += last["cacheWriteInputTokens"].as_u64().unwrap_or(0);
                vec![Event::UsageSoFar(Box::new(self.usage()))]
            }
            "turn/completed" => {
                // An interrupted turn ends its running tools without their
                // `item/completed`.
                let mut events: Vec<Event> = std::mem::take(&mut self.open)
                    .iter()
                    .map(|id| {
                        let status = params["turn"]["status"].as_str().unwrap_or("ended");
                        Event::tool_result(id, &format!("turn {status}"), None, true)
                    })
                    .collect();
                events.push(self.usage());
                self.used = Default::default();
                events
            }
            "turn/plan/updated" => {
                let mut plan = params["explanation"]
                    .as_str()
                    .map(|why| format!("{why}\n"))
                    .unwrap_or_default();
                for step in params["plan"].as_array().into_iter().flatten() {
                    plan += &plan_step(
                        step["status"].as_str(),
                        step["step"].as_str().unwrap_or_default(),
                    );
                }
                vec![Event::status("busy", Some(plan.trim_end().to_owned()))]
            }
            "model/rerouted" => {
                self.model = params["toModel"].as_str().map(str::to_owned);
                vec![Event::status(
                    "busy",
                    Some(format!(
                        "model rerouted from {} to {}",
                        params["fromModel"].as_str().unwrap_or("?"),
                        params["toModel"].as_str().unwrap_or("?")
                    )),
                )]
            }
            "error" => {
                let said = params["error"]["message"].as_str().unwrap_or("error");
                if params["willRetry"] == true {
                    vec![Event::status("busy", Some(format!("retrying: {said}")))]
                } else {
                    vec![Event::error(said)]
                }
            }
            "warning" | "guardianWarning" => vec![Event::status(
                "busy",
                Some(format!(
                    "warning: {}",
                    params["message"].as_str().unwrap_or_default()
                )),
            )],
            "mcpServer/startupStatus/updated" if params["status"] == "failed" => {
                vec![Event::error(format!(
                    "MCP server {} failed to start: {}",
                    params["name"].as_str().unwrap_or("?"),
                    params["error"]
                        .as_str()
                        .or(params["failureReason"].as_str())
                        .unwrap_or("unknown")
                ))]
            }
            "item/commandExecution/requestApproval" => vec![Event::ApprovalRequest {
                id: request_id(&message["id"]),
                tool: "commandExecution".into(),
                input: json!({
                    "command": params["command"],
                    "cwd": params["cwd"],
                    "commandActions": params["commandActions"],
                }),
                reason: params["reason"].as_str().map(str::to_owned),
            }],
            "item/fileChange/requestApproval" => vec![Event::ApprovalRequest {
                id: request_id(&message["id"]),
                tool: "fileChange".into(),
                input: json!({
                    "changes": self.changes.get(&id()).cloned().unwrap_or(Value::Null),
                    "grantRoot": params["grantRoot"],
                }),
                reason: params["reason"].as_str().map(str::to_owned),
            }],
            _ => Vec::new(),
        }
    }

    fn started(&mut self, item: &Value) -> Vec<Event> {
        let kind = item["type"].as_str().unwrap_or_default();
        if !TOOLS.contains(&kind) {
            return Vec::new();
        }
        let id = item["id"].as_str().unwrap_or_default().to_owned();
        if kind == "fileChange" {
            self.changes.insert(id.clone(), item["changes"].clone());
        }
        self.open.push(id.clone());
        vec![Event::ToolCall {
            id,
            name: tool_name(item),
            input: tool_input(item),
        }]
    }

    fn completed(&mut self, item: &Value) -> Vec<Event> {
        let id = item["id"].as_str().unwrap_or_default();
        self.open.retain(|open| open != id);
        let status = item["status"].as_str();
        let failed = matches!(status, Some("failed" | "declined"));
        match item["type"].as_str().unwrap_or_default() {
            "agentMessage" | "plan" => {
                final_text(item, "text", |id, text| Event::message(id, text, false))
            }
            "exitedReviewMode" => {
                final_text(item, "review", |id, text| Event::message(id, text, false))
            }
            "reasoning" => {
                let join = |key: &str| {
                    item[key]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>()
                        .join("\n\n")
                };
                let mut events = Vec::new();
                for (key, id) in [
                    ("summary", id.to_owned()),
                    ("content", format!("{id}-content")),
                ] {
                    let text = join(key);
                    if !text.is_empty() {
                        events.push(Event::thinking(id, text, false));
                    }
                }
                events
            }
            "contextCompaction" => vec![Event::status("busy", Some("context compacted".into()))],
            "enteredReviewMode" => vec![Event::status(
                "busy",
                Some(format!(
                    "reviewing {}",
                    item["review"].as_str().unwrap_or_default()
                )),
            )],
            "commandExecution" => {
                let output = item["aggregatedOutput"].as_str().unwrap_or_default();
                let exit = item["exitCode"].as_i64();
                let output = if status == Some("declined") && output.is_empty() {
                    "declined"
                } else {
                    output
                };
                vec![Event::tool_result(
                    id,
                    output,
                    exit,
                    failed || exit.is_some_and(|code| code != 0),
                )]
            }
            "fileChange" => {
                self.changes.remove(id);
                let mut events = vec![Event::tool_result(
                    id,
                    status.unwrap_or_default(),
                    None,
                    failed,
                )];
                if status == Some("completed") {
                    for change in item["changes"].as_array().into_iter().flatten() {
                        events.extend(file_change(id, change));
                    }
                }
                events
            }
            "mcpToolCall" => {
                let result = &item["result"];
                let mut output = text_of(&result["content"]);
                if output.is_empty() && !result["structuredContent"].is_null() {
                    output = result["structuredContent"].to_string();
                }
                if let Some(error) = item["error"]["message"].as_str().or(item["error"].as_str()) {
                    output = error.to_owned();
                }
                vec![Event::tool_result(id, &output, None, failed)]
            }
            "dynamicToolCall" => {
                let output = item["contentItems"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|part| match part["text"].as_str() {
                        Some(text) => text.to_owned(),
                        None => part.to_string(),
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                vec![Event::tool_result(
                    id,
                    &output,
                    None,
                    failed || item["success"] == false,
                )]
            }
            kind if TOOLS.contains(&kind) => {
                let outcome: serde_json::Map<String, Value> = item
                    .as_object()
                    .into_iter()
                    .flatten()
                    .filter(|(key, value)| {
                        OUTCOME_FIELDS.contains(&key.as_str())
                            && !matches!(key.as_str(), "id" | "type" | "status" | "durationMs")
                            && !value.is_null()
                    })
                    .map(|(key, value)| (key.clone(), value.clone()))
                    .collect();
                let output = match outcome.len() {
                    0 => String::new(),
                    1 => match outcome.values().next() {
                        Some(Value::String(text)) => text.clone(),
                        Some(value) => value.to_string(),
                        None => String::new(),
                    },
                    _ => Value::Object(outcome).to_string(),
                };
                vec![Event::tool_result(id, &output, None, failed)]
            }
            _ => Vec::new(),
        }
    }
}

/// A server request's id, as the approval it asks is known by.
pub(crate) fn request_id(id: &Value) -> String {
    match id {
        Value::String(id) => id.clone(),
        other => other.to_string(),
    }
}

fn final_text(item: &Value, key: &str, event: impl Fn(String, String) -> Event) -> Vec<Event> {
    item[key]
        .as_str()
        .filter(|text| !text.is_empty())
        .map(|text| {
            event(
                item["id"].as_str().unwrap_or_default().to_owned(),
                text.into(),
            )
        })
        .into_iter()
        .collect()
}

/// A tool item's name: an MCP tool by its server, as Claude Code names it.
fn tool_name(item: &Value) -> String {
    let kind = item["type"].as_str().unwrap_or("tool");
    match kind {
        "mcpToolCall" => format!(
            "mcp__{}__{}",
            item["server"].as_str().unwrap_or("mcp"),
            item["tool"].as_str().unwrap_or("tool")
        ),
        "dynamicToolCall" | "collabAgentToolCall" | "functionCallOutput" => item["tool"]
            .as_str()
            .or(item["name"].as_str())
            .unwrap_or(kind)
            .to_owned(),
        _ => kind.to_owned(),
    }
}

/// What a tool item was asked: everything it carries but its outcome.
fn tool_input(item: &Value) -> Value {
    match item["type"].as_str() {
        Some("mcpToolCall" | "dynamicToolCall") => item["arguments"].clone(),
        _ => Value::Object(
            item.as_object()
                .into_iter()
                .flatten()
                .filter(|(key, value)| !OUTCOME_FIELDS.contains(&key.as_str()) && !value.is_null())
                .map(|(key, value)| (key.clone(), value.clone()))
                .collect(),
        ),
    }
}

/// One change of a completed file item, as a unified diff: an added file's
/// `diff` is its content, an update's is its hunks.
fn file_change(id: &str, change: &Value) -> Option<Event> {
    let path = change["path"].as_str()?;
    let diff = change["diff"].as_str().unwrap_or_default();
    let kind = &change["kind"];
    let unified = match kind["type"].as_str() {
        Some("add") => added_diff(path, diff),
        Some("delete") => deleted_diff(path, diff),
        _ => hunks_diff(path, kind["move_path"].as_str().unwrap_or(path), diff),
    };
    Some(Event::file_change(Some(id), path, &unified))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Notification types (`method`, or `item/started/<type>` for an item)
    /// deliberately not mapped.
    const IGNORED: &[(&str, &str)] = &[
        ("thread/started", "the runner records the thread it opened"),
        (
            "thread/status/changed",
            "the runner tracks busy and idle; approvals are events of their own",
        ),
        ("turn/started", "the runner marks the turn busy itself"),
        (
            "item/started/userMessage",
            "the runner logs the message it sent, or the steer it injected",
        ),
        (
            "item/completed/userMessage",
            "the runner logs the message it sent, or the steer it injected",
        ),
        (
            "item/started/agentMessage",
            "empty: its deltas and its final follow",
        ),
        (
            "item/started/reasoning",
            "empty: its deltas and its final follow",
        ),
        (
            "item/started/plan",
            "empty: its deltas and its final follow",
        ),
        (
            "item/started/hookPrompt",
            "OMAR's own coordination hooks, not the agent's work",
        ),
        (
            "item/completed/hookPrompt",
            "OMAR's own coordination hooks, not the agent's work",
        ),
        (
            "item/started/contextCompaction",
            "its completion is shown as a status",
        ),
        (
            "item/completed/reasoning (hidden)",
            "reasoning the model does not show: no text to render",
        ),
        (
            "item/reasoning/summaryPartAdded",
            "a summary part's start: parts after the first become a paragraph break",
        ),
        (
            "item/fileChange/patchUpdated",
            "a patch still being written: the completed item carries its diff",
        ),
        (
            "thread/tokenUsage/updated",
            "per model call: summed into the turn's usage at turn/completed",
        ),
        (
            "turn/diff/updated",
            "the turn's aggregate of its fileChange items, each already a file change",
        ),
        (
            "serverRequest/resolved",
            "the runner logs how it answered each approval",
        ),
        (
            "hook/started",
            "OMAR's own coordination hooks, not the agent's work",
        ),
        (
            "hook/completed",
            "OMAR's own coordination hooks, not the agent's work",
        ),
        (
            "account/rateLimits/updated",
            "one without windows (an API key's), or another limit than the account's",
        ),
        ("account/updated", "the sign-in, checked at launch"),
        (
            "remoteControl/status/changed",
            "Codex's remote control, unused",
        ),
        (
            "thread/compacted",
            "the compaction item is shown as a status",
        ),
        (
            "mcpServer/startupStatus/updated",
            "starting and ready mean nothing to show; a failure maps to an error",
        ),
        (
            "configWarning",
            "about the launch's config, printed at startup",
        ),
        (
            "deprecationNotice",
            "about the launch's config, printed at startup",
        ),
        (
            "skills/changed",
            "Codex's skill catalog, not the turn's work",
        ),
        (
            "app/list/updated",
            "Codex's app catalog, not the turn's work",
        ),
        ("thread/name/updated", "a title Codex gave the thread"),
    ];
    /// The type a recording's line is listed under: its method, with an item's
    /// type for item notifications.
    fn kind(message: &Value) -> String {
        let method = message["method"].as_str().unwrap_or("?");
        match method {
            "item/started" | "item/completed" => {
                let item = &message["params"]["item"];
                let hidden = item["type"] == "reasoning"
                    && ["summary", "content"]
                        .iter()
                        .all(|key| item[*key].as_array().is_none_or(Vec::is_empty));
                format!(
                    "{method}/{}{}",
                    item["type"].as_str().unwrap_or("?"),
                    if hidden && method == "item/completed" {
                        " (hidden)"
                    } else {
                        ""
                    }
                )
            }
            _ => method.to_owned(),
        }
    }

    const THREAD: &str = "01a29abb-b886-7243-b142-b7c91d9ab122";

    fn map_all(fixture: &str, thread: &str) -> Vec<Event> {
        let mut mapper = Mapper::new(thread, Some("gpt".into()));
        crate::backend::events::replay(
            fixture,
            IGNORED,
            |line, _| kind(line),
            |line| mapper.map(line),
        )
    }

    /// Recorded from codex-cli 0.163.0: reasoning, a shell command, a file
    /// written by the shell, an apply_patch edit, an MCP call and the
    /// answer; every type maps or is listed as ignored, and nothing of the
    /// tool calls is lost.
    #[test]
    fn a_recorded_turn_loses_nothing() {
        let events = map_all(
            include_str!("../../../tests/fixtures/protocol/codex/full_detail.jsonl"),
            THREAD,
        );
        // Command output streams in the controls recording.
        let controls = map_all(
            include_str!("../../../tests/fixtures/protocol/codex/controls.jsonl"),
            "01a29abd-8d57-7473-8de1-2862eeb030da",
        );
        crate::backend::driver::assert_stream(
            &super::super::driver::CODEX,
            &[events.as_slice(), &controls].concat(),
        );
        let call = events.iter().find_map(|e| match e {
            Event::ToolCall { id, name, input } if name == "commandExecution" => {
                Some((id.clone(), input.clone()))
            }
            _ => None,
        });
        let (call, input) = call.expect("a command call");
        assert_eq!(input["command"], "/bin/bash -lc 'echo hi'");
        assert_eq!(input["cwd"], "/home/alice/proj");
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolResult { id, output, exit_code: Some(0), error: false, .. } if *id == call && output == "hi\n")));
        assert!(events.iter().any(|e| matches!(e,
            Event::FileChange { path, diff, .. } if path.ends_with("note.txt")
                && diff.starts_with("--- a//home/alice/proj/note.txt\n+++ b/")
                && diff.contains("\n+hello world\n"))));
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolCall { name, input, .. } if name == "mcp__audit__ping" && input["text"] == "x")));
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolResult { output, .. } if output == "pong x")));
        assert!(events.iter().any(|e| matches!(e,
            Event::Thinking { text, delta: false, .. } if text == "**Patching update text**")));
        crate::backend::events::assert_finals(&events);
        crate::backend::events::assert_used_so_far(&events);
        let usage: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, Event::Usage { .. }))
            .collect();
        assert_eq!(
            usage,
            [&Event::Usage {
                model: Some("gpt".into()),
                input_tokens: Some(15884 + 15959 + 16015 + 16117 + 16202 + 16321 + 16388),
                output_tokens: Some(50 + 33 + 46 + 61 + 35 + 30 + 14),
                cache_read_tokens: Some(12416 + 15881 + 15956 + 16012 + 16114 + 16199 + 16318),
                cache_write_tokens: Some(0),
                cost_usd: None,
            }]
        );
        // Another thread's (a subagent's) notifications are not this turn's;
        // the usage limits are the account's, whichever thread spends them.
        let mut other = Mapper::new("other", None);
        assert!(
            include_str!("../../../tests/fixtures/protocol/codex/full_detail.jsonl")
                .lines()
                .flat_map(|line| other.map(&serde_json::from_str(line).unwrap()))
                .all(|event| matches!(event, Event::Limits { .. }))
        );
    }

    /// Recorded from codex-cli 0.163.0 with `approvalPolicy: untrusted`:
    /// each command and file change asks, as an approval with its input.
    #[test]
    fn recorded_approvals_carry_what_they_ask() {
        let events = map_all(
            include_str!("../../../tests/fixtures/protocol/codex/approvals.jsonl"),
            "01a29abe-89d7-7c20-9b67-b3ea42b50815",
        );
        let asked: Vec<_> = events
            .iter()
            .filter_map(|e| match e {
                Event::ApprovalRequest {
                    id, tool, input, ..
                } => Some((id.as_str(), tool.as_str(), input)),
                _ => None,
            })
            .collect();
        assert_eq!(asked.len(), 4);
        assert_eq!(asked[0].0, "0");
        assert_eq!(asked[0].2["command"], "/bin/bash -lc 'touch approved.txt'");
        assert_eq!(asked[2].1, "fileChange");
        assert_eq!(
            asked[2].2["changes"][0]["path"],
            "/home/alice/proj/edit_denied.txt"
        );
        // A declined command is a failed result.
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolResult { output, error: true, .. } if output == "declined")));
        assert!(events.iter().any(|e| matches!(e,
            Event::FileChange { diff, .. } if diff == "--- /dev/null\n+++ b//home/alice/proj/edit_denied.txt\n@@ -0,0 +1,1 @@\n+x\n")));
    }

    /// Recorded from codex-cli 0.163.0: a command's streamed output, a steer
    /// and a busy `turn/start` joining the turn, then an interrupted turn.
    #[test]
    fn recorded_controls_stream_output_and_end_interrupted_turns() {
        let events = map_all(
            include_str!("../../../tests/fixtures/protocol/codex/controls.jsonl"),
            "01a29abd-8d57-7473-8de1-2862eeb030da",
        );
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolOutput { text, .. } if text == "done\n")));
        assert!(events.iter().any(|e| matches!(e,
            Event::Message { text, delta: false, .. } if text == "ok CHERRY BANANA")));
        // Three turns, each with its usage.
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::Usage { .. }))
                .count(),
            3
        );
    }

    /// Verified on codex-cli 0.163.0: an interrupted command gets no
    /// `item/completed`; the turn's end closes it.
    #[test]
    fn an_interrupted_turn_ends_its_running_tools() {
        let mut mapper = Mapper::new(THREAD, None);
        mapper.map(
            &json!({"method":"item/started","params":{"threadId":THREAD,"item":{
            "type":"commandExecution","id":"c","command":"sleep 30","status":"inProgress"}}}),
        );
        let events = mapper.map(
            &json!({"method":"turn/completed","params":{"threadId":THREAD,
            "turn":{"id":"T","status":"interrupted"}}}),
        );
        assert_eq!(
            events[0],
            Event::tool_result("c", "turn interrupted", None, true)
        );
        assert!(matches!(events[1], Event::Usage { .. }));
    }

    #[test]
    fn a_deleted_and_a_moved_file_become_unified_diffs() {
        let mut mapper = Mapper::new(THREAD, None);
        let events = mapper.map(&json!({"method":"item/completed","params":{"threadId":THREAD,"item":{
            "type":"fileChange","id":"f","status":"completed","changes":[
                {"path":"/w/old.rs","kind":{"type":"delete"},"diff":"gone\n"},
                {"path":"/w/a.rs","kind":{"type":"update","move_path":"/w/b.rs"},"diff":"@@ -1 +1 @@\n-x\n+y\n"}]}}}));
        assert_eq!(
            events[1],
            Event::file_change(
                Some("f"),
                "/w/old.rs",
                "--- a//w/old.rs\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-gone\n"
            )
        );
        assert_eq!(
            events[2],
            Event::file_change(
                Some("f"),
                "/w/a.rs",
                "--- a//w/a.rs\n+++ b//w/b.rs\n@@ -1 +1 @@\n-x\n+y\n"
            )
        );
    }

    #[test]
    fn a_failed_command_reports_its_exit_code_and_output() {
        let events = Mapper::new(THREAD, None).map(&json!({"method":"item/completed","params":{"threadId":THREAD,"item":{
            "type":"commandExecution","id":"c","status":"failed","aggregatedOutput":"ls: nope\n","exitCode":2}}}));
        assert_eq!(
            events,
            [Event::tool_result("c", "ls: nope\n", Some(2), true)]
        );
    }
}
