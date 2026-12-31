//! Claude Code's stream-json events, mapped to OMAR's backend-neutral
//! [`Event`]s with nothing summarised away: text and thinking (incremental
//! with `--include-partial-messages`, then final), every tool call with its
//! full input, its result with stdout/stderr and exit code, file edits as
//! unified diffs, approvals asked over `--permission-prompt-tool stdio`,
//! usage, and errors.
//!
//! The tests' `IGNORED` lists what the stream carries that the model leaves out, with
//! the reason; a recording's event type that is in neither is a test failure.

use std::collections::{HashMap, VecDeque};

use serde_json::Value;

use crate::backend::events::{added_diff, tokens, Event};
use crate::backend::tool_line::text_of;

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
    /// The conversation's cost so far as the last `result` gave it, which
    /// Claude Code reports as a running total: each turn's cost is the
    /// difference. `None` until known, when a resumed conversation's first
    /// turn has no cost of its own to report.
    pub(crate) cost_so_far: Option<f64>,
    /// The turn's finished model calls' tokens, and the current call's:
    /// input (cache included), output, cache read, cache write.
    used: [u64; 4],
    call: [u64; 4],
}

impl Mapper {
    /// A mapper for a conversation whose running cost so far is `cost`.
    pub(crate) fn starting_at(cost: Option<f64>) -> Self {
        Mapper {
            cost_so_far: cost,
            ..Default::default()
        }
    }

    fn fresh(&mut self, kind: &str) -> String {
        self.counter += 1;
        format!("{}-{kind}-{}", self.message, self.counter)
    }

    pub(crate) fn map(&mut self, event: &Value) -> Vec<Event> {
        match event["type"].as_str() {
            // A subagent's calls are not in the turn's `result` usage either.
            Some("stream_event") if event["parent_tool_use_id"].is_null() => {
                let mut events = self.partial(&event["event"]);
                events.extend(self.used_so_far(&event["event"]));
                events
            }
            Some("stream_event") => self.partial(&event["event"]),
            Some("assistant") => self.assistant(event),
            Some("user") => self.user(event),
            Some("result") => self.result(event),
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
                let windows = crate::limits::claude(info);
                let mut events = Vec::new();
                if !windows.is_empty() {
                    events.push(Event::Limits { windows });
                }
                if let Some(status) = info["status"].as_str().filter(|s| *s != "allowed") {
                    events.push(Event::status(
                        "busy",
                        Some(format!(
                            "rate limit {status} ({})",
                            info["rateLimitType"].as_str().unwrap_or("limit")
                        )),
                    ));
                }
                events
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

    /// The turn's usage so far, as a model call starts and as it ends.
    fn used_so_far(&mut self, event: &Value) -> Option<Event> {
        let usage = match event["type"].as_str() {
            Some("message_start") => {
                for (sum, call) in self.used.iter_mut().zip(std::mem::take(&mut self.call)) {
                    *sum += call;
                }
                &event["message"]["usage"]
            }
            Some("message_delta") => &event["usage"],
            _ => return None,
        };
        let used = counts(usage);
        // A delta may repeat only the output count.
        for (call, used) in self.call.iter_mut().zip(used) {
            *call = used.max(*call);
        }
        let [input, output, read, write] = std::array::from_fn(|n| self.used[n] + self.call[n]);
        Some(Event::UsageSoFar(Box::new(Event::Usage {
            model: self.model.clone(),
            input_tokens: Some(input),
            output_tokens: Some(output),
            cache_read_tokens: Some(read),
            cache_write_tokens: Some(write),
            // The running cost arrives with `result`.
            cost_usd: None,
        })))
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
                    Some(text) if *kind == "message" => {
                        vec![Event::message(id.clone(), text, true)]
                    }
                    Some(text) => vec![Event::thinking(id.clone(), text, true)],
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
                        events.push(Event::message(id, text, false));
                    }
                }
                Some("thinking") => {
                    let id = self.final_id("thinking");
                    if let Some(text) = block["thinking"].as_str().filter(|t| !t.is_empty()) {
                        events.push(Event::thinking(id, text, false));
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

/// A usage object's input (cache included), output, cache read and write.
fn counts(usage: &Value) -> [u64; 4] {
    let input = [
        "input_tokens",
        "cache_creation_input_tokens",
        "cache_read_input_tokens",
    ];
    [
        tokens(usage, &input),
        tokens(usage, &["output_tokens"]),
        tokens(usage, &["cache_read_input_tokens"]),
        tokens(usage, &["cache_creation_input_tokens"]),
    ]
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
        diff = added_diff(path, detail["content"].as_str()?);
    }
    Some(Event::file_change(Some(id), path, &diff))
}

impl Mapper {
    fn result(&mut self, event: &Value) -> Vec<Event> {
        (self.used, self.call) = Default::default();
        let usage = &event["usage"];
        let input = tokens(
            usage,
            &[
                "input_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
            ],
        );
        let total = event["total_cost_usd"].as_f64();
        let cost = match (total, self.cost_so_far) {
            // Rounded to a billionth of a dollar: the difference of two
            // running totals carries float noise.
            (Some(total), Some(before)) if total >= before => {
                Some(((total - before) * 1e9).round() / 1e9)
            }
            _ => None,
        };
        if total.is_some() {
            self.cost_so_far = total;
        }
        vec![Event::Usage {
            model: self.model.clone(),
            input_tokens: Some(input),
            output_tokens: usage["output_tokens"].as_u64(),
            cache_read_tokens: usage["cache_read_input_tokens"].as_u64(),
            cache_write_tokens: usage["cache_creation_input_tokens"].as_u64(),
            cost_usd: cost,
        }]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Stream event types (`type` or `type/subtype`) deliberately not mapped.
    const IGNORED: &[(&str, &str)] = &[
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
            "stream_event/content_block_start",
            "a block's start: its deltas and its final carry the text",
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
            "an `allowed` limit without windows (an API key's) means nothing",
        ),
    ];
    /// The type a recording's line is listed under: `type`, or `type/subtype`
    /// for system and stream events.
    fn kind(event: &Value) -> String {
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

    fn map_all(fixture: &str) -> Vec<Event> {
        let mut mapper = Mapper::default();
        crate::backend::events::replay(
            fixture,
            IGNORED,
            |line, _| kind(line),
            |line| mapper.map(line),
        )
    }

    /// Recorded from Claude Code 2.1.353 with `--include-partial-messages`:
    /// every event type maps to a model event or is listed as ignored, and
    /// the tool call, its output, the file it wrote and the usage all come
    /// through in full.
    #[test]
    fn a_recorded_turn_loses_nothing() {
        let events = map_all(include_str!(
            "../../../tests/fixtures/protocol/claude/full_detail.jsonl"
        ));
        crate::backend::driver::assert_stream(&super::super::driver::CLAUDE, &events);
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
        crate::backend::events::assert_finals(&events);
        crate::backend::events::assert_used_so_far(&events);
    }

    /// Claude Code's `total_cost_usd` is the conversation's running total
    /// (seen rising turn by turn in 2.1.353): each usage event carries only
    /// its own turn's share, and none when the total before it is unknown.
    #[test]
    fn a_turns_cost_is_its_share_of_the_running_total() {
        let result = |total: f64| {
            json!({"type":"result","total_cost_usd":total,"usage":{
                "input_tokens":10,"cache_read_input_tokens":100,
                "cache_creation_input_tokens":20,"output_tokens":5}})
        };
        let cost = |events: Vec<Event>| match &events[0] {
            Event::Usage { cost_usd, .. } => *cost_usd,
            other => panic!("{other:?}"),
        };
        let mut fresh = Mapper {
            cost_so_far: Some(0.0),
            ..Default::default()
        };
        assert_eq!(cost(fresh.map(&result(0.5))), Some(0.5));
        assert_eq!(cost(fresh.map(&result(0.75))), Some(0.25));
        // 0.0375 - 0.0125 is 0.024999999999999998 in floating point.
        let mut small = Mapper::starting_at(Some(0.0125));
        assert_eq!(cost(small.map(&result(0.0375))), Some(0.025));
        // Resumed: the first turn's share is unknown, the next one's is not.
        let mut resumed = Mapper::default();
        let first = resumed.map(&result(3.0));
        assert_eq!(cost(first.clone()), None);
        assert!(matches!(
            first[0],
            Event::Usage {
                input_tokens: Some(130),
                cache_read_tokens: Some(100),
                cache_write_tokens: Some(20),
                output_tokens: Some(5),
                ..
            }
        ));
        assert_eq!(cost(resumed.map(&result(3.5))), Some(0.5));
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
