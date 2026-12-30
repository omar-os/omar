//! Agents waiting on a terminal prompt OMAR cannot answer.
//!
//! Nothing in a TUI backend moves while it waits on a person: a trust,
//! login or onboarding dialog at launch, or a permission or question
//! mid-turn. [`PromptWatch`] learns of it from the backend, never from the
//! words on its screen, which an idle reply or a busy footer can share with
//! any dialog. Nor from a status file the backend keeps: one can be stale,
//! or written by anyone. What OMAR knows lives on the session, in tmux, and
//! ends with it.
//!
//! - At launch: the backend has not confirmed it started a while after the
//!   launch, on a screen that is still and is no startup dialog OMAR answers
//!   itself. Whatever that screen asks, a known dialog reworded or one never
//!   seen, it stops the launch. Claude confirms by running OMAR's own
//!   SessionStart hook ([`hook_event`]), which it does only once every
//!   startup dialog is answered; another backend by
//!   [`Backend::launch_confirmed`], or its banner.
//! - After it: the backend's own hook says so. Claude runs OMAR's
//!   Notification hook for a permission prompt (AskUserQuestion included) or
//!   an MCP elicitation, which marks the session with its screen then
//!   (`@omar_waiting`). A backend without such a hook, or a Claude launched
//!   with the operator's own `--settings` (OMAR adds no hooks then), is never
//!   reported after launch.
//!
//! Claude says nothing when a prompt is denied, so a mark clears on whichever
//! comes first: a later hook of the session (a prompt, a tool call, a stop,
//! its end); the operator attaching to the session's terminal and detaching
//! again (`TmuxClient::operator_saw`); Mission Control's dismiss; or the
//! session ending, as tmux keeps the mark on it.
//!
//! A blocked session is recorded on it (`@omar_blocked_prompt`), where every
//! OMAR process can read it, with the bottom of its screen to show what it
//! asks; the record is cleared once the backend moves on.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::TmuxClient;
use crate::backend::{Backend, Target};

/// How long a launch must look stuck before it counts. Long enough that a
/// dialog OMAR answers itself, or one answered at once, is never reported;
/// short enough that an operator learns of it promptly.
pub const PROMPT_SETTLE: Duration = Duration::from_secs(8);

/// How long a launch may go unconfirmed before its screen is taken to wait
/// on someone. Longer than a slow start, with its MCP servers.
pub const LAUNCH_TIMEOUT: Duration = Duration::from_secs(30);

/// Most lines of the screen kept to show what the prompt asks.
const EXCERPT_LINES: usize = 14;
/// Most characters kept, so a wide screen cannot bloat every status reply.
const EXCERPT_CHARS: usize = 1200;

/// Claude Code's Notification types for a dialog that waits on its user: a
/// tool's permission, AskUserQuestion included, and an MCP server's
/// question. Not `idle_prompt`, which an idle composer sends.
const WAITS_ON_USER: [&str; 2] = ["permission_prompt", "elicitation_dialog"];

/// Claude Code hook events that each mean a dialog is over: the user wrote,
/// a tool ran or failed after its approval, a turn ended, or the session.
/// All are on 2.1.274 and 2.1.353.
const MOVED_ON: [&str; 7] = [
    "UserPromptSubmit",
    "PreToolUse",
    "PostToolUse",
    "PostToolUseFailure",
    "Stop",
    "SubagentStop",
    "SessionEnd",
];

/// What changed for a session at one observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The session waits on someone: its excerpt.
    Blocked(String),
    /// Still waiting, but what it shows changed, e.g. the selection moved.
    Updated(String),
    /// The backend moved on, or the operator saw it.
    Cleared,
}

/// One line with the frame of a box or dialog removed.
fn content(line: &str) -> &str {
    line.trim()
        .trim_matches(|c: char| matches!(c, '│' | '┃' | '║' | '|'))
        .trim()
}

/// The bottom of the screen, where the prompt is: its lines with words in
/// them, without the blank lines and rules a TUI spaces a dialog with.
pub fn excerpt(screen: &str) -> String {
    let lines: Vec<&str> = screen
        .lines()
        .map(str::trim_end)
        .filter(|line| {
            !content(line)
                .trim_matches(|c| ('─'..='╿').contains(&c))
                .is_empty()
        })
        .collect();
    let text = lines[lines.len().saturating_sub(EXCERPT_LINES)..].join("\n");
    if text.chars().count() <= EXCERPT_CHARS {
        return text;
    }
    // Keep the end: the options and hint are at the bottom.
    let (cut, _) = text.char_indices().rev().nth(EXCERPT_CHARS - 1).unwrap();
    format!("…{}", &text[cut..])
}

/// What one of OMAR's Claude Code hooks (`omar agent-hook`, run by Claude
/// for its session) tells the watch: a dialog waits on the user, it is over,
/// or the launch is through. Recorded on the session, never in a file.
pub fn hook_event(client: &TmuxClient, session: &str, input: &serde_json::Value) {
    let event = input["hook_event_name"].as_str().unwrap_or("");
    let _ = match event {
        "Notification"
            if WAITS_ON_USER.contains(&input["notification_type"].as_str().unwrap_or("")) =>
        {
            // Claude has drawn its dialog by now: it tells some seconds on.
            let Ok(screen) = client.capture_viewport(session) else {
                return;
            };
            let shown = excerpt(&screen);
            let shown = if shown.is_empty() {
                "(a dialog)"
            } else {
                &shown
            };
            client.set_waiting_mark(session, Some(shown))
        }
        // Claude runs hooks only past its startup dialogs.
        "SessionStart" => client.confirm_launch(session),
        _ if MOVED_ON.contains(&event) => client.set_waiting_mark(session, None),
        _ => return,
    };
}

/// Whether a launch waits on someone: `age` since it began, its backend not
/// having confirmed it started.
fn launch_waits(backend: &dyn Backend, screen: &str, age: Duration, timeout: Duration) -> bool {
    // A dialog OMAR answers itself is no one else's to answer.
    age >= timeout && backend.startup_gate(screen).is_none()
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

struct Seen {
    /// What the session shows: the bottom of its screen, as `excerpt` cuts
    /// it, or the mark its backend left.
    shown: String,
    /// Since when `shown` has not changed.
    still_since: Instant,
    /// Since when the launch has looked stuck, while it does.
    waiting_since: Option<Instant>,
    blocked: bool,
}

impl Seen {
    fn new(shown: String, now: Instant) -> Self {
        Self {
            shown,
            still_since: now,
            waiting_since: None,
            blocked: false,
        }
    }
}

/// Watches backend sessions for a prompt nobody is answering.
pub struct PromptWatch {
    settle: Duration,
    launch_timeout: Duration,
    seen: HashMap<String, Seen>,
    /// The backend's launch signal, apart so a test can stand in for one.
    pub(crate) launch_confirmed: fn(&dyn Backend, &Target<'_>) -> Option<bool>,
}

impl Default for PromptWatch {
    fn default() -> Self {
        Self::new(PROMPT_SETTLE, LAUNCH_TIMEOUT)
    }
}

impl PromptWatch {
    pub fn new(settle: Duration, launch_timeout: Duration) -> Self {
        Self {
            settle,
            launch_timeout,
            seen: HashMap::new(),
            launch_confirmed: |backend, target| backend.launch_confirmed(target),
        }
    }

    /// One look at a launching session. `waiting` says whether it looks
    /// stuck; it counts once it has for the settle time and the bottom of
    /// the screen, where a dialog and any progress line are, has not changed
    /// for as long. A blocked session clears once it no longer looks stuck.
    pub fn observe(
        &mut self,
        session: &str,
        screen: &str,
        waiting: bool,
        now: Instant,
    ) -> Option<Change> {
        let shown = excerpt(screen);
        let seen = self
            .seen
            .entry(session.to_owned())
            .or_insert_with(|| Seen::new(shown.clone(), now));
        let moved = seen.shown != shown;
        if moved {
            seen.shown = shown.clone();
            seen.still_since = now;
        }
        if !waiting {
            seen.waiting_since = None;
            return std::mem::take(&mut seen.blocked).then_some(Change::Cleared);
        }
        let since = *seen.waiting_since.get_or_insert(now);
        if seen.blocked {
            return moved.then_some(Change::Updated(shown));
        }
        let settled = |t: Instant| now.saturating_duration_since(t) >= self.settle;
        if settled(since) && settled(seen.still_since) {
            seen.blocked = true;
            return Some(Change::Blocked(shown));
        }
        None
    }

    /// One look at a started session: `mark`, what its backend's hook said
    /// it waits on its user at. Claude tells some seconds after its dialog
    /// shows, so a mark counts at once.
    pub fn observe_mark(
        &mut self,
        session: &str,
        mark: Option<&str>,
        now: Instant,
    ) -> Option<Change> {
        let seen = self
            .seen
            .entry(session.to_owned())
            .or_insert_with(|| Seen::new(String::new(), now));
        seen.waiting_since = None;
        let Some(mark) = mark else {
            return std::mem::take(&mut seen.blocked).then_some(Change::Cleared);
        };
        let moved = seen.shown != mark;
        seen.shown = mark.to_owned();
        if !std::mem::replace(&mut seen.blocked, true) {
            return Some(Change::Blocked(mark.to_owned()));
        }
        moved.then(|| Change::Updated(mark.to_owned()))
    }

    /// Look at every backend session whose name starts with `prefix`,
    /// recording each change on the session for other processes to read.
    /// Returns each session that became blocked or clear, and whether this
    /// call is what changed its record: more than one OMAR process watches
    /// the same panes (the runtime and an MCP server's fallback loop), and
    /// only one of them should tell anyone. An updated excerpt is only
    /// recorded.
    pub fn scan(&mut self, client: &TmuxClient, prefix: &str) -> Vec<(String, Change, bool)> {
        let Ok(sessions) = client.list_sessions() else {
            return Vec::new();
        };
        let now = Instant::now();
        let mut live = HashSet::new();
        let mut changes = Vec::new();
        for session in sessions.iter().filter(|s| s.name.starts_with(prefix)) {
            // Only a backend's own terminal can hold its prompt; a plain
            // shell or a test double is not watched.
            let Some(backend) = client
                .session_backend(&session.name)
                .and_then(|name| crate::backend::by_name(&name))
            else {
                continue;
            };
            let Ok(screen) = client.capture_viewport(&session.name) else {
                continue;
            };
            live.insert(session.name.clone());
            let launching = client.launch_since(&session.name).filter(|_| {
                let stamp = client.session_delivery(&session.name);
                let target = Target {
                    name: &session.name,
                    pane_pid: session.pane_pid,
                    stamp: stamp.as_deref(),
                };
                // The banner only for a backend with nothing better.
                let started = (self.launch_confirmed)(backend, &target)
                    .unwrap_or_else(|| backend.startup_finished(&screen, session.pane_pid));
                if started {
                    let _ = client.confirm_launch(&session.name);
                }
                !started
            });
            // A record left by an earlier process: this one clears it, and
            // does not report it again.
            if !self.seen.contains_key(&session.name) {
                if let Some(recorded) = client.blocked_on_prompt(&session.name) {
                    let mut seen = Seen::new(recorded, now);
                    seen.waiting_since = Some(now);
                    seen.blocked = true;
                    self.seen.insert(session.name.clone(), seen);
                }
            }
            let change = match launching {
                Some(since) => {
                    let age = Duration::from_secs(unix_now().saturating_sub(since));
                    let waits = launch_waits(backend, &screen, age, self.launch_timeout);
                    self.observe(&session.name, &screen, waits, now)
                }
                None => {
                    let mark = client.waiting_mark(&session.name);
                    self.observe_mark(&session.name, mark.as_deref(), now)
                }
            };
            let Some(change) = change else {
                continue;
            };
            let recorded = client.blocked_on_prompt(&session.name);
            let (write, first) = match &change {
                Change::Blocked(text) => (Some(text.as_str()), recorded.is_none()),
                Change::Updated(text) => (Some(text.as_str()), false),
                Change::Cleared => (None, recorded.is_some()),
            };
            if client.set_blocked_on_prompt(&session.name, write).is_ok()
                && !matches!(change, Change::Updated(_))
            {
                changes.push((session.name.clone(), change, first));
            }
        }
        self.seen.retain(|name, _| live.contains(name));
        changes
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from Claude Code when a project's CLAUDE.md imports a file
    /// outside the workspace. OMAR has no startup gate for it.
    const CLAUDE_EXTERNAL_IMPORTS: &str = "\
╭──────────────────────────────────────────────────────────────────╮
│                                                                  │
│ Allow external CLAUDE.md file imports?                           │
│                                                                  │
│ This project's CLAUDE.md imports files outside the current       │
│ working directory. Never allow this for third-party repositories.│
│                                                                  │
│ External imports:                                                │
│   /home/alice/shared/AGENTS.md                                   │
│                                                                  │
│ ❯ 1. Yes, allow external imports                                 │
│   2. No, disable external imports                                │
│                                                                  │
╰──────────────────────────────────────────────────────────────────╯
   Enter to confirm · Esc to exit
";

    const CLAUDE_LOGIN: &str = "\
 Claude Code can be used with your Claude subscription or billed based on API usage through your Console account.

 Select login method:

 ❯ 1. Claude account with subscription · Pro, Max, Team, or Enterprise

   2. Anthropic Console account · API usage billing

   3. 3rd-party platform · Amazon Bedrock, Microsoft Foundry, or Vertex AI
";

    const CODEX_APPROVAL: &str = "\
• Running cargo test

  Would you like to run the following command?

  $ rm -rf target

› 1. Yes, proceed (y)
  2. Yes, and don't ask again for this command (p)
  3. No, and tell Codex what to do differently (esc)

  Press enter to confirm or esc to cancel
";

    /// Claude Code 2.1.353's first run (a fresh HOME). No startup gate
    /// knows it, and it carries both of Claude's readiness markers.
    const ONBOARDING_THEME: &str = "\
Welcome to Claude Code v2.1.353

 Let's get started.

 Choose the text style that looks best with your terminal
 To change this later, run /theme

 ❯ ✔ Auto (match terminal)
     Dark mode
     Light mode
     Dark mode (colorblind-friendly)
     Light mode (colorblind-friendly)
     Dark mode (ANSI colors only)
     Light mode (ANSI colors only)

 ╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌
  1  function greet() {
  2 -  console.log(\"Hello, World!\");
  2 +  console.log(\"Hello, Claude!\");
  3  }
 ╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌╌
 ↑/↓ to navigate · enter to continue · ctrl+t to disable highlighting
";

    /// The ready composer, with a draft and a numbered list in the reply.
    const CLAUDE_IDLE: &str = "\
⏺ Here is the plan:
  1. Read the module
  2. Write the test

────────────────────────────────────────────────────────────────────
❯ 1. go ahead
────────────────────────────────────────────────────────────────────
  ⏵⏵ bypass permissions on (shift+tab to cycle)
";

    const CODEX_IDLE: &str = "\
╭───────────────────────────────────────────╮
│ >_ OpenAI Codex (v0.40.0)                 │
╰───────────────────────────────────────────╯

› Explain this codebase

  ⏎ send   ⌃J newline   ⌃T transcript   ⌃C quit
";

    /// Claude Code 2.1.353's trust dialog, captured from a real launch.
    const CLAUDE_TRUST_2_1_353: &str = "\
────────────────────────────────────────────────────────────────────
 Trust this folder?

 /tmp/w

 Files here can run code without asking. Learn more

 ❯ No, exit
   Yes, I trust this folder

 enter to confirm · esc to cancel
";

    /// Claude Code 2.1.353, ready: its composer holds a no-break space.
    const CLAUDE_READY_2_1_353: &str = "\
 ▐▛███▜▌   Claude Code v2.1.353
▝▜█████▛▘  Opus 5.5 · Claude Max
  ▘▘ ▝▝    /tmp/w
────────────────────────────────────────────────────────────────────
❯\u{a0}
────────────────────────────────────────────────────────────────────
  ⏵⏵ bypass permissions on (shift+tab to cycle)
";

    /// Claude Code 2.1.353, idle after a reply that quotes a key hint, with
    /// a suggestion ghosted in its composer: reported as a prompt in the
    /// field. A 148-column pane, the reply wrapped where Claude wrapped it.
    const CLAUDE_IDLE_HINT_IN_REPLY: &str = "\
● I've started three workers in parallel, one for each of your requests. #603 (the OpenCode driver) has merged since my last update. No PRs or
  results yet.

  1. claude-min-314 raises Claude's minimum supported version to 2.1.314 (option a).
    - It opens a small PR to main that raises the minimum and moves CI's oldest Claude test from 2.1.274 to 2.1.314. Users on older Claude will get
      OMAR's \"older than supported\" error instead of a silent hang.
    - It spends up to 30 minutes looking for why 2.1.312 and older hang, and writes up what it finds. It won't try to make old versions work.
    - The evidence will be a real run that fails on 2.1.312 and passes on 2.1.314.
    - It then updates #584 to match: the version log records 2.1.314 as compatible and 2.1.274 and 2.1.310 as incompatible. That should clear
      #584's one red check.
  2. esc-interrupt reworks #597 to behave like Claude.
    - The Stop waiting and Inspect terminal buttons go away; the message box already has its own terminal button.
    - Pressing Esc while the assistant is thinking stops the wait and interrupts the assistant's turn, so it doesn't keep working and reply later.
      The thinking line becomes a red \"Interrupted\" that stays in the conversation.
    - Each backend uses its own interrupt: Escape for Claude, Codex's built-in interrupt for Codex. Where a backend has no safe interrupt, Esc only
      stops the wait, and the PR will say which backends that applies to.
    - Esc does nothing while you're typing with an input method like pinyin, while a quote popover is open (Esc closes it), or when nothing is
      waiting.
    - The signed-out detection and #590's \"Attach to answer\" stay as they are.
    - Touch devices get some way to interrupt without a keyboard, such as a clickable \"Esc to interrupt\" hint on the indicator.
  3. resolve-conflicts-3 fixes conflicts on your open PRs.
    - #599 (Pi driver) and #600 (Codex driver) now conflict with #603. Both will reuse #603's shared code instead of duplicating it.
    - #595 (the \"OMAR agent\" rename) conflicts again. The rename will also cover any new \"EA\" wording.
    - #588 and #584 are mergeable right now, and the worker will check them again at the end.

  I'll report each one with its PR links and CI results as it finishes.

✻ Sautéed for 1m 21s · done 5:40 AM

────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
❯ turn on require branches up to date before merging
────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────────
  ⏵⏵ bypass permissions on (shift+tab to cycle)
";

    /// Idle Claude after a short reply: a `●` bullet over a numbered list,
    /// key hints mid-text, and a question ending in `(y/n)` right above the
    /// composer.
    const CLAUDE_IDLE_SHORT_REPLY: &str = "\
● 1. Press Enter to confirm the merge.
  2. Esc to cancel it.
  › Selected: the first one
  Shall I go ahead? (y/n)

────────────────────────────────────────────────────────────────────
❯\u{a0}
────────────────────────────────────────────────────────────────────
  ⏵⏵ bypass permissions on (shift+tab to cycle)
";

    /// Idle Codex: an earlier message, then a reply quoting key hints and a
    /// `(y/n)` and ending on one, with a draft in the composer.
    const CODEX_IDLE_HINT_IN_REPLY: &str = "\
› 1. fix the login
  2. then run the tests

• The installer asks \"Continue? (y/n)\" mid-run; I answered it.
  > Note: the old dialog said Enter to confirm · Esc to cancel.
  1. Fixed the login
  2. Ran the tests
  Press enter to confirm the deploy when ready (y/n)

› press enter to deploy

  ⏎ send   ⌃J newline   ⌃T transcript   ⌃C quit
";

    /// Claude Code busy on a long turn: its own footer offers "esc to
    /// interrupt", and a running tool its background hint. Reported as a
    /// prompt in the field.
    const CLAUDE_BUSY: &str = "\
● Bash(cargo test --workspace)
  ⎿  Running… (ctrl+b twice to run in background)

✻ Skedaddling… (9m 22s · ↓ 12.3k tokens)
  ⎿  Tip: Press Esc twice to rewind the conversation

────────────────────────────────────────────────────────────────────
❯\u{a0}
────────────────────────────────────────────────────────────────────
  ⏵⏵ bypass permissions on (shift+tab to cycle) · PR #597 · esc to interrupt
";

    /// Busy Claude holding a queued message, shown as a `❯` block over the
    /// spinner. Reported as a prompt in the field.
    const CLAUDE_BUSY_QUEUED: &str = "\
● Reading src/tmux/prompt.rs

❯ FYI: the operator says the dialog detector flags idle panes; press Enter
  to confirm nothing, just keep going and
  check the footer too.

✽ Imagining… (13m 23s · ↑ 4.1k tokens)

────────────────────────────────────────────────────────────────────
❯\u{a0}
────────────────────────────────────────────────────────────────────
  ⏵⏵ bypass permissions on (shift+tab to cycle) · esc to interrupt
";

    /// Claude Code asking for a tool's permission mid-turn, in the
    /// composer's place.
    const CLAUDE_PERMISSION: &str = "\
● Bash(rm -rf target)
────────────────────────────────────────────────────────────────────
 Bash command

   rm -rf target
   Remove build output

 Do you want to proceed?
 ❯ 1. Yes
   2. Yes, and don't ask again for rm commands in /tmp/w
   3. No, and tell Claude what to do differently (esc)

 Esc to cancel · Tab to amend
";

    /// Every screen above, dialog or not.
    const SCREENS: [&str; 16] = [
        CLAUDE_EXTERNAL_IMPORTS,
        CLAUDE_LOGIN,
        CODEX_APPROVAL,
        ONBOARDING_THEME,
        CLAUDE_IDLE,
        CODEX_IDLE,
        CLAUDE_TRUST_2_1_353,
        CLAUDE_READY_2_1_353,
        CLAUDE_IDLE_HINT_IN_REPLY,
        CLAUDE_IDLE_SHORT_REPLY,
        CODEX_IDLE_HINT_IN_REPLY,
        CLAUDE_BUSY,
        CLAUDE_BUSY_QUEUED,
        CLAUDE_PERMISSION,
        "",
        "❯ \n",
    ];

    fn claude() -> &'static dyn Backend {
        crate::backend::of(crate::backend::Kind::Claude)
    }

    /// Reported as prompts in the field (#604) when the screen was read for
    /// a dialog. Started, a backend waits on nobody until its hook says so,
    /// whatever its screen shows; and once it does, whatever it shows.
    #[test]
    fn a_started_backend_waits_only_when_its_hook_says_so() {
        let mut watch = PromptWatch::new(Duration::from_secs(8), LAUNCH_TIMEOUT);
        let start = Instant::now();
        for (index, _screen) in SCREENS.iter().enumerate() {
            for second in [0, 10, 60, 600] {
                let at = start + Duration::from_secs(second);
                assert_eq!(watch.observe_mark(&index.to_string(), None, at), None);
            }
        }
        for screen in SCREENS {
            let mark = excerpt(screen);
            assert_eq!(
                watch.observe_mark(screen, Some(&mark), start),
                Some(Change::Blocked(mark))
            );
        }
    }

    #[test]
    fn a_mark_blocks_at_once_and_clears_when_it_goes() {
        let mut watch = PromptWatch::new(Duration::from_secs(8), LAUNCH_TIMEOUT);
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let mark = excerpt(CLAUDE_PERMISSION);
        // Claude told some seconds after its dialog showed: no settle.
        assert_eq!(
            watch.observe_mark("a", Some(&mark), at(0)),
            Some(Change::Blocked(mark.clone()))
        );
        // Reported once, however long it stays.
        assert_eq!(watch.observe_mark("a", Some(&mark), at(600)), None);
        // Asked again with another dialog before the first cleared.
        let asked = excerpt(CLAUDE_EXTERNAL_IMPORTS);
        assert_eq!(
            watch.observe_mark("a", Some(&asked), at(601)),
            Some(Change::Updated(asked.clone()))
        );
        assert_eq!(
            watch.observe_mark("a", None, at(602)),
            Some(Change::Cleared)
        );
        assert_eq!(watch.observe_mark("a", None, at(603)), None);
    }

    #[test]
    fn an_unconfirmed_launch_waits_on_someone_after_the_timeout() {
        let claude = claude();
        let codex = crate::backend::of(crate::backend::Kind::Codex);
        let at = Duration::from_secs;
        let waits = |backend, screen, age| launch_waits(backend, screen, age, LAUNCH_TIMEOUT);
        // A dialog OMAR has no gate for, or any other screen: a slow start
        // first, then stuck. Nothing about it is recognized.
        for screen in [
            CLAUDE_EXTERNAL_IMPORTS,
            CLAUDE_LOGIN,
            "Press any key to begin",
        ] {
            assert!(!waits(claude, screen, at(29)), "{screen}");
            assert!(waits(claude, screen, at(30)), "{screen}");
        }
        // First run: Claude's banner, yet Claude has not started.
        assert!(waits(claude, ONBOARDING_THEME, at(30)));
        // A gate OMAR answers itself, however long it shows.
        assert!(!waits(claude, CLAUDE_TRUST_2_1_353, at(300)));
        assert!(!waits(
            claude,
            "Claude Code running in Bypass Permissions mode\n❯",
            at(300)
        ));
        let update = "Update available! 1.0 -> 2.0\n› 1. Update now\n  2. Skip\n  3. Skip until next version\nPress enter to continue";
        assert!(codex.startup_gate(update).is_some());
        assert!(!waits(codex, update, at(300)));
    }

    #[test]
    fn an_excerpt_keeps_the_bottom_of_the_screen() {
        let text = excerpt(CLAUDE_EXTERNAL_IMPORTS);
        assert!(text.ends_with("Enter to confirm · Esc to exit"), "{text}");
        assert!(text.contains("❯ 1. Yes, allow external imports"));
        assert!(text.lines().count() <= EXCERPT_LINES);
        assert!(
            !text.contains("╭") && !text.contains("╰"),
            "frames are cut: {text}"
        );
        assert!(text.lines().all(|l| !l.trim().is_empty()), "{text}");
        assert_eq!(excerpt("\n\n  ❯ Yes\n\n    No\n\n\n"), "  ❯ Yes\n    No");
        assert_eq!(
            excerpt(CLAUDE_TRUST_2_1_353),
            " Trust this folder?\n /tmp/w\n Files here can run code without asking. Learn more\n \
             ❯ No, exit\n   Yes, I trust this folder\n enter to confirm · esc to cancel"
        );
        let wide = excerpt(&format!("{}\n❯ 1. Yes", "x".repeat(5000)));
        assert!(wide.starts_with('…') && wide.ends_with("❯ 1. Yes"));
        assert_eq!(wide.chars().count(), EXCERPT_CHARS + 1);
    }

    #[test]
    fn a_stuck_launch_blocks_once_settled_and_clears_when_it_moves_on() {
        let mut watch = PromptWatch::new(Duration::from_secs(8), LAUNCH_TIMEOUT);
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        let dialog = CLAUDE_EXTERNAL_IMPORTS;
        assert_eq!(watch.observe("a", dialog, true, at(0)), None);
        assert_eq!(watch.observe("a", dialog, true, at(7)), None);
        assert_eq!(
            watch.observe("a", dialog, true, at(8)),
            Some(Change::Blocked(excerpt(dialog)))
        );
        // Reported once.
        assert_eq!(watch.observe("a", dialog, true, at(30)), None);
        // The operator moves the cursor: still waiting, nothing new to say.
        let moved = dialog.replace("❯ 1.", "  1.").replace("  2.", "❯ 2.");
        assert_eq!(
            watch.observe("a", &moved, true, at(31)),
            Some(Change::Updated(excerpt(&moved)))
        );
        // Answered: the backend confirms its launch.
        assert_eq!(
            watch.observe("a", CLAUDE_IDLE, false, at(32)),
            Some(Change::Cleared)
        );
        assert_eq!(watch.observe("a", CLAUDE_IDLE, false, at(60)), None);
        // A wait answered before it settles is never reported.
        assert_eq!(watch.observe("b", dialog, true, at(0)), None);
        assert_eq!(watch.observe("b", CLAUDE_IDLE, false, at(5)), None);
        assert_eq!(watch.observe("b", dialog, true, at(6)), None);
        assert_eq!(watch.observe("b", dialog, true, at(13)), None);
    }

    #[test]
    fn a_stuck_launch_under_an_animated_banner_still_blocks() {
        let mut watch = PromptWatch::new(Duration::from_secs(8), LAUNCH_TIMEOUT);
        let start = Instant::now();
        let mut blocked = None;
        for second in 0..10 {
            // Art twinkles well above the bottom of the screen.
            let stars = if second % 2 == 0 {
                "*   ░░"
            } else {
                " *  ░░"
            };
            let screen = format!("{stars}\n{}{ONBOARDING_THEME}", "\n".repeat(20));
            let at = start + Duration::from_secs(second);
            blocked = blocked.or(watch.observe("first-run", &screen, true, at));
        }
        let Some(Change::Blocked(text)) = blocked else {
            panic!("{blocked:?}")
        };
        assert!(text.contains("❯ ✔ Auto (match terminal)"), "{text}");
        assert!(!text.contains('*'), "{text}");
    }

    #[test]
    fn a_launch_still_moving_never_blocks() {
        let mut watch = PromptWatch::new(Duration::from_secs(8), LAUNCH_TIMEOUT);
        let start = Instant::now();
        for second in 0..60 {
            // A launch that keeps repainting its bottom line is busy, not
            // waiting.
            let screen = format!("Loading MCP servers\n⠋ {second}");
            let at = start + Duration::from_secs(second);
            assert_eq!(watch.observe("busy", &screen, true, at), None);
        }
    }
}
