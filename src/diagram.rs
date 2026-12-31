use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex, RwLock};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use ts_rs::TS;

use crate::topology::{PortKind, VmState};

pub const DIAGRAM_PROTOCOL_VERSION: u32 = 1;

/// Events a slow subscriber may fall behind by before it is dropped.
const SUBSCRIBER_QUEUE: usize = 256;

/// The vocabularies the diagram protocol speaks.
///
/// These were `String` on this side and unions on the client's, which is one
/// list written twice in two languages -- and the client's copy was the only
/// one a compiler ever checked. Written down here, they are checked at both
/// ends and generated into TypeScript from this definition, so a variant added
/// to the runtime cannot quietly fail to reach the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum ReactionStatus {
    Idle,
    Running,
    Completed,
}

/// What an edge means, which decides how it is drawn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum EdgeKind {
    Connection,
    Trigger,
    Effect,
}

/// Where the drawing stands. `Ready` is a topology compiled but never run,
/// which is what a proposal's preview is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum DiagramStatus {
    Ready,
    Running,
    Completed,
    Failed,
    /// Checkpointed and parked; `omar resume` continues it.
    Paused,
    /// Ended by an operator's hard stop; the tag in flight did not complete.
    HardStopped,
}

/// The name serde puts on the wire for a unit variant.
///
/// Read out of serde rather than written down a second time. The SSE framing
/// needs the event's name in its `event:` line and the generator needs it in
/// TypeScript; both ask serde, so neither can spell it differently from the
/// `kind` in the JSON body.
pub fn wire_name<T: Serialize>(value: &T) -> Option<String> {
    match serde_json::to_value(value) {
        Ok(Value::String(name)) => Some(name),
        _ => None,
    }
}

/// What happened, as the event stream names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
pub enum DiagramEventKind {
    RunStarted,
    TagAdvanced,
    ReactionStarted,
    ReactionCompleted,
    RunCompleted,
    RunFailed,
    RunPaused,
    /// An operator's hard stop ended the run mid-tag: what was running was
    /// abandoned, not completed. The payload's `outputs` are the last
    /// completed tag's.
    RunHardStopped,
    /// A checkpoint was published at the tag the event carries.
    RunCheckpointed,
    /// The run's clock started: the payload's `clock_origin` is the unix
    /// millisecond its logical time zero stands at.
    ClockStarted,
    /// A task's completion check finished; the payload carries the run.
    CheckCompleted,
    /// A window of a `per` agent's conversation changed: the payload is the
    /// agent's id and the attempt as `DiagramAgent::attempts` holds it.
    AgentAttempt,
    /// A team instance's Docker Sandbox is up: the payload names the
    /// `instance` and the `sandbox`.
    SandboxStarted,
    /// At a tag boundary, the run's pending future changed: the payload's
    /// `queued` lists the earliest scheduled tags, each with the events
    /// (`name`, a timer's `period`, the `reactions` it triggers) due there.
    QueueChanged,
}

impl std::fmt::Display for DiagramEventKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&wire_name(self).ok_or(std::fmt::Error)?)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct DiagramAgent {
    pub id: String,
    pub name: String,
    pub backend: String,
    /// The container it is drawn inside.
    pub instance: String,
    /// How long its conversation lives, when it says: `per tag`. Absent for
    /// the whole run.
    #[serde(default)]
    pub lifetime: Option<crate::topology::Lifetime>,
    /// The model it was told to run, when the program named one.
    #[serde(default)]
    pub model: Option<String>,
    /// What its team's `env` lines grant it, by name: a literal's value, or
    /// the vault entry's name, never a vault value. Its own backend's
    /// sign-in it gets without a line, and no other backend's.
    #[serde(default)]
    pub env: Vec<crate::topology::EnvVar>,
    /// A `per` agent's conversation windows, oldest first, each as of its
    /// latest change: `invocations` (each with its `reaction`), `attempt_id`,
    /// `native_session_id`, `outcome`, `cleanup_status` and the rest of the
    /// record the run keeps in `attempts.jsonl`.
    #[serde(default)]
    #[ts(type = "Record<string, unknown>[]")]
    pub attempts: Vec<Value>,
}

/// A team `main` instantiated: one container in the drawing.
///
/// Names are flattened by the time the VM sees them, so without this a client
/// would have to rediscover the grouping by splitting on '.' — guessing at a
/// convention instead of reading what the program said.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct DiagramInstance {
    pub id: String,
    pub name: String,
    /// The team it was instantiated from.
    pub team: String,
    /// The container this one is drawn inside, or empty for a top-level one.
    ///
    /// A team can instantiate another team, so containers nest. The id is
    /// given rather than the name so a client never has to re-derive one from
    /// the other.
    #[serde(default)]
    pub parent: String,
    /// The Docker Sandbox it runs in, once that sandbox is up. Absent for a
    /// team on the host, and for one whose sandbox is still starting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub sandbox: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct DiagramPort {
    pub id: String,
    pub name: String,
    pub kind: PortKind,
    #[serde(rename = "type")]
    pub ty: String,
    pub delay: Option<u64>,
    #[ts(type = "unknown | null")]
    pub value: Option<Value>,
    pub last_tag: Option<DiagramTag>,
    pub instance: String,
    /// A physical action: a client may send it events while the run executes.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    #[ts(optional, as = "Option<bool>")]
    pub physical: bool,
    /// What the program calls a physical action (`// @title`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub title: Option<String>,
    /// Who else may send it events: a physical action's `from`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    #[ts(optional, as = "Option<Vec<DiagramSource>>")]
    pub sources: Vec<DiagramSource>,
}

/// One source of a physical action.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TS)]
pub struct DiagramSource {
    /// As the program spells it, team parameters replaced.
    pub name: String,
    /// Where it delivers, on this daemon's address.
    pub path: String,
}

/// A trigger the runtime fires from its own clock.
///
/// Drawn as a clock rather than a port, because that is what it is: nothing
/// feeds it and nothing can write to it. `last_tag` is when it last fired, so a
/// client can show the hand where the schedule actually is rather than
/// animating on a guess.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct DiagramTimer {
    pub id: String,
    pub name: String,
    pub offset: u64,
    /// `0` fires once; anything else re-arms forever.
    pub period: u64,
    pub last_tag: Option<DiagramTag>,
    pub instance: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct DiagramReaction {
    pub id: String,
    pub name: String,
    /// Human-readable task copy; absent in workflows created before task metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub description: Option<String>,
    pub agent: String,
    pub order: usize,
    pub triggers: Vec<String>,
    pub effects: Vec<String>,
    pub contract: String,
    pub status: ReactionStatus,
    pub invocation_id: Option<String>,
    pub instance: String,
    /// Nanoseconds this reaction gave itself, or `None` for one bounded only by
    /// the run. Carried so a client can draw the bound rather than leaving the
    /// operator to read it out of the source.
    #[serde(default)]
    pub within: Option<u64>,
    /// The task's prompt, for a one-line summary on its card. `None` for a
    /// code reaction.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub prompt: Option<String>,
    /// The latest completion check run, for a task that has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub check: Option<DiagramCheck>,
}

/// The latest run of a task's completion check.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct DiagramCheck {
    pub passed: bool,
    /// `None` when the check was killed at the deadline.
    pub exit_code: Option<i32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct DiagramEdge {
    pub id: String,
    pub kind: EdgeKind,
    pub source: String,
    pub target: String,
    /// Null when the hop costs nothing. `0` is `after 0`, which costs a
    /// microstep; larger values are nanoseconds. Trigger and effect edges
    /// carry no delay of their own and are always null.
    #[serde(default)]
    pub delay: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
pub struct DiagramTag {
    pub timestamp: u64,
    pub microstep: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct DiagramSnapshot {
    pub protocol_version: u32,
    pub team: String,
    pub sequence: u64,
    pub status: DiagramStatus,
    pub current_tag: Option<DiagramTag>,
    /// Nanoseconds physical time had run past `current_tag` when it executed.
    /// `None` before the first tag. A sequence number says how much has been
    /// published; this says whether the run is keeping its promises.
    #[serde(default)]
    pub lag: Option<u64>,
    /// The unix millisecond the run's logical time zero stands at, so a
    /// client can read the run's physical clock off its own wall clock,
    /// before the first tag and whenever it connected. A resume moves it
    /// back by the time the run had already spent. `None` until the loop
    /// starts its clock, which is after the agents are up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub clock_origin: Option<u64>,
    /// The containers to draw. Empty for a program compiled before instances
    /// were carried through, which is how a client tells the difference.
    pub instances: Vec<DiagramInstance>,
    pub agents: Vec<DiagramAgent>,
    pub ports: Vec<DiagramPort>,
    /// Empty for a program with no timer, and for bytecode that predates them.
    #[serde(default)]
    pub timers: Vec<DiagramTimer>,
    pub reactions: Vec<DiagramReaction>,
    pub edges: Vec<DiagramEdge>,
}

impl DiagramSnapshot {
    pub fn from_vm_state(state: &VmState) -> Self {
        let instances = state
            .instances
            .iter()
            .map(|(name, instance)| DiagramInstance {
                id: instance_id(name),
                name: name.clone(),
                team: instance.team.clone(),
                parent: if instance.parent.is_empty() {
                    String::new()
                } else {
                    instance_id(&instance.parent)
                },
                sandbox: None,
            })
            .collect();
        let agents = state
            .agents
            .iter()
            .map(|(name, agent)| DiagramAgent {
                id: agent_id(name),
                name: name.clone(),
                backend: agent.backend.clone(),
                instance: agent.instance.clone(),
                lifetime: agent.lifetime,
                model: agent.model.clone(),
                env: agent.env.clone(),
                attempts: Vec::new(),
            })
            .collect();
        let ports = state
            .ports
            .iter()
            .map(|(name, port)| DiagramPort {
                id: port_id(name),
                name: name.clone(),
                kind: port.kind,
                ty: port.ty.clone(),
                delay: port.delay,
                value: None,
                last_tag: None,
                instance: port.instance.clone(),
                physical: port.physical,
                title: port.title.clone(),
                sources: port
                    .sources
                    .iter()
                    .zip(port.hooks())
                    .map(|(source, hook)| DiagramSource {
                        name: source.to_string(),
                        path: hook.path(),
                    })
                    .collect(),
            })
            .collect();
        let timers = state
            .timers
            .iter()
            .map(|(name, timer)| DiagramTimer {
                id: timer_id(name),
                name: name.clone(),
                offset: timer.offset,
                period: timer.period,
                last_tag: None,
                instance: timer.instance.clone(),
            })
            .collect();
        // A trigger names either a port or a timer, and the two have separate
        // id spaces, so which one it is has to be decided here rather than by
        // the client pattern-matching on the name.
        let trigger_id = |name: &String| {
            if state.timers.contains_key(name) {
                timer_id(name)
            } else {
                port_id(name)
            }
        };
        let reactions = state
            .reactions
            .iter()
            .map(|(name, reaction)| DiagramReaction {
                id: reaction_id(name),
                name: name.clone(),
                title: reaction.title.clone(),
                description: reaction.description.clone(),
                agent: agent_id(&reaction.agent),
                order: reaction.order,
                triggers: reaction.triggers.iter().map(&trigger_id).collect(),
                effects: reaction.effects.iter().map(|name| port_id(name)).collect(),
                contract: reaction.contract.clone(),
                status: ReactionStatus::Idle,
                invocation_id: None,
                instance: reaction.instance.clone(),
                within: reaction.within,
                prompt: (!reaction.prompt.is_empty()).then(|| reaction.prompt.clone()),
                check: None,
            })
            .collect();
        let mut edges = Vec::new();
        for connection in &state.connections {
            edges.push(DiagramEdge {
                id: format!("connection::{}::{}", connection.source, connection.target),
                kind: EdgeKind::Connection,
                source: port_id(&connection.source),
                target: port_id(&connection.target),
                delay: connection.delay,
            });
        }
        for (name, reaction) in &state.reactions {
            for trigger in &reaction.triggers {
                edges.push(DiagramEdge {
                    id: format!("trigger::{trigger}::{name}"),
                    kind: EdgeKind::Trigger,
                    source: trigger_id(trigger),
                    target: reaction_id(name),
                    delay: None,
                });
            }
            for effect in &reaction.effects {
                edges.push(DiagramEdge {
                    id: format!("effect::{name}::{effect}"),
                    kind: EdgeKind::Effect,
                    source: reaction_id(name),
                    target: port_id(effect),
                    delay: None,
                });
            }
        }
        Self {
            protocol_version: DIAGRAM_PROTOCOL_VERSION,
            team: state.team.clone(),
            sequence: 0,
            status: DiagramStatus::Ready,
            current_tag: None,
            lag: None,
            clock_origin: None,
            instances,
            agents,
            ports,
            timers,
            reactions,
            edges,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, TS)]
pub struct DiagramEvent {
    pub protocol_version: u32,
    pub sequence: u64,
    pub team: String,
    pub tag: Option<DiagramTag>,
    pub kind: DiagramEventKind,
    #[ts(type = "Record<string, unknown>")]
    pub payload: Value,
}

pub trait TopologyObserver: Send + Sync {
    fn evidence_directory(&self) -> Option<&std::path::Path> {
        None
    }
    fn run_started(&self) {}
    /// `lag` is how far physical time had run past this tag's logical time
    /// when it executed, in nanoseconds. Zero means the run is on or ahead of
    /// its schedule; it only grows when work takes longer than the gap it was
    /// given.
    fn tag_advanced(
        &self,
        _timestamp: u64,
        _microstep: u64,
        _lag: u64,
        _ports: &BTreeMap<String, Value>,
    ) {
    }
    fn reaction_started(
        &self,
        _timestamp: u64,
        _microstep: u64,
        _reaction: &str,
        _invocation_id: &str,
        _inputs: &BTreeMap<String, Value>,
    ) {
    }
    fn reaction_completed(
        &self,
        _timestamp: u64,
        _microstep: u64,
        _reaction: &str,
        _invocation_id: &str,
        _writes: &BTreeMap<String, Value>,
    ) {
    }
    /// A completion check ran; the invocation is still open if it failed.
    fn check_completed(
        &self,
        _reaction: &str,
        _invocation_id: &str,
        _tag: (u64, u64),
        _run: &crate::check::CheckRun,
    ) {
    }
    fn run_completed(&self, _outputs: &BTreeMap<String, Value>) {}
    fn run_failed(&self, _message: &str) {}
    /// The run checkpointed and parked at a tag boundary; nothing more
    /// happens until a resume.
    fn run_paused(&self, _checkpoint: &str) {}
    /// An operator's hard stop ended the run without waiting for the tag in
    /// flight; `outputs` are as of the last tag that completed.
    fn run_hard_stopped(&self, _outputs: &BTreeMap<String, Value>) {}
    /// The loop started its clock: `origin_unix_millis` is where logical
    /// time zero stands on the wall clock (a resume puts it in the past by
    /// the time already spent). Nothing fires before this.
    fn clock_started(&self, _origin_unix_millis: u64) {}
    /// A checkpoint was published after `tag` completed; `trigger` says why.
    fn checkpoint_published(&self, _checkpoint: &str, _trigger: &str, _tag: Option<(u64, u64)>) {}
    /// `instance` now runs in the Docker Sandbox `sandbox`.
    fn sandbox_started(&self, _instance: &str, _sandbox: &str) {}
    /// At a tag boundary, the event queue differs from the last one reported:
    /// `queued` is its earliest tags, each with the event names due there.
    fn queue_changed(&self, _queued: &[(u64, u64, Vec<String>)]) {}
}

pub struct NoopTopologyObserver;

impl TopologyObserver for NoopTopologyObserver {}

#[derive(Clone)]
pub struct DiagramPublisher {
    snapshot: Arc<RwLock<DiagramSnapshot>>,
    subscribers: Arc<Mutex<Vec<mpsc::SyncSender<DiagramEvent>>>>,
    sequence: Arc<AtomicU64>,
    evidence_directory: Option<std::path::PathBuf>,
    journal: Option<Arc<Mutex<Option<crate::trace::Journal>>>>,
}

impl DiagramPublisher {
    /// Apply a snapshot change and stamp it with the event's sequence under one
    /// lock. Doing them separately lets `/v1/diagram` return updated state
    /// carrying the previous sequence, which breaks the versioning contract
    /// clients rely on to tell whether they are behind.
    fn publish_with<F>(
        &self,
        kind: DiagramEventKind,
        tag: Option<DiagramTag>,
        payload: Value,
        mutate: F,
    ) where
        F: FnOnce(&mut DiagramSnapshot),
    {
        let sequence = self.sequence.fetch_add(1, Ordering::SeqCst) + 1;
        let team = {
            let mut snapshot = self.snapshot.write().expect("diagram snapshot poisoned");
            mutate(&mut snapshot);
            snapshot.sequence = sequence;
            snapshot.team.clone()
        };
        let event = DiagramEvent {
            protocol_version: DIAGRAM_PROTOCOL_VERSION,
            sequence,
            team,
            tag,
            kind,
            payload,
        };
        if let Some(journal) = &self.journal {
            let mut journal = journal.lock().expect("trace journal poisoned");
            if let Some(Err(error)) = journal.as_mut().map(|log| log.record(&event)) {
                eprintln!("Could not record run trace: {error:#}");
                *journal = None;
            }
        }
        let mut subscribers = self
            .subscribers
            .lock()
            .expect("diagram subscribers poisoned");
        // `try_send` rather than `send`: a full queue means the subscriber has
        // stopped reading, and blocking here would stall the run itself.
        subscribers.retain(|subscriber| subscriber.try_send(event.clone()).is_ok());
    }

    /// Status is part of the snapshot, so it advances with the sequence like
    /// every other field — setting it on its own would let `/v1/diagram`
    /// report a finished run under the sequence it had while running.
    fn publish_status(&self, kind: DiagramEventKind, status: DiagramStatus, payload: Value) {
        self.publish_with(kind, None, payload, |snapshot| {
            snapshot.status = status;
        });
    }
}

impl DiagramPublisher {
    /// A window of a `per` agent's conversation started, served an
    /// invocation, or ended; the snapshot keeps the latest of each.
    pub fn agent_attempt(&self, agent: &str, attempt: &Value) {
        let id = agent_id(agent);
        self.publish_with(
            DiagramEventKind::AgentAttempt,
            None,
            json!({ "agent": id, "attempt": attempt }),
            |snapshot| {
                if let Some(item) = snapshot.agents.iter_mut().find(|item| item.id == id) {
                    match item
                        .attempts
                        .iter_mut()
                        .find(|known| known["attempt_id"] == attempt["attempt_id"])
                    {
                        Some(known) => *known = attempt.clone(),
                        None => item.attempts.push(attempt.clone()),
                    }
                }
            },
        );
    }
}

impl TopologyObserver for DiagramPublisher {
    fn evidence_directory(&self) -> Option<&std::path::Path> {
        self.evidence_directory.as_deref()
    }
    fn run_started(&self) {
        self.publish_status(
            DiagramEventKind::RunStarted,
            DiagramStatus::Running,
            json!({}),
        );
    }

    fn tag_advanced(
        &self,
        timestamp: u64,
        microstep: u64,
        lag: u64,
        ports: &BTreeMap<String, Value>,
    ) {
        let tag = DiagramTag {
            timestamp,
            microstep,
        };
        self.publish_with(
            DiagramEventKind::TagAdvanced,
            Some(tag),
            json!({ "ports": ports, "lag": lag }),
            |snapshot| {
                snapshot.current_tag = Some(tag);
                snapshot.lag = Some(lag);
                // A new tag: what ran at the last one is history. A task
                // reads idle until it fires again, with its check result
                // cleared: that belonged to the invocation now in the past.
                for reaction in &mut snapshot.reactions {
                    reaction.status = ReactionStatus::Idle;
                    reaction.invocation_id = None;
                    reaction.check = None;
                }
                for (name, value) in ports {
                    if let Some(port) = snapshot.ports.iter_mut().find(|port| port.name == *name) {
                        port.value = Some(value.clone());
                        port.last_tag = Some(tag);
                    }
                    // A timer arrives in the same event map as a port; it is
                    // the one that fired at this tag.
                    if let Some(timer) =
                        snapshot.timers.iter_mut().find(|timer| timer.name == *name)
                    {
                        timer.last_tag = Some(tag);
                    }
                }
            },
        );
    }

    fn reaction_started(
        &self,
        timestamp: u64,
        microstep: u64,
        reaction: &str,
        invocation_id: &str,
        inputs: &BTreeMap<String, Value>,
    ) {
        let tag = DiagramTag {
            timestamp,
            microstep,
        };
        let apply = |snapshot: &mut DiagramSnapshot| {
            if let Some(item) = snapshot
                .reactions
                .iter_mut()
                .find(|item| item.name == reaction)
            {
                item.status = ReactionStatus::Running;
                item.invocation_id = Some(invocation_id.to_string());
            }
        };
        let snapshot = self.snapshot.read().expect("diagram snapshot poisoned");
        let definition = snapshot.reactions.iter().find(|r| r.name == reaction);
        let backend = definition
            .and_then(|r| snapshot.agents.iter().find(|a| a.id == r.agent))
            .map(|a| a.backend.as_str())
            .unwrap_or("Code");
        let payload = json!({ "reaction": reaction_id(reaction), "invocation_id": invocation_id,
            "inputs": inputs, "title": definition.and_then(|r| r.title.as_deref()), "backend": backend,
            "contract": definition.map(|r| &r.contract) });
        drop(snapshot);
        self.publish_with(DiagramEventKind::ReactionStarted, Some(tag), payload, apply);
    }

    fn reaction_completed(
        &self,
        timestamp: u64,
        microstep: u64,
        reaction: &str,
        invocation_id: &str,
        writes: &BTreeMap<String, Value>,
    ) {
        let tag = DiagramTag {
            timestamp,
            microstep,
        };
        let apply = |snapshot: &mut DiagramSnapshot| {
            if let Some(item) = snapshot
                .reactions
                .iter_mut()
                .find(|item| item.name == reaction)
            {
                item.status = ReactionStatus::Completed;
                item.invocation_id = Some(invocation_id.to_string());
            }
        };
        self.publish_with(
            DiagramEventKind::ReactionCompleted,
            Some(tag),
            json!({
                "reaction": reaction_id(reaction),
                "invocation_id": invocation_id,
                "writes": writes
            }),
            apply,
        );
    }

    fn check_completed(
        &self,
        reaction: &str,
        invocation_id: &str,
        tag: (u64, u64),
        run: &crate::check::CheckRun,
    ) {
        let latest = DiagramCheck {
            passed: run.passed(),
            exit_code: run.exit_code,
        };
        let mut payload = serde_json::to_value(run).unwrap_or_else(|_| json!({}));
        payload["reaction"] = json!(reaction_id(reaction));
        payload["invocation_id"] = json!(invocation_id);
        self.publish_with(
            DiagramEventKind::CheckCompleted,
            Some(DiagramTag {
                timestamp: tag.0,
                microstep: tag.1,
            }),
            payload,
            |snapshot| {
                if let Some(item) = snapshot
                    .reactions
                    .iter_mut()
                    .find(|item| item.name == reaction)
                {
                    item.check = Some(latest);
                }
            },
        );
    }

    fn run_completed(&self, outputs: &BTreeMap<String, Value>) {
        self.publish_status(
            DiagramEventKind::RunCompleted,
            DiagramStatus::Completed,
            json!({ "outputs": outputs }),
        );
    }

    fn run_failed(&self, message: &str) {
        self.publish_status(
            DiagramEventKind::RunFailed,
            DiagramStatus::Failed,
            json!({ "message": message }),
        );
    }

    fn run_hard_stopped(&self, outputs: &BTreeMap<String, Value>) {
        self.publish_with(
            DiagramEventKind::RunHardStopped,
            None,
            json!({ "outputs": outputs }),
            |snapshot| {
                snapshot.status = DiagramStatus::HardStopped;
                // Abandoned, so idle rather than claiming a result.
                for item in &mut snapshot.reactions {
                    if item.status == ReactionStatus::Running {
                        item.status = ReactionStatus::Idle;
                        item.invocation_id = None;
                    }
                }
            },
        );
    }

    fn run_paused(&self, checkpoint: &str) {
        self.publish_status(
            DiagramEventKind::RunPaused,
            DiagramStatus::Paused,
            json!({ "checkpoint": checkpoint }),
        );
    }

    fn clock_started(&self, origin_unix_millis: u64) {
        self.publish_with(
            DiagramEventKind::ClockStarted,
            None,
            json!({ "clock_origin": origin_unix_millis }),
            |snapshot| snapshot.clock_origin = Some(origin_unix_millis),
        );
    }

    fn checkpoint_published(&self, checkpoint: &str, trigger: &str, tag: Option<(u64, u64)>) {
        self.publish_with(
            DiagramEventKind::RunCheckpointed,
            tag.map(|(timestamp, microstep)| DiagramTag {
                timestamp,
                microstep,
            }),
            json!({ "checkpoint": checkpoint, "trigger": trigger }),
            |_| {},
        );
    }

    fn queue_changed(&self, queued: &[(u64, u64, Vec<String>)]) {
        let snapshot = self.snapshot.read().expect("diagram snapshot poisoned");
        let queued: Vec<Value> = queued
            .iter()
            .map(|(timestamp, microstep, names)| {
                let events: Vec<Value> = names
                    .iter()
                    .map(|name| {
                        let timer = snapshot.timers.iter().find(|timer| timer.name == *name);
                        let id = if timer.is_some() {
                            timer_id(name)
                        } else {
                            port_id(name)
                        };
                        let reactions: Vec<&str> = snapshot
                            .reactions
                            .iter()
                            .filter(|reaction| reaction.triggers.contains(&id))
                            .map(|reaction| reaction.id.as_str())
                            .collect();
                        json!({ "name": name, "period": timer.map(|timer| timer.period),
                            "reactions": reactions })
                    })
                    .collect();
                json!({ "tag": { "timestamp": timestamp, "microstep": microstep },
                    "events": events })
            })
            .collect();
        drop(snapshot);
        self.publish_with(
            DiagramEventKind::QueueChanged,
            None,
            json!({ "queued": queued }),
            |_| {},
        );
    }

    fn sandbox_started(&self, instance: &str, sandbox: &str) {
        let id = instance_id(instance);
        self.publish_with(
            DiagramEventKind::SandboxStarted,
            None,
            json!({ "instance": id, "sandbox": sandbox }),
            |snapshot| {
                if let Some(found) = snapshot.instances.iter_mut().find(|i| i.id == id) {
                    found.sandbox = Some(sandbox.to_owned());
                }
            },
        );
    }
}

pub struct DiagramServer {
    address: SocketAddr,
    publisher: DiagramPublisher,
    running: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl DiagramServer {
    pub fn start(state: &VmState, address: SocketAddr) -> Result<Self> {
        anyhow::ensure!(
            address.ip().is_loopback(),
            "diagram server must bind to a loopback address"
        );
        let listener = TcpListener::bind(address)
            .with_context(|| format!("failed to bind diagram server at {address}"))?;
        let address = listener.local_addr()?;
        let snapshot = Arc::new(RwLock::new(DiagramSnapshot::from_vm_state(state)));
        let subscribers = Arc::new(Mutex::new(Vec::new()));
        let publisher = DiagramPublisher {
            snapshot: snapshot.clone(),
            subscribers: subscribers.clone(),
            sequence: Arc::new(AtomicU64::new(0)),
            evidence_directory: None,
            journal: None,
        };
        // Blocking accept rather than a polling loop: `Drop` wakes it with a
        // self-connection, so there is no need to spin, and no added latency on
        // every connection from a poll interval.
        let running = Arc::new(AtomicBool::new(true));
        let thread_running = running.clone();
        let thread = thread::spawn(move || {
            while thread_running.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let snapshot = snapshot.clone();
                        let subscribers = subscribers.clone();
                        thread::spawn(move || {
                            let _ = handle_client(stream, snapshot, subscribers);
                        });
                    }
                    // A signal interrupting `accept` is not a reason to stop
                    // serving.
                    Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(_) => break,
                }
            }
        });
        Ok(Self {
            address,
            publisher,
            running,
            thread: Some(thread),
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn record_trace(&mut self, path: &std::path::Path) -> Result<()> {
        let journal = crate::trace::Journal::open(path)?;
        self.publisher.evidence_directory = Some(path.with_extension("").join(&journal.segment));
        self.publisher.journal = Some(Arc::new(Mutex::new(Some(journal))));
        Ok(())
    }

    pub fn publisher(&self) -> DiagramPublisher {
        self.publisher.clone()
    }

    /// The picture as it stands, for keeping once this server is gone.
    pub fn snapshot(&self) -> DiagramSnapshot {
        self.publisher
            .snapshot
            .read()
            .expect("diagram snapshot poisoned")
            .clone()
    }
}

impl Drop for DiagramServer {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Relaxed);
        let _ = TcpStream::connect(self.address);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn handle_client(
    mut stream: TcpStream,
    snapshot: Arc<RwLock<DiagramSnapshot>>,
    subscribers: Arc<Mutex<Vec<mpsc::SyncSender<DiagramEvent>>>>,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(2)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut request_line = String::new();
    reader.read_line(&mut request_line)?;
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let path = parts.next().unwrap_or("");
    // The request's own origin decides what CORS we grant it.
    let mut origin = None;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 || line == "\r\n" {
            break;
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("origin:") {
            origin = allowed_origin(Some(value));
        }
    }
    let origin = origin.as_deref();

    if method == "OPTIONS" {
        write_headers(&mut stream, "204 No Content", "text/plain", 0, origin)?;
        return Ok(());
    }
    match (method, path) {
        ("GET", "/health") => {
            let body = br#"{"status":"ok"}"#;
            write_headers(
                &mut stream,
                "200 OK",
                "application/json",
                body.len(),
                origin,
            )?;
            stream.write_all(body)?;
        }
        ("GET", "/v1/diagram") => {
            let body = crate::redact::bytes(&serde_json::to_vec(
                &*snapshot.read().expect("diagram snapshot poisoned"),
            )?)
            .into_owned();
            write_headers(
                &mut stream,
                "200 OK",
                "application/json",
                body.len(),
                origin,
            )?;
            stream.write_all(&body)?;
        }
        ("GET", "/v1/events") => {
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n{}Vary: Origin\r\n\r\n",
                cors_origin_header(origin)
            )?;
            // Bounded: a subscriber that stops reading is dropped rather than
            // queueing events until it exhausts memory.
            let (sender, receiver) = mpsc::sync_channel(SUBSCRIBER_QUEUE);
            subscribers
                .lock()
                .expect("diagram subscribers poisoned")
                .push(sender);
            stream.write_all(b": connected\n\n")?;
            stream.flush()?;
            loop {
                match receiver.recv_timeout(Duration::from_secs(15)) {
                    Ok(event) => {
                        let payload =
                            crate::redact::text(&serde_json::to_string(&event)?).into_owned();
                        if writeln!(
                            stream,
                            "id: {}\nevent: {}\ndata: {}\n",
                            event.sequence, event.kind, payload
                        )
                        .and_then(|_| stream.flush())
                        .is_err()
                        {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        if stream
                            .write_all(b": keepalive\n\n")
                            .and_then(|_| stream.flush())
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => break,
                }
            }
        }
        _ => {
            let body = br#"{"error":"not found"}"#;
            write_headers(
                &mut stream,
                "404 Not Found",
                "application/json",
                body.len(),
                origin,
            )?;
            stream.write_all(body)?;
        }
    }
    Ok(())
}

/// Origins allowed to read the diagram API from a browser.
///
/// `*` would let any page the user happens to visit read their local topology,
/// which loopback binding does nothing to prevent. Mission Control is served
/// from localhost, so echo only loopback origins back.
pub(crate) fn allowed_origin(origin: Option<&str>) -> Option<String> {
    let origin = origin?.trim();
    let host = origin
        .strip_prefix("http://")
        .or_else(|| origin.strip_prefix("https://"))?;
    let host = match host.strip_prefix('[') {
        // Bracketed IPv6: the address itself contains colons.
        Some(rest) => rest.split(']').next()?,
        None => host.split(':').next()?,
    };
    if matches!(host, "localhost" | "127.0.0.1" | "::1") {
        Some(origin.to_string())
    } else {
        None
    }
}

fn write_headers(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    content_length: usize,
    origin: Option<&str>,
) -> Result<()> {
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {content_length}\r\n{}Access-Control-Allow-Methods: GET, OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\nVary: Origin\r\nConnection: close\r\n\r\n",
        cors_origin_header(origin)
    )?;
    Ok(())
}

/// Emits nothing when the origin is not one we grant, so the browser applies
/// its default same-origin rule rather than being handed a blanket allowance.
pub(crate) fn cors_origin_header(origin: Option<&str>) -> String {
    match origin {
        Some(origin) => format!("Access-Control-Allow-Origin: {origin}\r\n"),
        None => String::new(),
    }
}

fn agent_id(name: &str) -> String {
    format!("agent::{name}")
}

fn instance_id(name: &str) -> String {
    format!("instance::{name}")
}

fn port_id(name: &str) -> String {
    format!("port::{name}")
}

fn reaction_id(name: &str) -> String {
    format!("reaction::{name}")
}

fn timer_id(name: &str) -> String {
    format!("timer::{name}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::topology::{
        AgentState, ConnectionState, InstanceState, PortState, ReactionState, TimerState,
    };

    fn sample_state() -> VmState {
        VmState {
            version: 1,
            team: "Sample".to_string(),
            state_vars: BTreeMap::new(),
            params: BTreeMap::new(),
            types: BTreeMap::new(),
            instances: BTreeMap::new(),
            timers: BTreeMap::new(),
            agents: BTreeMap::from([(
                "worker".to_string(),
                AgentState {
                    backend: "codex".to_string(),
                    instance: String::new(),
                    lifetime: None,
                    model: None,
                    env: Vec::new(),
                },
            )]),
            ports: BTreeMap::from([
                (
                    "request".to_string(),
                    PortState {
                        kind: PortKind::Input,
                        ty: "string".to_string(),
                        declared: None,
                        delay: None,
                        instance: String::new(),
                        physical: false,
                        sources: Vec::new(),
                        title: None,
                    },
                ),
                (
                    "answer".to_string(),
                    PortState {
                        kind: PortKind::Output,
                        ty: "string".to_string(),
                        declared: None,
                        delay: None,
                        instance: String::new(),
                        physical: false,
                        sources: Vec::new(),
                        title: None,
                    },
                ),
            ]),
            connections: vec![ConnectionState {
                source: "request".to_string(),
                target: "answer".to_string(),
                delay: Some(1),
            }],
            reactions: BTreeMap::from([(
                "respond".to_string(),
                ReactionState {
                    order: 0,
                    agent: "worker".to_string(),
                    instance: String::new(),
                    triggers: vec!["request".to_string()],
                    effects: vec!["answer".to_string()],
                    contract: "answer".to_string(),
                    prompt: "Respond".to_string(),
                    title: None,
                    description: None,
                    body: None,
                    within: None,
                    deadline_handler: Default::default(),
                    check: None,
                },
            )]),
        }
    }

    /// Two instances of two teams, as `main { writer = Drafter() … }` gives.
    fn two_instance_state() -> VmState {
        let member = |instance: &str, kind, ty: &str| PortState {
            kind,
            ty: ty.to_string(),
            declared: None,
            delay: None,
            instance: instance.to_string(),
            physical: false,
            sources: Vec::new(),
            title: None,
        };
        VmState {
            version: 1,
            team: "SimpleBrief".to_string(),
            state_vars: BTreeMap::new(),
            params: BTreeMap::new(),
            types: BTreeMap::new(),
            timers: BTreeMap::new(),
            instances: BTreeMap::from([
                (
                    "writer".to_string(),
                    InstanceState {
                        team: "Drafter".to_string(),
                        parent: String::new(),
                        setup: None,
                    },
                ),
                (
                    "reviewer".to_string(),
                    InstanceState {
                        team: "Reviewer".to_string(),
                        parent: String::new(),
                        setup: None,
                    },
                ),
            ]),
            agents: BTreeMap::from([(
                "writer.agent".to_string(),
                AgentState {
                    backend: "codex".to_string(),
                    instance: "writer".to_string(),
                    lifetime: None,
                    model: None,
                    env: Vec::new(),
                },
            )]),
            ports: BTreeMap::from([
                (
                    "writer.topic".to_string(),
                    member("writer", PortKind::Input, "string"),
                ),
                (
                    "writer.draft".to_string(),
                    member("writer", PortKind::Output, "string"),
                ),
                (
                    "reviewer.draft".to_string(),
                    member("reviewer", PortKind::Input, "string"),
                ),
            ]),
            connections: Vec::new(),
            reactions: BTreeMap::from([(
                "writer.reaction.0".to_string(),
                ReactionState {
                    order: 0,
                    instance: "writer".to_string(),
                    agent: "writer.agent".to_string(),
                    triggers: vec!["writer.topic".to_string()],
                    effects: vec!["writer.draft".to_string()],
                    contract: "writer.draft".to_string(),
                    prompt: "Draft".to_string(),
                    title: None,
                    description: None,
                    body: None,
                    within: None,
                    deadline_handler: Default::default(),
                    check: None,
                },
            )]),
        }
    }

    /// What a client needs to offer a physical action, or say who may send to it.
    #[test]
    fn a_physical_action_is_drawn_with_its_title_and_resolved_sources() {
        let port = |value: Value| serde_json::from_value::<PortState>(value).unwrap();
        let mut state: VmState = serde_json::from_value(serde_json::json!({
            "version": 5, "team": "T", "agents": {}, "ports": {}, "connections": [], "reactions": {}
        }))
        .unwrap();
        let action = |more: Value| {
            let mut port = serde_json::json!({"kind": "action", "type": "string"});
            port.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            port
        };
        for (name, more) in [
            ("a", serde_json::json!({"physical": true, "title": "Go"})),
            (
                "b",
                serde_json::json!({"physical": true, "sources": [{"name": "Github", "args": ["Omar-OS/omar"]}]}),
            ),
            ("c", serde_json::json!({})),
        ] {
            state.ports.insert(name.into(), port(action(more)));
        }
        let ports = DiagramSnapshot::from_vm_state(&state).ports;
        let drawn: Vec<_> = ports
            .iter()
            .map(|port| (port.physical, port.title.as_deref(), port.sources.len()))
            .collect();
        assert_eq!(
            drawn,
            [(true, Some("Go"), 0), (true, None, 1), (false, None, 0)]
        );
        assert_eq!(
            ports[1].sources[0],
            DiagramSource {
                name: "Github(\"Omar-OS/omar\")".into(),
                path: "/hooks/github/omar-os/omar".into()
            }
        );
    }

    #[test]
    fn task_copy_reaches_the_diagram_and_legacy_snapshots_still_load() {
        let mut state = sample_state();
        let old = serde_json::to_value(DiagramSnapshot::from_vm_state(&state)).unwrap();
        let legacy: DiagramSnapshot = serde_json::from_value(old.clone()).unwrap();
        assert!(legacy.reactions[0].title.is_none());
        let reaction = state.reactions.get_mut("respond").unwrap();
        reaction.title = Some("Answer the request".into());
        reaction.description = Some("Read the request and return a complete answer.".into());
        let snapshot = DiagramSnapshot::from_vm_state(&state);
        assert_eq!(
            snapshot.reactions[0].title.as_deref(),
            Some("Answer the request")
        );
        assert_eq!(
            snapshot.reactions[0].description.as_deref(),
            Some("Read the request and return a complete answer.")
        );
        assert_eq!(snapshot.reactions[0].id, legacy.reactions[0].id);
        assert_eq!(serde_json::to_value(&snapshot.edges).unwrap(), old["edges"]);
        let saved: DiagramSnapshot =
            serde_json::from_str(&serde_json::to_string(&snapshot).unwrap()).unwrap();
        assert_eq!(
            saved.reactions[0].description,
            snapshot.reactions[0].description
        );
    }

    #[test]
    fn a_timer_is_carried_as_a_timer_and_not_as_a_port() {
        // A timer shares the trigger namespace with ports but nothing else: no
        // value feeds it and no reaction can write to it. If the snapshot gave
        // it a port id, a client would draw it as a port and wire an inbound
        // edge to something that can never have one.
        let mut state = sample_state();
        state.timers.insert(
            "beat".to_string(),
            TimerState {
                offset: 0,
                period: 10,
                instance: String::new(),
                shutdown: false,
            },
        );
        state
            .reactions
            .get_mut("respond")
            .expect("sample reaction")
            .triggers = vec!["beat".to_string()];

        let snapshot = DiagramSnapshot::from_vm_state(&state);

        let timer = snapshot.timers.first().expect("the timer is carried");
        assert_eq!(timer.id, "timer::beat");
        assert_eq!((timer.offset, timer.period), (0, 10));
        assert_eq!(timer.last_tag, None, "it has not fired yet");
        assert!(
            !snapshot.ports.iter().any(|port| port.name == "beat"),
            "a timer is not also a port"
        );

        // The reaction and its edge both reach for the timer's own id.
        assert_eq!(
            snapshot.reactions[0].triggers,
            vec!["timer::beat".to_string()]
        );
        let trigger = snapshot
            .edges
            .iter()
            .find(|edge| edge.kind == EdgeKind::Trigger)
            .expect("the timer triggers the reaction");
        assert_eq!(trigger.source, "timer::beat");

        // Firing is what the clock face reads, so it has to survive the wire.
        let publisher = DiagramPublisher {
            snapshot: Arc::new(RwLock::new(snapshot)),
            subscribers: Arc::new(Mutex::new(Vec::new())),
            sequence: Arc::new(AtomicU64::new(0)),
            evidence_directory: None,
            journal: None,
        };
        publisher.tag_advanced(30, 0, 0, &BTreeMap::from([("beat".into(), json!(30))]));
        let fired = publisher.snapshot.read().expect("snapshot").clone();
        assert_eq!(
            fired.timers[0].last_tag,
            Some(DiagramTag {
                timestamp: 30,
                microstep: 0
            })
        );

        // The pending future names what is due and what it will wake, and a
        // timer's period, so a client can project its repeats.
        let (sender, receiver) = mpsc::sync_channel(4);
        publisher.subscribers.lock().unwrap().push(sender);
        publisher.queue_changed(&[(40, 0, vec!["beat".into()])]);
        let event = receiver.try_recv().expect("published");
        assert_eq!(event.kind, DiagramEventKind::QueueChanged);
        assert_eq!(event.tag, None, "it describes the future, not this tag");
        assert_eq!(
            event.payload,
            json!({ "queued": [{ "tag": { "timestamp": 40, "microstep": 0 },
                "events": [{ "name": "beat", "period": 10, "reactions": ["reaction::respond"] }] }] })
        );
    }

    #[test]
    fn a_check_run_is_stamped_with_the_tag_its_task_runs_in() {
        let (events, received) = mpsc::sync_channel(4);
        let publisher = DiagramPublisher {
            snapshot: Arc::new(RwLock::new(DiagramSnapshot::from_vm_state(&sample_state()))),
            subscribers: Arc::new(Mutex::new(vec![events])),
            sequence: Arc::new(AtomicU64::new(0)),
            evidence_directory: None,
            journal: None,
        };
        let run = crate::check::CheckRun {
            started_ms: 1,
            ended_ms: 2,
            outcome: crate::check::CheckOutcome::Passed,
            exit_code: Some(0),
            output: String::new(),
            truncated: false,
        };
        publisher.check_completed("respond", "5", (12, 2), &run);
        let event = received.try_recv().expect("the run was published");
        assert!(matches!(event.kind, DiagramEventKind::CheckCompleted));
        assert_eq!(
            event.tag,
            Some(DiagramTag {
                timestamp: 12,
                microstep: 2
            })
        );
    }

    #[test]
    fn a_new_tag_clears_the_last_check_result() {
        // The check belongs to the invocation that ran at an earlier tag; the
        // web reducer clears it on tag_advanced, so the snapshot must too.
        let publisher = DiagramPublisher {
            snapshot: Arc::new(RwLock::new(DiagramSnapshot::from_vm_state(&sample_state()))),
            subscribers: Arc::new(Mutex::new(Vec::new())),
            sequence: Arc::new(AtomicU64::new(0)),
            evidence_directory: None,
            journal: None,
        };
        let name = publisher.snapshot.read().unwrap().reactions[0].name.clone();
        let run = crate::check::CheckRun {
            started_ms: 0,
            ended_ms: 1,
            outcome: crate::check::CheckOutcome::Failed,
            exit_code: Some(2),
            output: String::new(),
            truncated: false,
        };
        publisher.check_completed(&name, "inv", (0, 0), &run);
        assert!(publisher.snapshot.read().unwrap().reactions[0]
            .check
            .is_some());
        publisher.tag_advanced(1, 0, 0, &BTreeMap::new());
        assert!(publisher.snapshot.read().unwrap().reactions[0]
            .check
            .is_none());
    }

    #[test]
    fn a_snapshot_names_the_containers_rather_than_implying_them() {
        // A client should not have to rediscover the grouping by splitting
        // names on '.'. That is a convention it does not own, and it would
        // break the moment a name legitimately contained a dot.
        let snapshot = DiagramSnapshot::from_vm_state(&two_instance_state());

        let containers: Vec<_> = snapshot
            .instances
            .iter()
            .map(|instance| {
                (
                    instance.id.as_str(),
                    instance.name.as_str(),
                    instance.team.as_str(),
                )
            })
            .collect();
        assert_eq!(
            containers,
            [
                ("instance::reviewer", "reviewer", "Reviewer"),
                ("instance::writer", "writer", "Drafter"),
            ]
        );

        // And every node says which container it is drawn in.
        for port in &snapshot.ports {
            assert!(!port.instance.is_empty(), "{} has no container", port.id);
        }
        assert_eq!(
            snapshot
                .ports
                .iter()
                .filter(|port| port.instance == "writer")
                .count(),
            2
        );
        assert_eq!(snapshot.reactions[0].instance, "writer");
        assert_eq!(snapshot.agents[0].instance, "writer");
        // The program is still named, so the drawing has an outer title.
        assert_eq!(snapshot.team, "SimpleBrief");
    }

    #[test]
    fn snapshot_contains_semantic_nodes_and_edges() {
        let snapshot = DiagramSnapshot::from_vm_state(&sample_state());
        assert_eq!(snapshot.protocol_version, DIAGRAM_PROTOCOL_VERSION);
        assert_eq!(snapshot.agents[0].id, "agent::worker");
        assert_eq!(snapshot.ports.len(), 2);
        assert!(snapshot
            .edges
            .iter()
            .any(|edge| edge.kind == EdgeKind::Trigger));
        assert!(snapshot
            .edges
            .iter()
            .any(|edge| edge.kind == EdgeKind::Effect));
        assert!(snapshot
            .edges
            .iter()
            .any(|edge| edge.kind == EdgeKind::Connection));
    }

    #[test]
    fn server_exposes_snapshot_and_health() {
        let server = DiagramServer::start(
            &sample_state(),
            "127.0.0.1:0".parse().expect("valid address"),
        )
        .expect("server starts");
        let response = get(server.address(), "/v1/diagram");
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("\"team\":\"Sample\""));
        assert!(get(server.address(), "/health").contains("\"status\":\"ok\""));
    }

    #[test]
    fn events_stream_delivers_and_keeps_the_connection_open() {
        let server = DiagramServer::start(
            &sample_state(),
            "127.0.0.1:0".parse().expect("valid address"),
        )
        .expect("server starts");
        let publisher = server.publisher();

        let mut stream = TcpStream::connect(server.address()).expect("connect");
        write!(
            stream,
            "GET /v1/events HTTP/1.1\r\nHost: {}\r\n\r\n",
            server.address()
        )
        .expect("request");
        stream
            .set_read_timeout(Some(Duration::from_secs(5)))
            .expect("timeout");

        // The stream carries no history, so the subscriber must be registered
        // before anything is published. `: connected` is written immediately
        // after registration, which makes it a signal rather than a guess —
        // sleeping instead is a race that a slower machine loses.
        let mut reader = BufReader::new(stream);
        let mut seen = String::new();
        read_until(&mut reader, &mut seen, ": connected");
        publisher.run_started();
        // Read to the payload, not to the `event:` line — a frame can arrive
        // split across segments, and stopping at the header leaves the `data:`
        // line still in flight.
        read_until(&mut reader, &mut seen, "\"protocol_version\":1");
        assert!(seen.contains("text/event-stream"), "{seen}");
        assert!(seen.contains(": connected"), "{seen}");
        assert!(seen.contains("event: run_started"), "{seen}");
        assert!(seen.contains("\"protocol_version\":1"), "{seen}");
    }

    #[test]
    fn a_team_in_a_sandbox_is_drawn_with_it() {
        let server = DiagramServer::start(
            &two_instance_state(),
            "127.0.0.1:0".parse().expect("valid address"),
        )
        .expect("server starts");
        let sandbox = |name: &str| {
            let body = get(server.address(), "/v1/diagram");
            let json: Value = serde_json::from_str(&body[body.find("\r\n\r\n").unwrap() + 4..])
                .expect("snapshot json");
            json["instances"]
                .as_array()
                .unwrap()
                .iter()
                .find(|instance| instance["name"] == name)
                .unwrap()["sandbox"]
                .clone()
        };
        // On the host until its sandbox is up: no field at all.
        assert_eq!(sandbox("writer"), Value::Null);
        server
            .publisher()
            .sandbox_started("writer", "omar-team-1234");
        assert_eq!(sandbox("writer"), "omar-team-1234");
        assert_eq!(sandbox("reviewer"), Value::Null);
    }

    #[test]
    fn every_status_change_is_announced_and_advances_the_sequence() {
        // A reader polling /v1/diagram uses `sequence` to tell whether it has
        // seen the current state, so a status that changes without advancing it
        // is a status the reader never learns about.
        //
        // This does not cover the ordering of the two — that window is a few
        // instructions wide and no polling client can reliably observe it. It
        // is closed by construction instead: `publish_status` is the only way
        // to set status, and it mutates under the same lock that stamps the
        // sequence.
        let server = DiagramServer::start(
            &sample_state(),
            "127.0.0.1:0".parse().expect("valid address"),
        )
        .expect("server starts");
        let publisher = server.publisher();

        for (act, status) in [
            (
                Box::new(|p: &DiagramPublisher| p.run_started()) as Box<dyn Fn(&DiagramPublisher)>,
                "running",
            ),
            (
                Box::new(|p: &DiagramPublisher| p.run_failed("boom")),
                "failed",
            ),
            (
                Box::new(|p: &DiagramPublisher| p.run_completed(&BTreeMap::new())),
                "completed",
            ),
        ] {
            let before = get(server.address(), "/v1/diagram");
            act(&publisher);
            let after = get(server.address(), "/v1/diagram");
            assert!(
                after.contains(&format!("\"status\":\"{status}\"")),
                "{after}"
            );
            assert_ne!(
                sequence_of(&before),
                sequence_of(&after),
                "status became {status} without advancing the sequence"
            );
        }
    }

    /// The `sequence` field of a `/v1/diagram` response body.
    fn sequence_of(response: &str) -> u64 {
        let body = response
            .split_once("\r\n\r\n")
            .expect("response has a body")
            .1;
        serde_json::from_str::<Value>(body).expect("valid json")["sequence"]
            .as_u64()
            .expect("sequence is a number")
    }

    #[test]
    fn cors_is_granted_to_loopback_origins_only() {
        // Loopback binding does not stop a page the operator visits from
        // reading this API, so a blanket `*` would leak their topology.
        for origin in [
            "http://localhost:3000",
            "http://127.0.0.1:8080",
            "https://[::1]",
        ] {
            assert_eq!(
                allowed_origin(Some(origin)).as_deref(),
                Some(origin),
                "{origin} should be allowed"
            );
        }
        for origin in [
            "http://evil.example",
            "https://localhost.attacker.com",
            "null",
        ] {
            assert_eq!(
                allowed_origin(Some(origin)),
                None,
                "{origin} must be refused"
            );
        }
        assert_eq!(allowed_origin(None), None);
        // A refused origin gets no header at all, so the browser falls back to
        // its own same-origin rule.
        assert_eq!(cors_origin_header(None), "");
        assert!(cors_origin_header(Some("http://localhost:3000"))
            .starts_with("Access-Control-Allow-Origin: http://localhost:3000"));
    }

    #[test]
    fn server_refuses_non_loopback_bindings() {
        let error =
            DiagramServer::start(&sample_state(), "0.0.0.0:0".parse().expect("valid address"))
                .err()
                .expect("non-loopback binding is rejected");
        assert!(error
            .to_string()
            .contains("must bind to a loopback address"));
    }

    /// Accumulate from the stream until `marker` appears or the deadline passes.
    fn read_until(reader: &mut BufReader<TcpStream>, seen: &mut String, marker: &str) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !seen.contains(marker) && std::time::Instant::now() < deadline {
            let mut chunk = [0u8; 512];
            match std::io::Read::read(reader, &mut chunk) {
                Ok(0) => break,
                Ok(read) => seen.push_str(&String::from_utf8_lossy(&chunk[..read])),
                Err(_) => break,
            }
        }
    }

    fn get(address: SocketAddr, path: &str) -> String {
        let mut stream = TcpStream::connect(address).expect("connect");
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n"
        )
        .expect("request");
        let mut response = String::new();
        std::io::Read::read_to_string(&mut stream, &mut response).expect("response");
        response
    }
}
