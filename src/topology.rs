use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use uuid::Uuid;

use crate::backend::Freshness;
use crate::checkpoint::{self, ExecutionState, QueuedTag, Trigger};
use crate::deploy::{self, ControlOp, DeploymentState};
use crate::diagram::{DiagramServer, NoopTopologyObserver, TopologyObserver};
use crate::manager::{self, McpLaunchContext, TopologyMcpContext};
use crate::tmux::flatten_agent_name;
use crate::tmux::DeliveryOptions;
use crate::tmux::TmuxClient;
use crate::webhooks::{Hook, Source};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bytecode {
    pub version: u32,
    pub team: String,
    pub instructions: Vec<Instruction>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Instruction {
    BeginPlan {
        team: String,
    },
    /// A team instantiated by `main`. The container a diagram draws.
    DeclareInstance {
        name: String,
        team: String,
        /// The instance that declared it, empty for one `main` declared.
        #[serde(default)]
        parent: String,
        /// The team's `setup` command, run in this instance's workspace
        /// before any agent launches. Absent when the team declares none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        setup: Option<String>,
    },
    SpawnAgent {
        name: String,
        backend: String,
        #[serde(default)]
        instance: String,
        /// Absent for the whole run, so a program without `per` has the
        /// bytecode it always had.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lifetime: Option<Lifetime>,
        /// `Claude(model = "...")`; absent for the CLI's own default.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// What its team's `env` lines grant it; absent for none.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        env: Vec<EnvVar>,
    },
    DefinePort {
        name: String,
        kind: PortKind,
        #[serde(rename = "type")]
        ty: String,
        /// The type as the program spelled it, when that names an imported
        /// type: `list<Decision>` where `ty` is the expanded refinement.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        declared: Option<String>,
        #[serde(default)]
        delay: Option<u64>,
        #[serde(default)]
        instance: String,
        /// A `physical action`: only the outside schedules it
        /// ([`Inbox::accept`]), and its tag is its arrival (spec §4.4).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        physical: bool,
        /// Who may deliver to it without access to OMAR, as written.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        sources: Vec<Source>,
        /// `// @title` above a physical action.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// `type Decision from "./schemas/decision.json"`: a name for a type the
    /// program imported. Ports carry the expanded type, so this changes
    /// nothing the VM checks; it is how an agent is told `Decision` rather
    /// than the refinement spelled out, and what the schema said about it.
    DefineType {
        name: String,
        #[serde(rename = "type")]
        ty: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
    /// `state round : int = 0`: a value a reaction keeps between
    /// invocations.
    DeclareState {
        name: String,
        #[serde(rename = "type")]
        ty: String,
        initial: Value,
        #[serde(default)]
        instance: String,
        /// For a `context`: the agents whose tasks are handed it before they
        /// run and asked to update it after. Empty for plain state.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        agents: Vec<String>,
        /// How the program says a context should be kept, if it does.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        directive: Option<String>,
    },
    /// A team parameter and the argument its instantiation bound to it.
    DeclareParam {
        name: String,
        #[serde(rename = "type")]
        ty: String,
        value: Value,
        #[serde(default)]
        instance: String,
    },
    /// A trigger the runtime fires itself, from the logical clock.
    DeclareTimer {
        name: String,
        offset: u64,
        period: u64,
        #[serde(default)]
        instance: String,
        /// `shutdown`: fired once at the run's last tag, not by the clock.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        shutdown: bool,
    },
    ConnectPorts {
        source: String,
        target: String,
        /// Absent for a plain connection, which is instantaneous. `Some(0)` is
        /// `after 0` and costs a microstep; larger values are nanoseconds.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delay: Option<u64>,
    },
    InstallReaction {
        id: String,
        agent: String,
        triggers: Vec<String>,
        effects: Vec<String>,
        contract: String,
        prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        /// A Rust body, when the reaction is code rather than a prompt.
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        instance: String,
        /// Nanoseconds one invocation may take before it is given up on.
        /// Absent, it has no deadline.
        #[serde(default)]
        within: Option<u64>,
        /// A Rust body run in the invocation's place once `within` passes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadline_handler: Option<String>,
        /// A shell command `omar_complete` must pass before the completion
        /// is accepted. Tasks only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check: Option<String>,
    },
    CommitPlan,
    /// Opens a mutation plan: what turns the running program into a new one.
    /// Everything below up to `commit_plan` is the diff, removals first; the
    /// rest of the program is left as it was.
    BeginMutation {
        team: String,
    },
    RemoveType {
        name: String,
    },
    RemoveInstance {
        name: String,
    },
    KillAgent {
        name: String,
    },
    RemovePort {
        name: String,
    },
    RemoveTimer {
        name: String,
    },
    RemoveState {
        name: String,
    },
    RemoveParam {
        name: String,
    },
    DisconnectPorts {
        source: String,
        target: String,
    },
    RemoveReaction {
        id: String,
    },
    /// A reaction kept under its id with anything else about it changed.
    UpdateReaction {
        id: String,
        agent: String,
        triggers: Vec<String>,
        effects: Vec<String>,
        contract: String,
        prompt: String,
        #[serde(default)]
        body: Option<String>,
        #[serde(default)]
        instance: String,
        #[serde(default)]
        within: Option<u64>,
        /// A shell command `omar_complete` must pass before the completion
        /// is accepted. Tasks only.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        check: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        deadline_handler: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub enum PortKind {
    Input,
    Output,
    Action,
}

/// What a lifetime counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
pub enum LifetimeUnit {
    /// The agent's own invocations.
    Task,
    /// The tags in which the agent is invoked.
    Tag,
}

/// How long an agent's native conversation lives: `coder : Claude per 5
/// tasks`. An agent without one keeps a single conversation for the whole
/// run. `per task` and `per tag` are counts of one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub struct Lifetime {
    pub unit: LifetimeUnit,
    pub count: u32,
}

impl std::fmt::Display for Lifetime {
    /// As the program spells it, with a count of one left out.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let unit = match self.unit {
            LifetimeUnit::Task => "task",
            LifetimeUnit::Tag => "tag",
        };
        match self.count {
            1 => write!(f, "per {unit}"),
            count => write!(f, "per {count} {unit}s"),
        }
    }
}

/// The bytecode version a program with an agent lifetime carries. Version 1
/// runtimes ignore fields they do not know, so they would read `lifetime` as
/// absent and keep the conversation; the version is what makes them refuse it
/// instead.
pub const LIFETIME_BYTECODE: u32 = 2;

/// The bytecode version a program with a deadline handler carries, for the
/// same reason: an older runtime would drop the handler and fail or skip a
/// tag the program said to handle.
pub const HANDLER_BYTECODE: u32 = 3;

/// The bytecode version a program with an `env` grant carries: an older
/// runtime would start its agents without what the program grants them.
pub const ENV_BYTECODE: u32 = 4;

/// The bytecode version a program with a physical action carries: an older
/// runtime would drop `physical`, accept no event, and end the run at once.
pub const PHYSICAL_BYTECODE: u32 = 5;

/// `env NAME(agent) = vault("id")` or `= "literal"`, as the agent's
/// `spawn_agent` carries it: exactly one of `vault` (the entry's name, never
/// its value) and `value`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, ts_rs::TS)]
#[serde(deny_unknown_fields)]
pub struct EnvVar {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

/// Names a grant may not set, because they steer the agent's process rather
/// than hand it data. omarc's `envDeniedNames` says why each is here.
pub const ENV_DENIED: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "PWD",
    "OLDPWD",
    "TERM",
    "TMPDIR",
    "IFS",
    "ENV",
    "BASH_ENV",
    "CDPATH",
    "PROMPT_COMMAND",
    "SHELLOPTS",
    "BASHOPTS",
    "PS4",
    "NODE_OPTIONS",
    "NODE_PATH",
    "SSH_AUTH_SOCK",
];

/// Prefixes likewise: the dynamic loaders, OMAR's own, tmux's, exported shell
/// functions, and where CLIs find their config and logins.
pub const ENV_DENIED_PREFIXES: &[&str] = &["LD_", "DYLD_", "OMAR_", "TMUX", "BASH_FUNC_", "XDG_"];

/// Vault entries that are OMAR's: its own records, the messaging tokens,
/// backend API keys, which each agent gets only for its own backend, and
/// webhook tokens, which no agent gets.
pub const VAULT_RESERVED: &[&str] = &[
    crate::vault::RESERVED,
    "slack/",
    "backends/",
    crate::webhooks::ENTRIES,
];

/// Whether a program may set `name`: a POSIX name, not a denied one.
fn check_env_var(agent: &str, var: &EnvVar) -> Result<()> {
    let name = &var.name;
    let mut chars = name.chars();
    let valid = chars
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_');
    if !valid {
        bail!("agent '{agent}' has env '{name}', which is not an environment variable name");
    }
    if ENV_DENIED.contains(&name.as_str())
        || ENV_DENIED_PREFIXES.iter().any(|p| name.starts_with(p))
    {
        bail!("agent '{agent}' has env '{name}', which a program may not set");
    }
    match (&var.vault, &var.value) {
        (Some(id), None) => {
            crate::vault::check_name(id)?;
            if let Some(reserved) = VAULT_RESERVED.iter().find(|p| id.starts_with(*p)) {
                bail!("agent '{agent}' has env '{name}' from vault entry '{id}', which is OMAR's own ({reserved}*)");
            }
        }
        (None, Some(_)) => {}
        _ => bail!(
            "agent '{agent}' has env '{name}' with neither or both of a vault entry and a value"
        ),
    }
    Ok(())
}

/// A model name a worker's command line can carry: no space, quote or control
/// character, and not mistakable for a flag. omarc enforces the same.
pub fn valid_model(model: &str) -> bool {
    !model.is_empty()
        && !model.starts_with('-')
        && model
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "._:/@+-[]".contains(c))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentState {
    pub backend: String,
    /// Which instance declared it. Empty only for bytecode that predates
    /// instances being carried through.
    #[serde(default)]
    pub instance: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lifetime: Option<Lifetime>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// What its team's `env` lines grant it, in declaration order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub env: Vec<EnvVar>,
}

/// A team instantiated by `main`, and the team it came from.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InstanceState {
    pub team: String,
    /// Which instance declared it. Empty for a top-level one, and for bytecode
    /// that predates teams being able to instantiate teams.
    #[serde(default)]
    pub parent: String,
    /// The team's `setup` command, run once in this instance's workspace
    /// before any agent of the run launches.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub setup: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PortState {
    pub kind: PortKind,
    #[serde(rename = "type")]
    pub ty: String,
    /// How the program spelled the type, when that differs from `ty`: the
    /// name of an imported type, possibly inside `list` or `option`. The VM
    /// checks `ty`; the agent is told this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<u64>,
    #[serde(default)]
    pub instance: String,
    /// A physical action: scheduled only from outside the run.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub physical: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sources: Vec<Source>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

impl PortState {
    /// Its `from` sources, which `verify` resolved once already.
    pub fn hooks(&self) -> impl Iterator<Item = Hook> + '_ {
        self.sources
            .iter()
            .filter_map(|source| Hook::resolve(source).ok())
    }
}

/// A named type the program imported, kept so an agent can be told the name
/// and what the schema said about it. The VM itself only ever sees `ty`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TypeState {
    #[serde(rename = "type")]
    pub ty: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// `timer t(offset, period)`.
///
/// It occupies the same trigger namespace as ports but is not one: nothing can
/// write to it, and it carries no value of its own beyond the time it fired.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TimerState {
    pub offset: u64,
    /// `0` fires once. Anything else re-arms, forever.
    pub period: u64,
    #[serde(default)]
    pub instance: String,
    /// `shutdown`: fired once, at the run's last tag, and never by the clock.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shutdown: bool,
}

/// A state variable: typed as OMAR's types so its value can be recorded and
/// shown, and starting from a value the program wrote down.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StateVarState {
    #[serde(rename = "type")]
    pub ty: String,
    pub initial: Value,
    #[serde(default)]
    pub instance: String,
    /// A context's sharing agents and directive; see `Instruction::DeclareState`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub agents: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub directive: Option<String>,
}

/// A team parameter with the argument bound to it, which is constant for the
/// life of the run.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParamState {
    #[serde(rename = "type")]
    pub ty: String,
    pub value: Value,
    #[serde(default)]
    pub instance: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectionState {
    pub source: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReactionState {
    pub order: usize,
    pub agent: String,
    #[serde(default)]
    pub instance: String,
    pub triggers: Vec<String>,
    pub effects: Vec<String>,
    pub contract: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// A Rust body, when the reaction is code rather than a prompt.
    #[serde(default)]
    pub body: Option<String>,
    /// Nanoseconds one invocation may take. `None` is no deadline.
    #[serde(default)]
    pub within: Option<u64>,
    /// Run in the invocation's place once `within` passes, with the same
    /// names bound as a body; without one, expiry is read off the contract.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deadline_handler: Option<String>,
    /// A shell command a completion must pass; see `Instruction::InstallReaction`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub check: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VmState {
    pub version: u32,
    pub team: String,
    #[serde(default)]
    pub instances: BTreeMap<String, InstanceState>,
    pub agents: BTreeMap<String, AgentState>,
    #[serde(default)]
    pub timers: BTreeMap<String, TimerState>,
    pub ports: BTreeMap<String, PortState>,
    pub connections: Vec<ConnectionState>,
    pub reactions: BTreeMap<String, ReactionState>,
    #[serde(default)]
    pub state_vars: BTreeMap<String, StateVarState>,
    #[serde(default)]
    pub params: BTreeMap<String, ParamState>,
    /// Named types, by the name the program gave them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub types: BTreeMap<String, TypeState>,
}

pub fn load_bytecode(path: &std::path::Path) -> Result<Bytecode> {
    let bytes = std::fs::read(path)
        .with_context(|| format!("failed to read bytecode {}", path.display()))?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid bytecode JSON in {}", path.display()))
}

/// Compile and load a program a runtime was sent.
///
/// Installed builds find `omarc` beside the `omar` executable or on `PATH`;
/// development builds also recognize the compiler built under `lang/.lake`.
///
/// Every program a runtime compiles arrived as text: a client sent it, with
/// the files it imports, and the runtime wrote them down together. What the
/// program imports is confined to the directory it was written in, so a
/// program sent over the wire cannot read the host's files by naming them.
pub fn load_staged_program(path: &Path) -> Result<Bytecode> {
    load_program_with(path, None)
}

fn load_program_with(path: &Path, compiler: Option<&Path>) -> Result<Bytecode> {
    if path.extension().and_then(|extension| extension.to_str()) != Some("omar") {
        bail!(
            "OMAR programs must use the .omar extension: {}",
            path.display()
        );
    }

    compile_source(path, compiler)
}

/// The schema types a program imports: each `type Name from "path"`, with
/// the path as the program spells it.
///
/// A client reads these from beside the program to send them with it. The
/// compiler is the authority on the syntax; a declaration this scan misses
/// is reported by the runtime as an import it was not sent.
pub fn imports_of(source: &str) -> Vec<(String, String)> {
    let mut imports = Vec::new();
    for line in source.lines() {
        let line = line.split("//").next().unwrap_or_default().trim();
        let Some(rest) = line.strip_prefix("type") else {
            continue;
        };
        if !rest.starts_with(char::is_whitespace) {
            continue;
        }
        let rest = rest.trim_start();
        let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let (name, rest) = rest.split_at(name_end);
        let Some(rest) = rest.trim_start().strip_prefix("from") else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('"') else {
            continue;
        };
        let Some(end) = rest.find('"') else {
            continue;
        };
        imports.push((name.to_string(), rest[..end].to_string()));
    }
    imports
}

/// Whether an import names a file inside the program's own directory: a
/// relative path with no `..` component, as `omarc --local-imports` accepts.
pub fn is_local_import(path: &str) -> bool {
    use std::path::Component;
    if path.is_empty() || path.contains('\\') {
        return false;
    }
    let mut named = false;
    for component in Path::new(path).components() {
        match component {
            Component::Normal(_) => named = true,
            Component::CurDir => {}
            _ => return false,
        }
    }
    named
}

/// The files a program imports, read from beside it and keyed by the path it
/// imports them under, ready to travel with its text to a runtime.
///
/// An import that leaves the program's directory is not read: the runtime
/// refuses it, and says why.
pub fn imported_files(program: &Path, source: &str) -> Result<BTreeMap<String, String>> {
    let directory = program.parent().unwrap_or_else(|| Path::new("."));
    let mut files = BTreeMap::new();
    for (name, import) in imports_of(source) {
        if !is_local_import(&import) {
            continue;
        }
        let text = fs::read_to_string(directory.join(&import)).with_context(|| {
            format!(
                "schema type '{name}' imports '{import}', which is not beside {}",
                program.display()
            )
        })?;
        files.insert(import, text);
    }
    Ok(files)
}

/// Where a program's generated artifacts go.
///
/// A compiler should leave something behind to look at, so the bytecode and
/// the reaction crate land beside the source rather than under `~/.omar`.
/// Lingua Franca's layout: a program in `src/` belongs to the project that
/// contains it, so `src-gen` is that project's, not `src`'s. A program
/// anywhere else is its own project.
pub fn generated_dir(source: &Path) -> PathBuf {
    let stem = source
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "program".to_string());
    let here = source.parent().unwrap_or_else(|| Path::new("."));
    let root = if here.file_name() == Some(std::ffi::OsStr::new("src")) {
        here.parent().unwrap_or(here)
    } else {
        here
    };
    // One directory per program: a `src/` holds many, and they would otherwise
    // fight over a single Cargo.toml.
    root.join("src-gen").join(stem)
}

fn compile_source(source: &Path, compiler: Option<&Path>) -> Result<Bytecode> {
    let generated = generated_dir(source);
    fs::create_dir_all(&generated)
        .with_context(|| format!("failed to create {}", generated.display()))?;
    let stem = source
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "program".to_string());
    // `<project>/foo.omar` and `<project>/src/foo.omar` are different programs
    // that name the same directory. Neither may quietly overwrite the other's
    // bytecode and crate, so the first one to arrive claims it.
    let identity = fs::canonicalize(source).unwrap_or_else(|_| source.to_path_buf());
    let identity = identity.to_string_lossy().into_owned();
    let claim = generated.join(".source");
    // Created rather than written, so two runs arriving together cannot both
    // decide they were first. Whoever loses the create reads what is there.
    match fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&claim)
    {
        Ok(mut file) => file
            .write_all(identity.as_bytes())
            .with_context(|| format!("failed to write {}", claim.display()))?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            let held = read_claim(&claim);
            // Still empty after waiting, so no run is filling it in: one made
            // it and died before it could.
            if held.is_empty() {
                fs::write(&claim, &identity)
                    .with_context(|| format!("failed to write {}", claim.display()))?;
            } else if held != identity {
                bail!(
                    "'{held}' and '{identity}' both generate into {}; rename one of them",
                    generated.display()
                );
            }
        }
        Err(error) => {
            return Err(error).with_context(|| format!("failed to create {}", claim.display()))
        }
    }

    let output_path = generated.join(format!("{stem}.json"));
    // The generated directory belongs to the program, not to one run of it, so
    // two runs compiling at once would otherwise interleave in the same file
    // and one could read what the other half-wrote. Each writes its own, then
    // renames: a reader sees either the old document or a whole new one.
    let draft = generated.join(format!(
        ".{stem}.{}.{}.json",
        std::process::id(),
        DRAFTS.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let compiler = compiler
        .map(Path::to_path_buf)
        .unwrap_or_else(resolve_omarc);

    let output = Command::new(&compiler)
        .arg("--local-imports")
        .arg(source)
        .arg(&draft)
        .output()
        .with_context(|| {
            format!(
                "failed to invoke OMAR compiler '{}'; install omarc beside omar, \
                 add it to PATH, or set OMARC_BIN",
                compiler.display()
            )
        })?;
    if !output.status.success() {
        let _ = fs::remove_file(&draft);
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let details = if stderr.is_empty() { stdout } else { stderr };
        if details.is_empty() {
            bail!("omarc failed with status {}", output.status);
        }
        bail!("omarc failed: {details}");
    }
    fs::rename(&draft, &output_path).with_context(|| {
        format!(
            "failed to move the compiled program into {}",
            output_path.display()
        )
    })?;

    load_bytecode(&output_path)
        .with_context(|| format!("omarc failed to compile {}", source.display()))
}

/// The plan that turns the program at `old` into the one at `new`. The
/// compiler computes it (`omarc --diff`), with the plan function its proofs
/// are about; the runtime checks it before applying anything.
pub fn compile_mutation(old: &Path, new: &Path) -> Result<Bytecode> {
    let plan_path = new
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join(".plan.json");
    let compiler = resolve_omarc();
    let output = Command::new(&compiler)
        .arg("--local-imports")
        .arg("--diff")
        .arg(old)
        .arg(new)
        .arg(&plan_path)
        .output()
        .with_context(|| {
            format!(
                "failed to invoke OMAR compiler '{}'; install omarc beside omar, \
                 add it to PATH, or set OMARC_BIN",
                compiler.display()
            )
        })?;
    if !output.status.success() {
        let _ = fs::remove_file(&plan_path);
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        bail!("omarc failed: {stderr}");
    }
    let plan = load_bytecode(&plan_path);
    let _ = fs::remove_file(&plan_path);
    plan
}

/// The identity in a claim, waiting for it to be written.
///
/// A claim is created and then filled in, so a reader can arrive between the
/// two and find it empty. That is not an abandoned claim — it is a live one,
/// mid-write, and taking it over would let both programs compile into the same
/// directory. Only one that stays empty was left by a run that died.
fn read_claim(path: &Path) -> String {
    let waited = std::time::Instant::now();
    loop {
        let held = fs::read_to_string(path)
            .unwrap_or_default()
            .trim()
            .to_string();
        if !held.is_empty() || waited.elapsed() > Duration::from_secs(2) {
            return held;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Tells one compile's draft from another's in the same process.
static DRAFTS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn resolve_omarc() -> PathBuf {
    if let Some(path) = std::env::var_os("OMARC_BIN") {
        return PathBuf::from(path);
    }

    resolve_build_omarc()
}

pub(crate) fn resolve_build_omarc() -> PathBuf {
    let executable_name = format!("omarc{}", std::env::consts::EXE_SUFFIX);
    if let Ok(current_executable) = std::env::current_exe() {
        if let Some(directory) = current_executable.parent() {
            let sibling = directory.join(&executable_name);
            if sibling.is_file() {
                return sibling;
            }
        }
    }

    let development_compiler = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("lang/.lake/build/bin")
        .join(&executable_name);
    if development_compiler.is_file() {
        return development_compiler;
    }

    PathBuf::from(executable_name)
}

pub fn verify(bytecode: &Bytecode) -> Result<VmState> {
    if !(1..=PHYSICAL_BYTECODE).contains(&bytecode.version) {
        bail!("unsupported bytecode version {}", bytecode.version);
    }
    if !valid_identifier(&bytecode.team) {
        bail!("invalid team name '{}'", bytecode.team);
    }
    if bytecode.instructions.len() < 2 {
        bail!("bytecode plan is incomplete");
    }
    match bytecode.instructions.first() {
        Some(Instruction::BeginPlan { team }) if team == &bytecode.team => {}
        Some(Instruction::BeginPlan { team }) => {
            bail!("plan team '{team}' does not match '{}'", bytecode.team)
        }
        _ => bail!("bytecode must begin with begin_plan"),
    }
    if !matches!(bytecode.instructions.last(), Some(Instruction::CommitPlan)) {
        bail!("bytecode must end with commit_plan");
    }

    let mut state = VmState {
        version: bytecode.version,
        team: bytecode.team.clone(),
        instances: BTreeMap::new(),
        agents: BTreeMap::new(),
        timers: BTreeMap::new(),
        ports: BTreeMap::new(),
        connections: Vec::new(),
        reactions: BTreeMap::new(),
        state_vars: BTreeMap::new(),
        params: BTreeMap::new(),
        types: BTreeMap::new(),
    };
    let mut committed = false;

    for (index, instruction) in bytecode.instructions.iter().enumerate() {
        if committed {
            bail!("instruction {index} appears after commit_plan");
        }
        match instruction {
            Instruction::BeginPlan { .. } if index == 0 => {}
            Instruction::BeginPlan { .. } => bail!("duplicate begin_plan at instruction {index}"),
            Instruction::DeclareInstance {
                name,
                team,
                parent,
                setup,
            } => {
                require_identifier("instance", name)?;
                if team.trim().is_empty() {
                    bail!("instance '{name}' names no team");
                }
                if setup.as_deref().is_some_and(|s| s.trim().is_empty()) {
                    bail!("instance '{name}' has an empty setup command");
                }
                // A parent is declared before its children, so this also
                // rejects a cycle: neither end could be declared first.
                if !parent.is_empty() && !state.instances.contains_key(parent) {
                    bail!("instance '{name}' names undeclared parent '{parent}'");
                }
                if state
                    .instances
                    .insert(
                        name.clone(),
                        InstanceState {
                            team: team.clone(),
                            parent: parent.clone(),
                            setup: setup.clone(),
                        },
                    )
                    .is_some()
                {
                    bail!("duplicate instance '{name}'");
                }
            }
            Instruction::SpawnAgent {
                name,
                backend,
                instance,
                lifetime,
                model,
                env,
            } => {
                check_instance(&state, "agent", name, instance)?;
                if !env.is_empty() && bytecode.version < ENV_BYTECODE {
                    bail!(
                        "agent '{name}' has env grants, which need bytecode version {ENV_BYTECODE}"
                    );
                }
                for (index, var) in env.iter().enumerate() {
                    check_env_var(name, var)?;
                    if env[..index].iter().any(|earlier| earlier.name == var.name) {
                        bail!("agent '{name}' is granted env '{}' twice", var.name);
                    }
                }
                if !env.is_empty() && !needs_agent_process(backend) {
                    bail!("agent '{name}' is a Web agent: it has no process to set env in");
                }
                require_identifier("agent", name)?;
                if backend.trim().is_empty() {
                    bail!("agent '{name}' has an empty backend");
                }
                if let Some(lifetime) = lifetime {
                    if lifetime.count == 0 {
                        bail!("agent '{name}' lifetime must count at least 1");
                    }
                    // Version 1 promises a runtime that predates lifetimes can
                    // run it, and that runtime would keep the conversation.
                    if bytecode.version < LIFETIME_BYTECODE {
                        bail!(
                            "agent '{name}' resets its conversation ({lifetime}), which needs bytecode version {LIFETIME_BYTECODE}"
                        );
                    }
                    // Checked before anything starts: a backend that cannot
                    // promise a fresh conversation must not get the chance to
                    // reuse one.
                    if !crate::backend::by_name(backend).is_some_and(|b| b.fresh_conversation()) {
                        bail!(
                            "agent '{name}' resets its conversation ({lifetime}), but backend '{backend}' cannot start a fresh conversation; supported: {}",
                            crate::backend::fresh_conversation_backends().join(", ")
                        );
                    }
                }
                if let Some(model) = model {
                    if !valid_model(model) {
                        bail!("agent '{name}' has invalid model '{model}'");
                    }
                    if !crate::backend::by_name(backend)
                        .is_some_and(|b| b.model_flag("m").is_some())
                    {
                        bail!(
                            "agent '{name}' sets a model, but backend '{backend}' cannot take one; supported: {}",
                            crate::backend::model_backends().join(", ")
                        );
                    }
                }
                // Agents live in tmux sessions, and qualification is flattened
                // to get there, so two names that differ only by a '.' would
                // land in one session and answer each other's invocations.
                if let Some(clash) = state
                    .agents
                    .keys()
                    .find(|existing| flatten_agent_name(existing) == flatten_agent_name(name))
                {
                    bail!("agents '{clash}' and '{name}' need the same tmux session");
                }
                if state
                    .agents
                    .insert(
                        name.clone(),
                        AgentState {
                            backend: backend.clone(),
                            instance: instance.clone(),
                            lifetime: *lifetime,
                            model: model.clone(),
                            env: env.clone(),
                        },
                    )
                    .is_some()
                {
                    bail!("duplicate agent '{name}'");
                }
            }
            Instruction::DefinePort {
                name,
                kind,
                ty,
                declared,
                delay,
                instance,
                physical,
                sources,
                title,
            } => {
                require_identifier("port", name)?;
                check_instance(&state, "port", name, instance)?;
                if ty.trim().is_empty() {
                    bail!("port '{name}' has an empty type");
                }
                check_type("port", name, ty)?;
                // The spelling is shown to the agent in place of the type, so
                // it has to be the type: every name in it a type this plan
                // defined, expanding to exactly `ty`.
                if let Some(declared) = declared {
                    let definitions: BTreeMap<String, String> = state
                        .types
                        .iter()
                        .map(|(name, defined)| (name.clone(), defined.ty.clone()))
                        .collect();
                    if rename_type(declared, &definitions) != *ty {
                        bail!(
                            "port '{name}' is declared as '{declared}', which is not {}",
                            shown_type(ty)
                        );
                    }
                }
                if delay.is_some() && *kind != PortKind::Action {
                    bail!("only action ports may declare a fixed delay");
                }
                if *physical {
                    if *kind != PortKind::Action {
                        bail!("port '{name}' is physical but is not an action");
                    }
                    if bytecode.version < PHYSICAL_BYTECODE {
                        bail!("action '{name}' is physical, which needs bytecode version {PHYSICAL_BYTECODE}");
                    }
                } else if !sources.is_empty() || title.is_some() {
                    bail!("port '{name}' has sources or a title but is not a physical action");
                }
                for source in sources {
                    let hook = Hook::resolve(source)
                        .with_context(|| format!("physical action '{name}'"))?;
                    if hook.repo().is_some() && ty != "string" {
                        bail!("physical action '{name}': a GitHub delivery arrives as JSON text, so declare it `: string`, not `: {ty}`");
                    }
                }
                if state
                    .ports
                    .insert(
                        name.clone(),
                        PortState {
                            kind: *kind,
                            ty: ty.clone(),
                            declared: declared.clone(),
                            delay: *delay,
                            instance: instance.clone(),
                            physical: *physical,
                            sources: sources.clone(),
                            title: title.clone(),
                        },
                    )
                    .is_some()
                {
                    bail!("duplicate port '{name}'");
                }
            }
            Instruction::DefineType {
                name,
                ty,
                title,
                description,
            } => {
                require_identifier("type", name)?;
                if ty.trim().is_empty() {
                    bail!("type '{name}' has an empty definition");
                }
                check_type("type", name, ty)?;
                if state
                    .types
                    .insert(
                        name.clone(),
                        TypeState {
                            ty: ty.clone(),
                            title: title.clone(),
                            description: description.clone(),
                        },
                    )
                    .is_some()
                {
                    bail!("duplicate type '{name}'");
                }
            }
            Instruction::DeclareState {
                name,
                ty,
                initial,
                instance,
                agents,
                directive,
            } => {
                require_identifier("state", name)?;
                check_instance(&state, "state", name, instance)?;
                if state.ports.contains_key(name) || state.timers.contains_key(name) {
                    bail!("state '{name}' is also a port or timer");
                }
                let starts_well = match ty.as_str() {
                    "int" => initial.is_i64(),
                    "bool" => initial.is_boolean(),
                    "string" => initial.is_string(),
                    other => bail!("state '{name}' has unsupported type '{other}'"),
                };
                if !starts_well {
                    bail!("state '{name}' is {ty} but starts as {initial}");
                }
                // A context is a note its agents read and rewrite: text, and
                // shared only by agents of its own instance.
                if !agents.is_empty() || directive.is_some() {
                    if ty != "string" {
                        bail!("context '{name}' is {ty}; a context is a string");
                    }
                    if agents.is_empty() {
                        bail!("context '{name}' lists no agents");
                    }
                }
                for agent in agents {
                    match state.agents.get(agent) {
                        Some(spec) if spec.instance == *instance => {}
                        _ => bail!("context '{name}' lists '{agent}', which is not an agent of its instance"),
                    }
                }
                let var = StateVarState {
                    ty: ty.clone(),
                    initial: initial.clone(),
                    instance: instance.clone(),
                    agents: agents.clone(),
                    directive: directive.clone(),
                };
                if state.state_vars.insert(name.clone(), var).is_some() {
                    bail!("duplicate state '{name}'");
                }
            }
            Instruction::DeclareParam {
                name,
                ty,
                value,
                instance,
            } => {
                require_identifier("parameter", name)?;
                check_instance(&state, "parameter", name, instance)?;
                // A body names a parameter the way it names a port, so the
                // name has to mean one thing.
                if state.ports.contains_key(name)
                    || state.timers.contains_key(name)
                    || state.state_vars.contains_key(name)
                {
                    bail!("parameter '{name}' is also a port, timer or state");
                }
                let holds = match ty.as_str() {
                    "int" => value.is_i64(),
                    "float" => value.is_f64() || value.is_i64(),
                    "bool" => value.is_boolean(),
                    "string" => value.is_string(),
                    other => bail!("parameter '{name}' has unsupported type '{other}'"),
                };
                if !holds {
                    bail!("parameter '{name}' is {ty} but was given {value}");
                }
                let param = ParamState {
                    ty: ty.clone(),
                    value: value.clone(),
                    instance: instance.clone(),
                };
                if state.params.insert(name.clone(), param).is_some() {
                    bail!("duplicate parameter '{name}'");
                }
            }
            Instruction::DeclareTimer {
                name,
                offset,
                period,
                instance,
                shutdown,
            } => {
                require_identifier("timer", name)?;
                check_instance(&state, "timer", name, instance)?;
                // Triggers are looked up by name in one namespace, so a timer
                // that shadowed a port would silently take its reactions.
                if state.ports.contains_key(name) {
                    bail!("timer '{name}' is also a port; a trigger has one name");
                }
                if *offset == 0 && *period == 0 && !shutdown {
                    bail!("timer '{name}' never fires; give it an offset, a period, or both");
                }
                if state
                    .timers
                    .insert(
                        name.clone(),
                        TimerState {
                            offset: *offset,
                            period: *period,
                            instance: instance.clone(),
                            shutdown: *shutdown,
                        },
                    )
                    .is_some()
                {
                    bail!("duplicate timer '{name}'");
                }
            }
            Instruction::ConnectPorts {
                source,
                target,
                delay,
            } => {
                let source_port = state
                    .ports
                    .get(source)
                    .with_context(|| format!("connection references unknown source '{source}'"))?;
                let target_port = state
                    .ports
                    .get(target)
                    .with_context(|| format!("connection references unknown target '{target}'"))?;
                // Targeting an input is how one instance feeds the next, so it
                // is allowed; the port kinds only have to agree on type.
                if source_port.ty != target_port.ty {
                    bail!("connection type mismatch from '{source}' to '{target}'");
                }
                if target_port.physical {
                    bail!("physical action '{target}' is scheduled from outside the run; a connection cannot write it");
                }
                // omarc refuses an action relaying to a port: the reaction that
                // sets the action writes the port itself. So does the runtime,
                // for bytecode that did not come from omarc.
                if source_port.kind == PortKind::Action && target_port.kind != PortKind::Action {
                    bail!(
                        "connection from action '{source}' to port '{target}'; write '{target}' in the reaction's effects instead"
                    );
                }
                // Nor may an output schedule an action: only a reaction does,
                // so a reaction triggered on the output sets it instead.
                if source_port.kind == PortKind::Output && target_port.kind == PortKind::Action {
                    bail!(
                        "connection from output '{source}' to action '{target}'; an output port cannot schedule an action, so trigger a reaction on '{source}' instead"
                    );
                }
                // What is left with an action at an end targets it (action ->
                // action, input -> action): no connection touches an action.
                if target_port.kind == PortKind::Action {
                    bail!(
                        "connection from '{source}' to action '{target}'; actions are scheduled only by reactions, so have the reaction write '{target}' itself, or connect ports with `after` if a delay is needed"
                    );
                }
                if state
                    .connections
                    .iter()
                    .any(|connection| connection.source == *source && connection.target == *target)
                {
                    bail!("duplicate connection from '{source}' to '{target}'");
                }
                // A port holds one value per tag; a second incoming connection
                // would drop one of the two. omarc rejects it; so does the
                // runtime, for bytecode that did not come from omarc.
                if let Some(other) = state
                    .connections
                    .iter()
                    .find(|connection| connection.target == *target)
                {
                    bail!(
                        "port '{target}' already has an incoming connection from '{}'; a port takes one",
                        other.source
                    );
                }
                state.connections.push(ConnectionState {
                    source: source.clone(),
                    target: target.clone(),
                    delay: *delay,
                });
            }
            Instruction::InstallReaction {
                id,
                agent,
                triggers,
                effects,
                contract,
                prompt,
                title,
                description,
                body,
                instance,
                within,
                deadline_handler,
                check,
            } => {
                let order = state.reactions.len();
                check_instance(&state, "reaction", id, instance)?;
                if deadline_handler.is_some() {
                    if within.is_none() {
                        bail!("reaction '{id}' has a deadline handler but no `within` deadline");
                    }
                    if bytecode.version < HANDLER_BYTECODE {
                        bail!(
                            "reaction '{id}' has a deadline handler, which needs bytecode version {HANDLER_BYTECODE}"
                        );
                    }
                }
                // A body and an agent are exclusive: whichever the source
                // gave, the other is empty.
                if body.is_some() {
                    if !agent.is_empty() || !prompt.is_empty() {
                        bail!("reaction '{id}' has a body, so it names no agent or prompt");
                    }
                } else if !state.agents.contains_key(agent) {
                    bail!("reaction '{id}' references unknown agent '{agent}'");
                }
                if let Some(command) = check {
                    // A body completes by returning, and a direct backend
                    // answers without calling `omar_complete`: neither has a
                    // completion to refuse.
                    if body.is_some() {
                        bail!("reaction '{id}' has a body, so it cannot have a check");
                    }
                    if command.trim().is_empty() {
                        bail!("reaction '{id}' has an empty check command");
                    }
                    if crate::backend::by_name(&state.agents[agent].backend)
                        .is_some_and(|backend| backend.topology_only())
                    {
                        bail!(
                            "reaction '{id}' has a check, but agent '{agent}' answers directly and never calls omar_complete"
                        );
                    }
                }
                for trigger in triggers {
                    if state.timers.contains_key(trigger) {
                        continue;
                    }
                    let port = state.ports.get(trigger).with_context(|| {
                        format!("reaction '{id}' has unknown trigger '{trigger}'")
                    })?;
                    // A reaction may read the output of a team its own team
                    // instantiated — that is how a parent observes what it
                    // contains. Its own output is what it is there to write.
                    if port.kind == PortKind::Output && port.instance == *instance {
                        bail!("reaction '{id}' cannot be triggered by output '{trigger}'");
                    }
                }
                for effect in effects {
                    if state.timers.contains_key(effect) {
                        bail!("reaction '{id}' cannot write to timer '{effect}'");
                    }
                    let port = state.ports.get(effect).with_context(|| {
                        format!("reaction '{id}' has unknown effect '{effect}'")
                    })?;
                    // An input is written only by its instance's parent, the
                    // way a Lingua Franca reaction writes a contained
                    // reactor's input (`-> inner.in`).
                    if port.kind == PortKind::Input
                        && state.instances.get(&port.instance).map(|i| &i.parent) != Some(instance)
                    {
                        bail!("reaction '{id}' cannot affect input '{effect}'");
                    }
                    if port.physical {
                        bail!("physical action '{effect}' is scheduled from outside the run; a reaction cannot write it");
                    }
                }
                if state
                    .reactions
                    .insert(
                        id.clone(),
                        ReactionState {
                            order,
                            instance: instance.clone(),
                            agent: agent.clone(),
                            triggers: triggers.clone(),
                            effects: effects.clone(),
                            contract: contract.clone(),
                            prompt: prompt.clone(),
                            title: title.clone(),
                            description: description.clone(),
                            body: body.clone(),
                            within: *within,
                            deadline_handler: deadline_handler.clone(),
                            check: check.clone(),
                        },
                    )
                    .is_some()
                {
                    bail!("duplicate reaction '{id}'");
                }
            }
            Instruction::CommitPlan => committed = true,
            other => bail!(
                "instruction {index} ({}) belongs to a mutation plan, not a program",
                crate::mutation::op_name(other)
            ),
        }
    }
    reject_causality_loops(&state)?;
    reject_shared_names(&state)?;
    reject_bodies_that_cannot_be_generated(&state)?;
    Ok(state)
}

/// One name, one thing — checked across every namespace at once.
///
/// Each declaration also checks the namespaces filled in before it, which is
/// enough for bytecode in the order the compiler emits. It is not enough in
/// general: `declare_param` before `declare_state` is a collision neither
/// branch is looking for, and the VM's namespace is flat, so the two would
/// both be there under one name. Order is not something a verifier may assume.
fn reject_shared_names(state: &VmState) -> Result<()> {
    let declared = state
        .ports
        .keys()
        .map(|name| ("port", name))
        .chain(state.timers.keys().map(|name| ("timer", name)))
        .chain(state.state_vars.keys().map(|name| ("state", name)))
        .chain(state.params.keys().map(|name| ("parameter", name)));
    let mut seen: BTreeMap<&str, &str> = BTreeMap::new();
    for (kind, name) in declared {
        if let Some(first) = seen.insert(name.as_str(), kind) {
            bail!("'{name}' is declared as both a {first} and a {kind}; a name means one thing");
        }
    }
    Ok(())
}

/// What a code body binds, checked here rather than left to rustc.
///
/// The generated crate declares a local per trigger, effect, state variable and
/// parameter, so a type it cannot carry or a name Rust has taken is an error
/// about the program. Caught at verification, a bad program is refused when it
/// is read; caught at build time it would be admitted and then fail a run.
fn reject_bodies_that_cannot_be_generated(state: &VmState) -> Result<()> {
    let timer_int = "int".to_string();
    for (id, reaction) in &state.reactions {
        // A deadline handler is generated as a body is, binding the same names.
        let what = if reaction.body.is_some() {
            "has a body"
        } else if reaction.deadline_handler.is_some() {
            "has a deadline handler"
        } else {
            continue;
        };
        let mine = |instance: &str| instance == reaction.instance;
        let bound = reaction
            .triggers
            .iter()
            .chain(reaction.effects.iter())
            // A timer carries the timestamp it fired at, so it has no port and
            // is an int — but it is still a local, and still needs a name.
            .map(|name| {
                let ty = state
                    .ports
                    .get(name)
                    .map(|port| &port.ty)
                    .unwrap_or(&timer_int);
                (name, ty)
            })
            .chain(
                state
                    .state_vars
                    .iter()
                    .filter(|(_, var)| mine(&var.instance))
                    .map(|(name, var)| (name, &var.ty)),
            )
            .chain(
                state
                    .params
                    .iter()
                    .filter(|(_, param)| mine(&param.instance))
                    .map(|(name, param)| (name, &param.ty)),
            );

        // A body may read a refined string: what arrives was already checked
        // against the refinement when it was written. It may not write one,
        // because the Rust `String` it would write through admits anything.
        // A handler's writes are checked against their types when it answers,
        // so it may: a fallback decision is what one is for.
        for effect in reaction.effects.iter().filter(|_| reaction.body.is_some()) {
            if let Some(ty) = state.ports.get(effect).map(|port| &port.ty) {
                if is_refined(ty) {
                    bail!(
                        "reaction '{id}' has a body and writes '{effect}', which is \
                         {ty}; a body's String does not enforce the values it admits, \
                         so an enum port is written by a prompt"
                    );
                }
            }
        }

        for (name, ty) in bound {
            if !crate::reaction::supports_type(ty) {
                bail!(
                    "reaction '{id}' {what} and reaches '{name}', which is \
                     {}; a body carries int, float, bool, string, path or bytes",
                    shown_type(ty)
                );
            }
            if let Some(reason) = crate::reaction::reserved_name(name) {
                bail!(
                    "reaction '{id}' {what} and names '{name}', which is \
                     {reason}; a body could not bind it"
                );
            }
            let local = name.rsplit('.').next().unwrap_or(name);
            if local == "_" {
                bail!(
                    "reaction '{id}' {what} and names '{name}'; '_' discards \
                     a value rather than naming one, so a body cannot read or write it"
                );
            }
        }
    }
    Ok(())
}

/// Ports a value written to `port` reaches without any logical delay.
///
/// A write incurs the target's own fixed delay, and a connection adds its own,
/// so a hop is instantaneous only when both are zero. Following those hops is
/// what says which reactions must be ordered against each other at one tag.
fn zero_delay_reach(state: &VmState, port: &str) -> BTreeSet<String> {
    let mut reached = BTreeSet::new();
    if !port_delay(state, port).is_instant() {
        return reached;
    }
    let mut frontier = vec![port.to_string()];
    while let Some(name) = frontier.pop() {
        if !reached.insert(name.clone()) {
            continue;
        }
        for connection in &state.connections {
            if connection.source != name {
                continue;
            }
            let hop = connection_delay(connection)
                .then(port_delay(state, &connection.target))
                .unwrap_or(Delay::MICROSTEP);
            if hop.is_instant() {
                frontier.push(connection.target.clone());
            }
        }
    }
    reached
}

/// Reaction ids that must run after `id` at a tag it fires in.
///
/// Instantaneous data dependencies order producers before consumers. Reactions
/// in the same team instance also follow definition order, even on different
/// agents: they share a workspace. Shared agents and output ports retain their
/// ordering constraints across instances.
pub fn must_follow(state: &VmState, id: &str) -> BTreeSet<String> {
    let Some(reaction) = state.reactions.get(id) else {
        return BTreeSet::new();
    };
    // A chain establishes the total order without materializing every
    // transitive pair (quadratic storage for large team instances).
    let next_in_instance = state
        .reactions
        .iter()
        .filter(|(_, other)| other.instance == reaction.instance && other.order > reaction.order)
        .min_by_key(|(_, other)| other.order)
        .map(|(id, _)| id.as_str());
    // An action carries a microstep even at zero delay, so writing one settles
    // nothing at this tag and orders nobody.
    let instant_writes: BTreeSet<String> = reaction
        .effects
        .iter()
        .flat_map(|effect| zero_delay_reach(state, effect))
        .collect();
    state
        .reactions
        .iter()
        .filter(|(other, _)| other.as_str() != id)
        .filter(|(other, state_of)| {
            let reads = state_of
                .triggers
                .iter()
                .any(|trigger| instant_writes.contains(trigger));
            let shares_port = state_of
                .effects
                .iter()
                .any(|effect| reaction.effects.contains(effect));
            // A reaction has no agent, so two of them share nothing here.
            let shares_agent = !reaction.agent.is_empty() && state_of.agent == reaction.agent;
            let shares_instance = state_of.instance == reaction.instance;
            // Definition order serializes a team's invocations; data
            // dependencies must agree with it or verification rejects a cycle.
            reads
                || next_in_instance == Some(other.as_str())
                || (!shares_instance
                    && (shares_port || shares_agent)
                    && state_of.order > reaction.order)
        })
        .map(|(other, _)| other.clone())
        .collect()
}

/// A cycle in that ordering is a tag that cannot be scheduled.
///
/// Every hop in it is instantaneous, so each reaction would have to run before
/// the other at one tag. Lingua Franca rejects the same shape for the same
/// reason. A loop through an action is not one: an action carries a microstep,
/// so the second firing is at a later tag and the order is decided by time
/// rather than by precedence.
fn reject_causality_loops(state: &VmState) -> Result<()> {
    let mut colour: BTreeMap<&str, u8> = state
        .reactions
        .keys()
        .map(|id| (id.as_str(), 0u8))
        .collect();
    let edges: BTreeMap<String, BTreeSet<String>> = state
        .reactions
        .keys()
        .map(|id| (id.clone(), must_follow(state, id)))
        .collect();

    // Iterative depth-first search: a topology can nest deeply enough that
    // recursion is a stack overflow rather than a compile error.
    for root in state.reactions.keys() {
        if colour[root.as_str()] != 0 {
            continue;
        }
        let mut path: Vec<String> = Vec::new();
        let mut stack: Vec<(String, bool)> = vec![(root.clone(), false)];
        while let Some((id, leaving)) = stack.pop() {
            if leaving {
                colour.insert(state.reactions.get_key_value(&id).unwrap().0.as_str(), 2);
                path.pop();
                continue;
            }
            match colour[id.as_str()] {
                1 => {
                    let from = path.iter().position(|step| *step == id).unwrap_or(0);
                    let mut cycle: Vec<&str> = path[from..].iter().map(String::as_str).collect();
                    cycle.push(&id);
                    bail!(
                        "causality loop: {} — every hop is instantaneous, so none of these can run first",
                        cycle.join(" -> ")
                    );
                }
                2 => continue,
                _ => {}
            }
            colour.insert(state.reactions.get_key_value(&id).unwrap().0.as_str(), 1);
            path.push(id.clone());
            stack.push((id.clone(), true));
            for next in edges.get(&id).into_iter().flatten() {
                if colour[next.as_str()] != 2 {
                    stack.push((next.clone(), false));
                }
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Default)]
struct InvocationRecord {
    id: u64,
    team: String,
    agent: String,
    reaction: String,
    contract: String,
    allowed_effects: BTreeMap<String, String>,
    /// What the reaction was triggered by, and the instruction as the agent
    /// would read it. An agent in a pane is handed both in its prompt; a human
    /// has no pane, so the record is where a panel reads them from.
    trigger_values: BTreeMap<String, Value>,
    /// Its instance's state as the invocation found it, and each variable's
    /// type. Every task of an instance may read and write that instance's
    /// state: its reactions run one at a time in declaration order, so no
    /// two of them hold it at once.
    state_values: BTreeMap<String, Value>,
    state_types: BTreeMap<String, String>,
    /// The contexts its agent shares, with their directives, and every
    /// context of the instance; see `InvocationSpec`.
    contexts: BTreeMap<String, Option<String>>,
    context_names: BTreeSet<String>,
    prompt: String,
    writes: BTreeMap<String, Value>,
    completed: bool,
    /// What `omar_complete` runs before accepting, if the task has a check.
    check: Option<CheckPlan>,
    /// The key of the worker attempt an agent that resets its conversation was started
    /// for. Only a call carrying it may answer; `None` for every other agent.
    attempt: Option<String>,
    /// Set while a retry replaces the worker: no call may answer it, so the
    /// old worker cannot slip an answer in before the new one has it.
    restarting: bool,
    /// Whether its agent was asked to finish it with a reply.
    by_reply: bool,
}

/// A task's completion check, and where and until when it runs.
#[derive(Debug, Clone)]
struct CheckPlan {
    command: String,
    /// The instance workspace: the check's cwd, as it is the worker's.
    worktree: PathBuf,
    temp: PathBuf,
    /// The invocation's deadline, which bounds the check too. Set once, by the
    /// wait for the answer, from the instant that wait measures `within` from,
    /// so the check and the task share one end. Until then a check runs
    /// unbounded: the wait's expiry cancels it just the same.
    deadline: Option<Instant>,
    /// The tag the task runs in, which its check runs are logged under.
    tag: (u64, u64),
}

/// Told of each check run: the reaction, the task id, its tag and the run.
type CheckSink = Box<dyn Fn(&str, u64, (u64, u64), &crate::check::CheckRun) + Send + Sync>;

/// One invocation waiting to be answered, as a panel needs to draw it.
///
/// Only what the invocation already scopes: the values fed in, and the ports
/// this reaction may write with their types. Nothing else in the run is
/// reachable from here, because nothing else was wired to it.
#[derive(Debug, Serialize, Deserialize)]
struct PendingInvocation {
    task_id: u64,
    reaction: String,
    contract: String,
    prompt: String,
    trigger_values: BTreeMap<String, Value>,
    allowed_effects: BTreeMap<String, String>,
    /// Its instance's state, which it may also write, and each one's type.
    #[serde(default)]
    state: BTreeMap<String, Value>,
    #[serde(default)]
    state_types: BTreeMap<String, String>,
    /// The contexts its agent shares: each one's directive and value.
    #[serde(default)]
    contexts: BTreeMap<String, Value>,
    /// Whether its agent was asked to finish it with a reply.
    #[serde(default)]
    by_reply: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct SetPortArgs {
    task_id: u64,
    port: String,
    value: Value,
}

/// A write to the team's state, which is not a port and has its own tool so
/// an agent never mistakes one for the other.
#[derive(Debug, Serialize, Deserialize)]
struct SetStateArgs {
    task_id: u64,
    name: String,
    value: Value,
}

#[derive(Debug, Serialize, Deserialize)]
struct CompleteArgs {
    task_id: u64,
    /// Contexts the agent shares and leaves as they were. Every one it shares
    /// must be set with `omar_set_state` in this invocation or named here.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    keep: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum InvocationCommand {
    SetPort(SetPortArgs),
    SetState(SetStateArgs),
    Complete(CompleteArgs),
    /// What this agent owes right now. An agent in a pane is told; a human has
    /// to be able to ask, because a panel can be opened at any time and a
    /// reload must not lose the invocation.
    Pending,
}

#[derive(Debug, Serialize, Deserialize)]
struct InvocationRequest {
    token: String,
    team: String,
    agent: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    attempt: Option<String>,
    command: InvocationCommand,
}

#[derive(Debug, Serialize, Deserialize)]
struct InvocationResponse {
    result: Option<Value>,
    error: Option<String>,
}

struct InvocationEntry {
    record: InvocationRecord,
    completion: Option<mpsc::SyncSender<BTreeMap<String, Value>>>,
    /// Set when the invocation is removed, so a running check is killed.
    cancel: Arc<AtomicBool>,
    /// Whether a check is running, which freezes the writes it is judging.
    checking: Arc<AtomicBool>,
}

#[derive(Clone, Default)]
struct InvocationRegistry {
    evidence_directory: Option<PathBuf>,
    entries: Arc<Mutex<BTreeMap<u64, InvocationEntry>>>,
    on_check: Arc<std::sync::OnceLock<CheckSink>>,
    /// A hard stop ended the run: nothing more may be invoked.
    aborted: Arc<AtomicBool>,
}

/// The effect a `set_port` call names, and its type.
///
/// Effects are instance-qualified (`faq.objection`), but a prompt names its
/// ports bare (`$(objection)`), and small models copy that form. A bare name
/// that matches the last segment of exactly one effect means that effect;
/// anything else is an error naming the ports that would have worked, so the
/// agent can correct itself instead of retrying the same name.
fn resolve_effect_port<'a>(
    allowed: &'a BTreeMap<String, String>,
    port: &str,
) -> Result<(&'a String, &'a String)> {
    if let Some(entry) = resolve_name(allowed, port) {
        return Ok(entry);
    }
    let names: Vec<&str> = allowed.keys().map(String::as_str).collect();
    bail!(
        "port '{}' is not an effect of this invocation; valid ports: {}",
        port,
        names.join(", ")
    )
}

/// `name` exactly, or the one entry whose last segment it is.
fn resolve_name<'a>(
    names: &'a BTreeMap<String, String>,
    name: &str,
) -> Option<(&'a String, &'a String)> {
    if let Some(entry) = names.get_key_value(name) {
        return Some(entry);
    }
    let mut matches = names
        .iter()
        .filter(|(full, _)| full.ends_with(&format!(".{name}")));
    match (matches.next(), matches.next()) {
        (Some(entry), None) => Some(entry),
        _ => None,
    }
}

impl InvocationRegistry {
    fn register(
        &self,
        record: InvocationRecord,
    ) -> Result<mpsc::Receiver<BTreeMap<String, Value>>> {
        let id = record.id;
        let (completion, receiver) = mpsc::sync_channel(1);
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("invocation registry lock poisoned"))?;
        // Checked under the lock `abort` drains, so no invocation slips in
        // after it and waits on an agent that is being killed.
        if self.aborted.load(Ordering::Acquire) {
            bail!("invocation {id} abandoned by a hard stop");
        }
        if entries.contains_key(&id) {
            bail!("duplicate invocation '{id}'");
        }
        entries.insert(
            id,
            InvocationEntry {
                record,
                completion: Some(completion),
                cancel: Arc::default(),
                checking: Arc::default(),
            },
        );
        Ok(receiver)
    }

    /// Where each check run is reported. Set once, before agents are told of
    /// any invocation.
    fn trace_complete(&self, task_id: u64) {
        crate::trace::runtime_call(
            self.evidence_directory.as_deref(),
            task_id,
            "omar_complete",
            None,
        );
    }

    fn set_check_sink(&self, sink: CheckSink) {
        let _ = self.on_check.set(sink);
    }

    /// Report a check that ran in a team's sandbox: its worker sends the runs
    /// back with the invocation's result.
    fn report_check(
        &self,
        reaction: &str,
        task_id: u64,
        tag: (u64, u64),
        run: &crate::check::CheckRun,
    ) {
        if let Some(sink) = self.on_check.get() {
            sink(reaction, task_id, tag, run);
        }
    }

    /// Forget an invocation. A check still running for it is killed first, so
    /// nothing it started outlives the invocation.
    fn remove(&self, task_id: &u64) {
        let removed = match self.entries.lock() {
            Ok(mut entries) => entries.remove(task_id),
            Err(_) => None,
        };
        if let Some(entry) = removed {
            entry.cancel.store(true, Ordering::Release);
            let give_up = Instant::now() + Duration::from_secs(5);
            while entry.checking.load(Ordering::Acquire) && Instant::now() < give_up {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }

    /// An operator's hard stop: every waiting invocation is dropped, which
    /// disconnects its completion so the wait for it ends now with an error,
    /// and none may be registered after.
    fn abort(&self) {
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.aborted.store(true, Ordering::Release);
        entries.clear();
    }

    /// A retry replaced the invocation's worker: what the old one buffered
    /// is dropped, and only the new one's attempt may answer it.
    /// Decided under the lock, so it is one or the other: an invocation
    /// already answered keeps its answer and is not restarted (`false`);
    /// otherwise no call may answer it until `restarted`.
    fn restarting(&self, task_id: &u64) -> Result<bool> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("invocation registry lock poisoned"))?;
        let entry = entries
            .get_mut(task_id)
            .with_context(|| format!("unknown task_id {task_id}"))?;
        // A check judging the writes is an agent that answered: replacing its
        // worker would clear what the check is judging.
        if entry.record.completed || entry.checking.load(Ordering::Acquire) {
            return Ok(false);
        }
        entry.record.restarting = true;
        entry.record.writes.clear();
        Ok(true)
    }

    fn restarted(&self, task_id: &u64, attempt: Option<String>) -> Result<()> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("invocation registry lock poisoned"))?;
        let entry = entries
            .get_mut(task_id)
            .with_context(|| format!("unknown task_id {task_id}"))?;
        if attempt.is_some() {
            entry.record.attempt = attempt;
        }
        entry.record.restarting = false;
        Ok(())
    }

    /// Bound a task's check by `deadline`, when the wait for its answer ends.
    fn set_check_deadline(&self, task_id: &u64, deadline: Instant) {
        if let Ok(mut entries) = self.entries.lock() {
            if let Some(check) = entries
                .get_mut(task_id)
                .and_then(|entry| entry.record.check.as_mut())
            {
                check.deadline = Some(deadline);
            }
        }
    }

    /// Whether this invocation has already been answered.
    ///
    /// Delivery needs this because an agent that reads its pane a line at a
    /// time answers before the submit, leaving the terminal with no change to
    /// show for it. An entry that has gone counts as answered: there is
    /// nothing left to deliver to either way. So does one whose check is
    /// running: its agent is blocked in `omar_complete`, not stalled.
    fn answered(&self, task_id: &u64) -> bool {
        match self.entries.lock() {
            Ok(entries) => entries.get(task_id).is_none_or(|entry| {
                entry.record.completed || entry.checking.load(Ordering::Acquire)
            }),
            // A poisoned lock is not evidence of an answer, and claiming one
            // would turn a lost delivery into a silent hang.
            Err(_) => false,
        }
    }

    fn execute(
        &self,
        team: &str,
        agent: &str,
        attempt: Option<&str>,
        command: InvocationCommand,
    ) -> Result<Value> {
        let mut entries = self
            .entries
            .lock()
            .map_err(|_| anyhow::anyhow!("invocation registry lock poisoned"))?;
        match command {
            InvocationCommand::SetPort(args) => {
                let invocation = entries
                    .get_mut(&args.task_id)
                    .with_context(|| format!("unknown task_id {}", args.task_id))?;
                validate_invocation_owner(team, agent, attempt, &invocation.record)?;
                if invocation.record.completed {
                    bail!("invocation '{}' is already complete", invocation.record.id);
                }
                if invocation.checking.load(Ordering::Acquire) {
                    bail!("the completion check is running; wait for its result before changing writes");
                }
                if resolve_name(&invocation.record.state_types, &args.port).is_some() {
                    bail!(
                        "'{}' is the team's state, not a port; set it with omar_set_state",
                        args.port
                    );
                }
                let (port, ty) =
                    resolve_effect_port(&invocation.record.allowed_effects, &args.port)?;
                let (port, ty) = (port.clone(), ty.clone());
                validate_value(&ty, &args.value)
                    .with_context(|| format!("invalid value for port '{}'", port))?;
                invocation.record.writes.insert(port.clone(), args.value);
                crate::trace::runtime_call(
                    self.evidence_directory.as_deref(),
                    args.task_id,
                    "omar_set_port",
                    Some(&port),
                );
                Ok(json!({"status":"buffered","port":port}))
            }
            // Any state of the invocation's own instance: its reactions run
            // one at a time, so no contract needs to say who may write it.
            InvocationCommand::SetState(args) => {
                let invocation = entries
                    .get_mut(&args.task_id)
                    .with_context(|| format!("unknown task_id {}", args.task_id))?;
                validate_invocation_owner(team, agent, attempt, &invocation.record)?;
                if invocation.record.completed {
                    bail!("invocation '{}' is already complete", invocation.record.id);
                }
                if invocation.checking.load(Ordering::Acquire) {
                    bail!("the completion check is running; wait for its result before changing writes");
                }
                let state = &invocation.record.state_types;
                let Some((name, ty)) = resolve_name(state, &args.name) else {
                    if state.is_empty() {
                        bail!("this task's team declares no state");
                    }
                    let names: Vec<&str> = state.keys().map(String::as_str).collect();
                    bail!(
                        "'{}' is not a state of this task's team; its state: {}",
                        args.name,
                        names.join(", ")
                    );
                };
                let (name, ty) = (name.clone(), ty.clone());
                validate_value(&ty, &args.value)
                    .with_context(|| format!("invalid value for state '{name}'"))?;
                if invocation.record.context_names.contains(&name) {
                    check_context_size(&name, &args.value)?;
                }
                invocation.record.writes.insert(name.clone(), args.value);
                Ok(json!({"status":"buffered","state":name}))
            }
            InvocationCommand::Pending => {
                let pending: Vec<PendingInvocation> = entries
                    .values()
                    .filter(|entry| {
                        !entry.record.completed
                            && entry.record.team == team
                            && entry.record.agent == agent
                            && (entry.record.attempt.is_none()
                                || entry.record.attempt.as_deref() == attempt)
                    })
                    .map(|entry| PendingInvocation {
                        task_id: entry.record.id,
                        reaction: entry.record.reaction.clone(),
                        contract: entry.record.contract.clone(),
                        prompt: entry.record.prompt.clone(),
                        trigger_values: entry.record.trigger_values.clone(),
                        allowed_effects: entry.record.allowed_effects.clone(),
                        state: entry.record.state_values.clone(),
                        state_types: entry.record.state_types.clone(),
                        contexts: context_view(&entry.record.contexts, &entry.record.state_values),
                        by_reply: entry.record.by_reply,
                    })
                    .collect();
                Ok(json!({ "pending": pending }))
            }
            InvocationCommand::Complete(args) => {
                let invocation = entries
                    .get_mut(&args.task_id)
                    .with_context(|| format!("unknown task_id {}", args.task_id))?;
                validate_invocation_owner(team, agent, attempt, &invocation.record)?;
                if invocation.record.completed {
                    return Ok(json!({"status":"already_complete"}));
                }
                // Refused rather than failed: the invocation stays open, so
                // the agent can set or keep what it missed in the same task.
                check_contexts_kept(&invocation.record, &args.keep)?;
                // State is the instance's, not the contract's: any task may
                // leave it as it was or change it.
                let effects: BTreeMap<_, _> = invocation
                    .record
                    .writes
                    .iter()
                    .filter(|(name, _)| !invocation.record.state_types.contains_key(*name))
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect();
                // No call takes a write back, so an agent that set both of
                // `(a | b)` would be refused whatever it did next.
                let mut why = String::new();
                for ports in conflicts(&invocation.record.contract, &effects)? {
                    why += &format!("only one of {} may be set; ", ports.join(", "));
                    let writes = &mut invocation.record.writes;
                    writes.retain(|port, _| !ports.contains(port));
                }
                if !why.is_empty() {
                    bail!("{why}none of them was kept, so set one and complete again");
                }
                validate_contract(&invocation.record.contract, &effects).with_context(|| {
                    format!(
                        "reaction '{}' invocation '{}' failed",
                        invocation.record.reaction, invocation.record.id
                    )
                })?;
                let writes = invocation.record.writes.clone();
                let Some(plan) = invocation.record.check.clone() else {
                    let result = release(invocation, writes);
                    if result.is_ok() {
                        self.trace_complete(args.task_id);
                    }
                    return result;
                };
                if invocation.checking.swap(true, Ordering::AcqRel) {
                    bail!("the completion check is already running");
                }
                let task_id = invocation.record.id;
                let reaction = invocation.record.reaction.clone();
                let cancel = invocation.cancel.clone();
                let checking = invocation.checking.clone();
                // The check can take as long as the task's deadline, so it
                // runs without the registry: other invocations keep answering.
                drop(entries);
                let run = run_check(&plan, task_id, &reaction, &effects, &cancel);
                self.report_check(&reaction, task_id, plan.tag, &run);
                let mut entries = self
                    .entries
                    .lock()
                    .map_err(|_| anyhow::anyhow!("invocation registry lock poisoned"))?;
                let result = match entries.get_mut(&task_id) {
                    // What the check judged, not what the record holds now.
                    Some(invocation) if run.passed() => release(invocation, writes),
                    Some(_) => Err(anyhow::anyhow!("{}", refusal(&run))),
                    None => Err(anyhow::anyhow!("invocation is no longer active")),
                };
                // Freeze writes until the result is committed under the lock.
                // Also wake remove() if it cancelled this invocation meanwhile.
                checking.store(false, Ordering::Release);
                if result.is_ok() {
                    self.trace_complete(task_id);
                }
                result
            }
        }
    }
}

/// Accept a completion: its writes are released to the run.
fn release(invocation: &mut InvocationEntry, writes: BTreeMap<String, Value>) -> Result<Value> {
    invocation.record.completed = true;
    let completion = invocation
        .completion
        .take()
        .context("invocation completion channel is unavailable")?;
    completion
        .send(writes)
        .map_err(|_| anyhow::anyhow!("invocation is no longer active"))?;
    let mut answer = json!({"status":"complete"});
    if invocation.record.by_reply {
        answer["next_time"] = json!(REPLY_NEXT_TIME);
    }
    Ok(answer)
}

/// Run a task's check with the worker's environment (OMAR's own, as the worker
/// inherits it, with the same `OMAR_WORKTREE`, `OMAR_TEMP` and `TMPDIR`) plus the
/// task and the ports it has written so far (not its state). They go in a JSON file,
/// `OMAR_EFFECTS`, rather than variables: a value can be larger than the environment allows.
fn run_check(
    plan: &CheckPlan,
    task_id: u64,
    reaction: &str,
    ports: &BTreeMap<String, Value>,
    cancel: &AtomicBool,
) -> crate::check::CheckRun {
    let effects = plan.temp.join(format!("omar-effects-{task_id}.json"));
    let env = vec![
        (
            "OMAR_WORKTREE".to_string(),
            plan.worktree.display().to_string(),
        ),
        ("OMAR_TEMP".to_string(), plan.temp.display().to_string()),
        ("TMPDIR".to_string(), plan.temp.display().to_string()),
        ("OMAR_TASK_ID".to_string(), task_id.to_string()),
        ("OMAR_REACTION".to_string(), reaction.to_string()),
        ("OMAR_EFFECTS".to_string(), effects.display().to_string()),
    ];
    let written = fs::create_dir_all(&plan.temp)
        .and_then(|_| fs::write(&effects, serde_json::to_vec(ports).unwrap_or_default()));
    let run = match written {
        Ok(()) => {
            let deadline = plan.deadline.unwrap_or_else(|| Instant::now() + NEVER);
            crate::check::run(&plan.command, &plan.worktree, &env, deadline, cancel)
        }
        Err(error) => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |elapsed| elapsed.as_millis() as u64);
            crate::check::CheckRun {
                started_ms: now,
                ended_ms: now,
                outcome: crate::check::CheckOutcome::Failed,
                exit_code: None,
                output: format!("could not write {}: {error}", effects.display()),
                truncated: false,
            }
        }
    };
    let _ = fs::remove_file(&effects);
    run
}

/// What the agent is told when its completion is refused: the check's output
/// and that its writes stand, so it can fix the cause and call again.
fn refusal(run: &crate::check::CheckRun) -> String {
    use crate::check::CheckOutcome;
    let (headline, next) = match (run.outcome, run.exit_code) {
        // The task is over: nothing the agent does now is kept.
        (CheckOutcome::TimedOut, _) => (
            "completion refused: the check was still running at the task's deadline and was killed".to_string(),
            "The task has expired; any further work on it is discarded.",
        ),
        (CheckOutcome::Cancelled, _) => (
            "completion refused: the invocation ended".to_string(),
            "The task has ended; any further work on it is discarded.",
        ),
        (_, code) => (
            code.map_or_else(
                || "completion refused: the check failed".to_string(),
                |code| format!("completion refused: the check failed (exit {code})"),
            ),
            "The task is still open and your writes are kept; fix the cause, change any writes, then call omar_complete again, which re-runs the check.",
        ),
    };
    let truncated = if run.truncated {
        format!(" [only the last {} bytes]", crate::check::OUTPUT_LIMIT)
    } else {
        String::new()
    };
    format!(
        "{headline}. {next}\n--- check output{truncated} ---\n{}",
        run.output
    )
}

struct InvocationServer {
    endpoint: String,
    token: String,
    registry: InvocationRegistry,
    shutdown: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}

impl InvocationServer {
    fn start() -> Result<Self> {
        Self::start_with_evidence(None)
    }

    fn start_with_evidence(directory: Option<&Path>) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0))
            .context("failed to bind topology invocation service")?;
        let endpoint = listener.local_addr()?.to_string();
        let token = Uuid::new_v4().to_string();
        let registry = InvocationRegistry {
            evidence_directory: directory.map(Path::to_owned),
            ..Default::default()
        };
        let thread_registry = registry.clone();
        let thread_token = token.clone();
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = shutdown.clone();
        let thread = thread::spawn(move || {
            for connection in listener.incoming() {
                if thread_shutdown.load(Ordering::Acquire) {
                    break;
                }
                match connection {
                    // One thread each: a completion waits on its check, and the
                    // other invocations must keep answering meanwhile.
                    Ok(stream) => {
                        let token = thread_token.clone();
                        let registry = thread_registry.clone();
                        thread::spawn(move || {
                            let _ = serve_invocation_connection(stream, &token, &registry);
                        });
                    }
                    Err(_) if thread_shutdown.load(Ordering::Acquire) => break,
                    Err(_) => continue,
                }
            }
        });
        Ok(Self {
            endpoint,
            token,
            registry,
            shutdown,
            thread: Some(thread),
        })
    }
}

impl Drop for InvocationServer {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(&self.endpoint);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn serve_invocation_connection(
    mut stream: TcpStream,
    token: &str,
    registry: &InvocationRegistry,
) -> Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut request_line = String::new();
    BufReader::new(stream.try_clone()?).read_line(&mut request_line)?;
    let response = match serde_json::from_str::<InvocationRequest>(&request_line) {
        Ok(request) if request.token == token => {
            match registry.execute(
                &request.team,
                &request.agent,
                request.attempt.as_deref(),
                request.command,
            ) {
                Ok(result) => InvocationResponse {
                    result: Some(result),
                    error: None,
                },
                Err(error) => InvocationResponse {
                    result: None,
                    error: Some(format!("{error:#}")),
                },
            }
        }
        Ok(_) => InvocationResponse {
            result: None,
            error: Some("invalid topology invocation token".into()),
        },
        Err(error) => InvocationResponse {
            result: None,
            error: Some(format!("invalid topology invocation request: {error}")),
        },
    };
    serde_json::to_writer(&mut stream, &response)?;
    writeln!(stream)?;
    Ok(())
}

fn send_invocation_command(
    context: &TopologyMcpContext,
    command: InvocationCommand,
) -> Result<Value> {
    let mut stream = TcpStream::connect(&context.endpoint)
        .with_context(|| format!("topology runtime '{}' is unavailable", context.endpoint))?;
    // A completion may wait on the task's check, which the service bounds by
    // the task's deadline; 24h is the Codex tool_timeout_sec. Everything else
    // answers at once.
    let read_timeout = match command {
        InvocationCommand::Complete(_) => {
            Duration::from_secs(crate::backend::MCP_TOOL_TIMEOUT_SEC.into())
        }
        _ => Duration::from_secs(5),
    };
    stream.set_read_timeout(Some(read_timeout))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let request = InvocationRequest {
        token: context.token.clone(),
        team: context.team.clone(),
        agent: context.agent.clone(),
        attempt: context.attempt.as_ref().map(|attempt| attempt.key.clone()),
        command,
    };
    serde_json::to_writer(&mut stream, &request)?;
    writeln!(stream)?;
    let mut response_line = String::new();
    BufReader::new(stream).read_line(&mut response_line)?;
    let response: InvocationResponse =
        serde_json::from_str(&response_line).context("invalid response from topology runtime")?;
    match (response.result, response.error) {
        (Some(result), None) => Ok(result),
        (_, Some(error)) => Err(anyhow::anyhow!(error)),
        _ => bail!("topology runtime returned an empty response"),
    }
}

pub(crate) fn write_json_atomic(path: &Path, value: &impl Serialize) -> Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".{}.tmp", Uuid::new_v4()));
    // Run records keep a run's vault values as `[secret NAME]`.
    fs::write(
        &tmp,
        crate::redact::bytes(&serde_json::to_vec_pretty(value)?),
    )?;
    fs::rename(&tmp, path)?;
    Ok(())
}

pub(crate) fn mcp_set_port(context: &TopologyMcpContext, arguments: Value) -> Result<Value> {
    send_invocation_command(
        context,
        InvocationCommand::SetPort(serde_json::from_value(arguments)?),
    )
}

pub(crate) fn mcp_set_state(context: &TopologyMcpContext, arguments: Value) -> Result<Value> {
    send_invocation_command(
        context,
        InvocationCommand::SetState(serde_json::from_value(arguments)?),
    )
}

/// `effects` sets each port as `omar_set_port` does, then completes. A refused
/// value ends the call there, so nothing is completed and the agent reads why
/// in the same answer: sent as two calls in one step, the completion would go
/// through without the effect.
pub(crate) fn mcp_complete(context: &TopologyMcpContext, mut arguments: Value) -> Result<Value> {
    let effects = arguments
        .as_object_mut()
        .and_then(|arguments| arguments.remove("effects"))
        .filter(|effects| !effects.is_null());
    let complete: CompleteArgs = serde_json::from_value(arguments)?;
    if let Some(effects) = effects {
        let effects: BTreeMap<String, Value> =
            serde_json::from_value(effects).context("effects maps each port to its value")?;
        for (port, value) in effects {
            let write = SetPortArgs {
                task_id: complete.task_id,
                port,
                value,
            };
            send_invocation_command(context, InvocationCommand::SetPort(write))
                .map_err(|error| anyhow::anyhow!("not complete: {error:#}"))?;
        }
    }
    send_invocation_command(context, InvocationCommand::Complete(complete))
}

/// A reply without the code fence some models put JSON in, which may name the
/// language.
pub(crate) fn without_fence(reply: &str) -> &str {
    let reply = reply.trim().trim_matches('`');
    let label = reply
        .get(..4)
        .is_some_and(|l| l.eq_ignore_ascii_case("json"));
    if label { &reply[4..] } else { reply }.trim()
}

/// What a `reply` gives the task it is to finish: its JSON object of effects,
/// or why what looks like one is none. Nothing if it only says something. With
/// words after the object it may be a question, as words alone may be.
pub(crate) fn effects_in(reply: &str) -> Option<Result<Value>> {
    let reply = without_fence(reply);
    if !reply.starts_with('{') {
        return None;
    }
    let mut objects = serde_json::Deserializer::from_str(reply).into_iter::<Value>();
    let object = objects.next()?;
    let rest = reply[objects.byte_offset()..].trim_start();
    match object {
        Ok(effects) if rest.is_empty() => Some(Ok(effects)),
        Ok(_) if rest.starts_with(['{', '}', '[', ']', ',']) => Some(Err(anyhow::anyhow!(
            "it must be one JSON object and nothing else"
        ))),
        Ok(_) => None,
        Err(error) => Some(Err(error.into())),
    }
}

/// Finish task `task_id`, as `omar_complete` would, if its agent's `reply` is a
/// JSON object of effects. One that is refused or does not parse returns the
/// message that says why and asks again. Any other reply leaves the task open,
/// as a turn that ends without `omar_complete` does: the agent may be asking
/// the operator something.
pub(crate) fn finish_by_reply(
    context: &TopologyMcpContext,
    task_id: u64,
    reply: &str,
) -> Option<String> {
    let error = effects_in(reply)?
        .and_then(|effects| mcp_complete(context, json!({"task_id": task_id, "effects": effects})))
        .err()?;
    // A task that is over needs nothing: its agent may have used the tool.
    let pending = pending_invocations(context).ok()?;
    let mut open = pending["pending"].as_array()?.iter();
    open.any(|task| task["task_id"] == task_id).then(|| format!(
        "OMAR INVOCATION\ntask_id: {task_id}\n\nOMAR refused your reply, so the task is still open: {error:#}\n\n{REPLY_ASK}"
    ))
}

/// What this agent owes right now, for a panel to draw.
///
/// Scoped to the asking agent, so what comes back is what that agent's
/// reactions were wired to see and allowed to set, and nothing else in the run.
pub(crate) fn pending_invocations(context: &TopologyMcpContext) -> Result<Value> {
    send_invocation_command(context, InvocationCommand::Pending)
}

fn panel_context(access: &PanelAccess, team: &str, agent: &str) -> TopologyMcpContext {
    TopologyMcpContext {
        team: team.to_string(),
        agent: agent.to_string(),
        endpoint: access.endpoint.clone(),
        token: access.token.clone(),
        effect_schemas: Default::default(),
        attempt: None,
        run: None,
    }
}

/// Everything the run's web agents are waiting on, each tagged with whose it is.
///
/// Asked per agent because an invocation is addressed to one, which is also
/// what keeps a panel from being handed work that belongs to a pane.
pub fn panel_pending(access: &PanelAccess, team: &str) -> Result<Vec<Value>> {
    let mut waiting = Vec::new();
    for agent in &access.agents {
        let answer = pending_invocations(&panel_context(access, team, agent))?;
        let Some(items) = answer.get("pending").and_then(Value::as_array) else {
            continue;
        };
        for item in items {
            let mut item = item.clone();
            if let Some(object) = item.as_object_mut() {
                object.insert("agent".to_string(), json!(agent));
            }
            waiting.push(item);
        }
    }
    Ok(waiting)
}

/// What a panel answers with: effect values, state to set, and the contexts
/// it leaves as they were.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct PanelValues {
    #[serde(default)]
    pub values: BTreeMap<String, Value>,
    #[serde(default)]
    pub state: BTreeMap<String, Value>,
    #[serde(default)]
    pub keep: Vec<String>,
}

/// Answer one invocation: every value, then complete.
///
/// The whole batch lands as one completion, so a reaction reading several of
/// these ports sees them together — the same reason the runtime drains a tag's
/// writes at once rather than per reaction. A rejected value fails here, before
/// anything is completed, so a bad field cannot leave a half-answered
/// invocation behind.
pub fn panel_submit(
    access: &PanelAccess,
    team: &str,
    agent: &str,
    task_id: &u64,
    answer: &PanelValues,
) -> Result<()> {
    let context = panel_context(access, team, agent);
    for (port, value) in &answer.values {
        send_invocation_command(
            &context,
            InvocationCommand::SetPort(SetPortArgs {
                task_id: *task_id,
                port: port.clone(),
                value: value.clone(),
            }),
        )?;
    }
    for (name, value) in &answer.state {
        send_invocation_command(
            &context,
            InvocationCommand::SetState(SetStateArgs {
                task_id: *task_id,
                name: name.clone(),
                value: value.clone(),
            }),
        )?;
    }
    // Through the same completion as an agent's, so a context the web agent
    // shares must be set above or kept here.
    send_invocation_command(
        &context,
        InvocationCommand::Complete(CompleteArgs {
            task_id: *task_id,
            keep: answer.keep.clone(),
        }),
    )?;
    Ok(())
}

fn validate_invocation_owner(
    team: &str,
    agent: &str,
    attempt: Option<&str>,
    invocation: &InvocationRecord,
) -> Result<()> {
    if invocation.team != team || invocation.agent != agent {
        bail!("invocation does not belong to this topology agent");
    }
    if invocation.restarting {
        bail!(
            "invocation '{}' is being handed to a new worker",
            invocation.id
        );
    }
    // An earlier worker of an agent with a `per` lifetime has the same name; only the
    // attempt tells it from the worker this invocation was started for.
    // The key is not echoed: the caller that lacks it must not learn it.
    if let Some(expected) = &invocation.attempt {
        if attempt != Some(expected.as_str()) {
            bail!(
                "invocation '{}' belongs to another worker attempt",
                invocation.id
            );
        }
    }
    Ok(())
}

/// The values a refined string type admits, or `None` if `ty` is not one.
///
/// A refinement travels inside the flat type string -- `string in ["a","b"]` --
/// rather than in a field of its own. Nothing downstream has to learn a new
/// shape: the bytecode's `type` stays a string, and connection checking stays
/// equality over the canonical spelling `omarc` emits.
pub(crate) fn string_enum(ty: &str) -> Option<Vec<String>> {
    serde_json::from_str(ty.strip_prefix("string in ")?).ok()
}

/// Whether `ty` is, or wraps, a refined string.
fn is_refined(ty: &str) -> bool {
    leaf_type(ty).starts_with("string in ")
}

/// `ty` with its `list` and `option` wrappers taken off.
fn leaf_type(ty: &str) -> &str {
    for outer in ["list", "option"] {
        if let Some(inner) = generic_inner(ty, outer) {
            return leaf_type(inner);
        }
    }
    ty
}

/// `ty` with each leaf that `names` maps replaced, `list` and `option`
/// wrappers kept: `list<string in ["a"]>` is `list<Decision>` under
/// `{"string in [\"a\"]": "Decision"}`, and the reverse map turns it back.
pub(crate) fn rename_type(ty: &str, names: &BTreeMap<String, String>) -> String {
    for outer in ["list", "option"] {
        if let Some(inner) = generic_inner(ty, outer) {
            return format!("{outer}<{}>", rename_type(inner, names));
        }
    }
    names.get(ty).cloned().unwrap_or_else(|| ty.to_string())
}

fn validate_value(ty: &str, value: &Value) -> Result<()> {
    validate_as(ty, &shown_type(ty), value)
}

/// `ty` as an error may show it: a JSON Schema leaf is the whole schema, which
/// buries the message, so it is named by its kind. `list` and `option` stay.
fn shown_type(ty: &str) -> String {
    for outer in ["list", "option"] {
        if let Some(inner) = generic_inner(ty, outer) {
            return format!("{outer}<{}>", shown_type(inner));
        }
    }
    match ty.strip_prefix("json schema ") {
        Some(schema) => match serde_json::from_str::<Value>(schema)
            .ok()
            .and_then(|schema| schema["type"].as_str().map(str::to_owned))
        {
            Some(kind) => format!("JSON Schema {kind}"),
            None => "JSON Schema value".into(),
        },
        None => ty.to_string(),
    }
}

/// `validate_value`, with errors naming the type `shown`: the program's
/// spelling (`list<Report>`) where the port has one.
fn validate_declared(ty: &str, declared: Option<&str>, value: &Value) -> Result<()> {
    match declared {
        Some(declared) => validate_as(ty, declared, value),
        None => validate_value(ty, value),
    }
}

fn validate_as(ty: &str, shown: &str, value: &Value) -> Result<()> {
    if let Some(schema) = ty.strip_prefix("json schema ") {
        return crate::schema::validate(schema, value);
    }
    if let Some(allowed) = string_enum(ty) {
        // The agent acts on this message, so it names every legal answer
        // rather than only reporting that this one was wrong.
        let text = value
            .as_str()
            .with_context(|| format!("expected {shown}, got {value}"))?;
        // `omarc` rejects an empty refinement, so this is reachable only from
        // hand-written bytecode. Say what is wrong with the port rather than
        // offering the agent a choice of nothing.
        if allowed.is_empty() {
            bail!("port type {shown} admits no value");
        }
        if !allowed.iter().any(|option| option == text) {
            // Quoted by serde rather than by hand: an admitted value may itself
            // contain a quote or a newline, and the agent reads this message.
            let options: Vec<String> = allowed.iter().map(|o| json!(o).to_string()).collect();
            bail!("expected one of {}, got {value}", options.join(", "));
        }
        return Ok(());
    }
    if let Some(inner) = generic_inner(ty, "list") {
        let values = value
            .as_array()
            .with_context(|| format!("expected {shown}, got {value}"))?;
        let element = generic_inner(shown, "list").map_or_else(|| shown_type(inner), str::to_owned);
        for (index, item) in values.iter().enumerate() {
            validate_as(inner, &element, item)
                .with_context(|| format!("invalid element {index} of {shown}"))?;
        }
        return Ok(());
    }
    if let Some(inner) = generic_inner(ty, "option") {
        return if value.is_null() {
            Ok(())
        } else {
            let some =
                generic_inner(shown, "option").map_or_else(|| shown_type(inner), str::to_owned);
            validate_as(inner, &some, value).with_context(|| format!("invalid value for {shown}"))
        };
    }

    let valid = match ty {
        "signal" => value.is_null(),
        "bool" => value.is_boolean(),
        "int" => value.as_i64().is_some(),
        "float" => value.as_f64().is_some(),
        "string" | "path" | "bytes" => value.is_string(),
        _ => false,
    };
    if !valid {
        bail!("expected {shown}, got {value}");
    }
    Ok(())
}

/// Reject a type the VM cannot check a value against, wherever the fault sits.
///
/// `validate_value` looks inside `list` and `option`, so this has to as well,
/// or a nested fault would reach the agent and be reported against the value
/// it wrote rather than against the port. A refinement that does not parse is
/// a broken port, not a plain `string`; saying so once, here, keeps
/// `string_enum` free to answer "not refined" everywhere downstream. And what
/// the wrappers come off to has to be a type the VM knows: `list<string>>` is
/// a list of nothing it can check.
fn check_type(what: &str, name: &str, ty: &str) -> Result<()> {
    if let Some(schema) = ty.strip_prefix("json schema ") {
        return crate::schema::compile(schema)
            .map(|_| ())
            .with_context(|| format!("{what} {name:?}"));
    }
    for outer in ["list", "option"] {
        if ty.starts_with(&format!("{outer}<")) {
            let Some(inner) = generic_inner(ty, outer) else {
                bail!("{what} '{name}' has an invalid type '{ty}'");
            };
            return check_type(what, name, inner);
        }
    }
    if let Some(list) = ty.strip_prefix("string in ") {
        return match serde_json::from_str::<Vec<String>>(list) {
            Ok(values) if values.is_empty() => bail!("{what} '{name}' admits no value"),
            Ok(values) => {
                // `omarc` refuses a duplicate; so does the plan, or the bytecode
                // is the one place the rule does not hold.
                let mut seen = BTreeSet::new();
                for value in &values {
                    if !seen.insert(value) {
                        bail!(
                            "{what} '{name}' has a duplicate enum value {}",
                            json!(value)
                        );
                    }
                }
                Ok(())
            }
            Err(error) => bail!("{what} '{name}' has an invalid string refinement: {error}"),
        };
    }
    match ty {
        "signal" | "bool" | "int" | "float" | "string" | "path" | "bytes" => Ok(()),
        _ => bail!("{what} '{name}' has an invalid type '{ty}'"),
    }
}

fn generic_inner<'a>(ty: &'a str, outer: &str) -> Option<&'a str> {
    ty.strip_prefix(outer)?
        .strip_prefix('<')?
        .strip_suffix('>')
        .filter(|inner| !inner.is_empty())
}

#[derive(Debug)]
struct ContractGroup {
    optional: bool,
    alternatives: Vec<(String, Option<Value>)>,
}

fn parse_contract(contract: &str) -> Result<Vec<ContractGroup>> {
    let tokens: Vec<&str> = contract.split_whitespace().collect();
    let mut groups = Vec::new();
    let mut current = Vec::new();
    let mut depth = 0usize;
    for token in tokens {
        match token {
            "(" => {
                depth += 1;
                current.push(token);
            }
            ")" => {
                depth = depth.saturating_sub(1);
                current.push(token);
            }
            "," if depth == 0 => {
                groups.push(parse_contract_group(&current)?);
                current.clear();
            }
            _ => current.push(token),
        }
    }
    if !current.is_empty() {
        groups.push(parse_contract_group(&current)?);
    }
    Ok(groups)
}

fn parse_contract_group(tokens: &[&str]) -> Result<ContractGroup> {
    let mut tokens = tokens.to_vec();
    let optional = tokens.last() == Some(&"?");
    if optional {
        tokens.pop();
    }
    if tokens.first() == Some(&"(") && tokens.last() == Some(&")") {
        tokens.remove(0);
        tokens.pop();
    }
    let mut alternatives = Vec::new();
    for atom in tokens.split(|token| *token == "|") {
        let name = atom
            .first()
            .context("empty effect in contract")?
            .to_string();
        let constant = if atom.get(1) == Some(&"=") {
            Some(parse_literal(
                atom.get(2).context("missing constant value")?,
            )?)
        } else {
            None
        };
        alternatives.push((name, constant));
    }
    Ok(ContractGroup {
        optional,
        alternatives,
    })
}

fn parse_literal(value: &str) -> Result<Value> {
    match value {
        "true" => Ok(Value::Bool(true)),
        "false" => Ok(Value::Bool(false)),
        _ if value.parse::<i64>().is_ok() => Ok(json!(value.parse::<i64>()?)),
        _ => Ok(Value::String(value.trim_matches('"').to_string())),
    }
}

fn validate_contract(contract: &str, writes: &BTreeMap<String, Value>) -> Result<()> {
    let groups = parse_contract(contract)?;
    let contract_ports: BTreeSet<_> = groups
        .iter()
        .flat_map(|group| group.alternatives.iter())
        .map(|(port, _)| port.as_str())
        .collect();
    if let Some(port) = writes
        .keys()
        .find(|port| !contract_ports.contains(port.as_str()))
    {
        bail!("effect '{port}' is not permitted by contract '{contract}'");
    }

    for group in groups {
        let present: Vec<_> = group
            .alternatives
            .iter()
            .filter(|(port, _)| writes.contains_key(port))
            .collect();
        if (!group.optional && present.len() != 1) || (group.optional && present.len() > 1) {
            bail!("effect contract '{}' is not satisfied", contract);
        }
        for (port, constant) in present {
            if let Some(expected) = constant {
                if writes.get(port) != Some(expected) {
                    bail!("effect '{}' must equal {}", port, expected);
                }
            }
        }
    }
    Ok(())
}

/// For each `(a | b)` in `contract`, its ports if `writes` sets more than one.
fn conflicts(contract: &str, writes: &BTreeMap<String, Value>) -> Result<Vec<Vec<String>>> {
    let set = parse_contract(contract)?.into_iter().map(|group| {
        let ports = group.alternatives.into_iter().map(|(port, _)| port);
        ports.filter(|port| writes.contains_key(port)).collect()
    });
    Ok(set.filter(|ports: &Vec<_>| ports.len() > 1).collect())
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct InvocationSpec {
    id: u64,
    reaction_id: String,
    agent: String,
    trigger_values: BTreeMap<String, Value>,
    allowed_effects: BTreeMap<String, String>,
    /// Each effect's type as the program spelled it -- `Decision` where
    /// `allowed_effects` has the refinement it expands to -- which is what the
    /// agent is shown.
    effect_names: BTreeMap<String, String>,
    /// The named types those spellings use, so the agent is told what the
    /// schema said about each.
    types: BTreeMap<String, TypeState>,
    /// Its instance's state variables as they stand, which a code body reads
    /// as `self` and a prompt as `$(name)`.
    state_values: BTreeMap<String, Value>,
    /// Their types, which is what a task's write of one is checked against.
    state_types: BTreeMap<String, String>,
    /// The contexts this invocation's agent shares, each with the directive
    /// the program gave it: handed to the agent ahead of its prompt.
    contexts: BTreeMap<String, Option<String>>,
    /// Every context of the instance, shared with this agent or not: a write
    /// to one is held to `CONTEXT_LIMIT`.
    context_names: BTreeSet<String>,
    contract: String,
    prompt: String,
    /// What the program allows this invocation. `None` means the program
    /// said nothing: no deadline, and a stalled agent is retried until it answers.
    within: Option<Duration>,
    /// The program handles this invocation's expiry, so it is reported as
    /// `crate::reaction::EXPIRED` rather than read off the contract.
    #[serde(default)]
    deadline_handler: bool,
    /// Set by the host when it ran the invocation itself (a Web task) and
    /// its deadline passed: the team's sandbox runs only the handler.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expired: Option<Value>,
    /// The task's completion check, if it has one.
    check: Option<String>,
    /// The instance workspace (worktree, temp) a check runs in, filled in by
    /// the dispatcher, which knows the workspaces.
    workspace: Option<(PathBuf, PathBuf)>,
    /// The tag it runs in, which an agent's `per tag` lifetime counts.
    tag: Tag,
}

trait ReactionExecutor: Sync {
    fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>>;
}

/// The deadline of an invocation without `within`: it may take as long as
/// its agent needs, retried while it stalls. Far enough off to never arrive,
/// near enough that adding it to an `Instant` cannot overflow.
pub const NEVER: Duration = Duration::from_secs(100 * 365 * 24 * 3600);

/// What an expired deadline means, which the effect contract decides.
///
/// The compiler now requires a handler with every `within`, so only bytecode
/// from an older compiler reaches the contract path: a checkpoint of a run
/// paused before the change, or `program.json` compiled before it. It is kept
/// rather than refused at load so those runs still resume with the meaning
/// they were compiled with. A contract that writing nothing already satisfies is one the program said
/// may stay silent, so the tag completes with no writes and whatever those
/// ports feed simply does not fire. A contract that requires an effect has not
/// been honoured and there is no value to invent, so the run stops rather than
/// carrying on from a decision nobody made.
///
/// A reaction with a deadline handler leaves the decision to it: its expiry
/// is reported, and `DispatchExecutor` runs the handler in its place.
fn expired(invocation: &InvocationSpec, deadline: Duration) -> Result<BTreeMap<String, Value>> {
    if invocation.deadline_handler {
        return Ok(BTreeMap::from([(
            crate::reaction::EXPIRED.to_string(),
            json!(format!("{deadline:?}")),
        )]));
    }
    match validate_contract(&invocation.contract, &BTreeMap::new()) {
        Ok(()) => Ok(BTreeMap::new()),
        Err(_) => bail!(
            "reaction '{}' invocation '{}': '{}' did not answer within {:?}, and contract '{}' requires an effect",
            invocation.reaction_id,
            invocation.id,
            // A body has no agent to name.
            if invocation.agent.is_empty() { "its body" } else { &invocation.agent },
            deadline,
            invocation.contract
        ),
    }
}

/// What a prompt's `$(name)` may read: the triggers present, and the
/// instance's state as the invocation found it. Both are qualified names, and
/// the compiler keeps them apart.
fn prompt_values(invocation: &InvocationSpec) -> BTreeMap<String, Value> {
    invocation
        .trigger_values
        .iter()
        .chain(&invocation.state_values)
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect()
}

/// The most a context may hold, in bytes. It is handed whole to every task
/// that shares it, so it is a note to keep short, not a transcript.
const CONTEXT_LIMIT: usize = 16 * 1024;

fn check_context_size(name: &str, value: &Value) -> Result<()> {
    let size = value.as_str().map_or(0, str::len);
    if size > CONTEXT_LIMIT {
        bail!(
            "context '{}' would be {size} bytes, over its {CONTEXT_LIMIT}-byte limit; condense it and set it again",
            unqualified(name)
        );
    }
    Ok(())
}

/// A name as the team wrote it, without the instance path before it.
fn unqualified(name: &str) -> &str {
    name.rsplit('.').next().unwrap_or(name)
}

/// The contexts an agent shares, as its invocation carries them: each one's
/// directive (`null` when the program gave none) and what it holds now.
fn context_view(
    contexts: &BTreeMap<String, Option<String>>,
    state: &BTreeMap<String, Value>,
) -> BTreeMap<String, Value> {
    contexts
        .iter()
        .map(|(name, directive)| {
            let value = state.get(name).cloned().unwrap_or_else(|| json!(""));
            (
                name.clone(),
                json!({"directive": directive, "value": value}),
            )
        })
        .collect()
}

/// Whether an invocation may complete as far as its contexts go: every
/// context its agent shares was set in it with `omar_set_state` or is named
/// in `keep`, and `keep` names nothing else. That is the whole of the
/// write-back a context asks for, enforced rather than requested.
fn check_contexts_kept(record: &InvocationRecord, keep: &[String]) -> Result<()> {
    let shared: BTreeMap<String, String> = record
        .contexts
        .keys()
        .map(|name| (name.clone(), "string".to_string()))
        .collect();
    let mut kept = BTreeSet::new();
    for name in keep {
        let Some((full, _)) = resolve_name(&shared, name) else {
            let names: Vec<&str> = record.contexts.keys().map(|n| unqualified(n)).collect();
            if names.is_empty() {
                bail!("keep names '{name}', but this task shares no context");
            }
            bail!(
                "keep names '{name}', which is not a context this task shares; it shares: {}",
                names.join(", ")
            );
        };
        kept.insert(full.clone());
    }
    let missing: Vec<&str> = record
        .contexts
        .keys()
        .filter(|name| !record.writes.contains_key(*name) && !kept.contains(*name))
        .map(|name| unqualified(name))
        .collect();
    if !missing.is_empty() {
        let quoted: Vec<String> = missing.iter().map(|n| format!("\"{n}\"")).collect();
        let named: Vec<String> = missing.iter().map(|n| format!("`{n}`")).collect();
        bail!(
            "not complete: set {} with omar_set_state, or keep {}: omar_complete(task_id, keep: [{}])",
            named.join(" and "),
            if missing.len() == 1 { "it" } else { "them" },
            quoted.join(", ")
        );
    }
    Ok(())
}

/// The registry's record of an agent invocation, its prompt rendered.
fn invocation_record(team: &str, invocation: &InvocationSpec) -> Result<InvocationRecord> {
    Ok(InvocationRecord {
        id: invocation.id,
        team: team.to_string(),
        agent: invocation.agent.clone(),
        reaction: invocation.reaction_id.clone(),
        contract: invocation.contract.clone(),
        allowed_effects: invocation.allowed_effects.clone(),
        trigger_values: invocation.trigger_values.clone(),
        state_values: invocation.state_values.clone(),
        state_types: invocation.state_types.clone(),
        contexts: invocation.contexts.clone(),
        context_names: invocation.context_names.clone(),
        prompt: render_prompt(&invocation.prompt, &prompt_values(invocation))?,
        writes: BTreeMap::new(),
        completed: false,
        check: None,
        attempt: None,
        restarting: false,
        by_reply: false,
    })
}

struct AgentReactionExecutor {
    client: TmuxClient,
    team: String,
    registry: InvocationRegistry,
    /// How long an agent may leave an invocation unanswered before it is
    /// retried: told again, and after that restarted. A stalled agent is
    /// retried this often until its invocation's `within`, if it has one.
    retry: Duration,
    /// Starts an agent without a lifetime again when a retry restarts it.
    /// `None` where agents are started elsewhere, which only retells them.
    launcher: Option<AgentLauncher>,
    agents: BTreeMap<String, AgentState>,
    /// Agents on the `web` backend. Nothing was spawned for them, so there is
    /// no pane to deliver a prompt to — the registration is the work item, and
    /// a web client picks it up from there.
    web: BTreeSet<String>,
    /// Agents with a `per` lifetime, whose workers this executor starts and
    /// stops. `None` for a program with none.
    scoped: Option<ScopedWorkers>,
}

impl ReactionExecutor for AgentReactionExecutor {
    fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
        let task_id = invocation.id;
        // Its deadline is set by `answer`, from where the wait for the answer
        // starts, so the check ends when the wait does.
        let check = match (&invocation.check, &invocation.workspace) {
            (Some(command), Some((worktree, temp))) => Some(CheckPlan {
                command: command.clone(),
                worktree: worktree.clone(),
                temp: temp.clone(),
                deadline: None,
                tag: (invocation.tag.timestamp, invocation.tag.microstep),
            }),
            (Some(_), None) => bail!(
                "reaction '{}' has a check but its instance has no workspace to run it in",
                invocation.reaction_id
            ),
            _ => None,
        };
        let windowed = self
            .scoped
            .as_ref()
            .filter(|scoped| scoped.states.contains_key(&invocation.agent));
        // One invocation of such an agent at a time: they share a
        // conversation, and the window an invocation falls in depends on the
        // ones before it.
        let mut slot = windowed.map(|scoped| scoped.slot(&invocation.agent));
        // Decided here, before the invocation can be answered, so only the
        // worker of its window can answer.
        let admitted = match (windowed, slot.as_mut()) {
            (Some(scoped), Some(slot)) => Some(scoped.admit(&invocation, slot)?),
            _ => None,
        };
        let attempt = admitted.as_ref().map(|(attempt, _)| attempt);
        let mut record = invocation_record(&self.team, &invocation)?;
        record.attempt = attempt.map(|attempt| attempt.key.clone());
        record.check = check;
        record.by_reply = self.by_reply(&invocation);
        let rendered = record.prompt.clone();
        let completion = self.registry.register(record)?;
        let answer = |restart: &mut dyn FnMut() -> Result<Option<String>>| {
            self.answer(&invocation, &rendered, completion, restart)
        };
        let result = match (windowed, slot.as_mut(), &admitted) {
            (Some(scoped), Some(slot), Some((attempt, fresh))) => {
                scoped.run(&invocation, attempt, *fresh, slot, answer)
            }
            _ => answer(&mut || self.relaunch(&invocation.agent)).map(|(writes, _)| writes),
        };
        self.registry.remove(&task_id);
        result
    }
}

impl AgentReactionExecutor {
    /// Hand the invocation to its agent and wait for the answer. The flag is
    /// whether the deadline expired, in which case the writes are empty and
    /// the agent may still be working on it.
    ///
    /// An agent that leaves it unanswered for the retry period is retried:
    /// the first time it is told again, in the same conversation, which is
    /// enough for one that ended its turn without answering; each time after
    /// that, `restart` replaces its worker, which is what a hung one needs,
    /// and the new worker is handed the invocation afresh. `restart` returns
    /// the new worker's attempt key, if it has one.
    fn answer(
        &self,
        invocation: &InvocationSpec,
        rendered: &str,
        completion: mpsc::Receiver<BTreeMap<String, Value>>,
        restart: &mut dyn FnMut() -> Result<Option<String>>,
    ) -> Result<(BTreeMap<String, Value>, bool)> {
        let task_id = invocation.id;
        // A web agent has no pane to deliver to: nothing was spawned for it,
        // and the registration is the work item a panel asks for. What
        // follows is the same either way — a client answering is a slow agent,
        // and the registry does not care which kind it is waiting on. Nor is
        // it retried: a person answering it is not stalled.
        let pane = !self.web.contains(&invocation.agent);
        let by_reply = self.by_reply(invocation);
        let message = invocation_message(invocation, rendered, by_reply)?;
        let deliver = |text: &str| -> Result<()> {
            let session = self.client.session_for(&invocation.agent);
            self.client
                .deliver_prompt_until(&session, text, &DeliveryOptions::default(), &|| {
                    self.registry.answered(&task_id)
                })
                .with_context(|| format!("failed to deliver {}", invocation.reaction_id))
        };
        if pane {
            deliver(&message)?;
        }

        let deadline = invocation.within.unwrap_or(NEVER);
        let started = Instant::now();
        // A check still running when the wait ends is killed then, not later.
        self.registry
            .set_check_deadline(&task_id, started + deadline);
        let mut retries = 0u32;
        // Long enough for a restart, readiness wait included: one that would
        // not fit before the deadline is not begun.
        let restart_time = Duration::from_secs(90);
        loop {
            let left = deadline.saturating_sub(started.elapsed());
            // A retry can run past the deadline; nothing that arrives after
            // it counts.
            if left.is_zero() {
                return expired(invocation, deadline).map(|writes| (writes, true));
            }
            let wait = if pane { left.min(self.retry) } else { left };
            match completion.recv_timeout(wait) {
                Ok(writes) => return Ok((writes, false)),
                Err(mpsc::RecvTimeoutError::Timeout) if started.elapsed() >= deadline => {
                    return expired(invocation, deadline).map(|writes| (writes, true));
                }
                // Answered while the wait ran out: the writes are on their way.
                Err(mpsc::RecvTimeoutError::Timeout) if self.registry.answered(&task_id) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let waited = started.elapsed().as_secs();
                    // Still printing (tool calls, a spinner): working, not
                    // stalled, so the wait is only extended.
                    if let Some(ago) = self.active(&invocation.agent) {
                        eprintln!(
                            "agent '{}' left invocation {task_id} unanswered for {waited}s, last activity {ago}s ago; still working",
                            invocation.agent
                        );
                        continue;
                    }
                    retries += 1;
                    if retries == 1 {
                        eprintln!(
                            "agent '{}' left invocation {task_id} unanswered for {waited}s; telling it again",
                            invocation.agent
                        );
                        let how = if by_reply {
                            "as it asks"
                        } else {
                            "with the OMAR tools"
                        };
                        match deliver(&format!(
                            "OMAR REMINDER: invocation {task_id} is still unanswered. Finish it and answer it {how}; if the work is done, answer now.\n\n{message}"
                        )) {
                            Ok(()) => continue,
                            // A hung worker may not take the reminder either:
                            // that is what a restart is for, so it comes now.
                            Err(error) => eprintln!(
                                "agent '{}' did not take the reminder ({error:#}); restarting it",
                                invocation.agent
                            ),
                        }
                    }
                    if deadline.saturating_sub(started.elapsed()) < restart_time {
                        eprintln!(
                            "agent '{}': too little time is left before invocation {task_id}'s deadline to restart it",
                            invocation.agent
                        );
                        continue;
                    }
                    if !self.registry.restarting(&task_id)? {
                        continue;
                    }
                    eprintln!(
                        "agent '{}' left invocation {task_id} unanswered for {waited}s; restarting it (retry {retries})",
                        invocation.agent
                    );
                    let attempt = restart().with_context(|| {
                        format!(
                            "agent '{}' invocation {task_id}: could not restart it after {waited}s unanswered",
                            invocation.agent
                        )
                    })?;
                    self.registry.restarted(&task_id, attempt)?;
                    // A new worker that does not take it is retried in turn.
                    if let Err(error) = deliver(&message) {
                        eprintln!(
                            "agent '{}' did not take invocation {task_id} after its restart: {error:#}",
                            invocation.agent
                        );
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return Err(anyhow::anyhow!(
                        "topology invocation service stopped unexpectedly"
                    ))
                }
            }
        }
    }

    /// Whether the invocation asks its agent for a reply, which finishes it.
    fn by_reply(&self, invocation: &InvocationSpec) -> bool {
        self.agents
            .get(&invocation.agent)
            .is_some_and(|agent| takes_reply(&agent.backend, invocation))
    }

    /// Seconds since the agent's pane last showed output, if that was within
    /// the retry period. Every pane backend renders its work there, so this
    /// asks nothing of the backend. tmux keeps the time in whole seconds, so
    /// output a moment ago can read as a second ago: the bound is inclusive.
    fn active(&self, agent: &str) -> Option<u64> {
        let session = self.client.session_for(agent);
        let at = self.client.get_pane_activity(&session).ok()?;
        let ago = u64::try_from(crate::backend::spool::now_secs() as i64 - at).ok()?;
        (Duration::from_secs(ago) <= self.retry).then_some(ago)
    }

    /// Replace the worker of an agent without a lifetime: stop it, process
    /// tree and all, and start it again as the run started it.
    fn relaunch(&self, agent: &str) -> Result<Option<String>> {
        let launcher = self
            .launcher
            .as_ref()
            .context("this run cannot restart its agents")?;
        let state = self.agents.get(agent).context("unknown agent")?;
        let session = self.client.session_for(agent);
        crate::backend::kill_worker(&self.client, &session, true)?;
        let command = launcher.launch(agent, state, None)?;
        launcher.wait_ready(agent, state, &command)?;
        Ok(None)
    }
}

/// Agents with a `per` lifetime: a worker, and a native conversation, for each
/// window of invocations.
///
/// A window is one worker and one conversation, serving the invocations the
/// agent's lifetime lets share it: `per task` serves one, `per tag` all the
/// agent's invocations in a tag, `per 5 tasks` five. The first is started,
/// proved to have opened a new conversation -- the one the attempt named,
/// or, for a backend that mints its own id, one no earlier attempt reported --
/// and handed the invocation. Later ones are handed to the same worker, and
/// the conversation it reports must still be that one before an invocation's
/// writes are released. The window ends lazily, when an invocation falls
/// outside it, or at once when its count of tasks is spent, or when the run
/// ends or an invocation in it fails: its process tree is stopped and seen
/// gone. If any of that cannot be made sure of, the invocation fails: there is
/// no falling back to a worker that already has a conversation.
struct ScopedWorkers {
    states: BTreeMap<String, AgentState>,
    /// Each agent's open window, if any. Locked for a whole invocation.
    windows: BTreeMap<String, Mutex<Option<Window>>>,
    launcher: AgentLauncher,
    run: String,
    /// The run's record, whose `sessions` holds a window's session from
    /// before its worker is launched until it is seen stopped, so a run that
    /// dies in between leaves it for `--replace` and snapshots to find, and
    /// one that does not leaves nothing to clean.
    deployment: Arc<Mutex<deploy::DeploymentRecord>>,
    /// One JSON line per window as it starts, once its conversation is
    /// checked, after each invocation it serves, and as it ends. The last line
    /// of an `attempt_id` is its record.
    log: PathBuf,
    /// Every conversation an attempt has reported, seeded from `log`, which
    /// outlives the process: a backend that mints its own id must never hand
    /// one back. An error is a log that could not be read; it refuses every
    /// minted id rather than trust a partial set.
    seen: Mutex<Result<BTreeSet<String>, String>>,
    publisher: Option<crate::diagram::DiagramPublisher>,
}

/// One agent's open window: the worker, and what is needed to stop it and to
/// tell whether the next invocation still belongs to it.
struct Window {
    agent: String,
    attempt: manager::TopologyAttempt,
    session: String,
    /// Every process the worker had, captured while it runs. Identities, not
    /// bare pids: confirming the stop must not mistake a recycled pid. With
    /// the sessions they ran in, which a process its parent leaves behind
    /// keeps.
    tree: Vec<(u32, String)>,
    sessions: BTreeSet<u32>,
    since: std::time::SystemTime,
    /// The conversation the worker reported when it started.
    conversation: String,
    used: Used,
    failed: bool,
    /// What `attempts.jsonl` holds for it.
    record: Value,
}

/// What every process of an attempt's worker inherits, as `NAME=<attempt id>`.
const ATTEMPT_MARKER: &str = "OMAR_ATTEMPT";
/// How long a stopped worker's processes get to be seen gone.
const WORKER_STOP_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a started worker gets to open its conversation.
const WORKER_START_TIMEOUT: Duration = Duration::from_secs(60);

/// How much of a window its invocations have used. Counts only the agent's
/// own invocations, and the tags they run in: another agent's tags never reach
/// it.
#[derive(Debug, Clone, Copy)]
struct Used {
    tasks: u32,
    tags: u32,
    last_tag: Tag,
}

impl Used {
    /// A window opened by an invocation at `tag`.
    fn first(tag: Tag) -> Self {
        Self {
            tasks: 1,
            tags: 1,
            last_tag: tag,
        }
    }

    /// Whether an invocation at `tag` falls outside the window. Invocations
    /// in a tag already counted share it: a `per tag` window ends only when
    /// the agent runs in a tag after it.
    fn spent(&self, lifetime: Lifetime, tag: Tag) -> bool {
        match lifetime.unit {
            LifetimeUnit::Task => self.tasks >= lifetime.count,
            LifetimeUnit::Tag => tag != self.last_tag && self.tags >= lifetime.count,
        }
    }

    /// Count an invocation at `tag` that is inside the window.
    fn take(&mut self, tag: Tag) {
        self.tasks += 1;
        if tag != self.last_tag {
            self.tags += 1;
            self.last_tag = tag;
        }
    }

    /// Whether no later invocation can join: the tasks are all used. Tags
    /// cannot say, since the agent may run again in the same one.
    fn exhausted(&self, lifetime: Lifetime) -> bool {
        lifetime.unit == LifetimeUnit::Task && self.tasks >= lifetime.count
    }
}

fn served_invocation(invocation: &InvocationSpec) -> Value {
    json!({
        "invocation_id": invocation.id,
        "reaction": invocation.reaction_id,
        "tag": {"timestamp": invocation.tag.timestamp, "microstep": invocation.tag.microstep},
    })
}

impl ScopedWorkers {
    fn new(
        state: &VmState,
        launcher: AgentLauncher,
        deployment: Arc<Mutex<deploy::DeploymentRecord>>,
        publisher: Option<crate::diagram::DiagramPublisher>,
    ) -> Result<Option<Self>> {
        let states: BTreeMap<String, AgentState> = state
            .agents
            .iter()
            .filter(|(_, agent)| agent.lifetime.is_some())
            .map(|(name, agent)| (name.clone(), agent.clone()))
            .collect();
        let log = launcher.runtime_dir.join("attempts.jsonl");
        let run = deployment
            .lock()
            .map_err(|_| anyhow::anyhow!("deployment record lock poisoned"))?
            .deployment_id
            .clone();
        Ok((!states.is_empty()).then(|| Self {
            windows: states
                .keys()
                .map(|name| (name.clone(), Mutex::new(None)))
                .collect(),
            states,
            seen: Mutex::new(reported_conversations(&log)),
            log,
            launcher,
            run,
            deployment,
            publisher,
        }))
    }

    /// Record `agent`'s session as one the run must clean up, or, with
    /// `None`, as gone.
    fn track(&self, agent: &str, session: Option<&str>) -> Result<()> {
        let mut deployment = self
            .deployment
            .lock()
            .map_err(|_| anyhow::anyhow!("deployment record lock poisoned"))?;
        match session {
            Some(session) => deployment
                .sessions
                .insert(agent.to_owned(), session.to_owned()),
            None => deployment.sessions.remove(agent),
        };
        deployment.save(&self.launcher.runtime_dir)
    }

    fn slot(&self, agent: &str) -> std::sync::MutexGuard<'_, Option<Window>> {
        self.windows[agent]
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Which window `invocation` falls in: the attempt of `slot`'s open one
    /// and `false`, or, once the open one is spent, a new attempt and `true`.
    /// Counts only this agent's own invocations and the tags they run in. A
    /// window that is spent is stopped here, before anything of the new one
    /// starts.
    fn admit(
        &self,
        invocation: &InvocationSpec,
        slot: &mut Option<Window>,
    ) -> Result<(manager::TopologyAttempt, bool)> {
        let lifetime = self.states[&invocation.agent]
            .lifetime
            .context("agent has no lifetime")?;
        if let Some(window) = slot.as_mut() {
            if !window.used.spent(lifetime, invocation.tag) {
                window.used.take(invocation.tag);
                return Ok((window.attempt.clone(), false));
            }
            self.close(slot).with_context(|| {
                format!(
                    "agent '{}' invocation {}: the worker of its previous conversation was not confirmed stopped",
                    invocation.agent, invocation.id
                )
            })?;
        }
        Ok((self.attempt(&invocation.agent)?, true))
    }

    /// A new worker attempt of `agent`, with a conversation of its own.
    fn attempt(&self, agent: &str) -> Result<manager::TopologyAttempt> {
        let backend = crate::backend::by_name(&self.states[agent].backend)
            .context("agent with a lifetime has no backend")?;
        Ok(manager::TopologyAttempt {
            id: Uuid::new_v4().to_string(),
            key: Uuid::new_v4().to_string(),
            native_session: backend.new_conversation_id(),
        })
    }

    /// Run `invocation` in its window: start the window's worker when
    /// `fresh`, hand it `answer`, and check the worker still holds the
    /// conversation it started with before the writes are released.
    ///
    /// A retry that restarts the worker ends the window: its worker is
    /// stopped and seen gone, and a new window, with a new attempt and
    /// conversation, serves the invocation. What the old conversation held is
    /// gone, as after any reset; the workspace keeps what work needs.
    fn run(
        &self,
        invocation: &InvocationSpec,
        attempt: &manager::TopologyAttempt,
        fresh: bool,
        slot: &mut Option<Window>,
        answer: impl FnOnce(
            &mut dyn FnMut() -> Result<Option<String>>,
        ) -> Result<(BTreeMap<String, Value>, bool)>,
    ) -> Result<BTreeMap<String, Value>> {
        let agent = &self.states[&invocation.agent];
        let backend = crate::backend::by_name(&agent.backend)
            .context("agent with a lifetime has no backend")?;
        if fresh {
            *slot = Some(self.open(invocation, attempt)?);
        }
        let mut restarted = false;
        let result = (|| -> Result<(BTreeMap<String, Value>, bool)> {
            if !fresh {
                self.same_conversation(
                    slot.as_mut().context("agent has no open window")?,
                    backend,
                )?;
            }
            let (writes, timed_out) = answer(&mut || {
                if let Some(window) = slot.as_mut() {
                    window.failed = true;
                }
                self.close(slot)?;
                let attempt = self.attempt(&invocation.agent)?;
                *slot = Some(self.open(invocation, &attempt)?);
                restarted = true;
                Ok(Some(attempt.key))
            })?;
            // A worker that ran out of time is busy and about to be stopped,
            // so what it holds is no longer asked.
            if !timed_out {
                self.same_conversation(
                    slot.as_mut().context("agent has no open window")?,
                    backend,
                )?;
            }
            Ok((writes, timed_out))
        })();
        let window = slot.as_mut().context("agent has no open window")?;
        let attempt = &window.attempt.clone();
        // A restarted window's record already holds the invocation.
        if !fresh && !restarted {
            window.record["invocations"]
                .as_array_mut()
                .context("window record has no invocations")?
                .push(served_invocation(invocation));
        }
        let lifetime = agent.lifetime.context("agent has no lifetime")?;
        match result {
            Ok((writes, true)) => {
                // The contract let it stay silent, but the worker is still on
                // the invocation, so no later one may join its window.
                window.failed = true;
                self.close(slot).with_context(|| {
                    format!(
                        "agent '{}' invocation {}: worker attempt {} was not confirmed stopped, so its effects are withheld",
                        invocation.agent, invocation.id, attempt.id
                    )
                })?;
                Ok(writes)
            }
            Ok((writes, false)) => {
                // No later invocation can join a window whose tasks are
                // spent, so its worker is stopped before the writes are
                // released, as the last thing it did.
                if window.used.exhausted(lifetime) {
                    self.close(slot).with_context(|| {
                        format!(
                            "agent '{}' invocation {}: worker attempt {} was not confirmed stopped, so its effects are withheld",
                            invocation.agent, invocation.id, attempt.id
                        )
                    })?;
                } else {
                    window.record["outcome"] = json!("open");
                    self.record(&window.record);
                    self.publish(&window.agent, &window.record);
                }
                Ok(writes)
            }
            Err(error) => {
                // A worker that failed an invocation is in an unknown state.
                window.failed = true;
                let error = error.context(format!(
                    "agent '{}' invocation {}: worker attempt {}",
                    invocation.agent, invocation.id, attempt.id
                ));
                match self.close(slot) {
                    Ok(()) => Err(error),
                    Err(stop) => Err(stop.context(format!(
                        "agent '{}' invocation {}: worker attempt {} was not confirmed stopped, so its effects are withheld",
                        invocation.agent, invocation.id, attempt.id
                    ))),
                }
            }
        }
    }

    /// Start a window's worker for `invocation`, the first it serves, and
    /// prove its conversation new. On failure the worker is stopped.
    fn open(
        &self,
        invocation: &InvocationSpec,
        attempt: &manager::TopologyAttempt,
    ) -> Result<Window> {
        let agent = &self.states[&invocation.agent];
        let backend = crate::backend::by_name(&agent.backend)
            .context("agent with a lifetime has no backend")?;
        let client = &self.launcher.client;
        let session = client.session_for(&invocation.agent);
        let mut record = json!({
            "run": self.run,
            "logical_agent": invocation.agent,
            "attempt_id": attempt.id,
            "backend": agent.backend,
            "native_session_id": Value::Null,
            "verification": backend.freshness().name(),
            "lifetime": agent.lifetime,
            "invocations": [served_invocation(invocation)],
            "outcome": "started",
            "cleanup_status": "pending",
        });
        // Anything already in the session is some earlier worker, and taking
        // it over would be the reuse a new window rules out.
        if client.has_session(&session)? {
            record["outcome"] = json!("refused");
            record["cleanup_status"] = json!("not_started");
            self.record(&record);
            bail!(
                "agent '{}' invocation {}: a worker is already running in {session}; refusing to reuse it",
                invocation.agent,
                invocation.id
            );
        }
        self.record(&record);
        if let Err(error) = self.track(&invocation.agent, Some(&session)) {
            record["outcome"] = json!("refused");
            record["cleanup_status"] = json!("not_started");
            self.record(&record);
            return Err(error.context(format!(
                "agent '{}' invocation {}: its worker could not be recorded for cleanup",
                invocation.agent, invocation.id
            )));
        }
        let mut tree = Vec::new();
        let mut sessions = BTreeSet::new();
        // Whatever the worker reported, kept even when it is refused.
        let mut reported = None;
        let since = std::time::SystemTime::now();
        let started = (|| -> Result<()> {
            let command = self
                .launcher
                .launch(&invocation.agent, agent, Some(attempt))?;
            self.launcher
                .wait_ready(&invocation.agent, agent, &command)?;
            client.finish_backend_startup(&session, WORKER_START_TIMEOUT)?;
            self.opened_conversation(
                &session,
                backend,
                attempt,
                since,
                (&mut tree, &mut sessions),
                &mut reported,
            )
        })();
        record["native_session_id"] = json!(reported);
        // A minted id is on disk before the worker hears anything: the next
        // run's check is only as good as this log.
        let started = started.and_then(|()| match backend.freshness() {
            Freshness::Chosen => {
                self.record(&record);
                Ok(())
            }
            Freshness::Reported => self.append(&record).with_context(|| {
                format!(
                    "could not record the conversation it reported in {}",
                    self.log.display()
                )
            }),
        });
        match started {
            Ok(()) => {
                // Mission Control shows the window as soon as it is proved.
                self.publish(&invocation.agent, &record);
                Ok(Window {
                    agent: invocation.agent.clone(),
                    attempt: attempt.clone(),
                    session,
                    tree,
                    sessions,
                    since,
                    conversation: reported.unwrap_or_default(),
                    used: Used::first(invocation.tag),
                    failed: false,
                    record,
                })
            }
            Err(error) => {
                let stopped =
                    self.stop(&session, attempt, (agent, since), &mut tree, &mut sessions);
                if stopped.is_ok() {
                    if let Err(error) = self.track(&invocation.agent, None) {
                        eprintln!("warning: could not record {session} as stopped: {error:#}");
                    }
                }
                record["outcome"] = json!("failed");
                record["cleanup_status"] = json!(if stopped.is_ok() {
                    "stopped"
                } else {
                    "unconfirmed"
                });
                self.record(&record);
                self.publish(&invocation.agent, &record);
                let error = error.context(format!(
                    "agent '{}' invocation {}: worker attempt {} did not start a fresh conversation",
                    invocation.agent, invocation.id, attempt.id
                ));
                match stopped {
                    Ok(()) => Err(error),
                    Err(stop) => Err(stop.context(format!(
                        "agent '{}' invocation {}: worker attempt {} was not confirmed stopped, so its effects are withheld",
                        invocation.agent, invocation.id, attempt.id
                    ))),
                }
            }
        }
    }

    /// Whether the window's worker still holds the conversation it started
    /// with. A later invocation in a different conversation would have
    /// reached something the window did not promise.
    fn same_conversation(
        &self,
        window: &Window,
        backend: &dyn crate::backend::Backend,
    ) -> Result<()> {
        let client = &self.launcher.client;
        let pane_pid = client.get_pane_pid(&window.session)?;
        let stamp = client.session_delivery(&window.session);
        let target = crate::backend::Target {
            name: &window.session,
            pane_pid,
            stamp: stamp.as_deref(),
        };
        match backend.conversation_id(&target) {
            Some(native) if native == window.conversation => Ok(()),
            Some(native) => bail!(
                "its worker moved to conversation {native} from {}; the window's writes are refused",
                window.conversation
            ),
            None => bail!(
                "its worker no longer reports conversation {}; the window's writes are refused",
                window.conversation
            ),
        }
    }

    /// End `slot`'s window: stop its worker, see its processes gone, and
    /// record how it went.
    fn close(&self, slot: &mut Option<Window>) -> Result<()> {
        let Some(mut window) = slot.take() else {
            return Ok(());
        };
        let agent = &self.states[&window.agent];
        let stopped = self.stop(
            &window.session,
            &window.attempt,
            (agent, window.since),
            &mut window.tree,
            &mut window.sessions,
        );
        if stopped.is_ok() {
            if let Err(error) = self.track(&window.agent, None) {
                eprintln!(
                    "warning: could not record {} as stopped: {error:#}",
                    window.session
                );
            }
        }
        window.record["outcome"] = json!(if window.failed { "failed" } else { "completed" });
        window.record["cleanup_status"] = json!(if stopped.is_ok() {
            "stopped"
        } else {
            "unconfirmed"
        });
        self.record(&window.record);
        self.publish(&window.agent, &window.record);
        stopped
    }

    /// Stop every open window, as the run ends.
    fn close_all(&self) -> Result<()> {
        let mut result = Ok(());
        for (agent, window) in &self.windows {
            let mut slot = window
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Err(error) = self.close(&mut slot) {
                eprintln!("warning: could not stop the worker of agent '{agent}': {error:#}");
                if result.is_ok() {
                    result =
                        Err(error.context(format!("could not stop the worker of agent '{agent}'")));
                }
            }
        }
        result
    }

    fn publish(&self, agent: &str, record: &Value) {
        if let Some(publisher) = &self.publisher {
            publisher.agent_attempt(agent, record);
        }
    }

    /// Wait for the started worker to report the conversation it opened,
    /// into `reported`, and check that conversation is new.
    fn opened_conversation(
        &self,
        session: &str,
        backend: &dyn crate::backend::Backend,
        attempt: &manager::TopologyAttempt,
        since: std::time::SystemTime,
        (tree, sessions): (&mut Vec<(u32, String)>, &mut BTreeSet<u32>),
        reported: &mut Option<String>,
    ) -> Result<()> {
        let client = &self.launcher.client;
        let deadline = Instant::now() + WORKER_START_TIMEOUT;
        loop {
            let pane_pid = client.get_pane_pid(session)?;
            *tree = client.session_process_tree(session)?;
            sessions.extend(crate::process::sessions(tree));
            let stamp = client.session_delivery(session);
            let target = crate::backend::Target {
                name: session,
                pane_pid,
                stamp: stamp.as_deref(),
            };
            match backend.conversation_id(&target) {
                Some(native) => {
                    let verified = fresh_conversation(
                        backend.freshness(),
                        &attempt.native_session,
                        &native,
                        &self.seen,
                        || backend.prove_fresh(&target, &native, since),
                    );
                    *reported = Some(native);
                    return verified;
                }
                None if Instant::now() < deadline => thread::sleep(Duration::from_millis(250)),
                None => bail!(
                    "it never reported a conversation within {:?}",
                    WORKER_START_TIMEOUT
                ),
            }
        }
    }

    /// Stop the worker's process tree, and whatever it left running outside
    /// it (see [`crate::process::leftovers`], and on macOS
    /// [`crate::process::touching`] its instance's workspace since `since`),
    /// and see them gone; then remove the attempt's own files.
    fn stop(
        &self,
        session: &str,
        attempt: &manager::TopologyAttempt,
        (agent, since): (&AgentState, std::time::SystemTime),
        tree: &mut Vec<(u32, String)>,
        sessions: &mut BTreeSet<u32>,
    ) -> Result<()> {
        let client = &self.launcher.client;
        if client.has_session(session)? {
            let live = client.session_process_tree(session)?;
            sessions.extend(crate::process::sessions(&live));
            tree.extend(live);
            crate::backend::kill_worker(client, session, true)?;
        }
        let marker = format!("{ATTEMPT_MARKER}={}", attempt.id);
        let deadline = Instant::now() + WORKER_STOP_TIMEOUT;
        #[cfg(target_os = "macos")]
        let workspace: Vec<PathBuf> = self
            .launcher
            .workspaces
            .get(&agent.instance)
            .map(|(worktree, temp)| vec![worktree.clone(), temp.clone()])
            .context("agent instance has no workspace")?;
        #[cfg(not(target_os = "macos"))]
        let _ = (agent, since);
        loop {
            let left = crate::process::leftovers(sessions, &marker);
            // macOS hides its own binaries' environments, the shells' among
            // them, so one that left the session is found by what it touches
            // instead: never this runtime or another live worker, whose
            // processes may share the workspace.
            #[cfg(target_os = "macos")]
            let left = {
                let spared = crate::process::descendants(
                    client
                        .other_pane_pids(session)?
                        .into_iter()
                        .chain([std::process::id()]),
                );
                let mut left = left;
                for found in crate::process::touching(&workspace, since, &spared)? {
                    if !left.contains(&found) {
                        left.push(found);
                    }
                }
                left
            };
            crate::process::signal_tree(&left, "-KILL");
            if !crate::process::tree_alive(tree)
                && !crate::process::tree_alive(&left)
                && !client.has_session(session)?
            {
                break;
            }
            anyhow::ensure!(
                Instant::now() < deadline,
                "worker processes of {session} were still running {:?} after they were stopped: {:?}",
                WORKER_STOP_TIMEOUT,
                left.iter().map(|(pid, _)| pid).collect::<Vec<_>>()
            );
            thread::sleep(Duration::from_millis(100));
        }
        let files =
            manager::attempt_mcp_dir(&self.launcher.omar_dir, self.launcher.ea_id, &attempt.id);
        if let Err(error) = fs::remove_dir_all(&files) {
            if error.kind() != std::io::ErrorKind::NotFound {
                eprintln!("warning: could not remove {}: {error}", files.display());
            }
        }
        Ok(())
    }

    /// Best effort: a record that cannot be written does not decide the run.
    fn record(&self, record: &Value) {
        if let Err(error) = self.append(record) {
            eprintln!(
                "warning: could not record worker attempt in {}: {error}",
                self.log.display()
            );
        }
    }

    fn append(&self, record: &Value) -> std::io::Result<()> {
        let line = format!("{record}\n");
        fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .and_then(|mut file| file.write_all(line.as_bytes()))
    }
}

/// Every conversation an attempt recorded in `log`, in this run or an earlier
/// one of the same deployment. No log is none; one that cannot be read, or
/// has a line that is not a record, is an error.
fn reported_conversations(log: &Path) -> Result<BTreeSet<String>, String> {
    let text = match fs::read_to_string(log) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeSet::new()),
        Err(error) => return Err(format!("could not read {}: {error}", log.display())),
    };
    let mut seen = BTreeSet::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let record: Value = serde_json::from_str(line).map_err(|error| {
            format!("{} has a line that is not a record: {error}", log.display())
        })?;
        if let Some(native) = record["native_session_id"].as_str() {
            seen.insert(native.to_owned());
        }
    }
    Ok(seen)
}

/// Whether `reported`, the conversation a newly started worker opened, is a
/// new one, by the backend's form of proof. Either way it joins `seen`, so no
/// later attempt can report it again; `prove` is the backend's own check,
/// run once the id itself has passed.
fn fresh_conversation(
    freshness: Freshness,
    chosen: &str,
    reported: &str,
    seen: &Mutex<Result<BTreeSet<String>, String>>,
    prove: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if freshness == Freshness::Chosen && reported != chosen {
        bail!("it opened conversation {reported}, not the new conversation {chosen} it was given");
    }
    if reported.trim().is_empty() {
        bail!("it reported an empty conversation id");
    }
    {
        let mut seen = seen
            .lock()
            .map_err(|_| anyhow::anyhow!("conversation log lock poisoned"))?;
        match &mut *seen {
            Ok(seen) => {
                if !seen.insert(reported.to_owned()) {
                    bail!("it opened conversation {reported}, which an earlier attempt already had");
                }
            }
            // A chosen id was minted for this attempt alone; only a minted one
            // rests on the log.
            Err(_) if freshness == Freshness::Chosen => {}
            Err(error) => bail!(
                "the conversations earlier attempts had are unknown, so {reported} cannot be shown new: {error}"
            ),
        }
    }
    prove().with_context(|| format!("conversation {reported} could not be shown new"))
}

/// A body reaches its own instance's state and no other's.
///
/// Codegen binds only the invoking instance's variables, so a body built here
/// cannot reach further. The check is what the VM trusts instead of the
/// binary, which it did not write.
fn state_writes_stay_in_instance(
    state: &VmState,
    invocation: &InvocationSpec,
    writes: &BTreeMap<String, Value>,
) -> Result<()> {
    match writes.keys().find(|name| {
        state.state_vars.contains_key(*name) && !invocation.state_values.contains_key(*name)
    }) {
        Some(name) => bail!(
            "reaction '{}' wrote state '{name}' outside its instance",
            invocation.reaction_id
        ),
        None => Ok(()),
    }
}

/// Sends a reaction to its compiled body when it has one, and to its agent
/// otherwise. One run may hold both kinds.
struct DispatchExecutor<'a, E: ReactionExecutor> {
    state: &'a VmState,
    code: Option<crate::reaction::Reactions>,
    /// Set by an operator's hard stop: a topology-only request in flight is
    /// abandoned and its process killed.
    abort: Arc<AtomicBool>,
    agents: E,
    workspace_dirs: BTreeMap<String, (PathBuf, PathBuf)>,
}

impl<E: ReactionExecutor> ReactionExecutor for DispatchExecutor<'_, E> {
    fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
        if let Some(deadline) = &invocation.expired {
            return self.handle_deadline(&invocation, deadline);
        }
        let handled = invocation.deadline_handler.then(|| invocation.clone());
        let writes = self.dispatch(invocation)?;
        match (handled, writes.get(crate::reaction::EXPIRED)) {
            // A sandboxed run builds handlers in the team's sandbox, not
            // here: the expiry goes back to `SandboxExecutor`, which sends it there.
            (Some(invocation), Some(deadline)) if self.code.is_some() => {
                self.handle_deadline(&invocation, deadline)
            }
            _ => Ok(writes),
        }
    }
}

impl<E: ReactionExecutor> DispatchExecutor<'_, E> {
    /// The program's deadline handler, run in an expired invocation's place
    /// with the names the invocation had: its writes are what the invocation
    /// answers, checked against the same contract. Warning and writing a
    /// fallback carry on; `request_stop()` stops the run, and a handler that
    /// fails (`panic!`, an `Err`) fails it.
    fn handle_deadline(
        &self,
        invocation: &InvocationSpec,
        deadline: &Value,
    ) -> Result<BTreeMap<String, Value>> {
        let reaction = &self.state.reactions[&invocation.reaction_id];
        eprintln!(
            "reaction '{}' invocation '{}' passed its {} deadline; running its deadline handler",
            invocation.reaction_id,
            invocation.id,
            deadline.as_str().unwrap_or_default()
        );
        let code = self
            .code
            .as_ref()
            .context("deadline handlers were not built")?;
        let writes = code
            .handle_deadline(
                self.state,
                &invocation.reaction_id,
                &invocation.trigger_values,
                &invocation.state_values,
                self.workspace_dirs.get(&reaction.instance),
            )
            .with_context(|| {
                format!(
                    "deadline handler of reaction '{}' invocation '{}'",
                    invocation.reaction_id, invocation.id
                )
            })?;
        state_writes_stay_in_instance(self.state, invocation, &writes)?;
        let effects: BTreeMap<_, _> = writes
            .iter()
            .filter(|(name, _)| {
                !self.state.state_vars.contains_key(*name) && name.as_str() != crate::reaction::STOP
            })
            .map(|(name, value)| (name.clone(), value.clone()))
            .collect();
        // A handler may write an enum port, which its Rust `String` does not
        // enforce, so each value is checked here.
        for (port, value) in &effects {
            let port_type = &self.state.ports[port];
            validate_declared(&port_type.ty, port_type.declared.as_deref(), value)
                .with_context(|| format!("deadline handler wrote '{port}'"))?;
        }
        validate_contract(&invocation.contract, &effects).with_context(|| {
            format!(
                "deadline handler of reaction '{}' did not honour contract '{}'",
                invocation.reaction_id, invocation.contract
            )
        })?;
        Ok(writes)
    }

    fn dispatch(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
        if let Some(backend) = self
            .state
            .agents
            .get(&invocation.agent)
            .and_then(|agent| crate::backend::by_name(&agent.backend))
            .filter(|backend| backend.topology_only())
        {
            let rendered = render_prompt(&invocation.prompt, &prompt_values(&invocation))?;
            let answer = backend.invoke_topology(&crate::backend::TopologyInvocation {
                effects: &invocation.allowed_effects,
                triggers: &invocation.trigger_values,
                instructions: &rendered,
                deadline: invocation.within,
                model: self.state.agents[&invocation.agent].model.as_deref(),
                cancel: Some(&self.abort),
            });
            // Bounded by `within` like any agent, so its expiry means the same.
            let writes = match answer {
                Err(error) if error.is::<crate::backend::DeadlineExpired>() => {
                    return expired(&invocation, invocation.within.unwrap_or(NEVER));
                }
                answer => answer?,
            };
            validate_contract(&invocation.contract, &writes)?;
            for (port, value) in &writes {
                let port_type = self
                    .state
                    .ports
                    .get(port)
                    .context("backend wrote an unknown port")?;
                validate_declared(&port_type.ty, port_type.declared.as_deref(), value)?;
            }
            return Ok(writes);
        }
        if let Some(code) = &self.code {
            if code.handles(&invocation.reaction_id) {
                let deadline = invocation.within.unwrap_or(NEVER);
                let Some(writes) = code.invoke_in(
                    self.state,
                    &invocation.reaction_id,
                    &invocation.trigger_values,
                    &invocation.state_values,
                    deadline,
                    self.workspace_dirs
                        .get(&self.state.reactions[&invocation.reaction_id].instance),
                )?
                else {
                    // Killed with nothing written, so its instance keeps the
                    // state it had before the invocation.
                    return expired(&invocation, deadline);
                };
                state_writes_stay_in_instance(self.state, &invocation, &writes)?;
                // State comes back beside the effects and is not one of them.
                let effects: BTreeMap<_, _> = writes
                    .iter()
                    .filter(|(name, _)| {
                        !self.state.state_vars.contains_key(*name)
                            && name.as_str() != crate::reaction::STOP
                    })
                    .map(|(name, value)| (name.clone(), value.clone()))
                    .collect();
                validate_contract(&invocation.contract, &effects)?;
                return Ok(writes);
            }
        }
        let mut invocation = invocation;
        if invocation.check.is_some() {
            invocation.workspace = self
                .workspace_dirs
                .get(&self.state.reactions[&invocation.reaction_id].instance)
                .cloned();
        }
        self.agents.invoke(invocation)
    }
}

/// The host trusts only typed, contract-checked invocation results from the VM.
struct SandboxExecutor<'a, E> {
    state: &'a VmState,
    workers: BTreeMap<String, crate::sandbox::Worker>,
    workspaces: &'a BTreeMap<String, crate::workspace::Workspace>,
    root: &'a Path,
    host: E,
    /// Where the check runs a sandbox sends back are reported.
    checks: InvocationRegistry,
}
impl<E: ReactionExecutor> ReactionExecutor for SandboxExecutor<'_, E> {
    fn invoke(&self, mut invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
        let reaction = &self.state.reactions[&invocation.reaction_id];
        if self.workers.is_empty()
            || self
                .state
                .agents
                .get(&invocation.agent)
                .is_some_and(|a| is_web_backend(&a.backend))
        {
            let writes = self.host.invoke(invocation.clone())?;
            let Some(deadline) = writes.get(crate::reaction::EXPIRED) else {
                return Ok(writes);
            };
            // Expired on the host; its handler is the team's code, which
            // runs in the team's sandbox.
            invocation.expired = Some(deadline.clone());
        }
        let workspace = &self.workspaces[&reaction.instance];
        for (name, value) in &mut invocation.trigger_values {
            if let Some(port) = self.state.ports.get(name) {
                crate::sandbox::map_input_paths(value, &port.ty, workspace, self.root)?;
            }
        }
        let worker = self
            .workers
            .get(&reaction.instance)
            .context("missing team sandbox")?;
        // A deadline handler has no deadline of its own, so neither has the
        // wait for it; the VM still holds the invocation to its `within`.
        let wait = if invocation.deadline_handler {
            NEVER
        } else {
            invocation
                .within
                .unwrap_or(NEVER)
                .saturating_add(Duration::from_secs(20))
        };
        let response = worker.exchange(serde_json::to_value(&invocation)?, wait)?;
        // Only this invocation's runs, typed and bounded: the VM is not trusted.
        let checks = response.get("checks").and_then(Value::as_array);
        for check in checks.into_iter().flatten() {
            if check.get("task_id").and_then(Value::as_u64) != Some(invocation.id)
                || check.get("reaction").and_then(Value::as_str)
                    != Some(invocation.reaction_id.as_str())
            {
                continue;
            }
            let Some(Ok(mut run)) = check
                .get("run")
                .map(|run| serde_json::from_value::<crate::check::CheckRun>(run.clone()))
            else {
                continue;
            };
            if run.output.len() > crate::check::OUTPUT_LIMIT {
                let mut start = run.output.len() - crate::check::OUTPUT_LIMIT;
                while !run.output.is_char_boundary(start) {
                    start += 1;
                }
                run.output.drain(..start);
                run.truncated = true;
            }
            self.checks.report_check(
                &invocation.reaction_id,
                invocation.id,
                (invocation.tag.timestamp, invocation.tag.microstep),
                &run,
            );
        }
        if let Some(error) = response.get("error") {
            bail!("sandbox worker: {error}");
        }
        let writes: BTreeMap<String, Value> = serde_json::from_value(
            response
                .get("writes")
                .context("missing sandbox writes")?
                .clone(),
        )?;
        validate_sandbox_writes(self.state, &invocation, &writes)?;
        Ok(writes)
    }
}
fn validate_sandbox_writes(
    state: &VmState,
    invocation: &InvocationSpec,
    writes: &BTreeMap<String, Value>,
) -> Result<()> {
    let reaction = &state.reactions[&invocation.reaction_id];
    // Code (a body or a deadline handler) may also write its own state and
    // ask the run to stop.
    let code = reaction.body.is_some() || reaction.deadline_handler.is_some();
    let mut effects = BTreeMap::new();
    for (name, value) in writes {
        if code && name == crate::reaction::STOP {
            continue;
        }
        if code && invocation.state_values.contains_key(name) {
            validate_value(&state.state_vars[name].ty, value)?;
        } else {
            let ty = invocation
                .allowed_effects
                .get(name)
                .context("sandbox wrote outside invocation effects")?;
            validate_value(ty, value)?;
            effects.insert(name.clone(), value.clone());
        }
    }
    validate_contract(&invocation.contract, &effects)
}

/// A worker receives only its team's definitions and initial values. The host
/// retains routing and other teams' parameters/state, including nested teams.
fn sandbox_state(state: &VmState, instance: &str) -> VmState {
    let mut local = state.clone();
    local.instances.retain(|name, _| name == instance);
    local
        .agents
        .retain(|_, agent| agent.instance == instance && !is_web_backend(&agent.backend));
    local
        .reactions
        .retain(|_, reaction| reaction.instance == instance);
    let referenced: BTreeSet<_> = local
        .reactions
        .values()
        .flat_map(|reaction| reaction.triggers.iter().chain(&reaction.effects))
        .cloned()
        .collect();
    // Parents may consume child outputs; retain their schemas, not child values.
    local.ports.retain(|name, _| referenced.contains(name));
    local.timers.retain(|name, _| referenced.contains(name));
    local.state_vars.retain(|_, var| var.instance == instance);
    local.params.retain(|_, param| param.instance == instance);
    local.connections.clear();
    local
}

/// A setup has no time limit, so neither does the wait for a VM that runs one.
fn sandbox_init_timeout(init: &crate::sandbox::Init) -> Duration {
    let setup = init.resumed_from.is_none()
        && init
            .state
            .instances
            .values()
            .any(|instance| instance.setup.is_some());
    if setup {
        Duration::MAX
    } else {
        Duration::from_secs(180)
    }
}

/// Internal VM-side service. No host paths other than the two mounts are used.
/// stdout is reserved for bounded protocol frames; backend panes/logs stay in VM.
pub fn sandbox_worker() -> Result<()> {
    let mut input = BufReader::new(std::io::stdin());
    let mut init: crate::sandbox::Init =
        serde_json::from_slice(&crate::sandbox::read_frame(&mut input)?)?;
    anyhow::ensure!(
        init.protocol == crate::sandbox::PROTOCOL,
        "sandbox protocol mismatch"
    );
    let local_root = dirs::home_dir()
        .context("sandbox home")?
        .join(".omar-sandbox");
    fs::create_dir_all(&local_root)?;
    let generated = local_root.join("generated");
    let runtime_dir = local_root.join("runtime");
    let worktree = init.workspace.worktree(&init.root);
    let config = TopologyRunConfig {
        run_id: None,
        ea_id: 0,
        omar_dir: &local_root,
        generated: &generated,
        base_prefix: "omar-team-",
        health_idle_warning: 15,
        sandbox_template: None,
        inputs: &[],
        replace: true,
        retry: init.retry,
        pace: Pace::Fast,
        diagram_address: None,
        diagram_ready: None,
        trace_path: None,
        panel_ready: None,
        // The host checkpoints and owns the workspace's lifetime.
        checkpoint_policy: None,
        keep_workspaces: true,
        program_path: None,
        // The host keeps the inbox: a sandbox worker only answers invocations.
        inbox: None,
        // The host read them; only this instance's agents' come in `init`.
        secrets: Arc::new(crate::grants::Secrets::from_values(
            &init.state,
            std::mem::take(&mut init.secrets),
        )),
    };
    let server = InvocationServer::start()?;
    // Check runs go back to the host with each result: the host keeps the
    // run's check log and diagram stream.
    let checks = Arc::new(Mutex::new(Vec::new()));
    let sink = checks.clone();
    server
        .registry
        .set_check_sink(Box::new(move |reaction, task_id, _tag, run| {
            if let Ok(mut runs) = sink.lock() {
                runs.push(json!({"reaction": reaction, "task_id": task_id, "run": run}));
            }
        }));
    let client = TmuxClient::new("omar-team-");
    let workspaces = BTreeMap::from([(init.workspace.instance.clone(), init.workspace.clone())]);
    let mut sessions = BTreeMap::new();
    let trusted = Arc::new(Mutex::new(crate::backend::codex::TrustedProjects::new()));
    let result = (|| -> Result<()> {
        let code = crate::reaction::build(&init.state, &generated)?
            .map(|code| code.with_cleanup_directory(local_root.join("reactions")));
        if init.resumed_from.is_none() {
            run_setups(&init.state, &workspaces, &init.root, &runtime_dir)?;
        }
        crate::sandbox::write_frame(
            &mut std::io::stdout(),
            &json!({"protocol": crate::sandbox::PROTOCOL}),
        )?;
        // The host releases this barrier only after every VM's setup succeeds.
        let launch: Value = serde_json::from_slice(&crate::sandbox::read_frame(&mut input)?)?;
        anyhow::ensure!(
            launch.get("protocol").and_then(Value::as_u64) == Some(crate::sandbox::PROTOCOL as u64)
                && launch.get("launch").and_then(Value::as_bool) == Some(true),
            "expected sandbox launch after setup"
        );
        let mut launcher = AgentLauncher::new(
            &init.state,
            &client,
            &runtime_dir,
            &server,
            &config,
            (&workspaces, &init.root),
            trusted.clone(),
            init.resumed_from.as_ref(),
        );
        launcher.sandboxed = true;
        spawn_topology_agents(&init.state, &launcher, config.replace, &mut sessions)?;
        let executor = DispatchExecutor {
            state: &init.state,
            code,
            abort: Arc::default(),
            workspace_dirs: BTreeMap::from([(
                init.workspace.instance.clone(),
                (worktree.clone(), init.workspace.temp(&init.root)),
            )]),
            agents: AgentReactionExecutor {
                client: client.clone(),
                team: init.state.team.clone(),
                registry: server.registry.clone(),
                retry: init.retry,
                launcher: Some(launcher.clone()),
                agents: init.state.agents.clone(),
                web: BTreeSet::new(),
                // `launch` refuses a sandboxed run with a `per` agent.
                scoped: None,
            },
        };
        crate::sandbox::write_frame(
            &mut std::io::stdout(),
            &json!({"protocol": crate::sandbox::PROTOCOL}),
        )?;
        loop {
            let bytes = crate::sandbox::read_frame(&mut input)?;
            let invocation: InvocationSpec = serde_json::from_slice(&bytes)?;
            let result = executor.invoke(invocation);
            let checks: Vec<Value> = checks
                .lock()
                .map(|mut runs| std::mem::take(&mut *runs))
                .unwrap_or_default();
            let reply = match result {
                Ok(writes) => json!({
                    "protocol": crate::sandbox::PROTOCOL,
                    "writes": writes,
                    "checks": checks,
                }),
                Err(error) => json!({
                    "protocol": crate::sandbox::PROTOCOL,
                    "error": format!("{error:#}"),
                    "checks": checks,
                }),
            };
            crate::sandbox::write_frame(&mut std::io::stdout(), &reply)?;
        }
    })();
    if let Err(error) = &result {
        let _ = crate::sandbox::write_frame(
            &mut std::io::stdout(),
            &json!({"protocol": crate::sandbox::PROTOCOL, "error": format!("{error:#}")}),
        );
    }
    let _ = deploy::teardown_sessions(&client, &sessions, &deploy::logs_dir(&runtime_dir));
    result
}

pub struct TopologyRunConfig<'a> {
    pub ea_id: crate::ea::EaId,
    pub omar_dir: &'a Path,
    /// Where this program's generated artifacts go, from `generated_dir`.
    pub generated: &'a Path,
    pub base_prefix: &'a str,
    pub health_idle_warning: i64,
    pub sandbox_template: Option<&'a str>,
    pub inputs: &'a [String],
    pub replace: bool,
    /// How long an agent may leave an invocation unanswered before it is
    /// retried: told again, then restarted.
    pub retry: Duration,
    /// How the run's logical clock is paced against the wall clock.
    pub pace: Pace,
    pub diagram_address: Option<std::net::SocketAddr>,
    /// Receives the bound diagram address once the server is up. `omar serve`
    /// needs it while the run is still in flight; `omar run` prints it instead.
    pub diagram_ready: Option<mpsc::Sender<std::net::SocketAddr>>,
    pub trace_path: Option<PathBuf>,
    /// Receives the invocation service's address and token once it is up.
    ///
    /// A `web` agent has nothing spawned for it, so nothing is ever handed the
    /// credentials a pane's MCP sidecar gets from its context file. Without
    /// this the daemon cannot answer on a client's behalf, and a web-backed
    /// reaction would always sit until its deadline.
    pub panel_ready: Option<mpsc::Sender<PanelAccess>>,
    /// How often the run checkpoints on its own; `None` is the default hour.
    pub checkpoint_policy: Option<checkpoint::Policy>,
    /// Keep the instances' workspaces when the run ends; otherwise they go
    /// with it. A resume takes the paused run's choice.
    pub keep_workspaces: bool,
    /// The program file, recorded in checkpoints so a resume can place
    /// generated code beside it. `None` for a program that arrived over HTTP.
    pub program_path: Option<&'a Path>,
    /// Where events for the program's physical actions arrive. `None` runs
    /// it deaf to the outside, ending when its queue empties.
    pub inbox: Option<Arc<Inbox>>,
    /// What the run read from the vault for its agents' environments,
    /// resolved before it starts (`grants::Secrets::resolve`).
    pub secrets: Arc<crate::grants::Secrets>,
    /// The `omar serve` run this is, which its agents' usage is recorded
    /// against; `None` for `omar run`.
    pub run_id: Option<String>,
}

/// Where a run's invocations are answered, and the secret that authorises it.
///
/// Loopback-only and per run, like the service it points at. Held by the daemon
/// rather than handed to a browser: it authorises writing any effect of any
/// invocation in the run, which is not a capability a page should carry.
#[derive(Debug, Clone)]
pub struct PanelAccess {
    pub endpoint: String,
    pub token: String,
    /// The `web` agents in this run. Everything else answers through its own
    /// pane, and a panel has no business offering to answer for them.
    pub agents: BTreeSet<String>,
}

/// How a run ended when it did not fail: it drained its queue, or an
/// operator's stop closed it at a tag boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunEnd {
    Completed,
    Stopped,
    /// Ended at a checkpoint it can continue from.
    Paused,
    /// Ended by an operator's hard stop, without waiting for the tag in
    /// flight; that tag's writes are dropped.
    HardStopped,
}

/// How a hard-stopped run's record history begins its last entry, which is
/// how a recovered record is told apart from any other CANCELLED one.
pub const HARD_STOPPED: &str = "hard stopped by operator";

/// How a run ended, with the output ports and state variables it ended with.
pub struct RunOutcome {
    pub end: RunEnd,
    pub outputs: BTreeMap<String, Value>,
    pub state: BTreeMap<String, Value>,
    /// The live diagram as the run left it, when one was served: a paused
    /// run's picture outlives its diagram server.
    pub diagram: Option<crate::diagram::DiagramSnapshot>,
}

/// Advance the shared record and persist it, as one step.
fn advance_record(
    record: &Arc<Mutex<deploy::DeploymentRecord>>,
    dir: &Path,
    next: DeploymentState,
    detail: Option<&str>,
) -> Result<()> {
    let mut guard = record
        .lock()
        .map_err(|_| anyhow::anyhow!("deployment record lock poisoned"))?;
    guard.advance(next, detail)?;
    guard.save(dir)
}

/// Cleanup must use the deployment's launch identity, never ambient tmux
/// state. Unknown ownership prevents final snapshots.
fn cleanup_recorded_sessions(
    record: &Arc<Mutex<deploy::DeploymentRecord>>,
    sessions: &BTreeMap<String, String>,
    dir: &Path,
) -> Vec<String> {
    let guard = match record.lock() {
        Ok(guard) => guard,
        Err(_) => return vec!["deployment record lock poisoned".into()],
    };
    if !guard.sandboxes.is_empty() {
        return crate::sandbox::stop_all(&guard.sandboxes);
    }
    if sessions.is_empty() {
        return Vec::new();
    }
    match guard.session_client() {
        Ok(client) => deploy::teardown_sessions(&client, sessions, &deploy::logs_dir(dir)),
        Err(error) => vec![format!("{error:#}")],
    }
}

/// The failure funnel: keep pane output as logs, kill the sessions, record
/// FAILED. Best effort; the caller reports the error already on its way out.
fn fail_deployment(
    record: &Arc<Mutex<deploy::DeploymentRecord>>,
    dir: &Path,
    sessions: &BTreeMap<String, String>,
    error: &anyhow::Error,
) {
    let failures = cleanup_recorded_sessions(record, sessions, dir);
    for failure in &failures {
        eprintln!("warning: session not cleaned up: {failure}");
    }
    if let Ok(mut guard) = record.lock() {
        let message = format!("{error:#}");
        let _ = guard.advance(DeploymentState::Failed, Some(&message));
        guard.error = Some(message);
        guard.sessions_cleaned = failures.is_empty();
        let _ = guard.save(dir);
    }
    let _ = deploy::clear_stop(dir);
    let _ = deploy::clear_hard_stop(dir);
}

/// A hard stop already killed the scoped workers, so one it could not see
/// gone does not turn the operator's stop into a failure. It is still
/// returned as unconfirmed: something may be writing, so the workspaces must
/// not be finalized.
fn excuse_cut_cleanup(outcome: &Result<LoopEnd>, cleanup: Result<()>) -> (Result<()>, Vec<String>) {
    match (outcome, cleanup) {
        (Ok(LoopEnd::Cut { .. }), Err(error)) => {
            eprintln!("warning: after a hard stop: {error:#}");
            (Ok(()), vec![format!("{error:#}")])
        }
        (_, cleanup) => (cleanup, Vec::new()),
    }
}

/// The run's checkpoint controller: physical-time scheduling, each team
/// instance's file version, and atomic publication, all keyed to one
/// deployment. The event loop asks it at tag boundaries; it never interrupts
/// a tag.
struct RunCheckpointer<'a> {
    /// When a usage limit pauses the run.
    limits: crate::limits::Policy,
    limit_scopes: Vec<crate::limits::Scope>,
    omar_dir: &'a Path,
    dir: PathBuf,
    store: checkpoint::Store,
    record: Arc<Mutex<deploy::DeploymentRecord>>,
    workspaces: &'a BTreeMap<String, crate::workspace::Workspace>,
    program: Value,
    program_path: Option<String>,
    /// The program's source, read once at the start so an edit to the file
    /// after it was compiled does not reach the checkpoints.
    source: Option<checkpoint::Source>,
    team: String,
    ea_id: u32,
    pace: Pace,
    agents: BTreeMap<String, checkpoint::AgentContext>,
    schedule: Mutex<Schedule>,
}

struct Schedule {
    policy: checkpoint::Policy,
    /// When the next physical-time capture is due; none without a period.
    next_due: Option<Instant>,
    /// The tag the last capture of any kind described, so a logical cadence
    /// counts from it and a boundary revisited mid-wait is not captured twice.
    last_captured_tag: Option<(u64, u64)>,
    sequence: u64,
    parent: Option<String>,
}

impl Schedule {
    /// Whether an automatic capture is due at a boundary that completed
    /// `state.completed_tag`: the physical deadline passed, or the tags
    /// crossed into a new logical period since the last capture.
    fn due(&self, now: Instant, state: &ExecutionState) -> bool {
        if self.next_due.is_some_and(|at| now >= at) {
            return true;
        }
        let Some(completed) = state.completed_tag else {
            return false;
        };
        if self.last_captured_tag == Some(completed) {
            return false;
        }
        if self.policy.every_tag {
            return true;
        }
        let period = self.policy.logical_period_ns;
        if period == 0 {
            return false;
        }
        let last = self.last_captured_tag.map_or(0, |(t, _)| t / period);
        completed.0 / period > last
    }
}

impl<'a> RunCheckpointer<'a> {
    #[allow(clippy::too_many_arguments)]
    fn new(
        omar_dir: &'a Path,
        dir: &Path,
        record: Arc<Mutex<deploy::DeploymentRecord>>,
        workspaces: &'a BTreeMap<String, crate::workspace::Workspace>,
        state: &VmState,
        bytecode: &Bytecode,
        config: &TopologyRunConfig<'_>,
        resumed_from: Option<&checkpoint::Manifest>,
        invocation_token: &str,
    ) -> Result<Self> {
        let store = checkpoint::Store::new(dir);
        // A fresh run starts its own lineage: an earlier run's checkpoints
        // are set aside, so a rollback can only choose from this run's.
        if resumed_from.is_none() {
            if let Some(archived) = store.archive()? {
                println!(
                    "Checkpoints of the previous run moved to {}",
                    archived.display()
                );
            }
        }
        // An operator's live change outlives the runner that saw it; a launch
        // override starts a fresh policy; otherwise the default hour.
        let policy = match (config.checkpoint_policy, deploy::read_policy(dir)?) {
            (Some(policy), _) => policy,
            (None, Some(saved)) if resumed_from.is_some() => saved,
            (None, _) => resumed_from.map(|m| m.policy).unwrap_or_default(),
        };
        deploy::write_policy(dir, policy)?;
        let (existing, problems) = store.list()?;
        for problem in problems {
            eprintln!("warning: ignoring unreadable checkpoint {problem}");
        }
        let sequence = existing.iter().map(|m| m.sequence).max().unwrap_or(0) + 1;
        let next_due = policy.physical().map(|period| Instant::now() + period);
        {
            let mut guard = record
                .lock()
                .map_err(|_| anyhow::anyhow!("deployment record lock poisoned"))?;
            guard.next_checkpoint_at = policy
                .physical()
                .map(|period| deploy::now_unix() + period.as_secs());
            guard.save(dir)?;
        }
        let program_path = config
            .program_path
            .map(|path| path.to_string_lossy().into_owned())
            .or_else(|| resumed_from.and_then(|m| m.program_path.clone()));
        let source = match config.program_path {
            Some(path) if path.extension().is_some_and(|e| e == "omar") => {
                Some(checkpoint::Source::read(path)?)
            }
            _ => match resumed_from {
                Some(manifest) => store
                    .source(&manifest.id)?
                    .map(|path| checkpoint::Source::read(&path))
                    .transpose()?,
                None => None,
            },
        };
        Ok(Self {
            limits: crate::limits::Policy::load(omar_dir)?,
            limit_scopes: state
                .agents
                .iter()
                .map(|(name, agent)| {
                    crate::limits::workflow_scope(
                        canonical_backend(&agent.backend),
                        invocation_token,
                        name,
                    )
                })
                .collect(),
            omar_dir,
            dir: dir.to_path_buf(),
            store,
            record,
            workspaces,
            program: serde_json::to_value(bytecode)?,
            program_path,
            source,
            team: state.team.clone(),
            ea_id: config.ea_id,
            pace: config.pace,
            agents: state
                .agents
                .iter()
                .map(|(name, agent)| {
                    (
                        name.clone(),
                        checkpoint::AgentContext {
                            backend: agent.backend.clone(),
                            restoration: checkpoint::FRESH_CONVERSATION.to_string(),
                        },
                    )
                })
                .collect(),
            schedule: Mutex::new(Schedule {
                policy,
                next_due,
                last_captured_tag: resumed_from.and_then(|m| m.completed_tag),
                sequence,
                parent: resumed_from.map(|m| m.id.clone()),
            }),
        })
    }

    /// Pick up a period an operator changed while the run was going. The
    /// next deadline is one new period from the change.
    fn refresh_policy(&self, schedule: &mut Schedule) {
        let Ok(Some(saved)) = deploy::read_policy(&self.dir) else {
            return;
        };
        if saved == schedule.policy {
            return;
        }
        schedule.policy = saved;
        schedule.next_due = saved.physical().map(|period| Instant::now() + period);
        if let Ok(mut guard) = self.record.lock() {
            guard.next_checkpoint_at = saved
                .physical()
                .map(|period| deploy::now_unix() + period.as_secs());
            let _ = guard.save(&self.dir);
        }
    }
}

impl Checkpointer for RunCheckpointer<'_> {
    fn limit_reached(&self) -> Option<String> {
        crate::limits::pause_reason(
            self.limits,
            self.omar_dir,
            &self.limit_scopes,
            deploy::now_unix(),
        )
    }

    fn due(&self, state: &ExecutionState) -> bool {
        let Ok(mut schedule) = self.schedule.lock() else {
            return false;
        };
        self.refresh_policy(&mut schedule);
        schedule.due(Instant::now(), state)
    }

    fn capture(&self, state: &ExecutionState, trigger: Trigger) -> Result<String> {
        let mut schedule = self
            .schedule
            .lock()
            .map_err(|_| anyhow::anyhow!("checkpoint schedule lock poisoned"))?;
        let id = uuid::Uuid::new_v4().to_string();
        let kind = match trigger {
            Trigger::Automatic => "automatic",
            Trigger::Manual => "manual",
            Trigger::Pause => "pause",
            Trigger::Mutation => "mutation",
        };
        let label = format!("Checkpoint {} ({kind})", schedule.sequence);
        // Each instance's files, as a version its own history keeps. The
        // manifest names them; nothing is copied.
        let mut artifacts = BTreeMap::new();
        for (instance, workspace) in self.workspaces {
            let snapshot = workspace
                .snapshot(self.omar_dir, &label)
                .with_context(|| format!("snapshot instance '{instance}' files"))?;
            artifacts.insert(
                instance.clone(),
                checkpoint::ArtifactRef {
                    workspace_id: workspace.id.clone(),
                    snapshot_id: snapshot.id,
                    commit: snapshot.commit,
                },
            );
        }
        let deployment_id = self
            .record
            .lock()
            .map_err(|_| anyhow::anyhow!("deployment record lock poisoned"))?
            .deployment_id
            .clone();
        let manifest = checkpoint::Manifest {
            version: checkpoint::FORMAT,
            id: id.clone(),
            sequence: schedule.sequence,
            parent: schedule.parent.clone(),
            deployment_id,
            team: self.team.clone(),
            ea_id: self.ea_id,
            created_at: deploy::now_unix(),
            completed_tag: state.completed_tag,
            next_tag: state.next_tag(),
            trigger,
            policy: schedule.policy,
            pace: match self.pace {
                Pace::RealTime => "real_time".to_string(),
                Pace::Fast => "fast".to_string(),
            },
            program_sha256: checkpoint::sha256(&serde_json::to_vec(&self.program)?),
            program_path: self.program_path.clone(),
            state_sha256: checkpoint::sha256(&serde_json::to_vec_pretty(state)?),
            elapsed_ns: state.elapsed_ns,
            workspaces: artifacts,
            agents: self.agents.clone(),
            mutation: Vec::new(),
        };
        self.store
            .publish(&manifest, state, &self.program, self.source.as_ref())?;
        schedule.sequence += 1;
        schedule.parent = Some(id.clone());
        schedule.next_due = schedule
            .policy
            .physical()
            .map(|period| Instant::now() + period);
        schedule.last_captured_tag = state.completed_tag;
        {
            let mut guard = self
                .record
                .lock()
                .map_err(|_| anyhow::anyhow!("deployment record lock poisoned"))?;
            guard.checkpoint = Some(id.clone());
            guard.checkpoint_error = None;
            guard.next_checkpoint_at = schedule
                .policy
                .physical()
                .map(|period| deploy::now_unix() + period.as_secs());
            guard.save(&self.dir)?;
        }
        let at = state
            .completed_tag
            .map(|(t, m)| format!("({t}, {m})"))
            .unwrap_or_else(|| "start".to_string());
        println!("Checkpoint {id} published: {kind}, after tag {at}");
        Ok(id)
    }

    fn capture_failed(&self, error: &anyhow::Error, attempt: u32, held: bool) {
        eprintln!("warning: checkpoint attempt {attempt} failed: {error:#}");
        // Only a held failure is the operator's to act on; a waiting
        // `checkpoint create` must not read a retry in progress as final.
        if !held {
            return;
        }
        if let Ok(mut guard) = self.record.lock() {
            guard.checkpoint_error = Some(format!("{error:#}"));
            let _ = guard.save(&self.dir);
        }
    }
}

/// A checkpoint a run continues from, with its files already restored into
/// fresh workspaces.
struct ResumePlan {
    manifest: checkpoint::Manifest,
    state: ExecutionState,
    workspaces: BTreeMap<String, crate::workspace::Workspace>,
}

pub fn run_topology(bytecode: &Bytecode, config: TopologyRunConfig<'_>) -> Result<RunOutcome> {
    let state = verify(bytecode)?;
    if let Some(template) = config.sandbox_template {
        crate::sandbox::validate_template(template)?;
    }
    launch(&state, bytecode, config, None)
}

/// The program a paused run of `team` would resume with, and whether it
/// runs in sandboxes: what `resume_topology` will launch, read without
/// changing anything.
pub fn paused_program(
    omar_dir: &Path,
    ea_id: crate::ea::EaId,
    team: &str,
) -> Result<(VmState, bool)> {
    let runtime_dir = deploy::dir_for(omar_dir, ea_id, team);
    let record = deploy::DeploymentRecord::load(&runtime_dir)?
        .with_context(|| format!("no deployment '{team}'"))?;
    let store = checkpoint::Store::new(&runtime_dir);
    let point = store
        .resume_point()?
        .with_context(|| format!("deployment '{team}' has no complete checkpoint"))?;
    let (_, _, program) = store.load(&point.id)?;
    let state = verify(&serde_json::from_value(program)?)?;
    Ok((state, record.sandbox_template.is_some()))
}

/// Continue a paused team from its resume point: the head a rollback chose,
/// else its latest checkpoint. Files come back as new workspaces restored
/// from the captured versions; agents start fresh conversations and are
/// told so; the clock continues where the checkpoint left it.
pub fn resume_topology(config: TopologyRunConfig<'_>, team: &str) -> Result<RunOutcome> {
    let runtime_dir = deploy::dir_for(config.omar_dir, config.ea_id, team);
    let record = deploy::DeploymentRecord::load(&runtime_dir)?
        .with_context(|| format!("no deployment '{team}'"))?;
    if record.is_active() && record.pid != std::process::id() && record.runner_alive() {
        bail!(
            "deployment '{team}' is {} (pid {}); pause or stop it first",
            record.state,
            record.pid
        );
    }
    // Only a paused run: a stopped one executed tags after its last
    // checkpoint, and continuing from there would replay them.
    anyhow::ensure!(
        record.state == DeploymentState::Paused,
        "deployment '{team}' is {}; only a paused run can resume",
        record.state
    );
    let store = checkpoint::Store::new(&runtime_dir);
    let point = store
        .resume_point()?
        .with_context(|| format!("deployment '{team}' has no complete checkpoint"))?;
    let (manifest, exec, program) = store.load(&point.id)?;
    let bytecode: Bytecode = serde_json::from_value(program)?;
    let state = verify(&bytecode)?;
    anyhow::ensure!(
        state.team == team,
        "checkpoint {} is for team {}, not {team}",
        manifest.id,
        state.team
    );
    // Every instance the program declares must have a captured version, and
    // nothing else may be listed: a checkpoint that disagrees with its own
    // program cannot stand in for the run.
    let expected: BTreeSet<String> = crate::workspace::instance_owners(&state)
        .into_keys()
        .collect();
    let captured: BTreeSet<String> = manifest.workspaces.keys().cloned().collect();
    anyhow::ensure!(
        expected == captured,
        "checkpoint {} covers instances {:?}, program declares {:?}",
        manifest.id,
        captured,
        expected
    );
    let mut workspaces = BTreeMap::new();
    let result = (|| -> Result<()> {
        for (instance, artifact) in &manifest.workspaces {
            let source = crate::workspace::Workspace::load(config.omar_dir, &artifact.workspace_id)
                .with_context(|| format!("instance '{instance}' workspace"))?;
            let restored = source
                .restore(config.omar_dir, &artifact.snapshot_id)
                .with_context(|| format!("restore instance '{instance}' files"))?;
            workspaces.insert(instance.clone(), restored);
        }
        Ok(())
    })();
    if let Err(error) = result {
        for workspace in workspaces.values() {
            if let Some(root) = workspace.worktree(config.omar_dir).parent() {
                let _ = fs::remove_dir_all(root);
            }
        }
        return Err(error);
    }
    // The paused run's choices carry over: a resume is the same run, so it
    // gets fresh sandboxes from the template the run pinned, or none.
    let template = record.sandbox_template.clone();
    if let Some(template) = &template {
        crate::sandbox::validate_template(template)?;
    }
    let config = TopologyRunConfig {
        keep_workspaces: record.keep_workspaces,
        sandbox_template: template.as_deref(),
        retry: Duration::from_secs(record.retry_seconds),
        ..config
    };
    launch(
        &state,
        &bytecode,
        config,
        Some(ResumePlan {
            manifest,
            state: exec,
            workspaces,
        }),
    )
}

fn launch(
    state: &VmState,
    bytecode: &Bytecode,
    config: TopologyRunConfig<'_>,
    resume: Option<ResumePlan>,
) -> Result<RunOutcome> {
    if config.sandbox_template.is_some() {
        for (id, reaction) in &state.reactions {
            if reaction.check.is_some()
                && state
                    .agents
                    .get(&reaction.agent)
                    .is_some_and(|agent| is_web_backend(&agent.backend))
            {
                bail!("task '{}' has a `check` on a Web agent, which does not run in a sandbox yet; run with --no-sandbox", id);
            }
        }
    }
    let state = state.clone();
    let runtime_dir = deploy::dir_for(config.omar_dir, config.ea_id, &state.team);
    fs::create_dir_all(&runtime_dir)?;
    // One live run per team: its sessions are named by team and agent, so a
    // second run would be answered by the first run's panes.
    if let Some(mut existing) = deploy::DeploymentRecord::load(&runtime_dir)? {
        if existing.is_active() && existing.pid != std::process::id() && existing.runner_alive() {
            bail!(
                "deployment '{}' is {} (pid {}); stop it first",
                state.team,
                existing.state,
                existing.pid
            );
        }
        anyhow::ensure!(
            config.replace || existing.sandboxes.is_empty() || existing.sessions_cleaned,
            "deployment '{}' has unconfirmed sandbox cleanup; use --replace to clean it up first",
            state.team
        );
        if config.replace && !existing.sessions.is_empty() {
            existing.session_client()?;
        }
        if config.replace && !existing.sessions_cleaned {
            let failures = if existing.sandboxes.is_empty() {
                let old_client = existing.session_client()?;
                for session in existing.sessions.values() {
                    if old_client.has_session(session)? {
                        old_client.ensure_session_not_attached(session)?;
                    }
                }
                deploy::teardown_sessions(
                    &old_client,
                    &existing.sessions,
                    &deploy::logs_dir(&runtime_dir),
                )
            } else {
                crate::sandbox::stop_all(&existing.sandboxes)
            };
            anyhow::ensure!(
                failures.is_empty(),
                "cannot replace deployment until old sessions are cleaned up: {}",
                failures.join("; ")
            );
            if existing.is_active() {
                existing.advance(
                    DeploymentState::Cancelled,
                    Some("cleaned up before replacement"),
                )?;
            }
            existing.sessions_cleaned = true;
            existing.save(&runtime_dir)?;
        } else if existing.is_active() {
            bail!("deployment '{}' has an unconfirmed crashed run; use --replace to clean it up first", state.team);
        }
    }
    // A stop left over from an earlier run must not end this one. A hard stop
    // is not cleared here: the daemon clears a stale one before it admits the
    // run, so one found now was asked of this run while it was starting.
    deploy::clear_stop(&runtime_dir)?;
    let obsolete_invocations = runtime_dir.join("invocations");
    if obsolete_invocations.exists() {
        fs::remove_dir_all(&obsolete_invocations)?;
    }
    let client = TmuxClient::new(crate::ea::ea_prefix(config.ea_id, config.base_prefix));
    // A session of an agent with a lifetime is recorded only while a window
    // may have one: see `ScopedWorkers::track`.
    // A window's worker is started and stopped by the host, which a team in
    // a sandbox does not run its agents on.
    if config.sandbox_template.is_some() {
        if let Some((name, _)) = state
            .agents
            .iter()
            .find(|(_, agent)| agent.lifetime.is_some())
        {
            bail!("agent '{name}' has a `per` lifetime, which does not run in a sandbox yet; run with --no-sandbox");
        }
    }
    let planned_sessions: BTreeMap<String, String> = state
        .agents
        .iter()
        .filter(|(_, agent)| {
            config.sandbox_template.is_none()
                && needs_agent_process(&agent.backend)
                && agent.lifetime.is_none()
        })
        .map(|(name, _)| (name.clone(), client.session_for(name)))
        .collect();
    let record = Arc::new(Mutex::new({
        let mut record = deploy::DeploymentRecord::create(&state.team, planned_sessions);
        record.retry_seconds = config.retry.as_secs();
        record
    }));
    let (resumed_from, start_state, restored) = match resume {
        Some(plan) => (Some(plan.manifest), Some(plan.state), Some(plan.workspaces)),
        None => (None, None, None),
    };
    {
        let mut guard = record
            .lock()
            .map_err(|_| anyhow::anyhow!("deployment record lock poisoned"))?;
        guard.resumed_from = resumed_from.as_ref().map(|m| m.id.clone());
        guard.keep_workspaces = config.keep_workspaces;
        guard.save(&runtime_dir)?;
    }
    let mut diagram_server = config
        .diagram_address
        .map(|address| DiagramServer::start(&state, address))
        .transpose()?;
    if let (Some(server), Some(path)) = (&mut diagram_server, &config.trace_path) {
        if let Err(error) = server.record_trace(path) {
            eprintln!("Could not start run trace: {error:#}");
        }
    }
    if let Some(server) = &diagram_server {
        println!("Diagram server: http://{}", server.address());
        if let Some(sender) = &config.diagram_ready {
            let _ = sender.send(server.address());
        }
    }
    let diagram_publisher = diagram_server.as_ref().map(DiagramServer::publisher);
    let noop_observer = NoopTopologyObserver;
    let observer: &dyn TopologyObserver = diagram_publisher
        .as_ref()
        .map(|publisher| publisher as &dyn TopologyObserver)
        .unwrap_or(&noop_observer);
    observer.run_started();

    // Setup can fail — a backend that never reaches its ready banner, a missing
    // input — and those failures are just as much a failed run as one in the
    // event loop. Report them on the stream too, or an observer sees it go
    // quiet with no reason given.
    advance_record(&record, &runtime_dir, DeploymentState::Deploying, None)?;
    // Only what this run spawned. A failure must not tear down a session it
    // refused to replace.
    let mut spawned: BTreeMap<String, String> = BTreeMap::new();
    // Codex project trust this run added; removed when the run function returns.
    let trusted = Arc::new(Mutex::new(crate::backend::codex::TrustedProjects::new()));
    type Prepared = (
        InvocationServer,
        BTreeMap<String, Value>,
        Option<crate::reaction::Reactions>,
        BTreeMap<String, crate::workspace::Workspace>,
        AgentLauncher,
        BTreeMap<String, crate::sandbox::Worker>,
    );
    let prepared = (|| -> Result<Prepared> {
        // Before anything is spawned: compiling the bodies is the step most
        // likely to fail, and it costs nothing to find out first.
        let reactions = if config.sandbox_template.is_none() {
            crate::reaction::build(&state, config.generated)?
        } else {
            None
        };
        let deployment_id = record
            .lock()
            .map_err(|_| anyhow::anyhow!("deployment record lock poisoned"))?
            .deployment_id
            .clone();
        // A resumed run's files were restored before launch; a fresh run's
        // instances get new, empty workspaces.
        let workspaces = match restored {
            Some(workspaces) => workspaces,
            None => crate::workspace::for_topology(
                config.omar_dir,
                config.ea_id,
                &deployment_id,
                &state,
            )?,
        };
        {
            let mut guard = record
                .lock()
                .map_err(|_| anyhow::anyhow!("deployment record lock poisoned"))?;
            guard.workspaces = workspaces
                .iter()
                .map(|(name, ws)| (name.clone(), ws.id.clone()))
                .collect();
            guard.save(&runtime_dir)?;
        }
        // Before any agent launches, so what a setup writes is there when
        // the first one starts. A resume's files are already restored. A
        // sandboxed team's setup runs in its VM, like the rest of its program.
        if resumed_from.is_none() && config.sandbox_template.is_none() {
            run_setups(&state, &workspaces, config.omar_dir, &runtime_dir)?;
        }
        let invocation_server =
            InvocationServer::start_with_evidence(observer.evidence_directory())?;
        // Each check run is kept beside the deployment record and sent to the
        // diagram stream, so what an agent was told is auditable afterwards.
        let check_log = runtime_dir.join("checks.jsonl");
        if start_state.is_none() {
            let _ = fs::remove_file(&check_log);
        }
        let publisher = diagram_publisher.clone();
        // Checks of different invocations end concurrently; one writer at a
        // time, one write per line, so lines never interleave.
        let writing = Mutex::new(());
        invocation_server
            .registry
            .set_check_sink(Box::new(move |reaction, task_id, tag, run| {
                let mut line = serde_json::to_value(run).unwrap_or_else(|_| json!({}));
                line["task_id"] = json!(task_id);
                line["reaction"] = json!(reaction);
                line["tag"] = json!(crate::diagram::DiagramTag {
                    timestamp: tag.0,
                    microstep: tag.1
                });
                let line = format!("{}\n", crate::redact::text(&line.to_string()));
                if let (Ok(_writing), Ok(mut file)) = (
                    writing.lock(),
                    fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&check_log),
                ) {
                    let _ = file.write_all(line.as_bytes());
                }
                if let Some(publisher) = &publisher {
                    publisher.check_completed(reaction, &task_id.to_string(), tag, run);
                }
            }));
        let launcher = AgentLauncher::new(
            &state,
            &client,
            &runtime_dir,
            &invocation_server,
            &config,
            (&workspaces, config.omar_dir),
            trusted.clone(),
            resumed_from.as_ref(),
        );
        let mut workers = BTreeMap::new();
        if let Some(template) = config.sandbox_template {
            for (instance, workspace) in &workspaces {
                let name = crate::sandbox::name(workspace);
                // Persist ownership before create; failures/crashes leave a
                // cleanup obligation instead of orphaning an unrecorded VM.
                {
                    let mut guard = record
                        .lock()
                        .map_err(|_| anyhow::anyhow!("deployment lock poisoned"))?;
                    guard.sandboxes.insert(instance.clone(), name.clone());
                    guard.sandbox_template = Some(template.to_owned());
                    guard.save(&runtime_dir)?;
                }
                crate::sandbox::create(
                    &name,
                    template,
                    &workspace.worktree(config.omar_dir),
                    &workspace.temp(config.omar_dir),
                )?;
                let worker = crate::sandbox::Worker::start(
                    &name,
                    &workspace.worktree(config.omar_dir),
                    &runtime_dir
                        .join("sandbox-logs")
                        .join(format!("{}.log", workspace.id)),
                )?;
                let init = crate::sandbox::Init {
                    protocol: crate::sandbox::PROTOCOL,
                    state: sandbox_state(&state, instance),
                    workspace: workspace.clone(),
                    root: config.omar_dir.to_path_buf(),
                    retry: config.retry,
                    resumed_from: resumed_from.clone(),
                    secrets: config.secrets.for_instance(&state, instance),
                };
                let timeout = sandbox_init_timeout(&init);
                worker.request(serde_json::to_value(init)?, timeout)?;
                observer.sandbox_started(instance, &name);
                workers.insert(instance.clone(), worker);
            }
            for worker in workers.values() {
                worker.request(
                    json!({"protocol": crate::sandbox::PROTOCOL, "launch": true}),
                    Duration::from_secs(180),
                )?;
            }
        } else {
            spawn_topology_agents(&state, &launcher, config.replace, &mut spawned)?;
        }
        // A resumed run's inputs were consumed at its start tag; what it
        // continues with is in the checkpoint's queue.
        let inputs = if start_state.is_some() {
            BTreeMap::new()
        } else {
            parse_inputs(&state, config.inputs)?
        };
        Ok((
            invocation_server,
            inputs,
            reactions,
            workspaces,
            launcher,
            workers,
        ))
    })();
    let (invocation_server, inputs, reactions, workspaces, launcher, workers) = match prepared {
        Ok(prepared) => prepared,
        Err(error) => {
            observer.run_failed(&error.to_string());
            fail_deployment(&record, &runtime_dir, &spawned, &error);
            return Err(error);
        }
    };
    let web: BTreeSet<String> = state
        .agents
        .iter()
        .filter(|(_, agent)| is_web_backend(&agent.backend))
        .map(|(name, _)| name.clone())
        .collect();
    // Only when the program has one. A run with nothing web-backed gives the
    // daemon no panel to offer, rather than an empty one.
    if !web.is_empty() {
        if let Some(sender) = &config.panel_ready {
            let _ = sender.send(PanelAccess {
                endpoint: invocation_server.endpoint.clone(),
                token: invocation_server.token.clone(),
                agents: web.clone(),
            });
        }
    }
    // Set once a hard stop has abandoned the tag in flight: a code body or
    // topology-only request still running is killed instead of waited for,
    // and no worker is started after it.
    let abort = launcher.abort.clone();
    let executor = DispatchExecutor {
        workspace_dirs: workspaces
            .iter()
            .map(|(name, ws)| {
                (
                    name.clone(),
                    (ws.worktree(config.omar_dir), ws.temp(config.omar_dir)),
                )
            })
            .collect(),
        state: &state,
        code: reactions.map(|code| code.with_abort(abort.clone())),
        abort: abort.clone(),
        agents: AgentReactionExecutor {
            client,
            team: state.team.clone(),
            registry: invocation_server.registry.clone(),
            retry: config.retry,
            launcher: Some(launcher.clone()),
            agents: state.agents.clone(),
            web,
            scoped: ScopedWorkers::new(
                &state,
                launcher,
                record.clone(),
                diagram_publisher.clone(),
            )?,
        },
    };
    let executor = SandboxExecutor {
        state: &state,
        workspaces: &workspaces,
        root: config.omar_dir,
        workers,
        checks: invocation_server.registry.clone(),
        host: executor,
    };
    let checkpointer = match RunCheckpointer::new(
        config.omar_dir,
        &runtime_dir,
        record.clone(),
        &workspaces,
        &state,
        bytecode,
        &config,
        resumed_from.as_ref(),
        &invocation_server.token,
    ) {
        Ok(checkpointer) => checkpointer,
        Err(error) => {
            observer.run_failed(&error.to_string());
            fail_deployment(&record, &runtime_dir, &spawned, &error);
            return Err(error);
        }
    };
    if let Err(error) = advance_record(&record, &runtime_dir, DeploymentState::Running, None) {
        fail_deployment(&record, &runtime_dir, &spawned, &error);
        return Err(error);
    }
    // Flip RUNNING to STOPPING or PAUSING the moment a request lands, even
    // while the loop is blocked mid-tag, so an operator polling status sees
    // it acknowledged.
    //
    // A hard stop is acted on here, not at a boundary: the loop may be
    // blocked on an agent that will never answer. Every waiting invocation
    // is abandoned, a running body killed, and the agents' panes captured
    // and killed so they stop working (and spending) now. The loop then sees
    // the hard stop as soon as the tag's reactions return, and ends the run.
    let watcher_shutdown = Arc::new(AtomicBool::new(false));
    let watcher = {
        let record = record.clone();
        let dir = runtime_dir.clone();
        let shutdown = watcher_shutdown.clone();
        let registry = invocation_server.registry.clone();
        let abort = abort.clone();
        thread::spawn(move || {
            let mut acknowledged = false;
            while !shutdown.load(Ordering::Acquire) {
                if deploy::hard_stop_requested(&dir) {
                    if let Ok(mut guard) = record.lock() {
                        if matches!(
                            guard.state,
                            DeploymentState::Running | DeploymentState::Pausing
                        ) {
                            let _ = guard.advance(
                                DeploymentState::Stopping,
                                Some("hard stop requested; abandoning the current tag"),
                            );
                            let _ = guard.save(&dir);
                        }
                    }
                    // No worker starts from here on. The panes are captured
                    // and killed before the waits are woken: a woken scoped
                    // worker's own cleanup would kill its session uncaptured.
                    abort.store(true, Ordering::Release);
                    let sessions = record
                        .lock()
                        .map(|guard| guard.sessions.clone())
                        .unwrap_or_default();
                    for failure in cleanup_recorded_sessions(&record, &sessions, &dir) {
                        eprintln!("warning: hard stop could not kill a session: {failure}");
                    }
                    registry.abort();
                    return;
                }
                let request = match deploy::pending_request(&dir) {
                    Some(ControlOp::Stop) => Some((
                        DeploymentState::Stopping,
                        "stop requested; waiting for the current tag to close",
                    )),
                    Some(ControlOp::Pause) => Some((
                        DeploymentState::Pausing,
                        "pause requested; checkpointing at the next tag boundary",
                    )),
                    _ => None,
                };
                if let (false, Some((next, detail))) = (acknowledged, request) {
                    if let Ok(mut guard) = record.lock() {
                        if guard.state == DeploymentState::Running
                            || (guard.state == DeploymentState::Pausing
                                && next == DeploymentState::Stopping)
                        {
                            let _ = guard.advance(next, Some(detail));
                            let _ = guard.save(&dir);
                        }
                    }
                    // Kept watching: a pending stop or pause can still be
                    // escalated to a hard stop.
                    acknowledged = true;
                }
                thread::sleep(Duration::from_millis(250));
            }
        })
    };
    let start = match start_state {
        Some(saved) => LoopStart::Resume(saved),
        None => LoopStart::Fresh(inputs),
    };
    let outcome = run_event_loop_with_inbox(
        &state,
        start,
        &executor,
        observer,
        config.pace,
        Some(&runtime_dir),
        Some(&checkpointer),
        config.inbox.as_deref(),
    );
    // However the loop ended, no window's worker outlives it: a resume starts
    // new conversations, as a conversation cannot be rolled back.
    let cleanup = executor
        .host
        .agents
        .scoped
        .as_ref()
        .map_or(Ok(()), ScopedWorkers::close_all);
    let (cleanup, unconfirmed) = excuse_cut_cleanup(&outcome, cleanup);
    watcher_shutdown.store(true, Ordering::Release);
    let _ = watcher.join();
    // A hard stop that landed while a pause was being captured outranks it:
    // the watcher may already have killed the agents and marked the record
    // stopping, so the run ends cut, between tags, not paused.
    let outcome = match outcome {
        Ok(LoopEnd::Paused(paused)) if deploy::hard_stop_requested(&runtime_dir) => {
            Ok(LoopEnd::Cut {
                settled: Settled {
                    outputs: paused.outputs,
                    state_vars: paused.state_vars,
                },
                at: None,
            })
        }
        outcome => outcome,
    };
    let end = match outcome.and_then(|end| cleanup.map(|()| end)) {
        Ok(end) => end,
        Err(error) => {
            observer.run_failed(&error.to_string());
            let sessions = record
                .lock()
                .map(|guard| guard.sessions.clone())
                .unwrap_or_default();
            fail_deployment(&record, &runtime_dir, &sessions, &error);
            return Err(error);
        }
    };
    let sessions = record
        .lock()
        .map_err(|_| anyhow::anyhow!("deployment record lock poisoned"))?
        .sessions
        .clone();
    if let Err(error) = write_json_atomic(&runtime_dir.join("state.json"), &state) {
        fail_deployment(&record, &runtime_dir, &sessions, &error);
        return Err(error);
    }
    if let LoopEnd::Paused(paused) = end {
        // The checkpoint is already published. What remains is to leave
        // nothing running: agents are torn down, and the record says the
        // run can continue from where it stands.
        if let Err(error) = write_json_atomic(&deploy::outputs_path(&runtime_dir), &paused.outputs)
        {
            fail_deployment(&record, &runtime_dir, &sessions, &error);
            return Err(error);
        }
        let cleanup_failures = cleanup_recorded_sessions(&record, &sessions, &runtime_dir);
        for failure in &cleanup_failures {
            eprintln!("warning: session not cleaned up: {failure}");
        }
        let limit = checkpointer
            .limit_reached()
            .map(|why| format!(" ({why})"))
            .unwrap_or_default();
        let checkpoint_id = {
            let mut guard = record
                .lock()
                .map_err(|_| anyhow::anyhow!("deployment record lock poisoned"))?;
            if guard.state == DeploymentState::Running {
                guard.advance(
                    DeploymentState::Pausing,
                    Some("pause honoured at a tag boundary"),
                )?;
            }
            let id = guard.checkpoint.clone().unwrap_or_default();
            guard.sessions_cleaned = cleanup_failures.is_empty();
            guard.state_vars = paused.state_vars.clone();
            guard.next_checkpoint_at = None;
            guard.advance(
                DeploymentState::Paused,
                Some(&format!("paused at checkpoint {id}{limit}")),
            )?;
            guard.save(&runtime_dir)?;
            id
        };
        // A hard stop that arrives now is left for the daemon, which gives
        // the paused run up rather than lose the request.
        deploy::clear_stop(&runtime_dir)?;
        observer.run_paused(&checkpoint_id);
        let next = paused
            .next_tag()
            .map(|(t, m)| format!("({t}, {m})"))
            .unwrap_or_else(|| "none".to_string());
        println!(
            "Topology '{}' paused at checkpoint {checkpoint_id}{limit}; next tag {next}; resume with `omar resume {}`",
            state.team, state.team
        );
        for (port, value) in &paused.outputs {
            println!("Output {port} = {value}");
        }
        return Ok(RunOutcome {
            end: RunEnd::Paused,
            outputs: paused.outputs,
            state: paused.state_vars,
            diagram: diagram_server.as_ref().map(DiagramServer::snapshot),
        });
    }
    // A hard stop ends the run as a stop does, but recorded CANCELLED, as
    // the cut it is: the tag it interrupted did not complete.
    let (settled, stopped, cut) = match end {
        LoopEnd::Completed(settled) => (settled, false, None),
        LoopEnd::Stopped(settled) => (settled, true, None),
        LoopEnd::Cut { settled, at } => (settled, true, Some(at)),
        LoopEnd::Paused(_) => unreachable!("handled above"),
    };
    let Settled {
        outputs,
        state_vars,
    } = settled;
    if cut.is_some() {
        observer.run_hard_stopped(&outputs);
    } else {
        observer.run_completed(&outputs);
    }
    if let Err(error) = write_json_atomic(&deploy::outputs_path(&runtime_dir), &outputs) {
        fail_deployment(&record, &runtime_dir, &sessions, &error);
        return Err(error);
    }
    let mut cleanup_failures = cleanup_recorded_sessions(&record, &sessions, &runtime_dir);
    for failure in &cleanup_failures {
        eprintln!("warning: session not cleaned up: {failure}");
    }
    // A scoped worker a hard stop could not see gone may still be writing.
    cleanup_failures.extend(unconfirmed);
    {
        let mut guard = record
            .lock()
            .map_err(|_| anyhow::anyhow!("deployment record lock poisoned"))?;
        if stopped && cut.is_none() && guard.state == DeploymentState::Running {
            guard.advance(
                DeploymentState::Stopping,
                Some("stop honoured at a tag boundary"),
            )?;
        }
        let (next, detail) = match cut {
            Some(Some((timestamp, microstep))) => (
                DeploymentState::Cancelled,
                format!(
                    "{HARD_STOPPED} at tag ({timestamp}, {microstep}); that tag's port and state writes were dropped"
                ),
            ),
            Some(None) => (
                DeploymentState::Cancelled,
                format!("{HARD_STOPPED} between tags"),
            ),
            None if stopped => (DeploymentState::Terminated, "stopped by request".into()),
            None => (DeploymentState::Terminated, "run completed".into()),
        };
        // The record keeps the state a run ended with, the way it keeps
        // the outputs, so a stopped run can be read back.
        guard.sessions_cleaned = cleanup_failures.is_empty();
        guard.state_vars = state_vars.clone();
        guard.next_checkpoint_at = None;
        guard.advance(next, Some(&detail))?;
        guard.save(&runtime_dir)?;
    }
    deploy::clear_stop(&runtime_dir)?;
    deploy::clear_hard_stop(&runtime_dir)?;
    if !cleanup_failures.is_empty() {
        // Something may still be writing: neither a final version nor a
        // removal can be trusted.
        eprintln!("warning: workspaces left as they are because agent cleanup failed");
    } else if config.keep_workspaces {
        // File versions are independent of runtime checkpoints. Agents have
        // been torn down; keep their final artifacts without reusing the directory.
        for workspace in workspaces.values() {
            if let Err(error) = workspace.snapshot(config.omar_dir, "Final topology files") {
                eprintln!(
                    "warning: could not snapshot workspace {}: {error:#}",
                    workspace.id
                );
            }
        }
    } else {
        // The run is over and nothing can resume it, so its files go with
        // it: the current workspaces and the ones its checkpoints kept for a
        // rollback. Copies an operator restored stay theirs.
        let record = record
            .lock()
            .map_err(|_| anyhow::anyhow!("deployment record lock poisoned"))?
            .clone();
        let (manifests, _) = checkpoint::Store::new(&runtime_dir).list()?;
        for workspace in
            crate::workspace::lineage(config.omar_dir, config.ea_id, &record, &manifests, false)?
        {
            if let Err(error) = workspace.remove(config.omar_dir) {
                eprintln!(
                    "warning: could not remove workspace {}: {error:#}",
                    workspace.id
                );
            }
        }
    }
    if cut.is_some() {
        println!("Topology '{}' hard stopped", state.team);
    } else if stopped {
        println!("Topology '{}' stopped", state.team);
    } else {
        println!("Topology '{}' completed", state.team);
    }
    for (port, value) in &outputs {
        println!("Output {port} = {value}");
    }
    for (name, value) in &state_vars {
        println!("State {name} = {value}");
    }
    Ok(RunOutcome {
        end: if cut.is_some() {
            RunEnd::HardStopped
        } else if stopped {
            RunEnd::Stopped
        } else {
            RunEnd::Completed
        },
        outputs,
        state: state_vars,
        diagram: diagram_server.as_ref().map(DiagramServer::snapshot),
    })
}

/// Run each instance's `setup` in its workspace, one after another, before
/// anything launches. The first failure fails the run.
fn run_setups(
    state: &VmState,
    workspaces: &BTreeMap<String, crate::workspace::Workspace>,
    omar_dir: &Path,
    runtime_dir: &Path,
) -> Result<()> {
    for (name, instance) in &state.instances {
        let (Some(command), Some(workspace)) = (&instance.setup, workspaces.get(name)) else {
            continue;
        };
        crate::setup::run(
            name,
            command,
            &workspace.worktree(omar_dir),
            &workspace.temp(omar_dir),
            &runtime_dir.join("setup"),
        )?;
    }
    Ok(())
}

/// Static generation hints cover all this agent's tasks, because harnesses may
/// cache MCP tools at launch. Actual write permissions remain invocation-local.
fn agent_effect_schemas(state: &VmState, agent: &str) -> BTreeMap<String, Value> {
    let claude = state
        .agents
        .get(agent)
        .is_some_and(|agent| canonical_backend(&agent.backend) == "claude");
    let types: BTreeMap<_, _> = state
        .reactions
        .values()
        .filter(|reaction| reaction.agent == agent)
        .flat_map(|reaction| reaction.effects.iter())
        .map(|name| (name.clone(), state.ports[name].ty.clone()))
        .collect();
    let mut schemas = BTreeMap::new();
    for (name, ty) in &types {
        // Claude can share cached tools across agents and read plain types
        // from the invocation. Pi needs those schemas for strict completion.
        if claude
            && matches!(
                ty.as_str(),
                "string" | "int" | "float" | "bool" | "path" | "bytes" | "signal"
            )
        {
            continue;
        }
        if let Some(schema) = port_json_schema(ty) {
            schemas.insert(name.clone(), schema.clone());
            if let Some((_, short)) = name.rsplit_once('.') {
                if resolve_name(&types, short).is_some_and(|(full, _)| full == name) {
                    schemas.insert(short.to_string(), schema);
                }
            }
        }
    }
    schemas
}

/// The schema sent to a harness is a hint; the VM still validates every write.
fn port_json_schema(ty: &str) -> Option<Value> {
    port_json_schema_at(ty, "")
}

fn port_json_schema_at(ty: &str, location: &str) -> Option<Value> {
    if let Some(source) = ty.strip_prefix("json schema ") {
        let mut schema: Value = serde_json::from_str(source).ok()?;
        crate::schema::relocate(&mut schema, location);
        return Some(schema);
    }
    if let Some(values) = string_enum(ty) {
        return Some(json!({"type":"string","enum":values}));
    }
    if let Some(inner) = generic_inner(ty, "list") {
        return Some(
            json!({"type":"array","items":port_json_schema_at(inner, &format!("{location}/items"))?}),
        );
    }
    if let Some(inner) = generic_inner(ty, "option") {
        return Some(
            json!({"anyOf":[port_json_schema_at(inner, &format!("{location}/anyOf/0"))?,{"type":"null"}]}),
        );
    }
    Some(json!({"type":match ty {
        "bool" => "boolean", "int" => "integer", "float" => "number",
        "string" | "path" | "bytes" => "string", "signal" => "null", _ => return None,
    }}))
}

const AGENT_PROTOCOL: &str = "You are an OMAR topology agent. Only act on OMAR INVOCATION messages. You cannot message other agents. For each invocation, you may use your normal tools to inspect, create, and edit files and run commands needed for the task. For topology communication, finish with omar_complete, passing output values in its effects object using the advertised port schemas. You may also buffer individual values with omar_set_port. Only write the invocation's allowed output ports; use omar_set_state for your team's state. Files and artifacts belong in your team instance workspace as described below. Port writes are buffered and repeated writes use last-writer-wins semantics.";

/// The command an agent's worker launches with: the backend's own, plus its
/// model flag when the program named one. Every launch goes through here, a
/// new window's included, so no worker runs the CLI's default by accident.
fn model_command(agent: &AgentState, backend: &str, base_command: &str) -> Result<String> {
    match (&agent.model, crate::backend::by_name(backend)) {
        (Some(model), Some(b)) => match b.model_flag(model) {
            Some(flag) => Ok(format!("{base_command} {flag}")),
            None => bail!("backend '{backend}' cannot take a model"),
        },
        _ => Ok(base_command.to_string()),
    }
}

/// What it takes to start one topology agent's worker. Kept for the whole
/// run, because an agent with a `per` lifetime is started again for every
/// window.
#[derive(Clone)]
struct AgentLauncher {
    evidence_directory: Option<PathBuf>,
    client: TmuxClient,
    team: String,
    runtime_dir: PathBuf,
    omar_dir: PathBuf,
    ea_id: crate::ea::EaId,
    base_prefix: String,
    health_idle_warning: i64,
    endpoint: String,
    token: String,
    effect_schemas: BTreeMap<String, BTreeMap<String, Value>>,
    /// Each instance's worktree and temp directory.
    workspaces: BTreeMap<String, (PathBuf, PathBuf)>,
    /// What every agent of a resumed run is told; empty for a fresh run.
    resumed: String,
    /// The agents that are done after a single task.
    one_task: BTreeSet<String>,
    /// Instances with a `setup`, whose workspace may hold Codex hooks.
    setups: BTreeSet<String>,
    /// Codex project trust this run added, removed when the run ends.
    trusted: Arc<Mutex<crate::backend::codex::TrustedProjects>>,
    /// Set by an operator's hard stop: no worker is started after it, and a
    /// running body or topology-only request is abandoned.
    abort: Arc<AtomicBool>,
    /// The values the agents' `env` grants and backend keys need.
    secrets: Arc<crate::grants::Secrets>,
    /// Inside a sandbox VM: the environment is the VM's own plus the grants,
    /// and backend keys are sbx's proxy's to supply.
    sandboxed: bool,
    /// The `omar serve` run, for the agents' usage.
    run_id: Option<String>,
}

impl AgentLauncher {
    #[allow(clippy::too_many_arguments)]
    fn new(
        state: &VmState,
        client: &TmuxClient,
        runtime_dir: &Path,
        invocation_server: &InvocationServer,
        config: &TopologyRunConfig<'_>,
        workspace_access: (&BTreeMap<String, crate::workspace::Workspace>, &Path),
        trusted: Arc<Mutex<crate::backend::codex::TrustedProjects>>,
        resumed_from: Option<&checkpoint::Manifest>,
    ) -> Self {
        let (workspaces, workspace_root) = workspace_access;
        // No backend restores a conversation at a recorded turn, so a resumed
        // agent is told plainly that it continues a run it has no memory of.
        let resumed = resumed_from
            .map(|m| {
                let at = m
                    .completed_tag
                    .map(|(t, s)| format!("logical tag ({t}, {s})"))
                    .unwrap_or_else(|| "its start".to_string());
                format!(
                    "\n\nThis run resumed from checkpoint {} taken after {at}. Your earlier conversation was not restored; the files in your workspace are exactly as they were at that checkpoint. Continue from them.",
                    m.id
                )
            })
            .unwrap_or_default();
        Self {
            client: client.clone(),
            team: state.team.clone(),
            runtime_dir: runtime_dir.to_path_buf(),
            omar_dir: config.omar_dir.to_path_buf(),
            ea_id: config.ea_id,
            run_id: config.run_id.clone(),
            base_prefix: config.base_prefix.to_string(),
            health_idle_warning: config.health_idle_warning,
            evidence_directory: invocation_server.registry.evidence_directory.clone(),
            endpoint: invocation_server.endpoint.clone(),
            token: invocation_server.token.clone(),
            effect_schemas: state
                .agents
                .keys()
                .map(|agent| (agent.clone(), agent_effect_schemas(state, agent)))
                .collect(),
            workspaces: workspaces
                .iter()
                .map(|(name, ws)| {
                    (
                        name.clone(),
                        (ws.worktree(workspace_root), ws.temp(workspace_root)),
                    )
                })
                .collect(),
            resumed,
            one_task: one_task_agents(state),
            setups: state
                .instances
                .iter()
                .filter(|(_, instance)| instance.setup.is_some())
                .map(|(name, _)| name.clone())
                .collect(),
            trusted,
            abort: Arc::default(),
            secrets: config.secrets.clone(),
            sandboxed: false,
        }
    }

    /// Start `name`'s worker in its session and return the line it was
    /// launched with, which says how it proves readiness. `attempt` is set
    /// for an agent with a lifetime: the worker serves one window of it and
    /// opens the native conversation the attempt names.
    fn launch(
        &self,
        name: &str,
        agent: &AgentState,
        attempt: Option<&manager::TopologyAttempt>,
    ) -> Result<String> {
        // A hard stop's teardown may already have run, so a worker started
        // now would outlive it.
        if self.abort.load(Ordering::Acquire) {
            bail!("agent '{name}' not started: the run was hard stopped");
        }
        let session = self.client.session_for(name);
        let agent_dir = self.runtime_dir.join("agents").join(name);
        fs::create_dir_all(&agent_dir)?;
        let prompt_file = agent_dir.join("system.md");
        let (worktree, temp) = self
            .workspaces
            .get(&agent.instance)
            .context("agent instance has no workspace")?;
        let workdir = worktree.to_str().context("workspace path is not UTF-8")?;
        // Nothing of an earlier window is put in front of it: what it knows
        // of the run is what the workspace holds.
        let scoped = match (attempt, agent.lifetime) {
            (Some(_), Some(lifetime)) => format!(
                "\n\nYour conversation is reset {lifetime}. Invocations within it share it. After a reset, earlier conversations are gone and you cannot see them; whatever later work needs from them is in the workspace files."
            ),
            _ => String::new(),
        };
        let reply = if replies(&agent.backend) {
            REPLY_PROTOCOL
        } else {
            ""
        };
        fs::write(&prompt_file, format!("{AGENT_PROTOCOL}{reply}\n\nYour team instance workspace is {workdir}. Put all persistent files and artifacts in this worktree. Use {} only for disposable files; temp is excluded from snapshots. Agents in your instance share this worktree; other instances have separate workspaces. File snapshots do not undo external actions.{}{scoped}\n", temp.display(), self.resumed))?;
        let backend = canonical_backend(&agent.backend);
        let resolved = crate::backend::resolve(backend).map_err(anyhow::Error::msg)?;
        let mut base_command = resolved.default_command().to_string();
        // A workspace a setup populated may hold Codex hooks, which Codex runs
        // only from a trusted project with trusted hooks.
        if self.setups.contains(&agent.instance) && resolved.kind() == crate::backend::Kind::Codex {
            self.trusted
                .lock()
                .map_err(|_| anyhow::anyhow!("Codex trust lock poisoned"))?
                .trust(worktree)?;
            base_command = crate::backend::codex::trust_project_hooks(&base_command);
        }
        let context = McpLaunchContext {
            omar_dir: self.omar_dir.clone(),
            ea_id: self.ea_id,
            session_prefix: self.base_prefix.clone(),
            default_command: base_command.clone(),
            default_workdir: workdir.to_string(),
            health_idle_warning: self.health_idle_warning,
            agent_name: None,
            tmux_server: std::env::var("OMAR_TMUX_SERVER").ok(),
            // Topology agents answer invocations; they do not chat with the
            // operator, so they get no serve context.
            serve: None,
            topology: Some(TopologyMcpContext {
                team: self.team.clone(),
                agent: name.to_string(),
                endpoint: self.endpoint.clone(),
                token: self.token.clone(),
                effect_schemas: self.effect_schemas.get(name).cloned().unwrap_or_default(),
                attempt: attempt.cloned(),
                run: self.run_id.clone(),
            }),
        };
        // The model is part of the command the backend launches, not of the
        // context: sub-agents the worker spawns keep the backend's default.
        let launch_command = model_command(agent, backend, &base_command)?;
        let command = manager::build_agent_command(&launch_command, &prompt_file, &[], &context);
        let mut environment = vec![
            ("OMAR_WORKTREE".into(), workdir.into()),
            ("OMAR_TEMP".into(), temp.to_string_lossy().into_owned()),
            ("TMPDIR".into(), temp.to_string_lossy().into_owned()),
        ];
        if let Some(directory) = &self.evidence_directory {
            environment.push((
                "OMAR_TRACE_EVIDENCE_DIR".into(),
                directory.to_string_lossy().into_owned(),
            ));
        }
        // Claude Code can keep what an agent has read cached for an hour, for a
        // higher price than for five minutes. An agent done after one task needs
        // no more than Claude Code's own subagents, which get the five. Nor has
        // it use for a memory: Claude Code keeps one for each repository, and
        // the next run's workspace is another repository.
        if resolved.kind() == crate::backend::Kind::Claude && self.one_task.contains(name) {
            environment.push(("FORCE_PROMPT_CACHING_5M".into(), "1".into()));
            environment.push(("CLAUDE_CODE_DISABLE_AUTO_MEMORY".into(), "1".into()));
        }
        // So what the attempt leaves running can be found once it stops.
        if let Some(attempt) = attempt {
            environment.push((ATTEMPT_MARKER.into(), attempt.id.clone()));
        }
        // What the program grants it, and its own backend's key from the
        // vault. On the host it starts without other backends' keys; a VM
        // never had the host's.
        // Which credential the agent's own backend key came from, by name,
        // for its usage records.
        if let Some(source) = self.secrets.credential_source(agent, self.sandboxed) {
            environment.push((crate::credential::SOURCE_VAR.into(), source));
        }
        let granted = crate::tmux::Granted {
            set: self.secrets.environment(name, agent, self.sandboxed)?,
            remove: if self.sandboxed {
                Vec::new()
            } else {
                crate::grants::foreign_keys(agent)
            },
        };
        // A protocol runner that fails as it starts (signed out, a session
        // it refuses) leaves its words on a held pane, for `wait_ready`.
        let create = match resolved.readiness(&command) {
            crate::backend::Readiness::Channel => TmuxClient::launch_session_with_backend_env,
            _ => TmuxClient::new_session_with_backend_env,
        };
        create(
            &self.client,
            &session,
            &command,
            Some(workdir),
            Some(backend),
            &environment,
            &granted,
        )?;
        // Raced the hard stop's teardown: either it saw this session, or this
        // sees the stop and kills it.
        if self.abort.load(Ordering::Acquire) {
            let _ = crate::backend::kill_worker(&self.client, &session, true);
            bail!("agent '{name}' stopped as it started: the run was hard stopped");
        }
        Ok(command)
    }

    /// Wait for a launched worker's banner, when its backend paints one, or
    /// its protocol runner's socket, failing with what a runner that exited
    /// first said.
    fn wait_ready(&self, name: &str, agent: &AgentState, command: &str) -> Result<()> {
        let Some(backend) = crate::backend::by_name(canonical_backend(&agent.backend)) else {
            return Ok(());
        };
        let readiness = backend.readiness(command);
        if let crate::backend::Readiness::Channel = readiness {
            self.client
                .wait_backend_ready(&self.client.session_for(name), WORKER_START_TIMEOUT)
                .with_context(|| format!("agent '{name}' did not start"))?;
        }
        if let crate::backend::Readiness::Banner(markers) = readiness {
            if !self.client.wait_for_markers(
                &self.client.session_for(name),
                markers,
                Duration::from_secs(60),
                Duration::from_millis(250),
            ) {
                bail!("agent '{}' did not become ready", name);
            }
        }
        Ok(())
    }
}

fn spawn_topology_agents(
    state: &VmState,
    launcher: &AgentLauncher,
    replace: bool,
    spawned: &mut BTreeMap<String, String>,
) -> Result<()> {
    let client = &launcher.client;
    // The line each agent was launched with, which is what says how it
    // proves readiness.
    let mut launched: BTreeMap<String, String> = BTreeMap::new();
    for (name, agent) in &state.agents {
        // A web agent is not spawned. There is no command to resolve, no pane
        // to put it in, and no readiness to wait for — the agent exists as a
        // name in the topology and an inbox in the registry.
        if !needs_agent_process(&agent.backend) {
            continue;
        }
        let session = client.session_for(name);
        if client.has_session(&session)? {
            if !replace {
                bail!(
                    "agent '{}' already exists; use --replace to restart it with scoped topology tools",
                    name
                );
            }
            client.ensure_session_not_attached(&session)?;
            crate::backend::kill_worker(client, &session, true)?;
        }
        // An agent with a lifetime has no worker until an invocation starts
        // its window.
        if agent.lifetime.is_some() {
            continue;
        }
        let command = launcher.launch(name, agent, None)?;
        spawned.insert(name.clone(), session);
        launched.insert(name.clone(), command);
    }

    for (name, command) in &launched {
        launcher.wait_ready(name, &state.agents[name], command)?;
    }
    Ok(())
}

/// Input ports nothing inside the topology writes to.
///
/// Reported by `/v1/programs/check` as a diagnostic, not as something to set: a
/// program that closes its loop has none, and one that has some has a port
/// nothing will ever drive. Naming them while the operator is still editing is
/// cheaper than discovering it from a run that sits still.
pub fn open_inputs(state: &VmState) -> Vec<String> {
    state
        .ports
        .iter()
        .filter(|(name, port)| port.kind == PortKind::Input && !driven(state, name))
        .map(|(name, _)| name.clone())
        .collect()
}

/// A connection or a parent's reaction writes `port` from inside the topology.
fn driven(state: &VmState, port: &str) -> bool {
    state
        .connections
        .iter()
        .any(|connection| connection.target == port)
        || state
            .reactions
            .values()
            .any(|reaction| reaction.effects.iter().any(|effect| effect == port))
}

/// Refuse a program with tasks that nothing ever starts, given these inputs:
/// its run would end, or wait, without them. A physical action may start one
/// at any time.
pub(crate) fn check_tasks_start(state: &VmState, inputs: &BTreeMap<String, Value>) -> Result<()> {
    let outside = state.ports.iter().filter(|(_, port)| port.physical);
    let first = state.timers.keys().chain(inputs.keys());
    let started = set_off(state, first.chain(outside.map(|(name, _)| name)));
    let waiting: Vec<String> = state
        .reactions
        .iter()
        .filter(|(id, reaction)| reaction.body.is_none() && !started.contains(id.as_str()))
        .map(|(_, task)| match task.triggers.join(", ") {
            on if on.is_empty() => format!("'{}' on nothing", task.agent),
            on => format!("'{}' on {on}", task.agent),
        })
        .collect();
    if waiting.is_empty() {
        return Ok(());
    }
    bail!(
        "these tasks never start: {}. Nothing writes what they wait for, or only tasks that wait too. Start the first with a timer, such as `timer start(1s, 0)`, or an input with a value",
        waiting.join("; ")
    )
}

/// The reactions that a value on these ports or timers sets off, however far
/// down the line.
fn set_off<'a>(
    state: &'a VmState,
    from: impl IntoIterator<Item = &'a String>,
) -> BTreeSet<&'a str> {
    let (mut names, mut reactions) = (BTreeSet::new(), BTreeSet::new());
    let mut left: Vec<&str> = from.into_iter().map(String::as_str).collect();
    while let Some(name) = left.pop() {
        if !names.insert(name) {
            continue;
        }
        let connections = state.connections.iter().filter(|c| c.source == name);
        left.extend(connections.map(|c| c.target.as_str()));
        for (id, reaction) in &state.reactions {
            if reaction.triggers.iter().any(|trigger| trigger == name)
                && reactions.insert(id.as_str())
            {
                left.extend(reaction.effects.iter().map(String::as_str));
            }
        }
    }
    reactions
}

pub fn parse_inputs(state: &VmState, raw_inputs: &[String]) -> Result<BTreeMap<String, Value>> {
    let mut inputs = BTreeMap::new();
    for raw in raw_inputs {
        let (name, raw_value) = raw
            .split_once('=')
            .with_context(|| format!("input '{raw}' must use NAME=VALUE"))?;
        let port = state
            .ports
            .get(name)
            .with_context(|| format!("unknown input port '{name}'"))?;
        if port.kind != PortKind::Input {
            bail!("port '{name}' is not an input");
        }
        let value = if port.ty == "path" {
            let path = fs::canonicalize(raw_value)
                .with_context(|| format!("input path '{}' does not exist", raw_value))?;
            Value::String(path.to_string_lossy().into_owned())
        } else {
            parse_input_value(&port.ty, raw_value)?
        };
        validate_declared(&port.ty, port.declared.as_deref(), &value)?;
        inputs.insert(name.to_string(), value);
    }
    for (name, port) in &state.ports {
        // An input fed by a connection or a parent's reaction gets its value
        // from inside the topology, so the operator has nothing to supply.
        // Supplying one anyway is still allowed: that is how a feedback loop
        // is seeded.
        if port.kind == PortKind::Input && !driven(state, name) && !inputs.contains_key(name) {
            bail!("missing input '{name}'");
        }
    }
    Ok(inputs)
}

fn parse_input_value(ty: &str, value: &str) -> Result<Value> {
    // A refined string is still supplied as bare text on the command line;
    // whether it is one of the values the port admits is `validate_value`'s
    // answer, not the parser's.
    if string_enum(ty).is_some() {
        return Ok(Value::String(value.to_string()));
    }
    match ty {
        "bool" => Ok(Value::Bool(value.parse()?)),
        "int" => Ok(json!(value.parse::<i64>()?)),
        "float" => Ok(json!(value.parse::<f64>()?)),
        "string" | "path" | "bytes" => Ok(Value::String(value.to_string())),
        "signal" => Ok(Value::Null),
        _ => serde_json::from_str(value).context("complex input must be valid JSON"),
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
struct Tag {
    timestamp: u64,
    microstep: u64,
}

impl Tag {
    const START: Self = Self {
        timestamp: 0,
        microstep: 0,
    };

    fn advance(self, delay: Delay) -> Result<Self> {
        if delay.time > 0 {
            return Ok(Self {
                timestamp: self
                    .timestamp
                    .checked_add(delay.time)
                    .context("logical timestamp overflow")?,
                microstep: 0,
            });
        }
        if delay.microstep {
            return Ok(Self {
                timestamp: self.timestamp,
                microstep: self
                    .microstep
                    .checked_add(1)
                    .context("logical microstep overflow")?,
            });
        }
        Ok(self)
    }
}

/// The most events from outside a run may hold accepted and not yet run, in
/// its inbox and its queue together (spec §4.4).
pub const MAX_HELD_EVENTS: usize = 1_000;
/// The most their values may add up to, as JSON. Over what the largest
/// delivery's can be once escaped, so a run that holds nothing takes any.
pub const MAX_HELD_BYTES: usize = 64 * 1024 * 1024;

/// How long `value` is as JSON, without writing it anywhere.
fn json_len(value: &Value) -> usize {
    struct Count(usize);
    impl std::io::Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value).expect("counting does not fail");
    count.0
}

/// Where events for a run's physical actions arrive from outside (spec §4.4).
///
/// Shared by the run loop and whoever accepts events (the session daemon). A tag is
/// assigned here, under the same lock the loop holds when it starts a tag, so
/// an accepted event always lands after every tag already started: the loop
/// either drained it before choosing, or it was tagged after.
#[derive(Default)]
pub struct Inbox {
    inner: Mutex<InboxState>,
    arrived: std::sync::Condvar,
}

#[derive(Default)]
struct InboxState {
    /// Set while a loop runs and accepts; `None` before it starts, after it
    /// ends, and from the moment a pause or stop is decided.
    open: Option<OpenInbox>,
    /// An operator's stop was acknowledged: closed for good.
    stopped: bool,
    /// Accepted and tagged, not yet in the loop's queue.
    pending: Vec<(Tag, String, Value)>,
    /// The latest tag started: every event lands after it.
    started: Option<Tag>,
    /// The latest tag assigned on each action. The next event on the same
    /// action lands after it; one on another action need not.
    last: BTreeMap<String, Tag>,
    /// Every event accepted and not yet run, here or in the loop's queue, by
    /// tag and action, with its value's size.
    held: BTreeMap<(Tag, String), usize>,
}

struct OpenInbox {
    /// The physical actions.
    ports: BTreeMap<String, PortState>,
    /// The loop's logical clock: `origin.elapsed() + base` is now.
    origin: Instant,
    base: Duration,
}

/// Why an event was not accepted.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// The run is not executing: not started yet, paused, stopping or over.
    NotRunning,
    /// No physical action of that name in the run.
    UnknownPort,
    /// The value does not have the port's type.
    Invalid(String),
    /// The run holds as many accepted events as it may: later there is room.
    Full,
}

impl Inbox {
    /// Tag an event as Lingua Franca does: at its arrival plus the action's
    /// delay, `(now + delay, 0)`. Only if that is not later than the latest tag
    /// started, or than the last event on this same action, does it take the
    /// microstep after that instead. An event pending on another action does
    /// not hold it back. Returns the tag as `(timestamp, microstep)`. Refused
    /// while the run holds `MAX_HELD_EVENTS` or would pass `MAX_HELD_BYTES`.
    pub fn accept(&self, port: &str, value: Value) -> std::result::Result<(u64, u64), Refusal> {
        let bytes = json_len(&value);
        let mut inner = self.inner.lock().expect("inbox poisoned");
        let open = inner.open.as_ref().ok_or(Refusal::NotRunning)?;
        let action = open.ports.get(port).ok_or(Refusal::UnknownPort)?;
        validate_value(&action.ty, &value)
            .map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
        if inner.held.len() >= MAX_HELD_EVENTS
            || inner.held.values().sum::<usize>() + bytes > MAX_HELD_BYTES
        {
            return Err(Refusal::Full);
        }
        let now = (open.origin.elapsed() + open.base).as_nanos() as u64;
        let mut tag = Tag {
            timestamp: now.saturating_add(action.delay.unwrap_or(0)),
            microstep: 0,
        };
        let floor = inner.started.max(inner.last.get(port).copied());
        if let Some(floor) = floor.filter(|floor| tag <= *floor) {
            tag = Tag {
                timestamp: floor.timestamp,
                microstep: floor.microstep.saturating_add(1),
            };
        }
        inner.last.insert(port.to_string(), tag);
        inner.held.insert((tag, port.to_string()), bytes);
        inner.pending.push((tag, port.to_string(), value));
        drop(inner);
        self.arrived.notify_all();
        Ok((tag.timestamp, tag.microstep))
    }

    /// [`Inbox::accept`] for a value written as `omar run --input` reads one:
    /// by the port's type, so a `string` takes the text as it is.
    pub fn accept_text(&self, port: &str, text: &str) -> std::result::Result<(u64, u64), Refusal> {
        let ty = {
            let inner = self.inner.lock().expect("inbox poisoned");
            let open = inner.open.as_ref().ok_or(Refusal::NotRunning)?;
            open.ports.get(port).ok_or(Refusal::UnknownPort)?.ty.clone()
        };
        let value =
            parse_input_value(&ty, text).map_err(|error| Refusal::Invalid(format!("{error:#}")))?;
        self.accept(port, value)
    }

    /// Start accepting. `completed` and `queue` are where the run stands: a
    /// resumed one may hold events accepted before its pause, and the next
    /// event on the same action lands after them. Those count towards the
    /// limits, and stay even if they are over them.
    fn open(
        &self,
        state: &VmState,
        origin: Instant,
        base: Duration,
        completed: Option<Tag>,
        queue: &BTreeMap<Tag, BTreeMap<String, Value>>,
    ) {
        let ports: BTreeMap<_, _> = state
            .ports
            .iter()
            .filter(|(_, port)| port.physical)
            .map(|(name, port)| (name.clone(), port.clone()))
            .collect();
        let mut inner = self.inner.lock().expect("inbox poisoned");
        inner.started = inner.started.max(completed);
        for (tag, events) in queue {
            for (port, value) in events.iter().filter(|(port, _)| ports.contains_key(*port)) {
                inner.held.insert((*tag, port.clone()), json_len(value));
                let last = inner.last.entry(port.clone()).or_insert(*tag);
                *last = (*last).max(*tag);
            }
        }
        if inner.stopped {
            return;
        }
        inner.open = Some(OpenInbox {
            ports,
            origin,
            base,
        });
    }

    /// Accept events for `state`, as its run does once it executes.
    #[cfg(test)]
    pub(crate) fn begin(&self, state: &VmState) {
        self.open(
            state,
            Instant::now(),
            Duration::ZERO,
            None,
            &BTreeMap::new(),
        );
    }

    /// What was accepted, in order.
    #[cfg(test)]
    pub(crate) fn accepted(&self) -> Vec<(String, Value)> {
        let inner = self.inner.lock().unwrap();
        let events = inner.pending.iter();
        events
            .map(|(_, port, value)| (port.clone(), value.clone()))
            .collect()
    }

    fn close(&self) {
        self.inner.lock().expect("inbox poisoned").open = None;
    }

    /// The operator's stop is being acknowledged: from here every event is
    /// refused, also if the run has yet to start its loop, which then ends at
    /// its first boundary.
    pub fn stop(&self) {
        let mut inner = self.inner.lock().expect("inbox poisoned");
        inner.open = None;
        inner.stopped = true;
    }

    fn stopped(&self) -> bool {
        self.inner.lock().expect("inbox poisoned").stopped
    }

    /// The program asked to stop: refuse events, and drop those accepted and
    /// not yet run, as the rest of the queue is.
    fn discard(&self) {
        let mut inner = self.inner.lock().expect("inbox poisoned");
        inner.open = None;
        inner.pending.clear();
        inner.held.clear();
    }

    /// Move what was accepted into the queue. True if anything moved.
    fn drain(&self, queue: &mut BTreeMap<Tag, BTreeMap<String, Value>>) -> bool {
        let mut inner = self.inner.lock().expect("inbox poisoned");
        let moved = !inner.pending.is_empty();
        for (tag, port, value) in inner.pending.drain(..) {
            queue.entry(tag).or_default().insert(port, value);
        }
        moved
    }

    /// Commit to running `tag` next: drain first, and refuse if an event
    /// drained now comes before it. From here every event tags after `tag`.
    fn start(&self, queue: &mut BTreeMap<Tag, BTreeMap<String, Value>>, tag: Tag) -> bool {
        let mut inner = self.inner.lock().expect("inbox poisoned");
        for (tag, port, value) in inner.pending.drain(..) {
            queue.entry(tag).or_default().insert(port, value);
        }
        if queue.first_key_value().map(|(first, _)| *first) != Some(tag) {
            return false;
        }
        inner.started = inner.started.max(Some(tag));
        inner.held.retain(|(held, _), _| *held > tag);
        true
    }

    /// The queue as a checkpoint should see it: accepted events included.
    fn queued(&self, queue: &BTreeMap<Tag, BTreeMap<String, Value>>) -> Vec<QueuedTag> {
        let inner = self.inner.lock().expect("inbox poisoned");
        if inner.pending.is_empty() {
            return queued(queue);
        }
        let mut queue = queue.clone();
        for (tag, port, value) in &inner.pending {
            queue
                .entry(*tag)
                .or_default()
                .insert(port.clone(), value.clone());
        }
        queued(&queue)
    }

    /// Sleep until an event arrives or `timeout` passes.
    fn wait(&self, timeout: Duration) {
        let inner = self.inner.lock().expect("inbox poisoned");
        if inner.pending.is_empty() {
            let _ = self.arrived.wait_timeout(inner, timeout);
        }
    }
}

/// What one hop costs.
///
/// The distinction Lingua Franca draws, and the reason a fixpoint exists to be
/// reached: a plain connection is instantaneous, so a value written at a tag is
/// readable by the rest of that same tag. `after 0` costs a microstep, which is
/// how a loop closes without letting time pass. Anything larger is real time.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Delay {
    /// Nanoseconds of logical time. Zero unless the hop was written with one.
    time: u64,
    /// Whether the hop still costs a microstep when no time passes.
    microstep: bool,
}

impl Delay {
    const INSTANT: Self = Self {
        time: 0,
        microstep: false,
    };
    const MICROSTEP: Self = Self {
        time: 0,
        microstep: true,
    };

    /// What `after n` costs: `after 0` buys a microstep, and anything larger
    /// buys that much logical time.
    fn after(time: u64) -> Self {
        if time == 0 {
            Self::MICROSTEP
        } else {
            Self {
                time,
                microstep: false,
            }
        }
    }

    /// A hop that settles within the tag it started in.
    fn is_instant(self) -> bool {
        self.time == 0 && !self.microstep
    }

    /// Two hops in a row: time adds, and a microstep anywhere costs one.
    fn then(self, other: Self) -> Result<Self> {
        Ok(Self {
            time: self
                .time
                .checked_add(other.time)
                .context("logical delay overflow")?,
            microstep: self.microstep || other.microstep,
        })
    }
}

/// What writing to `port` costs, before any connection is followed.
///
/// An action is the one port that carries a microstep of its own: that is what
/// makes it the way to schedule something later without naming a time, and what
/// keeps a self-loop through one from being a causality loop. Every other port
/// is instantaneous — a reaction's effect is readable at the tag it fired at.
fn port_delay(state: &VmState, port: &str) -> Delay {
    match state.ports.get(port) {
        Some(state) if state.kind == PortKind::Action => match state.delay {
            Some(time) if time > 0 => Delay {
                time,
                microstep: false,
            },
            _ => Delay::MICROSTEP,
        },
        _ => Delay::INSTANT,
    }
}

/// What a connection costs on top of its target port.
fn connection_delay(connection: &ConnectionState) -> Delay {
    match connection.delay {
        None => Delay::INSTANT,
        Some(time) => Delay::after(time),
    }
}

/// Write a value to a port, at this tag or a later one.
///
/// Returns whether this tag learned something, which is what tells the settling
/// loop it has more to do. An instantaneous hop joins the tag in progress; only
/// a hop that costs a microstep or real time goes on the queue.
fn deliver(
    state: &VmState,
    events: &mut BTreeMap<String, Value>,
    queue: &mut BTreeMap<Tag, BTreeMap<String, Value>>,
    current_tag: Tag,
    port: &str,
    value: Value,
    additional_delay: Delay,
) -> Result<bool> {
    if !state.ports.contains_key(port) {
        bail!("unknown scheduled port '{port}'");
    }
    let total = port_delay(state, port).then(additional_delay)?;
    if total.is_instant() {
        events.insert(port.to_string(), value);
        return Ok(true);
    }
    queue
        .entry(current_tag.advance(total)?)
        .or_default()
        .insert(port.to_string(), value);
    Ok(false)
}

/// Carry every connection whose source is present, until none is left to carry.
///
/// A connection fires at most once per tag — `carried` is what remembers — so
/// this terminates after at most one round per connection, and a chain of
/// instantaneous connections settles in the tag it started in.
fn settle_connections(
    state: &VmState,
    events: &mut BTreeMap<String, Value>,
    queue: &mut BTreeMap<Tag, BTreeMap<String, Value>>,
    tag: Tag,
    carried: &mut BTreeSet<usize>,
) -> Result<()> {
    loop {
        let mut learned = false;
        for (index, connection) in state.connections.iter().enumerate() {
            if carried.contains(&index) {
                continue;
            }
            let Some(value) = events.get(&connection.source).cloned() else {
                continue;
            };
            carried.insert(index);
            learned |= deliver(
                state,
                events,
                queue,
                tag,
                &connection.target,
                value,
                connection_delay(connection),
            )?;
        }
        if !learned {
            break;
        }
    }
    Ok(())
}

/// Reactions grouped so everything in a layer may run at once, and everything
/// in a later layer runs after.
///
/// Static: the order follows from the wiring, not from what happens to be
/// present. Walking it once per tag is what makes a reaction fire at most once
/// per tag, and only once every reaction that could decide one of its triggers
/// has had its turn — which is what "all triggers known" means operationally.
fn precedence_layers(state: &VmState) -> Result<Vec<Vec<String>>> {
    let mut indegree: BTreeMap<&str, usize> =
        state.reactions.keys().map(|id| (id.as_str(), 0)).collect();
    let mut outgoing: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    for id in state.reactions.keys() {
        let after = must_follow(state, id);
        for later in &after {
            if let Some(count) = indegree.get_mut(later.as_str()) {
                *count += 1;
            }
        }
        outgoing.insert(id.as_str(), after);
    }

    let mut remaining: BTreeSet<&str> = state.reactions.keys().map(String::as_str).collect();
    let mut layers = Vec::new();
    while !remaining.is_empty() {
        let layer: Vec<&str> = remaining
            .iter()
            .copied()
            .filter(|id| indegree[id] == 0)
            .collect();
        if layer.is_empty() {
            bail!("causality loop among reactions: {remaining:?}");
        }
        for id in &layer {
            remaining.remove(id);
            for target in &outgoing[id] {
                if let Some(count) = indegree.get_mut(target.as_str()) {
                    *count -= 1;
                }
            }
        }
        layers.push(layer.into_iter().map(str::to_string).collect());
    }
    Ok(layers)
}

/// One logical tag a program would pass through.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TimelineStep {
    pub timestamp: u64,
    pub microstep: u64,
    /// Ports and timers carrying a value at this tag, in name order.
    pub events: Vec<String>,
    /// Reactions whose triggers are present, in the order they would run.
    pub reactions: Vec<String>,
}

/// The tags a program would pass through, worked out without running it.
///
/// The determinism claim made visible: which tags a program reaches and what
/// fires at each are decided by the program, not by what the agents happen to
/// say. So they can be shown before anything is deployed.
///
/// `present` names the ports to treat as carrying a value at the first tag —
/// the inputs a run would be admitted with. Timers are always seeded; they are
/// what starts a program that starts itself. Presence is all that is needed:
/// a reaction fires on a trigger being there, whatever it holds.
///
/// Values are not worked out, only presence — an agent's answer is the one
/// thing here that is not determined. Two consequences worth knowing:
///
/// - a reaction whose contract offers alternatives (`-> (x|y)`) is shown as
///   writing *both*, because which one it picks is the agent's to decide. This
///   over-approximates, and never misses a step;
/// - it cannot know a value that decides a delay, and nothing in the language
///   has one, which is why this works at all.
///
/// Scheduling is not re-implemented here. `settle_connections`, `deliver` and
/// `precedence_layers` are the same ones the event loop walks, so what settles
/// at a tag — and which tag it settles at — cannot drift between what is shown
/// and what runs.
pub fn timeline(
    state: &VmState,
    present: &BTreeSet<String>,
    max_steps: usize,
) -> (Vec<TimelineStep>, bool) {
    let seed: BTreeMap<String, Value> = present
        .iter()
        .filter(|name| state.ports.contains_key(*name))
        .map(|name| (name.clone(), Value::Null))
        .collect();
    let mut queue = BTreeMap::from([(Tag::START, seed)]);
    for (name, timer) in state.timers.iter().filter(|(_, timer)| !timer.shutdown) {
        queue
            .entry(Tag {
                timestamp: timer.offset,
                microstep: 0,
            })
            .or_default()
            .insert(name.clone(), Value::Null);
    }

    // A program with a causality loop has no order to project; `verify` refuses
    // it before a run, and there is nothing to show for one here either.
    let Ok(layers) = precedence_layers(state) else {
        return (Vec::new(), false);
    };

    let mut steps = Vec::new();
    while let Some((tag, events)) = queue.pop_first() {
        if events.is_empty() {
            continue;
        }
        if steps.len() >= max_steps {
            return (steps, true);
        }

        let mut events = events;
        let mut carried = BTreeSet::new();
        let _ = settle_connections(state, &mut events, &mut queue, tag, &mut carried);

        for (name, timer) in &state.timers {
            if timer.period > 0 && events.contains_key(name) {
                let Some(next) = tag.timestamp.checked_add(timer.period) else {
                    continue;
                };
                queue
                    .entry(Tag {
                        timestamp: next,
                        microstep: 0,
                    })
                    .or_default()
                    .insert(name.clone(), Value::Null);
            }
        }

        // The same walk down the precedence order the event loop makes, with
        // every effect taken rather than the one an agent would have picked.
        let mut fired = Vec::new();
        for layer in &layers {
            let mut enabled: Vec<_> = layer
                .iter()
                .filter_map(|id| state.reactions.get_key_value(id))
                .filter(|(_, reaction)| {
                    reaction
                        .triggers
                        .iter()
                        .any(|trigger| events.contains_key(trigger))
                })
                .collect();
            if enabled.is_empty() {
                continue;
            }
            enabled.sort_by_key(|(_, reaction)| reaction.order);
            for (id, reaction) in &enabled {
                fired.push((*id).clone());
                for effect in &reaction.effects {
                    let _ = deliver(
                        state,
                        &mut events,
                        &mut queue,
                        tag,
                        effect,
                        Value::Null,
                        Delay::INSTANT,
                    );
                }
            }
            let _ = settle_connections(state, &mut events, &mut queue, tag, &mut carried);
        }

        steps.push(TimelineStep {
            timestamp: tag.timestamp,
            microstep: tag.microstep,
            events: events.keys().cloned().collect(),
            reactions: fired,
        });
    }
    (steps, false)
}

/// How a run's logical clock is held against the wall clock.
///
/// Real time by default: a tag at logical timestamp T does not run before T has
/// elapsed since the run began, which is what makes a delay a promise about
/// when rather than only about order. `Fast` runs the same program as quickly
/// as the work allows, which is what a test wants and what `--fast` asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pace {
    RealTime,
    Fast,
}

/// What a run leaves behind: its outputs, and the last value of every state
/// variable.
struct Settled {
    outputs: BTreeMap<String, Value>,
    state_vars: BTreeMap<String, Value>,
}

/// How the loop ended: the queue drained, a stop closed the run at a tag
/// boundary, or a pause did with a checkpoint behind it. Either way what
/// settled so far comes along.
enum LoopEnd {
    Completed(Settled),
    Stopped(Settled),
    Paused(ExecutionState),
    /// An operator's hard stop ended the run, mid-tag if a tag was running:
    /// `at` is that tag, whose writes are dropped; what settled is as of the
    /// last tag that completed.
    Cut {
        settled: Settled,
        at: Option<(u64, u64)>,
    },
}

/// Where a loop begins: the start tag seeded with the run's inputs, or the
/// boundary a checkpoint captured.
enum LoopStart {
    Fresh(BTreeMap<String, Value>),
    Resume(ExecutionState),
}

/// What the loop asks of the run's checkpoint controller at a boundary.
/// Operator requests arrive through the deployment's control file; this is
/// only the part that needs the run's own state.
pub(crate) trait Checkpointer {
    /// Whether an automatic capture is due at this boundary, which completed
    /// `state.completed_tag`.
    fn due(&self, state: &ExecutionState) -> bool;
    /// Publish a checkpoint for `state`. Returns its id.
    fn capture(&self, state: &ExecutionState, trigger: Trigger) -> Result<String>;
    /// A capture attempt failed. `held` says the internal retries are spent
    /// and the run now waits at its boundary for an operator.
    fn capture_failed(&self, error: &anyhow::Error, attempt: u32, held: bool);
    /// Why nothing new may start: a usage limit the run's agents share is
    /// nearly spent (`crate::limits`).
    fn limit_reached(&self) -> Option<String> {
        None
    }
}

/// What a boundary decided.
enum Boundary {
    Continue,
    Stop,
    Pause(ExecutionState),
    /// A hard stop: nothing is in flight here, so nothing is cut short.
    Cut,
}

/// Bounded internal retries before a failed capture holds the run for an
/// operator's `checkpoint retry`.
const CAPTURE_RETRIES: u32 = 3;

/// Honour whatever is owed at a tag boundary: an operator's stop, a capture
/// that is due or was asked for, or a pause. Nothing is in flight here, so a
/// capture describes exactly the queue as it stands.
fn settle_boundary(
    deployment_dir: Option<&Path>,
    checkpointer: Option<&dyn Checkpointer>,
    observer: &dyn TopologyObserver,
    snapshot: &dyn Fn() -> ExecutionState,
    inbox: Option<&Inbox>,
) -> Result<Boundary> {
    // An acknowledged stop holds even if its request is gone: a run clears
    // the requests it finds while starting. Read before the hard stop, which
    // is requested before the inbox is stopped, so that it is never missed.
    let stopped = inbox.is_some_and(Inbox::stopped);
    // Outranks every request, a stop or pause waiting here included.
    if deployment_dir.is_some_and(deploy::hard_stop_requested) {
        return Ok(Boundary::Cut);
    }
    if stopped {
        return Ok(Boundary::Stop);
    }
    let request = deployment_dir.and_then(deploy::pending_request);
    // A stop or pause refuses events from the moment it is decided, so none
    // is accepted after the snapshot that the pause hands back.
    if matches!(request, Some(ControlOp::Stop | ControlOp::Pause)) {
        if let Some(inbox) = inbox {
            inbox.close();
        }
    }
    let mut trigger = match request {
        Some(ControlOp::Stop) => return Ok(Boundary::Stop),
        Some(ControlOp::Pause) => Some(Trigger::Pause),
        Some(ControlOp::Checkpoint) | Some(ControlOp::RetryCheckpoint) => Some(Trigger::Manual),
        None => None,
    };
    let Some(checkpointer) = checkpointer else {
        // A loop with nothing to checkpoint with cannot pause; the request
        // stays for a runner that can. Tests and projections land here.
        return Ok(Boundary::Continue);
    };
    // Parked with work left, as an operator's pause would; a run with none
    // left just ends.
    if trigger != Some(Trigger::Pause)
        && checkpointer.limit_reached().is_some()
        && !snapshot().queue.is_empty()
    {
        trigger = Some(Trigger::Pause);
    }
    if trigger.is_none() && checkpointer.due(&snapshot()) {
        trigger = Some(Trigger::Automatic);
    }
    let Some(mut trigger) = trigger else {
        return Ok(Boundary::Continue);
    };
    let mut attempt = 0;
    // The state that was captured is the state a pause hands back: one
    // snapshot, so what the checkpoint says and what the runner reports agree
    // to the nanosecond.
    let mut captured;
    loop {
        captured = snapshot();
        match checkpointer.capture(&captured, trigger) {
            Ok(id) => {
                let kind = match trigger {
                    Trigger::Automatic => "automatic",
                    Trigger::Manual => "manual",
                    Trigger::Pause => "pause",
                    Trigger::Mutation => "mutation",
                };
                observer.checkpoint_published(&id, kind, captured.completed_tag);
                break;
            }
            Err(error) => {
                attempt += 1;
                checkpointer.capture_failed(&error, attempt, attempt > CAPTURE_RETRIES);
                if attempt <= CAPTURE_RETRIES {
                    thread::sleep(Duration::from_secs(1 << (attempt - 1)));
                    continue;
                }
            }
        }
        // Held at the boundary: the previous checkpoint stands, the next tag
        // does not run, and other topologies are unaffected. Only an operator
        // moves this run again. The request that asked for this capture is
        // consumed first (its trigger is kept), or the hold would answer it
        // again at once and no retry could be admitted.
        if let Some(dir) = deployment_dir {
            if matches!(
                deploy::pending_request(dir),
                Some(ControlOp::Checkpoint | ControlOp::RetryCheckpoint | ControlOp::Pause)
            ) {
                deploy::clear_stop(dir)?;
            }
        }
        loop {
            thread::sleep(Duration::from_millis(250));
            if deployment_dir.is_some_and(deploy::hard_stop_requested) {
                return Ok(Boundary::Cut);
            }
            match deployment_dir.and_then(deploy::pending_request) {
                Some(ControlOp::Stop) => return Ok(Boundary::Stop),
                Some(ControlOp::Pause) => {
                    if let Some(inbox) = inbox {
                        inbox.close();
                    }
                    trigger = Trigger::Pause;
                    break;
                }
                Some(ControlOp::Checkpoint) | Some(ControlOp::RetryCheckpoint) => break,
                None => {}
            }
        }
        attempt = 0;
    }
    if trigger == Trigger::Pause {
        return Ok(Boundary::Pause(captured));
    }
    if let Some(dir) = deployment_dir {
        // A manual request is answered; a stop or pause that lands later
        // must not be mistaken for it.
        if matches!(
            deploy::pending_request(dir),
            Some(ControlOp::Checkpoint) | Some(ControlOp::RetryCheckpoint)
        ) {
            deploy::clear_stop(dir)?;
        }
    }
    Ok(Boundary::Continue)
}

/// How many of the earliest queued tags a boundary reports to observers.
const QUEUE_REPORT_LIMIT: usize = 100;

fn queued(queue: &BTreeMap<Tag, BTreeMap<String, Value>>) -> Vec<QueuedTag> {
    queue
        .iter()
        .map(|(tag, events)| QueuedTag {
            timestamp: tag.timestamp,
            microstep: tag.microstep,
            events: events.clone(),
        })
        .collect()
}

#[cfg(test)]
fn run_event_loop<E: ReactionExecutor>(
    state: &VmState,
    inputs: BTreeMap<String, Value>,
    executor: &E,
) -> Result<BTreeMap<String, Value>> {
    match run_event_loop_observed(
        state,
        inputs,
        executor,
        &NoopTopologyObserver,
        Pace::Fast,
        None,
    )? {
        LoopEnd::Completed(settled) | LoopEnd::Stopped(settled) | LoopEnd::Cut { settled, .. } => {
            Ok(settled.outputs)
        }
        LoopEnd::Paused(state) => Ok(state.outputs),
    }
}

#[cfg(test)]
fn run_event_loop_observed<E: ReactionExecutor>(
    state: &VmState,
    inputs: BTreeMap<String, Value>,
    executor: &E,
    observer: &dyn TopologyObserver,
    pace: Pace,
    deployment_dir: Option<&Path>,
) -> Result<LoopEnd> {
    run_event_loop_controlled(
        state,
        LoopStart::Fresh(inputs),
        executor,
        observer,
        pace,
        deployment_dir,
        None,
    )
}

#[cfg(test)]
fn run_event_loop_controlled<E: ReactionExecutor>(
    state: &VmState,
    start: LoopStart,
    executor: &E,
    observer: &dyn TopologyObserver,
    pace: Pace,
    deployment_dir: Option<&Path>,
    checkpointer: Option<&dyn Checkpointer>,
) -> Result<LoopEnd> {
    run_event_loop_with_inbox(
        state,
        start,
        executor,
        observer,
        pace,
        deployment_dir,
        checkpointer,
        None,
    )
}

/// Closes the inbox however the loop returns.
struct InboxGuard<'a>(Option<&'a Inbox>);

impl Drop for InboxGuard<'_> {
    fn drop(&mut self) {
        if let Some(inbox) = self.0 {
            inbox.close();
        }
    }
}

/// The event loop, accepting events for physical actions through `inbox`.
/// With one, a run whose program declares a physical action does not end
/// when its queue empties: it waits for the outside until stopped.
#[allow(clippy::too_many_arguments)]
fn run_event_loop_with_inbox<E: ReactionExecutor>(
    state: &VmState,
    start: LoopStart,
    executor: &E,
    observer: &dyn TopologyObserver,
    pace: Pace,
    deployment_dir: Option<&Path>,
    checkpointer: Option<&dyn Checkpointer>,
    inbox: Option<&Inbox>,
) -> Result<LoopEnd> {
    // When this process joined the run's logical clock. A resumed run has
    // already spent `base_elapsed` on that clock, so time is measured from
    // here plus that: the clock continues where the checkpoint left it, and
    // time spent paused is not on it.
    let origin = Instant::now();
    let (mut queue, mut outputs, mut store, base_elapsed, mut completed) = match start {
        LoopStart::Fresh(inputs) => {
            let mut queue = BTreeMap::from([(Tag::START, inputs)]);
            // Arm every timer for its first firing. A timer's value is the
            // timestamp it fired at, which is what makes `$(t)` in a prompt
            // worth reading. `shutdown` waits for the run's last tag.
            for (name, timer) in state.timers.iter().filter(|(_, timer)| !timer.shutdown) {
                queue
                    .entry(Tag {
                        timestamp: timer.offset,
                        microstep: 0,
                    })
                    .or_default()
                    .insert(name.clone(), json!(timer.offset));
            }
            // Every state variable starts where the program said and lives
            // here for the run: an invocation sees its instance's, and hands
            // back what it set.
            let store: BTreeMap<String, Value> = state
                .state_vars
                .iter()
                .map(|(name, var)| (name.clone(), var.initial.clone()))
                .collect();
            (queue, BTreeMap::new(), store, Duration::ZERO, None)
        }
        LoopStart::Resume(saved) => {
            // Timers are not re-armed from their declarations: their next
            // firings are in the saved queue, and a one-shot already consumed
            // has none there.
            let queue = saved
                .queue
                .into_iter()
                .map(|entry| {
                    (
                        Tag {
                            timestamp: entry.timestamp,
                            microstep: entry.microstep,
                        },
                        entry.events,
                    )
                })
                .collect();
            (
                queue,
                saved.outputs,
                saved.state_vars,
                Duration::from_nanos(saved.elapsed_ns),
                saved.completed_tag,
            )
        }
    };
    let elapsed = || origin.elapsed() + base_elapsed;
    let _closes = InboxGuard(inbox);
    if let Some(inbox) = inbox {
        inbox.open(
            state,
            origin,
            base_elapsed,
            completed.map(|(timestamp, microstep)| Tag {
                timestamp,
                microstep,
            }),
            &queue,
        );
    }
    // Only a run that can hear from outside waits on an empty queue.
    let awaits_events = inbox.is_some() && state.ports.values().any(|port| port.physical);
    let snapshot_queue = |queue: &BTreeMap<Tag, BTreeMap<String, Value>>| match inbox {
        Some(inbox) => inbox.queued(queue),
        None => queued(queue),
    };
    // Where logical time zero stands on the wall clock, for anything that
    // counts down to a tag: agents are up, so from here the clock is real.
    observer
        .clock_started(deploy::now_unix_millis().saturating_sub(base_elapsed.as_millis() as u64));

    // No bound on how many tags a run may pass through. A loop that costs a
    // microstep somewhere -- through an action, or a connection written
    // `after 0` -- is a walk through superdense time rather than a knot to be
    // untied, and `verify` has already refused the ones that cost nothing.
    // What used to be a runaway guard mostly cut long-lived programs short —
    // and silently reported success when it did.
    //
    // The real limits are the two `checked_add`s in `Tag::advance`, which end a
    // run that exhausts u64 rather than wrapping it into the past.
    // Fixed before the first tag: precedence follows from the wiring, and the
    // wiring does not change while a run is in flight.
    let layers = precedence_layers(state)?;
    // A body called `request_stop()` at this tag.
    let mut stop_requested = false;
    // The queue holds only the `shutdown` tag: the run ends once it is over.
    let mut shutting_down = false;
    // The pending future last reported, so a boundary only reports a change.
    let mut announced = None;

    'run: loop {
        if let Some(inbox) = inbox {
            inbox.drain(&mut queue);
        }
        // Bounded: a client reads the earliest few, and repeats of a periodic
        // timer follow from its period.
        let pending: Vec<_> = queue
            .iter()
            .take(QUEUE_REPORT_LIMIT)
            .map(|(tag, events)| {
                (
                    tag.timestamp,
                    tag.microstep,
                    events.keys().cloned().collect(),
                )
            })
            .collect();
        if announced.as_ref() != Some(&pending) {
            observer.queue_changed(&pending);
            announced = Some(pending);
        }
        // A tag boundary: nothing is in flight, so this is where an
        // operator's stop ends the run without abandoning any invocation's
        // contract, and where a checkpoint describes the run exactly. The
        // next tag is still queued, never popped before it runs, so a pause
        // here loses nothing.
        let settled = {
            let snapshot = || ExecutionState {
                version: checkpoint::FORMAT,
                completed_tag: completed,
                queue: snapshot_queue(&queue),
                outputs: outputs.clone(),
                state_vars: store.clone(),
                elapsed_ns: elapsed().as_nanos() as u64,
            };
            // The last tag is not a boundary a pause can hold: resumed, it
            // would end the run without remembering it had begun to.
            if shutting_down {
                Boundary::Continue
            } else {
                settle_boundary(deployment_dir, checkpointer, observer, &snapshot, inbox)?
            }
        };
        match settled {
            Boundary::Continue => {}
            Boundary::Stop => {
                return Ok(LoopEnd::Stopped(Settled {
                    outputs,
                    state_vars: store,
                }))
            }
            Boundary::Pause(state) => return Ok(LoopEnd::Paused(state)),
            Boundary::Cut => {
                return Ok(LoopEnd::Cut {
                    settled: Settled {
                        outputs,
                        state_vars: store,
                    },
                    at: None,
                })
            }
        }
        let Some((&tag, next_events)) = queue.first_key_value() else {
            // Waiting on the outside: a beat at a time, so a stop or pause
            // at this boundary is still honoured promptly.
            if awaits_events && !shutting_down {
                if let Some(inbox) = inbox {
                    inbox.wait(Duration::from_millis(250));
                }
                continue;
            }
            // Nothing left to happen is an end too, and `shutdown` hears of it.
            if shutting_down || !arm_shutdown(state, &mut queue, completed)? {
                break;
            }
            shutting_down = true;
            continue;
        };
        // A tag nothing is present at is not a moment the run passed through.
        // No reaction can fire at one -- enabling asks whether any trigger is
        // in `events`, which is false for every reaction when it is empty --
        // and no connection, output or timer can move either. Announcing it
        // would tell a client the run had advanced when nothing had. The only
        // way to reach one is a program admitted with no inputs, which seeds
        // the start tag with an empty map.
        if next_events.is_empty() {
            queue.pop_first();
            continue;
        }
        let due = Duration::from_nanos(tag.timestamp);
        if pace == Pace::RealTime {
            // Microsteps carry no time, so only the timestamp is owed. A tag
            // whose moment has already passed runs now rather than being
            // pushed further out: being late is not a reason to be later.
            // Sliced so a stop during a long wait is honoured within a beat,
            // and so a checkpoint that falls due mid-wait is taken at this
            // boundary, with the awaited tag still queued and unexecuted.
            while let Some(remaining) = due.checked_sub(elapsed()) {
                let settled = {
                    let snapshot = || ExecutionState {
                        version: checkpoint::FORMAT,
                        completed_tag: completed,
                        queue: snapshot_queue(&queue),
                        outputs: outputs.clone(),
                        state_vars: store.clone(),
                        elapsed_ns: elapsed().as_nanos() as u64,
                    };
                    settle_boundary(deployment_dir, checkpointer, observer, &snapshot, inbox)?
                };
                match settled {
                    Boundary::Continue => {}
                    Boundary::Stop => {
                        return Ok(LoopEnd::Stopped(Settled {
                            outputs,
                            state_vars: store,
                        }))
                    }
                    Boundary::Pause(state) => return Ok(LoopEnd::Paused(state)),
                    Boundary::Cut => {
                        return Ok(LoopEnd::Cut {
                            settled: Settled {
                                outputs,
                                state_vars: store,
                            },
                            at: None,
                        })
                    }
                }
                // An event may arrive for an earlier moment than the one
                // awaited; then that one runs first.
                match inbox {
                    Some(inbox) => {
                        inbox.wait(remaining.min(Duration::from_millis(250)));
                        if inbox.drain(&mut queue) {
                            continue 'run;
                        }
                    }
                    None => thread::sleep(remaining.min(Duration::from_millis(250))),
                }
            }
        }
        if let Some(inbox) = inbox {
            if !inbox.start(&mut queue, tag) {
                continue 'run;
            }
        }
        let Some((tag, events)) = queue.pop_first() else {
            break;
        };
        // State as the last completed tag left it. A hard stop drops what
        // this tag wrote, so the run ends exactly at a completed tag: the
        // Lean model's `cut` says a cut tag does not complete.
        let store_at_boundary = store.clone();
        // Everything this tag knows. It grows as the tag settles: an
        // instantaneous connection or a reaction's effect joins it rather than
        // landing on a later tag, and the reactions downstream read it before
        // the tag is over.
        let mut events = events;
        let mut carried = BTreeSet::new();
        // How far past its logical time this tag actually ran. Zero while the
        // run is on or ahead of schedule, and growing only when the work
        // outlasts the gap it was given -- which is the one number that says
        // whether a program is keeping the promise its delays make.
        let lag = elapsed().saturating_sub(due).as_nanos() as u64;
        // Settle before observing, so what a tag reports includes the values
        // its connections carried into it rather than only what it was woken
        // with.
        settle_connections(state, &mut events, &mut queue, tag, &mut carried)?;
        observer.tag_advanced(tag.timestamp, tag.microstep, lag, &events);
        for (name, timer) in &state.timers {
            if timer.period > 0 && events.contains_key(name) {
                let next = tag
                    .timestamp
                    .checked_add(timer.period)
                    .context("logical timestamp overflow")?;
                queue
                    .entry(Tag {
                        timestamp: next,
                        microstep: 0,
                    })
                    .or_default()
                    .insert(name.clone(), json!(next));
            }
        }
        // One pass down the precedence order. A layer's reactions cannot
        // decide each other's triggers -- that is what put them in one layer --
        // so running them together is safe, and by the time a layer is reached
        // every reaction that could feed it has already had its turn.
        for layer in &layers {
            let mut enabled: Vec<_> = layer
                .iter()
                .filter_map(|id| state.reactions.get_key_value(id))
                .filter(|(_, reaction)| {
                    reaction
                        .triggers
                        .iter()
                        .any(|trigger| events.contains_key(trigger))
                })
                .collect();
            if enabled.is_empty() {
                continue;
            }
            enabled.sort_by_key(|(_, reaction)| reaction.order);

            let specs: Vec<_> = enabled
                .iter()
                .map(|entry| invocation_spec(state, *entry, &events, &store, tag))
                .collect::<Result<_>>()?;
            for spec in &specs {
                observer.reaction_started(
                    tag.timestamp,
                    tag.microstep,
                    &spec.reaction_id,
                    &spec.id.to_string(),
                    &spec.trigger_values,
                );
            }
            let task_ids: Vec<_> = specs.iter().map(|spec| spec.id).collect();
            // An agent with a lifetime shares a conversation between its
            // invocations in a tag, so they run one after another in
            // declaration order, the later one seeing what the earlier left
            // in it; every other invocation runs beside the rest.
            let mut sequences: Vec<Vec<(usize, InvocationSpec)>> = Vec::new();
            for (index, spec) in specs.into_iter().enumerate() {
                let shared = state
                    .agents
                    .get(&spec.agent)
                    .is_some_and(|agent| agent.lifetime.is_some());
                match sequences
                    .iter_mut()
                    .find(|run| shared && run[0].1.agent == spec.agent)
                {
                    Some(run) => run.push((index, spec)),
                    None => sequences.push(vec![(index, spec)]),
                }
            }
            let mut results: Vec<(usize, Result<BTreeMap<String, Value>>)> =
                thread::scope(|scope| {
                    let handles: Vec<_> = sequences
                        .into_iter()
                        .map(|run| {
                            scope.spawn(move || {
                                // Stops at the first failure: nothing later
                                // in the sequence may start a worker or act
                                // in a run that is already failing.
                                let mut done = Vec::new();
                                for (index, spec) in run {
                                    let task_id = spec.id;
                                    let start = Instant::now();
                                    let result = executor.invoke(spec);
                                    if let Some(directory) = observer.evidence_directory() {
                                        crate::trace::record_receipt(
                                            directory,
                                            task_id,
                                            start.elapsed(),
                                            result.as_ref().err(),
                                        );
                                    }
                                    let failed = result.is_err();
                                    done.push((index, result));
                                    if failed {
                                        break;
                                    }
                                }
                                done
                            })
                        })
                        .collect();
                    handles
                        .into_iter()
                        .map(|handle| {
                            handle
                                .join()
                                .map_err(|_| anyhow::anyhow!("reaction executor panicked"))
                        })
                        .collect::<Result<Vec<_>>>()
                })?
                .into_iter()
                .flatten()
                .collect();
            // Before the results are read: a hard stop failed whatever it
            // abandoned, and that is its ending, not an error of the run's.
            if deployment_dir.is_some_and(deploy::hard_stop_requested) {
                return Ok(LoopEnd::Cut {
                    settled: Settled {
                        outputs,
                        state_vars: store_at_boundary,
                    },
                    at: Some((tag.timestamp, tag.microstep)),
                });
            }
            results.sort_by_key(|(index, _)| *index);
            let results = results
                .into_iter()
                .map(|(_, result)| result)
                .collect::<Result<Vec<_>>>()?;

            // Declaration order decides who wins a port two reactions in this
            // layer both write, which is the rule the language states.
            let mut completed_writes: Vec<_> = enabled
                .iter()
                .zip(task_ids)
                .zip(results)
                .map(|(((id, reaction), task_id), mut writes)| {
                    stop_requested |= writes.remove(crate::reaction::STOP).is_some();
                    observer.reaction_completed(
                        tag.timestamp,
                        tag.microstep,
                        id,
                        &task_id.to_string(),
                        &writes,
                    );
                    (reaction.order, writes)
                })
                .collect();
            completed_writes.sort_by_key(|(order, _)| *order);
            for (_, writes) in completed_writes {
                for (port, value) in writes {
                    // A state variable's new value stays with its instance
                    // rather than travelling anywhere.
                    if state.state_vars.contains_key(&port) {
                        store.insert(port, value);
                        continue;
                    }
                    deliver(
                        state,
                        &mut events,
                        &mut queue,
                        tag,
                        &port,
                        value,
                        Delay::INSTANT,
                    )?;
                }
            }
            settle_connections(state, &mut events, &mut queue, tag, &mut carried)?;
        }

        // Read the outputs once the tag has settled, so a value a reaction
        // wrote at this tag counts as this tag's output.
        for (name, value) in &events {
            if state
                .ports
                .get(name)
                .is_some_and(|p| p.kind == PortKind::Output)
            {
                outputs.insert(name.clone(), value.clone());
            }
        }
        completed = Some((tag.timestamp, tag.microstep));
        if shutting_down {
            break;
        }
        // Whatever else was queued never happens: the run ends here, after
        // one more microstep for `shutdown`.
        if stop_requested {
            queue.clear();
            if let Some(inbox) = inbox {
                inbox.discard();
            }
            if !arm_shutdown(state, &mut queue, completed)? {
                break;
            }
            shutting_down = true;
        }
    }
    Ok(LoopEnd::Completed(Settled {
        outputs,
        state_vars: store,
    }))
}

/// Queue every `shutdown` trigger one microstep after the last tag, or at the
/// start of a run that passed through none. False when nothing reacts to it.
fn arm_shutdown(
    state: &VmState,
    queue: &mut BTreeMap<Tag, BTreeMap<String, Value>>,
    last: Option<(u64, u64)>,
) -> Result<bool> {
    let tag = match last {
        Some((timestamp, microstep)) => Tag {
            timestamp,
            microstep,
        }
        .advance(Delay::MICROSTEP)?,
        None => Tag::START,
    };
    let events: BTreeMap<_, _> = state
        .timers
        .iter()
        .filter(|(_, timer)| timer.shutdown)
        .map(|(name, _)| (name.clone(), json!(tag.timestamp)))
        .collect();
    if events.is_empty() {
        return Ok(false);
    }
    queue.insert(tag, events);
    Ok(true)
}

fn invocation_spec(
    state: &VmState,
    (reaction_id, reaction): (&String, &ReactionState),
    events: &BTreeMap<String, Value>,
    store: &BTreeMap<String, Value>,
    tag: Tag,
) -> Result<InvocationSpec> {
    let trigger_values = reaction
        .triggers
        .iter()
        .filter_map(|trigger| {
            events
                .get(trigger)
                .map(|value| (trigger.clone(), value.clone()))
        })
        .collect();
    let mut allowed_effects = BTreeMap::new();
    let mut effect_names = BTreeMap::new();
    for effect in &reaction.effects {
        let port = state
            .ports
            .get(effect)
            .with_context(|| format!("unknown effect port '{effect}'"))?;
        allowed_effects.insert(effect.clone(), port.ty.clone());
        // As the program spelled it, so the agent reads `Decision` rather
        // than the refinement it expands to.
        effect_names.insert(
            effect.clone(),
            port.declared.clone().unwrap_or_else(|| port.ty.clone()),
        );
    }
    let types = types_for_effects(state, &effect_names);
    // Only its own instance's: a body reaches state through `self`, a task
    // through `$(name)` and `omar_set_state`.
    let state_types = state
        .state_vars
        .iter()
        .filter(|(_, var)| var.instance == reaction.instance)
        .map(|(name, var)| (name.clone(), var.ty.clone()))
        .collect();
    let state_values = state
        .state_vars
        .iter()
        .filter(|(_, var)| var.instance == reaction.instance)
        .filter_map(|(name, _)| store.get(name).map(|value| (name.clone(), value.clone())))
        .collect();
    let instance_contexts = || {
        state
            .state_vars
            .iter()
            .filter(|(_, var)| var.instance == reaction.instance && !var.agents.is_empty())
    };
    let contexts = instance_contexts()
        .filter(|(_, var)| var.agents.contains(&reaction.agent))
        .map(|(name, var)| (name.clone(), var.directive.clone()))
        .collect();
    let context_names = instance_contexts().map(|(name, _)| name.clone()).collect();
    Ok(InvocationSpec {
        id: next_task_id()?,
        reaction_id: reaction_id.clone(),
        agent: reaction.agent.clone(),
        trigger_values,
        allowed_effects,
        effect_names,
        types,
        state_values,
        state_types,
        contexts,
        context_names,
        contract: reaction.contract.clone(),
        prompt: reaction.prompt.clone(),
        within: reaction.within.map(Duration::from_nanos),
        deadline_handler: reaction.deadline_handler.is_some(),
        expired: None,
        check: reaction.check.clone(),
        workspace: None,
        tag,
    })
}

// Process-wide allocation keeps IDs distinct across concurrent runs and never
// reuses a completed task's ID. Stay within JSON's exact integer range.
static NEXT_TASK_ID: AtomicU64 = AtomicU64::new(1);

fn next_task_id() -> Result<u64> {
    // Explicit CAS loop: `fetch_update` is deprecated on newer toolchains and
    // its replacement `try_update` postdates the minimum supported Rust.
    let mut id = NEXT_TASK_ID.load(Ordering::Relaxed);
    loop {
        if id >= 1_u64 << 53 {
            anyhow::bail!("task ID space exhausted");
        }
        match NEXT_TASK_ID.compare_exchange_weak(id, id + 1, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return Ok(id),
            Err(current) => id = current,
        }
    }
}

/// How a task's message ends when a reply finishes it.
const REPLY_ASK: &str = "When you are done, reply with only a JSON object of the effects you choose and their values (null for a signal), by the names above; leave out the others. That reply finishes the task, so call no tool for it. Any other reply leaves it open.";

/// What `omar_complete` answers besides to an agent that a reply was asked of.
/// One that calls it for its first task goes on calling it for every other,
/// and each time the model reads the whole conversation once more.
const REPLY_NEXT_TIME: &str =
    "A reply alone finishes a task that asks for one. For the next, send only the reply.";

/// What agents that finish tasks with a reply are told besides `AGENT_PROTOCOL`.
const REPLY_PROTOCOL: &str =
    " When an invocation asks for a reply, finish it with that reply and no OMAR tool.";

/// Whether this backend's agents finish tasks with a reply: all that OMAR's
/// protocol runner drives, which reads it. A tool's answer goes back to the
/// model, which reads the whole conversation again just to end its turn, and
/// Claude, which need not do that, writes three times as much to call a tool.
fn replies(backend: &str) -> bool {
    use crate::backend::{by_name, protocol_workflow_agents, Kind};
    by_name(canonical_backend(backend))
        .map(|backend| backend.kind())
        .is_some_and(|kind| {
            !matches!(kind, Kind::Stub | Kind::Jev) && protocol_workflow_agents(kind)
        })
}

/// Whether a reply finishes this task. Not one that may set state, which a
/// reply does not carry, nor one with a check, which its agent retries within
/// the turn.
fn takes_reply(backend: &str, invocation: &InvocationSpec) -> bool {
    replies(backend) && invocation.state_types.is_empty() && invocation.check.is_none()
}

/// The task `message` asks its agent to finish with a reply, if it does.
pub(crate) fn reply_task(message: &str) -> Option<u64> {
    let asked = message.trim_end().strip_suffix(REPLY_ASK)?;
    let (_, task) = asked.split_once("OMAR INVOCATION\ntask_id: ")?;
    task.lines().next()?.parse().ok()
}

/// The message an agent is handed, with `rendered` as its prompt.
///
/// The header is one `key: value` per line up to the first blank line, which
/// is what the stub agent parses. Effects are spelled as the program declared
/// them, and `types` maps each name used back to the type the runtime checks.
/// What the schema said about a type follows the header, where the agent
/// reads it as prose. `by_reply` is whether a reply finishes the task.
fn invocation_message(
    invocation: &InvocationSpec,
    rendered: &str,
    by_reply: bool,
) -> Result<String> {
    let mut header = format!(
        "OMAR INVOCATION\ntask_id: {}\ntriggers: {}\neffects: {}\n",
        invocation.id,
        serde_json::to_string(&invocation.trigger_values)?,
        serde_json::to_string(&invocation.effect_names)?,
    );
    let mut described = String::new();
    if !invocation.types.is_empty() {
        header.push_str(&format!(
            "types: {}\n",
            serde_json::to_string(&invocation.types)?
        ));
        for (name, declared) in &invocation.types {
            described.push_str(&describe_type(name, declared));
            described.push('\n');
        }
        described.push('\n');
    }
    header.push_str(&format!("contract: {}\n", invocation.contract));
    if by_reply {
        return Ok(format!("{header}\n{described}{rendered}\n\n{REPLY_ASK}"));
    }
    let mut state_note = String::new();
    // A context this agent shares is set out on its own line, with how to
    // keep it, and not repeated as state.
    if !invocation.contexts.is_empty() {
        header.push_str(&format!(
            "contexts: {}\n",
            serde_json::to_string(&context_view(
                &invocation.contexts,
                &invocation.state_values
            ))?
        ));
    }
    let state: BTreeMap<_, _> = invocation
        .state_values
        .iter()
        .filter(|(name, _)| !invocation.contexts.contains_key(*name))
        .collect();
    if !state.is_empty() {
        header.push_str(&format!("state: {}\n", serde_json::to_string(&state)?));
        state_note = " The state above is your team's, kept between its tasks: change any of it with omar_set_state(task_id, name, value) before omar_complete, if the next task should see something else.".to_string();
    }
    let context_note = if invocation.contexts.is_empty() {
        ""
    } else {
        " Each context above is a note your team keeps between its tasks: before omar_complete, set it to its full updated text with omar_set_state, or pass it in omar_complete's keep list if nothing changed."
    };
    Ok(format!(
        "{header}\n{described}{rendered}\n\nCall omar_complete exactly once, with the effects you choose: omar_complete(task_id, effects: {{\"port\": value}}). Pass the integer task_id above. For a signal effect, set its value to null.{state_note}{context_note} Do not address another agent directly."
    ))
}

/// The agents with one task that comes once, by the program's own timeline.
fn one_task_agents(state: &VmState) -> BTreeSet<String> {
    let inputs = state
        .ports
        .iter()
        .filter(|(name, port)| port.kind == PortKind::Input && !driven(state, name));
    let inputs = inputs.map(|(name, _)| name.clone()).collect();
    let (steps, goes_on) = timeline(state, &inputs, ONE_TASK_STEPS);
    // Not on it: events from outside, which can keep coming, and the run's end.
    let more = state.ports.values().any(|port| port.physical)
        || state.timers.values().any(|timer| timer.shutdown);
    if goes_on || more {
        return BTreeSet::new();
    }
    let mut tasks: BTreeMap<&str, usize> = BTreeMap::new();
    let run = steps.iter().flat_map(|step| &step.reactions);
    for reaction in run.filter_map(|id| state.reactions.get(id)) {
        if reaction.body.is_none() {
            *tasks.entry(&reaction.agent).or_default() += 1;
        }
    }
    let once = tasks.into_iter().filter(|(_, count)| *count == 1);
    once.map(|(agent, _)| agent.to_string()).collect()
}

/// A program that takes more steps than this counts as one that goes on.
const ONE_TASK_STEPS: usize = 1000;

/// One line saying what a named type admits and what its schema said.
fn describe_type(name: &str, declared: &TypeState) -> String {
    let mut line = match string_enum(&declared.ty) {
        Some(allowed) => {
            // Quoted by serde: an admitted value may contain a quote.
            let options: Vec<String> = allowed.iter().map(|o| json!(o).to_string()).collect();
            format!("Type {name} is one of {}.", options.join(", "))
        }
        None => match declared.ty.strip_prefix("json schema ") {
            Some(schema) => format!("Type {name} must satisfy JSON Schema {schema}. Write a JSON value, not a JSON-encoded string."),
            None => format!("Type {name} is {}.", declared.ty),
        },
    };
    if let Some(title) = declared
        .title
        .as_deref()
        .filter(|t| !t.is_empty() && *t != name)
    {
        line.push_str(&format!(" Title: {title}."));
    }
    if let Some(description) = declared.description.as_deref().filter(|d| !d.is_empty()) {
        line.push_str(&format!(" {}", description.trim()));
        if !description.trim().ends_with('.') {
            line.push('.');
        }
    }
    line
}

/// The named types the effects' spellings use.
///
/// By name, not by what the name expands to: two imports may define the same
/// values, and the agent is told the one the program wrote.
fn types_for_effects(
    state: &VmState,
    effect_names: &BTreeMap<String, String>,
) -> BTreeMap<String, TypeState> {
    let named: BTreeSet<&str> = effect_names
        .values()
        .map(|spelled| leaf_type(spelled))
        .collect();
    state
        .types
        .iter()
        .filter(|(name, _)| named.contains(name.as_str()))
        .map(|(name, defined)| (name.clone(), defined.clone()))
        .collect()
}

fn render_prompt(template: &str, values: &BTreeMap<String, Value>) -> Result<String> {
    let mut rendered = String::new();
    let mut remaining = template;
    while let Some(start) = remaining.find("$(") {
        rendered.push_str(&remaining[..start]);
        let expression = &remaining[start + 2..];
        let end = interpolation_end(expression).context("unterminated prompt interpolation")?;
        let identifier = interpolation_identifier(&expression[..end])?;
        match values.get(&identifier) {
            Some(Value::String(text)) => rendered.push_str(text),
            Some(other) => rendered.push_str(&other.to_string()),
            None => rendered.push_str("<absent>"),
        }
        remaining = &expression[end + 1..];
    }
    rendered.push_str(remaining);
    Ok(rendered)
}

fn interpolation_end(expression: &str) -> Option<usize> {
    let bytes = expression.as_bytes();
    let mut depth = 1usize;
    let mut index = 0usize;
    let mut block_comment = false;
    let mut line_comment = false;
    while index < bytes.len() {
        if line_comment {
            if bytes[index] == b'\n' {
                line_comment = false;
            }
            index += 1;
            continue;
        }
        if block_comment {
            if bytes.get(index..index + 2) == Some(b"*/") {
                block_comment = false;
                index += 2;
            } else {
                index += 1;
            }
            continue;
        }
        if bytes.get(index..index + 2) == Some(b"//") {
            line_comment = true;
            index += 2;
        } else if bytes.get(index..index + 2) == Some(b"/*") {
            block_comment = true;
            index += 2;
        } else if bytes[index] == b'(' {
            depth += 1;
            index += 1;
        } else if bytes[index] == b')' {
            depth -= 1;
            if depth == 0 {
                return Some(index);
            }
            index += 1;
        } else {
            index += 1;
        }
    }
    None
}

fn interpolation_identifier(expression: &str) -> Result<String> {
    let mut clean = String::new();
    let mut chars = expression.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '/' && chars.peek() == Some(&'*') {
            chars.next();
            while let Some(ch) = chars.next() {
                if ch == '*' && chars.peek() == Some(&'/') {
                    chars.next();
                    break;
                }
            }
        } else if ch == '/' && chars.peek() == Some(&'/') {
            break;
        } else {
            clean.push(ch);
        }
    }
    clean
        .split_whitespace()
        .next()
        .map(str::to_string)
        .context("empty prompt interpolation")
}

pub(crate) fn valid_identifier(value: &str) -> bool {
    let mut chars = value.chars();
    matches!(chars.next(), Some(c) if c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// `instance.member`, the name a team instance gives what it declares. Plain
/// identifiers are qualified names with nothing to qualify.
fn valid_qualified_name(value: &str) -> bool {
    !value.is_empty() && value.split('.').all(valid_identifier)
}

/// Members name the instance that declared them.
///
/// Empty is allowed so bytecode written before instances were carried through
/// still loads; naming one that was never declared is a real inconsistency.
fn check_instance(state: &VmState, kind: &str, name: &str, instance: &str) -> Result<()> {
    if !instance.is_empty() && !state.instances.contains_key(instance) {
        bail!("{kind} '{name}' names undeclared instance '{instance}'");
    }
    Ok(())
}

fn require_identifier(kind: &str, value: &str) -> Result<()> {
    if valid_qualified_name(value) {
        Ok(())
    } else {
        bail!("invalid {kind} name '{value}'")
    }
}

/// Whether this agent needs a launched coding-agent process.
fn needs_agent_process(backend: &str) -> bool {
    !is_web_backend(backend)
        && !crate::backend::by_name(backend).is_some_and(|backend| backend.topology_only())
}

/// Web agents are answered by a client through the invocation registry.
fn is_web_backend(backend: &str) -> bool {
    canonical_backend(backend) == "web"
}

fn canonical_backend(backend: &str) -> &str {
    if backend.eq_ignore_ascii_case("web") {
        return "web";
    }
    crate::backend::by_name(backend)
        .map(|backend| backend.kind().name())
        .unwrap_or(backend)
}

#[cfg(test)]
mod tests {
    #[test]
    fn sandbox_replies_cannot_write_unrelated_ports_or_wrong_types() {
        let state = hr_state();
        let reaction = state.reactions.get_key_value("reaction.1").unwrap();
        let invocation = invocation_spec(
            &state,
            reaction,
            &BTreeMap::from([("triage".into(), json!("ready"))]),
            &BTreeMap::new(),
            Tag::default(),
        )
        .unwrap();
        assert!(validate_sandbox_writes(
            &state,
            &invocation,
            &BTreeMap::from([("opinion1".into(), json!("ok"))])
        )
        .is_ok());
        assert!(validate_sandbox_writes(
            &state,
            &invocation,
            &BTreeMap::from([("opinion2".into(), json!("other team"))])
        )
        .is_err());
        assert!(validate_sandbox_writes(
            &state,
            &invocation,
            &BTreeMap::from([("opinion1".into(), json!(123))])
        )
        .is_err());
        assert!(validate_sandbox_writes(&state, &invocation, &BTreeMap::new()).is_err());
    }

    #[test]
    fn a_sandboxed_deadline_handler_may_stop_the_run_where_its_task_may_not() {
        let mut state = hr_state();
        let stop = BTreeMap::from([
            ("opinion1".into(), json!("ok")),
            (crate::reaction::STOP.into(), json!(true)),
        ]);
        let check = |state: &VmState| {
            let reaction = state.reactions.get_key_value("reaction.1").unwrap();
            let invocation = invocation_spec(
                state,
                reaction,
                &BTreeMap::from([("triage".into(), json!("ready"))]),
                &BTreeMap::new(),
                Tag::default(),
            )
            .unwrap();
            validate_sandbox_writes(state, &invocation, &stop)
        };
        // An agent's answer cannot ask for a stop.
        assert!(check(&state).is_err());
        state
            .reactions
            .get_mut("reaction.1")
            .unwrap()
            .deadline_handler = Some("request_stop();".into());
        check(&state).unwrap();
    }

    #[test]
    fn sandbox_initialization_does_not_disclose_other_teams_values() {
        let mut state = hr_state();
        state.state_vars.insert(
            "child.secret".into(),
            StateVarState {
                ty: "string".into(),
                initial: json!("private child state"),
                instance: "child".into(),
                agents: Vec::new(),
                directive: None,
            },
        );
        state.params.insert(
            "child.key".into(),
            ParamState {
                ty: "string".into(),
                value: json!("private child parameter"),
                instance: "child".into(),
            },
        );
        state.params.insert(
            "key".into(),
            ParamState {
                ty: "string".into(),
                value: json!("own parameter"),
                instance: "".into(),
            },
        );
        state.ports.get_mut("opinion1").unwrap().instance = "child".into();
        let parent = sandbox_state(&state, "");
        assert!(parent.ports.contains_key("opinion1"));
        let serialized = serde_json::to_string(&parent).unwrap();
        assert!(!serialized.contains("private child"));
        assert!(serialized.contains("own parameter"));
        assert!(parent.connections.is_empty());
        assert!(!parent.reactions.is_empty());
        let child = sandbox_state(&state, "child");
        assert_eq!(child.state_vars.len(), 1);
        assert_eq!(child.params.len(), 1);
        assert!(child.agents.is_empty());
        assert!(child.reactions.is_empty());
    }

    #[test]
    fn cleanup_refuses_unknown_recorded_tmux_identity() {
        let mut record = crate::deploy::DeploymentRecord::create("test", Default::default());
        record.tmux_server = None;
        let record = std::sync::Arc::new(std::sync::Mutex::new(record));
        let sessions = std::collections::BTreeMap::from([("worker".into(), "session".into())]);
        let directory = tempfile::tempdir().unwrap();
        let failures = super::cleanup_recorded_sessions(&record, &sessions, directory.path());
        assert_eq!(failures.len(), 1);
        assert!(!record.lock().unwrap().sessions_cleaned);
    }

    use super::*;
    use std::sync::Mutex;

    /// The outputs however the loop ended; these tests never request a stop.
    fn loop_outputs(end: LoopEnd) -> BTreeMap<String, Value> {
        match end {
            LoopEnd::Completed(settled)
            | LoopEnd::Stopped(settled)
            | LoopEnd::Cut { settled, .. } => settled.outputs,
            LoopEnd::Paused(state) => state.outputs,
        }
    }

    fn program() -> Bytecode {
        serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Demo",
              "instructions": [
                {"op":"begin_plan","team":"Demo"},
                {"op":"spawn_agent","name":"worker","backend":"Codex"},
                {"op":"define_port","kind":"input","name":"request","type":"string"},
                {"op":"define_port","kind":"output","name":"done","type":"bool"},
                {"op":"install_reaction","id":"reaction.0","agent":"worker","triggers":["request"],"effects":["done"],"contract":"done","prompt":"Work"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn task_metadata_survives_verification_without_changing_execution() {
        let old = program();
        let mut named = old.clone();
        for instruction in &mut named.instructions {
            if let Instruction::InstallReaction {
                title, description, ..
            } = instruction
            {
                *title = Some("Complete the request".into());
                *description = Some("Process the request and return the result.".into());
            }
        }
        let before = verify(&old).unwrap();
        let after = verify(&named).unwrap();
        let reaction = &after.reactions["reaction.0"];
        assert_eq!(reaction.title.as_deref(), Some("Complete the request"));
        assert_eq!(reaction.prompt, before.reactions["reaction.0"].prompt);
        let mut restored = after.clone();
        for reaction in restored.reactions.values_mut() {
            reaction.title = None;
            reaction.description = None;
        }
        assert_eq!(
            serde_json::to_value(before).unwrap(),
            serde_json::to_value(restored).unwrap()
        );
        let roundtrip: VmState =
            serde_json::from_value(serde_json::to_value(after).unwrap()).unwrap();
        assert_eq!(
            roundtrip.reactions["reaction.0"].title.as_deref(),
            Some("Complete the request")
        );
    }

    #[test]
    fn generated_artifacts_belong_to_the_project_that_holds_src() {
        // Lingua Franca's layout: `src/` is the project's, so `src-gen` is a
        // sibling of it rather than a child.
        let dir = generated_dir(Path::new("/work/topology/src/RingCode.omar"));

        assert_eq!(dir, Path::new("/work/topology/src-gen/RingCode"));
    }

    #[test]
    fn a_program_outside_a_src_folder_generates_where_it_lives() {
        let dir = generated_dir(Path::new("/tmp/loose/RingCode.omar"));

        assert_eq!(dir, Path::new("/tmp/loose/src-gen/RingCode"));
    }

    #[test]
    fn each_program_in_a_src_folder_gets_its_own_generated_directory() {
        // One `src/` holds many programs, and a single crate directory would
        // have them overwrite each other's Cargo.toml.
        let one = generated_dir(Path::new("/work/topology/src/RingCode.omar"));
        let two = generated_dir(Path::new("/work/topology/src/RingLeader.omar"));

        assert_ne!(one, two);
        assert_eq!(one.parent(), two.parent());
    }

    #[test]
    fn rejects_compiled_json_as_a_user_program() {
        let directory = tempfile::tempdir().unwrap();
        let bytecode_path = directory.path().join("workflow.json");
        fs::write(&bytecode_path, serde_json::to_vec(&program()).unwrap()).unwrap();

        let error =
            load_program_with(&bytecode_path, Some(Path::new("missing-omarc"))).unwrap_err();

        assert!(error.to_string().contains("must use the .omar extension"));
    }

    #[cfg(unix)]
    #[test]
    fn compiles_omar_source_before_loading_it() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let source_path = directory.path().join("workflow.omar");
        fs::write(&source_path, serde_json::to_vec(&program()).unwrap()).unwrap();
        let compiler_path = directory.path().join("omarc");
        // omarc [options] <input> <output>: the files are the last two arguments.
        fs::write(
            &compiler_path,
            "#!/bin/sh\nshift $(($# - 2))\ncp \"$1\" \"$2\"\n",
        )
        .unwrap();
        let mut permissions = fs::metadata(&compiler_path).unwrap().permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(&compiler_path, permissions).unwrap();

        let loaded = load_program_with(&source_path, Some(&compiler_path)).unwrap();

        assert_eq!(loaded.team, "Demo");
    }

    #[test]
    fn external_schema_compiles_and_enforces_the_imported_enum() {
        let compiler = Path::new(env!("CARGO_MANIFEST_DIR")).join("lang/.lake/build/bin/omarc");
        if !compiler.exists() {
            eprintln!("skipping: {} has not been built", compiler.display());
            return;
        }
        let directory = tempfile::tempdir().unwrap();
        let schema = directory.path().join("decision.json");
        let source = directory.path().join("review.omar");
        fs::write(
            &schema,
            r#"{"type":"string","enum":["approved","needs_revision"]}"#,
        )
        .unwrap();
        fs::write(
            &source,
            r#"
            type Decision from "decision.json"
            team Review[reviewer : Codex] {
                input request : string
                output decision : Decision
                task reviewer(request) -> decision "Review $(request)"
            }
            main { review = Review() }
        "#,
        )
        .unwrap();
        let bytecode = load_program_with(&source, Some(&compiler)).unwrap();
        let plan = verify(&bytecode).unwrap();
        let ty = &plan.ports["review.decision"].ty;
        assert_eq!(ty, r#"string in ["approved","needs_revision"]"#);
        assert_eq!(
            plan.ports["review.decision"].declared.as_deref(),
            Some("Decision")
        );
        // The name survives to the plan, so the agent can be told it.
        assert_eq!(
            plan.types["Decision"],
            TypeState {
                ty: ty.clone(),
                title: None,
                description: None,
            }
        );
        validate_value(ty, &json!("approved")).unwrap();
        let error = validate_value(ty, &json!("approved with revisions"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("needs_revision"), "{error}");
        assert!(validate_value(ty, &json!({"decision":"approved"})).is_err());
        // The bytecode embeds constraints; deployed validation needs no file.
        fs::remove_file(&schema).unwrap();
        validate_value(ty, &json!("needs_revision")).unwrap();
        let error = load_program_with(&source, Some(&compiler))
            .unwrap_err()
            .to_string();
        assert!(error.contains("decision.json"), "{error}");
        fs::write(
            &schema,
            r#"{"type":"string","enum":["approved"],"format":"email"}"#,
        )
        .unwrap();
        let error = load_program_with(&source, Some(&compiler))
            .unwrap_err()
            .to_string();
        assert!(error.contains("unsupported JSON Schema keyword"), "{error}");
    }

    #[test]
    fn a_staged_program_imports_from_its_own_directory_only() {
        let compiler = Path::new(env!("CARGO_MANIFEST_DIR")).join("lang/.lake/build/bin/omarc");
        if !compiler.exists() {
            eprintln!("skipping: {} has not been built", compiler.display());
            return;
        }
        let outside = tempfile::tempdir().unwrap();
        let elsewhere = outside.path().join("decision.json");
        fs::write(
            &elsewhere,
            r#"{"type":"string","enum":["approved","needs_revision"]}"#,
        )
        .unwrap();
        let directory = outside.path().join("staged");
        fs::create_dir_all(directory.join("schemas")).unwrap();
        fs::copy(&elsewhere, directory.join("schemas/decision.json")).unwrap();
        let program = |import: &str| {
            format!(
                r#"
                type Decision from "{import}"
                team Review[reviewer : Codex] {{
                    input request : string
                    output decision : Decision
                    task reviewer(request) -> decision "Review $(request)"
                }}
                main {{ review = Review() }}
            "#
            )
        };
        let source = directory.join("review.omar");

        // A staged program reads only what came with it.
        for import in [
            elsewhere.display().to_string(),
            "../decision.json".to_string(),
            "schemas/../../decision.json".to_string(),
            "schemas\\decision.json".to_string(),
        ] {
            fs::write(&source, program(&import)).unwrap();
            let error = load_program_with(&source, Some(&compiler))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("inside the program's directory"),
                "{import} gave {error}"
            );
        }
        for import in ["schemas/decision.json", "./schemas/decision.json"] {
            fs::write(&source, program(import)).unwrap();
            load_program_with(&source, Some(&compiler)).unwrap();
        }
    }

    #[test]
    fn a_program_s_imports_are_read_from_beside_it_to_travel_with_it() {
        let directory = tempfile::tempdir().unwrap();
        fs::create_dir_all(directory.path().join("schemas")).unwrap();
        let decision = r#"{"type":"string","enum":["continue","stop"]}"#;
        let priority = r#"{"type":"string","enum":["high","low"]}"#;
        fs::write(directory.path().join("schemas/decision.json"), decision).unwrap();
        fs::write(directory.path().join("priority.json"), priority).unwrap();
        let program = directory.path().join("review.omar");
        let source = r#"
            // type Commented from "schemas/nowhere.json"
            type Decision from "./schemas/decision.json" // the route
            type   Priority   from   "priority.json"
            type Elsewhere from "/etc/hostname"
            type Above from "../decision.json"
            team Review[reviewer : Codex] {
                input request : string
                output decision : Decision
                task reviewer(request) -> decision "Review $(request)"
            }
            main { review = Review() }
        "#;

        assert_eq!(
            imports_of(source),
            vec![
                (
                    "Decision".to_string(),
                    "./schemas/decision.json".to_string()
                ),
                ("Priority".to_string(), "priority.json".to_string()),
                ("Elsewhere".to_string(), "/etc/hostname".to_string()),
                ("Above".to_string(), "../decision.json".to_string()),
            ]
        );
        // Imports outside the directory are left for the compiler to refuse.
        let files = imported_files(&program, source).unwrap();
        assert_eq!(
            files,
            BTreeMap::from([
                ("./schemas/decision.json".to_string(), decision.to_string()),
                ("priority.json".to_string(), priority.to_string()),
            ])
        );

        let error = imported_files(&program, r#"type Missing from "schemas/missing.json""#)
            .unwrap_err()
            .to_string();
        assert!(error.contains("'Missing'"), "{error}");
        assert!(error.contains("schemas/missing.json"), "{error}");
        assert!(error.contains("review.omar"), "{error}");

        for local in ["decision.json", "./a/b.json", "a/./b.json"] {
            assert!(is_local_import(local), "{local}");
        }
        for foreign in [
            "",
            "/etc/hostname",
            "../x.json",
            "a/../../x.json",
            "a\\b.json",
        ] {
            assert!(!is_local_import(foreign), "{foreign}");
        }
    }

    #[test]
    fn verifies_initial_topology() {
        let state = verify(&program()).unwrap();
        assert_eq!(state.agents.len(), 1);
        assert_eq!(state.ports.len(), 2);
        assert_eq!(state.reactions.len(), 1);
    }

    /// A plan with one named enum type and a body reaction that reads or
    /// writes a port of it.
    fn body_with_enum(kind: &str, triggers: &str, effects: &str) -> Bytecode {
        serde_json::from_str(&format!(
            r#"{{
              "version": 1,
              "team": "Desk",
              "instructions": [
                {{"op":"begin_plan","team":"Desk"}},
                {{"op":"define_type","name":"Decision",
                  "type":"string in [\"continue\",\"stop\"]",
                  "description":"Whether to go on"}},
                {{"op":"define_port","kind":"input","name":"token","type":"string"}},
                {{"op":"define_port","kind":"{kind}","name":"decision",
                  "type":"string in [\"continue\",\"stop\"]","declared":"Decision"}},
                {{"op":"define_port","kind":"output","name":"memo","type":"string"}},
                {{"op":"install_reaction","id":"reaction.0","agent":"",
                 "triggers":{triggers},"effects":{effects},
                 "contract":"","prompt":"","body":"memo = Some(String::new());"}},
                {{"op":"commit_plan"}}
              ]
            }}"#
        ))
        .unwrap()
    }

    #[test]
    fn a_body_may_read_an_enum_port_but_not_write_one() {
        let plan = verify(&body_with_enum("input", r#"["decision"]"#, r#"["memo"]"#)).unwrap();
        assert_eq!(
            plan.types["Decision"].ty,
            r#"string in ["continue","stop"]"#
        );
        assert_eq!(
            plan.types["Decision"].description.as_deref(),
            Some("Whether to go on")
        );
        assert!(crate::reaction::supports_type(
            r#"string in ["continue","stop"]"#
        ));

        let error = verify(&body_with_enum("output", r#"["token"]"#, r#"["decision"]"#))
            .unwrap_err()
            .to_string();
        assert!(error.contains("writes 'decision'"), "{error}");
        assert!(error.contains("does not enforce"), "{error}");
    }

    /// `w.ping` is physical; one reaction copies it to `w.seen`. `extra` adds
    /// instructions before the commit.
    fn physical_bytecode(extra: &str) -> Bytecode {
        serde_json::from_str(&format!(
            r#"{{
              "version": 5,
              "team": "W",
              "instructions": [
                {{"op":"begin_plan","team":"W"}},
                {{"op":"declare_instance","name":"w","parent":"","team":"W"}},
                {{"op":"define_port","instance":"w","kind":"action","name":"w.ping","type":"int","physical":true}},
                {{"op":"define_port","instance":"w","kind":"output","name":"w.seen","type":"int"}},
                {extra}
                {{"op":"install_reaction","instance":"w","id":"w.reaction.0","agent":"",
                  "triggers":["w.ping"],"effects":["w.seen"],
                  "contract":"w.seen ?","prompt":"","body":"unused"}},
                {{"op":"commit_plan"}}
              ]
            }}"#
        ))
        .unwrap()
    }

    /// Records each invocation's trigger values, in the order they ran.
    #[derive(Default)]
    struct Echo {
        seen: Mutex<Vec<BTreeMap<String, Value>>>,
    }
    impl ReactionExecutor for Echo {
        fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
            let ping = invocation.trigger_values.get("w.ping").cloned();
            self.seen.lock().unwrap().push(invocation.trigger_values);
            Ok(ping
                .into_iter()
                .map(|value| ("w.seen".to_string(), value))
                .collect())
        }
    }

    #[test]
    fn a_physical_event_is_tagged_at_arrival_and_never_before_a_started_tag() {
        let state = verify(&physical_bytecode("")).unwrap();
        let inbox = Inbox::default();
        assert_eq!(inbox.accept("w.ping", json!(1)), Err(Refusal::NotRunning));
        // A resumed run whose last completed tag is (10s, 0).
        let ten = 10_000_000_000;
        inbox.open(
            &state,
            Instant::now(),
            Duration::ZERO,
            Some(Tag {
                timestamp: ten,
                microstep: 0,
            }),
            &BTreeMap::new(),
        );
        assert_eq!(inbox.accept("w.ping", json!(1)), Ok((ten, 1)));
        assert_eq!(inbox.accept("w.ping", json!(2)), Ok((ten, 2)));
        assert_eq!(inbox.accept("w.seen", json!(3)), Err(Refusal::UnknownPort));
        assert!(matches!(
            inbox.accept("w.ping", json!("three")),
            Err(Refusal::Invalid(_))
        ));
        // Text is read by the port's type, as `--input` is.
        assert_eq!(inbox.accept_text("w.ping", "3"), Ok((ten, 3)));
        assert!(matches!(
            inbox.accept_text("w.ping", "three"),
            Err(Refusal::Invalid(_))
        ));
        // A checkpoint sees what was accepted, before the loop drained it.
        let queued = inbox.queued(&BTreeMap::new());
        assert_eq!(queued.len(), 3);
        assert_eq!(queued[2].events["w.ping"], json!(3));
        // Closed and opened again: no tag repeats.
        inbox.close();
        assert_eq!(inbox.accept("w.ping", json!(4)), Err(Refusal::NotRunning));
        inbox.open(
            &state,
            Instant::now(),
            Duration::ZERO,
            None,
            &BTreeMap::new(),
        );
        assert_eq!(inbox.accept("w.ping", json!(4)), Ok((ten, 4)));
        // Past those, an event takes its own arrival time.
        inbox.close();
        inbox.open(
            &state,
            Instant::now(),
            Duration::from_secs(20),
            None,
            &BTreeMap::new(),
        );
        let (timestamp, microstep) = inbox.accept("w.ping", json!(5)).unwrap();
        assert!(timestamp >= 20_000_000_000 && microstep == 0);
    }

    /// Events count from their arrival until their tag starts, wherever they
    /// wait, and those a checkpoint restored count but are never dropped.
    #[test]
    fn a_run_holds_a_bounded_number_and_size_of_events_it_has_not_run() {
        let state = verify(&physical_bytecode(
            r#"{"op":"define_port","instance":"w","kind":"action","name":"w.text","type":"string","physical":true},"#,
        ))
        .unwrap();
        let fill = |inbox: &Inbox, events: usize| {
            for n in 0..events {
                inbox.accept("w.ping", json!(n)).unwrap();
            }
        };
        let inbox = Inbox::default();
        inbox.begin(&state);
        fill(&inbox, MAX_HELD_EVENTS / 2);
        // In the loop's queue they still count.
        let mut queue = BTreeMap::new();
        inbox.drain(&mut queue);
        fill(&inbox, MAX_HELD_EVENTS - MAX_HELD_EVENTS / 2);
        assert_eq!(inbox.accept("w.ping", json!(0)), Err(Refusal::Full));
        assert_eq!(inbox.accept("w.text", json!("")), Err(Refusal::Full));
        // What a wrong request is told does not depend on room.
        assert!(matches!(
            inbox.accept("w.ping", json!("x")),
            Err(Refusal::Invalid(_))
        ));
        // One started: room for one.
        inbox.drain(&mut queue);
        let first = *queue.keys().next().unwrap();
        assert!(inbox.start(&mut queue, first));
        queue.remove(&first);
        fill(&inbox, 1);
        assert_eq!(inbox.accept("w.ping", json!(0)), Err(Refusal::Full));

        // By size: whatever fits in the rest, and no more.
        let inbox = Inbox::default();
        inbox.begin(&state);
        let half = json!("x".repeat(MAX_HELD_BYTES / 2));
        inbox.accept("w.text", half.clone()).unwrap();
        assert_eq!(inbox.accept("w.text", half), Err(Refusal::Full));
        fill(&inbox, 1);

        // Resumed with more than the limit: all kept, no more taken until
        // enough of them ran.
        let mut queue: BTreeMap<_, _> = (0..MAX_HELD_EVENTS + 1)
            .map(|n| {
                let tag = Tag {
                    timestamp: n as u64,
                    microstep: 0,
                };
                (tag, BTreeMap::from([("w.ping".to_string(), json!(n))]))
            })
            .collect();
        let inbox = Inbox::default();
        inbox.open(&state, Instant::now(), Duration::ZERO, None, &queue);
        for left in [MAX_HELD_EVENTS + 1, MAX_HELD_EVENTS] {
            assert_eq!(inbox.queued(&queue).len(), left);
            assert_eq!(inbox.accept("w.ping", json!(0)), Err(Refusal::Full));
            let next = *queue.keys().next().unwrap();
            assert!(inbox.start(&mut queue, next));
            queue.remove(&next);
        }
        fill(&inbox, 1);
    }

    /// A stop acknowledged before the loop starts, while a run starts or
    /// resumes: it accepts nothing, runs nothing and ends as stopped, though
    /// the request is gone (a starting run clears it).
    #[test]
    fn a_run_stopped_before_its_loop_starts_never_accepts_an_event() {
        let state = verify(&physical_bytecode("")).unwrap();
        let resumed = LoopStart::Resume(ExecutionState {
            version: checkpoint::FORMAT,
            completed_tag: Some((5, 0)),
            queue: vec![QueuedTag {
                timestamp: 6,
                microstep: 0,
                events: BTreeMap::from([("w.ping".into(), json!(1))]),
            }],
            outputs: BTreeMap::new(),
            state_vars: BTreeMap::new(),
            elapsed_ns: 5,
        });
        for start in [LoopStart::Fresh(BTreeMap::new()), resumed] {
            let dir = tempfile::tempdir().unwrap();
            let inbox = Inbox::default();
            inbox.stop();
            inbox.begin(&state);
            assert_eq!(inbox.accept("w.ping", json!(1)), Err(Refusal::NotRunning));
            let echo = Echo::default();
            let end = run_event_loop_with_inbox(
                &state,
                start,
                &echo,
                &NoopTopologyObserver,
                Pace::RealTime,
                Some(dir.path()),
                None,
                Some(&inbox),
            );
            assert!(matches!(end.unwrap(), LoopEnd::Stopped(_)));
            assert!(echo.seen.lock().unwrap().is_empty());
        }
    }

    /// `request_stop()` ends a run with a physical action: what is queued never
    /// happens, and nothing more is accepted.
    #[test]
    fn a_requested_stop_ends_a_run_with_a_physical_action() {
        type Accepted = std::result::Result<(u64, u64), Refusal>;
        struct Stops<'a>(&'a Inbox, Mutex<Vec<Accepted>>);
        impl ReactionExecutor for Stops<'_> {
            fn invoke(&self, _: InvocationSpec) -> Result<BTreeMap<String, Value>> {
                let during = self.0.accept("w.ping", json!(2));
                self.1.lock().unwrap().push(during);
                Ok(BTreeMap::from([(
                    crate::reaction::STOP.to_string(),
                    Value::Null,
                )]))
            }
        }
        // A `shutdown` reaction, so the run passes through one more tag, which
        // the event accepted above would otherwise share.
        let mut bytecode = physical_bytecode(
            r#"{"op":"declare_timer","instance":"w","name":"w.shutdown","offset":0,"period":0,"shutdown":true},"#,
        );
        for instruction in &mut bytecode.instructions {
            if let Instruction::InstallReaction { triggers, .. } = instruction {
                triggers.push("w.shutdown".into());
            }
        }
        let state = verify(&bytecode).unwrap();
        let inbox = Inbox::default();
        let stops = Stops(&inbox, Mutex::default());
        thread::scope(|scope| {
            let run = scope.spawn(|| {
                run_event_loop_with_inbox(
                    &state,
                    LoopStart::Fresh(BTreeMap::new()),
                    &stops,
                    &NoopTopologyObserver,
                    Pace::RealTime,
                    None,
                    None,
                    Some(&inbox),
                )
            });
            while inbox.accept("w.ping", json!(1)) == Err(Refusal::NotRunning) {
                assert!(!run.is_finished(), "the run ended before accepting");
                thread::sleep(Duration::from_millis(5));
            }
            assert!(matches!(
                run.join().unwrap().unwrap(),
                LoopEnd::Completed(_)
            ));
        });
        // The tag that stopped the run, then `shutdown`, already closed.
        let during = stops.1.into_inner().unwrap();
        assert_eq!(during.len(), 2, "{during:?}");
        assert!(during[0].is_ok() && during[1] == Err(Refusal::NotRunning));
    }

    /// Lingua Franca's rule: tag = arrival + min delay, whatever is pending on
    /// other actions. A delayed event must not push an undelayed one after it.
    #[test]
    fn a_pending_event_on_a_delayed_action_does_not_hold_back_another_action() {
        let state = verify(&physical_bytecode(
            r#"{"op":"define_port","instance":"w","kind":"action","name":"w.slow","type":"int","physical":true,"delay":5000000000},"#,
        ))
        .unwrap();
        let five = 5_000_000_000;
        let inbox = Inbox::default();
        inbox.open(
            &state,
            Instant::now(),
            Duration::ZERO,
            None,
            &BTreeMap::new(),
        );
        let slow = inbox.accept("w.slow", json!(1)).unwrap();
        assert!(slow.0 >= five && slow.1 == 0, "{slow:?}");
        let quick = inbox.accept("w.ping", json!(2)).unwrap();
        assert!(
            quick.0 < five && quick.1 == 0,
            "{quick:?} waited for {slow:?}"
        );
        // On one action, events keep their order.
        assert!(inbox.accept("w.slow", json!(3)).unwrap() > slow);

        // Resumed from a checkpoint with a slow event still queued: only the
        // next slow event is held after it, and none repeats its tag.
        let mut queue = BTreeMap::new();
        inbox.drain(&mut queue);
        let resumed = Inbox::default();
        let last = *queue.keys().last().unwrap();
        let slower = Tag {
            timestamp: last.timestamp + five,
            microstep: 0,
        };
        let events = queue.remove(&last).unwrap();
        queue.insert(slower, events);
        resumed.open(&state, Instant::now(), Duration::ZERO, None, &queue);
        assert!(resumed.accept("w.ping", json!(4)).unwrap().0 < five);
        assert_eq!(
            resumed.accept("w.slow", json!(5)),
            Ok((slower.timestamp, 1))
        );
        // Nothing lands on or before a tag already started.
        let mut queue = BTreeMap::from([(slower, BTreeMap::from([("w.x".into(), json!(0))]))]);
        let started = Inbox::default();
        started.open(&state, Instant::now(), Duration::ZERO, None, &queue);
        assert!(started.start(&mut queue, slower));
        assert_eq!(
            started.accept("w.ping", json!(6)),
            Ok((slower.timestamp, 1))
        );
        assert_eq!(
            started.accept("w.slow", json!(7)),
            Ok((slower.timestamp, 1))
        );
    }

    #[test]
    fn a_run_with_a_physical_action_handles_events_in_order_and_waits_until_stopped() {
        let state = verify(&physical_bytecode("")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let inbox = Arc::new(Inbox::default());
        let echo = Echo::default();
        thread::scope(|scope| {
            let run = scope.spawn(|| {
                run_event_loop_with_inbox(
                    &state,
                    LoopStart::Fresh(BTreeMap::new()),
                    &echo,
                    &NoopTopologyObserver,
                    Pace::RealTime,
                    Some(dir.path()),
                    None,
                    Some(&inbox),
                )
            });
            // The loop opens the inbox once its clock starts.
            let first = loop {
                match inbox.accept("w.ping", json!(1)) {
                    Err(Refusal::NotRunning) if !run.is_finished() => {
                        thread::sleep(Duration::from_millis(5))
                    }
                    accepted => break accepted.expect("the run accepts events"),
                }
            };
            let second = inbox.accept("w.ping", json!(2)).unwrap();
            let third = inbox.accept("w.ping", json!(3)).unwrap();
            assert!(
                first < second && second < third,
                "{first:?} {second:?} {third:?}"
            );
            let deadline = Instant::now() + Duration::from_secs(5);
            while echo.seen.lock().unwrap().len() < 3 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            // An empty queue is not the end: the run waits for the outside.
            thread::sleep(Duration::from_millis(400));
            assert!(
                !run.is_finished(),
                "a run with a physical action ended on its own"
            );
            let pings: Vec<_> = echo
                .seen
                .lock()
                .unwrap()
                .iter()
                .map(|values| values["w.ping"].clone())
                .collect();
            assert_eq!(pings, [json!(1), json!(2), json!(3)]);
            deploy::request(dir.path(), ControlOp::Stop).unwrap();
            let LoopEnd::Stopped(settled) = run.join().unwrap().unwrap() else {
                panic!("a stop ends the run as stopped");
            };
            assert_eq!(settled.outputs["w.seen"], json!(3));
        });
        assert_eq!(inbox.accept("w.ping", json!(4)), Err(Refusal::NotRunning));
    }

    #[test]
    fn an_event_arriving_before_an_awaited_tag_runs_first() {
        // A one-shot timer at one second also triggers the reaction; an event
        // accepted at once is due long before it, so it runs first.
        let mut bytecode = physical_bytecode(
            r#"{"op":"declare_timer","instance":"w","name":"w.tick","offset":1000000000,"period":0},"#,
        );
        for instruction in &mut bytecode.instructions {
            if let Instruction::InstallReaction { triggers, .. } = instruction {
                triggers.push("w.tick".into());
            }
        }
        let state = verify(&bytecode).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let inbox = Arc::new(Inbox::default());
        let echo = Echo::default();
        thread::scope(|scope| {
            let run = scope.spawn(|| {
                run_event_loop_with_inbox(
                    &state,
                    LoopStart::Fresh(BTreeMap::new()),
                    &echo,
                    &NoopTopologyObserver,
                    Pace::RealTime,
                    Some(dir.path()),
                    None,
                    Some(&inbox),
                )
            });
            while inbox.accept("w.ping", json!(7)) == Err(Refusal::NotRunning) {
                assert!(!run.is_finished(), "the run ended before accepting");
                thread::sleep(Duration::from_millis(5));
            }
            let deadline = Instant::now() + Duration::from_secs(5);
            while echo.seen.lock().unwrap().len() < 2 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            deploy::request(dir.path(), ControlOp::Stop).unwrap();
            run.join().unwrap().unwrap();
        });
        let seen = echo.seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[0].get("w.ping"), Some(&json!(7)));
        assert!(seen[1].contains_key("w.tick"));
    }

    #[test]
    fn only_the_outside_writes_a_physical_action() {
        let written = physical_bytecode(
            r#"{"op":"install_reaction","instance":"w","id":"w.reaction.1","agent":"",
                "triggers":["w.ping"],"effects":["w.ping"],"contract":"w.ping ?","prompt":"","body":"unused"},"#,
        );
        let error = verify(&written).unwrap_err().to_string();
        assert!(error.contains("a reaction cannot write it"), "{error}");
        let connected =
            physical_bytecode(r#"{"op":"connect_ports","source":"w.seen","target":"w.ping"},"#);
        let error = verify(&connected).unwrap_err().to_string();
        assert!(error.contains("a connection cannot write it"), "{error}");
        let input = physical_bytecode(
            r#"{"op":"define_port","instance":"w","kind":"input","name":"w.other","type":"int","physical":true},"#,
        );
        let error = verify(&input).unwrap_err().to_string();
        assert!(
            error.contains("is physical but is not an action"),
            "{error}"
        );
    }

    /// The runtime resolves a source before the run starts, as it does an
    /// agent's backend, and keeps webhook tokens from agents.
    #[test]
    fn a_physical_actions_sources_are_resolved_and_a_webhook_token_is_not_an_agents() {
        let program = |ty: &str, name: &str, arg: &str| {
            verify(&physical_bytecode(&format!(
                r#"{{"op":"define_port","instance":"w","kind":"action","name":"w.go","type":"{ty}",
                    "physical":true,"title":"Go","sources":[{{"name":"{name}","args":["{arg}"]}}]}},"#
            )))
        };
        let state = program("string", "GITHUB", "Omar-OS/omar").unwrap();
        let hooks: Vec<_> = state.ports["w.go"].hooks().collect();
        assert_eq!(hooks, [Hook::GitHub("omar-os/omar".into())]);
        assert_eq!(state.ports["w.go"].title.as_deref(), Some("Go"));
        for (ty, name, arg, said) in [
            (
                "string",
                "GitLab",
                "a/b",
                "the sources are Webhook(\"NAME\")",
            ),
            ("string", "GitHub", "omar", "write it OWNER/REPO"),
            (
                "string",
                "Webhook",
                "github/a/b",
                "use GitHub(\"OWNER/REPO\")",
            ),
            ("int", "GitHub", "omar-os/omar", "arrives as JSON text"),
        ] {
            let error = format!("{:#}", program(ty, name, arg).unwrap_err());
            assert!(error.contains("physical action 'w.go'"), "{error}");
            assert!(error.contains(said), "{error}");
        }
        let error = verify(&physical_bytecode(
            r#"{"op":"spawn_agent","instance":"w","name":"w.a","backend":"claude",
                "env":[{"name":"T","vault":"webhooks/review-button"}]},"#,
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains("OMAR's own (webhooks/*)"), "{error}");
    }

    #[test]
    fn a_port_takes_one_incoming_connection() {
        let mut program = body_with_enum("input", r#"["decision"]"#, r#"["memo"]"#);
        for (at, extra) in [
            r#"{"op":"define_port","kind":"input","name":"other","type":"string"}"#,
            r#"{"op":"connect_ports","source":"token","target":"memo"}"#,
            r#"{"op":"connect_ports","source":"other","target":"memo"}"#,
        ]
        .into_iter()
        .enumerate()
        {
            program
                .instructions
                .insert(6 + at, serde_json::from_str(extra).unwrap());
        }
        let error = verify(&program).unwrap_err().to_string();
        assert!(
            error.contains("port 'memo' already has an incoming connection from 'token'"),
            "{error}"
        );
    }

    #[test]
    fn rejects_a_duplicate_or_malformed_named_type() {
        for (extra, expected) in [
            (
                r#"{"op":"define_type","name":"Decision","type":"string"}"#,
                "duplicate type",
            ),
            (
                r#"{"op":"define_type","name":"Broken","type":"string in [oops"}"#,
                "invalid string refinement",
            ),
            (
                r#"{"op":"define_type","name":"Blank","type":" "}"#,
                "empty definition",
            ),
        ] {
            let mut program = body_with_enum("input", r#"["decision"]"#, r#"["memo"]"#);
            program
                .instructions
                .insert(2, serde_json::from_str(extra).unwrap());
            let error = verify(&program).unwrap_err().to_string();
            assert!(error.contains(expected), "{extra} gave {error}");
        }
    }

    #[test]
    fn a_declared_spelling_has_to_be_the_type() {
        for (declared, expected) in [
            ("Verdict", "declared as 'Verdict'"),
            ("list<Decision>", "declared as 'list<Decision>'"),
            ("string", "declared as 'string'"),
        ] {
            let mut program = body_with_enum("input", r#"["decision"]"#, r#"["memo"]"#);
            let Instruction::DefinePort {
                declared: spelled, ..
            } = &mut program.instructions[3]
            else {
                panic!("fixture moved");
            };
            *spelled = Some(declared.to_string());
            let error = verify(&program).unwrap_err().to_string();
            assert!(error.contains(expected), "{declared} gave {error}");
        }
    }

    #[test]
    fn two_imports_of_the_same_values_keep_their_own_names() {
        // `A` and `B` expand to one refinement. The agent is told the one the
        // program wrote on the port, not whichever sorts last.
        let bytecode: Bytecode = serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Desk",
              "instructions": [
                {"op":"begin_plan","team":"Desk"},
                {"op":"define_type","name":"A","type":"string in [\"x\",\"y\"]","description":"the first"},
                {"op":"define_type","name":"B","type":"string in [\"x\",\"y\"]","description":"the second"},
                {"op":"spawn_agent","name":"clerk","backend":"Codex"},
                {"op":"define_port","kind":"input","name":"topic","type":"string"},
                {"op":"define_port","kind":"output","name":"out",
                 "type":"string in [\"x\",\"y\"]","declared":"B"},
                {"op":"install_reaction","id":"reaction.0","agent":"clerk",
                 "triggers":["topic"],"effects":["out"],"contract":"out","prompt":"p"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap();
        let plan = verify(&bytecode).unwrap();
        let reaction = plan.reactions.get_key_value("reaction.0").unwrap();
        let spec = invocation_spec(
            &plan,
            reaction,
            &BTreeMap::from([("topic".to_string(), json!("t"))]),
            &BTreeMap::new(),
            Tag::default(),
        )
        .unwrap();
        assert_eq!(spec.effect_names["out"], "B");
        assert_eq!(spec.types.keys().collect::<Vec<_>>(), vec!["B"]);
        let message = invocation_message(&spec, "p", false).unwrap();
        assert!(message.contains(r#"effects: {"out":"B"}"#), "{message}");
        assert!(
            message.contains("Type B is one of \"x\", \"y\". the second."),
            "{message}"
        );
        assert!(!message.contains("the first"), "{message}");
    }

    #[test]
    fn an_agent_is_told_the_type_name_and_what_the_schema_said() {
        let decision = TypeState {
            ty: r#"string in ["continue","stop"]"#.into(),
            title: Some("Review decision".into()),
            description: Some("Whether the request may go on".into()),
        };
        let spec = InvocationSpec {
            id: 1,
            reaction_id: "reaction.0".into(),
            agent: "clerk".into(),
            trigger_values: BTreeMap::from([("topic".to_string(), json!("hi"))]),
            allowed_effects: BTreeMap::from([
                ("out".to_string(), decision.ty.clone()),
                ("all".to_string(), format!("list<{}>", decision.ty)),
                ("memo".to_string(), "string".to_string()),
            ]),
            effect_names: BTreeMap::from([
                ("out".to_string(), "Decision".to_string()),
                ("all".to_string(), "list<Decision>".to_string()),
                ("memo".to_string(), "string".to_string()),
            ]),
            types: BTreeMap::from([("Decision".to_string(), decision.clone())]),
            state_values: BTreeMap::new(),
            state_types: BTreeMap::new(),
            contexts: BTreeMap::new(),
            context_names: BTreeSet::new(),
            contract: "out".into(),
            prompt: "Decide.".into(),
            within: None,
            deadline_handler: Default::default(),
            expired: None,
            check: None,
            workspace: None,
            tag: Tag::default(),
        };
        let message = invocation_message(&spec, "Decide.", false).unwrap();
        let header: Vec<&str> = message
            .lines()
            .take_while(|line| !line.is_empty())
            .collect();
        assert_eq!(header[0], "OMAR INVOCATION");
        assert!(header.contains(&"task_id: 1"), "{message}");
        assert!(
            header
                .contains(&r#"effects: {"all":"list<Decision>","memo":"string","out":"Decision"}"#),
            "{message}"
        );
        assert!(
            header.contains(&r#"types: {"Decision":{"type":"string in [\"continue\",\"stop\"]","title":"Review decision","description":"Whether the request may go on"}}"#),
            "{message}"
        );
        assert!(header.contains(&"contract: out"), "{message}");
        // The prose the agent reads comes after the header, before the prompt.
        let body = &message[message.find("\n\n").unwrap() + 2..];
        assert!(
            body.starts_with(
                "Type Decision is one of \"continue\", \"stop\". Title: Review decision. Whether the request may go on.\n\nDecide."
            ),
            "{body}"
        );

        // Only the types the effects use are mentioned, and a program with
        // none reads as it always did.
        let plain = InvocationSpec {
            types: BTreeMap::new(),
            allowed_effects: BTreeMap::from([("memo".to_string(), "string".to_string())]),
            effect_names: BTreeMap::from([("memo".to_string(), "string".to_string())]),
            ..spec
        };
        let message = invocation_message(&plain, "Decide.", false).unwrap();
        assert!(!message.contains("types:"), "{message}");
        assert!(
            message.contains(
                "effects: {\"memo\":\"string\"}\ncontract: out\n\nDecide.\n\nCall omar_complete exactly once, with the effects you choose: omar_complete(task_id, effects: {\"port\": value})."
            ),
            "{message}"
        );
    }

    #[test]
    fn only_types_the_effects_use_are_offered() {
        let plan = verify(&body_with_enum("output", r#"["token"]"#, r#"["memo"]"#)).unwrap();
        let reaction = plan.reactions.get_key_value("reaction.0").unwrap();
        let spec = invocation_spec(
            &plan,
            reaction,
            &BTreeMap::from([("token".to_string(), json!("t"))]),
            &BTreeMap::new(),
            Tag::default(),
        )
        .unwrap();
        assert!(spec.types.is_empty(), "{:?}", spec.types);
    }

    #[test]
    fn rejects_a_port_whose_refinement_does_not_parse() {
        // `omarc` cannot emit either of these. Hand-written bytecode can, and
        // the port is what is wrong -- not the first value written to it.
        for (ty, expected) in [
            (r#"string in [oops"#, "invalid string refinement"),
            (r#"string in [1,2]"#, "invalid string refinement"),
            (r#"string in []"#, "admits no value"),
            // `validate_value` looks inside these, so `verify` must too.
            (r#"list<string in [oops>"#, "invalid string refinement"),
            (r#"list<string in [oops"#, "invalid type"),
            (r#"option<string in ["a"]"#, "invalid type"),
            (r#"list<>"#, "invalid type"),
            (r#"option<>"#, "invalid type"),
            // One `>` too many leaves `string>`, which is not a type.
            (r#"list<string>>"#, "invalid type"),
            (r#"option<int>>"#, "invalid type"),
            (r#"list<option<int>>>"#, "invalid type"),
            (r#"list<strin>"#, "invalid type"),
            (r#"text"#, "invalid type"),
            (r#"string in ["a","a"]"#, "duplicate enum value"),
            (r#"list<string in ["a","b","a"]>"#, "duplicate enum value"),
            (r#"list<option<string in [oops>"#, "invalid type"),
            (r#"option<string in []>"#, "admits no value"),
            (
                r#"list<option<string in [1,2]>>"#,
                "invalid string refinement",
            ),
        ] {
            let mut program = program();
            program.instructions[2] = serde_json::from_str(&format!(
                r#"{{"op":"define_port","kind":"input","name":"request","type":{}}}"#,
                serde_json::to_string(ty).unwrap()
            ))
            .unwrap();
            let error = verify(&program).unwrap_err().to_string();
            assert!(error.contains(expected), "{ty} gave {error}");
        }
    }

    #[test]
    fn rejects_incomplete_topology() {
        let mut program = program();
        program.instructions.pop();
        assert!(verify(&program).is_err());
    }

    #[test]
    fn a_refined_string_admits_only_what_it_lists() {
        let ty = "string in [\"continue\",\"stop\"]";
        validate_value(ty, &json!("continue")).unwrap();
        validate_value(ty, &json!("stop")).unwrap();

        // The failure the refinement exists for: a value that is a perfectly
        // good string and not one of the answers the port accepts.
        let rejected = validate_value(ty, &json!("this is a terminal record, not a forward"))
            .unwrap_err()
            .to_string();
        assert!(rejected.contains("\"continue\""), "{rejected}");
        assert!(rejected.contains("\"stop\""), "{rejected}");

        assert!(validate_value(ty, &json!(1)).is_err());
        validate_value("list<string in [\"a\",\"b\"]>", &json!(["a", "b"])).unwrap();
        assert!(validate_value("list<string in [\"a\",\"b\"]>", &json!(["c"])).is_err());
    }

    #[test]
    fn enum_cli_inputs_are_bare_text_and_still_validate_membership() {
        let ty = r#"string in ["continue","stop"]"#;
        let value = parse_input_value(ty, "continue").unwrap();
        assert_eq!(value, json!("continue"));
        validate_value(ty, &value).unwrap();
        for raw in ["unknown", r#""continue""#] {
            let value = parse_input_value(ty, raw).unwrap();
            assert_eq!(value, json!(raw));
            assert!(validate_value(ty, &value).is_err());
        }
        let nested = "list<string in [\"continue\",\"stop\"]>";
        let value = parse_input_value(nested, r#"["continue","stop"]"#).unwrap();
        validate_value(nested, &value).unwrap();
        assert!(parse_input_value(nested, "continue").is_err());
    }

    #[test]
    fn a_refinement_reports_awkward_values_readably() {
        // An admitted value may contain a quote or a newline, and the agent
        // reads the rejection, so the options are quoted by serde.
        let ty = r#"string in ["say \"hi\"","two\nlines"]"#;
        validate_value(ty, &json!("say \"hi\"")).unwrap();
        let rejected = validate_value(ty, &json!("no")).unwrap_err().to_string();
        assert!(rejected.contains(r#""say \"hi\"""#), "{rejected}");
        assert!(rejected.contains(r#""two\nlines""#), "{rejected}");

        // `omarc` rejects an empty refinement; hand-written bytecode can still
        // carry one, and it is the port that is wrong, not the value.
        let empty = validate_value("string in []", &json!("anything"))
            .unwrap_err()
            .to_string();
        assert!(empty.contains("admits no value"), "{empty}");
    }

    #[test]
    fn validates_nested_list_and_option_values_recursively() {
        validate_value("list<option<int>>", &json!([1, null, 2])).unwrap();
        validate_value("option<list<bool>>", &Value::Null).unwrap();
        validate_value("option<list<bool>>", &json!([true, false])).unwrap();

        assert!(validate_value("list<option<int>>", &json!([1, "two"])).is_err());
        assert!(validate_value("option<int>", &json!("one")).is_err());
        assert!(validate_value("list<int>", &json!("not a list")).is_err());
    }

    #[test]
    fn effect_contract_rejects_writes_to_unmentioned_ports() {
        let writes = BTreeMap::from([
            ("declared".to_string(), json!(true)),
            ("omitted".to_string(), json!(true)),
        ]);
        let error = validate_contract("declared", &writes).unwrap_err();
        assert!(error
            .to_string()
            .contains("effect 'omitted' is not permitted"));
    }

    #[test]
    fn atomic_json_write_replaces_complete_document() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.json");
        write_json_atomic(&path, &json!({"revision": 1})).unwrap();
        write_json_atomic(&path, &json!({"revision": 2, "ready": true})).unwrap();

        let stored: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(stored, json!({"revision": 2, "ready": true}));
    }

    struct HrExecutor {
        calls: Mutex<Vec<String>>,
    }

    impl ReactionExecutor for HrExecutor {
        fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
            self.calls
                .lock()
                .unwrap()
                .push(invocation.reaction_id.clone());
            let writes = match invocation.reaction_id.as_str() {
                "reaction.0" => {
                    BTreeMap::from([("triage".to_string(), json!("strong systems candidate"))])
                }
                "reaction.1" => {
                    assert_eq!(
                        invocation.trigger_values.get("triage"),
                        Some(&json!("strong systems candidate"))
                    );
                    BTreeMap::from([("opinion1".to_string(), json!("strong engineer"))])
                }
                "reaction.2" => {
                    assert_eq!(
                        invocation.trigger_values.get("triage"),
                        Some(&json!("strong systems candidate"))
                    );
                    BTreeMap::from([("opinion2".to_string(), json!("good judgment"))])
                }
                "reaction.3" => {
                    assert_eq!(
                        invocation.trigger_values.get("opinion1"),
                        Some(&json!("strong engineer"))
                    );
                    assert_eq!(
                        invocation.trigger_values.get("opinion2"),
                        Some(&json!("good judgment"))
                    );
                    BTreeMap::from([("hired".to_string(), json!(true))])
                }
                other => panic!("unexpected reaction {other}"),
            };
            validate_contract(&invocation.contract, &writes)?;
            Ok(writes)
        }
    }

    fn hr_state() -> VmState {
        let mut state = VmState {
            version: 1,
            team: "HR".into(),
            state_vars: BTreeMap::new(),
            params: BTreeMap::new(),
            types: BTreeMap::new(),
            instances: BTreeMap::new(),
            timers: BTreeMap::new(),
            agents: BTreeMap::from([
                (
                    "manager".into(),
                    AgentState {
                        backend: "claude".into(),
                        instance: String::new(),
                        lifetime: None,
                        model: None,
                        env: Vec::new(),
                    },
                ),
                (
                    "reviewer1".into(),
                    AgentState {
                        backend: "codex".into(),
                        instance: String::new(),
                        lifetime: None,
                        model: None,
                        env: Vec::new(),
                    },
                ),
                (
                    "reviewer2".into(),
                    AgentState {
                        backend: "opencode".into(),
                        instance: String::new(),
                        lifetime: None,
                        model: None,
                        env: Vec::new(),
                    },
                ),
            ]),
            ports: BTreeMap::new(),
            connections: Vec::new(),
            reactions: BTreeMap::new(),
        };
        for (name, kind, ty) in [
            ("resume", PortKind::Input, "path"),
            ("hired", PortKind::Output, "bool"),
            ("triage", PortKind::Action, "string"),
            ("opinion1", PortKind::Action, "string"),
            ("opinion2", PortKind::Action, "string"),
            ("log", PortKind::Action, "string"),
        ] {
            state.ports.insert(
                name.into(),
                PortState {
                    kind,
                    ty: ty.into(),
                    declared: None,
                    delay: None,
                    instance: String::new(),
                    physical: false,
                    sources: Vec::new(),
                    title: None,
                },
            );
        }
        for (order, id, agent, triggers, effects, contract) in [
            (
                0,
                "reaction.0",
                "manager",
                vec!["resume"],
                vec!["triage", "hired", "log"],
                "( triage | hired = false ) , log ?",
            ),
            (
                1,
                "reaction.1",
                "reviewer1",
                vec!["triage"],
                vec!["opinion1"],
                "opinion1",
            ),
            (
                2,
                "reaction.2",
                "reviewer2",
                vec!["triage"],
                vec!["opinion2"],
                "opinion2",
            ),
            (
                3,
                "reaction.3",
                "manager",
                vec!["opinion1", "opinion2"],
                vec!["hired"],
                "hired",
            ),
        ] {
            state.reactions.insert(
                id.into(),
                ReactionState {
                    order,
                    instance: String::new(),
                    agent: agent.into(),
                    triggers: triggers.into_iter().map(str::to_string).collect(),
                    effects: effects.into_iter().map(str::to_string).collect(),
                    contract: contract.into(),
                    prompt: "prompt".into(),
                    title: None,
                    description: None,
                    body: None,
                    within: None,
                    deadline_handler: Default::default(),
                    check: None,
                },
            );
        }
        state
    }

    #[test]
    fn runs_hr_dataflow_to_completion() {
        let executor = HrExecutor {
            calls: Mutex::new(Vec::new()),
        };
        let outputs = run_event_loop(
            &hr_state(),
            BTreeMap::from([("resume".into(), json!("/tmp/resume.txt"))]),
            &executor,
        )
        .unwrap();
        assert_eq!(outputs, BTreeMap::from([("hired".into(), json!(true))]));

        let calls = executor.calls.lock().unwrap();
        assert_eq!(calls.first().map(String::as_str), Some("reaction.0"));
        assert_eq!(calls.last().map(String::as_str), Some("reaction.3"));
        assert!(calls[1..3].contains(&"reaction.1".to_string()));
        assert!(calls[1..3].contains(&"reaction.2".to_string()));
    }

    #[test]
    fn superdense_tags_advance_microstep_or_timestamp() {
        let tag = Tag {
            timestamp: 10,
            microstep: 7,
        };
        assert_eq!(
            tag.advance(Delay::after(0)).unwrap(),
            Tag {
                timestamp: 10,
                microstep: 8
            }
        );
        // A plain connection costs nothing, so it stays on the tag it started
        // on -- which is what lets a value be read by the rest of that tag.
        assert_eq!(tag.advance(Delay::INSTANT).unwrap(), tag);
        assert_eq!(
            tag.advance(Delay::after(2)).unwrap(),
            Tag {
                timestamp: 12,
                microstep: 0
            }
        );
    }

    /// A ring node: forward the token until it reaches the limit, then stop.
    /// Effects are qualified by instance, so this also proves the runtime
    /// carries qualified names through invocation and contract checking.
    struct RingExecutor {
        limit: i64,
        hops: Mutex<Vec<String>>,
    }

    impl ReactionExecutor for RingExecutor {
        fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
            self.hops
                .lock()
                .unwrap()
                .push(invocation.reaction_id.clone());
            let node = invocation
                .reaction_id
                .split('.')
                .next()
                .expect("reaction ids are qualified");
            let token = invocation
                .trigger_values
                .get(&format!("{node}.token"))
                .and_then(Value::as_i64)
                .expect("the token arrives under its qualified name");
            let writes = if token < self.limit {
                BTreeMap::from([(format!("{node}.out"), json!(token + 1))])
            } else {
                BTreeMap::from([(format!("{node}.done"), json!(token))])
            };
            validate_contract(&invocation.contract, &writes)?;
            Ok(writes)
        }
    }

    fn ring_bytecode() -> Bytecode {
        // As `omarc` elaborates tests/topology/src/Ring.omar: one team, three
        // instances, wired head to tail.
        serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Ring",
              "instructions": [
                {"op":"begin_plan","team":"Ring"},
                {"op":"spawn_agent","name":"n1.agent","backend":"Codex"},
                {"op":"spawn_agent","name":"n2.agent","backend":"Codex"},
                {"op":"spawn_agent","name":"n3.agent","backend":"Codex"},
                {"op":"define_port","kind":"input","name":"n1.token","type":"int"},
                {"op":"define_port","kind":"output","name":"n1.out","type":"int"},
                {"op":"define_port","kind":"output","name":"n1.done","type":"int"},
                {"op":"define_port","kind":"input","name":"n2.token","type":"int"},
                {"op":"define_port","kind":"output","name":"n2.out","type":"int"},
                {"op":"define_port","kind":"output","name":"n2.done","type":"int"},
                {"op":"define_port","kind":"input","name":"n3.token","type":"int"},
                {"op":"define_port","kind":"output","name":"n3.out","type":"int"},
                {"op":"define_port","kind":"output","name":"n3.done","type":"int"},
                {"op":"connect_ports","source":"n1.out","target":"n2.token","delay":0},
                {"op":"connect_ports","source":"n2.out","target":"n3.token","delay":0},
                {"op":"connect_ports","source":"n3.out","target":"n1.token","delay":0},
                {"op":"install_reaction","id":"n1.reaction.0","agent":"n1.agent","triggers":["n1.token"],"effects":["n1.out","n1.done"],"contract":"( n1.out | n1.done )","prompt":"ring"},
                {"op":"install_reaction","id":"n2.reaction.0","agent":"n2.agent","triggers":["n2.token"],"effects":["n2.out","n2.done"],"contract":"( n2.out | n2.done )","prompt":"ring"},
                {"op":"install_reaction","id":"n3.reaction.0","agent":"n3.agent","triggers":["n3.token"],"effects":["n3.out","n3.done"],"contract":"( n3.out | n3.done )","prompt":"ring"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn a_ring_of_instances_passes_a_token_until_a_node_stops_forwarding() {
        let state = verify(&ring_bytecode()).unwrap();
        let executor = RingExecutor {
            limit: 6,
            hops: Mutex::new(Vec::new()),
        };

        let outputs = run_event_loop(
            &state,
            BTreeMap::from([("n1.token".into(), json!(0))]),
            &executor,
        )
        .unwrap();

        // Three laps: each hop is a connection with no delay, which lands on
        // the next microstep, so the loop makes progress instead of deadlocking.
        let hops = executor.hops.lock().unwrap().clone();
        assert_eq!(
            hops,
            [
                "n1.reaction.0",
                "n2.reaction.0",
                "n3.reaction.0",
                "n1.reaction.0",
                "n2.reaction.0",
                "n3.reaction.0",
                "n1.reaction.0",
            ]
        );
        assert_eq!(outputs.get("n1.done"), Some(&json!(6)));
        assert_eq!(outputs.get("n2.done"), None);
    }

    #[test]
    fn a_connection_fed_input_needs_no_value_from_the_operator() {
        // n2 and n3 are fed by the ring; only the seed is the operator's to
        // give. Requiring all three would make instance wiring pointless.
        let state = verify(&ring_bytecode()).unwrap();

        let inputs = parse_inputs(&state, &["n1.token=0".to_string()]).unwrap();
        assert_eq!(inputs.get("n1.token"), Some(&json!(0)));
        assert_eq!(inputs.len(), 1);
    }

    /// The VM checks a grant as omarc does, so bytecode from elsewhere cannot
    /// set what a program may not.
    #[test]
    fn env_grants_are_verified_like_omarc_checks_them() {
        let program = |version: u32, backend: &str, env: &str| -> Result<VmState> {
            verify(&serde_json::from_str(&format!(
                r#"{{"version":{version},"team":"T","instructions":[
                  {{"op":"begin_plan","team":"T"}},
                  {{"op":"declare_instance","name":"t","team":"T","parent":""}},
                  {{"op":"spawn_agent","instance":"t","name":"t.a","backend":"{backend}","env":{env}}},
                  {{"op":"commit_plan"}}]}}"#
            ))?)
        };
        let ok =
            r#"[{"name":"STRIPE_KEY","vault":"stripe/api_key"},{"name":"MODE","value":"test"}]"#;
        let state = program(ENV_BYTECODE, "Claude", ok).unwrap();
        assert_eq!(state.agents["t.a"].env.len(), 2);
        assert_eq!(
            state.agents["t.a"].env[0].vault.as_deref(),
            Some("stripe/api_key")
        );
        let refused = |version, backend, env| {
            program(version, backend, env)
                .map(|_| ())
                .unwrap_err()
                .to_string()
        };
        // An older runtime would drop the grants; the version makes it refuse.
        let old = refused(3, "Claude", ok);
        assert!(old.contains("need bytecode version 4"), "{old}");
        for (env, expected) in [
            (r#"[{"name":"PATH","value":"/x"}]"#, "may not set"),
            (r#"[{"name":"LD_PRELOAD","value":"x"}]"#, "may not set"),
            (r#"[{"name":"OMAR_TEMP","value":"x"}]"#, "may not set"),
            (
                r#"[{"name":"1BAD","value":"x"}]"#,
                "not an environment variable name",
            ),
            (r#"[{"name":"K","vault":"omar/login/root"}]"#, "OMAR's own"),
            (r#"[{"name":"K","vault":"slack/bot_token"}]"#, "OMAR's own"),
            (r#"[{"name":"K","vault":"backends/claude"}]"#, "OMAR's own"),
            (r#"[{"name":"K","vault":"../x"}]"#, "invalid secret name"),
            (
                r#"[{"name":"K","vault":"a","value":"b"}]"#,
                "neither or both",
            ),
            (
                r#"[{"name":"K","value":"a"},{"name":"K","value":"b"}]"#,
                "twice",
            ),
            (r#"[{"name":"K","secret":"a"}]"#, "unknown field"),
        ] {
            let error = refused(ENV_BYTECODE, "Claude", env);
            assert!(error.contains(expected), "{env}: {error}");
        }
        assert!(refused(ENV_BYTECODE, "Web", ok).contains("Web agent"));
    }

    #[test]
    fn agents_that_would_share_a_tmux_session_are_rejected() {
        // tmux flattens '.' to '_', so these two would answer for each other.
        let mut bytecode = ring_bytecode();
        bytecode.instructions.insert(
            2,
            Instruction::SpawnAgent {
                name: "n1_agent".to_string(),
                backend: "Codex".to_string(),
                instance: String::new(),
                lifetime: None,
                model: None,
                env: Vec::new(),
            },
        );

        let error = verify(&bytecode).unwrap_err().to_string();

        assert!(error.contains("same tmux session"), "{error}");
    }

    #[test]
    fn a_nested_instance_names_the_instance_that_declared_it() {
        // A team can instantiate another team, so instances form a tree rather
        // than a list. The VM keeps one flat namespace, so the tree only
        // survives if each instance says who declared it.
        let bytecode: Bytecode = serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Nest",
              "instructions": [
                {"op":"begin_plan","team":"Nest"},
                {"op":"declare_instance","name":"b","team":"B","parent":""},
                {"op":"declare_instance","name":"b.a","team":"A","parent":"b"},
                {"op":"spawn_agent","name":"b.a.agent","backend":"Codex","instance":"b.a"},
                {"op":"define_port","kind":"input","name":"b.a.inp","type":"int","instance":"b.a"},
                {"op":"define_port","kind":"output","name":"b.done","type":"int","instance":"b"},
                {"op":"install_reaction","id":"b.a.reaction.0","agent":"b.a.agent","triggers":["b.a.inp"],"effects":["b.done"],"contract":"b.done","prompt":"x","instance":"b.a"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap();

        let state = verify(&bytecode).unwrap();

        assert_eq!(state.instances["b"].parent, "");
        assert_eq!(state.instances["b.a"].parent, "b");
        assert_eq!(state.instances["b.a"].team, "A");

        // A parent has to exist. Since one is always declared before its
        // children, this also rules out a cycle: neither end could come first.
        let orphan: Bytecode = serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Orphan",
              "instructions": [
                {"op":"begin_plan","team":"Orphan"},
                {"op":"declare_instance","name":"b.a","team":"A","parent":"b"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap();
        let error = verify(&orphan).unwrap_err().to_string();
        assert!(error.contains("undeclared parent 'b'"), "{error}");
    }

    /// A parent writes a contained instance's input directly, as a Lingua
    /// Franca reaction writes `inner.in`; nobody else may, an action may not
    /// relay to a port in its place, and no connection reaches an action.
    #[test]
    fn only_a_parent_writes_a_contained_input() {
        let program = |extra: &str| -> Bytecode {
            serde_json::from_str(&format!(
                r#"{{
                  "version": 1,
                  "team": "Nest",
                  "instructions": [
                    {{"op":"begin_plan","team":"Nest"}},
                    {{"op":"declare_instance","name":"b","team":"B","parent":""}},
                    {{"op":"declare_instance","name":"b.a","team":"A","parent":"b"}},
                    {{"op":"declare_instance","name":"c","team":"C","parent":""}},
                    {{"op":"spawn_agent","name":"b.lead","backend":"Codex","instance":"b"}},
                    {{"op":"spawn_agent","name":"c.lead","backend":"Codex","instance":"c"}},
                    {{"op":"define_port","kind":"input","name":"b.go","type":"int","instance":"b"}},
                    {{"op":"define_port","kind":"action","name":"b.relay","type":"int","instance":"b"}},
                    {{"op":"define_port","kind":"input","name":"b.a.inp","type":"int","instance":"b.a"}},
                    {{"op":"define_port","kind":"input","name":"c.go","type":"int","instance":"c"}},
                    {extra}
                    {{"op":"commit_plan"}}
                  ]
                }}"#
            ))
            .unwrap()
        };

        let state = verify(&program(
            r#"{"op":"install_reaction","id":"b.reaction.0","agent":"b.lead","triggers":["b.go"],"effects":["b.a.inp"],"contract":"b.a.inp","prompt":"x","instance":"b"},"#,
        ))
        .unwrap();
        // The parent drives it, so the operator has nothing to supply.
        assert!(!open_inputs(&state).contains(&"b.a.inp".to_string()));
        let inputs = parse_inputs(&state, &["b.go=1".into(), "c.go=2".into()]).unwrap();
        assert!(!inputs.contains_key("b.a.inp"));

        let error = verify(&program(
            r#"{"op":"install_reaction","id":"c.reaction.0","agent":"c.lead","triggers":["c.go"],"effects":["b.a.inp"],"contract":"b.a.inp","prompt":"x","instance":"c"},"#,
        ))
        .unwrap_err()
        .to_string();
        assert!(error.contains("cannot affect input 'b.a.inp'"), "{error}");

        let error = verify(&program(
            r#"{"op":"connect_ports","source":"b.relay","target":"b.a.inp"},"#,
        ))
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("connection from action 'b.relay' to port 'b.a.inp'"),
            "{error}"
        );

        let error = verify(&program(
            r#"{"op":"define_port","kind":"output","name":"b.a.done","type":"int","instance":"b.a"},
               {"op":"connect_ports","source":"b.a.done","target":"b.relay"},"#,
        ))
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("connection from output 'b.a.done' to action 'b.relay'; an output port cannot schedule an action"),
            "{error}"
        );

        // Nor may anything else reach an action: `retry -> relay after 0`,
        // `go -> relay`. No connection has an action at either end.
        let retry =
            r#"{"op":"define_port","kind":"action","name":"b.retry","type":"int","instance":"b"},"#;
        for (source, define) in [("b.retry", retry), ("b.go", "")] {
            let error = verify(&program(&format!(
                r#"{define}{{"op":"connect_ports","source":"{source}","target":"b.relay","delay":0}},"#
            )))
            .unwrap_err()
            .to_string();
            assert!(
                error.contains(&format!(
                    "connection from '{source}' to action 'b.relay'; actions are scheduled only by reactions"
                )),
                "{error}"
            );
        }
    }

    /// One reaction under a contract of the caller's choosing, with or without
    /// a deadline the program set for itself.
    fn deadline_spec(contract: &str, within: Option<u64>) -> InvocationSpec {
        let within = match within {
            Some(nanos) => format!(r#","within":{nanos}"#),
            None => String::new(),
        };
        let bytecode: Bytecode = serde_json::from_str(&format!(
            r#"{{
              "version": 1,
              "team": "Desk",
              "instructions": [
                {{"op":"begin_plan","team":"Desk"}},
                {{"op":"spawn_agent","name":"clerk","backend":"Codex"}},
                {{"op":"define_port","kind":"input","name":"topic","type":"string"}},
                {{"op":"define_port","kind":"output","name":"memo","type":"string"}},
                {{"op":"install_reaction","id":"reaction.0","agent":"clerk",
                 "triggers":["topic"],"effects":["memo"],
                 "contract":"{contract}","prompt":"p"{within}}},
                {{"op":"commit_plan"}}
              ]
            }}"#
        ))
        .unwrap();
        let state = verify(&bytecode).unwrap();
        let (id, reaction) = state.reactions.get_key_value("reaction.0").unwrap();
        invocation_spec(
            &state,
            (id, reaction),
            &BTreeMap::from([("topic".to_string(), json!("x"))]),
            &BTreeMap::new(),
            Tag::default(),
        )
        .unwrap()
    }

    #[test]
    fn a_program_sets_its_own_deadline() {
        assert_eq!(
            deadline_spec("memo", Some(30_000_000_000)).within,
            Some(Duration::from_secs(30))
        );
        // Saying nothing is no deadline, not one the program never asked for.
        assert_eq!(deadline_spec("memo", None).within, None);
    }

    #[test]
    fn silence_completes_the_tag_when_the_contract_permits_it() {
        let spec = deadline_spec("memo ?", Some(1));
        assert_eq!(
            expired(&spec, Duration::from_secs(30)).unwrap(),
            BTreeMap::new()
        );
    }

    #[test]
    fn silence_stops_the_run_when_the_contract_requires_an_effect() {
        let spec = deadline_spec("memo", Some(1));
        let error = expired(&spec, Duration::from_secs(30))
            .unwrap_err()
            .to_string();
        // Names the contract, so an operator reads which promise went unkept
        // rather than only that something timed out, and names the invocation
        // so the line can be found in a log next to the rest of its run.
        assert!(error.contains("requires an effect"), "{error}");
        assert!(error.contains("memo"), "{error}");
        assert!(error.contains("reaction.0"), "{error}");
        assert!(error.contains(&spec.id.to_string()), "{error}");
    }

    #[test]
    fn a_deadline_handler_decides_instead_of_the_contract() {
        // The contract requires an effect, so without a handler this fails
        // the run; with one, expiry is reported for the handler to decide.
        let mut spec = deadline_spec("memo", Some(1));
        spec.deadline_handler = true;
        let writes = expired(&spec, Duration::from_secs(30)).unwrap();
        assert_eq!(
            writes.keys().collect::<Vec<_>>(),
            [crate::reaction::EXPIRED]
        );
    }

    #[test]
    fn a_deadline_handler_needs_a_deadline_and_bytecode_version_3() {
        let program = |version: u32, within: &str| -> Result<VmState> {
            verify(&serde_json::from_str(&format!(
                r#"{{"version":{version},"team":"Desk","instructions":[
                    {{"op":"begin_plan","team":"Desk"}},
                    {{"op":"spawn_agent","name":"clerk","backend":"Codex"}},
                    {{"op":"define_port","kind":"input","name":"topic","type":"string"}},
                    {{"op":"define_port","kind":"output","name":"memo","type":"string"}},
                    {{"op":"install_reaction","id":"reaction.0","agent":"clerk",
                     "triggers":["topic"],"effects":["memo"],"contract":"memo","prompt":"p",
                     "deadline_handler":"memo = Some(String::new());"{within}}},
                    {{"op":"commit_plan"}}]}}"#
            ))?)
        };
        assert!(program(3, r#","within":1"#).is_ok());
        let error = program(3, "").unwrap_err().to_string();
        assert!(error.contains("no `within` deadline"), "{error}");
        // An older runtime would drop the handler; the version makes it refuse.
        let error = program(2, r#","within":1"#).unwrap_err().to_string();
        assert!(error.contains("needs bytecode version 3"), "{error}");
        assert!(program(6, r#","within":1"#).is_err());
    }

    /// Answers nothing, which is what an expired deadline does to a contract
    /// that permits silence.
    struct SilentExecutor;

    impl ReactionExecutor for SilentExecutor {
        fn invoke(&self, _invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
            Ok(BTreeMap::new())
        }
    }

    #[test]
    fn a_silent_reaction_leaves_what_it_feeds_unfired() {
        // Silence is absence, not a value: the port it would have written is
        // not present, so the reaction reading it never runs and the run ends
        // rather than stalling on a value that is never coming.
        let bytecode: Bytecode = serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Desk",
              "instructions": [
                {"op":"begin_plan","team":"Desk"},
                {"op":"spawn_agent","name":"clerk","backend":"Codex"},
                {"op":"spawn_agent","name":"editor","backend":"Codex"},
                {"op":"define_port","kind":"input","name":"topic","type":"string"},
                {"op":"define_port","kind":"action","name":"memo","type":"string"},
                {"op":"define_port","kind":"output","name":"report","type":"string"},
                {"op":"install_reaction","id":"reaction.0","agent":"clerk",
                 "triggers":["topic"],"effects":["memo"],
                 "contract":"memo ?","prompt":"p","within":1},
                {"op":"install_reaction","id":"reaction.1","agent":"editor",
                 "triggers":["memo"],"effects":["report"],
                 "contract":"report","prompt":"p"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap();
        let state = verify(&bytecode).unwrap();
        let outputs = run_event_loop(
            &state,
            BTreeMap::from([("topic".to_string(), json!("x"))]),
            &SilentExecutor,
        )
        .unwrap();
        assert!(outputs.is_empty(), "nothing downstream ran: {outputs:?}");
    }

    /// A two-input program with nothing feeding it: exactly the shape that has
    /// to sit still until the operator sends something.
    fn open_input_bytecode() -> Bytecode {
        serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Desk",
              "instructions": [
                {"op":"begin_plan","team":"Desk"},
                {"op":"spawn_agent","name":"clerk","backend":"Codex"},
                {"op":"define_port","kind":"input","name":"topic","type":"string"},
                {"op":"define_port","kind":"input","name":"depth","type":"int"},
                {"op":"define_port","kind":"output","name":"memo","type":"string"},
                {"op":"install_reaction","id":"reaction.0","agent":"clerk",
                 "triggers":["topic","depth"],"effects":["memo"],
                 "contract":"memo","prompt":"p"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap()
    }

    /// Records the tags a run actually passed through, so a projection can be
    /// held against the thing it claims to predict.
    struct RunTags {
        tags: Mutex<Vec<(u64, u64)>>,
    }

    impl TopologyObserver for RunTags {
        fn tag_advanced(
            &self,
            timestamp: u64,
            microstep: u64,
            _lag: u64,
            _ports: &BTreeMap<String, Value>,
        ) {
            self.tags.lock().unwrap().push((timestamp, microstep));
        }
    }

    fn tags_of_a_real_run<E: ReactionExecutor>(
        state: &VmState,
        inputs: BTreeMap<String, Value>,
        executor: &E,
    ) -> Vec<(u64, u64)> {
        let observer = RunTags {
            tags: Mutex::new(Vec::new()),
        };
        // Fast: this compares the tags a run passes through against the
        // projection of them, and waiting out real delays would say nothing
        // more about whether the two agree.
        run_event_loop_observed(state, inputs, executor, &observer, Pace::Fast, None).unwrap();
        let tags = observer.tags.lock().unwrap().clone();
        tags
    }

    fn timeline_tags(state: &VmState, present: &[&str]) -> Vec<(u64, u64)> {
        let present = present.iter().map(|name| name.to_string()).collect();
        let (steps, truncated) = timeline(state, &present, 256);
        assert!(!truncated, "the timeline ran out of room");
        steps
            .iter()
            .map(|step| (step.timestamp, step.microstep))
            .collect()
    }

    #[test]
    fn a_run_nothing_can_start_reaches_no_tag_at_all() {
        // The counterpart to the timeline showing nothing: a tag nothing is
        // present at is not a moment the run passed through, so the run does
        // not announce one. It used to announce (0, 0) — the start tag, seeded
        // whether or not anything was supplied — which told a client the run
        // had advanced when nothing had.
        let state = verify(&open_input_bytecode()).unwrap();
        let observer = RunTags {
            tags: Mutex::new(Vec::new()),
        };
        let outputs = loop_outputs(
            run_event_loop_observed(
                &state,
                BTreeMap::new(),
                &SilentExecutor,
                &observer,
                Pace::Fast,
                None,
            )
            .unwrap(),
        );
        assert!(observer.tags.lock().unwrap().is_empty(), "announced a tag");
        assert!(outputs.is_empty());
    }

    #[test]
    fn a_program_nothing_can_start_shows_nothing() {
        // No timer, and every input dangling: there is nothing to begin it, so
        // the timeline is empty rather than guessing at a first tag.
        let state = verify(&open_input_bytecode()).unwrap();
        let (steps, truncated) = timeline(&state, &BTreeSet::new(), 256);
        assert!(steps.is_empty(), "{steps:?}");
        assert!(!truncated);
    }

    #[test]
    fn the_timeline_hits_the_tags_the_run_does() {
        // The claim it makes: what a program does is decided by the program. If
        // these disagree, one of them is lying to the operator. A timer starts
        // both, which is the only thing that can start either.
        let state = verify(&timer_bytecode(3, 0)).unwrap();
        let executor = TimerExecutor {
            fired: Mutex::new(Vec::new()),
            stop_after: 0,
        };
        let real = tags_of_a_real_run(&state, BTreeMap::new(), &executor);
        assert!(!real.is_empty(), "the run reached no tags");
        assert_eq!(timeline_tags(&state, &[]), real);
    }

    #[test]
    fn a_periodic_projection_stops_rather_than_running_forever() {
        // A periodic timer has no end. A preview has to have one.
        let state = verify(&timer_bytecode(0, 10)).unwrap();
        let (steps, truncated) = timeline(&state, &BTreeSet::new(), 8);
        assert!(truncated);
        assert_eq!(steps.len(), 8);
        assert_eq!(steps[0].timestamp, 0);
    }

    #[test]
    fn direct_topology_backends_have_no_agent_process() {
        assert!(!needs_agent_process("Jev"));
        assert!(!needs_agent_process(" JeV "));
        assert!(!needs_agent_process("Web"));
        assert!(needs_agent_process("Codex"));
        assert!(needs_agent_process("ClaudeCode"));
        assert!(needs_agent_process("Stub"));
    }

    #[test]
    fn a_client_is_a_backend_however_it_is_spelled() {
        assert!(is_web_backend("Web"));
        assert!(is_web_backend("web"));
        assert!(!is_web_backend("ClaudeCode"));
        assert!(!is_web_backend("Stub"));
    }

    /// An agent still printing (tool calls, a spinner) is working, however
    /// long it leaves its invocation unanswered: it is neither told again nor
    /// restarted. A silent one is told again, then restarted.
    #[test]
    fn a_busy_agent_is_not_retried_and_a_silent_one_is() {
        if crate::tmux::tmux_command().arg("-V").output().is_err() {
            return;
        }
        let run = |label: &str, command: &str, answer_after: Option<Duration>| {
            let server = InvocationServer::start().unwrap();
            let bytecode: Bytecode = serde_json::from_str(
                r#"{
                  "version": 1,
                  "team": "Desk",
                  "instructions": [
                    {"op":"begin_plan","team":"Desk"},
                    {"op":"spawn_agent","name":"panel","backend":"Stub"},
                    {"op":"define_port","kind":"input","name":"topic","type":"string"},
                    {"op":"define_port","kind":"output","name":"verdict","type":"string"},
                    {"op":"install_reaction","id":"reaction.0","agent":"panel",
                     "triggers":["topic"],"effects":["verdict"],
                     "contract":"verdict","prompt":"Decide on $(topic)"},
                    {"op":"commit_plan"}
                  ]
                }"#,
            )
            .unwrap();
            let state = verify(&bytecode).unwrap();
            let client = TmuxClient::new(format!("omar-test-busy-{label}-{}-", std::process::id()));
            let session = client.session_for("panel");
            let dir = tempfile::tempdir().unwrap();
            let spool = dir.path().join("spool");
            client.new_session(&session, command, None).unwrap();
            client.set_session_backend(&session, "stub").unwrap();
            client
                .set_session_delivery(&session, &crate::backend::spool::stamp(&spool))
                .unwrap();
            let executor = AgentReactionExecutor {
                client: client.clone(),
                team: state.team.clone(),
                registry: server.registry.clone(),
                retry: Duration::from_secs(1),
                // A restart fails, so any restart shows in the outcome.
                launcher: None,
                agents: state.agents.clone(),
                web: BTreeSet::new(),
                scoped: None,
            };
            let context = TopologyMcpContext {
                team: state.team.clone(),
                agent: "panel".into(),
                endpoint: server.endpoint.clone(),
                token: server.token.clone(),
                effect_schemas: Default::default(),
                attempt: None,
                run: None,
            };
            let answerer = answer_after.map(|after| {
                thread::spawn(move || {
                    thread::sleep(after);
                    let waiting = pending_invocations(&context).unwrap();
                    let id = waiting["pending"][0]["task_id"].as_u64().unwrap();
                    mcp_set_port(
                        &context,
                        json!({"task_id": id, "port": "verdict", "value": "ship"}),
                    )
                    .unwrap();
                    mcp_complete(&context, json!({"task_id": id})).unwrap();
                })
            });
            let outcome = run_event_loop(
                &state,
                BTreeMap::from([("topic".to_string(), json!("x"))]),
                &executor,
            );
            if let Some(answerer) = answerer {
                answerer.join().unwrap();
            }
            let _ = client.kill_session(&session);
            (outcome, fs::read_to_string(&spool).unwrap_or_default())
        };

        // Unanswered for several retry periods, printing all along.
        let (outcome, delivered) = run(
            "working",
            "while :; do date +%N; sleep 0.2; done",
            Some(Duration::from_millis(3500)),
        );
        assert_eq!(outcome.unwrap()["verdict"], json!("ship"));
        assert!(!delivered.contains("OMAR REMINDER"), "{delivered}");

        // Silent: told again after one period, restarted after the next.
        let (outcome, delivered) = run("silent", "sleep 60", None);
        let error = format!("{:#}", outcome.unwrap_err());
        assert!(error.contains("could not restart it"), "{error}");
        assert!(delivered.contains("OMAR REMINDER"), "{delivered}");
    }

    #[test]
    fn a_web_agent_is_answered_through_the_registry() {
        // Nothing is spawned for a web agent, so the registration is the whole
        // of the work item: a panel asks what it owes, answers it, and the tag
        // moves on exactly as it would for an agent in a pane.
        let server = InvocationServer::start().unwrap();
        let bytecode: Bytecode = serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Desk",
              "instructions": [
                {"op":"begin_plan","team":"Desk"},
                {"op":"spawn_agent","name":"panel","backend":"Web"},
                {"op":"define_port","kind":"input","name":"topic","type":"string"},
                {"op":"define_port","kind":"output","name":"verdict","type":"string"},
                {"op":"install_reaction","id":"reaction.0","agent":"panel",
                 "triggers":["topic"],"effects":["verdict"],
                 "contract":"verdict","prompt":"Decide on $(topic)"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap();
        let state = verify(&bytecode).unwrap();
        let executor = AgentReactionExecutor {
            client: TmuxClient::new("omar-test"),
            team: state.team.clone(),
            registry: server.registry.clone(),
            // A person answering is not stalled: far shorter than the
            // panel takes, and it is still never retried.
            retry: Duration::from_millis(1),
            launcher: None,
            agents: state.agents.clone(),
            web: BTreeSet::from(["panel".to_string()]),
            scoped: None,
        };
        let context = TopologyMcpContext {
            team: state.team.clone(),
            agent: "panel".into(),
            endpoint: server.endpoint.clone(),
            token: server.token.clone(),
            effect_schemas: Default::default(),
            attempt: None,
            run: None,
        };

        let person = thread::spawn(move || {
            for _ in 0..200 {
                let waiting = pending_invocations(&context).unwrap();
                if let Some(item) = waiting["pending"].as_array().unwrap().first() {
                    let id = item["task_id"].as_u64().unwrap();
                    mcp_set_port(
                        &context,
                        json!({"task_id": id, "port": "verdict", "value": "ship"}),
                    )
                    .unwrap();
                    mcp_complete(&context, json!({"task_id": id})).unwrap();
                    return item.clone();
                }
                thread::sleep(Duration::from_millis(10));
            }
            panic!("no invocation was ever offered to the panel");
        });

        let outputs = run_event_loop(
            &state,
            BTreeMap::from([("topic".to_string(), json!("x"))]),
            &executor,
        )
        .unwrap();
        let offered = person.join().unwrap();

        assert_eq!(outputs["verdict"], json!("ship"));
        // The prompt reaches a person already interpolated, so the panel shows
        // the instruction an agent would have read rather than the template.
        assert_eq!(offered["prompt"], json!("Decide on x"));
        // What it may set and what it may see, and nothing else in the run.
        assert_eq!(offered["allowed_effects"], json!({"verdict": "string"}));
        assert_eq!(offered["trigger_values"], json!({"topic": "x"}));
    }

    #[test]
    fn a_bare_port_name_resolves_to_its_one_qualified_effect() {
        let allowed = BTreeMap::from([
            ("faq.objection".to_string(), "string".to_string()),
            ("faq.checked".to_string(), "string".to_string()),
        ]);
        let (port, _) = resolve_effect_port(&allowed, "objection").unwrap();
        assert_eq!(port, "faq.objection");
        let (port, _) = resolve_effect_port(&allowed, "faq.checked").unwrap();
        assert_eq!(port, "faq.checked");

        // An unknown name says which names would have worked.
        let err = resolve_effect_port(&allowed, "verdict")
            .unwrap_err()
            .to_string();
        assert!(err.contains("faq.checked, faq.objection"), "{err}");

        // A bare name two effects share is not guessed at.
        let ambiguous = BTreeMap::from([
            ("a.note".to_string(), "string".to_string()),
            ("b.note".to_string(), "string".to_string()),
        ]);
        assert!(resolve_effect_port(&ambiguous, "note").is_err());
    }

    #[test]
    fn one_agents_pending_work_is_not_anothers() {
        let server = InvocationServer::start().unwrap();
        server
            .registry
            .register(InvocationRecord {
                id: 3,
                team: "Desk".into(),
                agent: "panel".into(),
                reaction: "reaction.0".into(),
                contract: "verdict".into(),
                allowed_effects: BTreeMap::from([("verdict".into(), "string".into())]),
                trigger_values: BTreeMap::new(),
                prompt: "decide".into(),
                writes: BTreeMap::new(),
                completed: false,
                ..Default::default()
            })
            .unwrap();

        let mine = server
            .registry
            .execute("Desk", "panel", None, InvocationCommand::Pending)
            .unwrap();
        assert_eq!(mine["pending"].as_array().unwrap().len(), 1);

        // Asking as someone else returns nothing rather than someone else's
        // work: an invocation is addressed to one agent.
        let theirs = server
            .registry
            .execute("Desk", "clerk", None, InvocationCommand::Pending)
            .unwrap();
        assert!(theirs["pending"].as_array().unwrap().is_empty());
        server.registry.remove(&3);
    }

    /// A connection carrying `delay` nanoseconds, so the run reaches its
    /// output only at that logical timestamp — and under `Pace::RealTime` owes
    /// that much wall-clock time before it gets there.
    fn delayed_bytecode(delay: u64) -> Bytecode {
        serde_json::from_str(&format!(
            r#"{{
              "version": 1,
              "team": "Desk",
              "instructions": [
                {{"op":"begin_plan","team":"Desk"}},
                {{"op":"spawn_agent","name":"clerk","backend":"Codex"}},
                {{"op":"define_port","kind":"input","name":"topic","type":"string"}},
                {{"op":"define_port","kind":"output","name":"staged","type":"string"}},
                {{"op":"define_port","kind":"output","name":"memo","type":"string"}},
                {{"op":"connect_ports","source":"staged","target":"memo","delay":{delay}}},
                {{"op":"install_reaction","id":"reaction.0","agent":"clerk",
                 "triggers":["topic"],"effects":["staged"],
                 "contract":"staged","prompt":"p"}},
                {{"op":"commit_plan"}}
              ]
            }}"#
        ))
        .unwrap()
    }

    /// Writes its one effect and returns at once, so the only time the run
    /// takes is the time the topology asked for.
    struct PromptExecutor;

    impl ReactionExecutor for PromptExecutor {
        fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
            let writes = BTreeMap::from([("staged".to_string(), json!("done"))]);
            validate_contract(&invocation.contract, &writes)?;
            Ok(writes)
        }
    }

    /// The delay these tests are built around.
    ///
    /// Large enough that the gap between sleeping and not sleeping dwarfs any
    /// scheduling jitter a loaded CI host adds, which is what keeps a
    /// wall-clock assertion from being a coin flip.
    const TEST_DELAY: Duration = Duration::from_millis(300);

    #[test]
    fn real_time_owes_the_delay_a_program_asked_for() {
        let state = verify(&delayed_bytecode(TEST_DELAY.as_nanos() as u64)).unwrap();
        let started = Instant::now();
        let outputs = loop_outputs(
            run_event_loop_observed(
                &state,
                BTreeMap::from([("topic".to_string(), json!("x"))]),
                &PromptExecutor,
                &NoopTopologyObserver,
                Pace::RealTime,
                None,
            )
            .unwrap(),
        );
        let elapsed = started.elapsed();
        assert_eq!(outputs["memo"], json!("done"));
        assert!(
            elapsed >= TEST_DELAY,
            "a delay is a wait, not only an ordering: {elapsed:?}"
        );
    }

    #[test]
    fn fast_runs_the_same_program_without_the_wait() {
        let state = verify(&delayed_bytecode(TEST_DELAY.as_nanos() as u64)).unwrap();
        let started = Instant::now();
        let outputs = loop_outputs(
            run_event_loop_observed(
                &state,
                BTreeMap::from([("topic".to_string(), json!("x"))]),
                &PromptExecutor,
                &NoopTopologyObserver,
                Pace::Fast,
                None,
            )
            .unwrap(),
        );
        let elapsed = started.elapsed();
        // Same outputs, same tags, no wall clock. Only the waiting is skipped.
        assert_eq!(outputs["memo"], json!("done"));
        // Half the delay: a run that slept would take all of it, and one that
        // did not has nothing to do, so the slack is for the host rather than
        // for the behaviour under test.
        assert!(
            elapsed < TEST_DELAY / 2,
            "fast should not sleep: {elapsed:?}"
        );
    }

    /// Records the lag reported at every tag.
    struct LagRecorder {
        lags: Mutex<Vec<u64>>,
    }

    impl TopologyObserver for LagRecorder {
        fn tag_advanced(
            &self,
            _timestamp: u64,
            _microstep: u64,
            lag: u64,
            _ports: &BTreeMap<String, Value>,
        ) {
            self.lags.lock().unwrap().push(lag);
        }
    }

    #[test]
    fn lag_is_how_far_past_its_logical_time_a_tag_ran() {
        // A reaction that outlasts the gap to the next tag puts the run behind
        // by the difference, and that is the whole of what lag reports.
        const REACTION: Duration = Duration::from_millis(400);
        let state = verify(&delayed_bytecode(TEST_DELAY.as_nanos() as u64)).unwrap();
        struct SlowExecutor;
        impl ReactionExecutor for SlowExecutor {
            fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
                thread::sleep(REACTION);
                let writes = BTreeMap::from([("staged".to_string(), json!("done"))]);
                validate_contract(&invocation.contract, &writes)?;
                Ok(writes)
            }
        }
        let observer = LagRecorder {
            lags: Mutex::new(Vec::new()),
        };
        run_event_loop_observed(
            &state,
            BTreeMap::from([("topic".to_string(), json!("x"))]),
            &SlowExecutor,
            &observer,
            Pace::RealTime,
            None,
        )
        .unwrap();

        let lags = observer.lags.lock().unwrap().clone();
        // Tag 0 runs immediately, so nothing is owed yet.
        assert!(
            lags[0] < Duration::from_millis(50).as_nanos() as u64,
            "the first tag is not late: {lags:?}"
        );
        // The tag after the reaction was due at TEST_DELAY and reached at
        // REACTION, so it is behind by the difference.
        let behind = (REACTION - TEST_DELAY).as_nanos() as u64;
        let last = *lags.last().expect("a tag ran");
        assert!(
            last >= behind,
            "the run is at least {behind}ns behind: {lags:?}"
        );
        assert!(
            last < behind + TEST_DELAY.as_nanos() as u64,
            "and not a whole delay more than that: {lags:?}"
        );
    }

    #[test]
    fn fast_reports_a_run_that_is_ahead_of_its_schedule_as_unlagged() {
        // Nothing waits, so every tag is reached before its logical time and
        // the run is never behind. Saturating rather than signed: "ahead by
        // 300ms" is not a number an operator has a use for.
        let state = verify(&delayed_bytecode(TEST_DELAY.as_nanos() as u64)).unwrap();
        let observer = LagRecorder {
            lags: Mutex::new(Vec::new()),
        };
        run_event_loop_observed(
            &state,
            BTreeMap::from([("topic".to_string(), json!("x"))]),
            &PromptExecutor,
            &observer,
            Pace::Fast,
            None,
        )
        .unwrap();
        let lags = observer.lags.lock().unwrap().clone();
        assert_eq!(*lags.last().expect("a tag ran"), 0, "{lags:?}");
    }

    #[test]
    fn a_tag_already_late_is_not_made_later() {
        // The reaction outlasts the gap to the next tag, so that tag is due
        // before it is reached — and must run at once rather than waiting out
        // a schedule it has already missed.
        const REACTION: Duration = Duration::from_millis(400);
        let state = verify(&delayed_bytecode(TEST_DELAY.as_nanos() as u64)).unwrap();
        struct SlowExecutor;
        impl ReactionExecutor for SlowExecutor {
            fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
                thread::sleep(REACTION);
                let writes = BTreeMap::from([("staged".to_string(), json!("done"))]);
                validate_contract(&invocation.contract, &writes)?;
                Ok(writes)
            }
        }
        let started = Instant::now();
        run_event_loop_observed(
            &state,
            BTreeMap::from([("topic".to_string(), json!("x"))]),
            &SlowExecutor,
            &NoopTopologyObserver,
            Pace::RealTime,
            None,
        )
        .unwrap();
        let elapsed = started.elapsed();
        // Correct is the reaction alone; pushing the missed tag out would add
        // the whole delay on top. The bound sits halfway between the two, so
        // neither a slow host nor the bug can be mistaken for the other.
        assert!(
            elapsed < REACTION + TEST_DELAY / 2,
            "a missed tag should not be pushed further out: {elapsed:?}"
        );
    }

    /// Records the tag every invocation arrived at, so a timer's schedule can
    /// be read off the run rather than inferred from its outputs.
    struct TimerExecutor {
        fired: Mutex<Vec<u64>>,
        /// Firings after which this executor stops the run.
        ///
        /// A periodic timer has no end of its own, so something has to say
        /// when. It used to be the tag cap, which stopped every run at 1024
        /// whether or not that was the program's intent.
        stop_after: usize,
    }

    impl ReactionExecutor for TimerExecutor {
        fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
            let at = invocation
                .trigger_values
                .values()
                .next()
                .and_then(Value::as_u64)
                .expect("a timer carries the time it fired at");
            let count = {
                let mut fired = self.fired.lock().unwrap();
                fired.push(at);
                fired.len()
            };
            if self.stop_after > 0 && count >= self.stop_after {
                bail!("enough");
            }
            let writes = BTreeMap::from([("note".into(), json!("tick"))]);
            validate_contract(&invocation.contract, &writes)?;
            Ok(writes)
        }
    }

    fn timer_bytecode(offset: u64, period: u64) -> Bytecode {
        serde_json::from_str(&format!(
            r#"{{
              "version": 1,
              "team": "Poller",
              "instructions": [
                {{"op":"begin_plan","team":"Poller"}},
                {{"op":"spawn_agent","name":"agent","backend":"Codex"}},
                {{"op":"define_port","kind":"output","name":"note","type":"string"}},
                {{"op":"declare_timer","name":"t","offset":{offset},"period":{period}}},
                {{"op":"install_reaction","id":"reaction.0","agent":"agent","triggers":["t"],"effects":["note"],"contract":"note","prompt":"tick at $(t)"}},
                {{"op":"commit_plan"}}
              ]
            }}"#
        ))
        .unwrap()
    }

    #[test]
    fn exhausting_a_tag_field_ends_the_run_rather_than_wrapping_it() {
        // With no cap on tags, these two are the only limits left. Wrapping
        // either would put an event in the run's own past, where the queue
        // would hand it back before things that already happened.
        let last_microstep = Tag {
            timestamp: 7,
            microstep: u64::MAX,
        };
        let error = last_microstep
            .advance(Delay::after(0))
            .unwrap_err()
            .to_string();
        assert!(error.contains("microstep overflow"), "{error}");

        let last_timestamp = Tag {
            timestamp: u64::MAX,
            microstep: 0,
        };
        let error = last_timestamp
            .advance(Delay::after(1))
            .unwrap_err()
            .to_string();
        assert!(error.contains("timestamp overflow"), "{error}");

        // And one short of each still advances, so the guard is at the edge
        // rather than a step inside it.
        assert_eq!(
            Tag {
                timestamp: 7,
                microstep: u64::MAX - 1,
            }
            .advance(Delay::after(0))
            .unwrap(),
            Tag {
                timestamp: 7,
                microstep: u64::MAX,
            }
        );
    }

    /// Every program in the corpus still verifies.
    ///
    /// Rejecting a causality loop is a rejection the compiler cannot make on
    /// its own — it needs the whole elaborated topology — so without this a
    /// program that stops verifying is only found when someone deploys it.
    /// Skipped where `omarc` has not been built, which is why CI builds it.
    #[test]
    fn the_topology_corpus_verifies() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let omarc = root.join("lang/.lake/build/bin/omarc");
        if !omarc.exists() {
            eprintln!("skipping: {} has not been built", omarc.display());
            return;
        }

        let mut checked = 0;
        let mut sources: Vec<_> = std::fs::read_dir(root.join("tests/topology/src"))
            .unwrap()
            .filter_map(|entry| entry.ok().map(|entry| entry.path()))
            .filter(|path| path.extension().is_some_and(|kind| kind == "omar"))
            .collect();
        sources.sort();

        for source in sources {
            let bytecode_path = std::env::temp_dir().join(format!(
                "omar-verify-{}.json",
                source.file_stem().unwrap().to_string_lossy()
            ));
            let compiled = std::process::Command::new(&omarc)
                .arg(&source)
                .arg(&bytecode_path)
                .output()
                .unwrap();
            assert!(
                compiled.status.success(),
                "{} did not compile: {}",
                source.display(),
                String::from_utf8_lossy(&compiled.stderr)
            );

            let bytecode: Bytecode =
                serde_json::from_str(&std::fs::read_to_string(&bytecode_path).unwrap()).unwrap();
            verify(&bytecode)
                .unwrap_or_else(|error| panic!("{} does not verify: {error}", source.display()));
            let _ = std::fs::remove_file(&bytecode_path);
            checked += 1;
        }
        assert!(checked > 0, "the corpus is empty");
    }

    /// A parent triggered by two children at different depths fires once.
    ///
    /// This is the whole of the fixpoint rule in one program. `deep` is three
    /// instantaneous hops from `start` and `shallow` is one, so under a
    /// semantics where a hop costs a microstep the watcher would be woken by
    /// `shallow`, run with `deep` absent, and then be woken again — reading a
    /// half-built picture the first time and reporting twice. Because no hop
    /// costs anything, both land at one tag and the watcher runs after both.
    #[test]
    fn a_parent_reading_two_depths_fires_once_with_both_in_hand() {
        let bytecode: Bytecode = serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Depths",
              "instructions": [
                {"op":"begin_plan","team":"Depths"},
                {"op":"spawn_agent","name":"near","backend":"Stub"},
                {"op":"spawn_agent","name":"far","backend":"Stub"},
                {"op":"spawn_agent","name":"deeper","backend":"Stub"},
                {"op":"spawn_agent","name":"watcher","backend":"Stub"},
                {"op":"define_port","kind":"input","name":"start","type":"int"},
                {"op":"define_port","kind":"output","name":"shallow","type":"int"},
                {"op":"define_port","kind":"input","name":"shallow_in","type":"int"},
                {"op":"define_port","kind":"output","name":"middle","type":"int"},
                {"op":"define_port","kind":"input","name":"middle_in","type":"int"},
                {"op":"define_port","kind":"output","name":"deep","type":"int"},
                {"op":"define_port","kind":"input","name":"deep_in","type":"int"},
                {"op":"define_port","kind":"output","name":"verdict","type":"int"},
                {"op":"connect_ports","source":"shallow","target":"shallow_in"},
                {"op":"connect_ports","source":"middle","target":"middle_in"},
                {"op":"connect_ports","source":"deep","target":"deep_in"},
                {"op":"install_reaction","id":"reaction.0","agent":"near",
                 "triggers":["start"],"effects":["shallow"],
                 "contract":"shallow","prompt":"p"},
                {"op":"install_reaction","id":"reaction.1","agent":"far",
                 "triggers":["shallow_in"],"effects":["middle"],
                 "contract":"middle","prompt":"p"},
                {"op":"install_reaction","id":"reaction.2","agent":"deeper",
                 "triggers":["middle_in"],"effects":["deep"],
                 "contract":"deep","prompt":"p"},
                {"op":"install_reaction","id":"reaction.3","agent":"watcher",
                 "triggers":["shallow_in","deep_in"],"effects":["verdict"],
                 "contract":"verdict","prompt":"p"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap();
        let state = verify(&bytecode).unwrap();

        /// Records what the watcher was holding each time it ran.
        #[derive(Default)]
        struct Watch {
            saw: Mutex<Vec<BTreeMap<String, Value>>>,
        }
        impl ReactionExecutor for Watch {
            fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
                if invocation.reaction_id == "reaction.3" {
                    self.saw
                        .lock()
                        .unwrap()
                        .push(invocation.trigger_values.clone());
                }
                Ok(invocation
                    .allowed_effects
                    .keys()
                    .map(|port| (port.clone(), json!(1)))
                    .collect())
            }
        }

        let executor = Watch::default();
        run_event_loop(
            &state,
            BTreeMap::from([("start".to_string(), json!(1))]),
            &executor,
        )
        .unwrap();

        let saw = executor.saw.lock().unwrap();
        assert_eq!(saw.len(), 1, "the watcher ran more than once: {saw:?}");
        assert_eq!(
            saw[0].keys().collect::<Vec<_>>(),
            vec!["deep_in", "shallow_in"],
            "the watcher ran without both of its triggers"
        );
    }

    /// The two kinds of connection, told apart by the tag they land on.
    #[test]
    fn a_plain_connection_is_instant_and_after_zero_costs_a_microstep() {
        let program = |delay: &str| {
            format!(
                r#"{{
                  "version": 1,
                  "team": "Hop",
                  "instructions": [
                    {{"op":"begin_plan","team":"Hop"}},
                    {{"op":"spawn_agent","name":"downstream","backend":"Stub"}},
                    {{"op":"define_port","kind":"input","name":"source","type":"int"}},
                    {{"op":"define_port","kind":"input","name":"target","type":"int"}},
                    {{"op":"define_port","kind":"output","name":"done","type":"int"}},
                    {{"op":"connect_ports","source":"source","target":"target"{delay}}},
                    {{"op":"install_reaction","id":"reaction.0","agent":"downstream",
                     "triggers":["target"],"effects":["done"],
                     "contract":"done","prompt":"p"}},
                    {{"op":"commit_plan"}}
                  ]
                }}"#
            )
        };

        /// Reports the tag the downstream reaction was invoked at.
        #[derive(Default)]
        struct At {
            tag: Mutex<Option<(u64, u64)>>,
        }
        impl TopologyObserver for At {
            fn reaction_started(
                &self,
                timestamp: u64,
                microstep: u64,
                _: &str,
                _: &str,
                _: &BTreeMap<String, Value>,
            ) {
                *self.tag.lock().unwrap() = Some((timestamp, microstep));
            }
        }
        struct Yes;
        impl ReactionExecutor for Yes {
            fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
                Ok(invocation
                    .allowed_effects
                    .keys()
                    .map(|port| (port.clone(), json!(1)))
                    .collect())
            }
        }

        let ran_at = |delay: &str| {
            let bytecode: Bytecode = serde_json::from_str(&program(delay)).unwrap();
            let state = verify(&bytecode).unwrap();
            let observer = At::default();
            run_event_loop_observed(
                &state,
                BTreeMap::from([("source".to_string(), json!(1))]),
                &Yes,
                &observer,
                Pace::Fast,
                None,
            )
            .unwrap();
            let tag = *observer.tag.lock().unwrap();
            tag.expect("the downstream reaction never ran")
        };

        // No `after`: the value is readable at the tag it was written.
        assert_eq!(ran_at(""), (0, 0));
        // `after 0`: one microstep later, no time passed.
        assert_eq!(ran_at(r#","delay":0"#), (0, 1));
        // `after n`: n nanoseconds later, back at microstep zero.
        assert_eq!(ran_at(r#","delay":5"#), (5, 0));
    }

    /// A cycle that costs nothing to go round is refused before it runs.
    #[test]
    fn a_loop_of_instant_hops_is_refused() {
        let program = |delay: &str| {
            format!(
                r#"{{
                  "version": 1,
                  "team": "Knot",
                  "instructions": [
                    {{"op":"begin_plan","team":"Knot"}},
                    {{"op":"spawn_agent","name":"left","backend":"Stub"}},
                    {{"op":"spawn_agent","name":"right","backend":"Stub"}},
                    {{"op":"define_port","kind":"output","name":"a","type":"int"}},
                    {{"op":"define_port","kind":"input","name":"a_in","type":"int"}},
                    {{"op":"define_port","kind":"output","name":"b","type":"int"}},
                    {{"op":"define_port","kind":"input","name":"b_in","type":"int"}},
                    {{"op":"connect_ports","source":"a","target":"a_in"{delay}}},
                    {{"op":"connect_ports","source":"b","target":"b_in"}},
                    {{"op":"install_reaction","id":"reaction.0","agent":"left",
                     "triggers":["a_in"],"effects":["b"],"contract":"b","prompt":"p"}},
                    {{"op":"install_reaction","id":"reaction.1","agent":"right",
                     "triggers":["b_in"],"effects":["a"],"contract":"a","prompt":"p"}},
                    {{"op":"commit_plan"}}
                  ]
                }}"#
            )
        };

        let verified = |delay: &str| {
            let bytecode: Bytecode = serde_json::from_str(&program(delay)).unwrap();
            verify(&bytecode)
        };

        // Every hop instantaneous: neither reaction can go first.
        let error = verified("").unwrap_err().to_string();
        assert!(error.contains("causality loop"), "{error}");

        // Delay the backwards edge so data dependencies agree with the
        // instance's definition order within each tag.
        verified(r#","delay":0"#).expect("a microstep breaks the loop");
        // As does real time.
        verified(r#","delay":5"#).expect("a delay breaks the loop");
    }

    #[test]
    fn a_zero_delay_loop_runs_past_where_the_tag_cap_used_to_be() {
        // A graph cycle is not a causality loop when it costs a microstep to go
        // round -- here through an action -- so this is a walk through
        // superdense time. It used to be cut off at 1024 tags with an error;
        // now it ends when the work says so.
        let bytecode: Bytecode = serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Loop",
              "instructions": [
                {"op":"begin_plan","team":"Loop"},
                {"op":"spawn_agent","name":"counter","backend":"Codex"},
                {"op":"define_port","kind":"input","name":"start","type":"int"},
                {"op":"define_port","kind":"action","name":"next","type":"int"},
                {"op":"define_port","kind":"output","name":"result","type":"int"},
                {"op":"install_reaction","id":"reaction.0","agent":"counter",
                 "triggers":["start","next"],"effects":["next","result"],
                 "contract":"( next | result )","prompt":"p"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap();
        let state = verify(&bytecode).unwrap();

        /// Feeds itself until it has gone well past the old bound, then exits
        /// through the other alternative of its contract.
        struct Spinner {
            seen: Mutex<u64>,
        }
        impl ReactionExecutor for Spinner {
            fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
                let mut seen = self.seen.lock().unwrap();
                *seen += 1;
                let writes = if *seen >= 4096 {
                    BTreeMap::from([("result".to_string(), json!(*seen))])
                } else {
                    BTreeMap::from([("next".to_string(), json!(*seen))])
                };
                validate_contract(&invocation.contract, &writes)?;
                Ok(writes)
            }
        }

        let executor = Spinner {
            seen: Mutex::new(0),
        };
        let outputs = run_event_loop(
            &state,
            BTreeMap::from([("start".to_string(), json!(0))]),
            &executor,
        )
        .unwrap();
        assert_eq!(outputs["result"], json!(4096));
    }

    #[test]
    fn a_timer_with_no_period_fires_once_at_its_offset() {
        let state = verify(&timer_bytecode(3, 0)).unwrap();
        let executor = TimerExecutor {
            fired: Mutex::new(Vec::new()),
            // A one-shot ends on its own; nothing has to stop it.
            stop_after: 0,
        };

        let outputs = run_event_loop(&state, BTreeMap::new(), &executor).unwrap();

        // Once, at the offset — not at tag 0, and not again afterwards.
        assert_eq!(*executor.fired.lock().unwrap(), vec![3]);
        assert_eq!(outputs, BTreeMap::from([("note".into(), json!("tick"))]));
    }

    #[test]
    fn a_periodic_timer_re_arms_itself_at_every_period() {
        let state = verify(&timer_bytecode(0, 10)).unwrap();
        let executor = TimerExecutor {
            fired: Mutex::new(Vec::new()),
            // Well past the 1024 tags that used to end every run, so this also
            // says the bound is gone rather than merely raised.
            stop_after: 1500,
        };

        // A periodic timer has no end of its own. Nothing in the runtime
        // invents one, so it runs until the work does something about it.
        let error = run_event_loop(&state, BTreeMap::new(), &executor).unwrap_err();
        assert!(error.to_string().contains("enough"), "{error}");

        let fired = executor.fired.lock().unwrap().clone();
        assert_eq!(&fired[..4], &[0, 10, 20, 30], "fired at {fired:?}");
        assert_eq!(fired.len(), 1500, "kept its period the whole way");
        // Every firing is one period on from the last, all the way out.
        assert_eq!(*fired.last().unwrap(), 10 * 1499);
    }

    #[test]
    fn each_boundary_reports_a_changed_queue_as_the_pending_future() {
        type Queued = Vec<(u64, u64, Vec<String>)>;
        struct Queues(Mutex<Vec<Queued>>);
        impl TopologyObserver for Queues {
            fn queue_changed(&self, queued: &[(u64, u64, Vec<String>)]) {
                self.0.lock().unwrap().push(queued.to_vec());
            }
        }
        let state = verify(&timer_bytecode(5, 10)).unwrap();
        let executor = TimerExecutor {
            fired: Mutex::new(Vec::new()),
            stop_after: 3,
        };
        let observer = Queues(Mutex::new(Vec::new()));
        let _ = run_event_loop_observed(
            &state,
            BTreeMap::new(),
            &executor,
            &observer,
            Pace::Fast,
            None,
        );
        let tick = |at| (at, 0, vec!["t".to_string()]);
        // The empty start tag first, then each re-armed firing once: a
        // boundary whose queue did not change reports nothing.
        assert_eq!(
            *observer.0.lock().unwrap(),
            vec![
                vec![(0, 0, vec![]), tick(5)],
                vec![tick(5)],
                vec![tick(15)],
                vec![tick(25)],
            ]
        );
    }

    /// A clock that ticks every 10ns, and a reaction to `shutdown`.
    fn shutdown_bytecode(period: u64) -> Bytecode {
        serde_json::from_str(&format!(
            r#"{{
              "version": 1,
              "team": "Smoke",
              "instructions": [
                {{"op":"begin_plan","team":"Smoke"}},
                {{"op":"spawn_agent","name":"agent","backend":"Codex"}},
                {{"op":"define_port","kind":"output","name":"note","type":"string"}},
                {{"op":"declare_timer","name":"t","offset":5,"period":{period}}},
                {{"op":"declare_timer","name":"shutdown","offset":0,"period":0,"shutdown":true}},
                {{"op":"install_reaction","id":"reaction.0","agent":"agent","triggers":["t"],"effects":["note"],"contract":"note","prompt":"tick"}},
                {{"op":"install_reaction","id":"reaction.1","agent":"agent","triggers":["shutdown"],"effects":["note"],"contract":"note","prompt":"bye"}},
                {{"op":"commit_plan"}}
              ]
            }}"#
        ))
        .unwrap()
    }

    /// Records which trigger fired when, and asks to stop at a given firing.
    struct StopExecutor {
        fired: Mutex<Vec<(String, u64)>>,
        stop_at: usize,
    }

    impl ReactionExecutor for StopExecutor {
        fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
            let (trigger, at) = invocation.trigger_values.iter().next().unwrap();
            let count = {
                let mut fired = self.fired.lock().unwrap();
                fired.push((trigger.clone(), at.as_u64().unwrap()));
                fired.len()
            };
            let mut writes = BTreeMap::from([("note".into(), json!(trigger))]);
            if count == self.stop_at {
                writes.insert(crate::reaction::STOP.into(), json!(true));
            }
            Ok(writes)
        }
    }

    #[test]
    fn a_requested_stop_ends_the_run_after_one_shutdown_microstep() {
        let state = verify(&shutdown_bytecode(10)).unwrap();
        let executor = StopExecutor {
            fired: Mutex::new(Vec::new()),
            stop_at: 3,
        };
        // A periodic timer never ends on its own; the request is what ends it.
        let outputs = run_event_loop(&state, BTreeMap::new(), &executor).unwrap();
        let fired = executor.fired.lock().unwrap().clone();
        let at = |name: &str, time| (name.to_string(), time);
        assert_eq!(
            fired,
            vec![at("t", 5), at("t", 15), at("t", 25), at("shutdown", 25)]
        );
        assert_eq!(outputs["note"], json!("shutdown"));
    }

    #[test]
    fn a_run_that_runs_out_of_events_still_shuts_down() {
        let state = verify(&shutdown_bytecode(0)).unwrap();
        let executor = StopExecutor {
            fired: Mutex::new(Vec::new()),
            stop_at: 0,
        };
        run_event_loop(&state, BTreeMap::new(), &executor).unwrap();
        let fired = executor.fired.lock().unwrap().clone();
        assert_eq!(
            fired,
            vec![("t".to_string(), 5), ("shutdown".to_string(), 5)]
        );
    }

    #[test]
    fn a_stop_with_nothing_reacting_to_shutdown_ends_at_its_tag() {
        let state = verify(&timer_bytecode(0, 10)).unwrap();
        let executor = StopExecutor {
            fired: Mutex::new(Vec::new()),
            stop_at: 2,
        };
        run_event_loop(&state, BTreeMap::new(), &executor).unwrap();
        assert_eq!(executor.fired.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_timer_cannot_share_a_name_with_a_port_or_be_written_to() {
        let shadowing: Bytecode = serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Clash",
              "instructions": [
                {"op":"begin_plan","team":"Clash"},
                {"op":"define_port","kind":"input","name":"t","type":"int"},
                {"op":"declare_timer","name":"t","offset":1,"period":0},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap();
        let error = verify(&shadowing).unwrap_err().to_string();
        assert!(error.contains("a trigger has one name"), "{error}");

        let written: Bytecode = serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Written",
              "instructions": [
                {"op":"begin_plan","team":"Written"},
                {"op":"spawn_agent","name":"agent","backend":"Codex"},
                {"op":"define_port","kind":"input","name":"go","type":"int"},
                {"op":"declare_timer","name":"t","offset":1,"period":0},
                {"op":"install_reaction","id":"reaction.0","agent":"agent","triggers":["go"],"effects":["t"],"contract":"t","prompt":"x"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap();
        let error = verify(&written).unwrap_err().to_string();
        assert!(error.contains("cannot write to timer"), "{error}");
    }

    struct SuperdenseExecutor {
        calls: Mutex<Vec<String>>,
    }

    impl ReactionExecutor for SuperdenseExecutor {
        fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
            self.calls
                .lock()
                .unwrap()
                .push(invocation.reaction_id.clone());
            let writes = match invocation.reaction_id.as_str() {
                "reaction.0" => {
                    BTreeMap::from([("connected".into(), json!(7)), ("fixed".into(), json!(7))])
                }
                "reaction.1" => BTreeMap::from([("fixed_result".into(), json!(7))]),
                "reaction.2" => BTreeMap::from([("connected_result".into(), json!(7))]),
                "reaction.3" => BTreeMap::from([("relayed_result".into(), json!(7))]),
                other => panic!("unexpected reaction {other}"),
            };
            validate_contract(&invocation.contract, &writes)?;
            Ok(writes)
        }
    }

    #[test]
    fn fixed_and_connection_delays_order_reactions_by_timestamp() {
        let bytecode: Bytecode = serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Superdense",
              "instructions": [
                {"op":"begin_plan","team":"Superdense"},
                {"op":"spawn_agent","name":"producer","backend":"Codex"},
                {"op":"spawn_agent","name":"fixed_consumer","backend":"Codex"},
                {"op":"spawn_agent","name":"connected_consumer","backend":"Codex"},
                {"op":"define_port","kind":"input","name":"start","type":"int"},
                {"op":"define_port","kind":"output","name":"fixed_result","type":"int"},
                {"op":"define_port","kind":"output","name":"connected_result","type":"int"},
                {"op":"define_port","kind":"output","name":"relayed_result","type":"int"},
                {"op":"define_port","kind":"input","name":"relayed","type":"int"},
                {"op":"define_port","kind":"action","name":"fixed","type":"int","delay":2},
                {"op":"define_port","kind":"action","name":"connected","type":"int"},
                {"op":"connect_ports","source":"connected_result","target":"relayed","delay":3},
                {"op":"install_reaction","id":"reaction.0","agent":"producer","triggers":["start"],"effects":["connected","fixed"],"contract":"connected , fixed","prompt":"produce"},
                {"op":"install_reaction","id":"reaction.1","agent":"fixed_consumer","triggers":["fixed"],"effects":["fixed_result"],"contract":"fixed_result","prompt":"fixed"},
                {"op":"install_reaction","id":"reaction.2","agent":"connected_consumer","triggers":["connected"],"effects":["connected_result"],"contract":"connected_result","prompt":"connected"},
                {"op":"install_reaction","id":"reaction.3","agent":"connected_consumer","triggers":["relayed"],"effects":["relayed_result"],"contract":"relayed_result","prompt":"relayed"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap();
        let state = verify(&bytecode).unwrap();
        let executor = SuperdenseExecutor {
            calls: Mutex::new(Vec::new()),
        };
        let outputs = run_event_loop(
            &state,
            BTreeMap::from([("start".into(), json!(7))]),
            &executor,
        )
        .unwrap();

        assert_eq!(
            outputs,
            BTreeMap::from([
                ("connected_result".into(), json!(7)),
                ("fixed_result".into(), json!(7)),
                ("relayed_result".into(), json!(7)),
            ])
        );
        // `connected` lands a microstep later at (0, 1), `fixed` at (2, 0),
        // and `connected_result` reaches `relayed` 3ns on, at (3, 0).
        assert_eq!(
            *executor.calls.lock().unwrap(),
            vec!["reaction.0", "reaction.2", "reaction.1", "reaction.3"]
        );

        // Delays are where a re-implementation would drift first: a fixed port
        // delay and a connection delay both move a tag, and the projection has
        // to move it the same way. It shares `enqueue_event` with the loop so
        // that it cannot, and this is what says so.
        let real = tags_of_a_real_run(
            &state,
            BTreeMap::from([("start".into(), json!(7))]),
            &SuperdenseExecutor {
                calls: Mutex::new(Vec::new()),
            },
        );
        assert_eq!(timeline_tags(&state, &["start"]), real);
    }

    struct OrTriggerExecutor {
        invocations: Mutex<Vec<InvocationSpec>>,
    }

    impl ReactionExecutor for OrTriggerExecutor {
        fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
            self.invocations.lock().unwrap().push(invocation);
            Ok(BTreeMap::from([("hired".to_string(), json!(true))]))
        }
    }

    #[test]
    fn reaction_fires_when_any_declared_trigger_is_present() {
        let mut state = hr_state();
        state.reactions.retain(|id, _| id.as_str() == "reaction.3");
        let executor = OrTriggerExecutor {
            invocations: Mutex::new(Vec::new()),
        };

        let outputs = run_event_loop(
            &state,
            BTreeMap::from([("opinion1".into(), json!("strong engineer"))]),
            &executor,
        )
        .unwrap();

        assert_eq!(outputs, BTreeMap::from([("hired".into(), json!(true))]));
        let invocations = executor.invocations.lock().unwrap();
        assert_eq!(invocations.len(), 1);
        assert_eq!(
            invocations[0].trigger_values,
            BTreeMap::from([("opinion1".into(), json!("strong engineer"))])
        );
    }

    #[test]
    fn reaction_fires_once_when_multiple_triggers_share_a_tag() {
        let mut state = hr_state();
        state.reactions.retain(|id, _| id.as_str() == "reaction.3");
        let executor = OrTriggerExecutor {
            invocations: Mutex::new(Vec::new()),
        };

        run_event_loop(
            &state,
            BTreeMap::from([
                ("opinion1".into(), json!("strong engineer")),
                ("opinion2".into(), json!("good judgment")),
            ]),
            &executor,
        )
        .unwrap();

        let invocations = executor.invocations.lock().unwrap();
        assert_eq!(invocations.len(), 1);
        assert_eq!(invocations[0].trigger_values.len(), 2);
    }

    #[test]
    fn absent_trigger_interpolation_is_explicit() {
        let values = BTreeMap::from([("left".into(), json!("ready"))]);
        assert_eq!(
            render_prompt("left=$(left), right=$(right)", &values).unwrap(),
            "left=ready, right=<absent>"
        );
    }

    fn independent_team_reactions() -> VmState {
        let mut state = hr_state();
        state
            .reactions
            .retain(|id, _| matches!(id.as_str(), "reaction.1" | "reaction.2"));
        state
    }

    #[test]
    fn different_agents_share_files_in_prompt_definition_order() {
        struct Files {
            path: PathBuf,
            active: std::sync::atomic::AtomicBool,
            order: Mutex<Vec<String>>,
        }
        impl ReactionExecutor for Files {
            fn invoke(&self, spec: InvocationSpec) -> Result<BTreeMap<String, Value>> {
                use std::sync::atomic::Ordering;
                assert!(
                    !self.active.swap(true, Ordering::SeqCst),
                    "same-team invocations overlap"
                );
                self.order.lock().unwrap().push(spec.reaction_id.clone());
                if spec.reaction_id == "reaction.2" {
                    thread::sleep(Duration::from_millis(20));
                    fs::write(&self.path, "first invocation finished")?;
                } else {
                    assert_eq!(fs::read_to_string(&self.path)?, "first invocation finished");
                }
                self.active.store(false, Ordering::SeqCst);
                Ok(BTreeMap::new())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let executor = Files {
            path: dir.path().join("artifact"),
            active: std::sync::atomic::AtomicBool::new(false),
            order: Mutex::new(Vec::new()),
        };
        let mut state = independent_team_reactions();
        // Key/agent names must not determine order: the definition index does.
        state.reactions.get_mut("reaction.1").unwrap().order = 30;
        state.reactions.get_mut("reaction.2").unwrap().order = 20;
        run_event_loop(
            &state,
            BTreeMap::from([("triage".into(), json!("ready"))]),
            &executor,
        )
        .unwrap();
        assert_eq!(
            *executor.order.lock().unwrap(),
            vec!["reaction.2", "reaction.1"]
        );
    }

    #[test]
    fn separate_team_instances_can_still_execute_in_parallel() {
        struct Parallel {
            entered: Mutex<usize>,
            ready: std::sync::Condvar,
        }
        impl ReactionExecutor for Parallel {
            fn invoke(&self, _: InvocationSpec) -> Result<BTreeMap<String, Value>> {
                let mut count = self.entered.lock().unwrap();
                *count += 1;
                self.ready.notify_all();
                let (count, _) = self
                    .ready
                    .wait_timeout_while(count, Duration::from_secs(5), |count| *count < 2)
                    .unwrap();
                anyhow::ensure!(*count == 2, "separate instances were serialized");
                Ok(BTreeMap::new())
            }
        }
        let mut state = independent_team_reactions();
        state.reactions.get_mut("reaction.1").unwrap().instance = "parent".into();
        state.reactions.get_mut("reaction.2").unwrap().instance = "parent.child".into();
        let executor = Parallel {
            entered: Mutex::new(0),
            ready: std::sync::Condvar::new(),
        };
        run_event_loop(
            &state,
            BTreeMap::from([("triage".into(), json!("ready"))]),
            &executor,
        )
        .unwrap();
    }

    #[test]
    fn instance_order_uses_a_linear_chain_even_with_shared_agents_and_effects() {
        let mut state = independent_team_reactions();
        let template = state.reactions["reaction.1"].clone();
        state.reactions.clear();
        let count = 128;
        let ids: Vec<_> = (0..count)
            .map(|order| format!("reaction.{}", count - order))
            .collect();
        for (order, id) in ids.iter().enumerate() {
            let mut reaction = template.clone();
            reaction.order = order;
            state.reactions.insert(id.clone(), reaction);
        }
        // All reactions share an agent and an action effect, which must not
        // reintroduce redundant same-instance ordering edges.
        let edge_count: usize = ids.iter().map(|id| must_follow(&state, id).len()).sum();
        assert_eq!(edge_count, count - 1);
        assert_eq!(
            precedence_layers(&state).unwrap(),
            ids.iter().map(|id| vec![id.clone()]).collect::<Vec<_>>()
        );
        reject_causality_loops(&state).unwrap();

        // A backwards data dependency still closes a cycle through the chain,
        // even when the source and consumer are not adjacent definitions.
        state.ports.get_mut("opinion1").unwrap().kind = PortKind::Input;
        for reaction in state.reactions.values_mut() {
            reaction.effects.clear();
        }
        state
            .reactions
            .get_mut(ids.last().unwrap())
            .unwrap()
            .effects = vec!["opinion1".into()];
        state.reactions.get_mut(&ids[0]).unwrap().triggers = vec!["opinion1".into()];
        assert!(precedence_layers(&state).is_err());
        assert!(reject_causality_loops(&state).is_err());
    }

    #[test]
    fn backwards_same_tag_dependency_conflicts_with_team_definition_order() {
        let mut state = independent_team_reactions();
        state.ports.get_mut("opinion2").unwrap().kind = PortKind::Input;
        state.reactions.get_mut("reaction.1").unwrap().triggers = vec!["opinion2".into()];
        assert!(precedence_layers(&state).is_err());
        assert!(reject_causality_loops(&state).is_err());
    }

    #[test]
    fn precedence_orders_overlapping_effects_and_same_agent() {
        let mut state = hr_state();
        state.reactions.get_mut("reaction.2").unwrap().effects = vec!["opinion1".into()];
        state.reactions.get_mut("reaction.2").unwrap().agent = "reviewer1".into();
        assert!(must_follow(&state, "reaction.1").contains("reaction.2"));

        let layers = precedence_layers(&state).unwrap();
        let layer_of = |id: &str| {
            layers
                .iter()
                .position(|layer| layer.iter().any(|entry| entry == id))
                .unwrap()
        };
        assert!(layer_of("reaction.1") < layer_of("reaction.2"));
    }

    /// Two agents of one instance and the state they share. Each reaction
    /// triggers on `go` and on `again`, which the first raises once, so the
    /// run has two tags.
    fn shared_notes_bytecode() -> Bytecode {
        serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Shared",
              "instructions": [
                {"op":"begin_plan","team":"Shared"},
                {"op":"declare_instance","name":"t","parent":"","team":"T"},
                {"op":"spawn_agent","instance":"t","name":"t.a","backend":"stub"},
                {"op":"spawn_agent","instance":"t","name":"t.b","backend":"stub"},
                {"op":"define_port","instance":"t","kind":"input","name":"t.go","type":"int"},
                {"op":"define_port","instance":"t","kind":"action","name":"t.again","type":"int"},
                {"op":"declare_state","instance":"t","name":"t.notes","type":"string","initial":""},
                {"op":"install_reaction","instance":"t","id":"t.reaction.0","agent":"t.a",
                  "triggers":["t.go","t.again"],"effects":["t.again"],
                  "contract":"t.again ?","prompt":"a reads [$(t.notes)]"},
                {"op":"install_reaction","instance":"t","id":"t.reaction.1","agent":"t.b",
                  "triggers":["t.go","t.again"],"effects":[],
                  "contract":"","prompt":"b reads [$(t.notes)]"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap()
    }

    /// Answers each invocation through the registry, the way an agent in a
    /// pane does over MCP: it writes the state by its bare name and
    /// completes. Pauses the run from inside the first invocation when given
    /// a deployment directory.
    struct NoteTakers {
        registry: InvocationRegistry,
        prompts: Mutex<Vec<String>>,
        pause: Option<PathBuf>,
    }
    impl ReactionExecutor for NoteTakers {
        fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
            let record = invocation_record("Shared", &invocation)?;
            let turn = {
                let mut prompts = self.prompts.lock().unwrap();
                prompts.push(record.prompt.clone());
                prompts.len()
            };
            if let (1, Some(dir)) = (turn, &self.pause) {
                deploy::request(dir, ControlOp::Pause).unwrap();
            }
            let completion = self.registry.register(record)?;
            let agent = invocation.agent.clone();
            let who = agent.trim_start_matches("t.");
            self.registry.execute(
                "Shared",
                &agent,
                None,
                InvocationCommand::SetState(SetStateArgs {
                    task_id: invocation.id,
                    name: "notes".into(),
                    value: json!(format!("{who} was here")),
                }),
            )?;
            if invocation.trigger_values.contains_key("t.go") && who == "a" {
                self.registry.execute(
                    "Shared",
                    &agent,
                    None,
                    InvocationCommand::SetPort(SetPortArgs {
                        task_id: invocation.id,
                        port: "again".into(),
                        value: json!(1),
                    }),
                )?;
            }
            self.registry.execute(
                "Shared",
                &agent,
                None,
                InvocationCommand::Complete(CompleteArgs {
                    task_id: invocation.id,
                    keep: vec![],
                }),
            )?;
            let writes = completion.try_recv()?;
            self.registry.remove(&invocation.id);
            Ok(writes)
        }
    }

    /// Every task of an instance reads its state in the prompt and writes it
    /// with `omar_set_state`, no contract saying so: a later task sees it at
    /// the same tag, the next tag sees it, and a pause and resume keep it.
    #[test]
    fn tasks_share_their_instances_state() {
        let state = verify(&shared_notes_bytecode()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let first = NoteTakers {
            registry: InvocationRegistry::default(),
            prompts: Mutex::new(Vec::new()),
            pause: Some(dir.path().to_path_buf()),
        };
        let end = run_event_loop_controlled(
            &state,
            LoopStart::Fresh(BTreeMap::from([("t.go".to_string(), json!(1))])),
            &first,
            &NoopTopologyObserver,
            Pace::Fast,
            Some(dir.path()),
            Some(&Recorder::new()),
        )
        .unwrap();
        let LoopEnd::Paused(captured) = end else {
            panic!("the pause request was not honoured");
        };
        // `b` is declared after `a`, so it runs after it and reads its write.
        assert_eq!(
            *first.prompts.lock().unwrap(),
            ["a reads []", "b reads [a was here]"]
        );
        assert_eq!(captured.state_vars["t.notes"], json!("b was here"));

        deploy::clear_stop(dir.path()).unwrap();
        let second = NoteTakers {
            registry: InvocationRegistry::default(),
            prompts: Mutex::new(Vec::new()),
            pause: None,
        };
        let end = run_event_loop_controlled(
            &state,
            LoopStart::Resume(captured),
            &second,
            &NoopTopologyObserver,
            Pace::Fast,
            Some(dir.path()),
            Some(&Recorder::new()),
        )
        .unwrap();
        let LoopEnd::Completed(settled) = end else {
            panic!("the resumed run should finish");
        };
        // The next tag, in a fresh process, starts from what the last one left.
        assert_eq!(
            *second.prompts.lock().unwrap(),
            ["a reads [b was here]", "b reads [a was here]"]
        );
        assert_eq!(settled.state_vars["t.notes"], json!("b was here"));
    }

    /// A retry's restart and an answer are decided under one lock: an
    /// answered invocation is not restarted, and while one is being handed
    /// to a new worker no call may answer it, so the old worker's late
    /// answer and buffered writes never reach the run.
    #[test]
    fn a_restart_and_an_answer_cannot_both_win() {
        let registry = InvocationRegistry::default();
        let record = |id| InvocationRecord {
            id,
            team: "T".into(),
            agent: "t.a".into(),
            contract: "t.out".into(),
            allowed_effects: BTreeMap::from([("t.out".into(), "string".into())]),
            ..Default::default()
        };
        let call = |id, command| registry.execute("T", "t.a", None, command).map(|_| id);
        let set = |id: u64, value: &str| {
            call(
                id,
                InvocationCommand::SetPort(SetPortArgs {
                    task_id: id,
                    port: "t.out".into(),
                    value: json!(value),
                }),
            )
        };
        let complete = |id: u64| {
            call(
                id,
                InvocationCommand::Complete(CompleteArgs {
                    task_id: id,
                    keep: Vec::new(),
                }),
            )
        };

        let stalled = registry.register(record(1)).unwrap();
        set(1, "old").unwrap();
        assert!(registry.restarting(&1).unwrap());
        let refused = complete(1).unwrap_err().to_string();
        assert!(
            refused.contains("being handed to a new worker"),
            "{refused}"
        );
        assert!(set(1, "late").is_err());
        registry.restarted(&1, None).unwrap();
        set(1, "new").unwrap();
        complete(1).unwrap();
        // The old worker's buffered write was dropped with it.
        assert_eq!(stalled.recv().unwrap()["t.out"], json!("new"));

        let answered = registry.register(record(2)).unwrap();
        set(2, "done").unwrap();
        complete(2).unwrap();
        assert!(!registry.restarting(&2).unwrap());
        assert_eq!(answered.recv().unwrap()["t.out"], json!("done"));
    }

    /// A task's state write goes through `omar_set_state`, never
    /// `omar_set_port`; it is checked like an effect's, stays private until
    /// completion, and reaches only its own instance's state. The agent is
    /// told what the state holds, in its message and by `omar_pending`.
    #[test]
    fn a_tasks_state_write_is_checked_and_scoped_to_its_instance() {
        let registry = InvocationRegistry::default();
        let record = InvocationRecord {
            id: 9,
            team: "Shared".into(),
            agent: "t.a".into(),
            reaction: "t.reaction.0".into(),
            contract: "t.out".into(),
            allowed_effects: BTreeMap::from([("t.out".into(), "string".into())]),
            state_values: BTreeMap::from([("t.notes".into(), json!("old"))]),
            state_types: BTreeMap::from([("t.notes".into(), "string".into())]),
            ..Default::default()
        };
        let completion = registry.register(record).unwrap();
        let set_port = |port: &str, value: Value| {
            registry.execute(
                "Shared",
                "t.a",
                None,
                InvocationCommand::SetPort(SetPortArgs {
                    task_id: 9,
                    port: port.into(),
                    value,
                }),
            )
        };
        let set = |name: &str, value: Value| {
            registry.execute(
                "Shared",
                "t.a",
                None,
                InvocationCommand::SetState(SetStateArgs {
                    task_id: 9,
                    name: name.into(),
                    value,
                }),
            )
        };
        let pending = registry
            .execute("Shared", "t.a", None, InvocationCommand::Pending)
            .unwrap();
        assert_eq!(pending["pending"][0]["state"]["t.notes"], json!("old"));
        assert_eq!(
            pending["pending"][0]["state_types"]["t.notes"],
            json!("string")
        );
        // State is not a port, and the refusal names the tool that sets it.
        for name in ["notes", "t.notes"] {
            let refused = set_port(name, json!("x")).unwrap_err();
            assert!(
                format!("{refused:#}").contains("omar_set_state"),
                "{refused:#}"
            );
        }
        // Nor is a port state.
        assert!(set("out", json!("x")).is_err());
        let wrong = set("notes", json!(3)).unwrap_err();
        assert!(format!("{wrong:#}").contains("invalid value"), "{wrong:#}");
        // Another instance's state is not this invocation's to write.
        let elsewhere = set("u.notes", json!("x")).unwrap_err();
        assert!(
            format!("{elsewhere:#}").contains("t.notes"),
            "{elsewhere:#}"
        );
        set("notes", json!("new")).unwrap();
        set_port("out", json!("done")).unwrap();
        assert!(completion.try_recv().is_err(), "private until complete");
        registry
            .execute(
                "Shared",
                "t.a",
                None,
                InvocationCommand::Complete(CompleteArgs {
                    task_id: 9,
                    keep: vec![],
                }),
            )
            .unwrap();
        let writes = completion.try_recv().unwrap();
        assert_eq!(writes["t.notes"], json!("new"));
        assert_eq!(writes["t.out"], json!("done"));

        let spec = InvocationSpec {
            id: 9,
            reaction_id: "t.reaction.0".into(),
            agent: "t.a".into(),
            trigger_values: BTreeMap::new(),
            allowed_effects: BTreeMap::new(),
            effect_names: BTreeMap::new(),
            types: BTreeMap::new(),
            state_values: BTreeMap::from([("t.notes".into(), json!("old"))]),
            state_types: BTreeMap::from([("t.notes".into(), "string".into())]),
            contexts: BTreeMap::new(),
            context_names: BTreeSet::new(),
            contract: String::new(),
            prompt: "Notes: $(t.notes)".into(),
            within: None,
            deadline_handler: Default::default(),
            expired: None,
            check: None,
            workspace: None,
            tag: Tag::default(),
        };
        let record = invocation_record("Shared", &spec).unwrap();
        assert_eq!(record.prompt, "Notes: old");
        let message = invocation_message(&spec, &record.prompt, false).unwrap();
        assert!(
            message.contains("state: {\"t.notes\":\"old\"}\n"),
            "{message}"
        );
        assert!(
            message.contains("change any of it with omar_set_state"),
            "{message}"
        );
    }

    /// `t.a` and `t.b` wait for each other. A value for one of them, or a timer
    /// on the way, starts both.
    #[test]
    fn a_program_whose_tasks_never_start_is_refused() {
        let program = |timer: bool| {
            let mut instructions = vec![
                json!({"op": "begin_plan", "team": "Loop"}),
                json!({"op": "declare_instance", "name": "t", "parent": "", "team": "T"}),
                json!({"op": "spawn_agent", "instance": "t", "name": "t.a", "backend": "stub"}),
                json!({"op": "spawn_agent", "instance": "t", "name": "t.b", "backend": "stub"}),
                json!({"op": "declare_timer", "instance": "t", "name": "t.start", "offset": 1, "period": 0}),
            ];
            for (name, kind) in [
                ("t.ask", "input"),
                ("t.draft", "output"),
                ("t.next", "input"),
                ("t.note", "output"),
            ] {
                instructions.push(json!({"op": "define_port", "instance": "t", "kind": kind, "name": name, "type": "string"}));
            }
            let first = if timer {
                vec!["t.start", "t.ask"]
            } else {
                vec!["t.ask"]
            };
            instructions.extend([
                json!({"op": "connect_ports", "source": "t.draft", "target": "t.next"}),
                json!({"op": "connect_ports", "source": "t.note", "target": "t.ask", "delay": 0}),
                json!({"op": "install_reaction", "instance": "t", "id": "t.reaction.0", "agent": "t.a",
                    "triggers": first, "effects": ["t.draft"], "contract": "t.draft", "prompt": "Write."}),
                json!({"op": "install_reaction", "instance": "t", "id": "t.reaction.1", "agent": "t.b",
                    "triggers": ["t.next"], "effects": ["t.note"], "contract": "t.note", "prompt": "Review."}),
                json!({"op": "commit_plan"}),
            ]);
            let bytecode = json!({"version": 1, "team": "Loop", "instructions": instructions});
            verify(&serde_json::from_value(bytecode).unwrap()).unwrap()
        };
        let refused = check_tasks_start(&program(false), &BTreeMap::new()).unwrap_err();
        assert!(
            refused
                .to_string()
                .starts_with("these tasks never start: 't.a' on t.ask; 't.b' on t.next. "),
            "{refused}"
        );
        let seeded = BTreeMap::from([("t.ask".to_string(), json!("Begin."))]);
        check_tasks_start(&program(false), &seeded).unwrap();
        check_tasks_start(&program(true), &BTreeMap::new()).unwrap();
        // So does an event from outside the run.
        let mut outside = program(false);
        outside.ports.get_mut("t.ask").unwrap().physical = true;
        check_tasks_start(&outside, &BTreeMap::new()).unwrap();
    }

    /// Three agents of one instance; `a` and `b` share the context `ops`,
    /// `c` does not. All run at the one tag `go` arrives, in that order.
    fn shared_context_bytecode() -> Bytecode {
        serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Ctx",
              "instructions": [
                {"op":"begin_plan","team":"Ctx"},
                {"op":"declare_instance","name":"t","parent":"","team":"T"},
                {"op":"spawn_agent","instance":"t","name":"t.a","backend":"stub"},
                {"op":"spawn_agent","instance":"t","name":"t.b","backend":"stub"},
                {"op":"spawn_agent","instance":"t","name":"t.c","backend":"stub"},
                {"op":"define_port","instance":"t","kind":"input","name":"t.go","type":"int"},
                {"op":"declare_state","instance":"t","name":"t.ops","type":"string","initial":"",
                  "agents":["t.a","t.b"],"directive":"List decisions, newest last."},
                {"op":"install_reaction","instance":"t","id":"t.reaction.0","agent":"t.a",
                  "triggers":["t.go"],"effects":[],"contract":"","prompt":"Plan."},
                {"op":"install_reaction","instance":"t","id":"t.reaction.1","agent":"t.b",
                  "triggers":["t.go"],"effects":[],"contract":"","prompt":"Build."},
                {"op":"install_reaction","instance":"t","id":"t.reaction.2","agent":"t.c",
                  "triggers":["t.go"],"effects":[],"contract":"","prompt":"Review."},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap()
    }

    /// Answers through the registry as an agent does over MCP. `a` records a
    /// decision in the context; `b` first tries to complete without touching
    /// it, then keeps it; `c` shares none. Each one's pending entry, message
    /// and refusals are kept.
    struct ContextKeepers {
        registry: InvocationRegistry,
        seen: Mutex<Vec<(String, Value, String)>>,
        refusals: Mutex<Vec<String>>,
    }
    impl ReactionExecutor for ContextKeepers {
        fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
            let record = invocation_record("Ctx", &invocation)?;
            let message = invocation_message(&invocation, &record.prompt, false)?;
            let completion = self.registry.register(record)?;
            let agent = invocation.agent.clone();
            let pending = self
                .registry
                .execute("Ctx", &agent, None, InvocationCommand::Pending)?;
            self.seen
                .lock()
                .unwrap()
                .push((agent.clone(), pending["pending"][0].clone(), message));
            let complete = |keep: &[&str]| {
                self.registry.execute(
                    "Ctx",
                    &agent,
                    None,
                    InvocationCommand::Complete(CompleteArgs {
                        task_id: invocation.id,
                        keep: keep.iter().map(|k| k.to_string()).collect(),
                    }),
                )
            };
            let refused = |result: Result<Value>| {
                let error = result.expect_err("completion should be refused");
                self.refusals.lock().unwrap().push(format!("{error:#}"));
            };
            match agent.as_str() {
                "t.a" => {
                    refused(complete(&[]));
                    self.registry.execute(
                        "Ctx",
                        &agent,
                        None,
                        InvocationCommand::SetState(SetStateArgs {
                            task_id: invocation.id,
                            name: "ops".into(),
                            value: json!("Use SQLite."),
                        }),
                    )?;
                    complete(&[])?;
                }
                "t.b" => {
                    refused(complete(&["style"]));
                    complete(&["ops"])?;
                }
                _ => {
                    refused(complete(&["ops"]));
                    complete(&[])?;
                }
            }
            let writes = completion.try_recv()?;
            self.registry.remove(&invocation.id);
            Ok(writes)
        }
    }

    /// A context reaches the tasks of the agents that share it in the
    /// invocation itself — a `contexts:` header line and `omar_pending` —
    /// and the prompt is the program's own. Completion is refused until each
    /// shared context is set or kept, and the invocation stays open to fix
    /// that; what one writes reaches the next. An agent that does not share
    /// it sees it only as the team's state, and cannot keep it.
    #[test]
    fn a_context_is_handed_to_its_agents_and_kept_by_them() {
        let state = verify(&shared_context_bytecode()).unwrap();
        let keepers = ContextKeepers {
            registry: InvocationRegistry::default(),
            seen: Mutex::new(Vec::new()),
            refusals: Mutex::new(Vec::new()),
        };
        let end = run_event_loop_controlled(
            &state,
            LoopStart::Fresh(BTreeMap::from([("t.go".to_string(), json!(1))])),
            &keepers,
            &NoopTopologyObserver,
            Pace::Fast,
            None,
            Some(&Recorder::new()),
        )
        .unwrap();
        let LoopEnd::Completed(settled) = end else {
            panic!("the run should finish");
        };
        assert_eq!(settled.state_vars["t.ops"], json!("Use SQLite."));
        let seen = keepers.seen.lock().unwrap();
        let [(_, a, a_message), (_, b, b_message), (_, c, c_message)] = &seen[..] else {
            panic!("expected three invocations, got {}", seen.len());
        };
        // The prompt is exactly the program's; the context is data beside it.
        assert_eq!(a["prompt"], json!("Plan."));
        assert_eq!(
            a["contexts"]["t.ops"],
            json!({"directive": "List decisions, newest last.", "value": ""})
        );
        assert!(
            a_message.contains(
                "contexts: {\"t.ops\":{\"directive\":\"List decisions, newest last.\",\"value\":\"\"}}\n"
            ),
            "{a_message}"
        );
        assert!(
            a_message.contains("before omar_complete, set it to its full updated text with omar_set_state, or pass it in omar_complete's keep list"),
            "{a_message}"
        );
        // `b` runs after `a` at the same tag, so it starts from `a`'s note.
        assert_eq!(b["prompt"], json!("Build."));
        assert_eq!(b["contexts"]["t.ops"]["value"], json!("Use SQLite."));
        // Set out on its own line, so not repeated as state.
        for message in [a_message, b_message] {
            assert!(!message.contains("state: "), "{message}");
        }
        // `c` shares no context: nothing to keep, and `ops` is just the
        // team's state, which every task may read.
        assert_eq!(c["prompt"], json!("Review."));
        assert_eq!(c["contexts"], json!({}));
        assert!(!c_message.contains("contexts: "), "{c_message}");
        assert!(
            c_message.contains("state: {\"t.ops\":\"Use SQLite.\"}\n"),
            "{c_message}"
        );
        let refusals = keepers.refusals.lock().unwrap();
        assert_eq!(
            refusals[0],
            "not complete: set `ops` with omar_set_state, or keep it: omar_complete(task_id, keep: [\"ops\"])"
        );
        assert!(
            refusals[1].contains(
                "keep names 'style', which is not a context this task shares; it shares: ops"
            ),
            "{}",
            refusals[1]
        );
        assert!(
            refusals[2].contains("keep names 'ops', but this task shares no context"),
            "{}",
            refusals[2]
        );
    }

    /// A context write over the limit is refused by `omar_set_state` with what
    /// to do about it, whoever writes it; one at the limit is taken.
    #[test]
    fn a_context_write_over_its_limit_is_refused() {
        let registry = InvocationRegistry::default();
        let completion = registry
            .register(InvocationRecord {
                id: 12,
                team: "Ctx".into(),
                agent: "t.c".into(),
                reaction: "t.reaction.2".into(),
                state_types: BTreeMap::from([("t.ops".into(), "string".into())]),
                context_names: BTreeSet::from(["t.ops".to_string()]),
                ..Default::default()
            })
            .unwrap();
        let set = |value: String| {
            registry.execute(
                "Ctx",
                "t.c",
                None,
                InvocationCommand::SetState(SetStateArgs {
                    task_id: 12,
                    name: "ops".into(),
                    value: json!(value),
                }),
            )
        };
        let refused = set("x".repeat(CONTEXT_LIMIT + 1)).unwrap_err();
        assert!(
            format!("{refused:#}").contains("over its 16384-byte limit; condense it"),
            "{refused:#}"
        );
        set("x".repeat(CONTEXT_LIMIT)).unwrap();
        registry
            .execute(
                "Ctx",
                "t.c",
                None,
                InvocationCommand::Complete(CompleteArgs {
                    task_id: 12,
                    keep: vec![],
                }),
            )
            .unwrap();
        assert_eq!(
            completion.try_recv().unwrap()["t.ops"]
                .as_str()
                .unwrap()
                .len(),
            CONTEXT_LIMIT
        );
    }

    /// A context is text, shared by agents of its own instance.
    #[test]
    fn a_context_must_be_text_shared_by_its_own_agents() {
        let with = |declaration: &str| {
            let mut bytecode = shared_context_bytecode();
            let at = bytecode
                .instructions
                .iter()
                .position(|i| matches!(i, Instruction::DeclareState { .. }))
                .unwrap();
            bytecode.instructions[at] = serde_json::from_str(declaration).unwrap();
            verify(&bytecode).map(|_| ()).unwrap_err().to_string()
        };
        assert!(with(r#"{"op":"declare_state","instance":"t","name":"t.ops","type":"int","initial":0,"agents":["t.a"]}"#)
            .contains("a context is a string"));
        assert!(with(r#"{"op":"declare_state","instance":"t","name":"t.ops","type":"string","initial":"","agents":["t.z"]}"#)
            .contains("not an agent of its instance"));
    }

    #[test]
    fn integer_task_ids_are_exact_and_owned_by_the_caller() {
        let registry = InvocationRegistry::default();
        let record = InvocationRecord {
            id: 7,
            team: "Desk".into(),
            agent: "worker".into(),
            reaction: "reaction.0".into(),
            contract: "answer".into(),
            allowed_effects: BTreeMap::from([("answer".into(), "string".into())]),
            trigger_values: BTreeMap::new(),
            prompt: "answer".into(),
            writes: BTreeMap::new(),
            completed: false,
            ..Default::default()
        };
        let completion = registry.register(record.clone()).unwrap();
        let set = |id| {
            InvocationCommand::SetPort(SetPortArgs {
                task_id: id,
                port: "answer".into(),
                value: json!("hello"),
            })
        };
        // Even with only one pending task, an incorrect ID is never guessed.
        assert!(registry.execute("Desk", "worker", None, set(8)).is_err());
        assert!(registry
            .execute(
                "Desk",
                "worker",
                None,
                InvocationCommand::Complete(CompleteArgs {
                    task_id: 8,
                    keep: vec![]
                })
            )
            .is_err());
        // A real ID is not a credential: both commands still check ownership.
        for (team, agent) in [("Desk", "other"), ("Other", "worker")] {
            assert!(registry.execute(team, agent, None, set(7)).is_err());
            assert!(registry
                .execute(
                    team,
                    agent,
                    None,
                    InvocationCommand::Complete(CompleteArgs {
                        task_id: 7,
                        keep: vec![]
                    })
                )
                .is_err());
        }
        let pending = registry
            .execute("Desk", "worker", None, InvocationCommand::Pending)
            .unwrap();
        assert_eq!(pending["pending"][0]["task_id"], json!(7));
        assert!(pending["pending"][0].get("invocation_id").is_none());
        // Multiple pending tasks remain individually addressable.
        let second = registry
            .register(InvocationRecord { id: 8, ..record })
            .unwrap();
        registry.execute("Desk", "worker", None, set(7)).unwrap();
        registry
            .execute(
                "Desk",
                "worker",
                None,
                InvocationCommand::Complete(CompleteArgs {
                    task_id: 7,
                    keep: vec![],
                }),
            )
            .unwrap();
        assert_eq!(completion.try_recv().unwrap()["answer"], json!("hello"));
        assert!(second.try_recv().is_err());
        registry.remove(&7);
        assert!(registry.execute("Desk", "worker", None, set(7)).is_err());
    }

    #[test]
    fn task_ids_are_json_integers_and_not_legacy_strings() {
        let valid = json!({"task_id": 7, "port": "answer", "value": "hello"});
        assert_eq!(
            serde_json::from_value::<SetPortArgs>(valid)
                .unwrap()
                .task_id,
            7
        );
        for id in [json!("7"), json!(7.5), json!(-1), Value::Null] {
            assert!(serde_json::from_value::<SetPortArgs>(
                json!({"task_id": id, "port": "answer", "value": "hello"})
            )
            .is_err());
            assert!(serde_json::from_value::<CompleteArgs>(json!({"task_id": id})).is_err());
        }
        assert!(
            serde_json::from_value::<CompleteArgs>(json!({"invocation_id": "old-uuid"})).is_err()
        );
        let first = next_task_id().unwrap();
        let second = next_task_id().unwrap();
        assert!(first > 0 && second > first && second < (1_u64 << 53));
    }

    #[test]
    fn reactive_scoped_port_writes_are_last_writer_wins() {
        let server = InvocationServer::start().unwrap();
        let context = TopologyMcpContext {
            team: "Demo".into(),
            agent: "worker".into(),
            endpoint: server.endpoint.clone(),
            token: server.token.clone(),
            effect_schemas: Default::default(),
            attempt: None,
            run: None,
        };
        let record = InvocationRecord {
            id: 1,
            team: "Demo".into(),
            agent: "worker".into(),
            reaction: "reaction.0".into(),
            contract: "opinion".into(),
            allowed_effects: BTreeMap::from([("opinion".into(), "string".into())]),
            trigger_values: BTreeMap::new(),
            prompt: "p".into(),
            writes: BTreeMap::new(),
            completed: false,
            ..Default::default()
        };
        let completion = server.registry.register(record).unwrap();

        for value in ["first", "second"] {
            mcp_set_port(
                &context,
                json!({"task_id":1, "port":"opinion", "value":value}),
            )
            .unwrap();
        }
        mcp_complete(&context, json!({"task_id":1})).unwrap();

        let writes = completion.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(writes["opinion"], json!("second"));
        server.registry.remove(&1);
    }

    /// Asked of every backend that OMAR's protocol runner drives, and not for a
    /// task that may set state or has a check. A reminder's reply counts too.
    #[test]
    fn a_task_asks_for_a_reply_when_one_can_finish_it() {
        let mut spec = deadline_spec("memo", None);
        let message = invocation_message(&spec, "Decide.", true).unwrap();
        assert!(message.ends_with(REPLY_ASK), "{message}");
        assert_eq!(reply_task(&message), Some(spec.id));
        assert_eq!(
            reply_task(&format!("OMAR REMINDER\n\n{message}")),
            Some(spec.id)
        );
        let message = invocation_message(&spec, "Decide.", false).unwrap();
        assert_eq!(reply_task(&message), None);

        for backend in ["Codex", "Claude", "OpenCode", "Pi", "Cursor", "Antigravity"] {
            assert!(takes_reply(backend, &spec), "{backend}");
        }
        assert!(!takes_reply("Stub", &spec) && !takes_reply("Jev", &spec));
        spec.check = Some("true".into());
        assert!(!takes_reply("Codex", &spec));
        spec.check = None;
        spec.state_types.insert("seen".into(), "int".into());
        assert!(!takes_reply("Codex", &spec));
    }

    /// A reply finishes its task as `omar_complete` would. A refused one is
    /// answered with why, and leaves the task open for the next.
    #[test]
    fn a_reply_finishes_its_task_and_a_refused_one_is_asked_again() {
        let server = InvocationServer::start().unwrap();
        let context = TopologyMcpContext {
            team: "Recovery".into(),
            agent: "worker".into(),
            endpoint: server.endpoint.clone(),
            token: server.token.clone(),
            effect_schemas: Default::default(),
            attempt: None,
            run: None,
        };
        let completion = server
            .registry
            .register(InvocationRecord {
                id: 7,
                team: "Recovery".into(),
                agent: "worker".into(),
                reaction: "reaction.0".into(),
                contract: "count".into(),
                allowed_effects: BTreeMap::from([("count".into(), "int".into())]),
                ..Default::default()
            })
            .unwrap();

        // Words are no answer, and are left alone.
        for reply in [
            "Seven, OK?",
            r#"7 or {"count": 8}"#,
            r#"{"count": 7} Shall I send this?"#,
        ] {
            assert_eq!(finish_by_reply(&context, 7, reply), None);
        }
        let wrong = r#"{"count": "seven"}"#;
        for (reply, why) in [
            (wrong, "expected int"),
            ("{}", "not satisfied"),
            (r#"{"count": 7,}"#, "trailing comma"),
            (r#"{"count": 7"#, "EOF"),
            (r#"{"count": 7]"#, "expected `,` or `}`"),
            (r#"{"count": 7}}"#, "one JSON object"),
            (r#"{"count": 7} {"count""#, "one JSON object"),
        ] {
            let again = finish_by_reply(&context, 7, reply).unwrap();
            assert!(again.contains(why), "{again}");
            assert_eq!(reply_task(&again), Some(7));
        }
        assert!(!server.registry.answered(&7));

        let right = "```JSON\n{\"count\": 7}\n```";
        assert_eq!(finish_by_reply(&context, 7, right), None);
        let writes = completion.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(writes["count"], json!(7));
        // Whatever is said after that changes nothing.
        assert_eq!(finish_by_reply(&context, 7, wrong), None);
        server.registry.remove(&7);
    }

    /// `a` and `b` each write a draft when a timer fires, and `c` joins the two.
    /// One whose task comes again may need its context much later in the run.
    #[test]
    fn an_agent_is_done_after_one_task_that_comes_once() {
        let once = |timers: &[(u64, u64)], draft_delay: u64, more: Value| {
            let names: Vec<_> = (0..timers.len()).map(|n| format!("t{n}")).collect();
            let task = |id: &str, agent: &str, triggers: &[String], effect: &str| {
                json!({"op": "install_reaction", "id": id, "agent": agent, "triggers": triggers,
                    "effects": [effect], "contract": effect, "prompt": "Write."})
            };
            let mut code = vec![json!({"op": "begin_plan", "team": "Desk"})];
            for name in ["a", "b", "c"] {
                code.push(json!({"op": "spawn_agent", "name": name, "backend": "Claude"}));
            }
            for (name, (offset, period)) in names.iter().zip(timers) {
                code.push(json!({"op": "declare_timer", "name": name, "offset": offset, "period": period}));
            }
            for (name, kind, delay) in [
                ("x", "action", 0),
                ("y", "action", draft_delay),
                ("out", "output", 0),
                ("more", "output", 0),
            ] {
                let mut port =
                    json!({"op": "define_port", "kind": kind, "name": name, "type": "string"});
                if delay > 0 {
                    port["delay"] = json!(delay);
                }
                code.push(port);
            }
            code.extend([
                task("r0", "a", &names, "x"),
                task("r1", "b", &names, "y"),
                task("r2", "c", &["x".into(), "y".into()], "out"),
            ]);
            code.extend(more.as_array().unwrap().clone());
            code.push(json!({"op": "commit_plan"}));
            let program =
                json!({"version": PHYSICAL_BYTECODE, "team": "Desk", "instructions": code});
            let state = verify(&serde_json::from_value(program).unwrap()).unwrap();
            one_task_agents(&state).into_iter().collect::<String>()
        };
        let none = || json!([]);
        assert_eq!(once(&[(1, 0)], 0, none()), "abc");
        // A second timer, a repeating one, and drafts that arrive apart.
        assert_eq!(once(&[(1, 0), (600, 0)], 0, none()), "");
        assert_eq!(once(&[(1, 600)], 0, none()), "");
        assert_eq!(once(&[(1, 0)], 600, none()), "ab");
        // Another task, and events from outside.
        let second = json!({"op": "install_reaction", "id": "r3", "agent": "a", "triggers": ["x"],
            "effects": ["more"], "contract": "more", "prompt": "Write."});
        assert_eq!(once(&[(1, 0)], 0, json!([second])), "bc");
        let outside = json!({"op": "define_port", "kind": "action", "name": "ping", "type": "string", "physical": true});
        assert_eq!(once(&[(1, 0)], 0, json!([outside])), "");
    }

    /// One call carries the effects and the completion. A refused value stops
    /// it before the completion, so the agent reads why and sends it again.
    #[test]
    fn a_completion_carries_its_effects_and_a_refused_one_completes_nothing() {
        let server = InvocationServer::start().unwrap();
        let context = TopologyMcpContext {
            team: "Recovery".into(),
            agent: "worker".into(),
            endpoint: server.endpoint.clone(),
            token: server.token.clone(),
            effect_schemas: Default::default(),
            attempt: None,
            run: None,
        };
        let completion = server
            .registry
            .register(InvocationRecord {
                id: 5,
                team: "Recovery".into(),
                agent: "worker".into(),
                reaction: "reaction.0".into(),
                contract: "count ?".into(),
                allowed_effects: BTreeMap::from([("count".into(), "int".into())]),
                by_reply: true,
                ..Default::default()
            })
            .unwrap();

        // The effect is optional: the completion alone would go through.
        let error = mcp_complete(
            &context,
            json!({"task_id": 5, "effects": {"count": "seven"}}),
        )
        .unwrap_err()
        .to_string();
        assert!(error.starts_with("not complete: "), "{error}");
        assert!(error.contains("expected int"), "{error}");
        assert!(matches!(
            completion.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        assert!(!server.registry.answered(&5));

        let response =
            mcp_complete(&context, json!({"task_id": 5, "effects": {"count": 7}})).unwrap();
        assert_eq!(response["status"], "complete");
        assert_eq!(response["next_time"], REPLY_NEXT_TIME);
        let writes = completion.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(writes["count"], json!(7));
        server.registry.remove(&5);
    }

    /// Of `(yes | no)` a task sets one. A completion refused for setting both
    /// keeps neither, in every such group, so the right ones, sent next, go
    /// through. What else it set is kept.
    #[test]
    fn a_completion_that_set_both_exclusive_ports_can_be_corrected() {
        let server = InvocationServer::start().unwrap();
        let context = TopologyMcpContext {
            team: "Desk".into(),
            agent: "clerk".into(),
            endpoint: server.endpoint.clone(),
            token: server.token.clone(),
            effect_schemas: Default::default(),
            attempt: None,
            run: None,
        };
        let port = |name: &str| (name.to_string(), "string".to_string());
        let completion = server
            .registry
            .register(InvocationRecord {
                id: 6,
                team: "Desk".into(),
                agent: "clerk".into(),
                contract: "( yes | no ) , ( now | later ) , note".into(),
                allowed_effects: ["yes", "no", "now", "later", "note"].map(port).into(),
                ..Default::default()
            })
            .unwrap();
        let answer = |effects| mcp_complete(&context, json!({"task_id": 6, "effects": effects}));
        let all = json!({"yes": "a", "no": "b", "now": "c", "later": "d", "note": "e"});
        let error = answer(all).unwrap_err().to_string();
        for ports in ["yes, no", "now, later"] {
            let why = format!("only one of {ports} may be set");
            assert!(error.contains(&why), "{error}");
        }
        answer(json!({"yes": "a", "now": "c"})).unwrap();
        let writes = completion.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(json!(writes), json!({"yes": "a", "now": "c", "note": "e"}));
        server.registry.remove(&6);
    }

    fn assert_port_write_recovery(
        port: &str,
        ty: &str,
        invalid: &[Value],
        valid: Value,
        error_fragments: &[&str],
    ) {
        let server = InvocationServer::start().unwrap();
        let context = TopologyMcpContext {
            team: "Recovery".into(),
            agent: "worker".into(),
            endpoint: server.endpoint.clone(),
            token: server.token.clone(),
            effect_schemas: Default::default(),
            attempt: None,
            run: None,
        };
        let completion = server
            .registry
            .register(InvocationRecord {
                id: 4,
                team: "Recovery".into(),
                agent: "worker".into(),
                contract: port.into(),
                allowed_effects: BTreeMap::from([(port.into(), ty.into())]),
                ..Default::default()
            })
            .unwrap();

        // Use the real socket. Every refusal must leave the task pending.
        for value in invalid {
            let error = mcp_set_port(&context, json!({"task_id":4,"port":port,"value":value}))
                .unwrap_err()
                .to_string();
            assert!(error.contains(port), "{error}");
            for &fragment in error_fragments {
                assert!(error.contains(fragment), "{error}");
            }
            let error = mcp_complete(&context, json!({"task_id":4}))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!("effect contract '{port}' is not satisfied")),
                "{error}"
            );
            assert!(matches!(
                completion.try_recv(),
                Err(mpsc::TryRecvError::Empty)
            ));
            assert!(!server.registry.answered(&4));
        }
        let response =
            mcp_set_port(&context, json!({"task_id":4,"port":port,"value":valid})).unwrap();
        assert_eq!(response["status"], "buffered");
        assert!(matches!(
            completion.try_recv(),
            Err(mpsc::TryRecvError::Empty)
        ));
        let response = mcp_complete(&context, json!({"task_id":4})).unwrap();
        assert_eq!(response, json!({"status": "complete"}));
        assert_eq!(
            completion.recv_timeout(Duration::from_secs(1)).unwrap(),
            BTreeMap::from([(port.into(), valid)])
        );
        assert!(server.registry.answered(&4));
        server.registry.remove(&4);
    }

    #[test]
    fn a_rejected_refinement_can_be_corrected_over_the_invocation_protocol() {
        assert_port_write_recovery(
            "decision",
            r#"string in ["continue","stop"]"#,
            &[json!("this is a terminal record, not a forward")],
            json!("continue"),
            &["expected one of", "\"continue\"", "\"stop\""],
        );
    }

    #[test]
    fn port_schemas_forward_contracts_without_rewriting_enum_data() {
        let schema = json!({"$schema":"https://json-schema.org/draft/2020-12/schema",
            "type":"object","required":["$schema","items"],"additionalProperties":false,
            "enum":[{"$schema":"data","items":[]}],
            "properties":{"$schema":{"type":"string"},"items":{"type":"array","maxItems":5,
                "items":{"$schema":"http://json-schema.org/draft-07/schema#","type":"string","minLength":1}}}});
        let ty = format!("json schema {schema}");
        let sent = port_json_schema(&ty).unwrap();
        assert!(sent.get("$schema").is_none());
        assert!(sent["properties"]["items"]["items"]
            .get("$schema")
            .is_none());
        assert_eq!(sent["enum"], schema["enum"]);
        assert_eq!(sent["properties"]["$schema"], json!({"type":"string"}));
        assert_eq!(sent["properties"]["items"]["maxItems"], 5);
        assert_eq!(sent["properties"]["items"]["items"]["minLength"], 1);
        assert_eq!(
            port_json_schema("list<option<int>>").unwrap(),
            json!({"type":"array","items":{"anyOf":[{"type":"integer"},{"type":"null"}]}})
        );
        assert_eq!(port_json_schema("signal").unwrap(), json!({"type":"null"}));
        assert_eq!(
            port_json_schema(r#"string in ["go","stop"]"#).unwrap(),
            json!({"type":"string","enum":["go","stop"]})
        );
    }

    #[test]
    fn reference_contracts_keep_their_root_inside_port_wrappers() {
        let source = r##"{"$defs":{"T":{"type":"string"}},"$ref":"#/$defs/T"}"##;
        for ty in [
            format!("json schema {source}"),
            format!("list<option<json schema {source}>>"),
        ] {
            let schema = port_json_schema(&ty).unwrap();
            let validator = jsonschema::validator_for(&schema).unwrap();
            let (valid, invalid) = if ty.starts_with("list") {
                (json!([null, "ok"]), json!([42]))
            } else {
                (json!("ok"), json!(42))
            };
            assert!(validator.is_valid(&valid), "{schema}");
            assert!(!validator.is_valid(&invalid), "{schema}");
        }
    }

    #[test]
    fn generation_schemas_are_agent_scoped_and_omit_ambiguous_short_names() {
        let report = format!(
            "json schema {}",
            json!({"type":"array","maxItems":5,"items":{"type":"string"}})
        );
        let mut state: VmState = serde_json::from_value(json!({"version":1,"team":"Demo",
            "agents":{"a.worker":{"backend":"Claude"},"b.worker":{"backend":"Pi"}},
            "ports":{"a.report":{"kind":"output","type":report},"a.request":{"kind":"input","type":"string"},
                "b.secret":{"kind":"output","type":"string"}},"connections":[],
            "reactions":{"a.task":{"order":0,"agent":"a.worker","triggers":["a.request"],"effects":["a.report"],"contract":"a.report","prompt":"p"},
                "b.task":{"order":1,"agent":"b.worker","triggers":[],"effects":["b.secret"],"contract":"b.secret","prompt":"p"}}
        })).unwrap();
        let schemas = agent_effect_schemas(&state, "a.worker");
        assert_eq!(schemas.len(), 2);
        assert_eq!(schemas["a.report"]["maxItems"], 5);
        assert_eq!(schemas["report"], schemas["a.report"]);
        assert!(agent_effect_schemas(&state, "unknown").is_empty());
        let pi = agent_effect_schemas(&state, "b.worker");
        assert_eq!(pi.get("b.secret"), Some(&json!({"type":"string"})));
        assert_eq!(pi["secret"], pi["b.secret"]);
        state.agents.get_mut("b.worker").unwrap().backend = "Claude-Code".into();
        assert!(agent_effect_schemas(&state, "b.worker").is_empty());
        state
            .ports
            .insert("nested.report".into(), state.ports["a.report"].clone());
        let mut next = state.reactions["a.task"].clone();
        next.effects = vec!["nested.report".into()];
        state.reactions.insert("a.second".into(), next);
        let schemas = agent_effect_schemas(&state, "a.worker");
        assert_eq!(schemas.len(), 2);
        assert!(!schemas.contains_key("report"));
    }

    #[test]
    fn rich_schema_wrappers_and_agent_contracts() {
        let ty = r#"json schema {"type":"object","properties":{"title":{"type":"string"}},"required":["title"]}"#;
        check_type("port", "report", ty).unwrap();
        let wrapped = format!("list<option<{ty}>>");
        check_type("port", "reports", &wrapped).unwrap();
        validate_value(&wrapped, &json!([null, {"title":"雪"}])).unwrap();
        assert!(validate_value(&wrapped, &json!([{"title":42}])).is_err());
        assert!(validate_value(ty, &json!("{\"title\":\"x\"}")).is_err());
        assert_eq!(
            parse_input_value(ty, r#"{"title":"x"}"#).unwrap(),
            json!({"title":"x"})
        );
        let declared = TypeState {
            ty: ty.into(),
            title: Some("Report".into()),
            description: None,
        };
        let prompt = describe_type("Report", &declared);
        assert!(prompt.contains("must satisfy JSON Schema"));
        assert!(prompt.contains("not a JSON-encoded string"));
        assert!(check_type(
            "port",
            "bad",
            r#"json schema {"type":"object","$ref":"file:///etc/passwd"}"#
        )
        .is_err());
    }

    #[test]
    fn a_schema_port_error_names_the_declared_type_not_the_schema() {
        let ty = r#"json schema {"type":"object","properties":{"title":{"type":"string"}},"required":["title"]}"#;
        let list = format!("list<{ty}>");
        let bytecode: Bytecode = serde_json::from_value(json!({
            "version": 1,
            "team": "Desk",
            "instructions": [
                {"op":"begin_plan","team":"Desk"},
                {"op":"define_type","name":"Report","type":ty},
                {"op":"define_port","kind":"input","name":"reports","type":list,
                 "declared":"list<Report>"},
                // Hand-written bytecode may leave the spelling out.
                {"op":"define_port","kind":"input","name":"raw","type":list},
                {"op":"commit_plan"}
            ]
        }))
        .unwrap();
        let state = verify(&bytecode).unwrap();
        for (input, shown) in [
            ("reports=5", "expected list<Report>"),
            ("reports=[5]", "invalid element 0 of list<Report>"),
            ("raw=5", "expected list<JSON Schema object>"),
        ] {
            let error = format!("{:#}", parse_inputs(&state, &[input.into()]).unwrap_err());
            assert!(error.contains(shown), "{input} gave {error}");
            assert!(!error.contains("json schema {"), "{input} gave {error}");
        }
    }

    #[test]
    fn a_rejected_json_object_can_be_corrected_over_the_invocation_protocol() {
        assert_port_write_recovery(
            "report",
            r#"json schema {"type":"object","required":["title"],"properties":{"title":{"type":"string","minLength":1}},"additionalProperties":false}"#,
            &[json!({"title":42}), json!({"title":""})],
            json!({"title":"News"}),
            &["JSON Schema validation"],
        );
    }

    #[test]
    fn reactive_invocations_enforce_owner_and_contract() {
        let server = InvocationServer::start().unwrap();
        let context = TopologyMcpContext {
            team: "Demo".into(),
            agent: "worker".into(),
            endpoint: server.endpoint.clone(),
            token: server.token.clone(),
            effect_schemas: Default::default(),
            attempt: None,
            run: None,
        };
        let record = InvocationRecord {
            id: 2,
            team: "Demo".into(),
            agent: "worker".into(),
            reaction: "reaction.0".into(),
            contract: "opinion".into(),
            allowed_effects: BTreeMap::from([("opinion".into(), "string".into())]),
            trigger_values: BTreeMap::new(),
            prompt: "p".into(),
            writes: BTreeMap::new(),
            completed: false,
            ..Default::default()
        };
        let completion = server.registry.register(record).unwrap();

        let mut wrong_owner = context.clone();
        wrong_owner.agent = "intruder".into();
        let owner_error = mcp_set_port(
            &wrong_owner,
            json!({"task_id":2, "port":"opinion", "value":"no"}),
        )
        .unwrap_err();
        assert!(owner_error.to_string().contains("does not belong"));

        let contract_error = mcp_complete(&context, json!({"task_id":2})).unwrap_err();
        assert!(
            format!("{contract_error:#}").contains("effect contract 'opinion' is not satisfied")
        );

        mcp_set_port(
            &context,
            json!({"task_id":2, "port":"opinion", "value":"yes"}),
        )
        .unwrap();
        mcp_complete(&context, json!({"task_id":2})).unwrap();
        assert_eq!(
            completion.recv_timeout(Duration::from_secs(1)).unwrap(),
            BTreeMap::from([("opinion".into(), json!("yes"))])
        );
        server.registry.remove(&2);
    }

    /// Answers its invocation, and files a stop request while doing so.
    struct StopWhileAnsweringExecutor {
        dir: std::path::PathBuf,
        calls: Mutex<usize>,
    }

    impl ReactionExecutor for StopWhileAnsweringExecutor {
        fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
            *self.calls.lock().unwrap() += 1;
            // Filed once; a second invocation finds it pending and is refused,
            // which is the rule, not a failure of this executor.
            let _ = crate::deploy::request_stop(&self.dir);
            let port = invocation.allowed_effects.keys().next().unwrap().clone();
            Ok(BTreeMap::from([(port, json!("ping"))]))
        }
    }

    /// `a` fires `reaction.0` at one tag; its action effect schedules
    /// `reaction.1` a microstep later, so the run crosses a tag boundary.
    fn two_tag_bytecode() -> Bytecode {
        serde_json::from_str(
            r#"{
              "version": 1,
              "team": "Boundary",
              "instructions": [
                {"op":"begin_plan","team":"Boundary"},
                {"op":"spawn_agent","name":"worker","backend":"stub"},
                {"op":"define_port","kind":"input","name":"a","type":"string"},
                {"op":"define_port","kind":"action","name":"x","type":"string"},
                {"op":"define_port","kind":"output","name":"out","type":"string"},
                {"op":"install_reaction","id":"reaction.0","agent":"worker","triggers":["a"],"effects":["x"],"contract":"x","prompt":"First"},
                {"op":"install_reaction","id":"reaction.1","agent":"worker","triggers":["x"],"effects":["out"],"contract":"out","prompt":"Second"},
                {"op":"commit_plan"}
              ]
            }"#,
        )
        .unwrap()
    }

    #[test]
    fn a_stop_request_ends_the_run_at_the_next_tag_boundary() {
        let state = verify(&two_tag_bytecode()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let executor = StopWhileAnsweringExecutor {
            dir: dir.path().to_path_buf(),
            calls: Mutex::new(0),
        };
        let inputs = BTreeMap::from([("a".to_string(), json!("go"))]);
        let end = run_event_loop_observed(
            &state,
            inputs.clone(),
            &executor,
            &NoopTopologyObserver,
            Pace::Fast,
            Some(dir.path()),
        )
        .unwrap();
        assert!(matches!(end, LoopEnd::Stopped(_)));
        assert_eq!(*executor.calls.lock().unwrap(), 1);

        // The same program drains both tags when nothing watches for a stop.
        let unwatched = tempfile::tempdir().unwrap();
        let executor = StopWhileAnsweringExecutor {
            dir: unwatched.path().to_path_buf(),
            calls: Mutex::new(0),
        };
        let end = run_event_loop_observed(
            &state,
            inputs,
            &executor,
            &NoopTopologyObserver,
            Pace::Fast,
            None,
        )
        .unwrap();
        match end {
            LoopEnd::Completed(settled) => {
                assert_eq!(settled.outputs.get("out"), Some(&json!("ping")))
            }
            LoopEnd::Stopped(_) | LoopEnd::Paused(_) | LoopEnd::Cut { .. } => {
                panic!("nothing requested a stop")
            }
        }
        assert_eq!(*executor.calls.lock().unwrap(), 2);
    }

    /// Answers the first invocation; the second is "stuck": an operator's
    /// hard stop lands while it waits, and it is abandoned with an error.
    struct HardStopMidTagExecutor {
        dir: std::path::PathBuf,
        calls: Mutex<usize>,
    }

    impl ReactionExecutor for HardStopMidTagExecutor {
        fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
            let mut calls = self.calls.lock().unwrap();
            *calls += 1;
            let port = invocation.allowed_effects.keys().next().unwrap().clone();
            if *calls == 1 {
                return Ok(BTreeMap::from([(port, json!("ping"))]));
            }
            // A graceful stop is already pending, and cannot land: this tag
            // never closes on its own.
            crate::deploy::request_stop(&self.dir).unwrap();
            crate::deploy::request_hard_stop(&self.dir).unwrap();
            bail!("invocation abandoned by a hard stop")
        }
    }

    #[test]
    fn a_hard_stop_cuts_the_tag_in_flight_and_drops_its_writes() {
        let state = verify(&two_tag_bytecode()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let executor = HardStopMidTagExecutor {
            dir: dir.path().to_path_buf(),
            calls: Mutex::new(0),
        };
        let end = run_event_loop_observed(
            &state,
            BTreeMap::from([("a".to_string(), json!("go"))]),
            &executor,
            &NoopTopologyObserver,
            Pace::Fast,
            Some(dir.path()),
        )
        .unwrap();
        // The abandoned invocation is the hard stop's doing, not a failure of
        // the run, and outranks the pending graceful stop.
        match end {
            LoopEnd::Cut { settled, at } => {
                assert_eq!(at, Some((0, 1)), "cut at the second tag");
                assert!(settled.outputs.is_empty(), "the cut tag wrote nothing");
            }
            _ => panic!("a hard stop must cut the run"),
        }
        assert_eq!(*executor.calls.lock().unwrap(), 2);

        // Between tags it cuts nothing short.
        let executor = HardStopMidTagExecutor {
            dir: dir.path().to_path_buf(),
            calls: Mutex::new(0),
        };
        let end = run_event_loop_observed(
            &state,
            BTreeMap::from([("a".to_string(), json!("go"))]),
            &executor,
            &NoopTopologyObserver,
            Pace::Fast,
            Some(dir.path()),
        )
        .unwrap();
        assert!(matches!(end, LoopEnd::Cut { at: None, .. }));
        assert_eq!(*executor.calls.lock().unwrap(), 0);
    }

    /// A program of one instance whose reaction keeps a count in state. It
    /// re-triggers itself through an action until the count reaches three.
    fn counter_bytecode(extra: &str) -> Bytecode {
        serde_json::from_str(&format!(
            r#"{{
              "version": 1,
              "team": "Counter",
              "instructions": [
                {{"op":"begin_plan","team":"Counter"}},
                {{"op":"declare_instance","name":"c","parent":"","team":"Counter"}},
                {{"op":"define_port","instance":"c","kind":"input","name":"c.tick","type":"int"}},
                {{"op":"define_port","instance":"c","kind":"action","name":"c.again","type":"int"}},
                {{"op":"define_port","instance":"c","kind":"output","name":"c.total","type":"int"}},
                {{"op":"declare_state","instance":"c","name":"c.count","type":"int","initial":0}},
                {{"op":"install_reaction","instance":"c","id":"c.reaction.0","agent":"",
                  "triggers":["c.tick","c.again"],"effects":["c.total","c.again"],
                  "contract":"c.total , c.again ?","prompt":"","body":"unused"}},
                {extra}
                {{"op":"commit_plan"}}
              ]
            }}"#
        ))
        .unwrap()
    }

    /// `setup` is an optional field of `declare_instance`: bytecode without one
    /// round-trips unchanged, and an empty command is not a command.
    #[test]
    fn an_instance_setup_is_optional_and_never_empty() {
        let with = |setup: &str| {
            let mut bytecode = counter_bytecode("");
            let state = format!(
                r#"{{"op":"declare_instance","name":"c","parent":"","team":"Counter"{setup}}}"#
            );
            bytecode.instructions[1] = serde_json::from_str(&state).unwrap();
            bytecode
        };
        let plain = with("");
        assert!(!serde_json::to_string(&plain).unwrap().contains("setup"));
        assert_eq!(verify(&plain).unwrap().instances["c"].setup, None);

        let seeded = with(r#","setup":"sh install.sh .""#);
        assert_eq!(
            verify(&seeded).unwrap().instances["c"].setup.as_deref(),
            Some("sh install.sh .")
        );
        let error = verify(&with(r#","setup":"  ""#)).unwrap_err().to_string();
        assert!(error.contains("empty setup"), "{error}");
    }

    #[test]
    fn sandbox_init_waits_without_limit_for_a_setup() {
        let bytecode: Bytecode = serde_json::from_value(json!({
            "version": 1, "team": "T", "instructions": [
                {"op": "begin_plan", "team": "T"},
                {"op": "declare_instance", "name": "a", "parent": "", "team": "T", "setup": "sleep 240"},
                {"op": "commit_plan"}
            ]
        })).unwrap();
        let root = tempfile::tempdir().unwrap();
        let state = verify(&bytecode).unwrap();
        let mut workspaces =
            crate::workspace::for_topology(root.path(), 0, "test", &state).unwrap();
        let mut init = crate::sandbox::Init {
            protocol: crate::sandbox::PROTOCOL,
            state,
            workspace: workspaces.remove("a").unwrap(),
            root: root.path().into(),
            retry: Duration::from_secs(300),
            resumed_from: None,
            secrets: Default::default(),
        };
        assert_eq!(sandbox_init_timeout(&init), Duration::MAX);
        init.state.instances.get_mut("a").unwrap().setup = None;
        assert_eq!(sandbox_init_timeout(&init), Duration::from_secs(180));
    }

    /// Setups run in instance order and the first failure ends the step, so
    /// nothing after it has run and the caller launches nothing.
    #[test]
    fn a_failed_setup_stops_the_ones_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let omar_dir = dir.path();
        let declare = |name: &str, setup: &str| {
            format!(
                r#"{{"op":"declare_instance","name":"{name}","parent":"","team":"T","setup":"{setup}"}}"#
            )
        };
        let bytecode: Bytecode = serde_json::from_str(&format!(
            r#"{{"version":1,"team":"T","instructions":[{{"op":"begin_plan","team":"T"}},{},{},{{"op":"commit_plan"}}]}}"#,
            declare("a", "echo ran > ran.txt; exit 1"),
            declare("b", "echo ran > ran.txt"),
        ))
        .unwrap();
        let state = verify(&bytecode).unwrap();
        let workspaces = crate::workspace::for_topology(omar_dir, 0, "setup-test", &state).unwrap();
        let error = format!(
            "{:#}",
            run_setups(&state, &workspaces, omar_dir, &dir.path().join("run")).unwrap_err()
        );
        assert!(error.contains("instance 'a' exited 1"), "{error}");
        assert!(workspaces["a"].worktree(omar_dir).join("ran.txt").exists());
        assert!(!workspaces["b"].worktree(omar_dir).join("ran.txt").exists());
        assert!(dir.path().join("run/setup/a.json").exists());
    }

    /// Counts invocations; pauses the run from inside the first one, the way
    /// an operator's request lands while a tag is in flight.
    struct PausingCounter {
        calls: Mutex<usize>,
        dir: Option<PathBuf>,
    }
    impl ReactionExecutor for PausingCounter {
        fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
            let calls = {
                let mut calls = self.calls.lock().unwrap();
                *calls += 1;
                *calls
            };
            if calls == 1 {
                if let Some(dir) = &self.dir {
                    deploy::request(dir, ControlOp::Pause).unwrap();
                }
            }
            let count = invocation.state_values["c.count"].as_i64().unwrap() + 1;
            let mut writes = BTreeMap::from([
                ("c.count".to_string(), json!(count)),
                ("c.total".to_string(), json!(count * 10)),
            ]);
            if count < 3 {
                writes.insert("c.again".to_string(), json!(count));
            }
            Ok(writes)
        }
    }

    /// Remembers what it captured; never due on its own unless told.
    struct Recorder {
        captures: Mutex<Vec<(Trigger, ExecutionState)>>,
        due_once: Mutex<bool>,
        fail_first: Mutex<u32>,
        failures: Mutex<u32>,
        expect_hold: Mutex<bool>,
        limit_after: Option<usize>,
        asked: Mutex<usize>,
    }
    impl Recorder {
        fn new() -> Self {
            Self {
                captures: Mutex::new(Vec::new()),
                due_once: Mutex::new(false),
                fail_first: Mutex::new(0),
                failures: Mutex::new(0),
                expect_hold: Mutex::new(false),
                limit_after: None,
                asked: Mutex::new(0),
            }
        }
    }
    impl Checkpointer for Recorder {
        /// The limit is reached from the `limit_after`th boundary on.
        fn limit_reached(&self) -> Option<String> {
            let mut asked = self.asked.lock().unwrap();
            *asked += 1;
            self.limit_after
                .is_some_and(|after| *asked > after)
                .then(|| "claude's 5-hour limit is 85% used".into())
        }
        fn due(&self, _state: &ExecutionState) -> bool {
            std::mem::take(&mut *self.due_once.lock().unwrap())
        }
        fn capture(&self, state: &ExecutionState, trigger: Trigger) -> Result<String> {
            let mut fail = self.fail_first.lock().unwrap();
            if *fail > 0 {
                *fail -= 1;
                bail!("disk full");
            }
            self.captures.lock().unwrap().push((trigger, state.clone()));
            Ok(format!("cp-{}", self.captures.lock().unwrap().len()))
        }
        fn capture_failed(&self, _error: &anyhow::Error, _attempt: u32, held: bool) {
            assert!(
                !held || *self.expect_hold.lock().unwrap(),
                "one failure is retried internally, never held"
            );
            *self.failures.lock().unwrap() += 1;
        }
    }

    /// Near a usage limit the step in progress ends, nothing new starts, and
    /// what was next is saved. A run with nothing left just completes.
    #[test]
    fn a_usage_limit_pauses_the_run_between_tags() {
        let state = verify(&counter_bytecode("")).unwrap();
        let run = |limit_after| {
            let executor = PausingCounter {
                calls: Mutex::new(0),
                dir: None,
            };
            let recorder = Recorder {
                limit_after: Some(limit_after),
                ..Recorder::new()
            };
            let end = run_event_loop_controlled(
                &state,
                LoopStart::Fresh(BTreeMap::from([("c.tick".to_string(), json!(1))])),
                &executor,
                &NoopTopologyObserver,
                Pace::Fast,
                None,
                Some(&recorder),
            )
            .unwrap();
            (end, executor.calls.into_inner().unwrap())
        };
        // Reached while the first tag runs.
        let (LoopEnd::Paused(saved), 1) = run(1) else {
            panic!("not paused after the first tag");
        };
        assert_eq!(saved.next_tag(), Some((0, 1)));
        // Already reached at the start: nothing runs, and all of it is saved.
        let (LoopEnd::Paused(saved), 0) = run(0) else {
            panic!("work started past the limit");
        };
        assert_eq!(saved.completed_tag, None);
        // Reached during the last of the three tags.
        assert!(matches!(run(3), (LoopEnd::Completed(_), 3)));
    }

    /// A pause at a tag boundary captures the run exactly, and a loop resumed
    /// from that capture runs only what was left: same final outputs as an
    /// uninterrupted run, no invocation repeated, none lost.
    #[test]
    fn a_resumed_loop_continues_exactly_where_the_pause_left_it() {
        let state = verify(&counter_bytecode("")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let first = PausingCounter {
            calls: Mutex::new(0),
            dir: Some(dir.path().to_path_buf()),
        };
        let recorder = Recorder::new();
        let end = run_event_loop_controlled(
            &state,
            LoopStart::Fresh(BTreeMap::from([("c.tick".to_string(), json!(1))])),
            &first,
            &NoopTopologyObserver,
            Pace::Fast,
            Some(dir.path()),
            Some(&recorder),
        )
        .unwrap();
        let LoopEnd::Paused(captured) = end else {
            panic!("the pause request was not honoured");
        };
        assert_eq!(
            *first.calls.lock().unwrap(),
            1,
            "paused after the first tag"
        );
        assert_eq!(captured.completed_tag, Some((0, 0)));
        assert_eq!(captured.state_vars["c.count"], json!(1));
        assert_eq!(captured.outputs["c.total"], json!(10));
        // The re-trigger through the action is queued, not lost: it is the
        // whole of the run's remaining work.
        assert_eq!(captured.queue.len(), 1);
        assert_eq!(captured.next_tag(), Some((0, 1)));
        assert!(captured.queue[0].events.contains_key("c.again"));
        let captures = recorder.captures.lock().unwrap();
        assert_eq!(captures.len(), 1);
        assert_eq!(captures[0].0, Trigger::Pause);
        assert_eq!(captures[0].1, captured);
        drop(captures);

        // The operator's request is consumed by the runner that paused; a
        // fresh process continues from the capture alone.
        deploy::clear_stop(dir.path()).unwrap();
        let second = PausingCounter {
            calls: Mutex::new(0),
            dir: None,
        };
        let end = run_event_loop_controlled(
            &state,
            LoopStart::Resume(captured),
            &second,
            &NoopTopologyObserver,
            Pace::Fast,
            Some(dir.path()),
            Some(&Recorder::new()),
        )
        .unwrap();
        let LoopEnd::Completed(settled) = end else {
            panic!("the resumed run should drain its queue");
        };
        assert_eq!(settled.outputs["c.total"], json!(30));
        assert_eq!(settled.state_vars["c.count"], json!(3));
        assert_eq!(*second.calls.lock().unwrap(), 2, "two tags were left");
    }

    /// A timer's next firings travel in the queue, so a resumed run picks up
    /// the cadence without re-arming from the declaration or firing a backlog.
    #[test]
    fn a_resumed_timer_keeps_its_cadence_and_repeats_nothing() {
        struct Ticks {
            fired: Mutex<Vec<u64>>,
            dir: PathBuf,
            pause_at: usize,
            stop_at: usize,
        }
        impl ReactionExecutor for Ticks {
            fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
                let at = invocation.trigger_values["t"].as_u64().unwrap();
                let count = {
                    let mut fired = self.fired.lock().unwrap();
                    fired.push(at);
                    fired.len()
                };
                if count == self.pause_at {
                    deploy::request(&self.dir, ControlOp::Pause).unwrap();
                }
                if count == self.stop_at {
                    deploy::request_stop(&self.dir).unwrap();
                }
                Ok(BTreeMap::from([("note".into(), json!("tick"))]))
            }
        }
        let state = verify(&timer_bytecode(5, 10)).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let ticks = Ticks {
            fired: Mutex::new(Vec::new()),
            dir: dir.path().to_path_buf(),
            pause_at: 2,
            stop_at: 0,
        };
        let end = run_event_loop_controlled(
            &state,
            LoopStart::Fresh(BTreeMap::new()),
            &ticks,
            &NoopTopologyObserver,
            Pace::Fast,
            Some(dir.path()),
            Some(&Recorder::new()),
        )
        .unwrap();
        let LoopEnd::Paused(captured) = end else {
            panic!("expected a pause");
        };
        assert_eq!(*ticks.fired.lock().unwrap(), vec![5, 15]);
        assert_eq!(captured.completed_tag, Some((15, 0)));
        assert_eq!(
            captured.next_tag(),
            Some((25, 0)),
            "the next firing is queued"
        );
        deploy::clear_stop(dir.path()).unwrap();
        let later = Ticks {
            fired: Mutex::new(Vec::new()),
            dir: dir.path().to_path_buf(),
            pause_at: 0,
            stop_at: 2,
        };
        let end = run_event_loop_controlled(
            &state,
            LoopStart::Resume(captured),
            &later,
            &NoopTopologyObserver,
            Pace::Fast,
            Some(dir.path()),
            Some(&Recorder::new()),
        )
        .unwrap();
        assert!(matches!(end, LoopEnd::Stopped(_)));
        assert_eq!(*later.fired.lock().unwrap(), vec![25, 35]);
        deploy::clear_stop(dir.path()).unwrap();
    }

    /// An automatic deadline and a manual request both capture at a boundary
    /// and let the run go on; a capture that fails is retried, and the
    /// manual request file is cleared once answered.
    #[test]
    fn captures_at_boundaries_do_not_interrupt_the_run_and_failures_are_retried() {
        let state = verify(&counter_bytecode("")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new();
        *recorder.due_once.lock().unwrap() = true;
        *recorder.fail_first.lock().unwrap() = 1;
        deploy::request(dir.path(), ControlOp::Checkpoint).unwrap();
        let executor = PausingCounter {
            calls: Mutex::new(0),
            dir: None,
        };
        let end = run_event_loop_controlled(
            &state,
            LoopStart::Fresh(BTreeMap::from([("c.tick".to_string(), json!(1))])),
            &executor,
            &NoopTopologyObserver,
            Pace::Fast,
            Some(dir.path()),
            Some(&recorder),
        )
        .unwrap();
        assert!(matches!(end, LoopEnd::Completed(_)));
        assert_eq!(
            *executor.calls.lock().unwrap(),
            3,
            "the run went on to its end"
        );
        let captures = recorder.captures.lock().unwrap();
        // The manual request was answered at the first boundary, before any
        // tag; the automatic deadline fell due at the next one.
        assert_eq!(captures[0].0, Trigger::Manual);
        assert_eq!(captures[0].1.completed_tag, None);
        assert_eq!(captures[0].1.next_tag(), Some((0, 0)));
        assert_eq!(captures[1].0, Trigger::Automatic);
        assert_eq!(captures[1].1.completed_tag, Some((0, 0)));
        assert_eq!(captures.len(), 2);
        assert_eq!(
            *recorder.failures.lock().unwrap(),
            1,
            "one failed attempt, then success"
        );
        assert_eq!(
            deploy::pending_request(dir.path()),
            None,
            "answered requests are cleared"
        );
    }

    /// A cadence decides at a boundary: physical by the clock, every tag by a
    /// new completed tag, logical by the tags crossing a period; and never
    /// twice for one tag, which a wait revisits every slice.
    #[test]
    fn cadences_fall_due_on_the_clock_on_every_tag_or_on_logical_periods() {
        let at = |tag: Option<(u64, u64)>| ExecutionState {
            version: checkpoint::FORMAT,
            completed_tag: tag,
            queue: Vec::new(),
            outputs: BTreeMap::new(),
            state_vars: BTreeMap::new(),
            elapsed_ns: 0,
        };
        let now = Instant::now();
        let mut schedule = Schedule {
            policy: checkpoint::Policy::OFF,
            next_due: None,
            last_captured_tag: None,
            sequence: 1,
            parent: None,
        };
        assert!(!schedule.due(now, &at(Some((5, 0)))), "off never falls due");
        schedule.next_due = Some(now + Duration::from_secs(60));
        assert!(!schedule.due(now, &at(None)));
        assert!(
            schedule.due(now + Duration::from_secs(61), &at(None)),
            "physical: by the clock"
        );
        schedule.next_due = None;
        schedule.policy.every_tag = true;
        assert!(!schedule.due(now, &at(None)), "no tag completed yet");
        assert!(schedule.due(now, &at(Some((1, 0)))));
        schedule.last_captured_tag = Some((1, 0));
        assert!(
            !schedule.due(now, &at(Some((1, 0)))),
            "a boundary revisited mid-wait"
        );
        assert!(
            schedule.due(now, &at(Some((1, 1)))),
            "a microstep is a tag too"
        );
        schedule.policy = checkpoint::Policy {
            logical_period_ns: 10,
            ..checkpoint::Policy::OFF
        };
        schedule.last_captured_tag = None;
        assert!(!schedule.due(now, &at(Some((9, 0)))));
        assert!(
            schedule.due(now, &at(Some((10, 0)))),
            "first period crossed"
        );
        schedule.last_captured_tag = Some((10, 0));
        assert!(!schedule.due(now, &at(Some((19, 3)))));
        assert!(
            schedule.due(now, &at(Some((25, 0)))),
            "a later period, however far"
        );
        schedule.last_captured_tag = Some((25, 0));
        assert!(!schedule.due(now, &at(Some((29, 0)))));
    }

    /// Once its retries are spent a capture holds the run, and only a new
    /// request moves it: the one that asked for the capture is consumed, so
    /// the hold neither answers it again nor blocks the retry.
    #[test]
    fn a_held_capture_waits_for_a_fresh_retry_request() {
        let state = verify(&counter_bytecode("")).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let recorder = Recorder::new();
        *recorder.fail_first.lock().unwrap() = CAPTURE_RETRIES + 1;
        *recorder.expect_hold.lock().unwrap() = true;
        deploy::request(dir.path(), ControlOp::Checkpoint).unwrap();
        let path = dir.path().to_path_buf();
        let operator = thread::spawn(move || {
            // The hold consumed the manual request; a retry is admitted.
            let deadline = Instant::now() + Duration::from_secs(30);
            while deploy::pending_request(&path).is_some() {
                assert!(Instant::now() < deadline, "the request was never consumed");
                thread::sleep(Duration::from_millis(20));
            }
            deploy::request(&path, ControlOp::RetryCheckpoint).unwrap();
        });
        let executor = PausingCounter {
            calls: Mutex::new(0),
            dir: None,
        };
        let end = run_event_loop_controlled(
            &state,
            LoopStart::Fresh(BTreeMap::from([("c.tick".to_string(), json!(1))])),
            &executor,
            &NoopTopologyObserver,
            Pace::Fast,
            Some(dir.path()),
            Some(&recorder),
        )
        .unwrap();
        operator.join().unwrap();
        assert!(matches!(end, LoopEnd::Completed(_)));
        assert_eq!(*recorder.failures.lock().unwrap(), CAPTURE_RETRIES + 1);
        let captures = recorder.captures.lock().unwrap();
        assert_eq!(captures.len(), 1, "the retry captured once");
        assert_eq!(
            captures[0].0,
            Trigger::Manual,
            "the original trigger survives the hold"
        );
        assert_eq!(deploy::pending_request(dir.path()), None);
    }

    /// State a reaction hands back stays with its instance: it reaches the
    /// next invocation, never a port, and its last value leaves with the run.
    #[test]
    fn state_rides_from_one_invocation_to_the_next() {
        struct Counting;
        impl ReactionExecutor for Counting {
            fn invoke(&self, invocation: InvocationSpec) -> Result<BTreeMap<String, Value>> {
                let count = invocation.state_values["c.count"].as_i64().unwrap() + 1;
                let mut writes = BTreeMap::from([
                    ("c.count".to_string(), json!(count)),
                    ("c.total".to_string(), json!(count * 10)),
                ]);
                if count < 3 {
                    writes.insert("c.again".to_string(), json!(count));
                }
                Ok(writes)
            }
        }
        let state = verify(&counter_bytecode("")).unwrap();
        let end = run_event_loop_observed(
            &state,
            BTreeMap::from([("c.tick".to_string(), json!(1))]),
            &Counting,
            &NoopTopologyObserver,
            Pace::Fast,
            None,
        )
        .unwrap();
        let LoopEnd::Completed(settled) = end else {
            panic!("nothing requested a stop");
        };
        assert_eq!(
            settled.outputs,
            BTreeMap::from([("c.total".to_string(), json!(30))])
        );
        assert_eq!(
            settled.state_vars,
            BTreeMap::from([("c.count".to_string(), json!(3))])
        );
    }

    /// Both stateful and stateless reactions share their instance's workspace.
    #[test]
    fn reactions_of_an_instance_run_in_definition_order() {
        let second = r#"{"op":"define_port","instance":"c","kind":"output","name":"c.other","type":"int"},
            {"op":"install_reaction","instance":"c","id":"c.reaction.1","agent":"",
             "triggers":["c.tick"],"effects":["c.other"],"contract":"c.other","prompt":"","body":"unused"},"#;
        let stateful = verify(&counter_bytecode(second)).unwrap();
        assert_eq!(
            must_follow(&stateful, "c.reaction.0"),
            BTreeSet::from(["c.reaction.1".to_string()])
        );
        assert!(must_follow(&stateful, "c.reaction.1").is_empty());

        let mut bytecode = counter_bytecode(second);
        bytecode
            .instructions
            .retain(|i| !matches!(i, Instruction::DeclareState { .. }));
        let stateless = verify(&bytecode).unwrap();
        assert!(must_follow(&stateless, "c.reaction.0").contains("c.reaction.1"));
    }

    #[test]
    fn verify_checks_a_state_declaration() {
        let broken = |line: &str| {
            let mut bytecode = counter_bytecode("");
            let declared = bytecode
                .instructions
                .iter()
                .position(|i| matches!(i, Instruction::DeclareState { .. }))
                .unwrap();
            bytecode.instructions[declared] = serde_json::from_str(line).unwrap();
            verify(&bytecode).unwrap_err().to_string()
        };
        assert!(broken(
            r#"{"op":"declare_state","instance":"c","name":"c.count","type":"int","initial":"0"}"#
        )
        .contains("starts as"));
        assert!(broken(
            r#"{"op":"declare_state","instance":"c","name":"c.tick","type":"int","initial":0}"#
        )
        .contains("is also a port"));
        assert!(broken(
            r#"{"op":"declare_state","instance":"c","name":"c.count","type":"float","initial":0}"#
        )
        .contains("unsupported type"));
    }

    /// Just after the last state declaration, so an inserted declaration is
    /// part of the plan rather than trailing its commit.
    fn declaration_point(bytecode: &Bytecode) -> usize {
        bytecode
            .instructions
            .iter()
            .rposition(|i| matches!(i, Instruction::DeclareState { .. }))
            .map(|at| at + 1)
            .expect("the counter declares state")
    }

    /// A body binds a local per name it reaches, so a type the generator
    /// cannot carry, or a name Rust has taken, is an error about the program.
    /// Caught here a bad program is refused when it is read; caught by cargo it
    /// would be admitted and then fail a run.
    #[test]
    fn verify_refuses_a_body_naming_what_rust_cannot_bind() {
        let with_port = |kind: &str, name: &str, ty: &str| {
            let mut bytecode = counter_bytecode("");
            let at = declaration_point(&bytecode);
            bytecode.instructions.insert(
                at,
                serde_json::from_str(&format!(
                    r#"{{"op":"define_port","instance":"c","kind":"{kind}","name":"{name}","type":"{ty}"}}"#
                ))
                .unwrap(),
            );
            for instruction in &mut bytecode.instructions {
                if let Instruction::InstallReaction { triggers, .. } = instruction {
                    triggers.push(name.to_string());
                }
            }
            verify(&bytecode).unwrap_err().to_string()
        };
        // An untyped action is a signal, which no Rust local can hold.
        assert!(with_port("action", "c.go", "signal").contains("a body carries int"));
        // `type` is a name Rust has taken, and the body did not write `r#type`.
        assert!(with_port("input", "c.type", "int").contains("Rust keyword"));
        // `t` is the wire map every getter reads, and `None` is what an effect
        // starts as; a local of either name would shadow them under the body.
        assert!(with_port("input", "c.t", "int").contains("generated crate uses"));
        assert!(with_port("input", "c.None", "int").contains("generated crate uses"));
        // `_` discards rather than names, so it cannot be read or written.
        assert!(with_port("input", "c._", "int").contains("discards a value"));
    }

    /// A timer trigger becomes a local like any other, so its name has to be
    /// one Rust will take — the type never varies, but the name does.
    #[test]
    fn verify_refuses_a_body_triggered_by_a_timer_rust_has_named() {
        let mut bytecode = counter_bytecode("");
        let at = declaration_point(&bytecode);
        bytecode.instructions.insert(
            at,
            serde_json::from_str(
                r#"{"op":"declare_timer","instance":"c","name":"c.match","offset":1,"period":0}"#,
            )
            .unwrap(),
        );
        for instruction in &mut bytecode.instructions {
            if let Instruction::InstallReaction { triggers, .. } = instruction {
                triggers.push("c.match".to_string());
            }
        }

        assert!(verify(&bytecode)
            .unwrap_err()
            .to_string()
            .contains("Rust keyword"));
    }

    /// A claim is created and then filled in, so a reader can find it empty
    /// while the run that made it is still writing. Taking it over then would
    /// let two programs compile into one directory, which is the thing the
    /// claim exists to stop.
    #[test]
    fn a_claim_still_being_written_is_waited_for_not_taken() {
        let dir = tempfile::tempdir().unwrap();
        let claim = dir.path().join(".source");
        // Created, as the winner creates it, but not yet written.
        fs::write(&claim, "").unwrap();

        let writing = claim.clone();
        let winner = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            fs::write(&writing, "/somewhere/else/foo.omar").unwrap();
        });
        let held = read_claim(&claim);
        winner.join().unwrap();

        assert_eq!(held, "/somewhere/else/foo.omar");
    }

    /// Each declaration checks the namespaces already filled in, which is
    /// enough only for the order the compiler happens to emit. The VM's
    /// namespace is flat, so a collision is a collision whichever came first.
    #[test]
    fn verify_refuses_one_name_declared_twice_in_any_order() {
        let collide = |first: &str, second: &str| {
            let mut bytecode = counter_bytecode("");
            let at = declaration_point(&bytecode);
            // Inserted in this order, so each arrives before the other's check.
            bytecode
                .instructions
                .insert(at, serde_json::from_str(second).unwrap());
            bytecode
                .instructions
                .insert(at, serde_json::from_str(first).unwrap());
            verify(&bytecode).unwrap_err().to_string()
        };
        let param =
            r#"{"op":"declare_param","instance":"c","name":"c.dup","type":"int","value":1}"#;
        let state =
            r#"{"op":"declare_state","instance":"c","name":"c.dup","type":"int","initial":0}"#;

        // The order the compiler emits: the parameter checks state and catches it.
        assert!(collide(state, param).contains("is also a port, timer or state"));
        // The order it does not: state checks ports and timers, and not params.
        assert!(collide(param, state).contains("a name means one thing"));
    }

    /// A parameter is a constant the instantiation chose, so the VM carries it
    /// per instance rather than letting the compiler paste it into the body.
    #[test]
    fn a_parameter_belongs_to_the_instance_that_was_given_it() {
        let mut bytecode = counter_bytecode("");
        let at = declaration_point(&bytecode);
        bytecode.instructions.insert(
            at,
            serde_json::from_str(
                r#"{"op":"declare_param","instance":"c","name":"c.idx","type":"int","value":7}"#,
            )
            .unwrap(),
        );
        let state = verify(&bytecode).unwrap();

        let param = state.params.get("c.idx").expect("the parameter is carried");
        assert_eq!(param.value, json!(7));
        assert_eq!(param.instance, "c");
    }

    #[test]
    fn verify_checks_a_parameter_declaration() {
        let broken = |line: &str| {
            let mut bytecode = counter_bytecode("");
            let at = declaration_point(&bytecode);
            bytecode
                .instructions
                .insert(at, serde_json::from_str(line).unwrap());
            verify(&bytecode).unwrap_err().to_string()
        };
        // A body names a parameter the way it names a port or its state, so
        // the name has to mean one thing.
        assert!(broken(
            r#"{"op":"declare_param","instance":"c","name":"c.tick","type":"int","value":1}"#
        )
        .contains("is also a port"));
        assert!(broken(
            r#"{"op":"declare_param","instance":"c","name":"c.count","type":"int","value":1}"#
        )
        .contains("is also a port"));
        assert!(broken(
            r#"{"op":"declare_param","instance":"c","name":"c.idx","type":"int","value":"one"}"#
        )
        .contains("was given"));
    }

    /// A body answers for itself, so naming an agent or a prompt beside one
    /// says two things at once and the VM refuses to pick.
    #[test]
    fn verify_refuses_a_body_that_also_names_an_agent_or_prompt() {
        let with = |field: &str, value: &str| {
            let mut bytecode = counter_bytecode("");
            let installed = bytecode
                .instructions
                .iter()
                .position(|i| matches!(i, Instruction::InstallReaction { .. }))
                .unwrap();
            let Instruction::InstallReaction { agent, prompt, .. } =
                &mut bytecode.instructions[installed]
            else {
                unreachable!("the position above matched one");
            };
            match field {
                "agent" => *agent = value.to_string(),
                _ => *prompt = value.to_string(),
            }
            verify(&bytecode).unwrap_err().to_string()
        };
        assert!(with("agent", "writer").contains("names no agent or prompt"));
        assert!(with("prompt", "decide").contains("names no agent or prompt"));

        // A deadline is not one of the exclusive fields: a body may bound its
        // own worst case the way a prompt does.
        let mut bounded = counter_bytecode("");
        let installed = bounded
            .instructions
            .iter()
            .position(|i| matches!(i, Instruction::InstallReaction { .. }))
            .unwrap();
        if let Instruction::InstallReaction { within, .. } = &mut bounded.instructions[installed] {
            *within = Some(5_000_000_000);
        }
        let state = verify(&bounded).unwrap();
        assert_eq!(state.reactions["c.reaction.0"].within, Some(5_000_000_000));
    }

    /// Codegen binds only the invoking instance's variables, so this refuses
    /// what only a binary the VM did not write could send.
    #[test]
    fn a_body_may_not_write_another_instances_state() {
        let second = r#"{"op":"declare_instance","name":"d","parent":"","team":"Counter"},
            {"op":"declare_state","instance":"d","name":"d.count","type":"int","initial":0},"#;
        let state = verify(&counter_bytecode(second)).unwrap();
        let entry = state.reactions.get_key_value("c.reaction.0").unwrap();
        let spec = invocation_spec(
            &state,
            entry,
            &BTreeMap::from([("c.tick".to_string(), json!(1))]),
            &BTreeMap::from([
                ("c.count".to_string(), json!(0)),
                ("d.count".to_string(), json!(0)),
            ]),
            Tag::default(),
        )
        .unwrap();
        assert_eq!(spec.state_values.keys().collect::<Vec<_>>(), ["c.count"]);

        let own = BTreeMap::from([("c.count".to_string(), json!(1))]);
        assert!(state_writes_stay_in_instance(&state, &spec, &own).is_ok());

        let reached = BTreeMap::from([("d.count".to_string(), json!(1))]);
        let error = state_writes_stay_in_instance(&state, &spec, &reached)
            .unwrap_err()
            .to_string();
        assert!(error.contains("outside its instance"), "{error}");
        assert!(error.contains("d.count"), "{error}");
    }

    /// A body that sleeps past its own deadline, so the wait has to end it.
    fn slow_bytecode(contract: &str) -> Bytecode {
        serde_json::from_str(&format!(
            r#"{{
              "version": 1,
              "team": "Slow",
              "instructions": [
                {{"op":"begin_plan","team":"Slow"}},
                {{"op":"declare_instance","name":"s","parent":"","team":"Slow"}},
                {{"op":"define_port","instance":"s","kind":"input","name":"s.tick","type":"int"}},
                {{"op":"define_port","instance":"s","kind":"output","name":"s.out","type":"int"}},
                {{"op":"install_reaction","instance":"s","id":"s.reaction.0","agent":"",
                  "triggers":["s.tick"],"effects":["s.out"],"contract":"{contract}","prompt":"",
                  "body":"std::thread::sleep(std::time::Duration::from_secs(30)); out = Some(1);",
                  "within":200000000}},
                {{"op":"commit_plan"}}
              ]
            }}"#
        ))
        .unwrap()
    }

    /// What a deadline handler decides when a body overruns `within`: a
    /// fallback write carries on, `request_stop()` stops the run, a failing
    /// handler fails it, and the contract still holds the handler's writes.
    #[test]
    #[ignore = "shells out to cargo; run with --ignored"]
    fn a_deadline_handler_runs_in_an_expired_body_s_place() {
        struct Unused;
        impl ReactionExecutor for Unused {
            fn invoke(&self, _: InvocationSpec) -> Result<BTreeMap<String, Value>> {
                panic!("the reaction has a body, so no agent is asked");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let run = |contract: &str, handler: &str| {
            let mut bytecode = slow_bytecode(contract);
            bytecode.version = HANDLER_BYTECODE;
            for instruction in &mut bytecode.instructions {
                if let Instruction::InstallReaction {
                    deadline_handler, ..
                } = instruction
                {
                    *deadline_handler = Some(handler.to_string());
                }
            }
            let state = verify(&bytecode).unwrap();
            let code = crate::reaction::build(&state, dir.path()).unwrap().unwrap();
            let spec = invocation_spec(
                &state,
                state.reactions.get_key_value("s.reaction.0").unwrap(),
                &BTreeMap::from([("s.tick".to_string(), json!(1))]),
                &BTreeMap::new(),
                Tag::default(),
            )
            .unwrap();
            let started = std::time::Instant::now();
            let outcome = DispatchExecutor {
                workspace_dirs: BTreeMap::new(),
                state: &state,
                code: Some(code),
                abort: Arc::default(),
                agents: Unused,
            }
            .invoke(spec);
            // The body sleeps 30s: it was cut at its 200ms deadline.
            assert!(started.elapsed() < Duration::from_secs(10));
            outcome
        };

        // Warn and write a fallback: the tag completes with it.
        let writes = run(
            "s.out",
            "eprintln!(\"late\"); out = Some(tick.unwrap_or(0) + 6);",
        )
        .unwrap();
        assert_eq!(writes, BTreeMap::from([("s.out".to_string(), json!(7))]));
        // Terminate gracefully.
        let writes = run("s.out ?", "request_stop();").unwrap();
        assert_eq!(writes.get(crate::reaction::STOP), Some(&json!(true)));
        // Terminate with an error.
        let error = format!("{:#}", run("s.out", "panic!(\"gave up\");").unwrap_err());
        assert!(error.contains("gave up"), "{error}");
        // A handler is held to the contract like the body it replaces.
        let error = format!("{:#}", run("s.out", "").unwrap_err());
        assert!(error.contains("did not honour contract"), "{error}");
    }

    /// The smoke-test shape: a body records what it saw and asks to stop, and
    /// a `shutdown` body checks the record. A failed check fails the run.
    #[test]
    #[ignore = "shells out to cargo; run with --ignored"]
    fn a_shutdown_body_decides_whether_the_run_passed() {
        struct Unused;
        impl ReactionExecutor for Unused {
            fn invoke(&self, _: InvocationSpec) -> Result<BTreeMap<String, Value>> {
                panic!("every reaction has a body, so no agent is asked");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let run = |expected: i64| {
            let bytecode: Bytecode = serde_json::from_str(&format!(
                r#"{{
                  "version": 1,
                  "team": "Smoke",
                  "instructions": [
                    {{"op":"begin_plan","team":"Smoke"}},
                    {{"op":"declare_instance","name":"s","parent":"","team":"Smoke"}},
                    {{"op":"declare_timer","instance":"s","name":"s.tick","offset":1,"period":1}},
                    {{"op":"declare_timer","instance":"s","name":"s.shutdown","offset":0,"period":0,"shutdown":true}},
                    {{"op":"declare_state","instance":"s","name":"s.ticks","type":"int","initial":0}},
                    {{"op":"install_reaction","instance":"s","id":"s.reaction.0","agent":"",
                      "triggers":["s.tick"],"effects":[],"contract":"","prompt":"",
                      "body":"self.ticks += 1; if self.ticks == 3 {{ request_stop(); }}"}},
                    {{"op":"install_reaction","instance":"s","id":"s.reaction.1","agent":"",
                      "triggers":["s.shutdown"],"effects":[],"contract":"","prompt":"",
                      "body":"assert_eq!(self.ticks, {expected}, \"ticks before shutdown\");"}},
                    {{"op":"commit_plan"}}
                  ]
                }}"#
            ))
            .unwrap();
            let state = verify(&bytecode).unwrap();
            let code = crate::reaction::build(&state, dir.path()).unwrap().unwrap();
            let executor = DispatchExecutor {
                workspace_dirs: BTreeMap::new(),
                state: &state,
                code: Some(code),
                abort: Arc::default(),
                agents: Unused,
            };
            run_event_loop(&state, BTreeMap::new(), &executor)
        };

        // The periodic timer would tick forever; the request ends it at three.
        run(3).unwrap();
        let error = format!("{:#}", run(4).unwrap_err());
        assert!(error.contains("ticks before shutdown"), "{error}");
    }

    /// The generated directory belongs to the program, so two runs of it share
    /// one `main.rs` and one cargo target. If they build at once, neither may
    /// end up publishing the other's build under its own source's name.
    #[test]
    #[ignore = "shells out to cargo; run with --ignored"]
    fn two_runs_building_at_once_each_get_their_own_body() {
        let dir = tempfile::tempdir().unwrap();
        let bodied = |body: &str| {
            let mut bytecode = counter_bytecode("");
            for instruction in &mut bytecode.instructions {
                if let Instruction::InstallReaction {
                    body: source,
                    triggers,
                    effects,
                    contract,
                    ..
                } = instruction
                {
                    *source = Some(body.to_string());
                    *triggers = vec!["c.tick".to_string()];
                    *effects = vec!["c.total".to_string()];
                    *contract = "c.total".to_string();
                }
            }
            verify(&bytecode).unwrap()
        };
        // Two different sources, so two different binaries.
        let one = bodied("total = Some(1);");
        let two = bodied("total = Some(2);");

        let at = dir.path().to_path_buf();
        let here = at.clone();
        let built = std::thread::scope(|scope| {
            let first = scope.spawn(|| crate::reaction::build(&one, &here).unwrap().unwrap());
            let second = scope.spawn(|| crate::reaction::build(&two, &at).unwrap().unwrap());
            (first.join().unwrap(), second.join().unwrap())
        });

        let (first, second) = built;
        assert_ne!(first.binary(), second.binary(), "one source, one name");
        let read = |handle: &crate::reaction::Reactions| fs::read(handle.binary()).unwrap();
        assert_ne!(
            read(&first),
            read(&second),
            "a name was published for a build it did not come from"
        );
    }

    /// A build that fails leaves its source behind, so the next attempt sees a
    /// source matching what it would generate. What it must not see is the
    /// binary the *previous* source built, or a broken program would quietly
    /// run the code it replaced.
    #[test]
    #[ignore = "shells out to cargo; run with --ignored"]
    fn a_failed_build_does_not_leave_the_last_body_runnable() {
        let dir = tempfile::tempdir().unwrap();
        let build = |body: &str| {
            let mut bytecode = counter_bytecode("");
            for instruction in &mut bytecode.instructions {
                if let Instruction::InstallReaction {
                    body: source,
                    triggers,
                    effects,
                    contract,
                    ..
                } = instruction
                {
                    // The counter triggers and writes `c.again`, and one local
                    // cannot be both. Only the build matters here.
                    *source = Some(body.to_string());
                    *triggers = vec!["c.tick".to_string()];
                    *effects = vec!["c.total".to_string()];
                    *contract = "c.total".to_string();
                }
            }
            let state = verify(&bytecode).unwrap();
            crate::reaction::build(&state, dir.path())
        };

        // A body that compiles publishes a binary named for its own source.
        let good = build("self.count += 1;").unwrap().unwrap();
        assert!(good.binary().exists());

        // A body that does not compile publishes nothing, and leaves the
        // binary an earlier source built alone — another run may be running it.
        assert!(build("nonexistent_fn();").is_err());
        assert!(
            good.binary().exists(),
            "a failed build took an unrelated binary"
        );

        // And the same broken body still fails rather than hitting a cache.
        assert!(build("nonexistent_fn();").is_err());
    }

    /// A body can leave a descendant behind, and that descendant inherits the
    /// streams. Waiting for them to end is then a wait with no deadline — so
    /// the invocation gives the text a moment and gives up, rather than
    /// outliving the body it was supposed to bound.
    #[cfg(unix)]
    #[test]
    #[ignore = "shells out to cargo; run with --ignored"]
    fn a_descendant_holding_the_streams_does_not_outlast_the_deadline() {
        struct Unused;
        impl ReactionExecutor for Unused {
            fn invoke(&self, _: InvocationSpec) -> Result<BTreeMap<String, Value>> {
                panic!("the reaction has a body, so no agent is asked");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let mut bytecode = slow_bytecode("s.out");
        for instruction in &mut bytecode.instructions {
            if let Instruction::InstallReaction { body, .. } = instruction {
                // Answers at once, but leaves something holding the pipes.
                *body = Some(
                    "std::process::Command::new(\"sleep\").arg(\"30\").spawn().ok(); \
                     out = Some(1);"
                        .to_string(),
                );
            }
        }
        let state = verify(&bytecode).unwrap();
        let code = crate::reaction::build(&state, dir.path()).unwrap().unwrap();
        let spec = invocation_spec(
            &state,
            state.reactions.get_key_value("s.reaction.0").unwrap(),
            &BTreeMap::from([("s.tick".to_string(), json!(1))]),
            &BTreeMap::new(),
            Tag::default(),
        )
        .unwrap();

        let started = std::time::Instant::now();
        let outcome = DispatchExecutor {
            workspace_dirs: BTreeMap::new(),
            state: &state,
            code: Some(code),
            abort: Arc::default(),
            agents: Unused,
        }
        .invoke(spec);

        // The contract requires an effect and the deadline is 200ms, so this
        // fails — the point is that it fails promptly rather than waiting for
        // the descendant.
        assert!(outcome.is_err());
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "waited {:?} for a descendant to let go",
            started.elapsed()
        );
    }

    /// An overrunning body is killed with nothing written, and what that means
    /// is read off the contract, exactly as a silent agent's expiry is.
    #[test]
    #[ignore = "shells out to cargo; run with --ignored"]
    fn a_body_that_overruns_expires_on_its_contract() {
        struct Unused;
        impl ReactionExecutor for Unused {
            fn invoke(&self, _: InvocationSpec) -> Result<BTreeMap<String, Value>> {
                panic!("the reaction has a body, so no agent is asked");
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let run = |contract: &str| {
            let state = verify(&slow_bytecode(contract)).unwrap();
            let code = crate::reaction::build(&state, dir.path()).unwrap().unwrap();
            let spec = invocation_spec(
                &state,
                state.reactions.get_key_value("s.reaction.0").unwrap(),
                &BTreeMap::from([("s.tick".to_string(), json!(1))]),
                &BTreeMap::new(),
                Tag::default(),
            )
            .unwrap();
            DispatchExecutor {
                workspace_dirs: BTreeMap::new(),
                state: &state,
                code: Some(code),
                abort: Arc::default(),
                agents: Unused,
            }
            .invoke(spec)
        };

        // `s.out ?` is a promise the body may keep by staying silent, so the
        // tag completes with no writes.
        assert_eq!(run("s.out ?").unwrap(), BTreeMap::new());

        // `s.out` was required and never arrived. There is no value to invent.
        let error = run("s.out").unwrap_err().to_string();
        assert!(error.contains("requires an effect"), "{error}");
        assert!(error.contains("its body"), "{error}");
    }

    type Completion = mpsc::Receiver<BTreeMap<String, Value>>;

    /// A registered invocation of agent `panel` whose completion is judged by
    /// `command`, run in `dir`, and the runs the registry reported.
    fn checked(
        registry: &InvocationRegistry,
        command: &str,
        dir: &Path,
        within: Duration,
    ) -> (Completion, Arc<Mutex<Vec<crate::check::CheckRun>>>) {
        let runs = Arc::new(Mutex::new(Vec::new()));
        let seen = runs.clone();
        registry.set_check_sink(Box::new(move |reaction, task_id, tag, run| {
            assert_eq!((reaction, task_id, tag), ("reaction.0", 21, (7, 3)));
            seen.lock().unwrap().push(run.clone());
        }));
        let completion = registry
            .register(InvocationRecord {
                id: 21,
                team: "Desk".into(),
                agent: "panel".into(),
                reaction: "reaction.0".into(),
                contract: "answer".into(),
                allowed_effects: BTreeMap::from([("answer".into(), "string".into())]),
                state_types: BTreeMap::from([("notes".into(), "string".into())]),
                trigger_values: BTreeMap::new(),
                prompt: "answer".into(),
                writes: BTreeMap::new(),
                completed: false,
                check: Some(CheckPlan {
                    command: command.into(),
                    worktree: dir.to_path_buf(),
                    temp: dir.join("temp"),
                    deadline: Some(Instant::now() + within),
                    tag: (7, 3),
                }),
                ..Default::default()
            })
            .unwrap();
        (completion, runs)
    }

    fn set_answer(registry: &InvocationRegistry, value: &str) -> Result<Value> {
        registry.execute(
            "Desk",
            "panel",
            None,
            InvocationCommand::SetPort(SetPortArgs {
                task_id: 21,
                port: "answer".into(),
                value: json!(value),
            }),
        )
    }

    fn complete(registry: &InvocationRegistry) -> Result<Value> {
        registry.execute(
            "Desk",
            "panel",
            None,
            InvocationCommand::Complete(CompleteArgs {
                task_id: 21,
                keep: vec![],
            }),
        )
    }

    #[test]
    fn a_failing_check_refuses_with_its_output_and_a_fixed_answer_passes() {
        let dir = tempfile::tempdir().unwrap();
        let registry = InvocationRegistry::default();
        // Passes only for the right answer, read the way a check would: from
        // the file `OMAR_EFFECTS` names.
        let (completion, runs) = checked(
            &registry,
            "grep -q right \"$OMAR_EFFECTS\" || { echo \"task $OMAR_TASK_ID in $OMAR_REACTION: $(cat \"$OMAR_EFFECTS\")\" >&2; exit 4; }",
            dir.path(),
            Duration::from_secs(30),
        );
        set_answer(&registry, "wrong").unwrap();

        let refusal = complete(&registry).unwrap_err().to_string();
        assert!(refusal.contains("check failed (exit 4)"), "{refusal}");
        assert!(
            refusal.contains("task 21 in reaction.0: {\"answer\":\"wrong\"}"),
            "{refusal}"
        );
        assert!(refusal.contains("call omar_complete again"), "{refusal}");
        // Nothing was released, and the invocation is still open and pending.
        assert!(completion.try_recv().is_err());
        let pending = registry
            .execute("Desk", "panel", None, InvocationCommand::Pending)
            .unwrap();
        assert_eq!(pending["pending"].as_array().unwrap().len(), 1);
        // The effects file does not outlive the run.
        assert!(!dir.path().join("temp/omar-effects-21.json").exists());

        // Writes can still change; the second completion re-runs the check.
        set_answer(&registry, "right").unwrap();
        assert_eq!(complete(&registry).unwrap()["status"], json!("complete"));
        assert_eq!(completion.try_recv().unwrap()["answer"], json!("right"));
        // Released once.
        assert!(completion.try_recv().is_err());
        assert_eq!(
            complete(&registry).unwrap()["status"],
            json!("already_complete")
        );

        // Both runs were reported, in order.
        let runs = runs.lock().unwrap();
        assert_eq!(runs.len(), 2);
        assert_eq!(runs[0].exit_code, Some(4));
        assert!(runs[0].output.contains("task 21"));
        assert_eq!(runs[1].exit_code, Some(0));
    }

    #[test]
    fn a_contract_failure_is_refused_before_the_check_runs() {
        let dir = tempfile::tempdir().unwrap();
        let registry = InvocationRegistry::default();
        let (_completion, runs) = checked(&registry, "true", dir.path(), Duration::from_secs(30));
        // `answer` is required and unset.
        assert!(complete(&registry).is_err());
        assert!(runs.lock().unwrap().is_empty());
    }

    #[test]
    fn writes_are_frozen_while_the_check_runs_and_other_calls_still_answer() {
        let dir = tempfile::tempdir().unwrap();
        let registry = InvocationRegistry::default();
        let (completion, _runs) = checked(
            &registry,
            "echo started > running; while [ ! -e go ]; do sleep 0.01; done",
            dir.path(),
            Duration::from_secs(30),
        );
        set_answer(&registry, "v").unwrap();
        let background = registry.clone();
        let waiting = thread::spawn(move || complete(&background));
        while !dir.path().join("running").exists() {
            thread::sleep(Duration::from_millis(10));
        }
        let error = set_answer(&registry, "changed").unwrap_err().to_string();
        assert!(error.contains("check is running"), "{error}");
        // A state write is a write the check would judge too.
        let error = registry
            .execute(
                "Desk",
                "panel",
                None,
                InvocationCommand::SetState(SetStateArgs {
                    task_id: 21,
                    name: "notes".into(),
                    value: json!("changed"),
                }),
            )
            .unwrap_err()
            .to_string();
        assert!(error.contains("check is running"), "{error}");
        assert!(complete(&registry).is_err());
        // The registry is not held: this answers while the check runs.
        registry
            .execute("Desk", "panel", None, InvocationCommand::Pending)
            .unwrap();
        fs::write(dir.path().join("go"), "").unwrap();
        assert!(waiting.join().unwrap().is_ok());
        assert_eq!(completion.try_recv().unwrap()["answer"], json!("v"));
    }

    #[test]
    fn check_writes_stay_frozen_if_committing_cannot_acquire_the_registry() {
        let dir = tempfile::tempdir().unwrap();
        let registry = InvocationRegistry::default();
        let (completion, _) = checked(&registry, "true", dir.path(), Duration::from_secs(30));
        set_answer(&registry, "checked").unwrap();
        let checking = registry.entries.lock().unwrap()[&21].checking.clone();
        // Poison the mutex after the shell passes, exactly where completion
        // must re-acquire it. No timing or competing lock acquisition needed.
        let entries = registry.entries.clone();
        let registry = InvocationRegistry {
            entries,
            ..Default::default()
        };
        let poison = registry.entries.clone();
        registry.set_check_sink(Box::new(move |_, _, _, _| {
            let poison = poison.clone();
            assert!(thread::spawn(move || {
                let _guard = poison.lock().unwrap();
                panic!("prevent check commit");
            })
            .join()
            .is_err());
        }));
        let error = complete(&registry).unwrap_err().to_string();
        assert!(error.contains("registry lock poisoned"), "{error}");
        assert!(
            checking.load(Ordering::Acquire),
            "writes thawed before commit"
        );
        assert!(completion.try_recv().is_err());
    }

    #[test]
    fn a_check_running_at_the_deadline_is_killed_and_refuses() {
        let dir = tempfile::tempdir().unwrap();
        let registry = InvocationRegistry::default();
        let (completion, runs) = checked(
            &registry,
            "sh -c 'echo $$ > child.pid; exec sleep 60' & wait",
            dir.path(),
            Duration::from_millis(500),
        );
        set_answer(&registry, "v").unwrap();
        let refusal = complete(&registry).unwrap_err().to_string();
        assert!(
            refusal.contains("still running at the task's deadline"),
            "{refusal}"
        );
        // The task is over: the agent is not told to try again.
        assert!(refusal.contains("The task has expired"), "{refusal}");
        assert!(!refusal.contains("call omar_complete again"), "{refusal}");
        assert!(completion.try_recv().is_err());
        let runs = runs.lock().unwrap();
        assert_eq!(runs[0].outcome, crate::check::CheckOutcome::TimedOut);
        let pid = fs::read_to_string(dir.path().join("child.pid")).unwrap();
        let alive = Command::new("kill")
            .args(["-0", pid.trim()])
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap()
            .success();
        assert!(!alive, "the check's child {pid} outlived the deadline");
    }

    #[test]
    fn a_check_running_longer_than_the_retry_period_is_not_a_stalled_agent() {
        let dir = tempfile::tempdir().unwrap();
        let registry = InvocationRegistry::default();
        // Holds until `go`, and fails if a state write reached `OMAR_EFFECTS`.
        let (completion, _runs) = checked(
            &registry,
            "echo started > running; if grep -q notes \"$OMAR_EFFECTS\"; then exit 9; fi; while [ ! -e go ]; do sleep 0.01; done",
            dir.path(),
            Duration::from_secs(30),
        );
        set_answer(&registry, "judged").unwrap();
        registry
            .execute(
                "Desk",
                "panel",
                None,
                InvocationCommand::SetState(SetStateArgs {
                    task_id: 21,
                    name: "notes".into(),
                    value: json!("kept"),
                }),
            )
            .unwrap();
        // Idle, an unanswered invocation is what the answer loop retries.
        assert!(!registry.answered(&21));
        let background = registry.clone();
        let waiting = thread::spawn(move || complete(&background));
        let started = Instant::now();
        while !dir.path().join("running").exists() {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the check never started"
            );
            thread::sleep(Duration::from_millis(10));
        }
        // The retry period passes with the check running: no reminder (it is
        // answered) and no restart, which would clear what the check judges.
        assert!(registry.answered(&21));
        assert!(!registry.restarting(&21).unwrap());
        // Whatever clears the record meanwhile, the judged writes are released.
        registry
            .entries
            .lock()
            .unwrap()
            .get_mut(&21)
            .unwrap()
            .record
            .writes
            .clear();
        fs::write(dir.path().join("go"), "").unwrap();
        assert!(waiting.join().unwrap().is_ok());
        assert_eq!(
            completion.try_recv().unwrap(),
            BTreeMap::from([
                ("answer".to_string(), json!("judged")),
                ("notes".to_string(), json!("kept"))
            ])
        );
    }

    #[test]
    fn only_a_failed_check_leaves_the_task_open_in_its_refusal() {
        let run = |outcome| crate::check::CheckRun {
            started_ms: 0,
            ended_ms: 0,
            outcome,
            exit_code: None,
            output: "out".into(),
            truncated: false,
        };
        use crate::check::CheckOutcome::*;
        let failed = refusal(&run(Failed));
        assert!(failed.contains("call omar_complete again"), "{failed}");
        let cancelled = refusal(&run(Cancelled));
        assert!(cancelled.contains("The task has ended"), "{cancelled}");
        assert!(
            !cancelled.contains("call omar_complete again"),
            "{cancelled}"
        );
        let timed_out = refusal(&run(TimedOut));
        assert!(timed_out.contains("The task has expired"), "{timed_out}");
        assert!(!timed_out.contains("writes are kept"), "{timed_out}");
    }

    #[test]
    fn a_check_ends_at_the_deadline_the_wait_for_the_answer_sets() {
        let dir = tempfile::tempdir().unwrap();
        let registry = InvocationRegistry::default();
        let (completion, runs) = checked(&registry, "true", dir.path(), Duration::from_secs(30));
        set_answer(&registry, "v").unwrap();
        // Before the wait sets it a check is unbounded, not already expired.
        registry
            .entries
            .lock()
            .unwrap()
            .get_mut(&21)
            .unwrap()
            .record
            .check
            .as_mut()
            .unwrap()
            .deadline = None;
        assert!(complete(&registry).is_ok());
        assert!(completion.try_recv().is_ok());

        // The wait's end bounds a check that starts after it is set.
        let registry = InvocationRegistry::default();
        let (completion, runs_late) =
            checked(&registry, "sleep 60", dir.path(), Duration::from_secs(60));
        set_answer(&registry, "v").unwrap();
        registry.set_check_deadline(&21, Instant::now() + Duration::from_millis(300));
        let refusal = complete(&registry).unwrap_err().to_string();
        assert!(refusal.contains("The task has expired"), "{refusal}");
        assert!(completion.try_recv().is_err());
        assert_eq!(
            runs_late.lock().unwrap()[0].outcome,
            crate::check::CheckOutcome::TimedOut
        );
        assert_eq!(runs.lock().unwrap().len(), 1);
    }

    #[test]
    fn ending_the_invocation_kills_a_check_still_running() {
        let dir = tempfile::tempdir().unwrap();
        let registry = InvocationRegistry::default();
        let (_completion, runs) = checked(
            &registry,
            "echo $$ > pid; exec sleep 60",
            dir.path(),
            Duration::from_secs(60),
        );
        set_answer(&registry, "v").unwrap();
        let background = registry.clone();
        let waiting = thread::spawn(move || complete(&background));
        while !dir.path().join("pid").exists() {
            thread::sleep(Duration::from_millis(10));
        }
        // What the executor does when the invocation expires.
        registry.remove(&21);
        let refusal = waiting.join().unwrap().unwrap_err().to_string();
        assert!(!refusal.is_empty());
        assert_eq!(
            runs.lock().unwrap()[0].outcome,
            crate::check::CheckOutcome::Cancelled
        );
    }

    #[test]
    fn a_refusal_keeps_the_end_of_long_output_and_says_it_was_cut() {
        let dir = tempfile::tempdir().unwrap();
        let registry = InvocationRegistry::default();
        let (_completion, _runs) = checked(
            &registry,
            "head -c 100000 </dev/zero | tr '\\0' 0; echo; echo FINAL LINE; exit 1",
            dir.path(),
            Duration::from_secs(30),
        );
        set_answer(&registry, "v").unwrap();
        let refusal = complete(&registry).unwrap_err().to_string();
        assert!(refusal.contains("only the last 16384 bytes"), "{refusal}");
        assert!(refusal.ends_with("FINAL LINE\n"), "{refusal}");
        assert!(refusal.len() < crate::check::OUTPUT_LIMIT + 600);
    }

    #[test]
    fn a_check_is_a_task_clause_the_vm_verifies() {
        let task = |agent: &str, backend: &str, body: &str, check: &str| {
            serde_json::from_str::<Bytecode>(&format!(
                r#"{{"version":1,"team":"Desk","instructions":[
                  {{"op":"begin_plan","team":"Desk"}},
                  {{"op":"spawn_agent","name":"panel","backend":"{backend}"}},
                  {{"op":"define_port","kind":"input","name":"topic","type":"string"}},
                  {{"op":"define_port","kind":"output","name":"verdict","type":"string"}},
                  {{"op":"install_reaction","id":"reaction.0","agent":"{agent}",
                   "triggers":["topic"],"effects":["verdict"],"contract":"verdict",
                   {body},"check":"{check}"}},
                  {{"op":"commit_plan"}}]}}"#
            ))
            .unwrap()
        };
        let state = verify(&task("panel", "Web", r#""prompt":"p""#, "true")).unwrap();
        assert_eq!(state.reactions["reaction.0"].check.as_deref(), Some("true"));
        // An invalid runtime root proves refusal happens before launch can
        // write anything or create a sandbox; no external tools are invoked.
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("not-a-directory");
        fs::write(&root, "occupied").unwrap();
        let bytecode = task("panel", "Web", r#""prompt":"p""#, "true");
        let error = launch(
            &state,
            &bytecode,
            TopologyRunConfig {
                run_id: None,
                ea_id: 0,
                omar_dir: &root,
                generated: dir.path(),
                base_prefix: "check-test-",
                health_idle_warning: 15,
                sandbox_template: Some("unused@sha256:unused"),
                inputs: &[],
                replace: false,
                retry: Duration::from_secs(1),
                pace: Pace::Fast,
                diagram_address: None,
                diagram_ready: None,
                panel_ready: None,
                checkpoint_policy: None,
                keep_workspaces: false,
                program_path: None,
                inbox: None,
                trace_path: None,
                secrets: Default::default(),
            },
            None,
        )
        .err()
        .unwrap()
        .to_string();
        assert_eq!(error, "task 'reaction.0' has a `check` on a Web agent, which does not run in a sandbox yet; run with --no-sandbox");
        let error = verify(&task("panel", "Web", r#""prompt":"p""#, "  "))
            .unwrap_err()
            .to_string();
        assert!(error.contains("empty check"), "{error}");
        let error = verify(&task("", "Web", r#""prompt":"","body":"x""#, "true"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("cannot have a check"), "{error}");
    }

    /// `coder : Claude per tag` as `omarc` emits it, at `version`.
    fn lifetime_program(version: u32, backend: &str, lifetime: Option<Value>) -> Bytecode {
        let mut agent =
            json!({"op":"spawn_agent","instance":"t","name":"t.coder","backend":backend});
        if let Some(lifetime) = lifetime {
            agent["lifetime"] = lifetime;
        }
        serde_json::from_value(json!({
            "version": version,
            "team": "Scoped",
            "instructions": [
                {"op":"begin_plan","team":"Scoped"},
                {"op":"declare_instance","name":"t","parent":"","team":"T"},
                agent,
                {"op":"commit_plan"}
            ]
        }))
        .unwrap()
    }

    fn per(unit: &str, count: u32) -> Option<Value> {
        Some(json!({"unit": unit, "count": count}))
    }

    #[test]
    fn a_lifetime_is_carried_and_none_is_not_written() {
        let program = lifetime_program(2, "Claude", per("tag", 3));
        let state = verify(&program).unwrap();
        let lifetime = state.agents["t.coder"].lifetime.unwrap();
        assert_eq!(
            lifetime,
            Lifetime {
                unit: LifetimeUnit::Tag,
                count: 3
            }
        );
        assert_eq!(lifetime.to_string(), "per 3 tags");
        // Round trips through the bytecode a checkpoint keeps as program.json.
        let kept: Bytecode =
            serde_json::from_value(serde_json::to_value(&program).unwrap()).unwrap();
        assert_eq!(kept.instructions, program.instructions);
        assert_eq!(
            serde_json::to_value(&kept.instructions[2]).unwrap()["lifetime"],
            json!({"unit":"tag","count":3})
        );
        assert_eq!(
            serde_json::to_value(&state.agents["t.coder"]).unwrap()["lifetime"],
            json!({"unit":"tag","count":3})
        );
        for (count, unit, spelled) in [
            (1, "task", "per task"),
            (1, "tag", "per tag"),
            (5, "task", "per 5 tasks"),
        ] {
            let state = verify(&lifetime_program(2, "Stub", per(unit, count))).unwrap();
            assert_eq!(
                state.agents["t.coder"].lifetime.unwrap().to_string(),
                spelled
            );
        }
        // Without one the agent's bytecode and state are as they always were.
        let plain = lifetime_program(1, "Claude", None);
        let state = verify(&plain).unwrap();
        assert_eq!(state.agents["t.coder"].lifetime, None);
        assert!(serde_json::to_value(&plain.instructions[2])
            .unwrap()
            .get("lifetime")
            .is_none());
        assert!(serde_json::to_value(&state.agents["t.coder"])
            .unwrap()
            .get("lifetime")
            .is_none());
    }

    /// `coder : Backend(model = "...")` as `omarc` emits it, at `version`.
    fn modelled_program(version: u32, backend: &str, model: &str) -> Bytecode {
        serde_json::from_value(json!({
            "version": version,
            "team": "Scoped",
            "instructions": [
                {"op":"begin_plan","team":"Scoped"},
                {"op":"declare_instance","name":"t","parent":"","team":"T"},
                {"op":"spawn_agent","instance":"t","name":"t.coder","backend":backend,"model":model},
                {"op":"commit_plan"}
            ]
        }))
        .unwrap()
    }

    #[test]
    fn an_agent_model_is_carried_and_the_default_is_not_written() {
        let program = modelled_program(1, "Claude", "claude-haiku-5-5");
        let state = verify(&program).unwrap();
        assert_eq!(
            state.agents["t.coder"].model.as_deref(),
            Some("claude-haiku-5-5")
        );
        let kept: Bytecode =
            serde_json::from_value(serde_json::to_value(&program).unwrap()).unwrap();
        assert_eq!(kept.instructions, program.instructions);
        assert_eq!(
            serde_json::to_value(&state.agents["t.coder"]).unwrap()["model"],
            json!("claude-haiku-5-5")
        );
        // No model: neither the instruction nor the state mention one.
        let plain = lifetime_program(1, "Claude", None);
        let state = verify(&plain).unwrap();
        assert_eq!(state.agents["t.coder"].model, None);
        assert!(serde_json::to_value(&plain.instructions[2])
            .unwrap()
            .get("model")
            .is_none());
        assert!(serde_json::to_value(&state.agents["t.coder"])
            .unwrap()
            .get("model")
            .is_none());
        // Every backend that can take one.
        for backend in ["Claude", "Codex", "Cursor", "OpenCode", "Pi", "Agy", "Jev"] {
            verify(&modelled_program(1, backend, "m")).unwrap();
        }
    }

    #[test]
    fn a_relaunched_window_keeps_the_agents_model() {
        let state = verify(
            &serde_json::from_value::<Bytecode>(json!({
                "version": 3, "team": "Scoped", "instructions": [
                    {"op":"begin_plan","team":"Scoped"},
                    {"op":"spawn_agent","name":"coder","backend":"Claude",
                     "lifetime":{"unit":"task","count":1},"model":"claude-haiku-5-5"},
                    {"op":"commit_plan"}
                ]
            }))
            .unwrap(),
        )
        .unwrap();
        let agent = &state.agents["coder"];
        assert_eq!(
            agent.lifetime,
            Some(Lifetime {
                unit: LifetimeUnit::Task,
                count: 1
            })
        );
        // The launcher is given the agent's state afresh for each window, so
        // the first launch of every window is this one, and carries the flag.
        for window in 0..3 {
            let command = model_command(agent, "claude", "claude --some-flag").unwrap();
            assert_eq!(
                command, "claude --some-flag --model 'claude-haiku-5-5'",
                "window {window}"
            );
        }
        // No model, no flag.
        let plain = AgentState {
            model: None,
            ..agent.clone()
        };
        assert_eq!(
            model_command(&plain, "claude", "claude --some-flag").unwrap(),
            "claude --some-flag"
        );
    }

    #[test]
    fn an_agent_model_is_refused_where_it_could_be_dropped_or_misused() {
        for backend in ["Web", "Stub", "Nope"] {
            let error = verify(&modelled_program(1, backend, "m"))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("cannot take one")
                    && error.contains("supported: claude, codex, cursor, opencode, pi, agy, jev"),
                "{backend}: {error}"
            );
        }
        for model in ["", "a b", "--x", "a'b", "a;b", "$(x)", "a\nb"] {
            let error = verify(&modelled_program(1, "Claude", model))
                .unwrap_err()
                .to_string();
            assert!(error.contains("invalid model"), "{model:?}: {error}");
        }
        for model in [
            "claude-sonnet-5-5",
            "openrouter/nvidia/x:free",
            "sonnet:high",
            "gpt-5.1",
            "opus[1m]",
        ] {
            assert!(valid_model(model), "{model}");
        }
    }

    #[test]
    fn a_lifetime_is_refused_where_it_could_be_dropped_or_unkept() {
        // Version 1 is what a runtime that predates lifetimes reads, ignoring
        // `lifetime`: such a program would keep the conversation.
        let error = verify(&lifetime_program(1, "Claude", per("tag", 1)))
            .unwrap_err()
            .to_string();
        assert!(error.contains("needs bytecode version 2"), "{error}");
        // A backend that cannot promise a fresh conversation is refused before
        // anything starts, naming what can.
        for backend in ["Web", "Agy", "Antigravity", "Cursor", "Nope"] {
            let error = verify(&lifetime_program(2, backend, per("task", 5)))
                .unwrap_err()
                .to_string();
            assert!(
                error.contains(&format!(
                    "agent 't.coder' resets its conversation (per 5 tasks), but backend '{backend}' cannot start a fresh conversation"
                )) && error.contains("supported: claude, codex, opencode, pi, jev, stub"),
                "{backend}: {error}"
            );
        }
        for backend in ["Claude", "Codex", "OpenCode", "Pi", "Jev", "Stub"] {
            verify(&lifetime_program(2, backend, per("tag", 1))).unwrap();
        }
        // Never a count of nothing.
        let error = verify(&lifetime_program(2, "Claude", per("tag", 0)))
            .unwrap_err()
            .to_string();
        assert!(error.contains("at least 1"), "{error}");
        // A lifetime this runtime does not know is an error, not the default.
        for lifetime in [
            json!({"unit":"week","count":1}),
            json!({"unit":"tag"}),
            json!({"unit":"tag","count":1,"extra":true}),
            json!("tag"),
        ] {
            let unknown = serde_json::from_value::<Bytecode>(json!({
                "version": 2, "team": "Scoped", "instructions": [
                    {"op":"begin_plan","team":"Scoped"},
                    {"op":"spawn_agent","name":"coder","backend":"Claude","lifetime":lifetime},
                    {"op":"commit_plan"}
                ]
            }));
            assert!(unknown.is_err(), "{lifetime}");
        }
        // Nor does a newer version pass.
        assert!(verify(&lifetime_program(6, "Claude", per("tag", 1))).is_err());
    }

    /// Which window each of an agent's invocations, at `tags`, falls in: the
    /// runtime's own rule, driven the way `admit` drives it.
    fn windows_of(lifetime: Lifetime, tags: &[(u64, u64)]) -> Vec<usize> {
        let tag = |(timestamp, microstep)| Tag {
            timestamp,
            microstep,
        };
        let mut windows = Vec::new();
        let mut open: Option<(usize, Used)> = None;
        for &at in tags {
            let at = tag(at);
            let window = match open {
                Some((window, mut used)) if !used.spent(lifetime, at) => {
                    used.take(at);
                    open = Some((window, used));
                    window
                }
                _ => {
                    let window = windows.last().map_or(0, |last| last + 1);
                    open = Some((window, Used::first(at)));
                    window
                }
            };
            windows.push(window);
        }
        windows
    }

    fn life(unit: LifetimeUnit, count: u32) -> Lifetime {
        Lifetime { unit, count }
    }

    #[test]
    fn closing_remaining_windows_reports_unconfirmed_cleanup() {
        let dir = tempfile::tempdir().unwrap();
        // A socket below a regular file makes cleanup fail without reaching
        // any tmux server or starting a worker.
        let socket_parent = dir.path().join("not-a-directory");
        fs::write(&socket_parent, "").unwrap();
        let mut state = verify(&lifetime_program(2, "Stub", per("task", 5))).unwrap();
        state
            .agents
            .insert("t.other".into(), state.agents["t.coder"].clone());
        let launcher = AgentLauncher {
            run_id: None,
            evidence_directory: None,
            client: TmuxClient::on_socket(socket_parent.join("socket").display().to_string()),
            team: state.team.clone(),
            runtime_dir: dir.path().to_owned(),
            omar_dir: dir.path().to_owned(),
            ea_id: 0,
            base_prefix: "test-".into(),
            health_idle_warning: 15,
            endpoint: String::new(),
            token: String::new(),
            effect_schemas: BTreeMap::new(),
            workspaces: BTreeMap::new(),
            resumed: String::new(),
            one_task: BTreeSet::new(),
            setups: BTreeSet::new(),
            trusted: Arc::new(Mutex::new(crate::backend::codex::TrustedProjects::at(None))),
            abort: Arc::default(),
            secrets: Default::default(),
            sandboxed: false,
        };
        let deployment = Arc::new(Mutex::new(deploy::DeploymentRecord::create(
            &state.team,
            BTreeMap::new(),
        )));
        let workers = ScopedWorkers::new(&state, launcher, deployment, None)
            .unwrap()
            .unwrap();
        for agent in state.agents.keys() {
            let mut used = Used::first(Tag::default());
            used.take(Tag::default());
            *workers.slot(agent) = Some(Window {
                agent: agent.clone(),
                attempt: manager::TopologyAttempt {
                    id: agent.clone(),
                    key: String::new(),
                    native_session: String::new(),
                },
                session: agent.clone(),
                tree: Vec::new(),
                sessions: BTreeSet::new(),
                since: std::time::SystemTime::now(),
                conversation: String::new(),
                used,
                failed: false,
                record: json!({"logical_agent": agent}),
            });
        }

        let error = workers.close_all().unwrap_err();
        assert!(
            error
                .to_string()
                .contains("could not stop the worker of agent 't.coder'"),
            "{error:#}"
        );
        assert!(format!("{error:#}").contains("tmux session state is unknown"));
        // One failure must not prevent closing the other remaining windows.
        assert!(workers
            .windows
            .values()
            .all(|slot| slot.lock().unwrap().is_none()));
        let records: Vec<Value> = fs::read_to_string(&workers.log)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records.len(), 2);
        assert!(records
            .iter()
            .all(|record| record["cleanup_status"] == "unconfirmed"));
        workers.close_all().unwrap();

        // After a hard stop, no replacement worker is started: a relaunch or
        // a new window is refused before anything is spawned.
        workers.launcher.abort.store(true, Ordering::Release);
        let agent = &state.agents["t.coder"];
        let refused = workers.launcher.launch("t.coder", agent, None).unwrap_err();
        assert!(refused.to_string().contains("hard stopped"), "{refused:#}");
    }

    #[test]
    fn a_hard_stop_keeps_an_unconfirmed_worker_stop_as_a_cleanup_failure() {
        let cut = || {
            Ok(LoopEnd::Cut {
                settled: Settled {
                    outputs: BTreeMap::new(),
                    state_vars: BTreeMap::new(),
                },
                at: None,
            })
        };
        // Not a failure of the run, but not a clean teardown either: the
        // workspaces must not be finalized while the worker may be writing.
        let (cleanup, unconfirmed) =
            excuse_cut_cleanup(&cut(), Err(anyhow::anyhow!("worker still running")));
        assert!(cleanup.is_ok());
        assert_eq!(unconfirmed, vec!["worker still running".to_string()]);
        let (cleanup, unconfirmed) = excuse_cut_cleanup(&cut(), Ok(()));
        assert!(cleanup.is_ok() && unconfirmed.is_empty());
        // Any other ending keeps it the error it is.
        let completed = Ok(LoopEnd::Completed(Settled {
            outputs: BTreeMap::new(),
            state_vars: BTreeMap::new(),
        }));
        let (cleanup, unconfirmed) =
            excuse_cut_cleanup(&completed, Err(anyhow::anyhow!("worker still running")));
        assert!(cleanup.is_err() && unconfirmed.is_empty());
    }

    #[test]
    fn per_task_gives_every_invocation_a_window_of_its_own() {
        // Two in one tag are still two windows.
        assert_eq!(
            windows_of(life(LifetimeUnit::Task, 1), &[(1, 0), (1, 0), (2, 0)]),
            [0, 1, 2]
        );
        assert!(Used::first(Tag::default()).exhausted(life(LifetimeUnit::Task, 1)));
    }

    #[test]
    fn per_n_tasks_ends_a_window_after_that_many_invocations() {
        // Three invocations, two windows.
        assert_eq!(
            windows_of(life(LifetimeUnit::Task, 2), &[(1, 0), (1, 0), (2, 0)]),
            [0, 0, 1]
        );
        let mut used = Used::first(Tag::default());
        assert!(!used.exhausted(life(LifetimeUnit::Task, 2)));
        used.take(Tag::default());
        assert!(used.exhausted(life(LifetimeUnit::Task, 2)));
    }

    #[test]
    fn per_tag_shares_one_window_between_invocations_in_a_tag() {
        // The same agent twice in one tag (a loop's second reaction arrives at
        // the same tag) shares a conversation; the next tag starts another.
        assert_eq!(
            windows_of(
                life(LifetimeUnit::Tag, 1),
                &[(1, 0), (1, 0), (2, 0), (2, 0)]
            ),
            [0, 0, 1, 1]
        );
        // A tag is a timestamp and a microstep: a loop through `after 0`
        // reaches a new tag on every pass.
        assert_eq!(
            windows_of(life(LifetimeUnit::Tag, 1), &[(1, 0), (1, 1), (1, 2)]),
            [0, 1, 2]
        );
        // Tags cannot say a window is over: the agent may run in it again.
        assert!(!Used::first(Tag::default()).exhausted(life(LifetimeUnit::Tag, 1)));
    }

    #[test]
    fn per_n_tags_counts_only_the_tags_the_agent_runs_in() {
        // Other agents' tags (here 2, 3, 4, 6, 7, 8) never reach this one, so
        // they do not shorten its window: it runs at 1, 5 and 9.
        assert_eq!(
            windows_of(life(LifetimeUnit::Tag, 2), &[(1, 0), (5, 0), (9, 0)]),
            [0, 0, 1]
        );
        assert_eq!(
            windows_of(
                life(LifetimeUnit::Tag, 2),
                &[(1, 0), (1, 0), (2, 0), (3, 0), (3, 0), (4, 0)]
            ),
            [0, 0, 0, 1, 1, 1]
        );
    }

    /// A conversation a backend minted is taken only when it is new: not
    /// empty, not one any attempt reported before, and passing the backend's
    /// own proof. Whatever is refused is never taken later either.
    #[test]
    fn a_reported_conversation_is_refused_unless_it_is_shown_new() {
        let seen = Mutex::new(Ok(BTreeSet::new()));
        let fresh = |reported: &str, seen: &Mutex<Result<BTreeSet<String>, String>>| {
            fresh_conversation(Freshness::Reported, "chosen", reported, seen, || Ok(()))
        };
        fresh("first", &seen).unwrap();
        let reused = fresh("first", &seen).unwrap_err().to_string();
        assert!(
            reused.contains("an earlier attempt already had"),
            "{reused}"
        );
        for empty in ["", "  "] {
            let error = fresh(empty, &seen).unwrap_err().to_string();
            assert!(error.contains("empty conversation id"), "{error}");
        }
        let unproved = fresh_conversation(Freshness::Reported, "chosen", "forked", &seen, || {
            bail!("it was forked from another thread")
        })
        .unwrap_err();
        assert!(
            format!("{unproved:#}").contains("it was forked from another thread"),
            "{unproved:#}"
        );
        assert!(fresh("forked", &seen).is_err());
        // Nor is a minted id taken when the earlier ones are unknown.
        let unknown = Mutex::new(Err("unreadable log".to_string()));
        let error = fresh("second", &unknown).unwrap_err().to_string();
        assert!(error.contains("unreadable log"), "{error}");
    }

    /// A chosen conversation must be the one given; its proof still runs; and
    /// it closes the id to a later minted report.
    #[test]
    fn a_chosen_conversation_must_be_the_one_given() {
        let seen = Mutex::new(Ok(BTreeSet::new()));
        let error = fresh_conversation(Freshness::Chosen, "given", "other", &seen, || Ok(()))
            .unwrap_err()
            .to_string();
        assert!(error.contains("not the new conversation given"), "{error}");
        assert!(
            fresh_conversation(Freshness::Chosen, "given", "given", &seen, || bail!("no")).is_err()
        );
        assert!(fresh_conversation(Freshness::Reported, "x", "given", &seen, || Ok(())).is_err());
        // An unreadable log does not stand in the way of an id minted for
        // this attempt alone.
        let unknown = Mutex::new(Err("unreadable log".to_string()));
        fresh_conversation(Freshness::Chosen, "new", "new", &unknown, || Ok(())).unwrap();
    }

    /// The conversations a resumed run must not take again are every one its
    /// log recorded; a log that cannot be read is an error, not empty.
    #[test]
    fn earlier_conversations_are_read_from_the_attempt_log() {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("attempts.jsonl");
        assert_eq!(reported_conversations(&log), Ok(BTreeSet::new()));
        fs::write(
            &log,
            "{\"native_session_id\":null,\"outcome\":\"started\"}\n\
             {\"native_session_id\":\"a\",\"outcome\":\"started\"}\n\
             {\"native_session_id\":\"a\",\"outcome\":\"completed\"}\n\
             {\"native_session_id\":\"b\",\"outcome\":\"failed\"}\n",
        )
        .unwrap();
        assert_eq!(
            reported_conversations(&log),
            Ok(BTreeSet::from(["a".to_string(), "b".to_string()]))
        );
        let seen = Mutex::new(reported_conversations(&log));
        assert!(fresh_conversation(Freshness::Reported, "x", "b", &seen, || Ok(())).is_err());
        fs::write(&log, "{\"native_session_id\":\"a\"}\n{\"native_sess").unwrap();
        assert!(reported_conversations(&log).is_err());
    }

    #[test]
    fn only_the_attempt_an_invocation_was_started_for_may_answer_it() {
        let registry = InvocationRegistry::default();
        let completion = registry
            .register(InvocationRecord {
                id: 9,
                team: "Scoped".into(),
                agent: "t.coder".into(),
                reaction: "t.reaction.0".into(),
                contract: "t.out".into(),
                allowed_effects: BTreeMap::from([("t.out".into(), "string".into())]),
                trigger_values: BTreeMap::new(),
                prompt: "go".into(),
                writes: BTreeMap::new(),
                completed: false,
                attempt: Some("second".into()),
                ..Default::default()
            })
            .unwrap();
        let set = || {
            InvocationCommand::SetPort(SetPortArgs {
                task_id: 9,
                port: "t.out".into(),
                value: json!("v"),
            })
        };
        let complete = || {
            InvocationCommand::Complete(CompleteArgs {
                task_id: 9,
                keep: vec![],
            })
        };
        // The worker of an earlier attempt has the same name, and is refused;
        // so is a call that names no attempt at all.
        for stale in [Some("first"), None] {
            let error = registry
                .execute("Scoped", "t.coder", stale, set())
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("belongs to another worker attempt") && !error.contains("second"),
                "{error}"
            );
            assert!(registry
                .execute("Scoped", "t.coder", stale, complete())
                .is_err());
            let pending = registry
                .execute("Scoped", "t.coder", stale, InvocationCommand::Pending)
                .unwrap();
            assert_eq!(pending["pending"], json!([]));
        }
        assert!(completion.try_recv().is_err(), "a stale attempt published");
        registry
            .execute("Scoped", "t.coder", Some("second"), set())
            .unwrap();
        registry
            .execute("Scoped", "t.coder", Some("second"), complete())
            .unwrap();
        assert_eq!(completion.try_recv().unwrap()["t.out"], json!("v"));
        // A duplicate completion publishes nothing more.
        assert_eq!(
            registry
                .execute("Scoped", "t.coder", Some("second"), complete())
                .unwrap()["status"],
            json!("already_complete")
        );
        assert!(completion.try_recv().is_err());
        // Nor can anything answer once the invocation is over.
        registry.remove(&9);
        assert!(registry
            .execute("Scoped", "t.coder", Some("second"), complete())
            .is_err());
    }
}
