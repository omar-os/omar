//! Agents waiting on a terminal prompt OMAR cannot answer.
//!
//! A TUI backend can stop on a dialog OMAR does not recognize: a trust,
//! login, update or onboarding screen at launch, or an approval mid-turn.
//! Nothing then moves until a person answers it. [`PromptWatch`] notices a
//! pane that has sat still on such a screen and records it on the session
//! (`@omar_blocked_prompt`), where every OMAR process can read it; it clears
//! the record once the pane moves on.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use super::TmuxClient;

/// How long a pane must sit unchanged on a prompt before it counts as one.
/// Long enough that a dialog OMAR answers itself, or a slow repaint, is
/// never reported; short enough that an operator learns of it promptly.
pub const PROMPT_SETTLE: Duration = Duration::from_secs(8);

/// Most lines of the screen kept to show what the prompt asks.
const EXCERPT_LINES: usize = 14;
/// Most characters kept, so a wide screen cannot bloat every status reply.
const EXCERPT_CHARS: usize = 1200;
/// A dialog is drawn at the bottom of the screen; the transcript above it
/// is not read for one.
const DIALOG_LINES: usize = 20;

/// What changed for a session at one observation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    /// The pane has sat on a prompt for [`PROMPT_SETTLE`]: its excerpt.
    Blocked(String),
    /// Still on a prompt, but it changed, e.g. the selection moved.
    Updated(String),
    /// The pane moved past the prompt.
    Cleared,
}

/// One line with the frame of a box or dialog removed.
fn content(line: &str) -> &str {
    line.trim()
        .trim_matches(|c: char| matches!(c, '│' | '┃' | '║' | '|'))
        .trim()
}

/// The option a selection cursor points at: `❯ Yes`, `› 1. Update now`.
fn selected_option(line: &str) -> Option<&str> {
    let rest = content(line)
        .strip_prefix(['❯', '›', '>', '→', '▸', '▶', '●', '◉'])?
        .trim_start();
    (!rest.is_empty()).then_some(rest)
}

/// The number of a numbered option: `1. Yes`, `2) No`.
fn option_number(text: &str) -> Option<u32> {
    let digits: String = text.chars().take_while(char::is_ascii_digit).collect();
    let after = text[digits.len()..].chars().next()?;
    ((after == '.' || after == ')') && text[digits.len() + 1..].starts_with(' '))
        .then(|| digits.parse().ok())
        .flatten()
}

/// A key hint under a dialog: `Enter to confirm · Esc to cancel`.
fn key_hint(line: &str) -> bool {
    let line = line.to_lowercase();
    [
        "enter to ",
        "esc to ",
        "press enter",
        "to confirm",
        "to select",
        "to navigate",
        "enter continue",
        "esc skip",
    ]
    .iter()
    .any(|hint| line.contains(hint))
}

/// A yes/no question awaiting its answer: `Continue? (y/n)`.
fn yes_no(line: &str) -> bool {
    let line = content(line).to_lowercase();
    ["(y/n)", "[y/n]", "(yes/no)", "[yes/no]"]
        .iter()
        .any(|ask| line.ends_with(ask) || line.ends_with(&format!("{ask}:")))
}

/// Whether the bottom of a screen is an interactive dialog: a numbered
/// choice with its cursor, a cursor over options with a key hint, or a yes/no
/// question. Backend-agnostic: it reads only the conventions TUIs share, so
/// it needs no knowledge of the particular dialog. A composer alone (`❯ `,
/// even with a draft in it) is not a dialog.
pub fn looks_like_dialog(screen: &str) -> bool {
    let lines: Vec<&str> = screen.lines().filter(|l| !content(l).is_empty()).collect();
    let lines = &lines[lines.len().saturating_sub(DIALOG_LINES)..];
    if lines.last().is_some_and(|line| yes_no(line)) {
        return true;
    }
    let hinted = lines.iter().any(|line| key_hint(line));
    lines.iter().enumerate().any(|(index, line)| {
        let Some(selected) = selected_option(line) else {
            return false;
        };
        let neighbours = [index.checked_sub(1), Some(index + 1)]
            .into_iter()
            .flatten()
            .filter_map(|i| lines.get(i))
            .map(|l| content(l));
        if let Some(number) = option_number(selected) {
            // `❯ 1. Yes` next to `2. No`: a numbered choice needs no hint.
            return neighbours
                .filter_map(option_number)
                .any(|n| n == number + 1 || n + 1 == number);
        }
        // `❯ No, exit` over `  Yes, I trust this folder`: a plain list needs
        // its hint, or a composer over a status line would pass.
        hinted && neighbours.count() > 0
    })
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

/// Whether a still screen is a prompt only a person can answer. While a
/// launch is unfinished, any screen that is neither a startup dialog OMAR
/// answers nor the ready backend is one, and so is any other dialog: a
/// first-run screen can carry the backend's banner. After it, only a dialog is.
pub fn is_prompt(
    backend: Option<&dyn crate::backend::Backend>,
    screen: &str,
    startup_pending: bool,
    pane_pid: u32,
) -> bool {
    match backend {
        Some(backend) if startup_pending => {
            backend.startup_gate(screen).is_none()
                && (looks_like_dialog(screen) || !backend.startup_finished(screen, pane_pid))
        }
        _ => looks_like_dialog(screen),
    }
}

struct Seen {
    /// The bottom of the screen, as `excerpt` cuts it.
    shown: String,
    since: Instant,
    blocked: bool,
}

/// Watches panes for a prompt nobody is answering.
pub struct PromptWatch {
    settle: Duration,
    seen: HashMap<String, Seen>,
}

impl Default for PromptWatch {
    fn default() -> Self {
        Self::new(PROMPT_SETTLE)
    }
}

impl PromptWatch {
    pub fn new(settle: Duration) -> Self {
        Self {
            settle,
            seen: HashMap::new(),
        }
    }

    /// One look at a session's screen. `prompt` says whether the screen is a
    /// prompt; it only counts once the bottom of the screen, where a dialog
    /// and any progress line are, has not changed for the settle time, so a
    /// dialog under an animated banner still settles. A blocked session
    /// clears when that changes to anything that is not a prompt.
    pub fn observe(
        &mut self,
        session: &str,
        screen: &str,
        prompt: bool,
        now: Instant,
    ) -> Option<Change> {
        let shown = excerpt(screen);
        let seen = self.seen.entry(session.to_owned()).or_insert_with(|| Seen {
            shown: shown.clone(),
            since: now,
            blocked: false,
        });
        if seen.shown != shown {
            seen.shown = shown.clone();
            seen.since = now;
            if seen.blocked {
                if prompt {
                    return Some(Change::Updated(shown));
                }
                seen.blocked = false;
                return Some(Change::Cleared);
            }
            return None;
        }
        if !seen.blocked && prompt && now.saturating_duration_since(seen.since) >= self.settle {
            seen.blocked = true;
            return Some(Change::Blocked(shown));
        }
        if seen.blocked && !prompt {
            // Same screen, but no longer a prompt: the launch finished.
            seen.blocked = false;
            return Some(Change::Cleared);
        }
        None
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
            let Some(backend) = client.session_backend(&session.name) else {
                continue;
            };
            let Ok(screen) = client.capture_viewport(&session.name) else {
                continue;
            };
            live.insert(session.name.clone());
            let backend = crate::backend::by_name(&backend);
            let prompt = is_prompt(
                backend,
                &screen,
                client.startup_pending(&session.name),
                session.pane_pid,
            );
            // A record left by an earlier process: this one clears it, and
            // does not report it again.
            if !self.seen.contains_key(&session.name)
                && client.blocked_on_prompt(&session.name).is_some()
            {
                self.seen.insert(
                    session.name.clone(),
                    Seen {
                        shown: excerpt(&screen),
                        since: now,
                        blocked: true,
                    },
                );
            }
            let Some(change) = self.observe(&session.name, &screen, prompt, now) else {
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

    const SHELL_QUESTION: &str = "\
Installing update 2.0.1
Restart now to finish? (y/n)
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

    #[test]
    fn unknown_dialogs_are_recognized_as_dialogs() {
        for screen in [
            CLAUDE_EXTERNAL_IMPORTS,
            CLAUDE_LOGIN,
            CODEX_APPROVAL,
            ONBOARDING_THEME,
            SHELL_QUESTION,
            CLAUDE_TRUST_2_1_353,
        ] {
            assert!(looks_like_dialog(screen), "missed:\n{screen}");
        }
    }

    #[test]
    fn a_ready_composer_is_not_a_dialog() {
        for screen in [
            CLAUDE_IDLE,
            CLAUDE_READY_2_1_353,
            CODEX_IDLE,
            "",
            "$ ",
            "❯ \n",
        ] {
            assert!(!looks_like_dialog(screen), "false alarm:\n{screen}");
        }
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
    fn a_launch_blocks_on_any_screen_it_cannot_place() {
        let claude = crate::backend::of(crate::backend::Kind::Claude);
        // Unknown to OMAR, and not a dialog shape either.
        assert!(is_prompt(Some(claude), "Press any key to begin", true, 0));
        // A gate OMAR answers itself.
        let trust = "Accessing workspace:\n/tmp/w\n❯ No, exit\n  Yes, I trust this folder\nEnter to confirm · Esc to cancel";
        assert!(!is_prompt(Some(claude), trust, true, 0));
        assert!(!is_prompt(Some(claude), "Claude Code\n❯ ", true, 0));
        // The 2.1.353 trust dialog is answered at launch; left on screen
        // afterwards, nobody answers it.
        assert!(!is_prompt(Some(claude), CLAUDE_TRUST_2_1_353, true, 0));
        assert!(is_prompt(Some(claude), CLAUDE_TRUST_2_1_353, false, 0));
        assert!(!is_prompt(Some(claude), CLAUDE_READY_2_1_353, true, 0));
        // First run: it shows Claude's banner, yet is no ready composer.
        assert!(claude.startup_finished(ONBOARDING_THEME, 0));
        assert!(is_prompt(Some(claude), ONBOARDING_THEME, true, 0));
        // After launch only a dialog counts.
        assert!(!is_prompt(Some(claude), "Press any key to begin", false, 0));
        assert!(is_prompt(Some(claude), CLAUDE_EXTERNAL_IMPORTS, false, 0));
    }

    #[test]
    fn a_prompt_blocks_once_settled_and_clears_when_the_pane_moves_on() {
        let mut watch = PromptWatch::new(Duration::from_secs(8));
        let start = Instant::now();
        let at = |s| start + Duration::from_secs(s);
        assert_eq!(watch.observe("a", CLAUDE_LOGIN, true, at(0)), None);
        assert_eq!(watch.observe("a", CLAUDE_LOGIN, true, at(7)), None);
        assert_eq!(
            watch.observe("a", CLAUDE_LOGIN, true, at(8)),
            Some(Change::Blocked(excerpt(CLAUDE_LOGIN)))
        );
        // Reported once.
        assert_eq!(watch.observe("a", CLAUDE_LOGIN, true, at(30)), None);
        // The operator moves the cursor: still waiting, nothing new to say.
        let moved = CLAUDE_LOGIN
            .replace(" ❯ 1.", "   1.")
            .replace("   2.", " ❯ 2.");
        assert_eq!(
            watch.observe("a", &moved, true, at(31)),
            Some(Change::Updated(excerpt(&moved)))
        );
        assert_eq!(
            watch.observe("a", CLAUDE_IDLE, false, at(32)),
            Some(Change::Cleared)
        );
        assert_eq!(watch.observe("a", CLAUDE_IDLE, false, at(60)), None);
    }

    #[test]
    fn a_dialog_under_an_animated_banner_still_blocks() {
        let mut watch = PromptWatch::new(Duration::from_secs(8));
        let start = Instant::now();
        let claude = crate::backend::of(crate::backend::Kind::Claude);
        let mut blocked = None;
        for second in 0..10 {
            // Art twinkles well above the bottom of the screen.
            let stars = if second % 2 == 0 {
                "*   ░░"
            } else {
                " *  ░░"
            };
            let screen = format!("{stars}\n{}{ONBOARDING_THEME}", "\n".repeat(20));
            assert!(is_prompt(Some(claude), &screen, true, 0));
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
    fn a_working_pane_never_blocks() {
        let mut watch = PromptWatch::new(Duration::from_secs(8));
        let start = Instant::now();
        for second in 0..60 {
            // A dialog that keeps repainting, e.g. a spinner beside it, is
            // still moving, and a still pane that is no prompt is just idle.
            let screen = format!("{CODEX_APPROVAL}\n⠋ {second}");
            let at = start + Duration::from_secs(second);
            assert_eq!(watch.observe("busy", &screen, true, at), None);
            assert_eq!(watch.observe("idle", CODEX_IDLE, false, at), None);
        }
    }
}
