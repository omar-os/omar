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

pub struct Journal {
    file: File,
    size: u64,
    segment: String,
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
            file,
            size,
            segment: uuid::Uuid::new_v4().to_string(),
            origin: Instant::now(),
        })
    }

    pub fn record(&mut self, event: &crate::diagram::DiagramEvent) -> Result<()> {
        if self.size >= LIMIT {
            return Ok(());
        }
        let mut line = serde_json::to_vec(&json!({
            "segment": self.segment, "elapsed_us": self.origin.elapsed().as_micros() as u64,
            "event": event,
        }))?;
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

#[cfg(test)]
mod tests {
    use super::*;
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
