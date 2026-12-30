//! The sources a physical action may be `from` (spec §4.4): callers with no
//! access to OMAR, each proving itself with a token in the vault.
//!
//! A source has one key, `review-button` or `github/omar-os/omar`, and both
//! its vault entry (`webhooks/<key>`) and its delivery path (`/hooks/<key>`)
//! follow from it. So the URL is known when the token is made, before any
//! run, and stays when a workflow is renamed or runs again. Which runs a
//! delivery reaches is `serve::hooks`'s to decide.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write;

use anyhow::{bail, ensure, Result};
use base64::Engine;
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

/// The vault entries that hold webhook tokens.
pub const ENTRIES: &str = "webhooks/";
/// The delivery route.
pub const PATH: &str = "/hooks/";
/// The keys of GitHub repositories, which no `Webhook` name may enter.
const GITHUB: &str = "github/";

/// The sources there are, as an error lists them.
const KNOWN: &str = "Webhook(\"NAME\"), for any caller with that token, and GitHub(\"OWNER/REPO\")";

/// A source as the program wrote it: `GitHub("omar-os/omar")`. Resolved here,
/// as an agent's backend is, so omarc takes any name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub name: String,
    #[serde(default)]
    pub args: Vec<String>,
}

/// As the program spells it.
impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let args: Vec<_> = self.args.iter().map(|arg| format!("\"{arg}\"")).collect();
        write!(f, "{}({})", self.name, args.join(", "))
    }
}

/// A resolved [`Source`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hook {
    /// Any caller sending `Authorization: Bearer <token>`, by the token's name.
    Webhook(String),
    /// A repository's webhook, signed with the token: `owner/repo`, lower-cased.
    GitHub(String),
}

/// As a program spells it.
impl std::fmt::Display for Hook {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Webhook(name) => write!(f, "Webhook(\"{name}\")"),
            Self::GitHub(repo) => write!(f, "GitHub(\"{repo}\")"),
        }
    }
}

impl Hook {
    pub fn resolve(source: &Source) -> Result<Self> {
        let arg = |what: &str| match source.args.as_slice() {
            [arg] => Ok(arg.as_str()),
            args => bail!(
                "{}({what}) takes one argument, not {}",
                source.name,
                args.len()
            ),
        };
        match source.name.to_ascii_lowercase().as_str() {
            "webhook" => Self::webhook(arg("\"NAME\"")?),
            "github" => Self::github(arg("\"OWNER/REPO\"")?),
            _ => bail!(
                "there is no source '{}'; the sources are {KNOWN}",
                source.name
            ),
        }
    }

    fn webhook(name: &str) -> Result<Self> {
        ensure!(
            !name.to_ascii_lowercase().starts_with(GITHUB),
            "a webhook cannot be named '{name}': {GITHUB}* names are GitHub repositories'; use GitHub(\"OWNER/REPO\")"
        );
        let prefixed = name
            .get(..ENTRIES.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(ENTRIES));
        ensure!(
            !prefixed,
            "a webhook cannot be named '{name}': {ENTRIES} is where the vault keeps every \
             webhook's token; write it without the prefix, '{}'",
            &name[ENTRIES.len()..]
        );
        let hook = Self::Webhook(name.to_string());
        crate::vault::check_name(&hook.entry())?;
        Ok(hook)
    }

    fn github(repo: &str) -> Result<Self> {
        let hook = Self::GitHub(repo.to_ascii_lowercase());
        ensure!(
            repo.split('/').count() == 2 && crate::vault::check_name(&hook.entry()).is_ok(),
            "'{repo}' is not a GitHub repository; write it OWNER/REPO, e.g. omar-os/omar"
        );
        Ok(hook)
    }

    fn from_key(key: &str) -> Result<Self> {
        match key.get(..GITHUB.len()) {
            Some(prefix) if prefix.eq_ignore_ascii_case(GITHUB) => {
                Self::github(&key[GITHUB.len()..])
            }
            _ => Self::webhook(key),
        }
    }

    /// The source `omar secret webhook [--github] NAME` makes a token for.
    pub fn from_command(name: &str, github: bool) -> Result<Self> {
        if github {
            return Self::github(name);
        }
        let hook = Self::from_key(name)?;
        ensure!(
            hook.repo().is_none(),
            "'{name}' is a GitHub repository's name; use {}",
            hook.command(false)
        );
        Ok(hook)
    }

    /// The command that makes its token.
    pub fn command(&self, replace: bool) -> String {
        let replace = if replace { "--replace " } else { "" };
        match self {
            Self::Webhook(name) => {
                // Such a name would read as an option.
                let end = if name.starts_with('-') { "-- " } else { "" };
                format!("omar secret webhook {replace}{end}{name}")
            }
            Self::GitHub(repo) => format!("omar secret webhook --github {replace}{repo}"),
        }
    }

    /// The source a delivery to `path` claims to come from.
    pub fn from_path(path: &str) -> Option<Self> {
        Self::from_key(path.strip_prefix(PATH)?).ok()
    }

    /// The source whose token the vault entry `name` is: `None` outside
    /// `webhooks/`, refused for a name there that no source would read.
    pub fn from_entry(name: &str) -> Result<Option<Self>> {
        let Some(key) = name.strip_prefix(ENTRIES) else {
            return Ok(None);
        };
        let hook = Self::from_key(key)?;
        ensure!(hook.entry() == name, "{name}: name it {}", hook.entry());
        Ok(Some(hook))
    }

    fn key(&self) -> String {
        match self {
            Self::Webhook(name) => name.clone(),
            Self::GitHub(repo) => format!("{GITHUB}{repo}"),
        }
    }

    /// The vault entry holding its token.
    pub fn entry(&self) -> String {
        format!("{ENTRIES}{}", self.key())
    }

    /// Where it delivers. Every character of a key stands for itself in a URL.
    pub fn path(&self) -> String {
        format!("{PATH}{}", self.key())
    }

    /// The repository, for a GitHub source.
    pub fn repo(&self) -> Option<&str> {
        match self {
            Self::Webhook(_) => None,
            Self::GitHub(repo) => Some(repo),
        }
    }

    /// What to enter at the sender, once `token` is stored.
    pub fn setup(&self, address: &Address, token: &str) -> String {
        let url = format!("{}{}", address.base(), self.path());
        let mut out = String::new();
        match self {
            Self::Webhook(_) => {
                let _ = writeln!(
                    out,
                    "Have the caller POST the action's value as the request body:\n\
                     \x20 URL     {url}\n\
                     \x20 Header  Authorization: Bearer {token}"
                );
            }
            Self::GitHub(repo) => {
                let _ = writeln!(
                    out,
                    "Add it at https://github.com/{repo}/settings/hooks/new:\n\
                     \x20 Payload URL   {url}\n\
                     \x20 Content type  application/json\n\
                     \x20 Secret        {token}\n\
                     \x20 Events        the ones the workflow should hear, e.g. Pull requests"
                );
            }
        }
        if !address.reachable() {
            let _ = writeln!(
                out,
                "This address is not reachable from the internet. For callers elsewhere, start OMAR \
                 with omar up --url https://YOUR-DOMAIN."
            );
        }
        out
    }
}

/// A new token: 256 random bits, in characters any header takes.
pub fn generate() -> Zeroizing<String> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    OsRng.fill_bytes(&mut *bytes);
    Zeroizing::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(*bytes))
}

/// Where this session's delivery paths are.
pub struct Address {
    /// `omar up --url`.
    pub public: Option<String>,
    /// This machine's own address for it.
    pub local: String,
}

impl Address {
    pub fn base(&self) -> &str {
        self.public.as_deref().unwrap_or(&self.local)
    }

    /// Whether a sender on the internet can reach it, as far as the address
    /// says: a name may still resolve to a private network.
    pub fn reachable(&self) -> bool {
        self.public.as_deref().is_some_and(is_public)
    }
}

fn is_public(url: &str) -> bool {
    let rest = url.split_once("://").map_or(url, |(_, rest)| rest);
    let authority = rest.split('/').next().unwrap_or("");
    let host = match authority.strip_prefix('[') {
        Some(v6) => v6.split(']').next().unwrap_or(""),
        None => authority.split(':').next().unwrap_or(""),
    };
    match host.parse::<std::net::IpAddr>() {
        Ok(std::net::IpAddr::V4(ip)) => {
            let [a, b, ..] = ip.octets();
            // 100.64.0.0/10: carrier NAT, and Tailscale.
            let shared = a == 100 && (64..128).contains(&b);
            !(ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || shared)
        }
        Ok(std::net::IpAddr::V6(ip)) => {
            let first = ip.segments()[0];
            !(ip.is_loopback()
                || ip.is_unspecified()
                || first & 0xfe00 == 0xfc00
                || first & 0xffc0 == 0xfe80)
        }
        Err(_) => host.contains('.') && !host.ends_with(".local") && !host.ends_with(".localhost"),
    }
}

/// The token entries a program's `from` sources read, from its source without
/// compiling it, for the Secrets page to say which saved workflows use one.
/// Like `topology::imports_of`, a scan: omarc is the authority, and what this
/// misses only goes unlisted.
pub fn entries_in_source(source: &str) -> BTreeSet<String> {
    let tokens = scan(source);
    let word = |at: usize| match tokens.get(at) {
        Some(Scanned::Word(word)) => Some(word.as_str()),
        _ => None,
    };
    let sym = |at: usize, c: char| tokens.get(at) == Some(&Scanned::Sym(c));
    // The tokens between a `(` at `open` and its `)`, and where that is.
    let within = |open: usize| {
        let len = tokens[open..]
            .iter()
            .position(|token| *token == Scanned::Sym(')'));
        let close = open + len.unwrap_or(tokens.len() - open - 1);
        (&tokens[open + 1..close.max(open + 1)], close)
    };
    let mut team = "";
    let mut params: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    let mut sources: Vec<(&str, &str, &[Scanned])> = Vec::new();
    let mut instances: Vec<(&str, Vec<&Scanned>)> = Vec::new();
    for at in 0..tokens.len() {
        match word(at) {
            Some("team") if word(at + 1).is_some() => {
                team = word(at + 1).unwrap_or_default();
                if sym(at + 2, '(') {
                    let names = within(at + 2).0.split(|token| *token == Scanned::Sym(','));
                    let names = names.filter_map(|param| match param.first() {
                        Some(Scanned::Word(name)) => Some(name.as_str()),
                        _ => None,
                    });
                    params.insert(team, names.collect());
                }
            }
            Some("physical") if word(at + 1) == Some("action") => {
                let mut next = at + 3;
                if sym(next, '(') {
                    next = within(next).1 + 1;
                }
                if sym(next, ':') {
                    next += 2;
                    while sym(next, '<') || sym(next, '>') || sym(next - 1, '<') {
                        next += 1;
                    }
                }
                if word(next) != Some("from") {
                    continue;
                }
                while let Some(name) = word(next + 1).filter(|_| sym(next + 2, '(')) {
                    let (args, close) = within(next + 2);
                    sources.push((team, name, args));
                    next = close + 1;
                    if !sym(next, ',') {
                        break;
                    }
                }
            }
            Some(name) if at > 0 && sym(at - 1, '=') && sym(at + 1, '(') => {
                let args = within(at + 1).0.iter();
                instances.push((name, args.filter(|t| **t != Scanned::Sym(',')).collect()));
            }
            _ => {}
        }
    }
    let mut entries = BTreeSet::new();
    let mut add = |name: &str, arg: &str| {
        let source = Source {
            name: name.to_string(),
            args: vec![arg.to_string()],
        };
        entries.extend(Hook::resolve(&source).map(|hook| hook.entry()));
    };
    for (team, name, args) in sources {
        match args {
            [Scanned::Text(arg)] => add(name, arg),
            // A team parameter: what each instance of the team supplies.
            [Scanned::Word(param)] => {
                let names = params.get(team).map_or(&[][..], Vec::as_slice);
                let Some(index) = names.iter().position(|name| name == param) else {
                    continue;
                };
                for (_, args) in instances.iter().filter(|(of, _)| *of == team) {
                    if let Some(Scanned::Text(arg)) = args.get(index) {
                        add(name, arg);
                    }
                }
            }
            _ => {}
        }
    }
    entries
}

#[derive(Debug, PartialEq)]
enum Scanned {
    Word(String),
    Text(String),
    Sym(char),
}

/// `source` as words, strings and symbols, without comments and `{= =}` bodies.
fn scan(source: &str) -> Vec<Scanned> {
    let mut tokens = Vec::new();
    let mut rest = source;
    let after =
        |rest: &str, end: &str| -> usize { rest.find(end).map_or(rest.len(), |at| at + end.len()) };
    while let Some(first) = rest.chars().next() {
        let taken = if rest.starts_with("//") {
            after(rest, "\n")
        } else if rest.starts_with("/*") {
            after(rest, "*/")
        } else if rest.starts_with("{=") {
            after(rest, "=}")
        } else if let Some(block) = rest.strip_prefix("\"\"\"") {
            let len = after(block, "\"\"\"");
            tokens.push(Scanned::Text(
                block[..len].trim_end_matches("\"\"\"").to_string(),
            ));
            3 + len
        } else if first == '"' {
            let (mut text, mut len, mut escaped) = (String::new(), 1, false);
            for c in rest[1..].chars() {
                len += c.len_utf8();
                match c {
                    '\\' if !escaped => escaped = true,
                    '"' if !escaped => break,
                    c => {
                        text.push(c);
                        escaped = false;
                    }
                }
            }
            tokens.push(Scanned::Text(text));
            len
        } else if first.is_alphanumeric() || first == '_' {
            let word: String = rest
                .chars()
                .take_while(|c| c.is_alphanumeric() || *c == '_')
                .collect();
            let len = word.len();
            tokens.push(Scanned::Word(word));
            len
        } else {
            if !first.is_whitespace() {
                tokens.push(Scanned::Sym(first));
            }
            first.len_utf8()
        };
        rest = &rest[taken..];
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolve(name: &str, args: &[&str]) -> Result<Hook> {
        Hook::resolve(&Source {
            name: name.into(),
            args: args.iter().map(|arg| arg.to_string()).collect(),
        })
    }

    #[test]
    fn a_source_is_known_by_any_case_and_its_entry_and_path_follow_from_it() {
        for name in ["GitHub", "Github", "github"] {
            let hook = resolve(name, &["Omar-OS/omar"]).unwrap();
            assert_eq!(hook.entry(), "webhooks/github/omar-os/omar");
            assert_eq!(hook.path(), "/hooks/github/omar-os/omar");
            assert_eq!(hook.repo(), Some("omar-os/omar"));
            for path in ["/hooks/github/omar-os/omar", "/hooks/github/Omar-OS/Omar"] {
                assert_eq!(Hook::from_path(path), Some(hook.clone()));
            }
        }
        let hook = resolve("webhook", &["review-button"]).unwrap();
        assert_eq!(hook.entry(), "webhooks/review-button");
        assert_eq!(hook.path(), "/hooks/review-button");
        assert_eq!(Hook::from_path(&hook.path()), Some(hook.clone()));
        assert_eq!(Hook::from_entry(&hook.entry()).unwrap(), Some(hook));
        assert_eq!(Hook::from_entry("stripe/api_key").unwrap(), None);
    }

    #[test]
    fn an_unknown_source_and_bad_arguments_say_what_to_write() {
        for (name, args, said) in [
            ("GitLab", &["a/b"][..], "the sources are Webhook(\"NAME\")"),
            ("Webhook", &[], "takes one argument, not 0"),
            ("Webhook", &["a", "b"], "takes one argument, not 2"),
            ("Webhook", &["a b"], "invalid secret name"),
            ("Webhook", &[""], "invalid secret name"),
            (
                "Webhook",
                &["github/omar-os/omar"],
                "use GitHub(\"OWNER/REPO\")",
            ),
            ("Webhook", &["GitHub/x"], "use GitHub(\"OWNER/REPO\")"),
            ("Webhook", &["webhooks/x"], "write it without the prefix"),
            ("Webhook", &["WebHooks/x"], "write it without the prefix"),
            ("GitHub", &["omar"], "write it OWNER/REPO"),
            ("GitHub", &["omar-os/omar/x"], "write it OWNER/REPO"),
            ("GitHub", &["../omar"], "write it OWNER/REPO"),
        ] {
            let error = resolve(name, args).unwrap_err().to_string();
            assert!(error.contains(said), "{name} {args:?}: {error}");
        }
        for (entry, said) in [
            (
                "webhooks/github/Omar-OS/omar",
                "name it webhooks/github/omar-os/omar",
            ),
            ("webhooks/github/omar", "write it OWNER/REPO"),
            ("webhooks/", "invalid secret name"),
            // What the Secrets page sends for the name `webhooks/x`.
            ("webhooks/webhooks/x", "write it without the prefix"),
        ] {
            let error = Hook::from_entry(entry).unwrap_err().to_string();
            assert!(error.contains(said), "{entry}: {error}");
        }
    }

    #[test]
    fn the_command_that_makes_a_token_leads_back_to_its_source() {
        use clap::Parser;
        for (hook, command) in [
            (
                Hook::Webhook("review-button".into()),
                "omar secret webhook review-button",
            ),
            (Hook::Webhook("-x".into()), "omar secret webhook -- -x"),
            (
                Hook::GitHub("omar-os/omar".into()),
                "omar secret webhook --github omar-os/omar",
            ),
        ] {
            assert_eq!(hook.command(false), command);
            for replacing in [false, true] {
                let args = hook.command(replacing);
                let cli = crate::Cli::try_parse_from(args.split(' ')).unwrap();
                let Some(crate::Commands::Secret {
                    action:
                        crate::vault::cli::SecretAction::Webhook {
                            name,
                            github,
                            replace,
                        },
                }) = cli.command
                else {
                    panic!("{args}")
                };
                assert_eq!(Hook::from_command(&name, github).unwrap(), hook);
                assert_eq!(replace, replacing);
            }
        }
        assert_eq!(
            Hook::from_command("Omar-OS/Omar", true).unwrap().entry(),
            "webhooks/github/omar-os/omar"
        );
        for name in ["github/omar-os/omar", "GitHub/Omar-OS/omar"] {
            let error = Hook::from_command(name, false).unwrap_err().to_string();
            assert!(
                error.contains("use omar secret webhook --github omar-os/omar"),
                "{error}"
            );
        }
        for name in ["webhooks/x", "Webhooks/github/omar-os/omar"] {
            let error = Hook::from_command(name, false).unwrap_err().to_string();
            assert!(error.contains("write it without the prefix"), "{error}");
        }
        // Someone's repository all the same.
        assert!(Hook::from_command("webhooks/x", true).is_ok());
        assert!(Hook::from_command("github/x", false).is_err());
        assert!(Hook::from_command("review-button", true).is_err());
        assert!(crate::Cli::try_parse_from(["omar", "secret", "generate", "x"]).is_err());
    }

    #[test]
    fn only_an_address_on_the_internet_counts_as_reachable() {
        for url in [
            "https://omar.example.com",
            "https://203.0.113.10:8443",
            "https://[2001:db8::1]",
        ] {
            assert!(is_public(url), "{url}");
        }
        for url in [
            "http://127.0.0.1:7340",
            "https://localhost",
            "https://box",
            "https://omar.local:8443",
            "https://192.168.1.5",
            "https://10.0.0.2:8443",
            "https://100.100.1.1",
            "https://169.254.1.1",
            "https://[::1]:8443",
            "https://[fd00::1]",
            "https://[fe80::1]",
        ] {
            assert!(!is_public(url), "{url}");
        }
        let local = Address {
            public: None,
            local: "http://127.0.0.1:7340".into(),
        };
        let hook = Hook::GitHub("omar-os/omar".into());
        let setup = hook.setup(&local, "t0ken");
        for expected in [
            "https://github.com/omar-os/omar/settings/hooks/new",
            "http://127.0.0.1:7340/hooks/github/omar-os/omar",
            "application/json",
            "not reachable from the internet",
        ] {
            assert!(setup.contains(expected), "{expected} not in {setup}");
        }
        let public = Address {
            public: Some("https://omar.example.com".into()),
            ..local
        };
        let setup = Hook::Webhook("review-button".into()).setup(&public, "t0ken");
        assert!(
            setup.contains("https://omar.example.com/hooks/review-button"),
            "{setup}"
        );
        assert!(!setup.contains("not reachable"), "{setup}");
    }

    #[test]
    fn the_token_is_printed_only_where_it_is_entered_whatever_the_hooks_name() {
        let address = Address {
            public: Some("https://omar.example.com".into()),
            local: "http://127.0.0.1:7340".into(),
        };
        for (hook, field, credential) in [
            (
                Hook::Webhook("BUILD_TOKEN".into()),
                "URL",
                "Header  Authorization: Bearer s3cret",
            ),
            (
                Hook::GitHub("TOKEN/TOKEN".into()),
                "Payload URL",
                "Secret        s3cret",
            ),
        ] {
            let setup = hook.setup(&address, "s3cret");
            let lines: Vec<_> = setup.lines().map(str::trim).collect();
            let url = lines.iter().find_map(|line| line.strip_prefix(field));
            assert_eq!(
                url.map(str::trim),
                Some(format!("{}{}", address.base(), hook.path()).as_str()),
                "{setup}"
            );
            assert!(lines.contains(&credential), "{setup}");
            assert_eq!(setup.matches("s3cret").count(), 1, "{setup}");
        }
    }

    #[test]
    fn a_generated_token_is_long_new_each_time_and_safe_in_a_header() {
        let (one, two) = (generate(), generate());
        assert_eq!(one.len(), 43);
        assert_ne!(*one, *two);
        assert!(one
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    }

    #[test]
    fn a_saved_workflow_names_the_tokens_its_sources_read() {
        let source = r#"
// physical action old from Webhook("old")
team Intake(n : int, repo : string)[reviewer : Codex] {
    physical action pr_event : string from github(repo),
        Webhook("mobile-app")
    physical action many(delay=1s) : list<int> from Webhook("batch")
    physical action go
    physical action from_app : string from Webhook("review-button")
    from -> dst
    reaction(go) -> dst {= let x = r"physical action x from Webhook("body")"; =}
    task reviewer(pr_event) -> dst "Say: physical action y from Webhook(\"prompt\")"
}
main { a = Intake(1, "omar-os/omar") b = Intake(2, "Omar-OS/Web") c = Other("x") }"#;
        assert_eq!(
            entries_in_source(source).into_iter().collect::<Vec<_>>(),
            [
                "webhooks/batch",
                "webhooks/github/omar-os/omar",
                "webhooks/github/omar-os/web",
                "webhooks/mobile-app",
                "webhooks/review-button",
            ]
        );
        for broken in [
            "physical action",
            "team X(",
            "physical action a from Webhook(",
            "a = B(",
        ] {
            assert!(entries_in_source(broken).is_empty());
        }
    }
}
