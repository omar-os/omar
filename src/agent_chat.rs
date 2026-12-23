//! The dashboard's chat with an agent that runs under OMAR's protocol
//! runner: the agent's event log (`backend::events`) folded into a
//! transcript, tailed while the chat is open, and a composer whose message,
//! interrupt and approval answers go to the runner's inbox socket, the same
//! controls Mission Control's agent chat sends (`agent_stream`).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

use crate::agent_stream::Tail;
use crate::backend::events::{self, Event, Record};

/// How much history a chat opens with.
const HISTORY: usize = 300;
/// Most tool output lines a tool entry keeps for display.
const TOOL_LINES: usize = 4;

/// One entry of the transcript.
#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    /// A message the agent was given; `origin` is `operator`, `steer` or `omar`.
    User {
        origin: String,
        text: String,
    },
    Assistant {
        id: String,
        text: String,
    },
    Thinking {
        id: String,
        text: String,
    },
    Tool {
        id: String,
        name: String,
        summary: String,
        output: String,
        /// `None` while it runs; `Some(failed)` once it ended.
        failed: Option<bool>,
        exit_code: Option<i64>,
    },
    File {
        path: String,
        added: usize,
        removed: usize,
    },
    Approval {
        id: String,
        tool: String,
        detail: String,
        decision: Option<String>,
    },
    Error(String),
}

pub struct AgentChat {
    /// The agent's short name, for the title.
    pub title: String,
    pub socket: PathBuf,
    tail: Tail,
    /// Newest sequence number folded in, so a record read twice is skipped.
    last: Option<u64>,
    pub items: Vec<Item>,
    /// `busy`, `idle`, `blocked` or `error`, with its detail.
    pub state: String,
    pub detail: Option<String>,
    pub input: String,
    /// Lines scrolled up from the newest.
    pub scroll: usize,
    /// The outcome of the last control, written by the thread that sent it.
    pub notice: Arc<Mutex<Option<String>>>,
}

impl AgentChat {
    /// Open the chat of the agent whose runner listens on `socket` and logs
    /// to `log`.
    pub fn open(title: String, log: &Path, socket: PathBuf) -> Self {
        // Tail from the end first: anything written while history loads is
        // read again by the tail, and skipped by sequence number.
        let tail = Tail::at_end(log);
        let mut chat = AgentChat {
            title,
            socket,
            tail,
            last: None,
            items: Vec::new(),
            state: "idle".into(),
            detail: None,
            input: String::new(),
            scroll: 0,
            notice: Arc::new(Mutex::new(None)),
        };
        let (history, _) = events::page(log, None, HISTORY);
        for record in history {
            chat.apply(record);
        }
        chat
    }

    /// Fold in what the agent did since the last poll. Whether anything changed.
    pub fn poll(&mut self) -> bool {
        let records = self.tail.read();
        let changed = !records.is_empty();
        for record in records {
            self.apply(record);
        }
        changed
    }

    fn apply(&mut self, record: Record) {
        if self.last.is_some_and(|last| record.seq <= last) {
            return;
        }
        self.last = Some(record.seq);
        match record.event {
            Event::User { text, origin, .. } => self.items.push(Item::User { origin, text }),
            Event::Message { id, text, delta } => self.fold(id, text, delta, false),
            Event::Thinking { id, text, delta } => self.fold(id, text, delta, true),
            Event::ToolCall { id, name, input } => {
                let summary = crate::backend::tool_line::summary(&name, &input);
                self.items.push(Item::Tool {
                    id,
                    name,
                    summary,
                    output: String::new(),
                    failed: None,
                    exit_code: None,
                });
            }
            Event::ToolOutput { id, text } => {
                if let Some(Item::Tool { output, .. }) = self.tool(&id) {
                    output.push_str(&text);
                    keep_last_lines(output, TOOL_LINES);
                }
            }
            Event::ToolResult {
                id,
                output: result,
                exit_code: code,
                error,
                ..
            } => {
                if let Some(Item::Tool {
                    output,
                    failed,
                    exit_code,
                    ..
                }) = self.tool(&id)
                {
                    if !result.is_empty() {
                        *output = result;
                        keep_last_lines(output, TOOL_LINES);
                    }
                    *failed = Some(error || code.is_some_and(|code| code != 0));
                    *exit_code = code;
                }
            }
            Event::FileChange { path, diff, .. } => {
                let count = |sign: char, other: &str| {
                    diff.lines()
                        .filter(|line| line.starts_with(sign) && !line.starts_with(other))
                        .count()
                };
                self.items.push(Item::File {
                    path,
                    added: count('+', "+++"),
                    removed: count('-', "---"),
                });
            }
            Event::ApprovalRequest {
                id,
                tool,
                input,
                reason,
            } => {
                let detail =
                    reason.unwrap_or_else(|| crate::backend::tool_line::summary(&tool, &input));
                self.items.push(Item::Approval {
                    id,
                    tool,
                    detail,
                    decision: None,
                });
            }
            Event::ApprovalResolution { id, decision, by } => {
                for item in self.items.iter_mut().rev() {
                    if let Item::Approval {
                        id: i, decision: d, ..
                    } = item
                    {
                        if *i == id {
                            *d = Some(format!("{decision} ({by})"));
                            break;
                        }
                    }
                }
            }
            Event::Status { state, detail } => {
                // A tool still open when the agent stops never got its result
                // (interrupted, or the runner restarted).
                if matches!(state.as_str(), "idle" | "error") {
                    for item in &mut self.items {
                        if let Item::Tool {
                            failed: failed @ None,
                            ..
                        } = item
                        {
                            *failed = Some(true);
                        }
                    }
                }
                self.state = state;
                self.detail = detail;
            }
            Event::Usage { .. } => {}
            Event::Error { message } => self.items.push(Item::Error(message)),
        }
    }

    /// Apply a message or thinking event to its entry: a delta appends, a
    /// final replaces; either starts the entry when there is none.
    fn fold(&mut self, id: String, text: String, delta: bool, thinking: bool) {
        let slot = self.items.iter_mut().rev().find_map(|item| match item {
            Item::Assistant { id: i, text } if !thinking && *i == id => Some(text),
            Item::Thinking { id: i, text } if thinking && *i == id => Some(text),
            _ => None,
        });
        match slot {
            Some(existing) if delta => existing.push_str(&text),
            Some(existing) => *existing = text,
            None if thinking => self.items.push(Item::Thinking { id, text }),
            None => self.items.push(Item::Assistant { id, text }),
        }
    }

    fn tool(&mut self, id: &str) -> Option<&mut Item> {
        self.items
            .iter_mut()
            .rev()
            .find(|item| matches!(item, Item::Tool { id: i, .. } if i == id))
    }

    /// The approval the agent still waits on, if any: the newest unanswered.
    pub fn pending_approval(&self) -> Option<&str> {
        self.items.iter().rev().find_map(|item| match item {
            Item::Approval {
                id, decision: None, ..
            } => Some(id.as_str()),
            _ => None,
        })
    }

    pub fn busy(&self) -> bool {
        matches!(self.state.as_str(), "busy" | "blocked")
    }

    /// Send the composer's text: it steers a running turn when the backend
    /// takes it, else waits for the next turn.
    pub fn send(&mut self) {
        let text = self.input.trim().to_owned();
        if text.is_empty() {
            return;
        }
        self.input.clear();
        self.scroll = 0;
        self.control("message", json!({"text": text}));
    }

    pub fn interrupt(&self) {
        self.control("interrupt", json!({}));
    }

    pub fn answer(&self, allow: bool) {
        if let Some(id) = self.pending_approval() {
            let decision = if allow { "allow" } else { "deny" };
            self.control("approval", json!({"id": id, "decision": decision}));
        }
    }

    /// Hand a control to the runner off the dashboard's thread: an interrupt
    /// waits for the backend to stop.
    fn control(&self, action: &'static str, body: Value) {
        let socket = self.socket.clone();
        let notice = self.notice.clone();
        *lock(&notice) = Some(format!("{action}…"));
        std::thread::spawn(move || {
            let reply = crate::agent_stream::request(action, &body)
                .and_then(|request| crate::backend::managed::request(&socket, &request));
            *lock(&notice) = Some(describe(action, reply));
        });
    }

    pub fn notice(&self) -> Option<String> {
        lock(&self.notice).clone()
    }
}

fn lock(notice: &Mutex<Option<String>>) -> std::sync::MutexGuard<'_, Option<String>> {
    notice.lock().unwrap_or_else(|e| e.into_inner())
}

/// What the runner said to a control, in a few words.
fn describe(action: &str, reply: anyhow::Result<Value>) -> String {
    match reply {
        Err(error) => format!("{action} failed: {error:#}"),
        Ok(reply) => match reply["error"].as_str() {
            Some(error) => format!("{action} refused: {error}"),
            None if reply["steered"] == true => "Steered the running turn".into(),
            None if reply["queued"] == true => "Queued for the next turn".into(),
            None if action == "message" => "Sent".into(),
            None if action == "interrupt" => "Interrupted".into(),
            None => "Answered".into(),
        },
    }
}

fn keep_last_lines(text: &mut String, n: usize) {
    let lines: Vec<&str> = text.lines().collect();
    if lines.len() > n {
        *text = lines[lines.len() - n..].join("\n");
    }
}

/// The runner socket of `session`, when it runs under the protocol runner.
pub fn runner_socket(client: &crate::tmux::TmuxClient, session: &str) -> Option<PathBuf> {
    crate::backend::managed::from_stamp(&client.session_delivery(session)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::events::Log;

    fn chat_over(events: Vec<Event>) -> (AgentChat, Log, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let path = events::log_path(dir.path(), "s");
        let mut log = Log::open(&path).unwrap();
        for event in events {
            log.push(event);
        }
        log.flush();
        let chat = AgentChat::open("s".into(), &path, dir.path().join("none.sock"));
        (chat, log, dir)
    }

    #[test]
    fn history_folds_into_a_transcript() {
        let (chat, _log, _dir) = chat_over(vec![
            Event::User {
                id: "u".into(),
                text: "hi".into(),
                origin: "operator".into(),
            },
            Event::status("busy", None),
            Event::message("m", "Hel", true),
            Event::ToolCall {
                id: "t".into(),
                name: "Bash".into(),
                input: json!({"command": "false"}),
            },
            Event::tool_result("t", "boom", Some(1), false),
            Event::message("m", "Hello", false),
            Event::file_change(None, "a.rs", "--- a.rs\n+++ a.rs\n-old\n+new\n+more\n"),
            Event::status("idle", None),
        ]);
        assert_eq!(chat.state, "idle");
        assert_eq!(
            chat.items[0],
            Item::User {
                origin: "operator".into(),
                text: "hi".into()
            }
        );
        assert!(chat.items.contains(&Item::Assistant {
            id: "m".into(),
            text: "Hello".into()
        }));
        assert!(chat.items.iter().any(|item| matches!(item,
            Item::Tool { summary, failed: Some(true), exit_code: Some(1), output, .. }
                if summary == "false" && output == "boom")));
        assert!(chat.items.contains(&Item::File {
            path: "a.rs".into(),
            added: 2,
            removed: 1
        }));
    }

    #[test]
    fn the_tail_streams_deltas_and_approvals_once() {
        let (mut chat, mut log, _dir) = chat_over(vec![Event::status("idle", None)]);
        assert!(!chat.poll());
        log.push(Event::status("busy", None));
        log.push(Event::message("m", "a", true));
        log.flush();
        log.push(Event::message("m", "b", true));
        log.flush();
        log.push(Event::ApprovalRequest {
            id: "p".into(),
            tool: "Bash".into(),
            input: json!({"command": "rm -rf build"}),
            reason: None,
        });
        assert!(chat.poll());
        assert!(chat.busy());
        assert!(chat.items.contains(&Item::Assistant {
            id: "m".into(),
            text: "ab".into()
        }));
        assert_eq!(chat.pending_approval(), Some("p"));
        log.push(Event::resolution("p", true, "operator"));
        log.push(Event::ToolCall {
            id: "t".into(),
            name: "Bash".into(),
            input: json!({"command": "sleep 9"}),
        });
        chat.poll();
        assert_eq!(chat.pending_approval(), None);
        log.push(Event::status("idle", Some("interrupted".into())));
        chat.poll();
        assert!(
            matches!(
                chat.items.last(),
                Some(Item::Tool {
                    failed: Some(true),
                    ..
                })
            ),
            "a tool open when the turn stopped is shown stopped"
        );
        assert!(!chat.poll(), "nothing is read twice");
        assert_eq!(chat.items.len(), 3);
    }

    #[test]
    fn a_control_reaches_the_runner_socket_and_reports_its_answer() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("runner.sock");
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            use std::io::{BufRead, Write};
            let (stream, _) = listener.accept().unwrap();
            let mut line = String::new();
            std::io::BufReader::new(&stream)
                .read_line(&mut line)
                .unwrap();
            (&stream)
                .write_all(b"{\"accepted\":\"x\",\"steered\":true}\n")
                .unwrap();
            serde_json::from_str::<Value>(&line).unwrap()
        });
        let path = events::log_path(dir.path(), "s");
        let mut chat = AgentChat::open("s".into(), &path, socket);
        chat.input = "  go left \n".into();
        chat.send();
        assert!(chat.input.is_empty());
        assert_eq!(
            server.join().unwrap(),
            json!({"text": "go left", "operator": true})
        );
        for _ in 0..200 {
            if chat.notice().as_deref() == Some("Steered the running turn") {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("notice was {:?}", chat.notice());
    }

    #[test]
    fn a_missing_runner_is_reported_not_hidden() {
        assert!(describe("message", Err(anyhow::anyhow!("not running"))).contains("not running"));
        assert_eq!(
            describe("interrupt", Ok(json!({"error": "the agent is idle"}))),
            "interrupt refused: the agent is idle"
        );
    }
}
