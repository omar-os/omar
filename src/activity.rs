//! How a user uses OMAR, for whoever runs it (`GET /v1/admin/activity`).
//!
//! Derived from what OMAR already keeps rather than a log of its own: the
//! chats and their messages (`chat_history`), each run's record
//! (`<ea>/serve/<run>/run.json`), the latest deployment of each workflow,
//! the usage ledger (`crate::usage`) and the user's credential choices.
//! Aggregates only: no message text, titles or programs.
//!
//! A daemon serves one Unix user, so these are that user's numbers. What
//! the user deleted is gone from them too: a chat deleted for good keeps no
//! messages, and removing an OMAR agent removes its chats.
//!
//! Every metric counts within `since` (unix seconds) and is reported in
//! total and per period (UTC day, or ISO week named by its Monday), each
//! counted where its time falls:
//!
//! - `chats_created`: chats the user wrote in, by creation time. The empty
//!   chat the daemon opens on its own counts once the user writes in it.
//! - `messages_sent`: messages the user sent (operator role), by when they
//!   were sent. Runtime notices are the assistant's.
//! - `proposals_made`: workflow designs the assistant proposed, by when.
//!   Each is exactly one of, as the chat's state settles it:
//!   - `proposals_accepted`: the user ran it (approved from the chat);
//!   - `proposals_superseded`: not run, and a later proposal replaced it;
//!   - `proposals_discarded`: not run, the chat's newest proposal, and the
//!     user discarded it;
//!   - `proposals_open`: not run, the newest, not discarded.
//! - `revisions_per_accepted_design`: mean, over the accepted proposals,
//!   of the proposals before it in its chat since the previous accepted one
//!   (0: the first proposal was run as is). Null with none accepted.
//! - `runs_started`: workflow runs by start time.
//! - `runs_completed`, `runs_failed`, `runs_stopped` (stopped or hard
//!   stopped): runs by how and when they ended.
//! - `median_run_seconds`: median of end minus start over the runs that
//!   ended, paused time included. Null with none ended.
//! - `active_days`: distinct UTC days with user activity: a chat created, a
//!   message sent or a run started.
//! - `sessions`: runs of user activity with no gap over
//!   [`SESSION_GAP_SECONDS`], counted where each begins.
//! - `files_attached`: files sent with a message (its `[Attached image: …]`
//!   and `[Attached file: …]` lines), by when it was sent.
//! - `selections_sent`: messages sent with diagram components selected.
//! - `turns_interrupted`: assistant turns the user interrupted.
//! - `runs_edited_live`: runs whose program the user changed while it ran
//!   and the change applied, by the run's start (a run keeps only its last
//!   change).
//! - `backends_used`: backends that ran a turn (the usage ledger).
//!
//! Also, regardless of `since`:
//!
//! - `first_chat_to_first_run_seconds`: from the creation of the first chat
//!   the user wrote in to the first run's start. Null before both.
//! - `undated`: messages and proposals saved before messages carried a time
//!   (`ChatMessage::at`), which no period can hold.
//! - `current`: workflows (one per team deployed) and how many last ran in
//!   a sandbox, each backend's credential choice, and the backends with the
//!   user's own key in the vault (names only).

use std::collections::{BTreeMap, BTreeSet};

use serde::Serialize;
use serde_json::{json, Value};

use crate::chat_history::Conversation;
use crate::serve::{ChatRole, MutationStatus, RunRecord, RunStatus};

/// A longer pause in activity starts a new session.
pub const SESSION_GAP_SECONDS: u64 = 30 * 60;

/// What a period is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Period {
    Day,
    Week,
}

impl Period {
    pub const NAMES: [&str; 2] = ["day", "week"];

    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "day" => Some(Self::Day),
            "week" => Some(Self::Week),
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Day => "day",
            Self::Week => "week",
        }
    }

    /// The period `at` (unix seconds) falls in: its UTC day, or the Monday
    /// of its ISO week, as `YYYY-MM-DD`.
    fn key(self, at: u64) -> String {
        use chrono::Datelike;
        let date = chrono::DateTime::from_timestamp(at as i64, 0)
            .unwrap_or_default()
            .date_naive();
        let date = match self {
            Self::Day => date,
            Self::Week => {
                date - chrono::Days::new(u64::from(date.weekday().num_days_from_monday()))
            }
        };
        date.format("%Y-%m-%d").to_string()
    }
}

/// Everything the metrics come from, as stored.
#[derive(Default)]
pub struct Sources {
    /// Every chat, archived and deleted ones too.
    pub chats: Vec<Conversation>,
    /// Every run on record, each once.
    pub runs: Vec<RunRecord>,
    pub usage: Vec<crate::usage::Record>,
    /// Per deployed workflow: whether its latest run was in a sandbox.
    pub workflows: Vec<bool>,
    /// Backend name to the user's credential choice.
    pub credentials: BTreeMap<String, crate::credential::Choice>,
    /// Backends with the user's own key in the vault.
    pub own_keys: Vec<String>,
}

#[derive(Default, Serialize)]
struct Metrics {
    chats_created: u64,
    messages_sent: u64,
    proposals_made: u64,
    proposals_accepted: u64,
    proposals_superseded: u64,
    proposals_discarded: u64,
    proposals_open: u64,
    revisions_per_accepted_design: Option<f64>,
    runs_started: u64,
    runs_completed: u64,
    runs_failed: u64,
    runs_stopped: u64,
    median_run_seconds: Option<u64>,
    active_days: u64,
    sessions: u64,
    files_attached: u64,
    selections_sent: u64,
    turns_interrupted: u64,
    runs_edited_live: u64,
    backends_used: BTreeSet<String>,
    #[serde(skip)]
    revisions: Vec<u64>,
    #[serde(skip)]
    durations: Vec<u64>,
    #[serde(skip)]
    days: BTreeSet<String>,
}

impl Metrics {
    fn finish(&mut self) {
        self.active_days = self.days.len() as u64;
        if !self.revisions.is_empty() {
            let mean = self.revisions.iter().sum::<u64>() as f64 / self.revisions.len() as f64;
            self.revisions_per_accepted_design = Some((mean * 100.0).round() / 100.0);
        }
        self.durations.sort_unstable();
        self.median_run_seconds = match self.durations.len() {
            0 => None,
            n if n % 2 == 1 => Some(self.durations[n / 2]),
            n => Some((self.durations[n / 2 - 1] + self.durations[n / 2]) / 2),
        };
    }
}

/// Counts each event into the total and its period, from `since` on.
struct Tally {
    since: u64,
    period: Period,
    total: Metrics,
    periods: BTreeMap<String, Metrics>,
}

impl Tally {
    fn add(&mut self, at: u64, count: impl Fn(&mut Metrics)) {
        if at < self.since {
            return;
        }
        count(&mut self.total);
        count(self.periods.entry(self.period.key(at)).or_default());
    }
}

/// Files a user message carries: the `[Attached image: <path>]` and
/// `[Attached file: <path>]` lines Mission Control ends it with.
fn attached_files(text: &str) -> u64 {
    text.lines()
        .rev()
        .take_while(|line| {
            line.strip_suffix(']').is_some_and(|line| {
                line.starts_with("[Attached image: ") || line.starts_with("[Attached file: ")
            })
        })
        .count() as u64
}

/// The activity report `GET /v1/admin/activity` answers (see the module).
pub fn summary(sources: &Sources, since: u64, period: Period) -> Value {
    let mut tally = Tally {
        since,
        period,
        total: Metrics::default(),
        periods: BTreeMap::new(),
    };
    // User activity, unix seconds: what active days and sessions are made of.
    let mut activity: Vec<u64> = Vec::new();
    let (mut undated_messages, mut undated_proposals) = (0u64, 0u64);
    for chat in &sources.chats {
        if chat.messages.iter().any(|m| m.role == ChatRole::Operator) {
            tally.add(chat.created_at / 1000, |m| m.chats_created += 1);
        }
        for message in &chat.messages {
            let at = message.at.map(|ms| ms / 1000);
            if message.role == ChatRole::Operator {
                let Some(at) = at else {
                    undated_messages += 1;
                    continue;
                };
                let selected = !message.selection.is_empty();
                let files = attached_files(&message.text);
                tally.add(at, |m| {
                    m.messages_sent += 1;
                    m.selections_sent += u64::from(selected);
                    m.files_attached += files;
                });
                activity.push(at);
            } else if message.interrupted {
                if let Some(at) = at {
                    tally.add(at, |m| m.turns_interrupted += 1);
                }
            }
        }
        let proposals: Vec<_> = chat
            .messages
            .iter()
            .filter(|message| message.design.is_some())
            .collect();
        let mut before = 0;
        for (index, proposal) in proposals.iter().enumerate() {
            let accepted = chat.consumed_proposals.contains(&proposal.sequence);
            let newest = index + 1 == proposals.len();
            let discarded = chat.workspace.discarded_proposal == proposal.sequence;
            match proposal.at {
                None => undated_proposals += 1,
                Some(ms) => tally.add(ms / 1000, |m| {
                    m.proposals_made += 1;
                    if accepted {
                        m.proposals_accepted += 1;
                        m.revisions.push(before);
                    } else if !newest {
                        m.proposals_superseded += 1;
                    } else if discarded {
                        m.proposals_discarded += 1;
                    } else {
                        m.proposals_open += 1;
                    }
                }),
            }
            before = if accepted { 0 } else { before + 1 };
        }
    }
    for run in &sources.runs {
        let edited = run
            .mutation
            .as_ref()
            .is_some_and(|mutation| mutation.status == MutationStatus::Applied);
        tally.add(run.started_at, |m| {
            m.runs_started += 1;
            m.runs_edited_live += u64::from(edited);
        });
        activity.push(run.started_at);
        let Some(finished) = run.finished_at.filter(|_| !run.status.is_active()) else {
            continue;
        };
        let duration = finished.saturating_sub(run.started_at);
        let ended: fn(&mut Metrics) = match run.status {
            RunStatus::Completed => |m: &mut Metrics| m.runs_completed += 1,
            RunStatus::Failed => |m: &mut Metrics| m.runs_failed += 1,
            RunStatus::Stopped | RunStatus::HardStopped => |m: &mut Metrics| m.runs_stopped += 1,
            // Paused: not an ending.
            _ => continue,
        };
        tally.add(finished, |m| {
            ended(m);
            m.durations.push(duration);
        });
    }
    for record in &sources.usage {
        tally.add(record.at, |m| {
            m.backends_used.insert(record.backend.clone());
        });
    }
    activity.sort_unstable();
    let mut last: Option<u64> = None;
    for &at in activity.iter().filter(|&&at| at >= since) {
        let day = Period::Day.key(at);
        let new_session = last.is_none_or(|last| at - last > SESSION_GAP_SECONDS);
        tally.add(at, |m| {
            m.days.insert(day.clone());
            m.sessions += u64::from(new_session);
        });
        last = Some(at);
    }

    let first_chat = sources
        .chats
        .iter()
        .filter(|chat| chat.messages.iter().any(|m| m.role == ChatRole::Operator))
        .map(|chat| chat.created_at / 1000)
        .min();
    let first_run = sources.runs.iter().map(|run| run.started_at).min();
    let first_chat_to_first_run = first_chat
        .zip(first_run)
        .and_then(|(chat, run)| run.checked_sub(chat));
    let Tally {
        mut total, periods, ..
    } = tally;
    total.finish();
    let periods: Vec<Value> = periods
        .into_iter()
        .map(|(key, mut metrics)| {
            metrics.finish();
            let mut row = json!({"period": key});
            if let (Value::Object(row), Value::Object(fields)) = (&mut row, json!(metrics)) {
                row.extend(fields);
            }
            row
        })
        .collect();
    json!({
        "since": since,
        "group_by": period.name(),
        "session_gap_seconds": SESSION_GAP_SECONDS,
        "total": total,
        "periods": periods,
        "first_chat_to_first_run_seconds": first_chat_to_first_run,
        "undated": {"messages_sent": undated_messages, "proposals_made": undated_proposals},
        "current": {
            "workflows": sources.workflows.len(),
            "sandboxed_workflows": sources.workflows.iter().filter(|s| **s).count(),
            "credential_choices": sources.credentials,
            "backends_with_own_key": sources.own_keys,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Monday 2026-12-07 00:00 UTC.
    const MONDAY: u64 = 1_796_601_600;
    const HOUR: u64 = 3600;
    const MINUTE: u64 = 60;
    const TUESDAY: u64 = MONDAY + 24 * HOUR;

    fn message(sequence: u64, role: &str, at: Option<u64>, extra: Value) -> Value {
        let mut message = json!({
            "sequence": sequence,
            "role": role,
            "text": "never reported",
            "progress": false,
        });
        if let Some(at) = at {
            message["at"] = json!(at * 1000);
        }
        message
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        message
    }

    fn proposal(sequence: u64, at: Option<u64>) -> Value {
        let preview: Value = serde_json::from_str(include_str!(
            "../web/tests/fixtures/diagram-snapshot.v1.json"
        ))
        .unwrap();
        message(
            sequence,
            "assistant",
            at,
            json!({"design": {"program": "secret program", "preview": preview}}),
        )
    }

    fn chat(created: u64, messages: Vec<Value>, extra: Value) -> Conversation {
        let mut chat = json!({
            "id": format!("chat-{created}"),
            "title": "never reported",
            "created_at": created * 1000,
            "updated_at": created * 1000,
            "messages": messages,
        });
        chat.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(chat).unwrap()
    }

    fn run(id: &str, status: &str, started: u64, finished: Option<u64>, extra: Value) -> RunRecord {
        let mut run = json!({
            "run_id": id,
            "team": "Team",
            "status": status,
            "diagram_address": null,
            "started_at": started,
            "finished_at": finished,
            "error": null,
        });
        run.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(run).unwrap()
    }

    fn turn(backend: &str, at: u64) -> crate::usage::Record {
        crate::usage::Record {
            at,
            turns: 1,
            backend: backend.into(),
            model: None,
            input_tokens: 1,
            output_tokens: 1,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cost_usd: None,
            estimated_usd: None,
            credential: crate::usage::LOGIN.into(),
            provided: false,
            agent: "ea".into(),
            ea_id: 0,
            run_id: None,
            team: None,
            instance: None,
        }
    }

    /// Two days of a user's work. Monday: an empty chat the daemon opened
    /// (8:00) and the user never wrote in, then a chat where the second
    /// proposal is run after one revision, two files sent and a turn
    /// interrupted; its run completes after a live edit.
    /// Tuesday: two more proposals in that chat, the last discarded; a run
    /// fails; a second chat starts after a long gap, with an older undated
    /// message and proposal, and an open proposal; one run hard stopped, one
    /// still running.
    fn fixture() -> Sources {
        let at = |base: u64, hours: u64, minutes: u64| base + hours * HOUR + minutes * MINUTE;
        let first = chat(
            at(MONDAY, 9, 0),
            vec![
                message(1, "operator", Some(at(MONDAY, 9, 0)), json!({})),
                proposal(2, Some(at(MONDAY, 9, 1))),
                message(
                    3,
                    "operator",
                    Some(at(MONDAY, 9, 5)),
                    json!({
                        "selection": ["agent:reviewer"],
                        "text": "never reported\n\n[Attached image: /x/a.png]\n[Attached file: /x/b.txt]",
                    }),
                ),
                proposal(4, Some(at(MONDAY, 9, 6))),
                message(
                    5,
                    "assistant",
                    Some(at(MONDAY, 9, 7)),
                    json!({"runtime": true, "interrupted": true}),
                ),
                proposal(6, Some(at(TUESDAY, 10, 0))),
                proposal(7, Some(at(TUESDAY, 10, 30))),
            ],
            json!({"consumed_proposals": [4], "workspace": {"revision": 1, "name": null, "draft": null, "discarded_proposal": 7}}),
        );
        let second = chat(
            at(TUESDAY, 14, 0),
            vec![
                message(1, "operator", None, json!({})),
                proposal(2, None),
                message(3, "operator", Some(at(TUESDAY, 14, 1)), json!({})),
                proposal(4, Some(at(TUESDAY, 14, 2))),
            ],
            json!({}),
        );
        let empty = chat(at(MONDAY, 8, 0), Vec::new(), json!({}));
        Sources {
            chats: vec![first, second, empty],
            runs: vec![
                run(
                    "r1",
                    "completed",
                    at(MONDAY, 9, 10),
                    Some(at(MONDAY, 9, 20)),
                    json!({"mutation": {"status": "applied", "changes": ["+ agent"]}}),
                ),
                run(
                    "r2",
                    "failed",
                    at(TUESDAY, 10, 15),
                    Some(at(TUESDAY, 10, 16)),
                    json!({}),
                ),
                run(
                    "r3",
                    "hard_stopped",
                    at(TUESDAY, 14, 5),
                    Some(at(TUESDAY, 15, 5)),
                    json!({"mutation": {"status": "failed", "changes": []}}),
                ),
                run("r4", "running", at(TUESDAY, 14, 10), None, json!({})),
            ],
            usage: vec![
                turn("claude", at(MONDAY, 9, 15)),
                turn("codex", at(TUESDAY, 10, 20)),
            ],
            workflows: vec![true, false],
            credentials: [("claude".to_string(), crate::credential::Choice::OwnKey)].into(),
            own_keys: vec!["claude".into()],
        }
    }

    fn metric_names(value: &Value) -> Vec<&str> {
        value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect()
    }

    #[test]
    fn every_metric_in_total_from_stored_chats_runs_files_and_usage() {
        let report = summary(&fixture(), 0, Period::Day);
        assert_eq!(
            report["total"],
            json!({
                "chats_created": 2,
                "messages_sent": 3,
                "proposals_made": 5,
                "proposals_accepted": 1,
                "proposals_superseded": 2,
                "proposals_discarded": 1,
                "proposals_open": 1,
                "revisions_per_accepted_design": 1.0,
                "runs_started": 4,
                "runs_completed": 1,
                "runs_failed": 1,
                "runs_stopped": 1,
                "median_run_seconds": 600,
                "active_days": 2,
                // Monday 9:00; Tuesday the 10:15 run and 14:01.
                "sessions": 3,
                "files_attached": 2,
                "selections_sent": 1,
                "turns_interrupted": 1,
                "runs_edited_live": 1,
                "backends_used": ["claude", "codex"],
            })
        );
        // The first chat written in, at 9:00, to the first run at 9:10.
        assert_eq!(report["first_chat_to_first_run_seconds"], 10 * MINUTE);
        assert_eq!(
            report["undated"],
            json!({"messages_sent": 1, "proposals_made": 1})
        );
        assert_eq!(
            report["current"],
            json!({
                "workflows": 2,
                "sandboxed_workflows": 1,
                "credential_choices": {"claude": "own_key"},
                "backends_with_own_key": ["claude"],
            })
        );
        assert_eq!(
            (&report["group_by"], &report["session_gap_seconds"]),
            (&json!("day"), &json!(1800))
        );
        // Aggregates only: nothing a chat or a program says.
        let text = report.to_string();
        assert!(!text.contains("never reported") && !text.contains("secret program"));
    }

    #[test]
    fn each_day_counts_what_happened_that_day() {
        let report = summary(&fixture(), 0, Period::Day);
        let periods = report["periods"].as_array().unwrap();
        assert_eq!(periods.len(), 2);
        let (monday, tuesday) = (&periods[0], &periods[1]);
        assert_eq!(metric_names(monday), metric_names(tuesday));
        assert_eq!(monday["period"], "2026-12-07");
        assert_eq!(tuesday["period"], "2026-12-08");
        let pick = |day: &Value, names: &[&str]| -> Vec<Value> {
            names.iter().map(|name| day[*name].clone()).collect()
        };
        let names = [
            "chats_created",
            "messages_sent",
            "proposals_made",
            "proposals_accepted",
            "proposals_superseded",
            "proposals_discarded",
            "proposals_open",
            "revisions_per_accepted_design",
            "runs_started",
            "runs_completed",
            "runs_failed",
            "runs_stopped",
            "median_run_seconds",
            "active_days",
            "sessions",
            "files_attached",
            "selections_sent",
            "turns_interrupted",
            "runs_edited_live",
            "backends_used",
        ];
        assert_eq!(
            pick(monday, &names),
            [
                json!(1),
                json!(2),
                json!(2),
                json!(1),
                json!(1),
                json!(0),
                json!(0),
                json!(1.0),
                json!(1),
                json!(1),
                json!(0),
                json!(0),
                json!(600),
                json!(1),
                json!(1),
                json!(2),
                json!(1),
                json!(1),
                json!(1),
                json!(["claude"]),
            ]
        );
        assert_eq!(
            pick(tuesday, &names),
            [
                json!(1),
                json!(1),
                json!(3),
                json!(0),
                json!(1),
                json!(1),
                json!(1),
                Value::Null,
                json!(3),
                json!(0),
                json!(1),
                json!(1),
                // 60 s and 3600 s.
                json!(1830),
                json!(1),
                json!(2),
                json!(0),
                json!(0),
                json!(0),
                json!(0),
                json!(["codex"]),
            ]
        );
    }

    #[test]
    fn a_week_is_named_by_its_monday_and_holds_its_days() {
        assert_eq!(
            Period::Week.key(MONDAY + 6 * 24 * HOUR + HOUR),
            "2026-12-07"
        );
        assert_eq!(Period::Week.key(MONDAY + 7 * 24 * HOUR), "2026-12-14");
        assert_eq!(Period::Day.key(MONDAY - 1), "2026-12-06");
        let report = summary(&fixture(), 0, Period::Week);
        let periods = report["periods"].as_array().unwrap();
        assert_eq!(periods.len(), 1);
        assert_eq!(periods[0]["period"], "2026-12-07");
        let mut week = periods[0].clone();
        week.as_object_mut().unwrap().remove("period");
        assert_eq!(week, report["total"]);
        assert_eq!(report["group_by"], "week");
    }

    #[test]
    fn since_leaves_out_what_came_before_it() {
        let report = summary(&fixture(), TUESDAY, Period::Day);
        let total = &report["total"];
        assert_eq!(report["periods"].as_array().unwrap().len(), 1);
        assert_eq!(
            (
                &total["chats_created"],
                &total["messages_sent"],
                &total["proposals_made"],
                &total["runs_started"],
                &total["sessions"],
                &total["active_days"],
                &total["files_attached"],
            ),
            (
                &json!(1),
                &json!(1),
                &json!(3),
                &json!(3),
                &json!(2),
                &json!(1),
                &json!(0)
            )
        );
        // Firsts are the user's firsts, whatever the window.
        assert_eq!(report["first_chat_to_first_run_seconds"], 10 * MINUTE);
    }

    #[test]
    fn nothing_stored_reports_zeros_and_no_rates() {
        let report = summary(&Sources::default(), 0, Period::Day);
        assert_eq!(report["total"]["chats_created"], 0);
        assert_eq!(report["total"]["median_run_seconds"], Value::Null);
        assert_eq!(
            report["total"]["revisions_per_accepted_design"],
            Value::Null
        );
        assert_eq!(report["periods"], json!([]));
        assert_eq!(report["first_chat_to_first_run_seconds"], Value::Null);
    }

    #[test]
    fn a_run_from_the_first_proposal_counts_no_revisions() {
        let chat = chat(
            MONDAY,
            vec![
                proposal(1, Some(MONDAY)),
                proposal(2, Some(MONDAY + 1)),
                proposal(3, Some(MONDAY + 2)),
            ],
            json!({"consumed_proposals": [1, 3]}),
        );
        let sources = Sources {
            chats: vec![chat],
            ..Sources::default()
        };
        let total = &summary(&sources, 0, Period::Day)["total"];
        // 0 before the first, 1 between the first and the third.
        assert_eq!(total["revisions_per_accepted_design"], 0.5);
        assert_eq!(total["proposals_superseded"], 1);
    }
}
