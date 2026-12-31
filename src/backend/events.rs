//! One event stream for every backend: what an agent says, thinks and does,
//! in a shape that does not depend on which CLI runs it. Each protocol driver
//! (`backend::*::driver`) maps everything its backend's stream carries into
//! [`Event`]s; the runner appends them to the agent's log; Mission Control
//! pages and tails that log (`GET /v1/agents/<name>/events`) to render the
//! agent's chat with its tool cards, diffs, thinking and approvals.
//!
//! The log is JSON lines, one [`Record`] each, bounded by rotation: past
//! [`ROTATE_BYTES`] the file becomes `<log>.1` (replacing the older one) and a
//! new file starts, so an agent keeps between one and two files of history.

use std::io::{BufRead, Seek, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A file rotates once it grows past this.
pub const ROTATE_BYTES: u64 = 4 * 1024 * 1024;
/// Longest tool output, diff or input text kept in one event, in bytes; the
/// rest is cut from the middle and the event says `truncated`.
pub const MAX_TEXT: usize = 64 * 1024;
/// Deltas of one message are written at most this often.
const DELTA_FLUSH: Duration = Duration::from_millis(150);

/// What an agent's turn did, backend-neutral.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Event {
    /// A message the agent was given: the operator's (`operator`), a steer
    /// injected mid-turn (`steer`), or an OMAR coordination event (`omar`).
    User {
        id: String,
        text: String,
        origin: String,
    },
    /// Assistant text. `delta` events append to the message `id`; a final
    /// (`delta: false`) carries the whole message and replaces them.
    Message {
        id: String,
        text: String,
        delta: bool,
    },
    /// Reasoning or thinking, same delta rule as `Message`.
    Thinking {
        id: String,
        text: String,
        delta: bool,
    },
    /// A tool call, with its full input.
    ToolCall {
        id: String,
        name: String,
        input: Value,
    },
    /// Output a tool streams while it runs, appended to the call `id`.
    ToolOutput { id: String, text: String },
    /// A tool call's end.
    ToolResult {
        id: String,
        output: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i64>,
        error: bool,
        truncated: bool,
    },
    /// A file the agent changed, as a unified diff when the backend gives
    /// one (else the new content or empty).
    FileChange {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        path: String,
        diff: String,
        truncated: bool,
    },
    /// The backend asks the host to allow something.
    ApprovalRequest {
        id: String,
        tool: String,
        input: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// How an approval was answered (`allow`/`deny`), and by whom
    /// (`operator`, `policy`, `cancelled`).
    ApprovalResolution {
        id: String,
        decision: String,
        by: String,
    },
    /// The agent's state: `busy`, `idle`, `blocked` or `error`.
    Status {
        state: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<String>,
    },
    /// Token use the backend reported for one turn. `input_tokens` counts
    /// every input token, cache reads and writes included; `cache_read_tokens`
    /// and `cache_write_tokens` say how many of them were, where the backend
    /// tells. `cost_usd` is the turn's, never a running total.
    Usage {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_read_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cache_write_tokens: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cost_usd: Option<f64>,
    },
    /// The `Usage` of the turn in progress so far, from a backend that tells
    /// before the turn ends: the ledger counts it until the turn's own
    /// `Usage` replaces it (`crate::usage::Running`). Never logged.
    #[serde(skip)]
    UsageSoFar(Box<Event>),
    /// The backend's usage limits as they stand (`crate::limits`). Kept
    /// there, never written to the agent's log.
    Limits { windows: Vec<crate::limits::Window> },
    /// An error the backend or the runner reported.
    Error { message: String },
}

impl Event {
    pub fn status(state: &str, detail: Option<String>) -> Self {
        Event::Status {
            state: state.into(),
            detail,
        }
    }
    pub fn error(message: impl Into<String>) -> Self {
        Event::Error {
            message: message.into(),
        }
    }
    pub fn message(id: impl Into<String>, text: impl Into<String>, delta: bool) -> Self {
        Event::Message {
            id: id.into(),
            text: text.into(),
            delta,
        }
    }
    pub fn thinking(id: impl Into<String>, text: impl Into<String>, delta: bool) -> Self {
        Event::Thinking {
            id: id.into(),
            text: text.into(),
            delta,
        }
    }
    /// An approval's answer: `allow` or deny, `by` whom.
    pub fn resolution(id: impl Into<String>, allow: bool, by: &str) -> Self {
        Event::ApprovalResolution {
            id: id.into(),
            decision: if allow { "allow" } else { "deny" }.into(),
            by: by.into(),
        }
    }
    /// A tool's end, its output cut to `MAX_TEXT`.
    pub fn tool_result(id: &str, output: &str, exit_code: Option<i64>, error: bool) -> Self {
        let (output, truncated) = bounded(output);
        Event::ToolResult {
            id: id.into(),
            output,
            exit_code,
            error,
            truncated,
        }
    }
    pub fn file_change(id: Option<&str>, path: &str, diff: &str) -> Self {
        let (diff, truncated) = bounded(diff);
        Event::FileChange {
            id: id.map(str::to_owned),
            path: path.into(),
            diff,
            truncated,
        }
    }
    fn delta(&self) -> Option<(&'static str, &str, &str)> {
        match self {
            Event::Message {
                id,
                text,
                delta: true,
            } => Some(("message", id, text)),
            Event::Thinking {
                id,
                text,
                delta: true,
            } => Some(("thinking", id, text)),
            Event::ToolOutput { id, text } => Some(("tool_output", id, text)),
            _ => None,
        }
    }
}

/// A unified diff that creates `path` with `content`.
pub fn added_diff(path: &str, content: &str) -> String {
    whole_file_diff("/dev/null", &format!("b/{path}"), '+', content)
}

/// A unified diff that deletes `path`, whose content was `content`.
pub fn deleted_diff(path: &str, content: &str) -> String {
    whole_file_diff(&format!("a/{path}"), "/dev/null", '-', content)
}

fn whole_file_diff(old: &str, new: &str, sign: char, content: &str) -> String {
    let lines: Vec<&str> = content.lines().collect();
    let range = format!("{},{}", usize::from(!lines.is_empty()), lines.len());
    let (from, to) = if sign == '+' {
        ("0,0".to_owned(), range)
    } else {
        (range, "0,0".to_owned())
    };
    let mut diff = format!("--- {old}\n+++ {new}\n@@ -{from} +{to} @@\n");
    for line in lines {
        diff.push(sign);
        diff.push_str(line);
        diff.push('\n');
    }
    diff
}

/// A unified diff of `path` from `old` (none: a new file) to `new`: one hunk
/// around the lines between their common head and tail, with 3 lines of
/// context.
pub fn text_diff(path: &str, old: Option<&str>, new: &str) -> String {
    let Some(old) = old else {
        return added_diff(path, new);
    };
    let a: Vec<&str> = old.lines().collect();
    let b: Vec<&str> = new.lines().collect();
    let head = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let tail = a[head..]
        .iter()
        .rev()
        .zip(b[head..].iter().rev())
        .take_while(|(x, y)| x == y)
        .count();
    let mut diff = format!("--- a/{path}\n+++ b/{path}\n");
    if head == a.len() && head == b.len() {
        return diff;
    }
    let start = head.saturating_sub(3);
    let after = tail.min(3);
    let (a_end, b_end) = (a.len() - tail + after, b.len() - tail + after);
    let range = |len: usize| match len {
        0 => format!("{start},0"),
        len => format!("{},{len}", start + 1),
    };
    diff.push_str(&format!(
        "@@ -{} +{} @@\n",
        range(a_end - start),
        range(b_end - start)
    ));
    let mut push = |sign: char, lines: &[&str]| {
        for line in lines {
            diff.push(sign);
            diff.push_str(line);
            diff.push('\n');
        }
    };
    push(' ', &a[start..head]);
    push('-', &a[head..a.len() - tail]);
    push('+', &b[head..b.len() - tail]);
    push(' ', &a[a.len() - tail..a_end]);
    diff
}

/// `hunks` (a diff body that starts at its first `@@`) under the headers of
/// a change from `path` to `new_path`.
pub fn hunks_diff(path: &str, new_path: &str, hunks: &str) -> String {
    if hunks.starts_with("--- ") || hunks.starts_with("diff ") || hunks.starts_with("Index:") {
        return hunks.to_owned();
    }
    let mut diff = format!("--- a/{path}\n+++ b/{new_path}\n{hunks}");
    if !diff.ends_with('\n') {
        diff.push('\n');
    }
    diff
}

/// What a tool streamed since the `seen` bytes of its cumulative `output`.
pub fn streamed(id: &str, seen: &mut usize, output: &str) -> Option<Event> {
    let new = output.get(*seen..).filter(|new| !new.is_empty())?;
    *seen = output.len();
    Some(Event::ToolOutput {
        id: id.into(),
        text: new.into(),
    })
}

/// The sum of the token counts `usage` reports under `keys`.
pub fn tokens(usage: &Value, keys: &[&str]) -> u64 {
    keys.iter().filter_map(|key| usage[*key].as_u64()).sum()
}

/// One step of a plan as a checklist line.
pub fn plan_step(status: Option<&str>, text: &str) -> String {
    let mark = match status {
        Some("completed") => "[x]",
        Some("in_progress" | "inProgress") => "[~]",
        _ => "[ ]",
    };
    format!("{mark} {text}\n")
}

/// `text` within `MAX_TEXT`, its middle cut out when it is longer.
pub fn bounded(text: &str) -> (String, bool) {
    if text.len() <= MAX_TEXT {
        return (text.to_owned(), false);
    }
    let half = MAX_TEXT / 2;
    let mut head = half;
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut tail = text.len() - half;
    while !text.is_char_boundary(tail) {
        tail += 1;
    }
    let cut = text.len() - head - (text.len() - tail);
    (
        format!("{}\n… {cut} bytes cut …\n{}", &text[..head], &text[tail..]),
        true,
    )
}

/// One line of the log.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Record {
    pub seq: u64,
    /// Milliseconds since the Unix epoch.
    pub ts: u64,
    #[serde(flatten)]
    pub event: Event,
}

/// Read through a `Value`, not `flatten`: with serde_json's
/// `arbitrary_precision` (which a dependency turns on) a flattened field
/// cannot be a float, so a usage event's cost would fail the whole line.
impl<'de> Deserialize<'de> for Record {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let value = Value::deserialize(deserializer)?;
        let field = |name: &str| {
            value[name]
                .as_u64()
                .ok_or_else(|| D::Error::missing_field(if name == "seq" { "seq" } else { "ts" }))
        };
        Ok(Record {
            seq: field("seq")?,
            ts: field("ts")?,
            event: Event::deserialize(&value).map_err(D::Error::custom)?,
        })
    }
}

/// Where an agent's events are kept: by its tmux session name, the name
/// Mission Control already reaches it by.
pub fn log_path(omar_dir: &Path, session: &str) -> PathBuf {
    omar_dir
        .join("agent-events")
        .join(format!("{}.jsonl", session.replace(['/', '\\'], "_")))
}

fn rotated(path: &Path) -> PathBuf {
    path.with_extension("jsonl.1")
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// The writer the runner holds. Deltas of the same message are coalesced
/// and written at most every [`DELTA_FLUSH`], or as soon as any other event
/// arrives, so the log stays in order.
pub struct Log {
    path: PathBuf,
    file: std::fs::File,
    next: u64,
    pending: Option<(String, String, String)>,
    pending_since: Instant,
}

impl Log {
    pub fn open(path: &Path) -> std::io::Result<Self> {
        use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
        if let Some(parent) = path.parent() {
            std::fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(parent)?;
        }
        let last = last(path);
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        Ok(Log {
            path: path.to_owned(),
            file,
            next: last.map_or(1, |seq| seq + 1),
            pending: None,
            pending_since: Instant::now(),
        })
    }

    #[cfg(test)]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Append `event`. A log that cannot be written never stops a turn.
    pub fn push(&mut self, event: Event) {
        if let Some((kind, id, text)) = event.delta() {
            match &mut self.pending {
                Some((k, i, buffered)) if k == kind && i == id => buffered.push_str(text),
                _ => {
                    self.flush();
                    self.pending = Some((kind.into(), id.into(), text.into()));
                    self.pending_since = Instant::now();
                }
            }
            if self.pending_since.elapsed() >= DELTA_FLUSH {
                self.flush();
            }
            return;
        }
        self.flush();
        self.write(event);
    }

    /// Write buffered deltas now.
    pub fn flush(&mut self) {
        let Some((kind, id, text)) = self.pending.take() else {
            return;
        };
        let event = match kind.as_str() {
            "message" => Event::Message {
                id,
                text,
                delta: true,
            },
            "thinking" => Event::Thinking {
                id,
                text,
                delta: true,
            },
            _ => Event::ToolOutput { id, text },
        };
        self.write(event);
    }

    fn write(&mut self, event: Event) {
        let record = Record {
            seq: self.next,
            ts: now_ms(),
            event,
        };
        let Ok(mut line) = serde_json::to_string(&record) else {
            return;
        };
        line.push('\n');
        if self
            .file
            .metadata()
            .is_ok_and(|m| m.len() + line.len() as u64 > ROTATE_BYTES)
        {
            self.rotate();
        }
        if self.file.write_all(line.as_bytes()).is_ok() {
            self.next += 1;
        }
    }

    fn rotate(&mut self) {
        use std::os::unix::fs::OpenOptionsExt;
        if std::fs::rename(&self.path, rotated(&self.path)).is_err() {
            return;
        }
        if let Ok(file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)
        {
            self.file = file;
        }
    }
}

impl Drop for Log {
    fn drop(&mut self) {
        self.flush();
    }
}

/// The newest record's sequence number in `path` (not its rotated file).
pub fn last(path: &Path) -> Option<u64> {
    last_seq(path).or_else(|| last_seq(&rotated(path)))
}

fn last_seq(path: &Path) -> Option<u64> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(64 * 1024);
    file.seek(std::io::SeekFrom::Start(start)).ok()?;
    std::io::BufReader::new(file)
        .lines()
        .map_while(Result::ok)
        .filter_map(|line| serde_json::from_str::<Value>(&line).ok())
        .filter_map(|value| value["seq"].as_u64())
        .last()
}

/// Every record kept for `path`, oldest first.
pub fn read_all(path: &Path) -> Vec<Record> {
    let mut records = Vec::new();
    for file in [rotated(path), path.to_owned()] {
        let Ok(file) = std::fs::File::open(&file) else {
            continue;
        };
        records.extend(
            std::io::BufReader::new(file)
                .lines()
                .map_while(Result::ok)
                .filter_map(|line| serde_json::from_str::<Record>(&line).ok()),
        );
    }
    records
}

/// A history page: records before `before` (all when `None`), newest
/// `limit` of them, oldest first, without the deltas that a final message
/// or thinking event already holds. Also whether older records remain.
pub fn page(path: &Path, before: Option<u64>, limit: usize) -> (Vec<Record>, bool) {
    let all = compact(read_all(path));
    let older: Vec<Record> = all
        .into_iter()
        .filter(|record| before.is_none_or(|before| record.seq < before))
        .collect();
    let more = older.len() > limit;
    let start = older.len().saturating_sub(limit);
    (older[start..].to_vec(), more)
}

/// Records after `after`, oldest first (deltas included: the client is
/// following along).
pub fn after(path: &Path, after: u64) -> Vec<Record> {
    let mut records: Vec<Record> = read_all(path);
    records.retain(|record| record.seq > after);
    records
}

/// Drop the delta records whose message, thinking or tool already has a
/// final record.
pub fn compact(records: Vec<Record>) -> Vec<Record> {
    use std::collections::HashSet;
    let finals: HashSet<(&'static str, String)> = records
        .iter()
        .filter_map(|record| match &record.event {
            Event::Message {
                id, delta: false, ..
            } => Some(("message", id.clone())),
            Event::Thinking {
                id, delta: false, ..
            } => Some(("thinking", id.clone())),
            Event::ToolResult { id, .. } => Some(("tool_output", id.clone())),
            _ => None,
        })
        .collect();
    records
        .into_iter()
        .filter(|record| match record.event.delta() {
            Some((kind, id, _)) => !finals.contains(&(kind, id.to_owned())),
            None => true,
        })
        .collect()
}

/// Replays a recording through `map` and returns every event mapped. Fails
/// when a type of line (as `kind` names it, told whether the line mapped to
/// nothing) never maps to anything and `ignored` does not list it.
#[cfg(test)]
pub(crate) fn replay(
    fixture: &str,
    ignored: &[(&str, &str)],
    mut kind: impl FnMut(&Value, bool) -> String,
    mut map: impl FnMut(&Value) -> Vec<Event>,
) -> Vec<Event> {
    let (mut silent, mut mapped) = (
        std::collections::BTreeSet::new(),
        std::collections::BTreeSet::new(),
    );
    let mut events = Vec::new();
    for line in fixture.lines().filter(|l| !l.trim().is_empty()) {
        let value: Value = serde_json::from_str(line).unwrap();
        let out = map(&value);
        let kind = kind(&value, out.is_empty());
        if out.is_empty() {
            silent.insert(kind);
        } else {
            mapped.insert(kind);
        }
        events.extend(out);
    }
    let unmapped: Vec<_> = silent
        .difference(&mapped)
        .filter(|kind| !ignored.iter().any(|(k, _)| k == kind))
        .collect();
    assert!(unmapped.is_empty(), "unmapped types: {unmapped:?}");
    events
}

/// What a turn had used by its last report is what its end says it used.
/// The cost is left out: Claude Code tells it only at the end.
#[cfg(test)]
pub(crate) fn assert_used_so_far(events: &[Event]) {
    let free = |event: &Event| match event.clone() {
        Event::Usage {
            model,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            ..
        } => (
            model,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
        ),
        other => panic!("{other:?}"),
    };
    let mut so_far = None;
    let mut turns = 0;
    for event in events {
        match event {
            Event::UsageSoFar(usage) => so_far = Some(free(usage)),
            Event::Usage { .. } => {
                assert_eq!(so_far.take(), Some(free(event)));
                turns += 1;
            }
            _ => {}
        }
    }
    assert!(turns > 0);
}

/// Every message or thinking block that streamed deltas has its final.
#[cfg(test)]
pub(crate) fn assert_finals(events: &[Event]) {
    for event in events {
        if let Some((kind @ ("message" | "thinking"), id, _)) = event.delta() {
            assert!(
                events.iter().any(|e| matches!(e,
                    Event::Message { id: f, delta: false, .. } | Event::Thinking { id: f, delta: false, .. } if f == id)),
                "{kind} deltas of {id} have no final"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A usage event's cost is a float, which a flattened field could not
    /// read back once serde_json's `arbitrary_precision` is on: the line
    /// was dropped, and Mission Control never showed the turn's usage.
    #[test]
    fn a_usage_event_with_a_cost_reads_back() {
        let line = r#"{"seq":2,"ts":1,"kind":"usage","model":"m","input_tokens":10,"output_tokens":2,"cache_read_tokens":4,"cost_usd":0.01}"#;
        let record: Record = serde_json::from_str(line).unwrap();
        assert_eq!((record.seq, record.ts), (2, 1));
        assert_eq!(
            record.event,
            Event::Usage {
                model: Some("m".into()),
                input_tokens: Some(10),
                output_tokens: Some(2),
                cache_read_tokens: Some(4),
                cache_write_tokens: None,
                cost_usd: Some(0.01),
            }
        );
        assert_eq!(serde_json::to_string(&record).unwrap(), line);
    }

    fn message(id: &str, text: &str, delta: bool) -> Event {
        Event::Message {
            id: id.into(),
            text: text.into(),
            delta,
        }
    }

    #[test]
    fn deltas_coalesce_and_history_keeps_only_the_final_message() {
        let dir = tempfile::tempdir().unwrap();
        let path = log_path(dir.path(), "omar-agent-0-worker");
        {
            let mut log = Log::open(&path).unwrap();
            log.push(message("m1", "Hel", true));
            log.push(message("m1", "lo", true));
            log.push(message("m1", "Hello", false));
            log.push(message("m2", "still typing", true));
        }
        let all = read_all(&path);
        // The two deltas of m1 were written as one.
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].event, message("m1", "Hello", true));
        assert_eq!(all.iter().map(|r| r.seq).collect::<Vec<_>>(), vec![1, 2, 3]);
        let (page, more) = page(&path, None, 10);
        assert!(!more);
        assert_eq!(
            page.iter().map(|r| &r.event).collect::<Vec<_>>(),
            vec![
                &message("m1", "Hello", false),
                &message("m2", "still typing", true)
            ]
        );
        // A reopened log continues the sequence.
        Log::open(&path).unwrap().push(Event::error("boom"));
        assert_eq!(read_all(&path).last().unwrap().seq, 4);
        assert_eq!(after(&path, 3).len(), 1);
    }

    #[test]
    fn history_pages_backwards_and_survives_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = log_path(dir.path(), "a");
        let mut log = Log::open(&path).unwrap();
        let big = "x".repeat(MAX_TEXT);
        // Enough to rotate at least once.
        let count = (ROTATE_BYTES as usize / MAX_TEXT) + 8;
        for n in 0..count {
            log.push(Event::tool_result(&format!("t{n}"), &big, Some(0), false));
        }
        drop(log);
        assert!(rotated(&path).exists());
        let (newest, more) = page(&path, None, 5);
        assert!(more);
        assert_eq!(newest.last().unwrap().seq, count as u64);
        let (older, _) = page(&path, Some(newest[0].seq), 5);
        assert_eq!(older.last().unwrap().seq + 1, newest[0].seq);
    }

    #[test]
    fn long_output_is_cut_from_the_middle_and_marked() {
        let text = format!("{}{}", "a".repeat(MAX_TEXT), "z".repeat(MAX_TEXT));
        let Event::ToolResult {
            output, truncated, ..
        } = Event::tool_result("t", &text, Some(1), true)
        else {
            unreachable!()
        };
        assert!(truncated);
        assert!(output.starts_with('a') && output.ends_with('z'));
        assert!(output.len() < text.len());
        assert!(output.contains("bytes cut"));
    }

    #[test]
    fn whole_file_and_hunk_diffs_have_unified_headers() {
        assert_eq!(
            added_diff("a.txt", "x\ny\n"),
            "--- /dev/null\n+++ b/a.txt\n@@ -0,0 +1,2 @@\n+x\n+y\n"
        );
        assert_eq!(
            deleted_diff("a.txt", "x"),
            "--- a/a.txt\n+++ /dev/null\n@@ -1,1 +0,0 @@\n-x\n"
        );
        assert_eq!(
            hunks_diff("a", "b", "@@ -1 +1 @@\n-x\n+y"),
            "--- a/a\n+++ b/b\n@@ -1 +1 @@\n-x\n+y\n"
        );
        assert_eq!(
            text_diff("f", Some("1\n2\n3\n4\n5\nx\n6\n"), "1\n2\n3\n4\n5\ny\n6\n"),
            "--- a/f\n+++ b/f\n@@ -3,5 +3,5 @@\n 3\n 4\n 5\n-x\n+y\n 6\n"
        );
        assert_eq!(
            text_diff("f", Some("a\n"), "a\nb\n"),
            "--- a/f\n+++ b/f\n@@ -1,1 +1,2 @@\n a\n+b\n"
        );
        assert_eq!(text_diff("f", None, "n"), added_diff("f", "n"));
        let whole = "--- a/a\n+++ b/a\n@@ -1 +1 @@\n-x\n+y\n";
        assert_eq!(hunks_diff("a", "a", whole), whole);
    }

    #[test]
    fn records_serialize_flat_with_their_kind() {
        let record = Record {
            seq: 7,
            ts: 1,
            event: Event::ToolCall {
                id: "c".into(),
                name: "Bash".into(),
                input: serde_json::json!({"command": "echo hi"}),
            },
        };
        let value = serde_json::to_value(&record).unwrap();
        assert_eq!(value["kind"], "tool_call");
        assert_eq!(value["input"]["command"], "echo hi");
        assert_eq!(serde_json::from_value::<Record>(value).unwrap(), record);
    }
}
