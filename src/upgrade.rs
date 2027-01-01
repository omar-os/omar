//! `omar upgrade [VERSION]`: install another build of omar and carry every
//! session over to it.
//!
//! Nothing stops until the new build is ready and runs: a release downloaded
//! with its checksum matching the release's, or, for `dev`, main built from
//! source with the Makefile. Then each running session goes `down` (its
//! running workflows pause at their next tag boundary), the build is
//! installed where this omar is, and the new build restarts each session at
//! the same URL with its OMAR agent chats, resuming the workflows that were running.
//! Sessions the operator had stopped, and workflows they had paused, stay so.
//!
//! Each upgrade reports its stage to `~/.omar/upgrade.json`. Mission Control
//! starts one with `start_detached` and reads that file to show progress: the
//! file outlives the session the upgrade restarts, so the restarted server
//! reports how it ended.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::sessions::{self, Session};

const RELEASES: &str = "https://github.com/omar-os/omar/releases";
/// What `omar upgrade dev` builds: main of this repository.
const SOURCE: &str = "https://github.com/omar-os/omar.git";
/// The installer this build shipped with: it knows every tarball layout.
const INSTALLER: &str = include_str!("../install.sh");

/// How far an upgrade got. A release goes resolving, downloading, verifying;
/// `dev` goes building, verifying; then both pause, install and restart.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    Resolving,
    Downloading,
    Building,
    Verifying,
    Pausing,
    Installing,
    Restarting,
    Done,
    Failed,
}

/// One upgrade, as `upgrade.json` holds it.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Status {
    pub id: String,
    /// What was asked for: `latest`, `dev` or a version.
    pub target: String,
    pub stage: Stage,
    /// The `omar upgrade` process.
    pub pid: u32,
    /// The version that started it.
    pub from: String,
    /// The build being installed, once it runs: "v0.4.6 (omar 0.4.6)".
    #[serde(default)]
    pub to: Option<String>,
    /// How it ended, when it did.
    #[serde(default)]
    pub message: Option<String>,
    #[serde(default)]
    pub error: Option<String>,
}

impl Status {
    fn finished(&self) -> bool {
        matches!(self.stage, Stage::Done | Stage::Failed)
    }
}

fn status_path(home: &Path) -> PathBuf {
    home.join("upgrade.json")
}

/// The last upgrade under `home`, if any. One whose process is gone before
/// it said how it ended reads as failed.
pub fn status(home: &Path) -> Option<Status> {
    let mut status: Status = serde_json::from_slice(&fs::read(status_path(home)).ok()?).ok()?;
    if !status.finished() && !alive(status.pid) {
        status.stage = Stage::Failed;
        status.error = Some(format!(
            "omar upgrade stopped without finishing; its output is in {}",
            home.join("upgrade.log").display()
        ));
    }
    Some(status)
}

fn alive(pid: u32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    pid != 0 && unsafe { libc::kill(pid as libc::pid_t, 0) } == 0
}

fn write_status(home: &Path, status: &Status) {
    let path = status_path(home);
    let next = path.with_extension("json.next");
    if let Ok(bytes) = serde_json::to_vec(status) {
        if fs::write(&next, bytes).is_ok() {
            let _ = fs::rename(&next, &path);
        }
    }
}

/// Reports each stage to `upgrade.json`; the terminal stays the CLI's.
struct Progress {
    home: PathBuf,
    status: Status,
}

impl Progress {
    fn set(&mut self, stage: Stage) {
        self.status.stage = stage;
        write_status(&self.home, &self.status);
    }
}

/// Where an upgrade from `executable` installs: its directory, unless
/// Homebrew owns it.
fn install_dir(executable: &Path) -> Result<PathBuf> {
    anyhow::ensure!(
        !executable
            .components()
            .any(|part| part.as_os_str() == "Cellar"),
        "omar was installed with Homebrew; brew upgrade omar installs the latest release"
    );
    Ok(executable
        .parent()
        .context("omar has no install directory")?
        .to_path_buf())
}

/// `latest`, `dev` or a version, as a release tag (`latest` stays as is).
fn target_tag(target: &str) -> Result<String> {
    let tag = match target {
        "latest" | "dev" => target.to_string(),
        version => format!("v{}", version.trim_start_matches('v')),
    };
    anyhow::ensure!(
        (matches!(target, "latest" | "dev")
            || tag.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
            && tag.len() <= 64
            && tag
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-+".contains(&b)),
        "not a version: {target}"
    );
    Ok(tag)
}

/// Why Mission Control cannot upgrade the omar at `executable`, if it
/// cannot. With no terminal, nothing can answer sudo, so the install
/// directory must be writable.
pub fn detached_refusal(executable: &Path) -> Option<String> {
    let dir = match install_dir(executable) {
        Ok(dir) => dir,
        Err(error) => return Some(format!("{error:#}")),
    };
    (!writable(&dir)).then(|| {
        format!(
            "{} is not writable, so installing needs sudo; run omar upgrade in a terminal outside OMAR",
            dir.display()
        )
    })
}

/// Why `start_detached` refused.
#[derive(Debug, PartialEq)]
pub enum Refused {
    /// Another upgrade is still running.
    Busy(Box<Status>),
    /// It could not start.
    Invalid(String),
}

/// Start `omar upgrade` with the omar at `executable`, for Mission Control.
/// It runs outside the session runtime that asks, in a process session of
/// its own and not its child, since it stops and restarts that runtime.
/// One at a time.
pub fn start_detached(home: &Path, executable: &Path, target: &str) -> Result<Status, Refused> {
    static STARTING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let tag = target_tag(target).map_err(|error| Refused::Invalid(format!("{error:#}")))?;
    let _starting = STARTING
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(running) = status(home).filter(|status| !status.finished()) {
        return Err(Refused::Busy(Box::new(running)));
    }
    if let Some(refusal) = detached_refusal(executable) {
        return Err(Refused::Invalid(refusal));
    }
    let invalid =
        |error: std::io::Error| Refused::Invalid(format!("cannot start omar upgrade: {error}"));
    let log = fs::File::create(home.join("upgrade.log")).map_err(invalid)?;
    // Through a shell that backgrounds it and exits: the session's teardown
    // stops its daemon's process tree, and this must outlive it.
    let mut command = Command::new("sh");
    command
        .args(["-c", "\"$@\" >&2 & echo $!", "sh"])
        .arg(executable)
        .arg("upgrade");
    if tag != "latest" {
        command.arg("--").arg(&tag);
    }
    command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(log);
    // Out of the session: it is not managed, and not in its tmux server.
    for (key, _) in std::env::vars_os() {
        if sessions::runtime_environment_key(&key) {
            command.env_remove(key);
        }
    }
    command.env("OMAR_HOME", home);
    use std::os::unix::process::CommandExt;
    // SAFETY: setsid is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // Under systemd, only this session's successor reports to the unit.
    if let Some(socket) = crate::sd_notify::socket() {
        command.env("NOTIFY_SOCKET", socket);
        if let Ok(session) = std::env::var("OMAR_SESSION_ID") {
            command.env(crate::sd_notify::SESSION_VAR, session);
        }
    }
    let id = uuid::Uuid::new_v4().simple().to_string();
    command.env("OMAR_UPGRADE_ID", &id);
    let started = command
        .spawn()
        .and_then(|shell| shell.wait_with_output())
        .map_err(invalid)?;
    let pid = String::from_utf8_lossy(&started.stdout)
        .trim()
        .parse()
        .map_err(|_| Refused::Invalid("cannot start omar upgrade".into()))?;
    let started = Status {
        id,
        target: target.to_string(),
        stage: Stage::Resolving,
        pid,
        from: env!("CARGO_PKG_VERSION").into(),
        to: None,
        message: None,
        error: None,
    };
    write_status(home, &started);
    Ok(started)
}

/// A session that was running, and the runs in it that were running too.
struct Paused {
    session: Session,
    runs: Vec<Run>,
}

/// How the new build gets installed.
enum Install {
    /// install.sh, from this verified release tarball.
    Tarball(PathBuf),
    /// `make install`, in this checkout of main, already built.
    Make(PathBuf),
}

/// A running workflow: its id and the OMAR agent it belongs to, which `resume`
/// needs to find it.
struct Run {
    id: String,
    ea: Option<u64>,
}

pub async fn run(version: Option<&str>, timeout: u64) -> Result<()> {
    crate::managed::Managed::load()?.check_upgrade()?;
    anyhow::ensure!(
        !sessions::is_managed() && !inside_session_tmux()?,
        "omar upgrade restarts every session, including the one this terminal is in; \
         run it from a terminal outside OMAR"
    );
    let home = sessions::home_root();
    let own = std::process::id();
    // Mission Control's `start_detached` records this process as running.
    if let Some(other) = status(&home).filter(|status| !status.finished() && status.pid != own) {
        bail!("another omar upgrade (pid {}) is in progress", other.pid);
    }
    let mut progress = Progress {
        status: Status {
            id: std::env::var("OMAR_UPGRADE_ID")
                .unwrap_or_else(|_| uuid::Uuid::new_v4().simple().to_string()),
            target: version.unwrap_or("latest").to_string(),
            stage: Stage::Resolving,
            pid: own,
            from: env!("CARGO_PKG_VERSION").into(),
            to: None,
            message: None,
            error: None,
        },
        home,
    };
    progress.set(Stage::Resolving);
    let result = resolve_and_upgrade(version, timeout, &mut progress).await;
    match &result {
        Ok(()) => progress.set(Stage::Done),
        Err(error) => {
            progress.status.error = Some(format!("{error:#}"));
            progress.set(Stage::Failed);
        }
    }
    result
}

async fn resolve_and_upgrade(
    version: Option<&str>,
    timeout: u64,
    progress: &mut Progress,
) -> Result<()> {
    let executable = fs::canonicalize(std::env::current_exe()?)?;
    let install_dir = install_dir(&executable)?;
    let base = std::env::var("OMAR_RELEASES_URL").unwrap_or_else(|_| RELEASES.into());
    let base = base.trim_end_matches('/');
    let tag = match version {
        None | Some("latest") => latest(base).await?,
        Some(version) => target_tag(version)?,
    };
    let staging = crate::paths::private_temp_dir()?
        .join(format!("upgrade-{}", uuid::Uuid::new_v4().simple()));
    fs::create_dir(&staging)?;
    let result = upgrade(
        base,
        &tag,
        &staging,
        &executable,
        &install_dir,
        timeout,
        progress,
    )
    .await;
    let _ = fs::remove_dir_all(&staging);
    result
}

async fn upgrade(
    base: &str,
    tag: &str,
    staging: &Path,
    executable: &Path,
    install_dir: &Path,
    timeout: u64,
    progress: &mut Progress,
) -> Result<()> {
    // 1. The new build, verified, before anything stops.
    let (binary, install, tag) = if tag == "dev" {
        // make install has no sudo step, and running it as root would build
        // as root.
        anyhow::ensure!(
            writable(install_dir),
            "omar upgrade dev installs with make install, and {} is not writable",
            install_dir.display()
        );
        progress.set(Stage::Building);
        let (tree, commit) = build_main()?;
        (
            tree.join("target/release/omar"),
            Install::Make(tree),
            format!("main @ {commit}"),
        )
    } else {
        (
            staging.join("omar/omar"),
            Install::Tarball(download(base, tag, staging, progress).await?),
            tag.to_string(),
        )
    };
    let tag = tag.as_str();
    progress.set(Stage::Verifying);
    let ran = Command::new(&binary)
        .arg("--version")
        .output()
        .with_context(|| format!("the {tag} build does not run on this machine"))?;
    anyhow::ensure!(
        ran.status.success(),
        "the {tag} build does not run on this machine: {}",
        String::from_utf8_lossy(&ran.stderr).trim()
    );
    let version = String::from_utf8_lossy(&ran.stdout).trim().to_string();
    progress.status.to = Some(format!("{tag} ({version})"));
    match install {
        Install::Tarball(_) => println!("Downloaded {tag} ({version}); checksum verified"),
        Install::Make(_) => println!("Built {tag} ({version})"),
    }

    // Each session runs the build it was started on, so an omar already on
    // this build can still have sessions to carry over. Builds, not
    // versions: main shares its version with the last release.
    let build = digest(&binary)?;
    let all = sessions::discover()?;
    // A session another systemd unit runs keeps its build: stopping it would
    // stop that unit, and restarting it here would put it outside the unit.
    let other_unit =
        |s: &Session| s.supervised && crate::sd_notify::unit_socket_for(&s.name).is_none();
    if digest(executable)? == build
        && all
            .iter()
            .all(|s| s.state != "ready" || s.build_id == build || other_unit(s))
    {
        let already = format!("omar and its sessions already run {tag} ({version}); nothing to do");
        println!("{already}");
        progress.status.message = Some(already);
        return Ok(());
    }

    // 2. Pause every running session, once each one's running workflows are
    // known: a session that cannot list them stops nothing.
    progress.set(Stage::Pausing);
    let left: Vec<String> = all
        .iter()
        .filter(|s| s.state != "ready")
        .map(|s| s.name.clone())
        .collect();
    let (units, ready): (Vec<Session>, Vec<Session>) = all
        .into_iter()
        .filter(|s| s.state == "ready")
        .partition(other_unit);
    for session in &units {
        println!(
            "Session {name} runs under a systemd unit and stays on its build; restarting that unit moves it to {tag}",
            name = session.name
        );
    }
    for session in &ready {
        running(session).with_context(|| {
            format!(
                "cannot list the workflows of session {}; nothing was changed",
                session.name
            )
        })?;
    }
    let mut paused = Vec::new();
    let mut refused = None;
    for session in ready {
        // Listed again right before its `down`, so the runs to resume are
        // the ones running when it stops, not when the first was listed.
        let runs = match running(&session) {
            Ok(runs) => runs,
            Err(error) => {
                refused = Some(format!(
                    "cannot list the workflows of session {}: {error:#}",
                    session.name
                ));
                break;
            }
        };
        println!(
            "Pausing session {} ({} running workflow(s))",
            session.name,
            runs.len()
        );
        // Its unit watches this upgrade while the session is down.
        let handoff = crate::sd_notify::unit_socket_for(&session.name).is_some();
        supervise(&session.name, std::process::id());
        match sessions::rpc(
            &session,
            json!({"op":"down","force":false,"handoff":handoff}),
            Duration::from_secs(10),
        ) {
            Ok(_) => paused.push(Paused { session, runs }),
            Err(error) => {
                supervise(&session.name, session.pid);
                refused = Some(format!(
                    "could not pause session {}: {error:#}",
                    session.name
                ));
                break;
            }
        }
    }
    // Wait for every shutdown acknowledged, even after a refusal: a session
    // still pausing cannot be restarted yet.
    let deadline = Instant::now() + Duration::from_secs(timeout);
    let (stopped, slow): (Vec<Paused>, Vec<Paused>) = paused.into_iter().partition(|entry| {
        sessions::wait_stopped(
            &entry.session,
            deadline.saturating_duration_since(Instant::now()),
        )
        .is_ok()
    });
    if refused.is_some() || !slow.is_empty() {
        for entry in &slow {
            supervise(&entry.session.name, entry.session.pid);
        }
        let mut failed = restart(executable, &stopped);
        failed.extend(slow.iter().map(|entry| {
            format!(
                "session {name} is still pausing; once it stops, {how} restarts it{}",
                resume_hint(entry),
                // Its unit, which stops with it, not a start outside the unit.
                how = if crate::sd_notify::unit_socket_for(&entry.session.name).is_some() {
                    "restarting its systemd unit".to_string()
                } else {
                    format!("omar up -s {}", entry.session.name)
                },
                name = entry.session.name
            )
        }));
        bail!(
            "{}, so nothing was installed{}",
            refused.unwrap_or_else(|| format!(
                "{} did not pause within {timeout}s (omar upgrade --timeout SECONDS waits longer)",
                slow.iter()
                    .map(|entry| format!("session {}", entry.session.name))
                    .collect::<Vec<_>>()
                    .join(", ")
            )),
            not_back(&failed)
        );
    }
    let paused = stopped;

    // 3. Install where this omar is.
    progress.set(Stage::Installing);
    let installed = match &install {
        Install::Tarball(tarball) => {
            if !writable(install_dir) {
                println!(
                    "{} is not writable; sudo installs into it",
                    install_dir.display()
                );
            }
            // Its output is for a first install; sudo still asks on the terminal.
            Command::new("sh")
                .arg("-c")
                .arg(INSTALLER)
                .arg("install.sh")
                .arg("--tarball")
                .arg(tarball)
                .args(["--version", tag.trim_start_matches('v')])
                .arg("--dir")
                .arg(install_dir)
                .stderr(std::process::Stdio::inherit())
                .output()
        }
        // Built before anything stopped; `-o` keeps make from building again
        // while the sessions are down, so only the install recipe runs.
        Install::Make(tree) => Command::new("make")
            .current_dir(tree)
            .args(["-o", "build", "-o", "omarc", "install"])
            .arg(format!("INSTALL_DIR={}", install_dir.display()))
            .stderr(std::process::Stdio::inherit())
            .output(),
    };
    if !installed
        .as_ref()
        .is_ok_and(|output| output.status.success())
    {
        if let Ok(output) = &installed {
            print!("{}", String::from_utf8_lossy(&output.stdout));
        }
        let failed = restart(executable, &paused);
        bail!(
            "installing {tag} failed; the sessions were restarted on the build already installed{}",
            not_back(&failed)
        );
    }
    println!("Installed {tag} in {}", install_dir.display());

    // 4. The new build restarts what was running.
    progress.set(Stage::Restarting);
    let failed = restart(executable, &paused);
    if !left.is_empty() {
        println!(
            "Left stopped, as they were: {}. omar up -s NAME starts one on {tag}",
            left.join(", ")
        );
    }
    if !paused.is_empty() {
        println!("Mission Control reconnects at the same URLs; omar attach -s NAME --tui reopens the terminal dashboard");
    }
    anyhow::ensure!(failed.is_empty(), "{tag} is installed{}", not_back(&failed));
    progress.status.message = Some(format!("Installed {tag} ({version})"));
    Ok(())
}

/// The running workflows of a running session. Unlike
/// `sessions::session_runs`, a session that does not answer is an error,
/// not a session with nothing running.
fn running(session: &Session) -> Result<Vec<Run>> {
    let listed = sessions::rpc(
        session,
        json!({"op":"runs","ea":"0","all_eas":true}),
        Duration::from_secs(30),
    )?;
    let listed = listed
        .as_array()
        .context("the runs it listed are not a list")?;
    Ok(listed
        .iter()
        .filter(|run| matches!(run["status"].as_str(), Some("starting" | "running")))
        .filter_map(|run| {
            Some(Run {
                id: run["run_id"].as_str()?.to_string(),
                ea: run["ea_id"].as_u64(),
            })
        })
        .collect())
}

fn resume_command(session: &str, run: &Run) -> String {
    match run.ea {
        Some(ea) => format!("omar -s {session} --ea {ea} resume {}", run.id),
        None => format!("omar -s {session} resume {}", run.id),
    }
}

/// How to resume a session's workflows by hand, once it is back.
fn resume_hint(entry: &Paused) -> String {
    entry
        .runs
        .iter()
        .map(|run| format!(", then {}", resume_command(&entry.session.name, run)))
        .collect()
}

fn not_back(failed: &[String]) -> String {
    if failed.is_empty() {
        String::new()
    } else {
        format!("\nThese did not come back:\n  {}", failed.join("\n  "))
    }
}

fn digest(path: &Path) -> Result<String> {
    let mut hash = Sha256::new();
    std::io::copy(&mut fs::File::open(path)?, &mut hash)
        .with_context(|| format!("cannot read {}", path.display()))?;
    Ok(format!("{:x}", hash.finalize()))
}

/// Bring the checkout of main that `omar upgrade dev` keeps up to date, and
/// build it as `make install` does. The checkout stays, so the next build is
/// incremental; it is omar's own, and local changes in it are discarded.
/// Returns it and the commit built.
fn build_main() -> Result<(PathBuf, String)> {
    // What `make build omarc` runs, and git to fetch it. Not rustc: cargo
    // finds it, by RUSTC or its config if not on PATH.
    let path = std::env::var_os("PATH").unwrap_or_default();
    let missing: Vec<&str> = ["git", "make", "cargo", "node", "npm", "lake"]
        .into_iter()
        .filter(|tool| {
            !std::env::split_paths(&path)
                .map(|dir| dir.join(tool))
                .any(|file| file.is_file() && allowed(&file, libc::X_OK))
        })
        .collect();
    anyhow::ensure!(
        missing.is_empty(),
        "omar upgrade dev needs {} on PATH; nothing was changed",
        missing.join(", ")
    );
    let source = std::env::var("OMAR_SOURCE_URL").unwrap_or_else(|_| SOURCE.into());
    let tree = sessions::home_root().join("src/omar");
    let git = |args: &[&str]| -> Result<String> {
        let output = Command::new("git")
            .arg("-C")
            .arg(&tree)
            .args(args)
            .stderr(std::process::Stdio::inherit())
            .output()
            .context("omar upgrade dev needs git")?;
        anyhow::ensure!(output.status.success(), "git {} failed", args.join(" "));
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
    };
    if !tree.join(".git").exists() {
        fs::create_dir_all(&tree)?;
        git(&["init", "-q"])?;
    }
    println!("Fetching main from {source}");
    git(&["fetch", "-q", "--depth", "1", &source, "main"])?;
    git(&["checkout", "-q", "--force", "--detach", "FETCH_HEAD"])?;
    let commit = git(&["rev-parse", "--short=12", "HEAD"])?;
    println!(
        "Building main @ {commit} in {} (make build omarc)",
        tree.display()
    );
    let built = Command::new("make")
        .current_dir(&tree)
        .args(["build", "omarc"])
        .status()
        .context("omar upgrade dev needs make")?;
    anyhow::ensure!(
        built.success(),
        "building main @ {commit} failed; nothing was changed"
    );
    Ok((tree, commit))
}

/// The latest release's tag, from where /releases/latest redirects. This
/// needs no API call, so no rate limit.
async fn latest(base: &str) -> Result<String> {
    crate::tls::provider();
    let response = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(30))
        .build()?
        .get(format!("{base}/latest"))
        .send()
        .await
        .context("cannot reach the release page")?;
    let location = response
        .headers()
        .get(reqwest::header::LOCATION)
        .and_then(|value| value.to_str().ok())
        .context("cannot find the latest release")?;
    let tag = location.rsplit('/').next().unwrap_or_default();
    anyhow::ensure!(tag.starts_with('v'), "cannot find the latest release");
    Ok(tag.to_string())
}

/// Download this platform's tarball for `tag`, check it against the
/// release's checksums, and unpack it into `staging/omar`.
async fn download(
    base: &str,
    tag: &str,
    staging: &Path,
    progress: &mut Progress,
) -> Result<PathBuf> {
    progress.set(Stage::Downloading);
    let os = match std::env::consts::OS {
        "linux" => "linux",
        "macos" => "darwin",
        other => bail!("no omar release for {other}"),
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "amd64",
        "aarch64" => "arm64",
        other => bail!("no omar release for {other}"),
    };
    let name = format!("omar-{os}-{arch}.tar.gz");
    crate::tls::provider();
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(600))
        .build()?;
    let fetch = |file: String| {
        let request = client.get(format!("{base}/download/{tag}/{file}")).send();
        async move {
            let response = request.await?;
            anyhow::ensure!(
                response.status().is_success(),
                "{file}: {}{}",
                response.status(),
                if response.status() == reqwest::StatusCode::NOT_FOUND {
                    format!(" (is {tag} a published release?)")
                } else {
                    String::new()
                }
            );
            Ok::<_, anyhow::Error>(response.bytes().await?)
        }
    };
    let sums = String::from_utf8(fetch("checksums.txt".into()).await?.to_vec())?;
    let bytes = fetch(name.clone()).await?;
    progress.set(Stage::Verifying);
    // Lines are `<sha256>  <dir>/<tarball>`.
    let expected = sums
        .lines()
        .filter_map(|line| line.split_once(char::is_whitespace))
        .find(|(_, file)| Path::new(file.trim()).file_name() == Some(name.as_ref()))
        .map(|(sum, _)| sum.to_ascii_lowercase())
        .with_context(|| format!("checksums.txt of {tag} has no {name}"))?;
    let actual = format!("{:x}", Sha256::digest(&bytes));
    anyhow::ensure!(
        actual == expected,
        "{name} of {tag} does not match its checksum; nothing was changed"
    );
    let path = staging.join(&name);
    fs::write(&path, &bytes)?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
    let unpacked = staging.join("omar");
    fs::create_dir(&unpacked)?;
    let status = Command::new("tar")
        .arg("xzf")
        .arg(&path)
        .arg("-C")
        .arg(&unpacked)
        .arg("--strip-components=1")
        .status()?;
    anyhow::ensure!(status.success(), "cannot unpack {name}");
    Ok(path)
}

/// `executable`, to restart session `name`: with `NOTIFY_SOCKET` only if
/// `name` is the session a systemd unit supervises (`sd_notify::SESSION_VAR`).
fn up_command(executable: &Path, name: &str) -> Command {
    let mut command = Command::new(executable);
    if crate::sd_notify::unit_socket_for(name).is_none() {
        command.env_remove("NOTIFY_SOCKET");
    }
    command
}

/// Under the systemd unit of the session `name`, if this upgrade was started
/// from it: make `pid` the process the unit watches.
fn supervise(name: &str, pid: u32) {
    if let Some(socket) = crate::sd_notify::unit_socket_for(name) {
        if let Err(error) = crate::sd_notify::send(&socket, &format!("MAINPID={pid}")) {
            eprintln!("could not hand session {name}'s systemd unit to pid {pid}: {error}");
        }
    }
}

/// Restart each session on the build installed at `executable`, and resume
/// the workflows that were running in it. Returns what did not come back.
fn restart(executable: &Path, paused: &[Paused]) -> Vec<String> {
    let mut failed = Vec::new();
    for entry in paused {
        let name = &entry.session.name;
        let mut up = up_command(executable, name)
            .args(["up", "-s", name, "--json"])
            .output();
        // Builds before 0.4.4 restart a stopped session with `up --name`.
        if up.as_ref().is_ok_and(|output| {
            String::from_utf8_lossy(&output.stderr).contains("up creates a new session")
        }) {
            up = up_command(executable, name)
                .args(["up", "--name", name, "--json"])
                .output();
        }
        let started = match up {
            Ok(output) if output.status.success() => {
                serde_json::from_slice::<Value>(&output.stdout).unwrap_or_default()
            }
            Ok(output) => {
                failed.push(format!(
                    "session {name} (omar up -s {name}{}): {}",
                    resume_hint(entry),
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
                continue;
            }
            Err(error) => {
                failed.push(format!(
                    "session {name} (omar up -s {name}{}): {error}",
                    resume_hint(entry)
                ));
                continue;
            }
        };
        // Any build's daemon: this upgrade names it to the unit, not it.
        if let Some(pid) = started["pid"]
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())
        {
            supervise(name, pid);
        }
        let mut resumed = 0;
        for run in &entry.runs {
            let mut resume = Command::new(executable);
            resume.args(["-s", name]);
            if let Some(ea) = run.ea {
                resume.args(["--ea", &ea.to_string()]);
            }
            let id = &run.id;
            match resume.args(["resume", id]).output() {
                Ok(output) if output.status.success() => resumed += 1,
                Ok(output) => failed.push(format!(
                    "workflow {id} in {name} ({}): {}",
                    resume_command(name, run),
                    String::from_utf8_lossy(&output.stderr).trim()
                )),
                Err(error) => failed.push(format!(
                    "workflow {id} in {name} ({}): {error}",
                    resume_command(name, run)
                )),
            }
        }
        println!(
            "Restarted session {name} at {} on build {}; resumed {resumed} of {} workflow(s)",
            started["url"].as_str().unwrap_or("its URL"),
            &started["build_id"].as_str().unwrap_or("?")
                [..12.min(started["build_id"].as_str().unwrap_or("?").len())],
            entry.runs.len()
        );
    }
    failed
}

fn writable(directory: &Path) -> bool {
    allowed(directory, libc::W_OK)
}

/// Whether this user may access `path` as `mode` says.
fn allowed(path: &Path, mode: libc::c_int) -> bool {
    use std::os::unix::ffi::OsStrExt;
    let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `path` is a valid NUL-terminated string for the call's duration.
    unsafe { libc::access(path.as_ptr(), mode) == 0 }
}

/// Whether this terminal is a pane of a session's own tmux server, which a
/// restart replaces.
fn inside_session_tmux() -> Result<bool> {
    let Some(socket) = std::env::var_os("TMUX") else {
        return Ok(false);
    };
    let socket = socket
        .to_string_lossy()
        .split(',')
        .next()
        .unwrap_or("")
        .to_string();
    let name = Path::new(&socket)
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    Ok(sessions::discover()?
        .iter()
        .any(|session| session.tmux_server == name))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Under a systemd unit, only the supervised session's successor gets
    /// the unit's socket, and only it is handed the unit's main PID.
    #[test]
    fn only_the_supervised_session_is_handed_the_unit() {
        let removed = |command: &Command| {
            command
                .get_envs()
                .any(|(key, value)| key == "NOTIFY_SOCKET" && value.is_none())
        };
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify.sock");
        let unit = std::os::unix::net::UnixDatagram::bind(&path).unwrap();
        unit.set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        std::env::set_var(crate::sd_notify::SESSION_VAR, "prod");
        std::env::set_var("NOTIFY_SOCKET", &path);
        let prod = up_command(Path::new("omar"), "prod");
        let other = up_command(Path::new("omar"), "scratch");
        // The unit watches whom the upgrade names, for its own session only.
        supervise("scratch", 7);
        supervise("prod", 4242);
        std::env::remove_var(crate::sd_notify::SESSION_VAR);
        std::env::remove_var("NOTIFY_SOCKET");
        assert!(!removed(&prod));
        assert!(removed(&other));
        assert!(removed(&up_command(Path::new("omar"), "prod")));
        let mut buffer = [0u8; 64];
        let len = unit.recv(&mut buffer).unwrap();
        assert_eq!(&buffer[..len], b"MAINPID=4242");
        assert!(unit.recv(&mut buffer).is_err(), "only one datagram");
    }

    fn temp_home() -> PathBuf {
        let home = std::env::temp_dir().join(format!("omar-upgrade-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&home).unwrap();
        home
    }

    fn running(pid: u32, stage: Stage) -> Status {
        Status {
            id: "u1".into(),
            target: "latest".into(),
            stage,
            pid,
            from: "0.4.5".into(),
            to: None,
            message: None,
            error: None,
        }
    }

    /// A stand-in omar that records how it was started, then exits
    /// without reporting, as a build too old to report would.
    fn fake_omar(home: &Path) -> PathBuf {
        let bin = home.join("bin");
        fs::create_dir_all(&bin).unwrap();
        let omar = bin.join("omar");
        fs::write(
            &omar,
            format!(
                "#!/bin/sh\necho \"$@\" > {dir}/args\necho \"$OMAR_UPGRADE_ID $OMAR_HOME\" > {dir}/env\n",
                dir = home.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&omar, fs::Permissions::from_mode(0o755)).unwrap();
        omar
    }

    fn wait_for(path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !path.exists() {
            assert!(
                Instant::now() < deadline,
                "{} never appeared",
                path.display()
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn targets_become_release_tags_and_anything_else_is_refused() {
        assert_eq!(target_tag("latest").unwrap(), "latest");
        assert_eq!(target_tag("dev").unwrap(), "dev");
        assert_eq!(target_tag("0.4.6").unwrap(), "v0.4.6");
        assert_eq!(target_tag("v0.5.0-rc.1").unwrap(), "v0.5.0-rc.1");
        assert!(target_tag("0.4.6; rm -rf /").is_err());
        assert!(target_tag("../../etc").is_err());
        assert!(target_tag("vnext").is_err());
    }

    #[test]
    fn an_upgrade_whose_process_is_gone_reads_as_failed() {
        let home = temp_home();
        assert_eq!(status(&home), None);
        write_status(&home, &running(std::process::id(), Stage::Downloading));
        assert_eq!(status(&home).unwrap().stage, Stage::Downloading);
        // No process has this pid.
        write_status(&home, &running(u32::MAX - 1, Stage::Installing));
        let gone = status(&home).unwrap();
        assert_eq!(gone.stage, Stage::Failed);
        assert!(gone.error.unwrap().contains("upgrade.log"));
        // A finished one stays as it ended.
        write_status(&home, &running(u32::MAX - 1, Stage::Done));
        assert_eq!(status(&home).unwrap().stage, Stage::Done);
    }

    #[test]
    fn a_second_upgrade_is_refused_while_one_runs() {
        let home = temp_home();
        let omar = fake_omar(&home);
        let busy = running(std::process::id(), Stage::Pausing);
        write_status(&home, &busy);
        assert_eq!(
            start_detached(&home, &omar, "latest"),
            Err(Refused::Busy(Box::new(busy)))
        );
        assert!(!home.join("args").exists(), "nothing was started");
    }

    #[test]
    fn refused_targets_and_homebrew_installs_start_nothing() {
        let home = temp_home();
        let omar = fake_omar(&home);
        assert!(matches!(
            start_detached(&home, &omar, "--timeout"),
            Err(Refused::Invalid(error)) if error.contains("not a version")
        ));
        let cellar = home.join("Cellar/omar/0.4.5/bin");
        fs::create_dir_all(&cellar).unwrap();
        assert!(matches!(
            start_detached(&home, &cellar.join("omar"), "latest"),
            Err(Refused::Invalid(error)) if error.contains("Homebrew")
        ));
        assert_eq!(status(&home), None);
    }

    #[test]
    fn mission_control_starts_omar_upgrade_detached_and_records_it() {
        let home = temp_home();
        let omar = fake_omar(&home);
        let started = start_detached(&home, &omar, "0.4.6").unwrap();
        assert_eq!(started.stage, Stage::Resolving);
        assert_eq!(started.target, "0.4.6");
        wait_for(&home.join("env"));
        let args = fs::read_to_string(home.join("args")).unwrap();
        assert_eq!(args.trim(), "upgrade -- v0.4.6");
        let env = fs::read_to_string(home.join("env")).unwrap();
        assert_eq!(env.trim(), format!("{} {}", started.id, home.display()));
        // The stand-in exits without reporting: once gone, it reads failed,
        // and a new upgrade may start.
        let deadline = Instant::now() + Duration::from_secs(10);
        while status(&home).unwrap().stage != Stage::Failed {
            assert!(Instant::now() < deadline, "never read as failed");
            std::thread::sleep(Duration::from_millis(20));
        }
        fs::remove_file(home.join("env")).unwrap();
        let latest = start_detached(&home, &omar, "latest").unwrap();
        assert_ne!(latest.id, started.id);
        wait_for(&home.join("env"));
        assert_eq!(
            fs::read_to_string(home.join("args")).unwrap().trim(),
            "upgrade"
        );
    }
}
