//! The one interface the protocol runner drives every backend through
//! ([`Driver`]), and what each backend can do ([`Capabilities`]), declared
//! once, in its driver.
//!
//! Every [`Driver`] must return a [`Capabilities`] (no default), so a
//! new backend does not compile until it states each one. The declarations
//! are the record of the capability audit: `omar backends --capabilities`
//! prints them as a table, and tests hold each backend's declared stream to
//! its recorded fixture (`tests/fixtures/protocol/<backend>/`).
//!
//! An operation a backend cannot do is refused with [`Unsupported`], an error
//! and not a panic: a panic would end the runner, and with it the agent's
//! session, whenever an operator messages a cursor agent mid-task. The
//! runner answers `Unsupported` as it always did: a message waits for the
//! next turn, and an interrupt or approval reports why it cannot be done.

use super::runner::{Sessions, TurnIo};
use anyhow::Result;

/// One backend's machine protocol, as the runner drives it: the one
/// interface every backend implements, and the only way the runner and the
/// API reach a backend. Nothing here has a default, so a new backend does
/// not compile until it says how it does each, or that it cannot
/// ([`Unsupported`]).
///
/// A turn is [`turn`]: `begin`, then the backend's events through `receive`
/// and `handle` until `handle` breaks, with each operator control handed to
/// `steer`, `interrupt` or `answer_approval` between two events.
///
/// A driver is started before the inbox opens, so a backend that cannot
/// start (missing, signed out, refusing its flags) fails the launch with its
/// own words.
pub(crate) trait Driver {
    /// One thing the backend says.
    type Event;
    /// What this backend can do, as audited; declared next to the driver.
    fn capabilities(&self) -> &'static Capabilities;
    /// Whether the agent's instructions reach the backend as a system prompt
    /// (at launch, or with every message), so a turn carries only its message.
    fn instructions_at_launch(&self) -> bool;
    /// Send a turn's message.
    async fn begin(&mut self, prompt: &str, sessions: &Sessions<'_>) -> Result<()>;
    /// The backend's next event. Cancel-safe: raced with the controls.
    async fn receive(&mut self) -> Result<Self::Event>;
    /// Map one event into `io`'s events and act on it; `Break` ends the
    /// turn. An interrupted turn ends `Ok`. An error leaves the message
    /// pending.
    async fn handle(
        &mut self,
        event: Self::Event,
        sessions: &Sessions<'_>,
        trace: Option<&mut crate::trace::ProviderTurn>,
        io: &mut TurnIo,
    ) -> Result<std::ops::ControlFlow<()>>;
    /// Add the operator's message to the running turn.
    async fn steer(&mut self, text: &str) -> Result<()>;
    /// Stop the running turn; it then ends through `handle`.
    async fn interrupt(&mut self, io: &mut TurnIo) -> Result<()>;
    /// Answer approval `id`; `false` when the turn is not waiting on it.
    async fn answer_approval(&mut self, id: &str, allow: bool) -> Result<bool>;
    /// Resolves when a long-lived backend process exits while idle. A driver
    /// that starts a process per turn never resolves.
    async fn exited(&mut self) -> Result<std::process::ExitStatus>;
    /// Between turns: what a backend does on its own (a background task's
    /// result can start a turn nobody sent) goes to `io`'s events, so the
    /// next turn never reads it as its own. Resolves when the backend exits.
    async fn idle(&mut self, io: &mut TurnIo) -> Result<std::process::ExitStatus>;
}

/// One kind of event a backend's stream can carry, as `backend::events` maps
/// it. The runner's own events (`user`, `status`, `error`) and approvals
/// (see [`Capabilities::approvals`]) are not listed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Kind {
    Message,
    Thinking,
    ToolCall,
    ToolOutput,
    ToolResult,
    FileChange,
    Usage,
}

impl Kind {
    pub(crate) const ALL: [Kind; 7] = [
        Kind::Message,
        Kind::Thinking,
        Kind::ToolCall,
        Kind::ToolOutput,
        Kind::ToolResult,
        Kind::FileChange,
        Kind::Usage,
    ];
    /// The kind of a mapped event, when it is one of a stream's.
    #[cfg(test)]
    pub(crate) fn of(event: &crate::backend::events::Event) -> Option<Kind> {
        use crate::backend::events::Event;
        Some(match event {
            Event::Message { .. } => Kind::Message,
            Event::Thinking { .. } => Kind::Thinking,
            Event::ToolCall { .. } => Kind::ToolCall,
            Event::ToolOutput { .. } => Kind::ToolOutput,
            Event::ToolResult { .. } => Kind::ToolResult,
            Event::FileChange { .. } => Kind::FileChange,
            Event::Usage { .. } => Kind::Usage,
            _ => return None,
        })
    }
    fn name(self) -> &'static str {
        match self {
            Kind::Message => "message",
            Kind::Thinking => "thinking",
            Kind::ToolCall => "tool_call",
            Kind::ToolOutput => "tool_output",
            Kind::ToolResult => "tool_result",
            Kind::FileChange => "file_change",
            Kind::Usage => "usage",
        }
    }
}

/// Whether a backend does something, with how (or why not).
#[derive(Debug, Clone, Copy)]
pub(crate) enum Support {
    Yes(&'static str),
    Partial(&'static str),
    No(&'static str),
    /// Not checked in the audit.
    Unaudited(&'static str),
}

/// What a backend does with a message sent while a turn runs.
#[derive(Debug, Clone, Copy)]
pub(crate) enum MidTurn {
    /// It joins the running turn: OMAR steers.
    Steer(&'static str),
    /// It would cancel the running turn: OMAR queues it for the next.
    Preempt(&'static str),
    /// It cannot reach the running turn: OMAR queues it for the next.
    Queue(&'static str),
}

impl MidTurn {
    /// Why a backend that does not steer refuses one.
    pub(crate) const fn unsupported(self) -> Unsupported {
        match self {
            MidTurn::Steer(how) | MidTurn::Preempt(how) | MidTurn::Queue(how) => Unsupported(how),
        }
    }
}

impl Support {
    /// Why a backend refuses this.
    pub(crate) const fn unsupported(self) -> Unsupported {
        match self {
            Support::Yes(why)
            | Support::Partial(why)
            | Support::No(why)
            | Support::Unaudited(why) => Unsupported(why),
        }
    }
}

/// A backend's capabilities, as the audit found them. Each field is one
/// column of the matrix `omar backends --capabilities` prints.
#[derive(Debug)]
pub(crate) struct Capabilities {
    /// The backend's name, as `omar backends` lists it.
    pub(crate) backend: &'static str,
    /// The versions audited.
    pub(crate) audited: &'static str,
    /// (a) The kinds its full-detail stream carries. A test checks them
    /// against the backend's recorded fixture, both ways.
    pub(crate) stream: &'static [Kind],
    /// (a) What its stream leaves out beyond those kinds, or `""`.
    pub(crate) stream_gaps: &'static str,
    /// (b) A message sent mid-turn.
    pub(crate) mid_turn: MidTurn,
    /// (c) Stopping a running turn.
    pub(crate) interrupt: Support,
    /// (d) Asking the host to approve a tool.
    pub(crate) approvals: Support,
    /// (e) Reopening its conversation in a new process.
    pub(crate) resume: Support,
    /// (e) OMAR's MCP server.
    pub(crate) mcp: Support,
    /// (e) OMAR's coordination hooks.
    pub(crate) hooks: Support,
    /// (f) Signing in without its terminal UI.
    pub(crate) sign_in: Support,
}

/// A backend cannot do what was asked; the text says why, with the audited
/// evidence. The runner downcasts a control's error to it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Unsupported(pub(crate) &'static str);

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Unsupported {}

/// Every protocol backend's declaration, in `omar backends` order.
pub(crate) const ALL: [&Capabilities; 7] = [
    &crate::backend::claude::driver::CLAUDE,
    &crate::backend::codex::driver::CODEX,
    &crate::backend::codex::exec::CODEX_EXEC,
    &crate::backend::opencode::driver::OPENCODE,
    &crate::backend::pi::driver::PI,
    &crate::backend::acp::CURSOR,
    &crate::backend::acp::AGY,
];

fn cell(support: Support) -> String {
    let (word, text) = match support {
        Support::Yes(text) => ("yes", text),
        Support::Partial(text) => ("partial", text),
        Support::No(text) => ("no", text),
        Support::Unaudited(text) => ("not audited", text),
    };
    if text.is_empty() {
        word.to_owned()
    } else {
        format!("{word}: {text}")
    }
}

/// The capability matrix, as a Markdown table, from the declarations.
pub(crate) fn matrix() -> String {
    let mut table = String::from(
        "| backend | audited | (a) stream | (b) message mid-turn | (c) interrupt | (d) approvals | (e) resume | (e) MCP | (e) hooks | (f) sign-in without the TUI |\n|---|---|---|---|---|---|---|---|---|---|\n",
    );
    for caps in ALL {
        let missing: Vec<_> = Kind::ALL
            .into_iter()
            .filter(|kind| !caps.stream.contains(kind))
            .map(Kind::name)
            .collect();
        let mut stream = if missing.is_empty() {
            "every kind".to_owned()
        } else {
            format!("no {}", missing.join(", "))
        };
        if !caps.stream_gaps.is_empty() {
            stream = format!("{stream}; {}", caps.stream_gaps);
        }
        let mid_turn = match caps.mid_turn {
            MidTurn::Steer(how) => format!("steer: {how}"),
            MidTurn::Preempt(why) => format!("queued (native: preempt): {why}"),
            MidTurn::Queue(why) => format!("queued: {why}"),
        };
        let row = [
            caps.backend.to_owned(),
            caps.audited.to_owned(),
            stream,
            mid_turn,
            cell(caps.interrupt),
            cell(caps.approvals),
            cell(caps.resume),
            cell(caps.mcp),
            cell(caps.hooks),
            cell(caps.sign_in),
        ];
        table.push_str(&format!("| {} |\n", row.join(" | ").replace('\n', " ")));
    }
    table
}

/// The stream kinds a recorded fixture's events carry must be the ones its
/// backend declares: a kind declared but never recorded, or recorded but
/// not declared, fails.
#[cfg(test)]
pub(crate) fn assert_stream(caps: &Capabilities, events: &[crate::backend::events::Event]) {
    let recorded: std::collections::BTreeSet<Kind> = events.iter().filter_map(Kind::of).collect();
    let declared: std::collections::BTreeSet<Kind> = caps.stream.iter().copied().collect();
    assert_eq!(
        declared, recorded,
        "{}: declared stream kinds differ from its recorded fixture",
        caps.backend
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One row per backend, every column filled, names unique.
    #[test]
    fn the_matrix_has_a_full_row_per_backend() {
        let matrix = matrix();
        let rows: Vec<_> = matrix.lines().skip(2).collect();
        assert_eq!(rows.len(), ALL.len());
        for (row, caps) in rows.iter().zip(ALL) {
            assert!(row.starts_with(&format!("| {} |", caps.backend)), "{row}");
            assert_eq!(row.matches(" | ").count(), 9, "{row}");
        }
        let mut names: Vec<_> = ALL.iter().map(|caps| caps.backend).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), ALL.len());
    }

    /// Cursor and agy refuse a steer, with the audited reason, and the
    /// runner reads it back as `Unsupported`.
    #[test]
    fn a_backend_that_cannot_steer_says_why() {
        for caps in [&crate::backend::acp::CURSOR, &crate::backend::acp::AGY] {
            assert!(matches!(caps.mid_turn, MidTurn::Preempt(_)));
            let error: anyhow::Error = caps.mid_turn.unsupported().into();
            let why = error.downcast_ref::<Unsupported>().unwrap();
            assert!(why.0.contains("session/prompt"), "{why}");
        }
    }
}
