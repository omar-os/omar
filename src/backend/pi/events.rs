//! Pi's RPC events, mapped to OMAR's backend-neutral [`Event`]s with
//! nothing summarised away: text and thinking deltas then finals (keyed by
//! the message's timestamp and the block's index), every tool execution
//! with its arguments, its streamed output, its result with bash's exit code
//! and truncation, edits as unified diffs, an extension's confirm dialog as
//! an approval, the run's summed usage, and errors.
//!
//! [`IGNORED`] lists what the stream carries that the model leaves out, with
//! the reason; a recording's type that is in neither is a test failure.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::backend::events::{added_diff, bounded, hunks_diff, Event};
use crate::backend::tool_line::text_of;

/// Record types (`type`, `message_update/<event>` for streaming updates,
/// `message_start|end/<role>` for messages) deliberately not mapped.
#[cfg(test)]
pub(crate) const IGNORED: &[(&str, &str)] = &[
    (
        "response",
        "a command's acknowledgement: the runner reads it",
    ),
    ("agent_start", "the runner marks the turn busy itself"),
    (
        "agent_end",
        "a low-level run's end; `agent_settled` ends the turn",
    ),
    ("turn_start", "one model call's start: its message follows"),
    (
        "turn_end",
        "one model call's end: its message and results were mapped",
    ),
    (
        "message_start/system",
        "the system prompt OMAR gave, not the agent's work",
    ),
    (
        "message_end/system",
        "the system prompt OMAR gave, not the agent's work",
    ),
    (
        "message_start/user",
        "the runner logs the message it sent, or the steer it injected",
    ),
    (
        "message_end/user",
        "the runner logs the message it sent, or the steer it injected",
    ),
    (
        "message_start/assistant",
        "empty: its updates and its end follow",
    ),
    (
        "message_start/toolResult",
        "the tool's result is mapped from tool_execution_end",
    ),
    (
        "message_end/toolResult",
        "the tool's result is mapped from tool_execution_end",
    ),
    (
        "message_update/start",
        "the provider stream's start: framing",
    ),
    ("message_update/text_start", "a block's start: framing"),
    ("message_update/thinking_start", "a block's start: framing"),
    (
        "message_update/text_end",
        "the block's whole text: message_end carries it as the final",
    ),
    (
        "message_update/thinking_end",
        "the block's whole text: message_end carries it as the final",
    ),
    (
        "message_update/toolcall_start",
        "arguments being written: tool_execution_start carries them whole",
    ),
    (
        "message_update/toolcall_delta",
        "arguments being written: tool_execution_start carries them whole",
    ),
    (
        "message_update/toolcall_end",
        "arguments being written: tool_execution_start carries them whole",
    ),
    (
        "message_update/done",
        "the provider stream's end: message_end follows",
    ),
    (
        "queue_update",
        "Pi's own steering queue: the runner logs each steer it sends",
    ),
    (
        "entry_appended",
        "an extension's bookkeeping in the session file",
    ),
    ("session_info_changed", "a title Pi gave the session"),
    ("thinking_level_changed", "a setting, not the agent's work"),
];

/// Maps one process's events.
#[derive(Default)]
pub(crate) struct Mapper {
    /// The assistant message in progress, by its timestamp.
    message: String,
    /// Output a tool has streamed so far, by call id: Pi's partial results
    /// are cumulative, the model's deltas are not.
    streamed: HashMap<String, usize>,
    /// Arguments of running tools, by call id, for their file changes.
    args: HashMap<String, Value>,
    /// The run's tokens and cost: input, output.
    used: [u64; 2],
    cost: f64,
    pub(crate) model: Option<String>,
}

impl Mapper {
    fn block(&self, index: &Value) -> String {
        format!("{}-{}", self.message, index.as_u64().unwrap_or(0))
    }

    pub(crate) fn map(&mut self, event: &Value) -> Vec<Event> {
        match event["type"].as_str().unwrap_or_default() {
            "message_start" if event["message"]["role"] == "assistant" => {
                self.message = stamp(&event["message"]);
                Vec::new()
            }
            "message_update" => {
                let update = &event["assistantMessageEvent"];
                let text = update["delta"].as_str().unwrap_or_default().to_owned();
                let id = self.block(&update["contentIndex"]);
                match update["type"].as_str() {
                    Some("text_delta") => vec![Event::Message {
                        id,
                        text,
                        delta: true,
                    }],
                    Some("thinking_delta") => vec![Event::Thinking {
                        id,
                        text,
                        delta: true,
                    }],
                    // The operator's interrupt: the turn's end says so.
                    Some("error") if update["reason"] == "aborted" => Vec::new(),
                    Some("error") => vec![Event::error(
                        update["error"]["errorMessage"]
                            .as_str()
                            .or(update["reason"].as_str())
                            .unwrap_or("provider error"),
                    )],
                    _ => Vec::new(),
                }
            }
            "message_end" if event["message"]["role"] == "assistant" => {
                self.said(&event["message"])
            }
            "tool_execution_start" => {
                let id = event["toolCallId"].as_str().unwrap_or_default().to_owned();
                self.args.insert(id.clone(), event["args"].clone());
                vec![Event::ToolCall {
                    id,
                    name: event["toolName"].as_str().unwrap_or("tool").to_owned(),
                    input: event["args"].clone(),
                }]
            }
            "tool_execution_update" => {
                let id = event["toolCallId"].as_str().unwrap_or_default();
                let output = text_of(&event["partialResult"]["content"]);
                let seen = self.streamed.entry(id.to_owned()).or_default();
                match output.get(*seen..).filter(|new| !new.is_empty()) {
                    Some(new) => {
                        let new = new.to_owned();
                        *seen = output.len();
                        vec![Event::ToolOutput {
                            id: id.to_owned(),
                            text: new,
                        }]
                    }
                    None => Vec::new(),
                }
            }
            "tool_execution_end" => self.tool_end(event),
            "agent_settled" => {
                let [input, output] = std::mem::take(&mut self.used);
                let cost = std::mem::take(&mut self.cost);
                let mut events = Vec::new();
                if event["aborted"] == true {
                    events.push(Event::status("busy", Some("aborted".into())));
                }
                events.push(Event::Usage {
                    model: self.model.clone(),
                    input_tokens: Some(input),
                    output_tokens: Some(output),
                    cost_usd: Some(cost),
                });
                events
            }
            "extension_ui_request" => match event["method"].as_str().unwrap_or_default() {
                "confirm" => vec![Event::ApprovalRequest {
                    id: event["id"].as_str().unwrap_or_default().to_owned(),
                    tool: event["title"].as_str().unwrap_or("confirm").to_owned(),
                    input: json!({"message": event["message"]}),
                    reason: event["title"].as_str().map(str::to_owned),
                }],
                "select" | "input" | "editor" => vec![Event::status(
                    "busy",
                    Some(format!(
                        "an extension asked for {}: {} (answered cancelled)",
                        event["method"].as_str().unwrap_or_default(),
                        event["title"].as_str().unwrap_or_default()
                    )),
                )],
                "notify" => vec![Event::status(
                    "busy",
                    event["message"].as_str().map(str::to_owned),
                )],
                // setStatus, setWidget, setTitle, set_editor_text: the
                // terminal UI's chrome.
                _ => Vec::new(),
            },
            "extension_error" => vec![Event::error(format!(
                "extension error ({}): {}",
                event["event"].as_str().unwrap_or_default(),
                event["error"].as_str().unwrap_or_default()
            ))],
            "auto_retry_start" => vec![Event::status(
                "busy",
                Some(format!(
                    "retry {} of {}: {}",
                    event["attempt"],
                    event["maxAttempts"],
                    event["errorMessage"].as_str().unwrap_or_default()
                )),
            )],
            "auto_retry_end" if event["success"] == false => vec![Event::error(
                event["finalError"].as_str().unwrap_or("retries failed"),
            )],
            "auto_retry_end" => vec![Event::status("busy", Some("retry succeeded".into()))],
            "compaction_start" => vec![Event::status(
                "busy",
                Some(format!(
                    "compacting context ({})",
                    event["reason"].as_str().unwrap_or_default()
                )),
            )],
            "compaction_end" => match event["errorMessage"].as_str() {
                Some(error) => vec![Event::error(format!("compaction failed: {error}"))],
                None => vec![Event::status("busy", Some("context compacted".into()))],
            },
            _ => Vec::new(),
        }
    }

    /// An assistant message's end: its text and thinking blocks as finals,
    /// and its usage counted toward the run's.
    fn said(&mut self, message: &Value) -> Vec<Event> {
        self.message = stamp(message);
        let usage = &message["usage"];
        self.used[0] += ["input", "cacheRead", "cacheWrite"]
            .iter()
            .filter_map(|key| usage[*key].as_u64())
            .sum::<u64>();
        self.used[1] += usage["output"].as_u64().unwrap_or(0);
        self.cost += usage["cost"]["total"].as_f64().unwrap_or(0.0);
        if let (Some(provider), Some(model)) =
            (message["provider"].as_str(), message["model"].as_str())
        {
            self.model = Some(format!("{provider}/{model}"));
        }
        let mut events = Vec::new();
        for (index, block) in message["content"]
            .as_array()
            .into_iter()
            .flatten()
            .enumerate()
        {
            let id = self.block(&json!(index));
            match block["type"].as_str() {
                Some("text") => events.extend(
                    block["text"]
                        .as_str()
                        .filter(|t| !t.is_empty())
                        .map(|text| Event::Message {
                            id,
                            text: text.into(),
                            delta: false,
                        }),
                ),
                Some("thinking") => {
                    events.extend(block["thinking"].as_str().filter(|t| !t.is_empty()).map(
                        |text| Event::Thinking {
                            id,
                            text: text.into(),
                            delta: false,
                        },
                    ))
                }
                _ => {}
            }
        }
        if message["stopReason"] == "error" {
            if let Some(error) = message["errorMessage"].as_str() {
                events.push(Event::error(error));
            }
        }
        events
    }

    fn tool_end(&mut self, event: &Value) -> Vec<Event> {
        let id = event["toolCallId"].as_str().unwrap_or_default();
        self.streamed.remove(id);
        let args = self
            .args
            .remove(id)
            .unwrap_or_else(|| event["args"].clone());
        let result = &event["result"];
        let structured = &result["structuredContent"];
        let error = event["isError"] == true;
        let (output, cut) = bounded(&text_of(&result["content"]));
        let mut events = vec![Event::ToolResult {
            id: id.to_owned(),
            output,
            exit_code: structured["exit_code"].as_i64(),
            error,
            truncated: cut || structured["truncated"] == true,
        }];
        if error {
            return events;
        }
        let path = args["path"].as_str().or(args["file_path"].as_str());
        let details = &result["details"];
        match (event["toolName"].as_str(), path) {
            (_, Some(path)) if details["patch"].is_string() => {
                let patch = details["patch"].as_str().unwrap_or_default();
                events.push(Event::file_change(
                    Some(id),
                    path,
                    &hunks_diff(path, path, patch),
                ));
            }
            (Some("write"), Some(path)) => {
                let content = args["content"].as_str().unwrap_or_default();
                events.push(Event::file_change(
                    Some(id),
                    path,
                    &added_diff(path, content),
                ));
            }
            _ => {}
        }
        events
    }
}

/// A message's key: its timestamp, the same at its start and its end.
fn stamp(message: &Value) -> String {
    format!("pi-{}", message["timestamp"].as_u64().unwrap_or(0))
}

/// The type a recording's line is listed under.
#[cfg(test)]
pub(crate) fn kind(event: &Value) -> String {
    let kind = event["type"].as_str().unwrap_or("?");
    match kind {
        "message_update" => format!(
            "message_update/{}",
            event["assistantMessageEvent"]["type"]
                .as_str()
                .unwrap_or("?")
        ),
        "message_start" | "message_end" => format!(
            "{kind}/{}",
            event["message"]["role"].as_str().unwrap_or("?")
        ),
        "extension_ui_request" => format!(
            "extension_ui_request/{}",
            event["method"].as_str().unwrap_or("?")
        ),
        _ => kind.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map_all(fixture: &str) -> Vec<Event> {
        let mut mapper = Mapper::default();
        let (unmapped, events) =
            crate::backend::runner::unmapped(fixture, kind, IGNORED, |line| mapper.map(line));
        assert!(unmapped.is_empty(), "unmapped types: {unmapped:?}");
        events
    }

    /// Recorded from pi 1.4.0 in RPC mode (a scripted OpenAI-compatible
    /// model: Pi's OpenAI sign-in here fails to refresh, so the events are
    /// Pi's own and the model's words are not): thinking, bash `echo hi`, a
    /// file written then edited, an MCP call and the answer.
    #[test]
    fn a_recorded_turn_loses_nothing() {
        let events = map_all(include_str!(
            "../../../tests/fixtures/protocol/pi/full_detail.jsonl"
        ));
        crate::backend::driver::assert_stream(&super::super::driver::PI, &events);
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolCall { name, input, .. } if name == "bash" && input["command"] == "echo hi")));
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolOutput { text, .. } if text == "hi\n")));
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolResult { output, exit_code: Some(0), error: false, truncated: false, .. } if output == "hi\n")));
        assert!(events.iter().any(|e| matches!(e,
            Event::FileChange { path, diff, .. } if path == "note.txt" && diff.starts_with("--- /dev/null") && diff.contains("+hello\n"))));
        assert!(events.iter().any(|e| matches!(e,
            Event::FileChange { diff, .. } if diff.contains("-hello\n") && diff.contains("+hello world\n"))));
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolResult { output, .. } if output == "pong x")));
        for (kind, delta) in [("message", true), ("thinking", true)] {
            let deltas: Vec<_> = events
                .iter()
                .filter_map(|e| match e {
                    Event::Message { id, delta: d, .. } if kind == "message" && *d == delta => {
                        Some(id)
                    }
                    Event::Thinking { id, delta: d, .. } if kind == "thinking" && *d == delta => {
                        Some(id)
                    }
                    _ => None,
                })
                .collect();
            assert!(!deltas.is_empty(), "no {kind} deltas");
            for id in deltas {
                assert!(
                    events.iter().any(|e| matches!(e,
                        Event::Message { id: f, delta: false, .. } | Event::Thinking { id: f, delta: false, .. } if f == id)),
                    "{kind} deltas of {id} have no final"
                );
            }
        }
        assert!(events.iter().any(|e| matches!(e,
            Event::Usage { model: Some(model), input_tokens: Some(500), output_tokens: Some(100), .. } if model == "mock/mock")));
    }

    #[test]
    fn cumulative_partial_output_streams_as_deltas() {
        let mut mapper = Mapper::default();
        let update = |text: &str| json!({"type":"tool_execution_update","toolCallId":"t","partialResult":{"content":[{"type":"text","text":text}]}});
        assert_eq!(
            mapper.map(&update("a\n")),
            [Event::ToolOutput {
                id: "t".into(),
                text: "a\n".into()
            }]
        );
        assert_eq!(mapper.map(&update("a\n")), []);
        assert_eq!(
            mapper.map(&update("a\nb\n")),
            [Event::ToolOutput {
                id: "t".into(),
                text: "b\n".into()
            }]
        );
    }

    #[test]
    fn a_truncated_failed_command_keeps_its_exit_code() {
        let events = Mapper::default().map(&json!({"type":"tool_execution_end","toolCallId":"t","toolName":"bash",
            "result":{"content":[{"type":"text","text":"boom"}],"structuredContent":{"exit_code":2,"truncated":true}},"isError":true}));
        assert_eq!(
            events,
            [Event::ToolResult {
                id: "t".into(),
                output: "boom".into(),
                exit_code: Some(2),
                error: true,
                truncated: true
            }]
        );
    }

    #[test]
    fn an_extension_confirm_is_an_approval() {
        let events = Mapper::default().map(&json!({"type":"extension_ui_request","id":"u1",
            "method":"confirm","title":"Allow bash?","message":"rm -rf x"}));
        assert_eq!(
            events,
            [Event::ApprovalRequest {
                id: "u1".into(),
                tool: "Allow bash?".into(),
                input: json!({"message":"rm -rf x"}),
                reason: Some("Allow bash?".into()),
            }]
        );
    }
}
