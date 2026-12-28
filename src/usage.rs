//! Token usage and cost, kept per OMAR home and added up for the operator.
//!
//! Each turn a protocol runner's backend reports (`backend::events::Event::Usage`)
//! is appended to `<omar_dir>/usage/<YYYY-MM>.jsonl` as one [`Record`], with
//! who it is for: the agent, its OMAR agent (`ea_id`, which the daemon maps
//! to a chat), the workflow run and team instance when it is a run's agent,
//! and the credential it ran on, by a label that is never the key itself.
//!
//! A turn still running, on a backend that reports as it goes, is counted from
//! its own file under `usage/running/` ([`Running`]) until its final figure
//! goes to the ledger in its place. A runner that dies mid-turn leaves the
//! file, and [`compact`] moves what it had used to the ledger.
//!
//! Bounded by compaction: once a month is over, its file is rewritten (in one
//! rename) with its turns summed per day and attribution, so the ledger grows
//! by days and agents, not by turns. Totals stay exact, except that `since`
//! counts whole days in a compacted month.
//!
//! Cost is the backend's own figure when it reports one; otherwise an
//! estimate from [`PRICES`] (marked `estimated`), and none for a model the
//! table does not know.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// When [`PRICES`] was taken, from Anthropic's published per-model prices.
pub const PRICES_AS_OF: &str = "2026-11-03";

/// USD per million tokens: model id prefix, input, output, cache read, cache
/// write. Cache writes are priced at 1.25× input (the 5-minute cache).
/// The longest matching prefix wins, so `claude-opus-5` does not price
/// `claude-opus-5-5`.
pub const PRICES: &[(&str, f64, f64, f64, f64)] = &[
    ("claude-fable-5-2", 8.0, 40.0, 0.20, 10.0),
    ("claude-fable-5-1", 10.0, 50.0, 1.00, 12.5),
    ("claude-fable-5", 10.0, 50.0, 1.00, 12.5),
    ("claude-opus-5-5", 4.0, 20.0, 0.20, 5.0),
    ("claude-opus-5", 5.0, 25.0, 0.50, 6.25),
    ("claude-opus-4", 5.0, 25.0, 0.50, 6.25),
    ("claude-sonnet-5-5", 2.0, 10.0, 0.10, 2.5),
    ("claude-sonnet-5", 2.0, 10.0, 0.20, 2.5),
    ("claude-sonnet-4", 3.0, 15.0, 0.30, 3.75),
    ("claude-haiku-5-5", 0.10, 0.50, 0.01, 0.125),
    ("claude-haiku-4", 1.0, 5.0, 0.10, 1.25),
];

/// A backend signed in on its own (an account or subscription login).
pub const LOGIN: &str = "subscription/login";
pub const UNKNOWN: &str = "unknown";

/// One turn's usage, or (`turns` > 1) a day's sum after compaction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// Unix seconds; a compacted row's is its day's start (UTC).
    pub at: u64,
    #[serde(default = "one", skip_serializing_if = "is_one")]
    pub turns: u64,
    pub backend: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    /// Reported by the backend.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    /// From [`PRICES`], for a turn the backend gave no cost for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub estimated_usd: Option<f64>,
    /// A non-secret label: a variable name, `vault:<entry>`, [`LOGIN`] or
    /// [`UNKNOWN`].
    pub credential: String,
    /// The label names a key listed in `OMAR_PROVIDED_KEYS` when recorded.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub provided: bool,
    pub agent: String,
    pub ea_id: crate::ea::EaId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instance: Option<String>,
}

fn one() -> u64 {
    1
}
fn is_one(n: &u64) -> bool {
    *n == 1
}

/// Who a runner's usage is for, fixed when it starts.
#[derive(Debug, Clone)]
pub struct Source {
    pub omar_dir: PathBuf,
    pub backend: String,
    pub agent: String,
    pub ea_id: crate::ea::EaId,
    pub run_id: Option<String>,
    pub team: Option<String>,
    pub instance: Option<String>,
}

impl Source {
    pub fn new(backend: &str, context: &crate::manager::McpLaunchContext) -> Self {
        let topology = context.topology.as_ref();
        let agent = topology
            .map(|t| t.agent.clone())
            .or_else(|| context.agent_name.clone())
            .unwrap_or_else(|| "ea".into());
        Source {
            omar_dir: context.omar_dir.clone(),
            backend: backend.into(),
            // A team instance's agents are `instance.agent`.
            instance: topology
                .and_then(|_| agent.split_once('.'))
                .map(|(instance, _)| instance.to_owned()),
            agent,
            ea_id: context.ea_id,
            run_id: topology.and_then(|t| t.run.clone()),
            team: topology.map(|t| t.team.clone()),
        }
    }

    /// The record for one usage event, or `None` for any other event.
    pub fn record(&self, event: &crate::backend::events::Event, at: u64) -> Option<Record> {
        self.record_with(event, at, &|name| std::env::var(name).ok())
    }

    /// [`Source::record`], reading the environment through `env`.
    pub fn record_with(
        &self,
        event: &crate::backend::events::Event,
        at: u64,
        env: &dyn Fn(&str) -> Option<String>,
    ) -> Option<Record> {
        let crate::backend::events::Event::Usage {
            model,
            input_tokens,
            output_tokens,
            cache_read_tokens,
            cache_write_tokens,
            cost_usd,
        } = event
        else {
            return None;
        };
        let credential = credential_label(&self.backend, model.as_deref(), env);
        let mut record = Record {
            at,
            turns: 1,
            backend: self.backend.clone(),
            model: model.clone(),
            input_tokens: input_tokens.unwrap_or(0),
            output_tokens: output_tokens.unwrap_or(0),
            cache_read_tokens: cache_read_tokens.unwrap_or(0),
            cache_write_tokens: cache_write_tokens.unwrap_or(0),
            cost_usd: *cost_usd,
            estimated_usd: None,
            provided: is_provided(&credential, env(crate::provided::VAR).as_deref()),
            credential,
            agent: self.agent.clone(),
            ea_id: self.ea_id,
            run_id: self.run_id.clone(),
            team: self.team.clone(),
            instance: self.instance.clone(),
        };
        // A backend that cannot price a model says $0 (opencode, pi): a
        // turn that used tokens is not free, so it is estimated instead.
        let tokens = record.input_tokens + record.output_tokens;
        if record.cost_usd == Some(0.0) && tokens > 0 {
            record.cost_usd = None;
        }
        if record.cost_usd.is_none() {
            record.estimated_usd = estimate(&record);
        }
        Some(record)
    }
}

/// The credential a backend runs on, by name only: what OMAR says it
/// delivered from the vault, else the backend's own key variable that is set
/// (for a multi-provider CLI, the one for the model's provider), else its
/// own sign-in when it has one.
pub fn credential_label(
    backend: &str,
    model: Option<&str>,
    env: &dyn Fn(&str) -> Option<String>,
) -> String {
    if let Some(source) = env(crate::credential::SOURCE_VAR).filter(|s| s.starts_with("vault:")) {
        return source;
    }
    let Some(backend) = crate::backend::by_name(backend) else {
        return UNKNOWN.into();
    };
    let set: Vec<&str> = backend
        .credential_vars()
        .iter()
        .copied()
        .filter(|var| env(var).is_some_and(|value| !value.is_empty()))
        .collect();
    // A multi-provider CLI's model names its provider: `anthropic/…`.
    let provider =
        model
            .and_then(|model| model.split_once('/'))
            .map(|(provider, _)| match provider {
                "google" => "GEMINI".to_owned(),
                "github-copilot" => "COPILOT".to_owned(),
                other => other.to_ascii_uppercase().replace('-', "_"),
            });
    let chosen = match provider {
        Some(provider) => set
            .iter()
            .find(|var| var.starts_with(&format!("{provider}_")))
            .copied(),
        None => set.first().copied(),
    };
    match chosen {
        Some(var) => var.to_owned(),
        None if backend.logout().is_some() => LOGIN.into(),
        None => UNKNOWN.into(),
    }
}

/// Whether `credential` names a variable `listed` (an `OMAR_PROVIDED_KEYS`
/// value) provides.
pub fn is_provided(credential: &str, listed: Option<&str>) -> bool {
    listed.is_some_and(|listed| {
        listed
            .split(',')
            .map(str::trim)
            .any(|var| !var.is_empty() && var == credential)
    })
}

/// Prices for `model`: input, output, cache read, cache write per million.
pub fn price(model: &str) -> Option<(f64, f64, f64, f64)> {
    // `anthropic/claude-…` from a multi-provider CLI; `[1m]` and the like.
    let id = model.rsplit('/').next().unwrap_or(model);
    PRICES
        .iter()
        .filter(|(prefix, ..)| id.starts_with(prefix))
        .max_by_key(|(prefix, ..)| prefix.len())
        .map(|&(_, input, output, read, write)| (input, output, read, write))
}

/// An estimate of a record's cost from [`PRICES`], `None` for a model it
/// does not list.
pub fn estimate(record: &Record) -> Option<f64> {
    let (input, output, read, write) = price(record.model.as_deref()?)?;
    let cached = record.cache_read_tokens + record.cache_write_tokens;
    let fresh = record.input_tokens.saturating_sub(cached);
    Some(
        (fresh as f64 * input
            + record.output_tokens as f64 * output
            + record.cache_read_tokens as f64 * read
            + record.cache_write_tokens as f64 * write)
            / 1_000_000.0,
    )
}

pub fn ledger_dir(omar_dir: &Path) -> PathBuf {
    omar_dir.join("usage")
}

fn month(at: u64) -> String {
    chrono::DateTime::from_timestamp(at as i64, 0)
        .unwrap_or_default()
        .format("%Y-%m")
        .to_string()
}

pub fn day(at: u64) -> String {
    chrono::DateTime::from_timestamp(at as i64, 0)
        .unwrap_or_default()
        .format("%Y-%m-%d")
        .to_string()
}

fn day_start(at: u64) -> u64 {
    at - at % 86_400
}

/// Hold the ledger's lock until the returned file drops: runners append
/// while the daemon compacts.
fn lock(dir: &Path) -> Result<std::fs::File> {
    use std::os::fd::AsRawFd;
    std::fs::create_dir_all(dir).context("create usage directory")?;
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(".lock"))
        .context("open usage lock")?;
    // SAFETY: flock on a descriptor this function owns; released on close.
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } != 0 {
        return Err(std::io::Error::last_os_error()).context("lock usage ledger");
    }
    Ok(file)
}

/// Append one record to its month's file.
pub fn append(omar_dir: &Path, record: &Record) -> Result<()> {
    let dir = ledger_dir(omar_dir);
    let _held = lock(&dir)?;
    write_row(&dir, record)
}

fn write_row(dir: &Path, record: &Record) -> Result<()> {
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(dir.join(format!("{}.jsonl", month(record.at))))
        .context("open usage ledger")?;
    push_row(&file, record).context("append usage")
}

/// Append one whole row or, when the write fails partway (a full disk), none
/// of it. A torn line a crash left at the end is closed first. The caller is
/// the file's only writer.
fn push_row(mut file: &std::fs::File, record: &Record) -> Result<()> {
    use std::os::unix::fs::FileExt;
    let len = file.metadata()?.len();
    let mut last = *b"\n";
    if len > 0 {
        file.read_exact_at(&mut last, len - 1)?;
    }
    let close = if last == *b"\n" { "" } else { "\n" };
    let row = format!("{close}{}\n", serde_json::to_string(record)?);
    if let Err(error) = file.write_all(row.as_bytes()) {
        file.set_len(len).context("undo a partial row")?;
        return Err(error.into());
    }
    Ok(())
}

fn running_dir(dir: &Path) -> PathBuf {
    dir.join("running")
}

/// A turn in progress: its usage so far, one row per report, the last one
/// standing. The runner holds the file's lock for as long as it lives, so an
/// unlocked file is a turn that will never report its end.
pub struct Running {
    path: PathBuf,
    file: std::fs::File,
}

impl Running {
    pub fn start(omar_dir: &Path) -> Result<Self> {
        let dir = ledger_dir(omar_dir);
        // Held until the file is locked, so `compact` never sees it between.
        let _held = lock(&dir)?;
        std::fs::create_dir_all(running_dir(&dir)).context("create running usage directory")?;
        let path = running_dir(&dir).join(format!("{}.jsonl", uuid::Uuid::new_v4()));
        let file = std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .append(true)
            .open(&path)
            .context("open running usage")?;
        file.try_lock().context("lock running usage")?;
        Ok(Running { path, file })
    }

    /// The turn has used `record` so far.
    pub fn update(&mut self, record: &Record) -> Result<()> {
        push_row(&self.file, record).context("write running usage")
    }

    /// The turn ended with `record`, which takes the place of what it had
    /// used so far.
    pub fn finish(self, omar_dir: &Path, record: &Record) -> Result<()> {
        let dir = ledger_dir(omar_dir);
        let _held = lock(&dir)?;
        settle(&dir, &self.path, Some(record))
    }
}

/// Move a turn from its running file to the ledger, under the ledger's lock.
/// The file is set aside first: a crash before the end loses the turn rather
/// than counting it twice, and a ledger that cannot be written (a full disk)
/// leaves the file for a later [`compact`].
fn settle(dir: &Path, running: &Path, record: Option<&Record>) -> Result<()> {
    let aside = running.with_extension("settling");
    let held = match std::fs::rename(running, &aside) {
        Ok(()) => true,
        // Someone cleared the directory: the turn still ended.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
        Err(error) => return Err(error).context("set running usage aside"),
    };
    let written = record.map_or(Ok(()), |record| write_row(dir, record));
    if held {
        match &written {
            Ok(()) => std::fs::remove_file(&aside),
            Err(_) => std::fs::rename(&aside, running),
        }
        .context("settle running usage")?;
    }
    written
}

fn read(path: &Path) -> Vec<Record> {
    text(path).lines().filter_map(parse).collect()
}

/// The last row of a running turn's file: its usage so far.
fn read_last(path: &Path) -> Option<Record> {
    text(path).lines().rev().find_map(parse)
}

/// Lossy: a line torn inside a character must not hide the rest.
fn text(path: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(path).unwrap_or_default()).into_owned()
}

fn parse(line: &str) -> Option<Record> {
    serde_json::from_str(line).ok()
}

/// Sum records per day and attribution, in a stable order.
fn by_day(records: Vec<Record>) -> Vec<Record> {
    let mut days: BTreeMap<String, Record> = BTreeMap::new();
    for mut record in records {
        record.at = day_start(record.at);
        let mut key = record.clone();
        for zero in [
            &mut key.turns,
            &mut key.input_tokens,
            &mut key.output_tokens,
            &mut key.cache_read_tokens,
            &mut key.cache_write_tokens,
        ] {
            *zero = 0;
        }
        key.cost_usd = None;
        key.estimated_usd = None;
        let key = serde_json::to_string(&key).unwrap_or_default();
        match days.get_mut(&key) {
            Some(sum) => add(sum, &record),
            None => {
                days.insert(key, record);
            }
        }
    }
    days.into_values().collect()
}

fn add(sum: &mut Record, record: &Record) {
    sum.turns += record.turns;
    sum.input_tokens += record.input_tokens;
    sum.output_tokens += record.output_tokens;
    sum.cache_read_tokens += record.cache_read_tokens;
    sum.cache_write_tokens += record.cache_write_tokens;
    let plus = |a: Option<f64>, b: Option<f64>| match (a, b) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(0.0) + b.unwrap_or(0.0)),
    };
    sum.cost_usd = plus(sum.cost_usd, record.cost_usd);
    sum.estimated_usd = plus(sum.estimated_usd, record.estimated_usd);
}

/// Move turns whose runner died to the ledger.
///
/// Then fold every month before `now`'s into per-day sums, in place. A month
/// already folded is left alone; a turn appended to it late is folded in
/// next time. The new file replaces the old in one rename, so a reader or a
/// crash sees one or the other, never both.
pub fn compact(omar_dir: &Path, now: u64) -> Result<()> {
    let dir = ledger_dir(omar_dir);
    if !dir.exists() {
        return Ok(());
    }
    let _held = lock(&dir)?;
    for path in months(&running_dir(&dir)) {
        // Still locked: its runner lives.
        if std::fs::File::open(&path).is_ok_and(|file| file.try_lock().is_ok()) {
            settle(&dir, &path, read_last(&path).as_ref())?;
        }
    }
    let current = format!("{}.jsonl", month(now));
    for path in months(&dir) {
        if path.file_name().is_some_and(|name| *name == *current) {
            continue;
        }
        let records = read(&path);
        // Folded rows sit at their day's start; a turn rarely does.
        if records.iter().all(|record| record.at % 86_400 == 0) {
            continue;
        }
        let mut text = String::new();
        for record in by_day(records) {
            text.push_str(&serde_json::to_string(&record)?);
            text.push('\n');
        }
        let staged = dir.join(".compacting");
        std::fs::write(&staged, text)?;
        std::fs::rename(&staged, &path)?;
    }
    Ok(())
}

/// The `.jsonl` files in `dir`, by name: a ledger's months, oldest first.
fn months(dir: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension().is_some_and(|e| e == "jsonl")
                && !path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'))
        })
        .collect();
    files.sort();
    files
}

/// Every record at or after `since` (unix seconds), turns in progress
/// included. In a compacted month a day's sum counts when its day starts at
/// or after `since`.
pub fn load(omar_dir: &Path, since: u64) -> Vec<Record> {
    let dir = ledger_dir(omar_dir);
    // Locked, so a turn that ends meanwhile is in one place, not both. A home
    // that cannot be locked (read-only) is still read.
    let _held = dir.exists().then(|| lock(&dir));
    let running = months(&running_dir(&dir));
    months(&dir)
        .iter()
        .flat_map(|path| read(path))
        .chain(running.iter().filter_map(|path| read_last(path)))
        .filter(|record| record.at >= since)
        .collect()
}

/// The groupings [`summary`] knows.
pub const GROUPS: &[&str] = &[
    "credential",
    "conversation",
    "agent",
    "run",
    "day",
    "backend",
    "model",
];

/// Totals of `records`, overall and per each of `groups`. `chat` maps an
/// OMAR agent to its chat (id, title); `provided` is the daemon's own
/// `OMAR_PROVIDED_KEYS`, so a key it lists now is marked too.
pub fn summary(
    records: &[Record],
    groups: &[&str],
    chat: &dyn Fn(crate::ea::EaId) -> Option<(String, String)>,
    provided: Option<&str>,
) -> Value {
    let mut total = Totals::default();
    let mut grouped: BTreeMap<&str, BTreeMap<String, (Value, Totals)>> = BTreeMap::new();
    for record in records {
        total.add(record);
        for group in groups {
            let Some((key, fields)) = key(group, record, chat, provided) else {
                continue;
            };
            grouped
                .entry(group)
                .or_default()
                .entry(key)
                .or_insert_with(|| (fields, Totals::default()))
                .1
                .add(record);
        }
    }
    let groups: serde_json::Map<String, Value> = groups
        .iter()
        .map(|group| {
            let mut rows: Vec<Value> = grouped
                .remove(group)
                .unwrap_or_default()
                .into_values()
                .map(|(mut fields, totals)| {
                    totals.into_json(&mut fields);
                    fields
                })
                .collect();
            if *group == "day" {
                rows.sort_by(|a, b| a["day"].as_str().cmp(&b["day"].as_str()));
            } else {
                rows.sort_by(|a, b| {
                    b["cost_usd"]
                        .as_f64()
                        .partial_cmp(&a["cost_usd"].as_f64())
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
            }
            (group.to_string(), Value::Array(rows))
        })
        .collect();
    let mut overall = json!({});
    total.into_json(&mut overall);
    json!({
        "total": overall,
        "groups": groups,
        "prices": {
            "as_of": PRICES_AS_OF,
            "note": "estimated_usd is from OMAR's bundled per-model price table, for turns whose backend reported no cost",
        },
    })
}

fn key(
    group: &str,
    record: &Record,
    chat: &dyn Fn(crate::ea::EaId) -> Option<(String, String)>,
    provided: Option<&str>,
) -> Option<(String, Value)> {
    Some(match group {
        "credential" => (
            record.credential.clone(),
            json!({
                "credential": record.credential,
                "provided": record.provided || is_provided(&record.credential, provided),
            }),
        ),
        "conversation" => {
            let (id, title) = chat(record.ea_id).unzip();
            (
                record.ea_id.to_string(),
                json!({"ea_id": record.ea_id, "conversation_id": id, "title": title}),
            )
        }
        // A chat's own agents: its assistant (`main`) and its workers. A
        // run's agents are the run's, so the two groups add up to the chat.
        "agent" if record.run_id.is_none() => {
            // As its session, and so Mission Control, names it.
            let agent = crate::tmux::flatten_agent_name(&record.agent);
            (
                format!("{}/{:?}/{agent}", record.ea_id, record.team),
                json!({
                    "ea_id": record.ea_id,
                    "agent": agent,
                    "team": record.team,
                    "main": record.team.is_none() && record.agent == "ea",
                }),
            )
        }
        "run" => (
            record.run_id.clone()?,
            json!({"run_id": record.run_id, "team": record.team, "ea_id": record.ea_id}),
        ),
        "day" => {
            let day = day(record.at);
            (day.clone(), json!({ "day": day }))
        }
        "backend" => (record.backend.clone(), json!({"backend": record.backend})),
        "model" => {
            let model = record.model.clone().unwrap_or_else(|| UNKNOWN.into());
            (model.clone(), json!({ "model": model }))
        }
        _ => return None,
    })
}

#[derive(Default)]
struct Totals {
    turns: u64,
    input: u64,
    output: u64,
    read: u64,
    write: u64,
    reported: f64,
    estimated: f64,
    unpriced: u64,
}

impl Totals {
    fn add(&mut self, record: &Record) {
        self.turns += record.turns;
        self.input += record.input_tokens;
        self.output += record.output_tokens;
        self.read += record.cache_read_tokens;
        self.write += record.cache_write_tokens;
        self.reported += record.cost_usd.unwrap_or(0.0);
        self.estimated += record.estimated_usd.unwrap_or(0.0);
        if record.cost_usd.is_none() && record.estimated_usd.is_none() {
            self.unpriced += record.turns;
        }
    }
    fn into_json(self, into: &mut Value) {
        let round = |usd: f64| (usd * 1e6).round() / 1e6;
        into["turns"] = self.turns.into();
        into["input_tokens"] = self.input.into();
        into["output_tokens"] = self.output.into();
        into["cache_read_tokens"] = self.read.into();
        into["cache_write_tokens"] = self.write.into();
        into["cost_usd"] = round(self.reported + self.estimated).into();
        into["estimated_usd"] = round(self.estimated).into();
        into["unpriced_turns"] = self.unpriced.into();
    }
}

/// `since` as a query gives it: unix seconds or a `YYYY-MM-DD` day (UTC).
pub fn parse_since(value: &str) -> Option<u64> {
    value.parse().ok().or_else(|| {
        let day = chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").ok()?;
        u64::try_from(day.and_hms_opt(0, 0, 0)?.and_utc().timestamp()).ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::events::Event;

    fn context(dir: &Path) -> crate::manager::McpLaunchContext {
        crate::manager::McpLaunchContext {
            omar_dir: dir.to_path_buf(),
            ea_id: 7,
            session_prefix: "omar-agent-".into(),
            default_command: "claude".into(),
            default_workdir: "/".into(),
            health_idle_warning: 15,
            agent_name: Some("worker".into()),
            tmux_server: None,
            topology: None,
            serve: None,
        }
    }

    fn usage(model: &str, cost: Option<f64>) -> Event {
        Event::Usage {
            model: Some(model.into()),
            input_tokens: Some(1_000_000),
            output_tokens: Some(100_000),
            cache_read_tokens: Some(500_000),
            cache_write_tokens: Some(100_000),
            cost_usd: cost,
        }
    }

    #[test]
    fn a_run_agents_usage_is_the_runs_and_a_chat_workers_is_the_chats() {
        let dir = tempfile::tempdir().unwrap();
        let chat = Source::new("claude", &context(dir.path()));
        let mut run_context = context(dir.path());
        run_context.agent_name = None;
        run_context.topology = Some(crate::manager::TopologyMcpContext {
            team: "Review".into(),
            agent: "pr1.coder".into(),
            endpoint: "127.0.0.1:1".into(),
            token: "t".into(),
            attempt: None,
            run: Some("run-1".into()),
            effect_schemas: Default::default(),
        });
        let run = Source::new("claude", &run_context);
        let at = 1_766_000_000;
        for source in [&chat, &run] {
            let record = source
                .record(&usage("claude-opus-5-5", Some(1.0)), at)
                .unwrap();
            append(dir.path(), &record).unwrap();
        }
        let records = load(dir.path(), 0);
        assert_eq!(records.len(), 2);
        assert_eq!(
            (records[0].agent.as_str(), records[0].run_id.as_deref()),
            ("worker", None)
        );
        assert_eq!(records[1].run_id.as_deref(), Some("run-1"));
        assert_eq!(records[1].team.as_deref(), Some("Review"));
        assert_eq!(records[1].instance.as_deref(), Some("pr1"));
        assert_eq!(records[1].agent, "pr1.coder");
        let lookup = |ea| (ea == 7).then(|| ("chat-a".to_string(), "Title".to_string()));
        let summary = summary(&records, &["conversation", "run"], &lookup, None);
        // Both turns are the chat's: the run was started from it.
        assert_eq!(
            summary["groups"]["conversation"][0]["conversation_id"],
            "chat-a"
        );
        assert_eq!(summary["groups"]["conversation"][0]["turns"], 2);
        // Only the run agent's turn is the run's.
        let runs = summary["groups"]["run"].as_array().unwrap();
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0]["run_id"], "run-1");
        assert_eq!(runs[0]["turns"], 1);
        assert_eq!(runs[0]["cost_usd"], 1.0);
    }

    /// A chat's agents and its runs, one row each, add up to the chat.
    #[test]
    fn a_chats_agents_and_runs_add_up_to_the_chat() {
        let dir = tempfile::tempdir().unwrap();
        let of = |agent: Option<&str>, run: Option<&str>, cost| {
            let mut context = context(dir.path());
            context.agent_name = agent.map(str::to_owned);
            context.topology = run.map(|run| crate::manager::TopologyMcpContext {
                team: "Review".into(),
                agent: "coder".into(),
                endpoint: "127.0.0.1:1".into(),
                token: "t".into(),
                attempt: None,
                run: Some(run.into()),
                effect_schemas: Default::default(),
            });
            let source = Source::new("claude", &context);
            append(
                dir.path(),
                &source
                    .record(&usage("claude-opus-5-5", cost), 1_766_000_000)
                    .unwrap(),
            )
            .unwrap();
        };
        of(None, None, Some(0.5));
        of(Some("fix.tests"), None, Some(0.25));
        of(Some("fix.tests"), None, None);
        of(Some("docs"), None, Some(0.125));
        of(None, Some("run-1"), Some(1.0));
        of(None, Some("run-1"), Some(1.0));
        let summary = summary(
            &load(dir.path(), 0),
            &["conversation", "agent", "run"],
            &|_| None,
            None,
        );
        let agents = summary["groups"]["agent"].as_array().unwrap();
        let row = |name: &str| agents.iter().find(|row| row["agent"] == name).unwrap();
        assert_eq!(agents.len(), 3);
        assert_eq!(
            (&row("ea")["main"], &row("docs")["main"]),
            (&json!(true), &json!(false))
        );
        // Named as its session is.
        assert_eq!(row("fix_tests")["turns"], 2);
        let runs = summary["groups"]["run"].as_array().unwrap();
        assert_eq!(runs.len(), 1);
        let chat = &summary["groups"]["conversation"][0];
        for field in [
            "turns",
            "input_tokens",
            "output_tokens",
            "cost_usd",
            "estimated_usd",
        ] {
            let sum: f64 = agents
                .iter()
                .chain(runs)
                .map(|r| r[field].as_f64().unwrap())
                .sum();
            assert!(
                (sum - chat[field].as_f64().unwrap()).abs() < 1e-9,
                "{field}"
            );
        }
    }

    /// A turn in progress counts what it used so far, and its final figure
    /// takes that figure's place.
    #[test]
    fn a_turn_in_progress_counts_once_and_its_end_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let source = Source::new("claude", &context(dir.path()));
        let used = |input| {
            let Event::Usage { model, .. } = usage("claude-opus-5-5", None) else {
                unreachable!()
            };
            source
                .record(
                    &Event::Usage {
                        model,
                        input_tokens: Some(input),
                        output_tokens: Some(1),
                        cache_read_tokens: None,
                        cache_write_tokens: None,
                        cost_usd: None,
                    },
                    1_766_000_000,
                )
                .unwrap()
        };
        let counted = || {
            load(dir.path(), 0)
                .iter()
                .map(|r| r.input_tokens)
                .collect::<Vec<_>>()
        };
        let mut running = Running::start(dir.path()).unwrap();
        assert!(counted().is_empty());
        running.update(&used(10)).unwrap();
        running.update(&used(30)).unwrap();
        assert_eq!(counted(), [30]);
        // Its runner lives, so a compaction leaves it be.
        compact(dir.path(), 1_766_000_000).unwrap();
        assert_eq!(counted(), [30]);
        running.finish(dir.path(), &used(50)).unwrap();
        assert_eq!(counted(), [50]);
        compact(dir.path(), 1_766_000_000).unwrap();
        assert_eq!(counted(), [50]);
    }

    /// A killed runner never says how its turn ended: what it had used stays
    /// counted, once, whoever compacts and however often.
    #[test]
    fn a_killed_turn_keeps_what_it_had_used() {
        let dir = tempfile::tempdir().unwrap();
        let source = Source::new("claude", &context(dir.path()));
        let record = source
            .record(&usage("claude-opus-5-5", None), 1_766_000_000)
            .unwrap();
        let mut running = Running::start(dir.path()).unwrap();
        running.update(&record).unwrap();
        // Another died before it reported anything.
        drop(Running::start(dir.path()).unwrap());
        drop(running);
        assert_eq!(load(dir.path(), 0), std::slice::from_ref(&record));
        for _ in 0..2 {
            compact(dir.path(), 1_766_000_000).unwrap();
            assert_eq!(load(dir.path(), 0), std::slice::from_ref(&record));
        }
        assert!(months(&running_dir(&ledger_dir(dir.path()))).is_empty());
    }

    /// A disk that fills partway through a row leaves no part of it: the turn
    /// counts once while the disk is full, and once after. The file size limit
    /// that stands in for the disk is the process's, so this runs in its own.
    #[test]
    fn a_half_written_row_loses_no_turn_and_counts_none_twice() {
        const CHILD: &str = "OMAR_TEST_HALF_WRITTEN_ROW";
        if std::env::var_os(CHILD).is_none() {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "--nocapture", "--test-threads=1"])
                .arg("usage::tests::a_half_written_row_loses_no_turn_and_counts_none_twice")
                .env(CHILD, "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&out.stdout);
            assert!(
                out.status.success() && text.contains("1 passed"),
                "{text}{}",
                String::from_utf8_lossy(&out.stderr)
            );
            return;
        }
        // SAFETY: plain calls on this process, which runs only this test.
        let limit = |bytes: Option<u64>| unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
            let mut limit: libc::rlimit = std::mem::zeroed();
            assert_eq!(libc::getrlimit(libc::RLIMIT_FSIZE, &mut limit), 0);
            limit.rlim_cur = bytes.map_or(limit.rlim_max, |bytes| bytes as libc::rlim_t);
            assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
        };
        let at = 1_766_000_000;
        let turn = |dir: &Path, tokens| {
            let mut record = Source::new("claude", &context(dir))
                .record(&usage("claude-opus-5-5", None), at)
                .unwrap();
            record.input_tokens = tokens;
            record
        };
        let counted = |dir: &Path| {
            let mut tokens: Vec<_> = load(dir, 0).iter().map(|r| r.input_tokens).collect();
            tokens.sort();
            tokens
        };
        let row = serde_json::to_string(&turn(Path::new("/"), 200))
            .unwrap()
            .len() as u64;
        // Half the row fits; then all of it but its newline.
        for fits in [row / 2, row] {
            let dir = tempfile::tempdir().unwrap();
            let dir = dir.path();
            append(dir, &turn(dir, 100)).unwrap();
            let ledger = ledger_dir(dir).join(format!("{}.jsonl", month(at)));
            let before = std::fs::metadata(&ledger).unwrap().len();
            let mut running = Running::start(dir).unwrap();
            running.update(&turn(dir, 200)).unwrap();
            drop(running);

            limit(Some(before + fits));
            for _ in 0..2 {
                assert!(compact(dir, at).is_err());
                assert_eq!(counted(dir), [100, 200], "{fits} bytes fit");
            }
            limit(None);
            compact(dir, at).unwrap();
            assert_eq!(counted(dir), [100, 200], "{fits} bytes fit, then all");

            // A running turn's own file, too.
            let mut running = Running::start(dir).unwrap();
            running.update(&turn(dir, 300)).unwrap();
            limit(Some(row + 1 + fits));
            assert!(running.update(&turn(dir, 400)).is_err());
            limit(None);
            running.update(&turn(dir, 500)).unwrap();
            assert_eq!(counted(dir), [100, 200, 500]);
        }
    }

    /// A crash can still end a file partway through a row, even through a
    /// character: the rows around it are read, and the next starts its own line.
    #[test]
    fn a_torn_last_line_spoils_no_other() {
        let dir = tempfile::tempdir().unwrap();
        let at = 1_766_000_000;
        let record = Source::new("claude", &context(dir.path()))
            .record(&usage("claude-opus-5-5", None), at)
            .unwrap();
        let ledger = ledger_dir(dir.path()).join(format!("{}.jsonl", month(at)));
        append(dir.path(), &record).unwrap();
        let mut torn = std::fs::read(&ledger).unwrap();
        torn.extend_from_slice(b"{\"at\":1,\"agent\":\"\xe4\xbb");
        std::fs::write(&ledger, torn).unwrap();
        assert_eq!(load(dir.path(), 0), std::slice::from_ref(&record));
        append(dir.path(), &record).unwrap();
        assert_eq!(load(dir.path(), 0), [record.clone(), record]);
    }

    /// Neither a ledger that cannot be written nor a cleared running
    /// directory loses a turn.
    #[test]
    fn a_turn_survives_a_failed_write_and_a_cleared_directory() {
        let dir = tempfile::tempdir().unwrap();
        let at = 1_766_000_000;
        let record = Source::new("claude", &context(dir.path()))
            .record(&usage("claude-opus-5-5", None), at)
            .unwrap();
        let ledger = ledger_dir(dir.path());
        // A directory in the month file's place fails every write to it.
        let blocked = ledger.join(format!("{}.jsonl", month(at)));
        std::fs::create_dir_all(&blocked).unwrap();
        let mut running = Running::start(dir.path()).unwrap();
        running.update(&record).unwrap();
        drop(running);
        assert!(compact(dir.path(), at).is_err());
        assert_eq!(load(dir.path(), 0).len(), 1);
        std::fs::remove_dir(&blocked).unwrap();
        compact(dir.path(), at).unwrap();
        assert_eq!(read(&blocked).len(), 1);

        let running = Running::start(dir.path()).unwrap();
        std::fs::remove_dir_all(&ledger).unwrap();
        running.finish(dir.path(), &record).unwrap();
        assert_eq!(load(dir.path(), 0), [record]);
    }

    #[test]
    fn the_credential_is_named_never_given() {
        let secret = "sk-ant-api03-never-in-the-ledger";
        let env = |vars: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                vars.iter()
                    .find(|(var, _)| *var == name)
                    .map(|(_, value)| value.to_string())
            }
        };
        let key = env(&[("ANTHROPIC_API_KEY", "sk-ant-api03-never-in-the-ledger")]);
        assert_eq!(credential_label("claude", None, &key), "ANTHROPIC_API_KEY");
        let vault = env(&[
            ("ANTHROPIC_API_KEY", "sk-ant-api03-never-in-the-ledger"),
            (crate::credential::SOURCE_VAR, "vault:backends/claude"),
        ]);
        assert_eq!(
            credential_label("claude", None, &vault),
            "vault:backends/claude"
        );
        // Only a vault label is taken from the marker.
        let forged = env(&[(
            crate::credential::SOURCE_VAR,
            "sk-ant-api03-never-in-the-ledger",
        )]);
        assert_eq!(credential_label("claude", None, &forged), LOGIN);
        assert_eq!(credential_label("agy", None, &env(&[])), LOGIN);
        assert_eq!(credential_label("stub", None, &env(&[])), UNKNOWN);
        // A multi-provider CLI: the model's provider picks the key.
        let two = env(&[("OPENAI_API_KEY", "a"), ("ANTHROPIC_API_KEY", "b")]);
        assert_eq!(
            credential_label("pi", Some("anthropic/claude-opus-5-5"), &two),
            "ANTHROPIC_API_KEY"
        );
        // Not a key for another provider's model, even the only one set.
        let one = env(&[("ANTHROPIC_API_KEY", "b")]);
        assert_eq!(credential_label("pi", Some("openai/gpt-x"), &one), LOGIN);
        let gemini = env(&[("GEMINI_API_KEY", "g")]);
        assert_eq!(
            credential_label("opencode", Some("google/gemini-x"), &gemini),
            "GEMINI_API_KEY"
        );
        assert!(is_provided(
            "ANTHROPIC_API_KEY",
            Some("OPENAI_API_KEY, ANTHROPIC_API_KEY")
        ));
        assert!(!is_provided(
            "vault:backends/claude",
            Some("ANTHROPIC_API_KEY")
        ));
        assert!(!is_provided("ANTHROPIC_API_KEY", None));

        // End to end: nothing the ledger or its summary holds has the value.
        let dir = tempfile::tempdir().unwrap();
        let record = Source::new("claude", &context(dir.path()))
            .record_with(&usage("claude-opus-5-5", None), 1_766_000_000, &key)
            .unwrap();
        append(dir.path(), &record).unwrap();
        let ledger = std::fs::read_to_string(ledger_dir(dir.path()).join("2025-12.jsonl")).unwrap();
        assert!(
            ledger.contains("\"credential\":\"ANTHROPIC_API_KEY\""),
            "{ledger}"
        );
        let summary = summary(
            &load(dir.path(), 0),
            GROUPS,
            &|_| None,
            Some("ANTHROPIC_API_KEY"),
        );
        assert_eq!(summary["groups"]["credential"][0]["provided"], true);
        for text in [ledger, summary.to_string()] {
            assert!(!text.contains(secret) && !text.contains("sk-ant"), "{text}");
        }
    }

    #[test]
    fn cost_is_reported_else_estimated_else_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let source = Source::new("claude", &context(dir.path()));
        let reported = source
            .record(&usage("claude-opus-5-5", Some(0.5)), 0)
            .unwrap();
        assert_eq!(
            (reported.cost_usd, reported.estimated_usd),
            (Some(0.5), None)
        );
        // 400k fresh input at $4, 100k output at $20, 500k cache reads at
        // $0.20 and 100k cache writes at $5, per million.
        let estimated = source
            .record(&usage("anthropic/claude-opus-5-5", None), 0)
            .unwrap();
        let usd = estimated.estimated_usd.unwrap();
        assert!((usd - (1.6 + 2.0 + 0.1 + 0.5)).abs() < 1e-9, "{usd}");
        // The longest prefix: Opus 5.5 is not priced as Opus 5.
        assert_eq!(price("claude-opus-5-5[1m]").unwrap().0, 4.0);
        assert_eq!(price("claude-opus-5").unwrap().0, 5.0);
        // A backend that cannot price the model reports $0: estimated.
        let zero = source
            .record(&usage("anthropic/claude-opus-5-5", Some(0.0)), 0)
            .unwrap();
        assert_eq!(zero.cost_usd, None);
        assert_eq!(zero.estimated_usd, estimated.estimated_usd);
        let unknown = source.record(&usage("gpt-unknown", None), 0).unwrap();
        assert_eq!((unknown.cost_usd, unknown.estimated_usd), (None, None));
        let summary = summary(&[reported, estimated, unknown], &[], &|_| None, None);
        assert_eq!(summary["total"]["unpriced_turns"], 1);
        assert_eq!(summary["total"]["turns"], 3);
        assert_eq!(summary["prices"]["as_of"], PRICES_AS_OF);
        assert!((summary["total"]["cost_usd"].as_f64().unwrap() - 4.7).abs() < 1e-6);
        assert!((summary["total"]["estimated_usd"].as_f64().unwrap() - 4.2).abs() < 1e-6);
    }

    #[test]
    fn past_months_compact_to_days_and_keep_every_total() {
        let dir = tempfile::tempdir().unwrap();
        let source = Source::new("claude", &context(dir.path()));
        let november = 1_762_000_000; // 2025-11-01
        let december = 1_765_000_000; // 2025-12-06
        for at in [november, november + 60, november + 86_400, december] {
            append(
                dir.path(),
                &source.record(&usage("m", Some(0.25)), at).unwrap(),
            )
            .unwrap();
        }
        let before = summary(&load(dir.path(), 0), GROUPS, &|_| None, None);
        compact(dir.path(), december).unwrap();
        compact(dir.path(), december).unwrap();
        let ledger = ledger_dir(dir.path());
        assert_eq!(read(&ledger.join("2025-11.jsonl")).len(), 2);
        assert_eq!(read(&ledger.join("2025-12.jsonl")).len(), 1);
        let after = summary(&load(dir.path(), 0), GROUPS, &|_| None, None);
        assert_eq!(before, after);
        assert_eq!(after["total"]["turns"], 4);
        assert_eq!(after["groups"]["day"].as_array().unwrap().len(), 3);
        // A late append to a compacted month folds in next time.
        append(
            dir.path(),
            &source.record(&usage("m", Some(0.25)), november).unwrap(),
        )
        .unwrap();
        compact(dir.path(), december).unwrap();
        let late = summary(&load(dir.path(), 0), &[], &|_| None, None);
        assert_eq!(late["total"]["turns"], 5);
        assert_eq!(parse_since("2025-12-01"), Some(1_764_547_200));
        assert_eq!(
            load(dir.path(), parse_since("2025-12-01").unwrap()).len(),
            1
        );
    }
}
