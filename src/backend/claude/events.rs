//! Claude Code's stream-json events, mapped to OMAR's backend-neutral
//! [`Event`]s with nothing summarised away: text and thinking (incremental
//! with `--include-partial-messages`, then final), every tool call with its
//! full input, its result with stdout/stderr and exit code, file edits as
//! unified diffs, approvals asked over `--permission-prompt-tool stdio`,
//! usage, and errors.
//!
//! [`IGNORED`] lists what the stream carries that the model leaves out, with
//! the reason; a recording's event type that is in neither is a test failure.

use std::collections::{HashMap, VecDeque};

use serde_json::Value;

use crate::backend::events::Event;
use crate::backend::tool_line::text_of;

/// Stream event types (`type` or `type/subtype`) deliberately not mapped.
#[cfg(test)]
pub(crate) const IGNORED: &[(&str, &str)] = &[
    (
        "system/init",
        "session id and model: the runner records the session; usage carries the model",
    ),
    (
        "system/status",
        "`requesting` while the API call runs: the turn is already busy",
    ),
    (
        "system/thinking_tokens",
        "an estimate of hidden thinking; thinking text arrives as a block",
    ),
    (
        "system/task_started",
        "a tool's process started: its tool_call is already shown",
    ),
    (
        "system/task_progress",
        "a tool's process is running: its tool_call is already shown",
    ),
    (
        "system/task_notification",
        "a tool's process ended: its tool_result carries the output",
    ),
    (
        "system/hook_started",
        "OMAR's own coordination hooks, not the agent's work",
    ),
    (
        "system/hook_progress",
        "OMAR's own coordination hooks, not the agent's work",
    ),
    (
        "system/hook_response",
        "OMAR's own coordination hooks, not the agent's work",
    ),
    ("system/compact_boundary", "context compaction bookkeeping"),
    ("system/files_persisted", "transcript bookkeeping"),
    (
        "stream_event/message_start",
        "the message's text and usage arrive in later events",
    ),
    (
        "stream_event/message_delta",
        "per-call usage; the turn's total arrives with `result`",
    ),
    (
        "stream_event/message_stop",
        "the final assistant event follows",
    ),
    (
        "stream_event/content_block_stop",
        "the final assistant event follows",
    ),
    (
        "control_response",
        "the answer to the runner's own interrupt request",
    ),
    ("keep_alive", "a heartbeat"),
    (
        "rate_limit_event",
        "an `allowed` limit means nothing to show; any other status maps to status",
    ),
];

/// Maps one turn's events. Text and thinking deltas get ids of their own,
/// which the final block (in a separate `assistant` event) takes over, in
/// order, so the final replaces its deltas.
#[derive(Default)]
pub(crate) struct Mapper {
    /// The streamed blocks of the message in progress: index → (kind, id).
    blocks: HashMap<u64, (&'static str, String)>,
    /// Streamed blocks awaiting their final, per kind.
    awaiting: HashMap<&'static str, VecDeque<String>>,
    message: String,
    /// Tool names by call id, for the result's shape.
    tools: HashMap<String, String>,
    counter: u64,
    pub(crate) model: Option<String>,
}

impl Mapper {
    fn fresh(&mut self, kind: &str) -> String {
        self.counter += 1;
        format!("{}-{kind}-{}", self.message, self.counter)
    }

    pub(crate) fn map(&mut self, event: &Value) -> Vec<Event> {
        match event["type"].as_str() {
            Some("stream_event") => self.partial(&event["event"]),
            Some("assistant") => self.assistant(event),
            Some("user") => self.user(event),
            Some("result") => result(event, self.model.clone()),
            Some("system") => match event["subtype"].as_str() {
                Some("init") => {
                    self.model = event["model"].as_str().map(str::to_owned);
                    Vec::new()
                }
                Some("api_retry") => vec![Event::status(
                    "busy",
                    Some(format!(
                        "API retry {} of {}: {}",
                        event["attempt"],
                        event["max_retries"],
                        event["error"].as_str().unwrap_or("error")
                    )),
                )],
                _ => Vec::new(),
            },
            Some("rate_limit_event") => {
                let info = &event["rate_limit_info"];
                match info["status"].as_str() {
                    Some("allowed") | None => Vec::new(),
                    Some(status) => vec![Event::status(
                        "busy",
                        Some(format!(
                            "rate limit {status} ({})",
                            info["rateLimitType"].as_str().unwrap_or("limit")
                        )),
                    )],
                }
            }
            Some("control_request") => {
                let request = &event["request"];
                if request["subtype"] != "can_use_tool" {
                    return Vec::new();
                }
                vec![Event::ApprovalRequest {
                    id: event["request_id"].as_str().unwrap_or_default().to_owned(),
                    tool: request["tool_name"].as_str().unwrap_or("tool").to_owned(),
                    input: request["input"].clone(),
                    reason: request["description"]
                        .as_str()
                        .or(request["decision_reason"].as_str())
                        .map(str::to_owned),
                }]
            }
            _ => Vec::new(),
        }
    }

    fn partial(&mut self, event: &Value) -> Vec<Event> {
        match event["type"].as_str() {
            Some("message_start") => {
                self.message = event["message"]["id"].as_str().unwrap_or("msg").to_owned();
                self.blocks.clear();
                Vec::new()
            }
            Some("content_block_start") => {
                let kind = match event["content_block"]["type"].as_str() {
                    Some("text") => "message",
                    Some("thinking") => "thinking",
                    _ => return Vec::new(),
                };
                let id = self.fresh(kind);
                self.awaiting.entry(kind).or_default().push_back(id.clone());
                if let Some(index) = event["index"].as_u64() {
                    self.blocks.insert(index, (kind, id));
                }
                Vec::new()
            }
            Some("content_block_delta") => {
                let Some((kind, id)) = event["index"].as_u64().and_then(|i| self.blocks.get(&i))
                else {
                    return Vec::new();
                };
                let delta = &event["delta"];
                let text = match (*kind, delta["type"].as_str()) {
                    ("message", Some("text_delta")) => delta["text"].as_str(),
                    ("thinking", Some("thinking_delta")) => delta["thinking"].as_str(),
                    _ => None,
                };
                match text.filter(|t| !t.is_empty()) {
                    Some(text) if *kind == "message" => vec![Event::Message {
                        id: id.clone(),
                        text: text.into(),
                        delta: true,
                    }],
                    Some(text) => vec![Event::Thinking {
                        id: id.clone(),
                        text: text.into(),
                        delta: true,
                    }],
                    None => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }

    fn final_id(&mut self, kind: &'static str) -> String {
        match self.awaiting.get_mut(kind).and_then(VecDeque::pop_front) {
            Some(id) => id,
            None => self.fresh(kind),
        }
    }

    fn assistant(&mut self, event: &Value) -> Vec<Event> {
        if let Some(id) = event["message"]["id"].as_str() {
            if self.message.is_empty() {
                self.message = id.to_owned();
            }
        }
        let mut events = Vec::new();
        if let Some(error) = event["error"].as_str() {
            events.push(Event::error(error));
        }
        for block in event["message"]["content"].as_array().into_iter().flatten() {
            match block["type"].as_str() {
                Some("text") => {
                    let id = self.final_id("message");
                    if let Some(text) = block["text"].as_str().filter(|t| !t.is_empty()) {
                        events.push(Event::Message {
                            id,
                            text: text.into(),
                            delta: false,
                        });
                    }
                }
                Some("thinking") => {
                    let id = self.final_id("thinking");
                    if let Some(text) = block["thinking"].as_str().filter(|t| !t.is_empty()) {
                        events.push(Event::Thinking {
                            id,
                            text: text.into(),
                            delta: false,
                        });
                    }
                }
                // Thinking the model does not show: nothing to render.
                Some("redacted_thinking") => {
                    self.final_id("thinking");
                }
                Some("tool_use" | "server_tool_use" | "mcp_tool_use") => {
                    let id = block["id"].as_str().unwrap_or_default().to_owned();
                    let name = block["name"].as_str().unwrap_or("tool").to_owned();
                    self.tools.insert(id.clone(), name.clone());
                    events.push(Event::ToolCall {
                        id,
                        name,
                        input: block["input"].clone(),
                    });
                }
                _ => {}
            }
        }
        events
    }

    fn user(&mut self, event: &Value) -> Vec<Event> {
        let mut events = Vec::new();
        for block in event["message"]["content"].as_array().into_iter().flatten() {
            if block["type"] != "tool_result" {
                continue;
            }
            let id = block["tool_use_id"].as_str().unwrap_or_default();
            let error = block["is_error"] == true;
            let detail = &event["tool_use_result"];
            let text = text_of(&block["content"]);
            let shell = self
                .tools
                .get(id)
                .is_some_and(|name| name == "Bash" || name == "BashOutput");
            let output = match (detail["stdout"].as_str(), detail["stderr"].as_str()) {
                (Some(out), Some(err)) if !err.is_empty() && !error => format!("{out}\n{err}"),
                (Some(out), _) if !error => out.to_owned(),
                _ => text.clone(),
            };
            let exit_code = shell.then(|| exit_code(error, &text));
            events.push(Event::tool_result(id, &output, exit_code, error));
            if let Some(change) = file_change(id, detail) {
                events.push(change);
            }
        }
        events
    }
}

/// A shell call's exit code: 0, or the `Exit code N` Claude Code reports.
fn exit_code(error: bool, text: &str) -> i64 {
    if !error {
        return 0;
    }
    text.strip_prefix("Exit code ")
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|code| code.parse().ok())
        .unwrap_or(1)
}

/// A file edit's diff, from the structured patch Claude Code reports with
/// an Edit, MultiEdit or Write result.
fn file_change(id: &str, detail: &Value) -> Option<Event> {
    let path = detail["filePath"].as_str()?;
    let mut diff = format!("--- a/{path}\n+++ b/{path}\n");
    let hunks = detail["structuredPatch"].as_array();
    if let Some(hunks) = hunks.filter(|h| !h.is_empty()) {
        for hunk in hunks {
            diff.push_str(&format!(
                "@@ -{},{} +{},{} @@\n",
                hunk["oldStart"], hunk["oldLines"], hunk["newStart"], hunk["newLines"]
            ));
            for line in hunk["lines"].as_array().into_iter().flatten() {
                diff.push_str(line.as_str().unwrap_or_default());
                diff.push('\n');
            }
        }
    } else {
        // A new file: every line added.
        let content = detail["content"].as_str()?;
        diff = format!("--- /dev/null\n+++ b/{path}\n");
        let lines: Vec<&str> = content.lines().collect();
        diff.push_str(&format!("@@ -0,0 +1,{} @@\n", lines.len()));
        for line in lines {
            diff.push('+');
            diff.push_str(line);
            diff.push('\n');
        }
    }
    Some(Event::file_change(Some(id), path, &diff))
}

fn result(event: &Value, model: Option<String>) -> Vec<Event> {
    let usage = &event["usage"];
    let input = [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ]
    .iter()
    .filter_map(|key| usage[*key].as_u64())
    .sum::<u64>();
    vec![Event::Usage {
        model,
        input_tokens: Some(input),
        output_tokens: usage["output_tokens"].as_u64(),
        cost_usd: event["total_cost_usd"].as_f64(),
    }]
}

/// The type a recording's line is listed under: `type`, or `type/subtype`
/// for system and stream events.
#[cfg(test)]
pub(crate) fn kind(event: &Value) -> String {
    let kind = event["type"].as_str().unwrap_or("?");
    match kind {
        "system" => format!("system/{}", event["subtype"].as_str().unwrap_or("?")),
        "stream_event" => format!(
            "stream_event/{}",
            event["event"]["type"].as_str().unwrap_or("?")
        ),
        _ => kind.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn map_all(fixture: &str) -> (Vec<Event>, Vec<String>) {
        let mut mapper = Mapper::default();
        let mut events = Vec::new();
        let mut unmapped = Vec::new();
        for line in fixture.lines().filter(|l| !l.trim().is_empty()) {
            let value: Value = serde_json::from_str(line).unwrap();
            let mapped = mapper.map(&value);
            let kind = kind(&value);
            if mapped.is_empty() && !IGNORED.iter().any(|(k, _)| *k == kind) {
                unmapped.push(kind);
            }
            events.extend(mapped);
        }
        (events, unmapped)
    }

    /// Recorded from Claude Code 2.1.353 with `--include-partial-messages`:
    /// every event type maps to a model event or is listed as ignored, and
    /// the tool call, its output, the file it wrote and the usage all come
    /// through in full.
    #[test]
    fn a_recorded_turn_loses_nothing() {
        let (events, unmapped) = map_all(include_str!(
            "../../../tests/fixtures/protocol/claude/full_detail.jsonl"
        ));
        crate::backend::driver::assert_stream(&super::super::driver::CLAUDE, &events);
        // A line that mapped to nothing must be a listed type: a content
        // block delta of a kind that carries no text (a signature) is fine.
        let unmapped: Vec<_> = unmapped
            .into_iter()
            .filter(|k| {
                !matches!(
                    k.as_str(),
                    "stream_event/content_block_delta"
                        | "stream_event/content_block_start"
                        | "assistant"
                        | "user"
                )
            })
            .collect();
        assert!(unmapped.is_empty(), "unmapped event types: {unmapped:?}");
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolCall { name, input, .. } if name == "Bash" && input["command"].as_str().is_some_and(|c| c.contains("echo hi")))));
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolResult { output, exit_code: Some(0), error: false, .. } if output.contains("hi"))));
        assert!(events.iter().any(|e| matches!(e,
            Event::FileChange { path, diff, .. } if path.ends_with("note.txt") && diff.contains("+hello"))));
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::Message { delta: true, .. })));
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::Message { delta: false, .. })));
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Usage {
                output_tokens: Some(_),
                ..
            }
        )));
        // Every final message replaced deltas of the same id.
        for event in &events {
            if let Event::Message {
                id, delta: true, ..
            } = event
            {
                assert!(
                    events.iter().any(|e| matches!(e,
                        Event::Message { id: final_id, delta: false, .. } if final_id == id)),
                    "deltas of {id} have no final"
                );
            }
        }
    }

    #[test]
    fn an_edit_result_becomes_a_unified_diff() {
        let mut mapper = Mapper::default();
        mapper.map(&json!({"type":"assistant","message":{"id":"m","content":[
            {"type":"tool_use","id":"t1","name":"Edit","input":{"file_path":"/w/a.rs","old_string":"x","new_string":"y"}}]}}));
        let events = mapper.map(&json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"t1","content":"ok","is_error":false}]},
            "tool_use_result":{"filePath":"/w/a.rs","structuredPatch":[
                {"oldStart":3,"oldLines":1,"newStart":3,"newLines":1,"lines":["-x","+y"]}]}}));
        assert_eq!(
            events[1],
            Event::file_change(
                Some("t1"),
                "/w/a.rs",
                "--- a//w/a.rs\n+++ b//w/a.rs\n@@ -3,1 +3,1 @@\n-x\n+y\n"
            )
        );
        // Not a shell: no exit code.
        assert!(matches!(
            events[0],
            Event::ToolResult {
                exit_code: None,
                ..
            }
        ));
    }

    #[test]
    fn a_failed_command_reports_its_exit_code() {
        let mut mapper = Mapper::default();
        mapper.map(&json!({"type":"assistant","message":{"id":"m","content":[
            {"type":"tool_use","id":"t","name":"Bash","input":{"command":"false"}}]}}));
        let events = mapper.map(&json!({"type":"user","message":{"content":[
            {"type":"tool_result","tool_use_id":"t","content":"Exit code 2\nboom","is_error":true}]}}));
        assert!(matches!(&events[0],
            Event::ToolResult { exit_code: Some(2), error: true, output, .. } if output.contains("boom")));
    }

    #[test]
    fn a_permission_request_becomes_an_approval() {
        let events = Mapper::default().map(&json!({"type":"control_request","request_id":"r1",
            "request":{"subtype":"can_use_tool","tool_name":"Write","input":{"file_path":"n"},"description":"n"}}));
        assert_eq!(
            events,
            vec![Event::ApprovalRequest {
                id: "r1".into(),
                tool: "Write".into(),
                input: json!({"file_path":"n"}),
                reason: Some("n".into())
            }]
        );
    }
}
