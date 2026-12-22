//! Mission Control's side of an agent's event log (`backend::events`): a page
//! of history, a live tail as server-sent events, and the controls that go
//! to the agent's protocol runner over its inbox socket (a steering message,
//! an interrupt, an approval's answer).
//!
//! Who may reach which agent is decided by `serve`, the same way as for the
//! agent's terminal.

use std::io::{BufRead, Read, Seek, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::backend::events::{self as agent_events, Record};

/// How often the live tail looks for new lines.
const TAIL_POLL: Duration = Duration::from_millis(120);
/// A comment line keeps proxies from closing a quiet stream.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// Largest page of history.
pub const MAX_PAGE: usize = 500;

/// `GET …/events?before=N&limit=M`: the newest `limit` records before `before`.
pub fn history(log: &Path, query: &str) -> Value {
    let field = |name: &str| {
        query
            .split('&')
            .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
            .and_then(|value| value.parse::<u64>().ok())
    };
    let limit = field("limit").map_or(100, |n| (n as usize).clamp(1, MAX_PAGE));
    let (events, more) = agent_events::page(log, field("before"), limit);
    json!({ "events": events, "more": more })
}

/// Reads new lines of a log as they are appended, across a rotation.
pub struct Tail {
    path: PathBuf,
    offset: u64,
    inode: Option<u64>,
}

fn inode(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).ok().map(|m| m.ino())
}

impl Tail {
    /// Start at the log's end.
    pub fn at_end(path: &Path) -> Self {
        Tail {
            path: path.to_owned(),
            offset: std::fs::metadata(path).map_or(0, |m| m.len()),
            inode: inode(path),
        }
    }

    /// Records appended since the last call.
    pub fn read(&mut self) -> Vec<Record> {
        let mut records = Vec::new();
        let now = inode(&self.path);
        if now != self.inode {
            // Rotated: finish the old file, which is now `<log>.1`.
            if self.inode.is_some() {
                let old = self.path.with_extension("jsonl.1");
                if inode(&old) == self.inode {
                    records.extend(read_from(&old, self.offset).0);
                }
            }
            self.inode = now;
            self.offset = 0;
        }
        let (more, offset) = read_from(&self.path, self.offset);
        self.offset = offset;
        records.extend(more);
        records
    }
}

/// Whole lines of `path` from `offset`, and the offset after the last one.
fn read_from(path: &Path, offset: u64) -> (Vec<Record>, u64) {
    let Ok(mut file) = std::fs::File::open(path) else {
        return (Vec::new(), offset);
    };
    if file.seek(std::io::SeekFrom::Start(offset)).is_err() {
        return (Vec::new(), offset);
    }
    let mut text = String::new();
    if file.read_to_string(&mut text).is_err() {
        return (Vec::new(), offset);
    }
    // A line still being written waits for the next read.
    let complete = text.rfind('\n').map_or(0, |end| end + 1);
    let records = text[..complete]
        .lines()
        .filter_map(|line| serde_json::from_str(line).ok())
        .collect();
    (records, offset + complete as u64)
}

/// `GET …/events/stream?after=N`: every record after `after` (none when
/// absent: only what happens from now on), then new ones as they are written,
/// as `event: agent_event` server-sent events, until the client goes away.
pub fn stream(mut stream: TcpStream, log: &Path, after: Option<u64>, cors: &str) -> Result<()> {
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n{cors}Vary: Origin\r\n\r\n"
    )?;
    let mut tail = Tail::at_end(log);
    if let Some(after) = after {
        for record in agent_events::after(log, after) {
            send(&mut stream, &record)?;
        }
    }
    stream.write_all(b": connected\n\n")?;
    stream.flush()?;
    stream.set_read_timeout(Some(Duration::from_millis(1)))?;
    let mut heartbeat = Instant::now();
    loop {
        match stream.peek(&mut [0; 1]) {
            Ok(0) => return Ok(()),
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) => {}
            Err(_) => return Ok(()),
            Ok(_) => {}
        }
        let records = tail.read();
        for record in &records {
            send(&mut stream, record)?;
        }
        if !records.is_empty() {
            stream.flush()?;
            heartbeat = Instant::now();
        } else if heartbeat.elapsed() >= HEARTBEAT {
            stream.write_all(b": keepalive\n\n")?;
            stream.flush()?;
            heartbeat = Instant::now();
        }
        std::thread::sleep(TAIL_POLL);
    }
}

pub fn send(stream: &mut TcpStream, record: &Record) -> Result<()> {
    let data = serde_json::to_string(record)?;
    writeln!(
        stream,
        "event: agent_event\nid: {}\ndata: {}\n",
        record.seq,
        crate::redact::text(&data)
    )?;
    Ok(())
}

/// Send one request to a protocol runner's inbox socket and return its
/// answer, an `error` field included.
pub fn control(socket: &Path, request: &Value) -> Result<Value> {
    let mut connection = std::os::unix::net::UnixStream::connect(socket)
        .context("the agent's protocol runner is not running")?;
    connection.set_write_timeout(Some(crate::backend::WRITE_TIMEOUT))?;
    connection.set_read_timeout(Some(crate::backend::WRITE_TIMEOUT))?;
    writeln!(connection, "{request}")?;
    let mut reply = String::new();
    std::io::BufReader::new(connection).read_line(&mut reply)?;
    Ok(serde_json::from_str(&reply)?)
}

/// The request a `POST …/message|interrupt|approval` body becomes on the
/// runner's socket.
pub fn request(action: &str, body: &Value) -> Result<Value> {
    Ok(match action {
        "message" => {
            let text = body["text"]
                .as_str()
                .filter(|text| !text.trim().is_empty())
                .context("text is required")?;
            json!({"text": text, "operator": true})
        }
        "interrupt" => json!({"interrupt": true}),
        "approval" => {
            let id = body["id"].as_str().context("id is required")?;
            let decision = body["decision"].as_str().context("decision is required")?;
            anyhow::ensure!(
                matches!(decision, "allow" | "deny"),
                "decision must be allow or deny"
            );
            json!({"approval": id, "decision": decision})
        }
        _ => anyhow::bail!("unknown agent action"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::events::{Event, Log};

    #[test]
    fn the_tail_follows_appends_across_a_rotation() {
        let dir = tempfile::tempdir().unwrap();
        let path = agent_events::log_path(dir.path(), "s");
        let mut log = Log::open(&path).unwrap();
        log.push(Event::error("before"));
        let mut tail = Tail::at_end(&path);
        assert!(tail.read().is_empty());
        log.push(Event::error("one"));
        let seen = tail.read();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].event, Event::error("one"));
        // Push past a rotation; nothing is lost or repeated.
        let big = "x".repeat(agent_events::MAX_TEXT);
        let count = (agent_events::ROTATE_BYTES as usize / agent_events::MAX_TEXT) + 4;
        let mut read = Vec::new();
        for n in 0..count {
            log.push(Event::tool_result(&n.to_string(), &big, None, false));
            if n % 7 == 0 {
                read.extend(tail.read());
            }
        }
        read.extend(tail.read());
        let seqs: Vec<u64> = read.iter().map(|r| r.seq).collect();
        assert_eq!(seqs, (3..3 + count as u64).collect::<Vec<_>>());
    }

    #[test]
    fn history_takes_before_and_limit_from_the_query() {
        let dir = tempfile::tempdir().unwrap();
        let path = agent_events::log_path(dir.path(), "s");
        let mut log = Log::open(&path).unwrap();
        for n in 0..5 {
            log.push(Event::error(n.to_string()));
        }
        drop(log);
        let page = history(&path, "before=5&limit=2");
        let seqs: Vec<u64> = page["events"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["seq"].as_u64().unwrap())
            .collect();
        assert_eq!(seqs, vec![3, 4]);
        assert_eq!(page["more"], true);
    }

    #[test]
    fn controls_are_checked_before_they_reach_the_runner() {
        assert_eq!(
            request("message", &json!({"text": "go left"})).unwrap(),
            json!({"text": "go left", "operator": true})
        );
        assert!(request("message", &json!({"text": "  "})).is_err());
        assert!(request("approval", &json!({"id": "a", "decision": "maybe"})).is_err());
        assert_eq!(
            request("approval", &json!({"id": "a", "decision": "deny"})).unwrap(),
            json!({"approval": "a", "decision": "deny"})
        );
        assert!(request("shell", &json!({})).is_err());
    }
}
