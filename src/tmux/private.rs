//! Agents share their session's tmux server but are not told of it, so an
//! agent's `tmux kill-server` ends only servers it started itself. Its pane
//! drops the variables that lead to the shared server and gets a socket
//! directory of its own; `omar` run there puts them back for itself.

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

/// What an agent is not told. `TMUX_TMPDIR` last: it is replaced, not unset.
const HIDDEN: [&str; 4] = ["TMUX", "TMUX_PANE", "OMAR_TMUX_SERVER", "TMUX_TMPDIR"];
/// The pane's own values of them, one a line, in the agent's directory.
const SAVED: &str = "omar-env";
/// Longest directory to put an agent's in: a socket path is capped near 104
/// bytes, and the agent's `-L` names need some of them.
const LONGEST_BASE: usize = 40;

/// The agent's directory, in a process that ran `restore`.
static OWN: OnceLock<PathBuf> = OnceLock::new();

/// Where the directories of the agents on `server` are, and how their names
/// start. Links resolved, as `end_servers` relies on.
fn place(server: &str) -> (PathBuf, String) {
    let tmp = fs::canonicalize("/tmp").unwrap_or("/tmp".into());
    // As tmux resolves it.
    let tmpdir = std::env::var_os("TMUX_TMPDIR")
        .and_then(|dir| fs::canonicalize(dir).ok())
        .unwrap_or(tmp.clone());
    let id = short_hash(&format!("{} {server}", tmpdir.display()));
    let long = tmpdir.as_os_str().len() > LONGEST_BASE;
    let base = if long { tmp } else { tmpdir };
    (base, format!("omar-tmux-{id}-"))
}

fn short_hash(text: &str) -> String {
    format!("{:x}", Sha256::digest(text))[..8].to_string()
}

/// The directory of the agent in `session` on `server`.
pub(super) fn directory(server: &str, session: &str) -> PathBuf {
    let (base, prefix) = place(server);
    base.join(prefix + &short_hash(session))
}

/// Make `dir`. tmux falls back to `/tmp` without it, so it must stay.
pub(super) fn create(dir: &Path) -> io::Result<()> {
    crate::paths::ensure_private_dir(dir)?;
    let mut saved = fs::OpenOptions::new();
    // Sticky: systemd-tmpfiles skips such a file, and so keeps its directory,
    // however long the agent runs.
    saved.append(true).create(true).mode(0o1600);
    saved.open(dir.join(SAVED)).map(drop)
}

/// `command`, told of `dir` instead of the shared server. After the login
/// shell's profile, which may set these too.
pub(super) fn hide_from(command: &str, dir: &Path) -> String {
    let dir = dir.to_string_lossy();
    let saved = crate::manager::shell_single_quote(&format!("{dir}/{SAVED}"));
    let dir = crate::manager::shell_single_quote(&dir);
    let [values, names] = [
        HIDDEN.map(|key| format!("\"${key}\"")).join(" "),
        HIDDEN[..3].join(" "),
    ];
    format!("printf '%s\\n' {values} > {saved} || exit 1; unset {names}; export TMUX_TMPDIR={dir}; {command}")
}

/// Give this process, when an agent started it, the variables its agent is
/// not told of. One the agent set itself stays. Run before threads start.
pub fn restore() {
    let Some(dir) = std::env::var_os("TMUX_TMPDIR").map(PathBuf::from) else {
        return;
    };
    let Ok(saved) = fs::read_to_string(dir.join(SAVED)) else {
        return;
    };
    std::env::remove_var("TMUX_TMPDIR");
    for (key, value) in HIDDEN.iter().zip(saved.lines()) {
        if !value.is_empty() && std::env::var_os(key).is_none() {
            std::env::set_var(key, value);
        }
    }
    let _ = OWN.set(dir);
}

/// Hide them again from the backend that an agent's runner starts.
pub fn hide(command: &mut Command) {
    if let Some(dir) = OWN.get() {
        for key in HIDDEN {
            command.env_remove(key);
        }
        command.env("TMUX_TMPDIR", dir);
    }
}

/// End the tmux servers in `dir`, and what runs in them.
pub(super) fn end_servers(dir: &Path) {
    let sockets = dir.join(format!("tmux-{}", unsafe { libc::getuid() }));
    // The agent may have put links here: never follow one to another server.
    if fs::canonicalize(&sockets).ok().as_ref() != Some(&sockets) {
        return;
    }
    let mut tree = Vec::new();
    for socket in fs::read_dir(sockets).into_iter().flatten().flatten() {
        if !socket.file_type().is_ok_and(|kind| kind.is_socket()) {
            continue;
        }
        let tmux = |args: &[&str]| {
            let mut command = Command::new("tmux");
            command.arg("-S").arg(socket.path()).args(args);
            command.env_remove("TMUX");
            // A stopped server never answers.
            let deadline = Instant::now() + Duration::from_secs(2);
            crate::backend::connection::run_command(command, deadline).map(|out| out.stdout)
        };
        let pids = tmux(&["list-sessions", "-F", "#{pid}"]).unwrap_or_default();
        if let Some(Ok(server)) = pids.lines().next().map(str::parse) {
            tree.extend(crate::process::process_tree(server));
        }
        let _ = tmux(&["kill-server"]);
    }
    if !tree.is_empty() {
        crate::process::signal_tree(&tree, "-TERM");
        std::thread::sleep(Duration::from_millis(500));
        crate::process::signal_tree(&tree, "-KILL");
    }
}

pub(super) fn remove(dir: &Path) {
    end_servers(dir);
    let _ = fs::remove_dir_all(dir);
}

/// `remove` for every agent on `server`.
pub(super) fn remove_all(server: &str) {
    let (base, prefix) = place(server);
    for entry in fs::read_dir(base).into_iter().flatten().flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            remove(&entry.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmux::TmuxClient;

    #[test]
    fn a_launch_without_its_private_directory_fails_and_says_why() {
        let client = TmuxClient::on_server("", Some("omar-test-private".into()));
        let dir = directory("omar-test-private", "agent");
        fs::write(&dir, "in the way").unwrap();
        let error = client.new_session("agent", "sleep 30", None).unwrap_err();
        assert!(format!("{error:#}").contains("tmux directory"), "{error:#}");
        assert!(!client.has_session("agent").unwrap());
        fs::remove_file(dir).unwrap();
    }

    #[test]
    fn cleanup_never_follows_a_link_to_another_server() {
        let client = TmuxClient::on_server("", Some("omar-test-link".into()));
        client.new_session("other", "sleep 30", None).unwrap();
        let shared = place("")
            .0
            .join(format!("tmux-{}", unsafe { libc::getuid() }));
        assert!(shared.join("omar-test-link").exists());
        // Its socket directory linked, then a socket in it.
        for linked in ["", "omar-test-link"] {
            let dir = directory("omar-test-link", "linker");
            create(&dir).unwrap();
            let mut own = dir.join(shared.file_name().unwrap());
            let mut target = shared.clone();
            if !linked.is_empty() {
                fs::create_dir(&own).unwrap();
                own.push(linked);
                target.push(linked);
            }
            std::os::unix::fs::symlink(target, own).unwrap();
            remove(&dir);
            assert!(!dir.exists());
            assert!(client.has_session("other").unwrap());
        }
        client.kill_session("other").unwrap();
        assert!(!directory("omar-test-link", "other").exists());
    }

    #[test]
    fn a_stopped_server_does_not_hold_up_cleanup() {
        let dir = directory("omar-test-stopped", "agent");
        create(&dir).unwrap();
        let tmux = |args: &[&str]| {
            let mut command = Command::new("tmux");
            command.args(args).env("TMUX_TMPDIR", &dir);
            String::from_utf8(command.output().unwrap().stdout).unwrap()
        };
        tmux(&["new-session", "-d", "sleep 30"]);
        let server: i32 = tmux(&["display", "-p", "#{pid}"]).trim().parse().unwrap();
        unsafe { libc::kill(server, libc::SIGSTOP) };
        let start = Instant::now();
        remove(&dir);
        unsafe { libc::kill(server, libc::SIGKILL) };
        assert!(start.elapsed() < Duration::from_secs(10));
        assert!(!dir.exists());
    }
}
