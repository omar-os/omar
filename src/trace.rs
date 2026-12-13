//! A run-scoped journal of observed diagram events. The logical tag and the
//! local monotonic clock describe different things; retain both on every row.
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Seek, SeekFrom, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Instant;

const LIMIT: u64 = 8 * 1024 * 1024;
const PAGE: usize = 200;
const CAPPED: &[u8] = b"{\"truncated\":true}\n";

/// The checked claims belong to this run's compiled program. Keep them
/// outside the bounded event log so a long theorem cannot evict events.
pub fn save_properties(
    path: &Path,
    program: &crate::topology::Bytecode,
    verdicts: &[crate::properties::PropertyVerdict],
) -> Result<()> {
    let checks: Vec<_> = verdicts
        .iter()
        .map(|v| {
            json!({
                "name": v.name, "description": v.description, "proved": v.proved,
                "mentions": v.mentions, "theorem": v.theorem,
            })
        })
        .collect();
    crate::topology::write_json_atomic(
        &path.with_extension("proofs.json"),
        &json!({
            "program": crate::checkpoint::sha256(&serde_json::to_vec(program)?),
            "properties": checks,
        }),
    )
}

pub struct Journal {
    checked_program: Option<String>,
    file: File,
    size: u64,
    pub(crate) segment: String,
    origin: Instant,
}

impl Journal {
    pub fn open(path: &Path) -> Result<Self> {
        std::fs::create_dir_all(path.parent().expect("trace directory"))?;
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        let mut size = file.metadata()?.len();
        if size > 0 && size < LIMIT {
            // A resume appends a new segment. Discard only a torn final row and
            // preserve any size-limit marker from the previous segment.
            let data = std::fs::read(path)?;
            let len = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
            if len < data.len() {
                file.set_len(len as u64)?;
            }
            size = if data[..len].ends_with(CAPPED) {
                LIMIT
            } else {
                len as u64
            };
        }
        Ok(Self {
            checked_program: None,
            file,
            size,
            segment: uuid::Uuid::new_v4().to_string(),
            origin: Instant::now(),
        })
    }

    // A resumed segment can run different bytecode after a mutation.
    pub fn bind_program(&mut self, path: &Path, program: &crate::topology::Bytecode) -> Result<()> {
        if path.with_extension("proofs.json").is_file() {
            self.checked_program = Some(crate::checkpoint::sha256(&serde_json::to_vec(program)?));
        }
        Ok(())
    }

    pub fn record(&mut self, event: &crate::diagram::DiagramEvent) -> Result<()> {
        if self.size >= LIMIT {
            return Ok(());
        }
        // A run's vault values are kept as `[secret NAME]`.
        let mut row = json!({
            "segment": self.segment, "elapsed_us": self.origin.elapsed().as_micros() as u64,
            "event": event,
        });
        if matches!(event.kind, crate::diagram::DiagramEventKind::RunStarted) {
            if let Some(hash) = &self.checked_program {
                row["program"] = json!(hash);
            }
        }
        let mut line = crate::redact::bytes(&serde_json::to_vec(&row)?).into_owned();
        line.push(b'\n');
        if self.size + line.len() as u64 >= LIMIT {
            // Persist a marker: the reader can distinguish a capped trace from a quiet run.
            self.file.write_all(CAPPED)?;
            self.size = LIMIT;
        } else {
            self.file.write_all(&line)?;
            self.size += line.len() as u64;
        }
        Ok(())
    }
}

pub fn page(path: &Path, offset: u64) -> Result<Value> {
    let mut file = File::open(path)?;
    ensure!(
        offset <= file.metadata()?.len(),
        "cursor is beyond this trace"
    );
    file.seek(SeekFrom::Start(offset))?;
    let mut reader = BufReader::new(file);
    let mut rows = Vec::new();
    let mut cursor = offset;
    let mut line = Vec::new();
    let mut truncated = false;
    while rows.len() < PAGE {
        line.clear();
        reader.read_until(b'\n', &mut line)?;
        // A live writer may be halfway through its last record.
        if !line.ends_with(b"\n") {
            break;
        }
        let row: Value = serde_json::from_slice(&line)?;
        cursor += line.len() as u64;
        if row["truncated"] == true {
            truncated = true;
            break;
        }
        rows.push(row);
    }
    Ok(json!({"rows": rows, "cursor": cursor, "more": rows.len() == PAGE, "truncated": truncated}))
}

/// Store the executor result before the tag barrier can discard sibling outputs.
pub fn record_receipt(
    directory: &Path,
    task: u64,
    elapsed: std::time::Duration,
    error: Option<&anyhow::Error>,
) {
    let receipt = json!({"status": if error.is_some() { "failed" } else { "completed" },
        "elapsed_ms": elapsed.as_millis() as u64, "error": error.map(|e| format!("{e:#}"))});
    if let Err(error) =
        crate::topology::write_json_atomic(&directory.join(format!("{task}.json")), &receipt)
    {
        eprintln!("Could not record invocation outcome: {error:#}");
    }
}

fn failed_receipt(directory: &Path, row: &Value) -> bool {
    let event = &row["event"];
    if event["kind"] != "reaction_started" {
        return false;
    }
    let Some(segment) = row["segment"]
        .as_str()
        .and_then(|s| uuid::Uuid::parse_str(s).ok())
    else {
        return false;
    };
    let Some(task) = event["payload"]["invocation_id"]
        .as_str()
        .and_then(|s| s.parse::<u64>().ok())
    else {
        return false;
    };
    std::fs::read(
        directory
            .join(segment.to_string())
            .join(format!("{task}.json")),
    )
    .ok()
    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
    .is_some_and(|receipt| receipt["status"] == "failed")
}

pub fn read(path: &Path, suffix: &str, failed: bool) -> (u16, Value) {
    if !path.is_file() {
        return (404, json!({"error": "No trace recorded for this run."}));
    }
    let directory = path.with_extension("");
    if let Some(ids) = suffix.strip_prefix("invocations/") {
        let Some((segment, task)) = ids.split_once('/') else {
            return (400, json!({"error":"Invalid invocation"}));
        };
        let (Ok(segment), Ok(task)) = (uuid::Uuid::parse_str(segment), task.parse::<u64>()) else {
            return (400, json!({"error":"Invalid invocation"}));
        };
        return match details(&directory.join(segment.to_string()), task) {
            Ok(value) => (200, value),
            Err(_) => (500, json!({"error":"Could not read invocation evidence"})),
        };
    }
    let Ok(cursor) = suffix.parse() else {
        return (400, json!({"error":"Invalid cursor"}));
    };
    match page(path, cursor) {
        Ok(mut page) => {
            let starts = page["rows"].as_array().expect("trace page rows");
            if starts.iter().any(|row| row["program"].is_string()) {
                if let Some(proofs) = std::fs::read(path.with_extension("proofs.json"))
                    .ok()
                    .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                {
                    let segments: Vec<_> = starts
                        .iter()
                        .filter(|row| {
                            row["program"].is_string() && row["program"] == proofs["program"]
                        })
                        .map(|row| &row["segment"])
                        .collect();
                    if !segments.is_empty() {
                        page["verification"] =
                            json!({"segments": segments, "properties": proofs["properties"]});
                    }
                }
            }
            if failed {
                for row in page["rows"].as_array_mut().expect("trace page rows") {
                    if failed_receipt(&directory, row) {
                        row["failed"] = json!(true);
                    }
                }
            }
            (200, page)
        }
        Err(error) => (400, json!({"error":error.to_string()})),
    }
}

/// Successful OMAR protocol calls. The invocation registry serializes these writes.
pub fn runtime_call(directory: Option<&Path>, id: u64, tool: &str, port: Option<&str>) {
    let Some(root) = directory else { return };
    let write = || -> Result<()> {
        let folder = root.join("calls").join(id.to_string());
        std::fs::create_dir_all(&folder)?;
        let mut file = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(folder.join("runtime.jsonl"))?;
        if file.metadata()?.len() < 65536 {
            let row = json!({"tool":tool,"port":port,"status":"accepted"});
            writeln!(file, "{row}")?;
        }
        Ok(())
    };
    if let Err(error) = write() {
        eprintln!("Could not record invocation call: {error:#}");
    }
}

/// Record only structured provider telemetry associated with an OMAR dispatch.
/// Prompts, reasoning, terminal output and raw tool arguments are never copied here.
pub struct ProviderTurn {
    path: std::path::PathBuf,
    data: Value,
    start: Instant,
}

impl ProviderTurn {
    pub fn begin(directory: Option<&Path>, dispatch: &str, backend: &str) -> Option<Self> {
        let id = dispatch
            .strip_prefix("OMAR INVOCATION\ntask_id: ")?
            .lines()
            .next()?;
        let invocation = id.parse::<u64>().ok()?;
        let request = uuid::Uuid::new_v4().to_string();
        let path = directory?
            .join("calls")
            .join(invocation.to_string())
            .join(format!("{request}.json"));
        let turn = Self {
            path,
            start: Instant::now(),
            data: json!({"id":request,"backend":backend,"status":"running","started_at":chrono::Utc::now().timestamp_millis(),"tools":[]}),
        };
        turn.save();
        Some(turn)
    }

    fn save(&self) {
        if let Err(error) = crate::topology::write_json_atomic(&self.path, &self.data) {
            eprintln!("Could not save provider call evidence: {error:#}");
        }
    }

    pub fn codex_event(&mut self, event: &Value) {
        let kind = event["type"].as_str();
        if kind == Some("turn.completed") {
            self.usage(event);
            self.save();
        } else if matches!(kind, Some("item.started" | "item.completed")) {
            let item = &event["item"];
            if let Some(tool) = item["type"].as_str().filter(|kind| {
                matches!(
                    *kind,
                    "mcp_tool_call"
                        | "command_execution"
                        | "file_change"
                        | "web_search"
                        | "collab_tool_call"
                )
            }) {
                let label = item["tool"].as_str().unwrap_or(tool);
                let status = item["status"]
                    .as_str()
                    .unwrap_or(if kind == Some("item.completed") {
                        "completed"
                    } else {
                        "running"
                    });
                self.tool(&item["id"], label, status);
            }
        }
    }

    pub fn tool(&mut self, id: &Value, name: &str, status: &str) {
        let Some(id) = id.as_str().filter(|s| !s.is_empty() && s.len() <= 256) else {
            return;
        };
        let elapsed = self.start.elapsed().as_millis() as u64;
        let tools = self.data["tools"].as_array_mut().expect("tool list");
        if let Some(item) = tools.iter_mut().find(|t| t["id"] == id) {
            item["status"] = json!(status);
            item["last_seen_ms"] = json!(elapsed);
        } else if tools.len() < 128 {
            tools.push(json!({"id":id,"name":name.chars().take(160).collect::<String>(),"status":status,"first_seen_ms":elapsed,"last_seen_ms":elapsed}));
        } else {
            self.data["tools_truncated"] = json!(true);
        }
        self.save();
    }

    pub fn usage(&mut self, event: &Value) {
        if let Some(model) = event["model"].as_str() {
            self.data["model"] = json!(model);
        }
        for key in ["input_tokens", "cached_input_tokens", "output_tokens"] {
            if let Some(n) = event["usage"][key].as_u64() {
                self.data[key] = json!(n);
            }
        }
        if let Some(cost) = event["cost_usd"]
            .as_f64()
            .or(event["total_cost_usd"].as_f64())
        {
            self.data["cost_usd"] = json!(cost);
        }
    }

    pub fn finish(&mut self, success: bool) {
        self.data["status"] = json!(if success { "completed" } else { "failed" });
        self.data["elapsed_ms"] = json!(self.start.elapsed().as_millis() as u64);
        self.save();
    }
}

pub fn details(root: &Path, invocation: u64) -> Result<Value> {
    let receipt = match std::fs::read(root.join(format!("{invocation}.json"))) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Null,
        Err(e) => return Err(e.into()),
    };
    let folder = root.join("calls").join(invocation.to_string());
    let mut turns = Vec::<Value>::new();
    let mut calls = Vec::<Value>::new();
    let mut clipped = false;
    if let Ok(files) = std::fs::read_dir(&folder) {
        for entry in files {
            let path = entry?.path();
            if path.extension().is_some_and(|ext| ext == "json") {
                turns.push(serde_json::from_slice(&std::fs::read(path)?)?);
            } else if path.file_name().is_some_and(|s| s == "runtime.jsonl") {
                let file = File::open(path)?;
                clipped = file.metadata()?.len() >= 65536;
                for line in BufReader::new(file).split(b'\n') {
                    if let Ok(row) = serde_json::from_slice(&line?) {
                        calls.push(row);
                    }
                }
            }
        }
    }
    turns.sort_by_key(|t| t["started_at"].as_i64());
    Ok(json!({"receipt":receipt,"turns":turns,"calls":calls,"calls_truncated":clipped}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proofs_follow_the_checked_program_across_resumes_only() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("run.jsonl");
        let program = crate::topology::Bytecode {
            version: 1,
            team: "Review".into(),
            instructions: vec![],
        };
        let property = serde_json::from_value(json!({
            "name": "needs_review", "proved": true, "source": "whole file",
            "theorem": "theorem needs_review", "mentions": ["flow.reaction.2"]
        }))
        .unwrap();
        let record = |code: &crate::topology::Bytecode| {
            let mut journal = Journal::open(&path).unwrap();
            journal.bind_program(&path, code).unwrap();
            journal
                .record(&crate::diagram::DiagramEvent {
                    protocol_version: 1,
                    sequence: 1,
                    team: code.team.clone(),
                    tag: None,
                    kind: crate::diagram::DiagramEventKind::RunStarted,
                    payload: json!({}),
                })
                .unwrap();
            journal.segment
        };
        record(&program);
        assert!(read(&path, "0", false).1.get("verification").is_none());
        save_properties(&path, &program, &[property]).unwrap();
        let checked = record(&program);
        let resumed = record(&program);
        record(&crate::topology::Bytecode {
            team: "Changed".into(),
            ..program
        });
        let page = read(&path, "0", false).1;
        let checks = &page["verification"];
        assert_eq!(checks["segments"], json!([checked, resumed]));
        assert_eq!(checks["properties"][0]["proved"], true);
        assert!(checks["properties"][0].get("source").is_none());
    }

    #[test]
    fn invocation_evidence_is_scoped_and_keeps_provider_fields_optional() {
        let root = tempfile::tempdir().unwrap();
        let id = 27_u64;
        let dispatch = format!("OMAR INVOCATION\ntask_id: {id}\ntriggers: {{}}");
        assert!(ProviderTurn::begin(Some(root.path()), "unrelated chat", "codex").is_none());
        let mut turn = ProviderTurn::begin(Some(root.path()), &dispatch, "codex").unwrap();
        turn.codex_event(&json!({"type":"item.started","item":{"type":"mcp_tool_call","id":"call1","tool":"lookup","arguments":{"private":"never log this"}}}));
        turn.codex_event(&json!({"type":"item.completed","item":{"type":"mcp_tool_call","id":"call1","tool":"lookup","status":"completed"}}));
        turn.codex_event(
            &json!({"type":"turn.completed","usage":{"input_tokens":12,"output_tokens":0}}),
        );
        turn.finish(true);
        runtime_call(Some(root.path()), id, "omar_set_port", Some("quote.total"));
        let data = details(root.path(), id).unwrap();
        let recorded = &data["turns"][0];
        assert_eq!(recorded["tools"].as_array().unwrap().len(), 1);
        assert_eq!(recorded["tools"][0]["status"], "completed");
        assert_eq!(recorded["input_tokens"], 12);
        assert_eq!(recorded["output_tokens"], 0);
        assert!(recorded["cost_usd"].is_null());
        assert_eq!(data["calls"][0]["port"], "quote.total");
        assert!(!data.to_string().contains("never log this"));
        assert_eq!(details(root.path(), id + 1).unwrap()["turns"], json!([]));
    }

    #[test]
    fn failed_invocation_is_scoped_to_its_segment_and_parallel_siblings() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("trace.jsonl");
        let segment = uuid::Uuid::new_v4().to_string();
        let other = uuid::Uuid::new_v4().to_string();
        let row = |segment: &str, task: &str| json!({"segment":segment,"event":{"kind":"reaction_started","payload":{"invocation_id":task}}});
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n{}\n",
                row(&segment, "1"),
                row(&segment, "2"),
                row(&other, "1")
            ),
        )
        .unwrap();
        let dir = path.with_extension("").join(&segment);
        record_receipt(
            &dir,
            1,
            std::time::Duration::ZERO,
            Some(&anyhow::anyhow!("out of range")),
        );
        record_receipt(&dir, 2, std::time::Duration::ZERO, None);
        let (status, page) = read(&path, "0", true);
        assert_eq!(status, 200);
        assert_eq!(page["rows"][0]["failed"], true);
        assert!(page["rows"][1]["failed"].is_null());
        assert!(page["rows"][2]["failed"].is_null());
        assert_eq!(
            read(&path, &format!("invocations/{segment}/1"), true).1["receipt"]["error"],
            "out of range"
        );
        assert_eq!(read(&path, "invocations/../1", true).0, 400);
    }

    #[test]
    fn resume_repairs_a_torn_row_and_preserves_the_cap() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log");
        std::fs::write(&path, b"{}\npartial").unwrap();
        let first = Journal::open(&path).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"{}\n");
        assert_ne!(first.segment, Journal::open(&path).unwrap().segment);
        std::fs::write(&path, CAPPED).unwrap();
        assert_eq!(Journal::open(&path).unwrap().size, LIMIT);
    }

    #[test]
    fn pages_skip_incomplete_records_and_report_limits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events");
        std::fs::write(&path, b"{\"n\":1}\n{\"n\":").unwrap();
        let first = page(&path, 0).unwrap();
        assert_eq!(first["rows"], json!([{"n":1}]));
        let cursor = first["cursor"].as_u64().unwrap();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"2}\n{\"truncated\":true}\n")
            .unwrap();
        let next = page(&path, cursor).unwrap();
        assert_eq!(next["rows"], json!([{"n":2}]));
        assert_eq!(next["truncated"], true);
    }
}
