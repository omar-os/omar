//! What OMAR sets in an agent's environment when it starts the agent's
//! process (spec §2.2): the program's `env` grants and, with no line in the
//! program, the agent's own backend's API key when the vault holds one.
//!
//! A run reads what it needs from the vault once, when it starts (or
//! resumes, or a mutation adds a grant), before any agent launches; a missing
//! entry or a locked vault refuses it then. The values stay in this process,
//! in buffers wiped on drop, registered for redaction (`crate::redact`) for
//! as long as the run holds them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use anyhow::Result;
use zeroize::Zeroizing;

use crate::topology::{AgentState, EnvVar, VmState};

/// Where the vault keeps a backend's API key: `backends/<backend>`.
pub fn backend_vault_id(backend: &str) -> String {
    format!("backends/{backend}")
}

/// The variable a backend reads its API key from, for a backend that takes
/// one key: the one its key test puts the key in (`key_check_var`), so a key
/// that passed the test is delivered where it was tested. Not for the
/// multi-provider CLIs (pi, opencode), whose key depends on the provider they
/// are pointed at.
pub(crate) fn backend_key_var(backend: &dyn crate::backend::Backend) -> Option<&'static str> {
    (backend.credential_vars() != crate::backend::connection::PROVIDER_KEYS)
        .then(|| backend.key_check_var())
        .flatten()
}

/// Whether `backend`'s agents may run on the user's key from the vault: not
/// when they chose another credential for it (`crate::credential`).
fn own_key_chosen(backend: &dyn crate::backend::Backend) -> bool {
    matches!(
        crate::credential::choice(backend),
        crate::credential::Choice::Automatic | crate::credential::Choice::OwnKey
    )
}

/// The backend behind an agent, by any alias.
fn agent_backend(agent: &AgentState) -> Option<&'static dyn crate::backend::Backend> {
    crate::backend::by_name(&agent.backend)
}

/// The vault entry an agent's own backend key would be in, if it could have
/// one there.
fn backend_entry(agent: &AgentState) -> Option<String> {
    let backend = agent_backend(agent)?;
    backend_key_var(backend).map(|_| backend_vault_id(backend.kind().name()))
}

/// Other backends' key variables, which a host agent does not get: every
/// backend's and every provider's, but its own backend's and any the program
/// grants it.
pub fn foreign_keys(agent: &AgentState) -> Vec<&'static str> {
    let own: &[&str] = agent_backend(agent).map_or(&[], |b| b.credential_vars());
    let mut keys: BTreeSet<&'static str> = crate::backend::ALL
        .iter()
        .flat_map(|backend| backend.credential_vars().iter().copied())
        .chain(crate::backend::connection::PROVIDER_KEYS.iter().copied())
        .collect();
    keys.retain(|key| !own.contains(key) && !agent.env.iter().any(|var| var.name == *key));
    keys.into_iter().collect()
}

/// The backends whose API key the vault can hold (`backends/<name>`, which
/// the Backends page writes), each with the variable its agents get it as.
/// pi and opencode are not here: they talk to many providers, each with its
/// own key variable, so one stored key would not say which to set.
pub fn vault_key_backends() -> Vec<(&'static str, &'static str)> {
    crate::backend::ALL
        .iter()
        .filter_map(|backend| Some((backend.kind().name(), backend_key_var(*backend)?)))
        .collect()
}

/// The backend whose API key the vault entry `name` is: `None` for a name
/// outside `backends/`, refused for one that is not a backend whose key the
/// vault holds ([`vault_key_backends`]), since nothing would read it.
pub fn key_backend(name: &str) -> Result<Option<&'static dyn crate::backend::Backend>> {
    let Some(backend) = name.strip_prefix("backends/") else {
        return Ok(None);
    };
    let keyed: Vec<_> = vault_key_backends()
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    match crate::backend::by_name(backend) {
        Some(found) if found.kind().name() == backend && keyed.contains(&backend) => Ok(Some(found)),
        Some(found) if keyed.contains(&found.kind().name()) => anyhow::bail!(
            "{name}: name it {}",
            backend_vault_id(found.kind().name())
        ),
        Some(_) => anyhow::bail!(
            "{name}: {backend} takes no API key from the vault; sign it in with omar connect. backends/ holds only the keys of {}",
            keyed.join(", ")
        ),
        None => anyhow::bail!(
            "{name}: no backend is named {backend:?}; backends/ holds only the keys of {}",
            keyed.join(", ")
        ),
    }
}

/// Runs a backend's test prompt with an API key: `connection::check_key`,
/// or a fake in tests.
pub type KeyChecker = fn(&dyn crate::backend::Backend, &str) -> crate::backend::KeyCheck;

/// How [`save_backend_key`] stored a key.
#[derive(Debug, PartialEq, Eq)]
pub enum KeySaved {
    /// Its test prompt worked.
    Tested,
    /// Stored without a test: the prompt never reached the vendor, so it
    /// says nothing about the key. Why.
    Untested(String),
}

/// A key whose test prompt failed: not stored.
#[derive(Debug, thiserror::Error)]
#[error("{backend}'s test prompt failed with this key, so it was not saved: {said}")]
pub struct KeyRejected {
    pub backend: &'static str,
    pub said: String,
}

/// Store `key` as `backend`'s API key, at [`backend_vault_id`], once its test
/// prompt shows it works: the one path the Backends page and `omar connect`
/// both take. A failed prompt stores nothing ([`KeyRejected`]), so a typo
/// shows at once; one that never reached the vendor (offline, timed out, CLI
/// not installed here) stores it and says so, since the key may be fine.
pub fn save_backend_key(
    vault: &crate::vault::Holder,
    backend: &dyn crate::backend::Backend,
    key: &str,
    check: KeyChecker,
) -> Result<KeySaved> {
    let name = backend.kind().name();
    anyhow::ensure!(
        vault_key_backends().iter().any(|(each, _)| *each == name),
        "{name} takes no API key from the vault"
    );
    anyhow::ensure!(!key.is_empty(), "the API key is empty");
    // Locked: say so before a test prompt that could take a minute.
    anyhow::ensure!(vault.is_unlocked(), crate::vault::VaultError::Locked);
    let saved = match check(backend, key) {
        crate::backend::KeyCheck::Works => KeySaved::Tested,
        crate::backend::KeyCheck::Untested(why) => KeySaved::Untested(why),
        crate::backend::KeyCheck::Failed(said) => {
            return Err(KeyRejected {
                backend: name,
                said,
            }
            .into())
        }
    };
    vault.set(&backend_vault_id(name), key.as_bytes())?;
    Ok(saved)
}

/// The vault entries a program's `env NAME(...) = vault("id")` lines and
/// `from` sources name, read from its source without compiling it, for the Secrets page to say
/// which saved workflows use a secret. Like `topology::imports_of`, a scan:
/// omarc is the authority, and a line this misses only goes unlisted.
pub fn vault_ids_in_source(source: &str) -> BTreeSet<String> {
    source
        .lines()
        .filter_map(|line| {
            let line = line.split("//").next().unwrap_or_default().trim();
            let rest = line.strip_prefix("env")?;
            rest.starts_with(char::is_whitespace).then_some(())?;
            let (_, value) = rest.split_once('=')?;
            let id = value.trim().strip_prefix("vault")?.trim_start();
            let id = id.strip_prefix('(')?.trim_start().strip_prefix('"')?;
            let (id, _) = id.split_once('"')?;
            (!id.is_empty()).then(|| id.to_string())
        })
        .chain(crate::webhooks::entries_in_source(source))
        .collect()
}

/// The vault entries a run of `state` needs: every `vault(...)` grant, the
/// token of each source its physical actions admit, and,
/// on the host, each agent's own backend key where the vault holds one
/// (`stored`: the vault's record names). In a sandbox backend keys go through
/// sbx's proxy, so none is read.
pub fn vault_reads(state: &VmState, stored: &[String], sandboxed: bool) -> BTreeSet<String> {
    let mut reads: BTreeSet<String> = state
        .agents
        .values()
        .flat_map(|agent| agent.env.iter().filter_map(|var| var.vault.clone()))
        .chain(
            state
                .ports
                .values()
                .flat_map(|port| port.hooks().map(|hook| hook.entry())),
        )
        .collect();
    if !sandboxed {
        reads.extend(
            state
                .agents
                .values()
                .filter_map(backend_entry)
                .filter(|entry| stored.contains(entry)),
        );
    }
    reads
}

/// Why a run cannot have what it reads from the vault.
#[derive(Debug, thiserror::Error)]
pub enum Refusal {
    #[error(
        "this program reads {} from the vault, but no password is set, so there is no vault. \
         Make it with omar passwd, then {}",
        list(.0),
        set(.0)
    )]
    NoVault(Vec<String>),
    /// The CLI recognises this one and asks for the password.
    #[error(
        "the vault is locked, and this program reads {} from it. Run omar unlock first, \
         or sign in to Mission Control",
        list(.0)
    )]
    Locked(Vec<String>),
    #[error(
        "the vault has no {}, which this program reads. Store it: {}",
        list(.0),
        set(.0)
    )]
    Missing(Vec<String>),
}

/// What `Refusal::Locked` says, for a caller that only has its text.
pub const LOCKED: &str = "the vault is locked, and this program reads ";

fn list(names: &[String]) -> String {
    names.join(", ")
}

/// The commands that store `names`.
fn set(names: &[String]) -> String {
    names
        .iter()
        .map(|name| match crate::webhooks::Hook::from_entry(name) {
            Ok(Some(hook)) => hook.command(false),
            _ => format!("omar secret set {name}"),
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// A run's values from the vault, by entry name. Shared by everything that
/// starts its agents, including a mutation that adds one.
#[derive(Default)]
pub struct Secrets {
    values: Mutex<BTreeMap<String, Zeroizing<String>>>,
    redactions: Mutex<Vec<crate::redact::Registration>>,
}

/// Whether a run of `state` could have what it reads from the vault now,
/// without reading any value: for a mutation, refused before the run pauses.
pub fn check(vault: &crate::vault::Holder, state: &VmState, sandboxed: bool) -> Result<()> {
    Secrets::default().wanted(vault, state, sandboxed).map(drop)
}

impl Secrets {
    /// The entries `state` reads that are not held yet, once it is sure it
    /// can read them all.
    fn wanted(
        &self,
        vault: &crate::vault::Holder,
        state: &VmState,
        sandboxed: bool,
    ) -> Result<Vec<String>> {
        let stored = vault.names()?;
        let held: BTreeSet<String> = self.values.lock().unwrap().keys().cloned().collect();
        let wanted: Vec<String> = vault_reads(state, &stored, sandboxed)
            .into_iter()
            .filter(|entry| !held.contains(entry))
            .collect();
        if wanted.is_empty() {
            return Ok(wanted);
        }
        if !vault.has_password() {
            return Err(Refusal::NoVault(wanted).into());
        }
        let missing: Vec<String> = wanted
            .iter()
            .filter(|entry| !stored.contains(entry))
            .cloned()
            .collect();
        if !missing.is_empty() {
            return Err(Refusal::Missing(missing).into());
        }
        // Opened, not only held: a key from before `omar passwd` opens nothing.
        match vault.read(&[]) {
            Ok(_) => Ok(wanted),
            Err(error)
                if matches!(
                    error.downcast_ref::<crate::vault::VaultError>(),
                    Some(crate::vault::VaultError::Locked)
                ) =>
            {
                Err(Refusal::Locked(wanted).into())
            }
            Err(error) => Err(error),
        }
    }

    /// Read whatever `state` needs that is not held yet, all or nothing.
    pub fn resolve(
        &self,
        vault: &crate::vault::Holder,
        state: &VmState,
        sandboxed: bool,
    ) -> Result<()> {
        let mut wanted = self.wanted(vault, state, sandboxed)?;
        // Only the daemon checks deliveries, reading the token as each arrives:
        // the run has to have one, not hold it.
        wanted.retain(|entry| !entry.starts_with(crate::webhooks::ENTRIES));
        if wanted.is_empty() {
            return Ok(());
        }
        let names: Vec<&str> = wanted.iter().map(String::as_str).collect();
        let read = match vault.read(&names) {
            Ok(read) => read,
            // Locked since `is_unlocked`: `omar passwd` ran in between.
            Err(error)
                if matches!(
                    error.downcast_ref::<crate::vault::VaultError>(),
                    Some(crate::vault::VaultError::Locked)
                ) =>
            {
                return Err(Refusal::Locked(wanted).into())
            }
            Err(error) => return Err(error),
        };
        let mut values = BTreeMap::new();
        let mut missing = Vec::new();
        for (entry, value) in wanted.iter().zip(read) {
            let Some(mut value) = value else {
                missing.push(entry.clone());
                continue;
            };
            let text = String::from_utf8(std::mem::take(&mut *value)).map_err(|error| {
                drop(Zeroizing::new(error.into_bytes()));
                anyhow::anyhow!(
                    "vault entry {entry} is not text, so it cannot be an environment variable"
                )
            })?;
            values.insert(entry.clone(), Zeroizing::new(text));
        }
        if !missing.is_empty() {
            return Err(Refusal::Missing(missing).into());
        }
        // Each value is redacted under the first variable name it is set as.
        let labels = labels(state);
        let registration = crate::redact::register(values.iter().map(|(entry, value)| {
            (
                labels.get(entry).map_or(entry.as_str(), String::as_str),
                value.as_str(),
            )
        }));
        self.redactions.lock().unwrap().push(registration);
        self.values.lock().unwrap().extend(values);
        Ok(())
    }

    /// Values the host read, handed to a sandbox VM's worker in its `Init`.
    pub fn from_values(state: &VmState, values: BTreeMap<String, String>) -> Self {
        let secrets = Self::default();
        let labels = labels(state);
        let registration = crate::redact::register(values.iter().map(|(entry, value)| {
            (
                labels.get(entry).map_or(entry.as_str(), String::as_str),
                value.as_str(),
            )
        }));
        secrets.redactions.lock().unwrap().push(registration);
        *secrets.values.lock().unwrap() = values
            .into_iter()
            .map(|(entry, value)| (entry, Zeroizing::new(value)))
            .collect();
        secrets
    }

    /// The values `instance`'s agents' grants name: all a sandbox VM gets.
    pub fn for_instance(&self, state: &VmState, instance: &str) -> BTreeMap<String, String> {
        let values = self.values.lock().unwrap();
        state
            .agents
            .values()
            .filter(|agent| agent.instance == instance)
            .flat_map(|agent| agent.env.iter().filter_map(|var| var.vault.as_ref()))
            .filter_map(|entry| Some((entry.clone(), values.get(entry)?.to_string())))
            .collect()
    }

    /// Where `agent`'s own backend key comes from when OMAR delivers it from
    /// the vault, as [`Secrets::environment`] decides: `vault:<entry>`. A
    /// label, never the value.
    pub fn credential_source(&self, agent: &AgentState, sandboxed: bool) -> Option<String> {
        let backend = agent_backend(agent)?;
        let var = backend_key_var(backend)?;
        // A grant of the key's own variable replaces the vault's backend key.
        if let Some(granted) = agent.env.iter().find(|granted| granted.name == var) {
            return granted.vault.as_ref().map(|entry| format!("vault:{entry}"));
        }
        let entry = backend_entry(agent)?;
        let values = self.values.lock().unwrap();
        (!sandboxed && values.contains_key(&entry) && own_key_chosen(backend))
            .then(|| format!("vault:{entry}"))
    }

    /// What OMAR sets in `agent`'s environment beyond what every agent gets:
    /// its grants, in order, and on the host its backend's key if the vault
    /// holds one and no grant names that variable.
    pub fn environment(
        &self,
        name: &str,
        agent: &AgentState,
        sandboxed: bool,
    ) -> Result<Vec<(String, Zeroizing<String>)>> {
        let values = self.values.lock().unwrap();
        let mut environment = Vec::new();
        for EnvVar {
            name: var,
            vault,
            value,
        } in &agent.env
        {
            let value = match (vault, value) {
                (Some(entry), _) => values.get(entry).cloned().ok_or_else(|| {
                    // Resolved before launch; reaching this is a bug, said plainly.
                    anyhow::anyhow!(
                        "agent '{name}' needs vault entry {entry}, which this run did not read"
                    )
                })?,
                (None, Some(value)) => Zeroizing::new(value.clone()),
                (None, None) => anyhow::bail!("agent '{name}' has env '{var}' with no value"),
            };
            environment.push((var.clone(), value));
        }
        if !sandboxed {
            if let (Some(backend), Some(entry)) = (agent_backend(agent), backend_entry(agent)) {
                let var = backend_key_var(backend).expect("backend_entry has a key variable");
                if let (Some(value), false, true) = (
                    values.get(&entry),
                    agent.env.iter().any(|granted| granted.name == var),
                    own_key_chosen(backend),
                ) {
                    environment.push((var.to_string(), value.clone()));
                }
            }
        }
        Ok(environment)
    }
}

/// Each vault entry's redaction label: the first variable name it is set as.
fn labels(state: &VmState) -> BTreeMap<String, String> {
    let mut labels = BTreeMap::new();
    for agent in state.agents.values() {
        for var in &agent.env {
            if let Some(entry) = &var.vault {
                labels
                    .entry(entry.clone())
                    .or_insert_with(|| var.name.clone());
            }
        }
        if let (Some(backend), Some(entry)) = (agent_backend(agent), backend_entry(agent)) {
            let var = backend_key_var(backend).expect("backend_entry has a key variable");
            labels.entry(entry).or_insert_with(|| var.to_string());
        }
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_backend_key_is_kept_only_when_its_test_prompt_does_not_fail() {
        use crate::backend::KeyCheck;
        fn fake(_: &dyn crate::backend::Backend, key: &str) -> KeyCheck {
            match key {
                "works" => KeyCheck::Works,
                "offline" => KeyCheck::Untested("no answer within 90s".into()),
                _ => KeyCheck::Failed("Invalid API key".into()),
            }
        }
        fn unexpected(_: &dyn crate::backend::Backend, _: &str) -> KeyCheck {
            panic!("no test prompt for a locked vault or a backend without a key")
        }
        let dir = tempfile::tempdir().unwrap();
        crate::vault::Vault::at(dir.path()).create("pw").unwrap();
        let holder = crate::vault::Holder::new(crate::vault::Vault::at(dir.path()));
        let claude = crate::backend::by_name("claude").unwrap();
        let stored = |holder: &crate::vault::Holder| {
            holder.read(&["backends/claude"]).unwrap()[0]
                .as_deref()
                .map(|value| String::from_utf8(value.to_vec()).unwrap())
        };
        // Locked: refused before any test prompt.
        let locked = save_backend_key(&holder, claude, "works", unexpected).unwrap_err();
        assert!(matches!(
            locked.downcast_ref(),
            Some(crate::vault::VaultError::Locked)
        ));
        holder.unlock("pw").unwrap();
        let pi = crate::backend::by_name("pi").unwrap();
        assert!(save_backend_key(&holder, pi, "works", unexpected).is_err());

        let typo = save_backend_key(&holder, claude, "wroks", fake).unwrap_err();
        assert!(typo.is::<KeyRejected>());
        assert_eq!(
            typo.to_string(),
            "claude's test prompt failed with this key, so it was not saved: Invalid API key"
        );
        assert_eq!(stored(&holder), None);

        assert_eq!(
            save_backend_key(&holder, claude, "offline", fake).unwrap(),
            KeySaved::Untested("no answer within 90s".into())
        );
        assert_eq!(stored(&holder).as_deref(), Some("offline"));
        assert_eq!(
            save_backend_key(&holder, claude, "works", fake).unwrap(),
            KeySaved::Tested
        );
        assert_eq!(stored(&holder).as_deref(), Some("works"));
        // A failed replacement keeps the key that worked.
        assert!(save_backend_key(&holder, claude, "wroks", fake).is_err());
        assert_eq!(stored(&holder).as_deref(), Some("works"));
    }

    #[test]
    fn a_saved_workflow_names_the_vault_entries_its_env_lines_read() {
        let source = r#"
team Payments[coder : Claude, reviewer : Claude] {
    env STRIPE_KEY(coder) = vault("stripe/api_key")
    env  GH (coder, reviewer)=vault ( "github/token" ) // why
    env STRIPE_MODE(coder) = "test"
    // env OLD(coder) = vault("old/key")
    physical action pr : string from GitHub("omar-os/omar")
    task coder(hourly) -> change "Never read vault("prompt/text") here."
    environment = vault("not/an_env_line")
}"#;
        assert_eq!(
            vault_ids_in_source(source),
            BTreeSet::from([
                "github/token".into(),
                "stripe/api_key".into(),
                "webhooks/github/omar-os/omar".into()
            ])
        );
    }

    #[test]
    fn only_single_key_backends_keep_their_api_key_in_the_vault() {
        assert_eq!(
            vault_key_backends(),
            vec![
                ("claude", "ANTHROPIC_API_KEY"),
                ("codex", "CODEX_API_KEY"),
                ("cursor", "CURSOR_API_KEY"),
            ]
        );
    }

    fn agent(backend: &str, env: Vec<EnvVar>) -> AgentState {
        AgentState {
            backend: backend.into(),
            instance: "t".into(),
            lifetime: None,
            model: None,
            env,
        }
    }

    fn empty_state() -> VmState {
        serde_json::from_value(serde_json::json!({
            "version": 4, "team": "T", "agents": {}, "ports": {}, "connections": [], "reactions": {}
        }))
        .unwrap()
    }

    fn vault(name: &str) -> EnvVar {
        EnvVar {
            name: name.into(),
            vault: Some(format!("app/{}", name.to_lowercase())),
            value: None,
        }
    }

    #[test]
    fn an_agent_keeps_only_its_own_backends_key() {
        let claude = foreign_keys(&agent("claude", vec![]));
        assert!(!claude.contains(&"ANTHROPIC_API_KEY"));
        assert!(claude.contains(&"OPENAI_API_KEY"));
        assert!(claude.contains(&"CODEX_API_KEY"));
        assert!(claude.contains(&"CURSOR_API_KEY"));
        let codex = foreign_keys(&agent("Codex", vec![]));
        assert!(codex.contains(&"ANTHROPIC_API_KEY"));
        assert!(!codex.contains(&"OPENAI_API_KEY"));
        assert!(!codex.contains(&"CODEX_API_KEY"));
        // A grant of another backend's variable is the program's choice.
        let granted = foreign_keys(&agent("claude", vec![vault("OPENAI_API_KEY")]));
        assert!(!granted.contains(&"OPENAI_API_KEY"));
    }

    #[test]
    fn a_run_reads_its_grants_and_only_the_backend_keys_the_vault_holds() {
        let mut state = empty_state();
        state
            .agents
            .insert("t.a".into(), agent("claude", vec![vault("STRIPE_KEY")]));
        state.agents.insert("t.b".into(), agent("codex", vec![]));
        state.agents.insert("t.c".into(), agent("pi", vec![]));
        let stored = vec![
            "backends/claude".to_string(),
            "backends/pi".to_string(),
            "app/stripe_key".to_string(),
        ];
        assert_eq!(
            vault_reads(&state, &stored, false),
            BTreeSet::from(["app/stripe_key".into(), "backends/claude".into()])
        );
        // sbx's proxy carries backend keys in a sandbox.
        assert_eq!(
            vault_reads(&state, &stored, true),
            BTreeSet::from(["app/stripe_key".into()])
        );
        // A source's token, wherever the agents run.
        state
            .ports
            .insert("t.pr".into(), hooked("GitHub", "Omar-OS/omar"));
        assert_eq!(
            vault_reads(&state, &stored, true),
            BTreeSet::from([
                "app/stripe_key".into(),
                "webhooks/github/omar-os/omar".into()
            ])
        );
    }

    /// A physical action `from name(arg)`.
    fn hooked(name: &str, arg: &str) -> crate::topology::PortState {
        serde_json::from_value(serde_json::json!({
            "kind": "action", "type": "string", "physical": true,
            "sources": [{"name": name, "args": [arg]}]
        }))
        .unwrap()
    }

    /// Each delivery would find the vault locked, so the run does not start.
    #[test]
    fn a_run_that_needs_only_tokens_is_refused_after_the_password_changed() {
        let dir = tempfile::tempdir().unwrap();
        let vault = || crate::vault::Vault::at(dir.path());
        let holder = crate::vault::Holder::new(vault());
        holder.create("pw").unwrap();
        holder.set("webhooks/button", b"t0ken").unwrap();
        let mut state = empty_state();
        state
            .ports
            .insert("t.go".into(), hooked("Webhook", "button"));
        vault().change_password("root", "pw", "pw2").unwrap();
        assert!(holder.is_unlocked(), "it holds the old key");
        let refused = check(&holder, &state, false).unwrap_err().to_string();
        assert!(refused.starts_with(LOCKED), "{refused}");
        let secrets = Secrets::default();
        let refused = secrets.resolve(&holder, &state, false).unwrap_err();
        assert!(refused.to_string().starts_with(LOCKED), "{refused}");
        holder.unlock("pw2").unwrap();
        secrets.resolve(&holder, &state, false).unwrap();
        assert!(secrets.values.lock().unwrap().is_empty());
    }

    /// A run needs a source's token to be there, and never holds it.
    #[test]
    fn a_run_is_refused_without_its_webhook_token_and_does_not_read_it() {
        let dir = tempfile::tempdir().unwrap();
        crate::vault::Vault::at(dir.path()).create("pw").unwrap();
        let holder = crate::vault::Holder::new(crate::vault::Vault::at(dir.path()));
        let mut state = empty_state();
        state
            .ports
            .insert("t.go".into(), hooked("Webhook", "review-button"));
        state
            .ports
            .insert("t.pr".into(), hooked("GitHub", "Omar-OS/omar"));
        let resolve = |holder: &crate::vault::Holder| {
            let secrets = Secrets::default();
            secrets.resolve(holder, &state, false).map(|()| secrets)
        };
        let missing = resolve(&holder).err().unwrap().to_string();
        assert!(
            missing.ends_with(
                "Store it: omar secret webhook --github omar-os/omar; omar secret webhook review-button"
            ),
            "{missing}"
        );
        holder.unlock("pw").unwrap();
        holder.set("webhooks/review-button", b"token").unwrap();
        holder
            .set("webhooks/github/omar-os/omar", b"token")
            .unwrap();
        assert!(resolve(&holder).unwrap().values.lock().unwrap().is_empty());
        let locked = crate::vault::Holder::new(crate::vault::Vault::at(dir.path()));
        assert!(resolve(&locked)
            .err()
            .unwrap()
            .to_string()
            .starts_with(LOCKED));
    }

    #[test]
    fn a_run_without_vault_reads_needs_no_vault() {
        let dir = tempfile::tempdir().unwrap();
        let holder = crate::vault::Holder::new(crate::vault::Vault::at(dir.path()));
        let mut state = empty_state();
        let literal = EnvVar {
            name: "MODE".into(),
            vault: None,
            value: Some("test".into()),
        };
        state
            .agents
            .insert("t.a".into(), agent("claude", vec![literal]));
        let secrets = Secrets::default();
        secrets.resolve(&holder, &state, false).unwrap();
        let environment = secrets
            .environment("t.a", &state.agents["t.a"], false)
            .unwrap();
        assert_eq!(environment.len(), 1);
        assert_eq!(environment[0].0, "MODE");
        assert_eq!(*environment[0].1, "test");
    }

    #[test]
    fn a_run_is_refused_without_a_vault_when_locked_and_for_a_missing_entry() {
        let dir = tempfile::tempdir().unwrap();
        let holder = crate::vault::Holder::new(crate::vault::Vault::at(dir.path()));
        let mut state = empty_state();
        state
            .agents
            .insert("t.a".into(), agent("stub", vec![vault("STRIPE_KEY")]));
        let refusal = |holder: &crate::vault::Holder| {
            Secrets::default()
                .resolve(holder, &state, false)
                .unwrap_err()
                .to_string()
        };
        let none = refusal(&holder);
        assert!(none.contains("no password is set"), "{none}");
        assert!(none.contains("omar passwd, then omar secret set"), "{none}");
        crate::vault::Vault::at(dir.path()).create("pw").unwrap();
        // The entry is missing: said before asking to unlock, which would not help.
        let missing = refusal(&holder);
        assert!(
            missing.contains("the vault has no app/stripe_key"),
            "{missing}"
        );
        assert!(
            missing.contains("omar secret set app/stripe_key"),
            "{missing}"
        );
        holder.unlock("pw").unwrap();
        holder
            .set("app/stripe_key", b"sk_test_grants_value")
            .unwrap();
        let locked = crate::vault::Holder::new(crate::vault::Vault::at(dir.path()));
        assert!(refusal(&locked).starts_with(LOCKED), "{}", refusal(&locked));
        // Unlocked: read, injected, and redacted while the run holds it.
        let secrets = Secrets::default();
        secrets.resolve(&holder, &state, false).unwrap();
        let environment = secrets
            .environment("t.a", &state.agents["t.a"], false)
            .unwrap();
        assert_eq!(environment[0].0, "STRIPE_KEY");
        assert_eq!(*environment[0].1, "sk_test_grants_value");
        assert_eq!(
            crate::redact::text("x sk_test_grants_value"),
            "x [secret STRIPE_KEY]"
        );
        drop(secrets);
        assert_eq!(
            crate::redact::text("x sk_test_grants_value"),
            "x sk_test_grants_value"
        );
    }

    #[test]
    fn the_vault_holds_a_backend_key_for_the_host_only() {
        // Credential choices (`crate::credential`) are read from a home of
        // its own, which no other test changes meanwhile.
        let _env = crate::test_env_lock();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("OMAR_HOME");
        std::env::set_var("OMAR_HOME", home.path());
        let dir = tempfile::tempdir().unwrap();
        crate::vault::Vault::at(dir.path()).create("pw").unwrap();
        let holder = crate::vault::Holder::new(crate::vault::Vault::at(dir.path()));
        holder.unlock("pw").unwrap();
        // Written as the Backends page will: OMAR's name for it, not an `env` line's.
        crate::vault::Vault::at(dir.path())
            .set_many(
                &crate::vault::Vault::at(dir.path())
                    .unlock("root", "pw")
                    .unwrap(),
                &[
                    ("backends/claude", b"sk-ant-backend-key-value"),
                    ("backends/codex", b"sk-proj-codex-key-value"),
                ],
            )
            .unwrap();
        let mut state = empty_state();
        state.agents.insert("t.a".into(), agent("claude", vec![]));
        state.agents.insert("t.b".into(), agent("codex", vec![]));
        state.agents.insert("t.c".into(), agent("cursor", vec![]));
        let secrets = Secrets::default();
        secrets.resolve(&holder, &state, false).unwrap();
        let a = secrets
            .environment("t.a", &state.agents["t.a"], false)
            .unwrap();
        assert_eq!(a.len(), 1);
        assert_eq!(a[0].0, "ANTHROPIC_API_KEY");
        assert_eq!(*a[0].1, "sk-ant-backend-key-value");
        // Codex's in the variable Codex reads (and its key test used), not
        // OPENAI_API_KEY, which codex-cli ignores.
        let b = secrets
            .environment("t.b", &state.agents["t.b"], false)
            .unwrap();
        assert_eq!(b.len(), 1);
        assert_eq!(b[0].0, "CODEX_API_KEY");
        assert_eq!(*b[0].1, "sk-proj-codex-key-value");
        // Never another backend's.
        assert!(secrets
            .environment("t.c", &state.agents["t.c"], false)
            .unwrap()
            .is_empty());
        // In a sandbox, sbx's proxy has it.
        assert!(secrets
            .environment("t.a", &state.agents["t.a"], true)
            .unwrap()
            .is_empty());
        // Usage names where each key came from, never the key.
        let source = |agent: &AgentState, sandboxed| secrets.credential_source(agent, sandboxed);
        assert_eq!(
            source(&state.agents["t.a"], false).as_deref(),
            Some("vault:backends/claude")
        );
        assert_eq!(source(&state.agents["t.a"], true), None);
        assert_eq!(source(&state.agents["t.c"], false), None);
        let granted = agent("claude", vec![vault("ANTHROPIC_API_KEY")]);
        assert_eq!(
            source(&granted, true).as_deref(),
            Some("vault:app/anthropic_api_key")
        );
        let literal = EnvVar {
            name: "ANTHROPIC_API_KEY".into(),
            vault: None,
            value: Some("sk-ant-literal".into()),
        };
        assert_eq!(source(&agent("claude", vec![literal]), false), None);
        // A grant of another variable leaves the vault's backend key, and
        // its label, in place, as `environment` does.
        let other = EnvVar {
            name: "CLAUDE_CODE_OAUTH_TOKEN".into(),
            vault: None,
            value: Some("x".into()),
        };
        assert_eq!(
            source(&agent("claude", vec![other]), false).as_deref(),
            Some("vault:backends/claude")
        );
        // Not when the user chose another credential for Claude
        // (`crate::credential`): their sign-in, or the admin's key.
        let claude = crate::backend::by_name("claude").unwrap();
        let mut chosen = Vec::new();
        for choice in [
            crate::credential::Choice::Subscription,
            crate::credential::Choice::Provided,
            crate::credential::Choice::OwnKey,
        ] {
            crate::credential::set_choice(claude, choice).unwrap();
            chosen.push((
                secrets
                    .environment("t.a", &state.agents["t.a"], false)
                    .unwrap()
                    .len(),
                // Its usage label goes with the key.
                source(&state.agents["t.a"], false),
            ));
        }
        match previous {
            Some(value) => std::env::set_var("OMAR_HOME", value),
            None => std::env::remove_var("OMAR_HOME"),
        }
        assert_eq!(
            chosen,
            [
                (0, None),
                (0, None),
                (1, Some("vault:backends/claude".into()))
            ]
        );
    }
}
