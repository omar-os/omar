//! How much of a subscription's usage limits is used, and what a run does
//! about it.
//!
//! Claude Code and Codex report their limits while an agent works
//! (`backend::events::Event::Limits`). Each workflow runner keeps its own credential-scoped
//! reading below `<omar_dir>/limits/workers/`. With `[limits]` in
//! `config.toml` a run acts on them:
//!
//! - `pause_at = 85`: at 85% used, no new tag starts. The run is paused at a
//!   checkpoint, as `omar pause` does, and `omar resume` continues it.
//! - `wrap_up_at = 95`: at 95% used, an agent still working is told to save
//!   its work, write down what is left, and complete its task.
//!
//! Without them nothing changes. A backend that runs on an API key reports no
//! limits, so it never pauses a run.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

/// `[limits]` in `config.toml`, in percent used.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Policy {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pause_at: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wrap_up_at: Option<u8>,
}

impl Policy {
    /// Nothing is set, so nothing is written to a saved config either.
    pub fn is_off(&self) -> bool {
        *self == Self::default()
    }

    pub fn load(omar_dir: &Path) -> Result<Self> {
        #[derive(Deserialize)]
        struct File {
            #[serde(default)]
            limits: Policy,
        }
        let path = omar_dir.join("config.toml");
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default())
            }
            Err(error) => return Err(error).with_context(|| format!("read {}", path.display())),
        };
        let policy = toml::from_str::<File>(&text)
            .with_context(|| format!("[limits] in {}", path.display()))?
            .limits;
        for at in [policy.pause_at, policy.wrap_up_at].into_iter().flatten() {
            ensure!((1..=100).contains(&at), "[limits]: {at} is not 1 to 100");
        }
        Ok(policy)
    }
}

/// One limit's reading: the 5-hour window, the weekly one.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Window {
    pub name: String,
    /// Percent used.
    pub used: f64,
    /// Unix seconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<u64>,
}

fn window_name(minutes: Option<u64>) -> String {
    match minutes {
        Some(300) => "5-hour".into(),
        Some(10080) => "weekly".into(),
        Some(minutes) => format!("{minutes}-minute"),
        None => "usage".into(),
    }
}

/// The windows in a Claude Code `rate_limit_event`'s `rate_limit_info`.
pub fn claude(info: &serde_json::Value) -> Vec<Window> {
    [("five_hour", 300), ("seven_day", 10080)]
        .into_iter()
        .filter_map(|(key, minutes)| {
            let window = &info["unifiedWindows"][key];
            Some(Window {
                name: window_name(Some(minutes)),
                // A fraction there; one decimal keeps 0.57 from being 56.99.
                used: (window["utilization"].as_f64()? * 1000.0).round() / 10.0,
                resets_at: window["resetsAt"].as_u64(),
            })
        })
        .collect()
}

/// The windows in Codex's `account/rateLimits/updated`. A limit of one model
/// or feature (`limitId` other than `codex`) is not the account's.
pub fn codex(limits: &serde_json::Value) -> Vec<Window> {
    if limits["limitId"].as_str().is_some_and(|id| id != "codex") {
        return Vec::new();
    }
    ["primary", "secondary"]
        .into_iter()
        .filter_map(|key| {
            let window = &limits[key];
            Some(Window {
                name: window_name(window["windowDurationMins"].as_u64()),
                used: window["usedPercent"].as_f64()?,
                resets_at: window["resetsAt"].as_u64(),
            })
        })
        .collect()
}

/// The run's private worker namespace. The run's invocation token is hashed,
/// never stored: another run, EA, backend or logical agent cannot supply its
/// quota. This avoids guessing account identity from provider credential files.
#[derive(Clone, Debug)]
pub struct Scope {
    backend: String,
    id: String,
}

pub fn workflow_scope(backend: &str, token: &str, agent: &str) -> Scope {
    use sha2::{Digest, Sha256};
    let identity = serde_json::to_vec(&(backend, token, agent)).expect("strings");
    Scope {
        backend: backend.into(),
        id: format!("{:x}", Sha256::digest(identity)),
    }
}

#[derive(Serialize, Deserialize)]
struct Reading {
    generation: String,
    credential: String,
    windows: BTreeMap<String, Window>,
}

struct Writer {
    scope: Scope,
    generation: String,
    credential: String,
}

fn path(omar_dir: &Path, scope: &Scope) -> PathBuf {
    omar_dir
        .join("limits/workers")
        .join(format!("{}.json", scope.id))
}

/// Hold a stable lock file for the entire read/merge/replace operation.
/// The data file is renamed, so locking that file would lock an old inode.
fn lock(omar_dir: &Path, scope: &Scope) -> Result<std::fs::File> {
    let path = path(omar_dir, scope).with_extension("lock");
    std::fs::create_dir_all(path.parent().expect("a file in limits/"))?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    file.lock()?;
    Ok(file)
}

fn read(omar_dir: &Path, scope: &Scope) -> Result<Option<Reading>> {
    match std::fs::read(path(omar_dir, scope)) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn write(omar_dir: &Path, scope: &Scope, reading: &Reading) -> Result<()> {
    let path = path(omar_dir, scope);
    let staged = path.with_extension(uuid::Uuid::new_v4().to_string());
    let result = (|| {
        std::fs::write(&staged, serde_json::to_vec(reading)?)?;
        std::fs::rename(&staged, &path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(staged);
    }
    result
}

/// A new worker may have a different login or API credential. Clear its old
/// reading before accepting events, and reject late writes from the old runner.
fn start(omar_dir: &Path, scope: Scope, credential: String) -> Result<Writer> {
    let _lock = lock(omar_dir, &scope)?;
    let generation = uuid::Uuid::new_v4().to_string();
    write(
        omar_dir,
        &scope,
        &Reading {
            generation: generation.clone(),
            credential: credential.clone(),
            windows: BTreeMap::new(),
        },
    )?;
    Ok(Writer {
        scope,
        generation,
        credential,
    })
}

fn subscription(scope: &Scope, credential: &str) -> bool {
    credential == crate::usage::LOGIN
        || (scope.backend == "claude" && credential == "CLAUDE_CODE_OAUTH_TOKEN")
}

fn record(omar_dir: &Path, writer: &Writer, windows: &[Window]) -> Result<()> {
    if !subscription(&writer.scope, &writer.credential) {
        return Ok(());
    }
    let _lock = lock(omar_dir, &writer.scope)?;
    let Some(mut latest) = read(omar_dir, &writer.scope)? else {
        return Ok(());
    };
    if latest.generation != writer.generation || latest.credential != writer.credential {
        return Ok(());
    }
    for window in windows {
        latest.windows.insert(window.name.clone(), window.clone());
    }
    write(omar_dir, &writer.scope, &latest)
}

/// The fullest of `windows` at or past `at` percent, in words. A window whose
/// reset time has passed is empty again.
fn reached<'a>(
    backend: &str,
    windows: impl IntoIterator<Item = &'a Window>,
    at: u8,
    now: u64,
) -> Option<String> {
    let window = windows
        .into_iter()
        .filter(|w| w.used >= f64::from(at) && w.resets_at.is_none_or(|reset| reset > now))
        .max_by(|a, b| a.used.total_cmp(&b.used))?;
    let resets = window
        .resets_at
        .and_then(|at| chrono::DateTime::from_timestamp(at as i64, 0))
        .map(|at| format!(", resets {}", at.format("%Y-%m-%d %H:%M UTC")))
        .unwrap_or_default();
    Some(format!(
        "{backend}'s {} limit is {}% used{resets}",
        window.name, window.used
    ))
}

/// Why a run on `backends` must start nothing new, if it must.
pub fn pause_reason<'a>(
    policy: Policy,
    omar_dir: &Path,
    scopes: impl IntoIterator<Item = &'a Scope>,
    now: u64,
) -> Option<String> {
    let at = policy.pause_at?;
    scopes.into_iter().find_map(|scope| {
        let latest = read(omar_dir, scope).ok()??;
        if !subscription(scope, &latest.credential) {
            return None;
        }
        reached(&scope.backend, latest.windows.values(), at, now)
    })
}

/// A runner's side: keeps each reading, and tells a workflow agent once per
/// turn to wrap up.
pub struct Watch {
    omar_dir: PathBuf,
    writer: Option<Writer>,
    wrap_up_at: Option<u8>,
    told: bool,
    due: Option<String>,
}

impl Watch {
    pub fn new(backend: &str, context: &crate::manager::McpLaunchContext) -> Self {
        let policy = Policy::load(&context.omar_dir).unwrap_or_else(|error| {
            eprintln!("omar: usage limits are not watched: {error:#}");
            Policy::default()
        });
        // Credential labels describe what this process was actually launched
        // with. Never read OAuth tokens or put a key value in the quota cache.
        let credential =
            crate::usage::credential_label(backend, None, &|name| std::env::var(name).ok());
        let writer = context.topology.as_ref().and_then(|topology| {
            start(
                &context.omar_dir,
                workflow_scope(backend, &topology.token, &topology.agent),
                credential,
            )
            .map_err(|error| {
                eprintln!("omar: could not initialize usage limits: {error:#}");
            })
            .ok()
        });
        Watch {
            omar_dir: context.omar_dir.clone(),
            writer,
            // An agent someone chats with is that person's to stop.
            wrap_up_at: policy.wrap_up_at.filter(|_| context.topology.is_some()),
            told: false,
            due: None,
        }
    }

    pub fn turn_started(&mut self) {
        self.told = false;
        self.due = None;
    }

    pub fn saw(&mut self, windows: &[Window], now: u64) {
        let Some(writer) = &self.writer else {
            return;
        };
        if !subscription(&writer.scope, &writer.credential) {
            return;
        }
        if let Err(error) = record(&self.omar_dir, writer, windows) {
            eprintln!("omar: could not record usage limits: {error:#}");
        }
        if self.told {
            return;
        }
        let Some(at) = self.wrap_up_at else { return };
        if let Some(why) = reached(&writer.scope.backend, windows, at, now) {
            self.told = true;
            self.due = Some(format!(
                "OMAR: {why}. Wrap up now. Start nothing new. Save what you have (commit it if it is in a git repository), then complete your task: say what is done, what is not, and the exact next steps."
            ));
        }
    }

    /// The message owed to the agent, once.
    pub fn wrap_up(&mut self) -> Option<String> {
        self.due.take()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn window(name: &str, used: f64, resets_at: u64) -> Window {
        Window {
            name: name.into(),
            used,
            resets_at: Some(resets_at),
        }
    }

    /// As Claude Code 2.1.352 and codex-cli 0.180.0 send them.
    #[test]
    fn both_backends_readings_are_percent_used() {
        assert_eq!(
            claude(
                &json!({"status": "allowed", "rateLimitType": "five_hour", "unifiedWindows": {
                "five_hour": {"utilization": 0.57, "resetsAt": 1798594800, "status": "allowed"},
                "seven_day": {"utilization": 0.29, "resetsAt": 1799071200, "status": "allowed"}}})
            ),
            [
                window("5-hour", 57.0, 1798594800),
                window("weekly", 29.0, 1799071200)
            ]
        );
        assert_eq!(
            codex(&json!({"limitId": "codex",
                "primary": {"usedPercent": 46, "windowDurationMins": 300, "resetsAt": 1798596270},
                "secondary": {"usedPercent": 29, "windowDurationMins": 10080, "resetsAt": 1799105589}})),
            [
                window("5-hour", 46.0, 1798596270),
                window("weekly", 29.0, 1799105589)
            ]
        );
        // An API key has no windows; another limit is not the account's.
        assert!(claude(&json!({"status": "allowed"})).is_empty());
        assert!(codex(&json!({"primary": null, "secondary": null})).is_empty());
        assert!(codex(&json!({"limitId": "other", "primary": {"usedPercent": 99}})).is_empty());
    }

    #[test]
    fn a_run_pauses_on_its_own_backends_until_the_limit_resets() {
        let dir = tempfile::tempdir().unwrap();
        let policy = Policy {
            pause_at: Some(85),
            wrap_up_at: None,
        };
        let scope = workflow_scope("claude", "run-a", "writer");
        let writer = start(dir.path(), scope.clone(), crate::usage::LOGIN.into()).unwrap();
        record(
            dir.path(),
            &writer,
            &[window("5-hour", 84.0, 100), window("weekly", 20.0, 900)],
        )
        .unwrap();
        let reason = |backends: &[&str], now| {
            let scopes: Vec<_> = backends
                .iter()
                .map(|backend| workflow_scope(backend, "run-a", "writer"))
                .collect();
            pause_reason(policy, dir.path(), &scopes, now)
        };
        assert_eq!(reason(&["claude", "codex"], 50), None);
        record(dir.path(), &writer, &[window("5-hour", 85.0, 100)]).unwrap();
        assert!(reason(&["claude"], 50)
            .unwrap()
            .starts_with("claude's 5-hour limit is 85% used"));
        assert_eq!(reason(&["codex"], 50), None, "another backend's limit");
        assert_eq!(reason(&["claude"], 100), None, "the window has reset");
        assert_eq!(
            pause_reason(Policy::default(), dir.path(), [&scope], 50),
            None,
            "off unless configured"
        );
    }

    #[test]
    fn credentials_runs_and_worker_generations_do_not_share_quota() {
        let dir = tempfile::tempdir().unwrap();
        let scope = workflow_scope("claude", "run-a", "writer");
        let login = start(dir.path(), scope.clone(), crate::usage::LOGIN.into()).unwrap();
        let policy = Policy {
            pause_at: Some(85),
            wrap_up_at: None,
        };
        record(dir.path(), &login, &[window("5-hour", 96.0, 100)]).unwrap();
        assert!(pause_reason(policy, dir.path(), [&scope], 50).is_some());
        for other in [
            workflow_scope("claude", "run-b", "writer"),
            workflow_scope("claude", "run-a", "reviewer"),
            workflow_scope("codex", "run-a", "writer"),
        ] {
            assert!(pause_reason(policy, dir.path(), [&other], 50).is_none());
        }
        // Same logical worker, now an API credential: no subscription quota.
        let api = start(dir.path(), scope.clone(), "vault:backends/claude".into()).unwrap();
        record(dir.path(), &api, &[window("5-hour", 100.0, 100)]).unwrap();
        record(dir.path(), &login, &[window("5-hour", 99.0, 100)]).unwrap();
        assert!(pause_reason(policy, dir.path(), [&scope], 50).is_none());
        let cached = read(dir.path(), &scope).unwrap().unwrap();
        assert_eq!(cached.credential, "vault:backends/claude");
        assert!(cached.windows.is_empty());
        // A new login/restart starts unknown, never at the previous login's 96%.
        let next = start(dir.path(), scope.clone(), crate::usage::LOGIN.into()).unwrap();
        record(dir.path(), &login, &[window("weekly", 99.0, 100)]).unwrap();
        assert!(pause_reason(policy, dir.path(), [&scope], 50).is_none());
        record(dir.path(), &next, &[window("5-hour", 20.0, 100)]).unwrap();
        assert_eq!(read(dir.path(), &scope).unwrap().unwrap().windows.len(), 1);
        assert!(pause_reason(policy, dir.path(), [&scope], 50).is_none());
        let oauth_scope = workflow_scope("claude", "run-a", "oauth");
        let oauth = start(
            dir.path(),
            oauth_scope.clone(),
            "CLAUDE_CODE_OAUTH_TOKEN".into(),
        )
        .unwrap();
        record(dir.path(), &oauth, &[window("5-hour", 90.0, 100)]).unwrap();
        assert!(pause_reason(policy, dir.path(), [&oauth_scope], 50).is_some());
        // The backend-only files from the old patch are deliberately ignored.
        std::fs::write(dir.path().join("limits/claude.json"), "{}").unwrap();
        assert!(pause_reason(policy, dir.path(), [&scope], 50).is_none());
    }

    #[test]
    fn independent_processes_merge_quota_updates_without_losing_windows() {
        const CHILD: &str = "OMAR_TEST_LIMIT_STORE_CHILD";
        let scope = workflow_scope("claude", "test-run", "writer");
        if let Ok(input) = std::env::var(CHILD) {
            let input: serde_json::Value = serde_json::from_str(&input).unwrap();
            let home = Path::new(input["home"].as_str().unwrap());
            let index = input["index"].as_u64().unwrap();
            let latest = read(home, &scope).unwrap().unwrap();
            let writer = Writer {
                scope,
                generation: latest.generation,
                credential: latest.credential,
            };
            let until = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while !home.join("go").exists() {
                assert!(
                    std::time::Instant::now() < until,
                    "parent did not release writers"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            for used in 1..=16 {
                record(
                    home,
                    &writer,
                    &[window(&format!("window-{index}"), f64::from(used), 100)],
                )
                .unwrap();
            }
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let writer = start(dir.path(), scope.clone(), crate::usage::LOGIN.into()).unwrap();
        let mut children = Vec::new();
        for index in 0..8 {
            children.push(std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "limits::tests::independent_processes_merge_quota_updates_without_losing_windows"])
                .env(CHILD, serde_json::json!({"home":dir.path(), "index":index}).to_string())
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::piped())
                .spawn().unwrap());
        }
        std::fs::write(dir.path().join("go"), "").unwrap();
        for child in children {
            let output = child.wait_with_output().unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let latest = read(dir.path(), &scope).unwrap().unwrap();
        assert_eq!(latest.generation, writer.generation);
        assert_eq!(latest.windows.len(), 8);
        assert!(latest.windows.values().all(|window| window.used == 16.0));
    }

    #[test]
    fn the_policy_comes_from_the_config_file() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(Policy::load(dir.path()).unwrap(), Policy::default());
        let write = |text: &str| std::fs::write(dir.path().join("config.toml"), text).unwrap();
        write("[agent]\ndefault_workdir = \".\"\n");
        assert_eq!(Policy::load(dir.path()).unwrap(), Policy::default());
        write("[limits]\npause_at = 85\nwrap_up_at = 95\n");
        let policy = Policy::load(dir.path()).unwrap();
        assert_eq!((policy.pause_at, policy.wrap_up_at), (Some(85), Some(95)));
        write("[limits]\npause_at = 850\n");
        assert!(Policy::load(dir.path()).is_err());
        write("[limits]\npause_at = 0\n");
        assert!(Policy::load(dir.path()).is_err());
    }
}
