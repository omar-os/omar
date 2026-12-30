//! `opencode serve`'s `/event` stream, mapped to OMAR's backend-neutral
//! [`Event`]s with nothing summarised away: text and reasoning parts as
//! deltas then finals (keyed by the part id), every tool part with its full
//! input, a running command's streamed output, its result with exit code and
//! truncation, edits as unified diffs, permission prompts, the turn's summed
//! usage and cost, and errors.
//!
//! The tests' `IGNORED` lists what the stream carries that the model leaves out, with
//! the reason; a recording's type that is in neither is a test failure.

use std::collections::HashMap;

use serde_json::{json, Value};

use crate::backend::events::{added_diff, hunks_diff, streamed, Event};

/// One model call's tokens (input counting cache reads and writes) and cost.
#[derive(Default)]
struct Used {
    input: u64,
    output: u64,
    read: u64,
    write: u64,
    cost: f64,
}

/// Maps one session's events. Another session's (a subagent's) are not this
/// agent's turn.
pub(crate) struct Mapper {
    session: String,
    /// Part types by part id, for deltas: `text` or `reasoning`.
    parts: HashMap<String, String>,
    /// Message roles by message id.
    roles: HashMap<String, String>,
    /// Tool calls shown, and how much output each streamed.
    tools: HashMap<String, usize>,
    /// The turn's model calls' tokens and cost, by message id.
    usage: HashMap<String, Used>,
    model: Option<String>,
}

impl Mapper {
    pub(crate) fn new(session: &str) -> Self {
        Mapper {
            session: session.to_owned(),
            parts: HashMap::new(),
            roles: HashMap::new(),
            tools: HashMap::new(),
            usage: HashMap::new(),
            model: None,
        }
    }

    /// The turn's usage so far.
    fn used(&self) -> Event {
        let used = self.usage.values().fold(Used::default(), |sum, used| Used {
            input: sum.input + used.input,
            output: sum.output + used.output,
            read: sum.read + used.read,
            write: sum.write + used.write,
            cost: sum.cost + used.cost,
        });
        Event::Usage {
            model: self.model.clone(),
            input_tokens: Some(used.input),
            output_tokens: Some(used.output),
            cache_read_tokens: Some(used.read),
            cache_write_tokens: Some(used.write),
            cost_usd: Some(used.cost),
        }
    }

    pub(crate) fn map(&mut self, event: &Value) -> Vec<Event> {
        let properties = &event["properties"];
        if properties["sessionID"]
            .as_str()
            .is_some_and(|session| session != self.session)
        {
            return Vec::new();
        }
        match event["type"].as_str().unwrap_or_default() {
            "message.updated" => {
                let info = &properties["info"];
                let id = info["id"].as_str().unwrap_or_default().to_owned();
                let role = info["role"].as_str().unwrap_or_default().to_owned();
                let before = self.used();
                if role == "assistant" {
                    let tokens = &info["tokens"];
                    let input = ["input", "cache.read", "cache.write"]
                        .iter()
                        .map(|key| match key.split_once('.') {
                            Some((a, b)) => tokens[a][b].as_u64(),
                            None => tokens[*key].as_u64(),
                        })
                        .map(Option::unwrap_or_default)
                        .sum();
                    let output = tokens["output"].as_u64().unwrap_or(0)
                        + tokens["reasoning"].as_u64().unwrap_or(0);
                    self.usage.insert(
                        id.clone(),
                        Used {
                            input,
                            output,
                            read: tokens["cache"]["read"].as_u64().unwrap_or(0),
                            write: tokens["cache"]["write"].as_u64().unwrap_or(0),
                            cost: info["cost"].as_f64().unwrap_or(0.0),
                        },
                    );
                    if let (Some(provider), Some(model)) =
                        (info["providerID"].as_str(), info["modelID"].as_str())
                    {
                        self.model = Some(format!("{provider}/{model}"));
                    }
                }
                self.roles.insert(id, role);
                // Most updates of a message repeat its counts.
                let used = self.used();
                if used == before {
                    return Vec::new();
                }
                vec![Event::UsageSoFar(Box::new(used))]
            }
            "message.part.delta" => {
                let id = properties["partID"].as_str().unwrap_or_default().to_owned();
                let text = properties["delta"].as_str().unwrap_or_default().to_owned();
                if properties["field"] != "text" || text.is_empty() {
                    return Vec::new();
                }
                match self.parts.get(&id).map(String::as_str) {
                    Some("reasoning") => vec![Event::thinking(id, text, true)],
                    _ => vec![Event::message(id, text, true)],
                }
            }
            "message.part.updated" => self.part(&properties["part"]),
            "session.status" if properties["status"]["type"] == "retry" => {
                let status = &properties["status"];
                vec![Event::status(
                    "busy",
                    Some(format!(
                        "retry {}: {}",
                        status["attempt"],
                        status["message"].as_str().unwrap_or_default()
                    )),
                )]
            }
            "session.idle" => {
                let mut events: Vec<Event> = self
                    .tools
                    .drain()
                    .map(|(id, _)| Event::tool_result(&id, "turn ended", None, true))
                    .collect();
                events.push(self.used());
                self.usage.clear();
                events
            }
            "session.error" => {
                let error = &properties["error"];
                let name = error["name"].as_str().unwrap_or("error");
                if name == "MessageAbortedError" {
                    return vec![Event::status("busy", Some("aborted".into()))];
                }
                vec![Event::error(format!(
                    "{name}: {}",
                    error["data"]["message"].as_str().unwrap_or("no message")
                ))]
            }
            "permission.asked" => vec![Event::ApprovalRequest {
                id: properties["id"].as_str().unwrap_or_default().to_owned(),
                tool: properties["permission"]
                    .as_str()
                    .unwrap_or("permission")
                    .to_owned(),
                input: json!({
                    "patterns": properties["patterns"],
                    "metadata": properties["metadata"],
                    "callID": properties["tool"]["callID"],
                }),
                reason: properties["metadata"]["description"]
                    .as_str()
                    .or(properties["title"].as_str())
                    .map(str::to_owned),
            }],
            "question.asked" => vec![Event::status(
                "busy",
                Some(format!(
                    "opencode asked a question: {}",
                    properties["questions"]
                )),
            )],
            _ => Vec::new(),
        }
    }

    fn part(&mut self, part: &Value) -> Vec<Event> {
        let id = part["id"].as_str().unwrap_or_default().to_owned();
        let kind = part["type"].as_str().unwrap_or_default();
        if matches!(kind, "text" | "reasoning") {
            self.parts.insert(id.clone(), kind.to_owned());
        }
        let user = part["messageID"]
            .as_str()
            .and_then(|message| self.roles.get(message))
            .is_some_and(|role| role == "user");
        let ended = !part["time"]["end"].is_null();
        let text = part["text"].as_str().unwrap_or_default().to_owned();
        match kind {
            "text" if !user && ended && !text.is_empty() => vec![Event::message(id, text, false)],
            "reasoning" if ended && !text.is_empty() => vec![Event::thinking(id, text, false)],
            "tool" => self.tool(part),
            _ => Vec::new(),
        }
    }

    fn tool(&mut self, part: &Value) -> Vec<Event> {
        let id = part["callID"].as_str().unwrap_or_default().to_owned();
        let name = part["tool"].as_str().unwrap_or("tool");
        let state = &part["state"];
        let status = state["status"].as_str().unwrap_or("pending");
        if status == "pending" {
            return Vec::new();
        }
        let mut events = Vec::new();
        if !self.tools.contains_key(&id) {
            self.tools.insert(id.clone(), 0);
            events.push(Event::ToolCall {
                id: id.clone(),
                name: name.to_owned(),
                input: state["input"].clone(),
            });
        }
        let metadata = &state["metadata"];
        match status {
            "running" => {
                let output = metadata["output"].as_str().unwrap_or_default();
                let seen = self.tools.entry(id.clone()).or_default();
                events.extend(streamed(&id, seen, output));
            }
            "completed" => {
                self.tools.remove(&id);
                let output = state["output"].as_str().unwrap_or_default();
                let mut result = Event::tool_result(&id, output, metadata["exit"].as_i64(), false);
                if let Event::ToolResult { truncated, .. } = &mut result {
                    *truncated |= metadata["truncated"] == true;
                }
                events.push(result);
                events.extend(file_changes(&id, name, &state["input"], metadata));
            }
            "error" => {
                self.tools.remove(&id);
                events.push(Event::tool_result(
                    &id,
                    state["error"].as_str().unwrap_or("error"),
                    metadata["exit"].as_i64(),
                    true,
                ));
            }
            _ => {}
        }
        events
    }
}

/// The files a completed tool changed, as unified diffs: apply_patch's
/// per-file patches, an edit's diff, or a write's new content.
fn file_changes(id: &str, tool: &str, input: &Value, metadata: &Value) -> Vec<Event> {
    if let Some(files) = metadata["files"].as_array().filter(|f| !f.is_empty()) {
        return files
            .iter()
            .filter_map(|file| {
                let path = file["filePath"].as_str()?;
                let patch = file["patch"].as_str().unwrap_or_default();
                Some(Event::file_change(Some(id), path, &patch_diff(path, patch)))
            })
            .collect();
    }
    let path = input["filePath"].as_str().or(input["path"].as_str());
    match (path, metadata["diff"].as_str(), tool) {
        (Some(path), Some(diff), _) if !diff.is_empty() => {
            vec![Event::file_change(Some(id), path, &patch_diff(path, diff))]
        }
        (Some(path), _, "write") => vec![Event::file_change(
            Some(id),
            path,
            &added_diff(path, input["content"].as_str().unwrap_or_default()),
        )],
        _ => Vec::new(),
    }
}

/// opencode's patches lead with `Index:` and a rule; from `---` on they are
/// unified diffs.
fn patch_diff(path: &str, patch: &str) -> String {
    match patch.find("--- ") {
        Some(start) => patch[start..].trim_end_matches('\n').to_owned() + "\n",
        None => hunks_diff(path, path, patch),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Event types (`type`, with a part's type and a tool's status, or a
    /// message's role) deliberately not mapped.
    const IGNORED: &[(&str, &str)] = &[
        ("server.connected", "the stream's transport"),
        ("server.heartbeat", "the stream's transport"),
        (
            "session.created",
            "the runner records the session it opened",
        ),
        ("session.updated", "the session's title and metadata"),
        (
            "session.status",
            "the runner tracks busy and idle; a retry maps to a status",
        ),
        (
            "session.diff",
            "the session's changed files, each already a file change of its tool",
        ),
        (
            "message.updated/user",
            "the runner logs the message it sent, or the steer it injected",
        ),
        (
            "message.updated/assistant",
            "per model call: summed into the turn's usage at session.idle",
        ),
        (
            "message.part.updated/step-start",
            "a model call's start: framing",
        ),
        (
            "message.part.updated/step-finish",
            "a model call's tokens: message.updated carries them",
        ),
        (
            "message.part.updated/text (open)",
            "a text part still being written: its deltas and its final follow",
        ),
        (
            "message.part.updated/text (user)",
            "the runner logs the message it sent, or the steer it injected",
        ),
        (
            "message.part.updated/reasoning (open)",
            "reasoning still being written: its deltas and its final follow",
        ),
        (
            "message.part.updated/reasoning (hidden)",
            "reasoning the provider does not show: no text to render",
        ),
        (
            "message.part.updated/tool/pending",
            "a call whose input is still being written: running carries it",
        ),
        (
            "file.edited",
            "a file a tool wrote: the tool's part carries its diff",
        ),
        (
            "file.watcher.updated",
            "a file changed on disk: as file.edited",
        ),
        (
            "permission.replied",
            "the runner logs how it answered each permission",
        ),
        ("plugin.added", "opencode's startup inventory"),
        ("catalog.updated", "opencode's startup inventory"),
        ("reference.updated", "opencode's startup inventory"),
        ("integration.updated", "opencode's startup inventory"),
    ];
    /// The type a recording's line is listed under.
    fn kind(event: &Value, roles: &HashMap<String, String>) -> String {
        let kind = event["type"].as_str().unwrap_or("?");
        let properties = &event["properties"];
        match kind {
            "message.updated" => format!(
                "{kind}/{}",
                properties["info"]["role"].as_str().unwrap_or("?")
            ),
            "message.part.updated" => {
                let part = &properties["part"];
                let ptype = part["type"].as_str().unwrap_or("?");
                let user = part["messageID"]
                    .as_str()
                    .and_then(|m| roles.get(m))
                    .is_some_and(|r| r == "user");
                let ended = !part["time"]["end"].is_null();
                let empty = part["text"].as_str().is_none_or(str::is_empty);
                match ptype {
                    "tool" => format!(
                        "{kind}/tool/{}",
                        part["state"]["status"].as_str().unwrap_or("?")
                    ),
                    "text" if user => format!("{kind}/text (user)"),
                    "text" | "reasoning" if !ended => format!("{kind}/{ptype} (open)"),
                    "reasoning" if empty => format!("{kind}/reasoning (hidden)"),
                    _ => format!("{kind}/{ptype}"),
                }
            }
            _ => kind.to_owned(),
        }
    }

    const SESSION: &str = "ses_d653d3097ffeK8MW8NJjnlHFob";

    fn map_all(fixture: &str, session: &str) -> Vec<Event> {
        let mut mapper = Mapper::new(session);
        let mut roles = HashMap::new();
        crate::backend::events::replay(
            fixture,
            IGNORED,
            |line, _| {
                let info = &line["properties"]["info"];
                if line["type"] == "message.updated" {
                    roles.insert(
                        info["id"].as_str().unwrap_or_default().to_owned(),
                        info["role"].as_str().unwrap_or_default().to_owned(),
                    );
                }
                kind(line, &roles)
            },
            |line| mapper.map(line),
        )
    }

    /// Recorded from opencode 1.19.5 serve (openai/gpt-6.1-terra, reasoning
    /// summaries on): bash `echo hi`, a file added then changed with
    /// apply_patch, an MCP call and the answer.
    #[test]
    fn a_recorded_turn_loses_nothing() {
        let events = map_all(
            include_str!("../../../tests/fixtures/protocol/opencode/full_detail.jsonl"),
            SESSION,
        );
        crate::backend::driver::assert_stream(&super::super::driver::OPENCODE, &events);
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolCall { name, input, .. } if name == "bash" && input["command"] == "echo hi")));
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolOutput { text, .. } if text == "hi\n")));
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolResult { output, exit_code: Some(0), error: false, .. } if output == "hi\n")));
        assert!(events.iter().any(|e| matches!(e,
            Event::FileChange { path, diff, .. } if path.ends_with("note.txt")
                && diff.starts_with("--- ") && diff.contains("@@ -0,0 +1,1 @@\n+hello\n"))));
        assert!(events.iter().any(|e| matches!(e,
            Event::FileChange { diff, .. } if diff.contains("-hello\n+hello world\n"))));
        assert!(events.iter().any(|e| matches!(e,
            Event::ToolResult { output, .. } if output == "pong x")));
        assert!(events.iter().any(|e| matches!(e,
            Event::Thinking { text, delta: false, .. } if text == "**Applying file patch**")));
        crate::backend::events::assert_finals(&events);
        crate::backend::events::assert_used_so_far(&events);
        // The user's own message is not echoed as the agent's.
        assert!(!events.iter().any(|e| matches!(e,
            Event::Message { text, .. } if text.contains("Think briefly first"))));
        let usage: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, Event::Usage { .. }))
            .collect();
        assert_eq!(usage.len(), 1);
        assert!(
            matches!(usage[0], Event::Usage { model: Some(m), input_tokens: Some(i), .. }
            if m == "openai/gpt-6.1-terra" && *i > 9000)
        );
        // Another session's events are not this turn's.
        let mut other = Mapper::new("other");
        assert!(
            include_str!("../../../tests/fixtures/protocol/opencode/full_detail.jsonl")
                .lines()
                .all(|line| other.map(&serde_json::from_str(line).unwrap()).is_empty())
        );
    }

    #[test]
    fn a_permission_prompt_is_an_approval_and_an_abort_is_no_error() {
        let mut mapper = Mapper::new("s");
        let asked = mapper.map(
            &json!({"type":"permission.asked","properties":{"sessionID":"s",
            "id":"per_1","permission":"bash","patterns":["rm x"],
            "metadata":{"command":"rm x","description":"Remove x"},"tool":{"callID":"c1"}}}),
        );
        assert_eq!(
            asked,
            [Event::ApprovalRequest {
                id: "per_1".into(),
                tool: "bash".into(),
                input: json!({"patterns":["rm x"],"metadata":{"command":"rm x","description":"Remove x"},"callID":"c1"}),
                reason: Some("Remove x".into()),
            }]
        );
        let aborted = mapper.map(
            &json!({"type":"session.error","properties":{"sessionID":"s",
            "error":{"name":"MessageAbortedError","data":{"message":"aborted"}}}}),
        );
        assert_eq!(aborted, [Event::status("busy", Some("aborted".into()))]);
    }

    #[test]
    fn an_edit_diff_and_a_write_become_file_changes() {
        let mut mapper = Mapper::new("s");
        let part = |tool: &str, input: Value, metadata: Value| {
            json!({"type":"message.part.updated","properties":{"sessionID":"s","part":{
                "type":"tool","tool":tool,"callID":tool,"state":{"status":"completed",
                "input":input,"output":"ok","metadata":metadata}}}})
        };
        let edit = mapper.map(&part(
            "edit",
            json!({"filePath":"/w/a.rs"}),
            json!({"diff":"Index: /w/a.rs\n===\n--- /w/a.rs\n+++ /w/a.rs\n@@ -1 +1 @@\n-x\n+y\n\n"}),
        ));
        assert_eq!(
            edit[2],
            Event::file_change(
                Some("edit"),
                "/w/a.rs",
                "--- /w/a.rs\n+++ /w/a.rs\n@@ -1 +1 @@\n-x\n+y\n"
            )
        );
        let write = mapper.map(&part(
            "write",
            json!({"filePath":"/w/n.txt","content":"hi\n"}),
            json!({}),
        ));
        assert_eq!(
            write[2],
            Event::file_change(Some("write"), "/w/n.txt", &added_diff("/w/n.txt", "hi\n"))
        );
    }
}
