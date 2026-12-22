//! The Agent Client Protocol's `session/update` notifications (Cursor's
//! `cursor-agent acp`, Antigravity's `agy acp`), mapped to OMAR's
//! backend-neutral [`Event`]s with nothing summarised away: message and
//! thought chunks as deltas, each run of them closed by a final; every tool
//! call with its full input (once the agent has sent it), its result with
//! exit code, edits as unified diffs, permission requests, the turn's usage
//! where the agent reports one (Antigravity; Cursor reports none), and
//! errors.
//!
//! [`IGNORED`] lists what the stream carries that the model leaves out, with
//! the reason; a recording's type that is in neither is a test failure.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::backend::events::{text_diff, Event};

/// Update types (`session/update/<sessionUpdate>`) deliberately not mapped.
#[cfg(test)]
pub(crate) const IGNORED: &[(&str, &str)] = &[
    (
        "session/update/available_commands_update",
        "the agent's slash commands, not the turn's work",
    ),
    (
        "session/update/session_info_update",
        "a title the agent gave the session",
    ),
    (
        "session/update/current_mode_update",
        "a setting, not the turn's work",
    ),
    (
        "session/update/config_option_update",
        "a setting, not the turn's work",
    ),
    (
        "session/update/user_message_chunk",
        "the runner logs the message it sent; on load, the history it replays",
    ),
    (
        "session/update/usage_update",
        "the context's fill: the turn's usage arrives with the prompt's answer",
    ),
    (
        "session/update/tool_call (no input yet)",
        "a call whose input the agent sends in a later update",
    ),
    (
        "session/update/tool_call_update (no news)",
        "a repeat of what the call already showed",
    ),
];

/// What the mapper knows of one tool call.
#[derive(Default)]
struct Call {
    /// The call's first title: Cursor's names its tool (`Terminal`).
    title: Option<String>,
    /// The name it was shown with: a permission request repeats less.
    name: Option<String>,
    shown: bool,
    done: bool,
}

/// Maps one session's updates.
pub(crate) struct Mapper {
    session: String,
    /// The run of chunks in progress: kind (`message`/`thinking`), id, text.
    open: Option<(&'static str, String, String)>,
    counter: u64,
    calls: HashMap<String, Call>,
    /// Antigravity's running turn usage.
    usage: Option<Value>,
}

impl Mapper {
    pub(crate) fn new(session: &str) -> Self {
        Mapper {
            session: session.to_owned(),
            open: None,
            counter: 0,
            calls: HashMap::new(),
            usage: None,
        }
    }

    /// One message from the agent: a `session/update`, a permission request,
    /// or the prompt's answer (`stopReason`), which ends the turn.
    pub(crate) fn map(&mut self, message: &Value) -> Vec<Event> {
        let params = &message["params"];
        if params["sessionId"]
            .as_str()
            .is_some_and(|session| session != self.session)
        {
            return Vec::new();
        }
        match message["method"].as_str() {
            Some("session/update") => self.update(&params["update"]),
            Some("session/request_permission") => {
                let call = &params["toolCall"];
                let (name, input) = self.tool(call);
                vec![Event::ApprovalRequest {
                    id: crate::backend::codex::events::request_id(&message["id"]),
                    tool: name,
                    input: if input.as_object().is_some_and(|o| !o.is_empty()) {
                        input
                    } else {
                        json!({"title": call["title"], "content": call["content"]})
                    },
                    reason: call["title"].as_str().map(str::to_owned),
                }]
            }
            None if !message["result"]["stopReason"].is_null() => self.end(&message["result"]),
            _ => Vec::new(),
        }
    }

    /// Close the run of chunks in progress with its final.
    fn close(&mut self) -> Vec<Event> {
        match self.open.take() {
            Some(("message", id, text)) => vec![Event::Message {
                id,
                text,
                delta: false,
            }],
            Some((_, id, text)) => vec![Event::Thinking {
                id,
                text,
                delta: false,
            }],
            None => Vec::new(),
        }
    }

    fn chunk(&mut self, kind: &'static str, update: &Value) -> Vec<Event> {
        let text = update["content"]["text"].as_str().unwrap_or_default();
        let mut events = Vec::new();
        let same = matches!(&self.open, Some((open, id, _)) if *open == kind
            && update["messageId"].as_str().is_none_or(|m| id.ends_with(m)));
        if !same {
            events.extend(self.close());
            self.counter += 1;
            let id = match update["messageId"].as_str() {
                Some(message) => format!("{}-{message}", self.counter),
                None => format!("acp-{}-{kind}", self.counter),
            };
            self.open = Some((kind, id, String::new()));
        }
        if let Some((_, id, buffered)) = &mut self.open {
            buffered.push_str(text);
            if !text.is_empty() {
                events.push(match kind {
                    "message" => Event::Message {
                        id: id.clone(),
                        text: text.into(),
                        delta: true,
                    },
                    _ => Event::Thinking {
                        id: id.clone(),
                        text: text.into(),
                        delta: true,
                    },
                });
            }
        }
        events
    }

    fn update(&mut self, update: &Value) -> Vec<Event> {
        match update["sessionUpdate"].as_str().unwrap_or_default() {
            "agent_message_chunk" => self.chunk("message", update),
            "agent_thought_chunk" => self.chunk("thinking", update),
            "tool_call" | "tool_call_update" => {
                let mut events = self.close();
                events.extend(self.call(update));
                events
            }
            "plan" => {
                let mut plan = String::new();
                for entry in update["entries"].as_array().into_iter().flatten() {
                    let mark = match entry["status"].as_str() {
                        Some("completed") => "[x]",
                        Some("in_progress") => "[~]",
                        _ => "[ ]",
                    };
                    plan.push_str(&format!(
                        "{mark} {}\n",
                        entry["content"].as_str().unwrap_or_default()
                    ));
                }
                vec![Event::status("busy", Some(plan.trim_end().to_owned()))]
            }
            "usage_update" => {
                if let Some(turn) = update["_meta"]["antigravity"].get("turnUsage") {
                    self.usage = Some(turn.clone());
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    /// A tool call's name and input. An MCP call is named as Claude Code
    /// names one, with its own arguments as the input.
    fn tool(&mut self, call: &Value) -> (String, Value) {
        let id = call["toolCallId"].as_str().unwrap_or_default().to_owned();
        let known = self.calls.entry(id).or_default();
        if known.title.is_none() {
            known.title = call["title"].as_str().map(str::to_owned);
        }
        let input = &call["rawInput"];
        let server = input["providerIdentifier"]
            .as_str()
            .or(input["ServerName"].as_str());
        let tool = input["toolName"].as_str().or(input["ToolName"].as_str());
        if let (Some(server), Some(tool)) = (server, tool) {
            let args = if input["args"].is_null() {
                &input["Arguments"]
            } else {
                &input["args"]
            };
            return (format!("mcp__{server}__{tool}"), args.clone());
        }
        let name = call["name"]
            .as_str()
            .map(str::to_owned)
            .or(known.name.clone())
            .or(known.title.clone())
            .or(call["kind"].as_str().map(str::to_owned))
            .unwrap_or_else(|| "tool".into());
        (name, input.clone())
    }

    fn call(&mut self, update: &Value) -> Vec<Event> {
        let id = update["toolCallId"].as_str().unwrap_or_default().to_owned();
        let (name, input) = self.tool(update);
        let status = update["status"].as_str();
        let has_input = input.as_object().is_some_and(|o| !o.is_empty());
        let ended = matches!(status, Some("completed" | "failed"));
        let mut events = Vec::new();
        let known = self.calls.entry(id.clone()).or_default();
        if !known.shown && (has_input || status == Some("in_progress") || ended) {
            known.shown = true;
            known.name = Some(name.clone());
            events.push(Event::ToolCall {
                id: id.clone(),
                name,
                input: if has_input {
                    input
                } else {
                    json!({"title": update["title"], "kind": update["kind"], "locations": update["locations"]})
                },
            });
        }
        if !ended || known.done {
            return events;
        }
        known.done = true;
        let raw = &update["rawOutput"];
        let texts: Vec<&str> = update["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| c["type"] == "content")
            .filter_map(|c| c["content"]["text"].as_str())
            .collect();
        let output = match (raw["stdout"].as_str(), raw["output"].as_str(), raw.as_str()) {
            (Some(out), _, _) => match raw["stderr"].as_str().filter(|e| !e.is_empty()) {
                Some(err) => format!("{out}\n{err}"),
                None => out.to_owned(),
            },
            (_, Some(out), _) | (_, _, Some(out)) => out.to_owned(),
            _ if !texts.is_empty() => texts.join("\n"),
            _ if raw.is_null() || raw.as_object().is_some_and(|o| o.is_empty()) => String::new(),
            _ => raw.to_string(),
        };
        let exit = raw["exitCode"].as_i64().or(raw["exit_code"].as_i64());
        let error = status == Some("failed") || exit.is_some_and(|code| code != 0);
        events.push(Event::tool_result(&id, &output, exit, error));
        if !error {
            for content in update["content"].as_array().into_iter().flatten() {
                if content["type"] != "diff" {
                    continue;
                }
                let Some(path) = content["path"].as_str() else {
                    continue;
                };
                let (old, new) = cursor_new_file(
                    content["oldText"].as_str(),
                    content["newText"].as_str().unwrap_or_default(),
                );
                events.push(Event::file_change(
                    Some(&id),
                    path,
                    &text_diff(path, old, new),
                ));
            }
        }
        events
    }

    /// The prompt's answer: the open run's final, the calls it never ended,
    /// and the turn's usage.
    fn end(&mut self, result: &Value) -> Vec<Event> {
        let mut events = self.close();
        let stop = result["stopReason"].as_str().unwrap_or_default();
        for (id, call) in self.calls.drain() {
            if call.shown && !call.done {
                events.push(Event::tool_result(&id, &format!("turn {stop}"), None, true));
            }
        }
        if !matches!(stop, "end_turn" | "cancelled") {
            events.push(Event::status("busy", Some(format!("turn stopped: {stop}"))));
        }
        let usage = match &result["usage"] {
            Value::Null => self.usage.take(),
            usage => Some(usage.clone()),
        };
        self.usage = None;
        if let Some(usage) = usage {
            let input = ["inputTokens", "cachedReadTokens", "cachedWriteTokens"]
                .iter()
                .filter_map(|key| usage[*key].as_u64())
                .sum();
            events.push(Event::Usage {
                model: None,
                input_tokens: Some(input),
                output_tokens: usage["outputTokens"].as_u64(),
                cost_usd: None,
            });
        }
        events
    }
}

/// Cursor (2026.12.15) reports a new file's diff with diff headers inside
/// the texts: `oldText` `-- /dev/null`, `newText` `++ b/<path>` then the
/// content. Read as no old text and the content.
fn cursor_new_file<'a>(old: Option<&'a str>, new: &'a str) -> (Option<&'a str>, &'a str) {
    match old {
        Some(old) if old.starts_with("-- /dev/null") => (
            None,
            new.strip_prefix("++ ")
                .and_then(|rest| rest.split_once('\n'))
                .map_or(new, |(_, content)| content),
        ),
        old => (old, new),
    }
}

/// The type a recording's line is listed under.
#[cfg(test)]
pub(crate) fn kind(message: &Value, quiet: bool) -> String {
    match message["method"].as_str() {
        Some("session/update") => {
            let update = &message["params"]["update"];
            let kind = format!(
                "session/update/{}",
                update["sessionUpdate"].as_str().unwrap_or("?")
            );
            match (kind.as_str(), quiet) {
                ("session/update/tool_call", true) => format!("{kind} (no input yet)"),
                ("session/update/tool_call_update", true) => format!("{kind} (no news)"),
                _ => kind,
            }
        }
        Some(method) => method.to_owned(),
        None => "result".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Replay a recording: the updates, permission requests and the
    /// prompt's answer (the other answers are the runner's own startup).
    fn map_all(fixture: &str, session: &str) -> Vec<Event> {
        let mut mapper = Mapper::new(session);
        let mut events = Vec::new();
        let mut silent = std::collections::BTreeSet::new();
        let mut mapped = std::collections::BTreeSet::new();
        for line in fixture.lines().filter(|l| !l.trim().is_empty()) {
            let value: Value = serde_json::from_str(line).unwrap();
            let out = mapper.map(&value);
            let kind = kind(&value, out.is_empty());
            if out.is_empty() {
                silent.insert(kind);
            } else {
                mapped.insert(kind);
            }
            events.extend(out);
        }
        let unmapped: Vec<_> = silent
            .into_iter()
            .filter(|k| !mapped.contains(k) && !IGNORED.iter().any(|(i, _)| i == k))
            .collect();
        assert!(unmapped.is_empty(), "unmapped types: {unmapped:?}");
        events
    }

    fn finals_replace_deltas(events: &[Event]) {
        for event in events {
            if let Event::Message {
                id, delta: true, ..
            }
            | Event::Thinking {
                id, delta: true, ..
            } = event
            {
                assert!(
                    events.iter().any(|e| matches!(e,
                        Event::Message { id: f, delta: false, .. } | Event::Thinking { id: f, delta: false, .. } if f == id)),
                    "deltas of {id} have no final"
                );
            }
        }
    }

    /// Recorded from cursor-agent 2026.12.15 (`acp`, gpt-5.3-codex): a
    /// thought, a shell command, a file written then edited, an MCP call
    /// (whose result Cursor does not report) and the answer. No usage.
    #[test]
    fn a_recorded_cursor_turn_loses_nothing() {
        let events = map_all(
            include_str!("../../../tests/fixtures/protocol/cursor/full_detail.jsonl"),
            "65f0593f-b492-451e-9d01-81d99bacba32",
        );
        crate::backend::driver::assert_stream(&crate::backend::acp::CURSOR, &events);
        finals_replace_deltas(&events);
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolCall { name, input, .. } if name == "Terminal" && input["command"].as_str().is_some_and(|c| c.ends_with("echo hi")))));
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolResult { output, exit_code: Some(0), error: false, .. } if output == "hi\n")));
        assert!(events.iter().any(|e| matches!(e,
            Event::FileChange { path, diff, .. } if path.ends_with("note.txt") && diff.starts_with("--- /dev/null") && diff.ends_with("+hello\n"))));
        assert!(events.iter().any(|e| matches!(e,
            Event::FileChange { diff, .. } if diff.contains("-hello\n+hello world\n"))));
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolCall { name, input, .. } if name == "mcp__audit__ping" && input["text"] == "x")));
        assert!(events.iter().any(|e| matches!(e,
            Event::ApprovalRequest { id, input, .. } if id == "0" && input["title"].as_str().is_some_and(|t| t.contains("echo hi")))));
        assert!(events.iter().any(|e| matches!(e,
            Event::ApprovalRequest { id, tool, .. } if id == "1" && tool == "mcp__audit__ping")));
        assert!(events
            .iter()
            .any(|e| matches!(e, Event::Thinking { delta: false, .. })));
        assert!(!events.iter().any(|e| matches!(e, Event::Usage { .. })));
    }

    /// Recorded from agy 1.6.1 (`agy acp`): a command, a file written then
    /// edited, an MCP call (each asking permission), and the turn's usage.
    #[test]
    fn a_recorded_antigravity_turn_loses_nothing() {
        let events = map_all(
            include_str!("../../../tests/fixtures/protocol/agy/full_detail.jsonl"),
            "77b51a0d-24f2-4bbe-9fc1-422cec475cd9",
        );
        crate::backend::driver::assert_stream(&crate::backend::acp::AGY, &events);
        finals_replace_deltas(&events);
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolCall { name, input, .. } if name == "run_command" && input["CommandLine"] == "echo hi")));
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolResult { output, exit_code: Some(0), error: false, .. } if output.contains("hi"))));
        assert!(events.iter().any(|e| matches!(e,
            Event::FileChange { diff, .. } if diff.starts_with("--- /dev/null") && diff.ends_with("+hello\n"))));
        assert!(events.iter().any(|e| matches!(e,
            Event::FileChange { diff, .. } if diff.contains("-hello\n+hello world\n"))));
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolResult { output, .. } if output == "pong x")));
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::ApprovalRequest { .. }))
                .count(),
            4
        );
        assert!(events.iter().any(|e| matches!(
            e,
            Event::Usage {
                input_tokens: Some(36714),
                output_tokens: Some(701),
                ..
            }
        )));
    }

    #[test]
    fn a_cancelled_turn_ends_its_running_calls() {
        let mut mapper = Mapper::new("s");
        let update =
            |u: Value| json!({"method":"session/update","params":{"sessionId":"s","update":u}});
        mapper.map(&update(
            json!({"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Hi"}}),
        ));
        let started = mapper.map(&update(json!({"sessionUpdate":"tool_call","toolCallId":"t",
            "title":"Terminal","kind":"execute","status":"in_progress","rawInput":{"command":"sleep 9"}})));
        assert!(matches!(&started[0], Event::Message { text, delta: false, .. } if text == "Hi"));
        let end = mapper.map(&json!({"id":3,"result":{"stopReason":"cancelled"}}));
        assert_eq!(end, [Event::tool_result("t", "turn cancelled", None, true)]);
    }
}
