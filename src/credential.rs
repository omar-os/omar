//! Which credential a backend's agents run on, as the user chooses per
//! backend: `automatic` (the default), the key `provided` by an administrator
//! (`crate::provided`), the user's `own_key` from the vault
//! (`backends/<name>`), or their own `subscription` sign-in (the CLI's login).
//!
//! Automatic: the user's own credential wins whenever they have one (their
//! key in the vault, else their sign-in), else the provided key.
//!
//! The choice is kept per backend in the user's config (`[credentials]` in
//! `config.toml` in the OMAR home); it is no secret. Every pane OMAR starts for a backend's
//! agent is given what the choice asks for (`plan`): the provided key set; or
//! the user's key set, with [`SOURCE_VAR`] naming its vault entry; or every
//! credential variable of the backend unset, so its CLI falls back to its own
//! login (Claude Code prefers `ANTHROPIC_API_KEY` over its login).
//!
//! The vault opens only in the process that serves Mission Control. An agent
//! that starts other agents (the OMAR agent's spawned workers) passes on the
//! user's key it was itself given: a process whose [`SOURCE_VAR`] names the
//! backend's vault entry holds that key in the backend's variable.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use zeroize::Zeroizing;

use crate::backend::Backend;

/// Names, in an agent's environment, the vault entry its backend key came
/// from (`vault:backends/<name>`); never a value. Usage records read it.
pub const SOURCE_VAR: &str = "OMAR_CREDENTIAL_SOURCE";

/// What the user chose for a backend.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Choice {
    #[default]
    Automatic,
    Provided,
    OwnKey,
    Subscription,
}

/// The credential a backend's agents run on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    Provided,
    OwnKey,
    Subscription,
}

/// Which credentials a backend has to run on.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct Available {
    pub provided: bool,
    pub own_key: bool,
    pub subscription: bool,
}

impl Choice {
    /// The credential this choice runs on: an explicit one as chosen, even
    /// unavailable (OMAR never puts another in its place); automatic, the
    /// user's own first, else the provided key, else none.
    pub fn resolve(self, available: Available) -> Option<Source> {
        match self {
            Choice::Automatic if available.own_key => Some(Source::OwnKey),
            Choice::Automatic if available.subscription => Some(Source::Subscription),
            Choice::Automatic if available.provided => Some(Source::Provided),
            Choice::Automatic => None,
            Choice::Provided => Some(Source::Provided),
            Choice::OwnKey => Some(Source::OwnKey),
            Choice::Subscription => Some(Source::Subscription),
        }
    }
}

/// The user's config, where the choices are kept: the OMAR home's, which
/// every session of theirs shares (a session's own config is apart).
fn config_path() -> std::path::PathBuf {
    crate::sessions::home_root().join("config.toml")
}

/// Every backend's choice, by canonical name; none set is automatic.
pub fn choices() -> BTreeMap<String, Choice> {
    #[derive(Deserialize)]
    struct Partial {
        #[serde(default)]
        credentials: BTreeMap<String, Choice>,
    }
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|text| toml::from_str::<Partial>(&text).ok())
        .map(|partial| partial.credentials)
        .unwrap_or_default()
}

/// `backend`'s choice.
pub fn choice(backend: &dyn Backend) -> Choice {
    choices()
        .get(backend.kind().name())
        .copied()
        .unwrap_or_default()
}

/// Keep `backend`'s choice in the user's config, leaving the rest of it as
/// it is; automatic is kept as no entry.
pub fn set_choice(backend: &dyn Backend, choice: Choice) -> Result<()> {
    let path = config_path();
    let mut config: toml::Table = match std::fs::read_to_string(&path) {
        Ok(text) => {
            toml::from_str(&text).with_context(|| format!("cannot read {}", path.display()))?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(error) => return Err(error).with_context(|| format!("cannot read {}", path.display())),
    };
    let credentials = config
        .entry("credentials")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let toml::Value::Table(credentials) = credentials else {
        anyhow::bail!("[credentials] in {} is not a table", path.display());
    };
    let name = backend.kind().name().to_string();
    match choice {
        Choice::Automatic => {
            credentials.remove(&name);
        }
        other => {
            let value = serde_json::to_value(other)?;
            credentials.insert(
                name,
                toml::Value::String(value.as_str().unwrap_or_default().into()),
            );
        }
    }
    if credentials.is_empty() {
        config.remove("credentials");
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&path, toml::to_string_pretty(&config)?)
        .with_context(|| format!("cannot write {}", path.display()))
}

/// The vault Mission Control unlocks, where the user's own keys are read.
static VAULT: Mutex<Option<Arc<crate::vault::Holder>>> = Mutex::new(None);

/// Read the user's own keys from `vault` for the agents this process starts.
pub fn use_vault(vault: Arc<crate::vault::Holder>) {
    let mut used = VAULT.lock().unwrap_or_else(|e| e.into_inner());
    #[cfg(test)]
    if VAULT_HELD.load(std::sync::atomic::Ordering::Relaxed) {
        return;
    }
    *used = Some(vault);
}

/// Set, under [`VAULT`]'s lock, while a test holds the vault in use.
#[cfg(test)]
static VAULT_HELD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Keep reading from `vault` until this is dropped, whatever servers tests
/// running beside this one start. The caller holds `test_env_lock`.
#[cfg(test)]
pub(crate) struct HeldVault;

#[cfg(test)]
impl HeldVault {
    pub(crate) fn new(vault: Arc<crate::vault::Holder>) -> Self {
        let mut used = VAULT.lock().unwrap_or_else(|e| e.into_inner());
        *used = Some(vault);
        VAULT_HELD.store(true, std::sync::atomic::Ordering::Relaxed);
        Self
    }
}

#[cfg(test)]
impl Drop for HeldVault {
    fn drop(&mut self) {
        let _used = VAULT.lock().unwrap_or_else(|e| e.into_inner());
        VAULT_HELD.store(false, std::sync::atomic::Ordering::Relaxed);
    }
}

/// The label [`SOURCE_VAR`] carries for `backend`'s key from the vault.
fn vault_label(backend: &dyn Backend) -> String {
    format!(
        "vault:{}",
        crate::grants::backend_vault_id(backend.kind().name())
    )
}

/// The user's own key for `backend` and the variable its agents get it in:
/// from the vault, unlocked here, or else the one this process was itself
/// given. Registered for redaction.
fn own_key(backend: &dyn Backend) -> Option<(&'static str, Zeroizing<String>)> {
    let var = crate::grants::backend_key_var(backend)?;
    let entry = crate::grants::backend_vault_id(backend.kind().name());
    let vault = VAULT.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let from_vault = vault
        .filter(|vault| vault.is_unlocked())
        .and_then(|vault| vault.read(&[entry.as_str()]).ok())
        .and_then(|mut values| values.pop().flatten())
        .and_then(|bytes| String::from_utf8(bytes.to_vec()).ok().map(Zeroizing::new));
    let value = from_vault.or_else(|| {
        (std::env::var(SOURCE_VAR).ok()? == vault_label(backend))
            .then(|| std::env::var(var).ok().map(Zeroizing::new))
            .flatten()
    })?;
    if value.is_empty() {
        return None;
    }
    redact_own(var, &value);
    Some((var, value))
}

fn last4(value: &Zeroizing<String>) -> Option<String> {
    crate::vault::last4(value.as_bytes())
}

/// What `backend`'s next agent would be launched with, as [`plan`] decides,
/// without running its CLI: `signed_in` is its own sign-in, as last found.
/// With nothing to run on, that is a sign-in it lacks.
pub fn next(backend: &dyn Backend, signed_in: bool) -> Launched {
    let (choice, available) = state(backend, signed_in);
    let source = choice.resolve(available).unwrap_or(Source::Subscription);
    Launched {
        source,
        available: usable(backend, signed_in),
        last4: (source == Source::OwnKey)
            .then(|| own_key(backend))
            .flatten()
            .and_then(|(_, value)| last4(&value)),
    }
}

/// Keep `value` redacted for the life of the process, once per value.
fn redact_own(var: &str, value: &str) {
    static REDACTED: Mutex<Vec<(Zeroizing<String>, crate::redact::Registration)>> =
        Mutex::new(Vec::new());
    let mut redacted = REDACTED.lock().unwrap_or_else(|e| e.into_inner());
    if !redacted.iter().any(|(known, _)| known.as_str() == value) {
        let registration = crate::redact::register([(var, value)]);
        redacted.push((Zeroizing::new(value.to_string()), registration));
    }
}

/// What each backend's own sign-in was last found to be, and when.
static SIGNED_IN: Mutex<BTreeMap<&'static str, (Instant, bool)>> = Mutex::new(BTreeMap::new());

/// Note what a status check found of `backend`'s own sign-in, so a launch
/// soon after need not run its CLI again.
pub fn saw_sign_in(backend: &dyn Backend, signed_in: bool) {
    SIGNED_IN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(backend.kind().name(), (Instant::now(), signed_in));
}

/// Whether `backend`'s CLI is signed in on its own, without any provided
/// key (`connection::connection` leaves those out): as a status check found
/// it in the last few minutes, else asked now, which runs the CLI.
fn signed_in(backend: &dyn Backend) -> bool {
    const FRESH: Duration = Duration::from_secs(300);
    let known = SIGNED_IN
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(backend.kind().name())
        .copied();
    if let Some((asked, signed_in)) = known {
        if asked.elapsed() < FRESH {
            return signed_in;
        }
    }
    let signed_in = matches!(
        crate::backend::connection::connection(backend),
        crate::backend::connection::Connection::Connected { .. }
    );
    saw_sign_in(backend, signed_in);
    signed_in
}

/// `backend`'s provided keys, with their values.
fn provided(backend: &dyn Backend) -> Vec<(String, Zeroizing<String>)> {
    crate::provided::environment()
        .into_iter()
        .filter(|(name, _)| backend.credential_vars().contains(&name.as_str()))
        .collect()
}

/// What a pane for one of `backend`'s agents is given for its credential.
#[derive(Default)]
pub struct Plan {
    /// Set in the pane's environment, never on a command line.
    pub set: Vec<(String, Zeroizing<String>)>,
    /// Unset in the pane's process (`env -u`).
    pub remove: Vec<&'static str>,
    /// The variable [`SOURCE_VAR`] in `set` labels: given otherwise, the
    /// label goes too.
    pub labels: Option<&'static str>,
    /// The pane holds none of the backend's provided keys, so it must not
    /// name them as provided (`crate::provided::VAR`) to what it starts.
    pub withheld: bool,
    /// What the pane is launched with, for its session to remember
    /// ([`Launched`]).
    pub launched: Launched,
}

/// The credential a pane was launched with. Its process keeps that one,
/// whatever is chosen or saved later. Never a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Launched {
    pub source: Source,
    /// False when it was chosen and not to hand, so the pane has none.
    pub available: bool,
    /// An own key's last four characters, when it is long enough to show them.
    pub last4: Option<String>,
}

impl Default for Launched {
    /// Nothing given, nor taken away: its CLI signs in on its own.
    fn default() -> Self {
        Self {
            source: Source::Subscription,
            available: true,
            last4: None,
        }
    }
}

impl Launched {
    /// As its session's option keeps it: `own_key:<last4>`, `own_key`,
    /// `provided`, `subscription`, or `missing:<source>`.
    pub fn stamp(&self) -> String {
        let source = match self.source {
            Source::OwnKey => "own_key",
            Source::Provided => "provided",
            Source::Subscription => "subscription",
        };
        match &self.last4 {
            _ if !self.available => format!("missing:{source}"),
            Some(last4) => format!("{source}:{last4}"),
            None => source.to_string(),
        }
    }

    pub fn parse(stamp: &str) -> Option<Self> {
        let (available, stamp) = match stamp.strip_prefix("missing:") {
            Some(source) => (false, source),
            None => (true, stamp),
        };
        let (source, last4) = match stamp.split_once(':') {
            Some((source, last4)) => (source, Some(last4.to_string())),
            None => (stamp, None),
        };
        let source = match source {
            "own_key" => Source::OwnKey,
            "provided" => Source::Provided,
            "subscription" => Source::Subscription,
            _ => return None,
        };
        Some(Self {
            source,
            available,
            last4,
        })
    }
}

/// What `backend`'s next agent runs on, as the user chose.
pub fn plan(backend: &dyn Backend) -> Plan {
    let choice = choice(backend);
    let provided = provided(backend);
    let own = match choice {
        Choice::Automatic | Choice::OwnKey => own_key(backend),
        _ => None,
    };
    let source = match choice {
        // Nothing to choose between: the pane gets what it always did.
        Choice::Automatic if provided.is_empty() && own.is_none() => None,
        Choice::Automatic => choice.resolve(Available {
            provided: !provided.is_empty(),
            own_key: own.is_some(),
            // Asked only when it decides: no own key, a provided one.
            subscription: own.is_none() && backend.login(false).is_some() && signed_in(backend),
        }),
        explicit => explicit.resolve(Available::default()),
    };
    plan_for(backend, source, provided, own)
}

/// [`plan`] once the source is known.
fn plan_for(
    backend: &dyn Backend,
    source: Option<Source>,
    provided: Vec<(String, Zeroizing<String>)>,
    own: Option<(&'static str, Zeroizing<String>)>,
) -> Plan {
    let vars = backend.credential_vars();
    match source {
        None => Plan {
            set: provided,
            ..Plan::default()
        },
        Some(Source::Provided) => {
            let launched = Launched {
                source: Source::Provided,
                available: !provided.is_empty(),
                last4: None,
            };
            let mut set = provided;
            // The vendor's key, where this backend reads one: Codex reads
            // CODEX_API_KEY, the admin provides OPENAI_API_KEY.
            if let Some(var) = crate::grants::backend_key_var(backend) {
                let same_vendor = |name: &str| {
                    name.ends_with("_API_KEY")
                        && var.ends_with("_API_KEY")
                        && crate::provided::provider(name) == crate::provided::provider(var)
                };
                let value = set
                    .iter()
                    .find(|(name, _)| name != var && same_vendor(name))
                    .map(|(_, value)| value.clone());
                if let (Some(value), false) = (value, set.iter().any(|(name, _)| name == var)) {
                    set.push((var.to_string(), value));
                }
            }
            // Nothing but the admin's: no other credential in its place.
            let remove = vars
                .iter()
                .copied()
                .filter(|var| !set.iter().any(|(name, _)| name == var))
                .collect();
            Plan {
                set,
                remove,
                launched,
                ..Plan::default()
            }
        }
        Some(Source::OwnKey) => {
            let mut set = Vec::new();
            let mut remove = Vec::new();
            let mut labels = None;
            let launched = Launched {
                source: Source::OwnKey,
                available: own.is_some(),
                last4: own.as_ref().and_then(|(_, value)| last4(value)),
            };
            match own {
                Some((var, value)) => {
                    set.push((var.to_string(), value));
                    set.push((SOURCE_VAR.to_string(), Zeroizing::new(vault_label(backend))));
                    labels = Some(var);
                    // Any other provided variable could sign it in instead.
                    remove.extend(vars.iter().copied().filter(|other| *other != var));
                }
                // Chosen but not to hand (the vault locked, or no key
                // saved): no credential of the admin's in its place.
                None => remove.extend(vars.iter().copied()),
            }
            Plan {
                set,
                remove,
                labels,
                withheld: true,
                launched,
            }
        }
        Some(Source::Subscription) => Plan {
            remove: vars.to_vec(),
            withheld: true,
            ..Plan::default()
        },
    }
}

/// `backend`'s credentials as the Backends page shows them: what was
/// chosen, what is available, and what its agents run on. `signed_in` is
/// its own sign-in, as its status check found it. Never a value.
pub fn describe(backend: &dyn Backend, signed_in: bool) -> serde_json::Value {
    let (choice, available) = state(backend, signed_in);
    let options: Vec<&str> = [
        ("automatic", true),
        ("provided", true),
        ("own_key", crate::grants::backend_key_var(backend).is_some()),
        ("subscription", backend.login(false).is_some()),
    ]
    .into_iter()
    .filter_map(|(option, offered)| offered.then_some(option))
    .collect();
    serde_json::json!({
        "choice": choice,
        "available": available,
        "active": choice.resolve(available),
        "options": options,
    })
}

/// `backend`'s choice, and which credentials it has, as a launch would
/// find them; `signed_in` is its own sign-in.
fn state(backend: &dyn Backend, signed_in: bool) -> (Choice, Available) {
    let available = Available {
        provided: !crate::provided::among(backend.credential_vars()).is_empty(),
        // Saved, and the vault open.
        own_key: own_key(backend).is_some(),
        subscription: backend.login(false).is_some() && signed_in,
    };
    (choice(backend), available)
}

/// Whether `backend`'s agents have a credential to run on: the one chosen
/// is there. `signed_in` is its own sign-in.
pub fn usable(backend: &dyn Backend, signed_in: bool) -> bool {
    let (choice, available) = state(backend, signed_in);
    match choice.resolve(available) {
        Some(Source::Provided) => available.provided,
        Some(Source::OwnKey) => available.own_key,
        Some(Source::Subscription) => available.subscription,
        // Nothing for OMAR to decide: as the CLI says.
        None => signed_in,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Available = Available {
        provided: true,
        own_key: true,
        subscription: true,
    };

    #[test]
    fn automatic_prefers_the_users_own_key_then_sign_in_then_the_provided_key() {
        let auto = Choice::Automatic;
        assert_eq!(auto.resolve(ALL), Some(Source::OwnKey));
        let no_key = Available {
            own_key: false,
            ..ALL
        };
        assert_eq!(auto.resolve(no_key), Some(Source::Subscription));
        let provided_only = Available {
            provided: true,
            ..Available::default()
        };
        assert_eq!(auto.resolve(provided_only), Some(Source::Provided));
        assert_eq!(auto.resolve(Available::default()), None);
    }

    #[test]
    fn an_explicit_choice_holds_even_when_it_is_not_available() {
        for (choice, source) in [
            (Choice::Provided, Source::Provided),
            (Choice::OwnKey, Source::OwnKey),
            (Choice::Subscription, Source::Subscription),
        ] {
            assert_eq!(choice.resolve(ALL), Some(source));
            assert_eq!(choice.resolve(Available::default()), Some(source));
        }
    }

    fn claude() -> &'static dyn Backend {
        crate::backend::by_name("claude").unwrap()
    }

    fn provided_key() -> Vec<(String, Zeroizing<String>)> {
        vec![(
            "ANTHROPIC_API_KEY".into(),
            Zeroizing::new("admin-key".into()),
        )]
    }

    fn names(set: &[(String, Zeroizing<String>)]) -> Vec<(&str, &str)> {
        set.iter()
            .map(|(name, value)| (name.as_str(), value.as_str()))
            .collect()
    }

    #[test]
    fn each_source_sets_or_unsets_the_backends_variables() {
        let provided = plan_for(claude(), Some(Source::Provided), provided_key(), None);
        assert_eq!(names(&provided.set), [("ANTHROPIC_API_KEY", "admin-key")]);
        // Nothing but the admin's: Claude's other sign-in variables go.
        assert_eq!(
            provided.remove,
            ["ANTHROPIC_AUTH_TOKEN", "CLAUDE_CODE_OAUTH_TOKEN"]
        );
        assert!(!provided.withheld);

        // Codex reads its key from CODEX_API_KEY; the admin's OPENAI_API_KEY
        // is the same vendor's, so it is delivered there too.
        let codex = crate::backend::by_name("codex").unwrap();
        let openai = vec![(
            "OPENAI_API_KEY".to_string(),
            Zeroizing::new("admin-openai".into()),
        )];
        let codex_plan = plan_for(codex, Some(Source::Provided), openai, None);
        assert_eq!(
            names(&codex_plan.set),
            [
                ("OPENAI_API_KEY", "admin-openai"),
                ("CODEX_API_KEY", "admin-openai")
            ]
        );
        assert!(codex_plan.remove.is_empty());

        let own = plan_for(
            claude(),
            Some(Source::OwnKey),
            provided_key(),
            Some(("ANTHROPIC_API_KEY", Zeroizing::new("own-key".into()))),
        );
        assert_eq!(
            names(&own.set),
            [
                ("ANTHROPIC_API_KEY", "own-key"),
                (SOURCE_VAR, "vault:backends/claude")
            ]
        );
        assert!(!own.remove.contains(&"ANTHROPIC_API_KEY"));
        assert!(own.remove.contains(&"ANTHROPIC_AUTH_TOKEN"));
        assert_eq!(own.labels, Some("ANTHROPIC_API_KEY"));
        assert!(own.withheld);

        let subscription = plan_for(claude(), Some(Source::Subscription), provided_key(), None);
        assert!(subscription.set.is_empty());
        assert_eq!(subscription.remove, claude().credential_vars());

        // The user's key chosen, none to hand: never the admin's instead.
        let missing = plan_for(claude(), Some(Source::OwnKey), provided_key(), None);
        assert!(missing.set.is_empty());
        assert!(missing.remove.contains(&"ANTHROPIC_API_KEY"));
    }

    #[test]
    fn a_launch_stamp_names_the_credential_and_never_its_value() {
        let key = |value: &str| Some(("ANTHROPIC_API_KEY", Zeroizing::new(value.into())));
        for (source, provided, own, stamp) in [
            (
                Some(Source::OwnKey),
                provided_key(),
                key("sk-ant-FAKE-1234"),
                "own_key:1234",
            ),
            (
                Some(Source::OwnKey),
                provided_key(),
                key("short"),
                "own_key",
            ),
            (
                Some(Source::OwnKey),
                provided_key(),
                None,
                "missing:own_key",
            ),
            (Some(Source::Provided), provided_key(), None, "provided"),
            (Some(Source::Provided), Vec::new(), None, "missing:provided"),
            (
                Some(Source::Subscription),
                provided_key(),
                None,
                "subscription",
            ),
            (None, Vec::new(), None, "subscription"),
        ] {
            let launched = plan_for(claude(), source, provided, own).launched;
            assert_eq!(launched.stamp(), stamp);
            assert_eq!(Launched::parse(stamp), Some(launched));
        }
        assert_eq!(Launched::parse("something newer"), None);
    }

    /// What each choice gives a pane is what its usage records are labelled
    /// with: the provided variable, marked provided; the vault entry; the
    /// CLI's own sign-in.
    #[test]
    fn usage_names_the_credential_each_choice_runs_on() {
        let label = |plan: Plan| {
            let mut env: Vec<(String, String)> = plan
                .set
                .iter()
                .map(|(name, value)| (name.clone(), value.to_string()))
                .collect();
            // As the pane is told (`TmuxClient`): not when it holds none.
            if !plan.withheld {
                env.push((crate::provided::VAR.into(), "ANTHROPIC_API_KEY".into()));
            }
            let value = |name: &str| {
                env.iter()
                    .find(|(set, _)| set == name)
                    .map(|(_, value)| value.clone())
            };
            let credential = crate::usage::credential_label("claude", None, &value);
            let provided =
                crate::usage::is_provided(&credential, value(crate::provided::VAR).as_deref());
            (credential, provided)
        };
        let own = Some(("ANTHROPIC_API_KEY", Zeroizing::new("own-key".into())));
        assert_eq!(
            label(plan_for(
                claude(),
                Some(Source::Provided),
                provided_key(),
                None
            )),
            ("ANTHROPIC_API_KEY".into(), true)
        );
        assert_eq!(
            label(plan_for(
                claude(),
                Some(Source::OwnKey),
                provided_key(),
                own
            )),
            ("vault:backends/claude".into(), false)
        );
        assert_eq!(
            label(plan_for(
                claude(),
                Some(Source::Subscription),
                provided_key(),
                None
            )),
            (crate::usage::LOGIN.into(), false)
        );
    }

    /// Where no vault is open (an agent's MCP server starting a worker), the
    /// user's key the agent was given is passed on, and only that one.
    #[test]
    fn an_agent_passes_on_the_users_key_it_was_given() {
        let _env = crate::test_env_lock();
        use_vault(Arc::new(crate::vault::Holder::new(
            crate::vault::Vault::at(std::path::Path::new("/nonexistent")),
        )));
        std::env::set_var("ANTHROPIC_API_KEY", "own-inherited-value");
        std::env::remove_var(SOURCE_VAR);
        let unlabelled = own_key(claude()).is_some();
        std::env::set_var(SOURCE_VAR, "vault:backends/codex");
        let other = own_key(claude()).is_some();
        std::env::set_var(SOURCE_VAR, "vault:backends/claude");
        let inherited = own_key(claude()).map(|(var, value)| (var, value.to_string()));
        std::env::remove_var(SOURCE_VAR);
        std::env::remove_var("ANTHROPIC_API_KEY");
        // A key in the environment is not the user's unless OMAR said so.
        assert!(!unlabelled);
        assert!(!other);
        assert_eq!(
            inherited,
            Some(("ANTHROPIC_API_KEY", "own-inherited-value".to_string()))
        );
    }

    #[test]
    fn a_choice_is_kept_in_the_users_config_beside_the_rest() {
        let _env = crate::test_env_lock();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("OMAR_HOME");
        std::env::set_var("OMAR_HOME", home.path());
        let path = home.path().join("config.toml");
        std::fs::write(&path, "[dashboard]\nshow_quotes = true\n").unwrap();
        let codex = crate::backend::by_name("codex").unwrap();
        let before = choice(claude());
        set_choice(claude(), Choice::Subscription).unwrap();
        set_choice(codex, Choice::Provided).unwrap();
        let chosen = (choice(claude()), choice(codex));
        let text = std::fs::read_to_string(&path).unwrap();
        // Settings saved from a copy loaded before the choice keep it.
        let mut stale = crate::config::Config::load(Some(path.to_str().unwrap())).unwrap();
        stale.credentials.clear();
        stale.dashboard.sidebar_right = false;
        stale.save_to_path(&path);
        let kept = choice(claude());
        set_choice(claude(), Choice::Automatic).unwrap();
        set_choice(codex, Choice::Automatic).unwrap();
        let reset = std::fs::read_to_string(&path).unwrap();
        let config = crate::config::Config::load(Some(path.to_str().unwrap()));
        match previous {
            Some(value) => std::env::set_var("OMAR_HOME", value),
            None => std::env::remove_var("OMAR_HOME"),
        }
        assert_eq!(before, Choice::Automatic);
        assert_eq!(chosen, (Choice::Subscription, Choice::Provided));
        assert!(text.contains("claude = \"subscription\""), "{text}");
        assert!(text.contains("show_quotes = true"), "{text}");
        assert_eq!(kept, Choice::Subscription);
        assert!(!reset.contains("credentials"), "{reset}");
        let config = config.unwrap();
        assert!(config.dashboard.show_quotes);
        assert!(!config.dashboard.sidebar_right);
    }
}
