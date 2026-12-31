//! Backend API keys provided by whoever runs this OMAR (an administrator, a
//! deployment), in the daemon's environment. `OMAR_PROVIDED_KEYS` names them,
//! comma-separated: `OMAR_PROVIDED_KEYS=ANTHROPIC_API_KEY,OPENAI_API_KEY`.
//! A name counts only if it is also set, non-empty.
//!
//! Every pane OMAR starts on the host gets them, set explicitly rather than
//! left to the tmux server's environment, which a server from an earlier
//! start would hold without them. Their values are redacted like a run's
//! vault values, and only their names are ever reported.
//!
//! Which wins: a key the pane is given otherwise (a program's `env` grant,
//! or the user's own key from the vault for a workflow agent's backend)
//! takes the provided one's place. That is how the vault already stands
//! against the daemon's environment: what OMAR sets for an agent overrides
//! what it inherits, so the user keeps control of their own runs.

use std::sync::Mutex;

use zeroize::Zeroizing;

/// The variable naming the provided keys.
pub const VAR: &str = "OMAR_PROVIDED_KEYS";

/// The names `list` (an `OMAR_PROVIDED_KEYS` value) gives that `value_of`
/// finds set and non-empty, in order, each once.
fn parse(list: &str, value_of: impl Fn(&str) -> Option<String>) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for name in list.split(',').map(str::trim) {
        let set = value_of(name).is_some_and(|value| !value.trim().is_empty());
        if !name.is_empty() && set && !names.iter().any(|seen| seen == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// The provided keys' names, in the order given.
pub fn names() -> Vec<String> {
    let list = std::env::var(VAR).unwrap_or_default();
    parse(&list, |name| std::env::var(name).ok())
}

/// The provided keys with their values, for a pane's environment. The first
/// call that finds any registers them for redaction, for the life of the
/// process.
pub fn environment() -> Vec<(String, Zeroizing<String>)> {
    let environment: Vec<_> = names()
        .into_iter()
        .filter_map(|name| {
            let value = Zeroizing::new(std::env::var(&name).ok()?);
            Some((name, value))
        })
        .collect();
    // The environment is the daemon's, fixed once it starts: registered once.
    static REDACTED: Mutex<Option<crate::redact::Registration>> = Mutex::new(None);
    let mut redacted = REDACTED.lock().unwrap_or_else(|e| e.into_inner());
    if redacted.is_none() && !environment.is_empty() {
        *redacted = Some(crate::redact::register(
            environment
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_str())),
        ));
    }
    environment
}

/// Register the provided values for redaction, before anything can show
/// what an agent printed.
pub fn init() {
    drop(environment());
}

/// Whose key `var` is, as Mission Control names it; the name itself for one
/// it does not know.
pub fn provider(var: &str) -> &str {
    match var {
        "ANTHROPIC_API_KEY"
        | "ANTHROPIC_AUTH_TOKEN"
        | "ANTHROPIC_OAUTH_TOKEN"
        | "CLAUDE_CODE_OAUTH_TOKEN" => "Anthropic",
        "OPENAI_API_KEY" | "CODEX_API_KEY" => "OpenAI",
        "CURSOR_API_KEY" => "Cursor",
        "GEMINI_API_KEY" => "Gemini",
        "OPENROUTER_API_KEY" => "OpenRouter",
        "XAI_API_KEY" => "xAI",
        "GROQ_API_KEY" => "Groq",
        "MISTRAL_API_KEY" => "Mistral",
        "DEEPSEEK_API_KEY" => "DeepSeek",
        "COPILOT_GITHUB_TOKEN" => "GitHub Copilot",
        other => other,
    }
}

/// The provided keys as the API reports them: names and providers, never
/// values.
pub fn describe() -> serde_json::Value {
    names()
        .iter()
        .map(|var| serde_json::json!({ "var": var, "provider": provider(var) }))
        .collect()
}

/// Of `vars` (a backend's credential variables), the provided ones.
pub fn among(vars: &[&str]) -> Vec<String> {
    names()
        .into_iter()
        .filter(|name| vars.contains(&name.as_str()))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listed_names_that_are_set_count_once_each() {
        let env = |name: &str| match name {
            "ANTHROPIC_API_KEY" => Some("sk-ant-x".to_string()),
            "OPENAI_API_KEY" => Some("sk-openai".to_string()),
            "GEMINI_API_KEY" => Some("  ".to_string()),
            _ => None,
        };
        assert_eq!(
            parse(
                " ANTHROPIC_API_KEY,,GEMINI_API_KEY, CURSOR_API_KEY,OPENAI_API_KEY,ANTHROPIC_API_KEY",
                env
            ),
            ["ANTHROPIC_API_KEY", "OPENAI_API_KEY"]
        );
        assert!(parse("", env).is_empty());
        // Set but not listed: not provided.
        assert!(parse("CURSOR_API_KEY", env).is_empty());
    }

    #[test]
    fn a_provider_is_named_and_an_unknown_variable_stands_for_itself() {
        assert_eq!(provider("CODEX_API_KEY"), "OpenAI");
        assert_eq!(provider("ANTHROPIC_API_KEY"), "Anthropic");
        assert_eq!(provider("ACME_API_KEY"), "ACME_API_KEY");
    }

    #[test]
    fn provided_keys_are_reported_by_name_and_redacted_by_value() {
        let _env = crate::test_env_lock();
        let value = "sk-ant-provided-test-value-0123";
        std::env::set_var("ANTHROPIC_API_KEY", value);
        std::env::set_var("CURSOR_API_KEY", "set-but-not-listed");
        std::env::set_var(VAR, "ANTHROPIC_API_KEY,OPENAI_API_KEY");
        std::env::remove_var("OPENAI_API_KEY");
        let described = describe().to_string();
        let among_claude = among(&["ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN"]);
        let among_cursor = among(&["CURSOR_API_KEY"]);
        let environment = environment();
        let redacted = crate::redact::text(&format!("echo {value}")).into_owned();
        std::env::remove_var(VAR);
        std::env::remove_var("ANTHROPIC_API_KEY");
        std::env::remove_var("CURSOR_API_KEY");
        assert_eq!(
            described,
            r#"[{"provider":"Anthropic","var":"ANTHROPIC_API_KEY"}]"#
        );
        assert!(!described.contains(value));
        assert_eq!(among_claude, ["ANTHROPIC_API_KEY"]);
        assert!(among_cursor.is_empty());
        assert_eq!(environment.len(), 1);
        assert_eq!(environment[0].0, "ANTHROPIC_API_KEY");
        assert_eq!(*environment[0].1, value);
        assert_eq!(redacted, "echo [secret ANTHROPIC_API_KEY]");
    }
}
