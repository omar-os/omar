//! A tool call as the pane shows it: `› Bash echo hi (Print hi)` when it
//! starts, `  ✓ 12ms` or `  ✗ 1.4s <first line of the error>` when it ends.
//! Every driver parses its own events into a name, an input and an outcome;
//! the wording, truncation and redaction are shared here.

use std::collections::HashMap;
use std::sync::LazyLock;
use std::time::{Duration, Instant};

use regex::Regex;
use serde_json::{json, Value};

use crate::trace::ProviderTurn;

/// Longest input or error shown, in characters.
const WIDTH: usize = 120;

/// The argument that says what a call does, on one redacted line: a shell
/// command (its description in parentheses), a search query, a URL, a file
/// path, or else the first string argument. Empty when there is none.
pub(crate) fn summary(name: &str, input: &Value) -> String {
    let field = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| input[*key].as_str().filter(|text| !text.is_empty()))
            .map(str::to_owned)
    };
    let known = match name.to_ascii_lowercase().as_str() {
        "bash" | "shell" | "commandexecution" => {
            field(&["command"]).map(|command| match field(&["description"]) {
                Some(why) => format!("{command} ({why})"),
                None => command,
            })
        }
        "websearch" | "web_search" => field(&["query"]),
        "webfetch" | "web_fetch" => field(&["url"]),
        "read" | "edit" | "write" | "multiedit" => field(&["file_path", "filePath", "path"]),
        _ => None,
    };
    let text = known.or_else(|| {
        input
            .as_object()?
            .values()
            .find_map(|value| value.as_str().filter(|text| !text.is_empty()))
            .map(str::to_owned)
    });
    line(&text.unwrap_or_default())
}

/// The text of a tool result: a string, or the text blocks of a content list.
pub(crate) fn text_of(content: &Value) -> String {
    match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| block["text"].as_str().or(block.as_str()))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// The first non-empty line of an error, ready to show.
pub(crate) fn first_line(error: &str) -> String {
    line(error.lines().find(|l| !l.trim().is_empty()).unwrap_or(""))
}

/// `text` on one line, redacted, cut to `WIDTH` characters.
fn line(text: &str) -> String {
    let flat = redact(&text.split_whitespace().collect::<Vec<_>>().join(" "));
    if flat.chars().count() <= WIDTH {
        return flat;
    }
    let mut cut: String = flat.chars().take(WIDTH - 1).collect();
    cut.push('…');
    cut
}

/// `text` with what looks like a credential replaced by `***`: a bearer or
/// basic credential, the value of a `token`/`key`/`secret`/`password` field,
/// assignment, header or flag, and well-known key shapes.
pub(crate) fn redact(text: &str) -> String {
    static RULES: LazyLock<[(Regex, &str); 4]> = LazyLock::new(|| {
        let rule = |pattern: &str| Regex::new(pattern).expect("redaction pattern");
        [
            (rule(r"(?i)\b(bearer|basic)\s+[^\s'\x22]+"), "$1 ***"),
            (
                rule(
                    r"(?i)([\w-]*(?:token|key|secret|passw(?:or)?d)[\w-]*['\x22]?\s*[:=]\s*['\x22]?)[^\s'\x22&,;)]+",
                ),
                "$1***",
            ),
            (
                rule(r"(?i)(--?[\w-]*(?:token|key|secret|passw(?:or)?d)[\w-]*\s+)[^\s-]\S*"),
                "$1***",
            ),
            (
                rule(r"\b(?:sk-[\w-]{8,}|gh[pousr]_\w{20,}|xox[abpr]-[\w-]{10,}|AKIA[0-9A-Z]{16})"),
                "***",
            ),
        ]
    });
    RULES.iter().fold(text.to_owned(), |text, (pattern, with)| {
        pattern.replace_all(&text, *with).into_owned()
    })
}

/// `12ms`, `1.4s` or `2m05s`.
fn took(elapsed: Duration) -> String {
    let ms = elapsed.as_millis();
    match ms {
        0..1000 => format!("{ms}ms"),
        1000..60_000 => format!("{:.1}s", elapsed.as_secs_f64()),
        _ => format!("{}m{:02}s", ms / 60_000, ms / 1000 % 60),
    }
}

/// The start line of a call.
pub(crate) fn started(name: &str, input: &str) -> String {
    if input.is_empty() {
        format!("› {name}")
    } else {
        format!("› {name} {input}")
    }
}

/// The end line of a call: `Err` holds the error's first line, maybe empty.
pub(crate) fn finished(elapsed: Option<Duration>, outcome: &Result<(), String>) -> String {
    let took = elapsed.map(took).unwrap_or_default();
    let line = match outcome {
        Ok(()) => format!("  ✓ {took}"),
        Err(error) => format!("  ✗ {took} {error}"),
    };
    line.trim_end().to_owned()
}

/// The calls of one turn: each printed once when it starts and once when it
/// ends, and traced with its input and status.
#[derive(Default)]
pub(crate) struct Calls {
    /// When each call started; `None` once it ended.
    started: HashMap<String, Option<Instant>>,
}

impl Calls {
    pub(crate) fn start(
        &mut self,
        id: &str,
        name: &str,
        input: &str,
        trace: Option<&mut ProviderTurn>,
    ) {
        if self.started.contains_key(id) {
            return;
        }
        self.started.insert(id.to_owned(), Some(Instant::now()));
        println!("{}", started(name, input));
        if let Some(turn) = trace {
            turn.tool(&json!(id), name, "in_progress");
            turn.tool_input(&json!(id), input);
        }
    }

    pub(crate) fn end(
        &mut self,
        id: &str,
        name: &str,
        outcome: Result<(), String>,
        trace: Option<&mut ProviderTurn>,
    ) {
        // An end seen twice, or before its start, prints nothing.
        if let Some(Some(at)) = self.started.insert(id.to_owned(), None) {
            println!("{}", finished(Some(at.elapsed()), &outcome));
        }
        if let Some(turn) = trace {
            let status = if outcome.is_ok() {
                "completed"
            } else {
                "failed"
            };
            turn.tool(&json!(id), name, status);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_tool_shows_its_key_argument() {
        let bash = json!({"command": "cargo test", "description": "Run tests"});
        assert_eq!(summary("Bash", &bash), "cargo test (Run tests)");
        assert_eq!(summary("bash", &json!({"command": "ls"})), "ls");
        assert_eq!(
            summary(
                "WebSearch",
                &json!({"query": "rust 1.89", "allowed_domains": []})
            ),
            "rust 1.89"
        );
        assert_eq!(
            summary(
                "WebFetch",
                &json!({"prompt": "summarize", "url": "https://omar.example.com"})
            ),
            "https://omar.example.com"
        );
        for tool in ["Read", "Edit", "Write"] {
            let input = json!({"old_string": "a", "file_path": "/w/src/main.rs"});
            assert_eq!(summary(tool, &input), "/w/src/main.rs");
        }
        assert_eq!(summary("read", &json!({"filePath": "a.rs"})), "a.rs");
        assert_eq!(
            summary("Grep", &json!({"n": 3, "pattern": "fn main"})),
            "fn main"
        );
        assert_eq!(summary("TodoWrite", &json!({"todos": []})), "");
        assert_eq!(summary("tool", &Value::Null), "");
    }

    #[test]
    fn a_summary_is_one_line_of_at_most_120_characters() {
        let long = format!("echo {}\necho done", "x".repeat(200));
        let shown = summary("Bash", &json!({ "command": long }));
        assert!(!shown.contains('\n'));
        assert_eq!(shown.chars().count(), 120);
        assert!(shown.ends_with('…'));
    }

    #[test]
    fn likely_secrets_are_redacted() {
        let cases = [
            (
                "curl -H 'Authorization: Bearer abc.def-123' https://api.example.com",
                "curl -H 'Authorization: Bearer ***' https://api.example.com",
            ),
            (
                "GITHUB_TOKEN=ghx123 gh pr list",
                "GITHUB_TOKEN=*** gh pr list",
            ),
            (
                "mysql --password hunter2 -u alice",
                "mysql --password *** -u alice",
            ),
            ("login --api-key=abc123 now", "login --api-key=*** now"),
            (
                "https://x.example.com/?api_key=abc&q=1",
                "https://x.example.com/?api_key=***&q=1",
            ),
            (
                r#"{"client_secret": "s3cr3t"}"#,
                r#"{"client_secret": "***"}"#,
            ),
            ("export OPENAI=sk-proj-abcdef123456", "export OPENAI=***"),
            ("git push ghp_abcdefghijklmnopqrstuvwxyz", "git push ***"),
            ("cargo test --lib keyboard", "cargo test --lib keyboard"),
        ];
        for (raw, shown) in cases {
            assert_eq!(redact(raw), shown, "{raw}");
        }
        assert_eq!(
            summary(
                "Bash",
                &json!({"command": "echo $X", "description": "token=abc"})
            ),
            "echo $X (token=***)"
        );
    }

    #[test]
    fn the_end_line_shows_the_outcome_and_how_long_it_took() {
        let ms = Duration::from_millis;
        assert_eq!(finished(Some(ms(12)), &Ok(())), "  ✓ 12ms");
        assert_eq!(
            finished(Some(ms(1430)), &Err(first_line("\nexit 1\nmore"))),
            "  ✗ 1.4s exit 1"
        );
        assert_eq!(
            finished(Some(ms(125_000)), &Err(String::new())),
            "  ✗ 2m05s"
        );
        assert_eq!(started("Bash", ""), "› Bash");
        assert_eq!(started("Bash", "ls"), "› Bash ls");
    }
}
