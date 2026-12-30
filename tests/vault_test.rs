//! The vault through the real binary: `omar passwd`, `omar unlock` and
//! `omar secret` against a real runtime session, which starts locked; and
//! the daemon's HTTP API, which asks for a sign-in or the session's local
//! token once root has a password.

use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

// Ends what these tests leave in tmux, agents' directories included.
#[path = "../src/test_tmux.rs"]
mod test_tmux;

const VALUE: &str = "sk_live_SENTINEL_abcd1234";

struct Session {
    home: tempfile::TempDir,
    record: Value,
}

fn omar(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_omar"));
    for key in [
        "TMUX",
        "TMUX_PANE",
        "OMAR_SESSION_ID",
        "OMAR_STATE_DIR",
        "OMAR_TMUX_SERVER",
        "OMAR_HOME",
        "OMAR_EA_ID",
    ] {
        command.env_remove(key);
    }
    command.env("HOME", home).current_dir(home);
    command
}

/// Run with `input` piped on stdin (so no prompt, no terminal).
fn run(command: &mut Command, input: &str) -> Output {
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn omar");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().expect("wait omar")
}

fn text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

impl Session {
    fn up() -> Self {
        Self::up_with(|_, _| {})
    }

    /// `omar up`, with `setup` given the new home and the command first.
    fn up_with(setup: impl FnOnce(&Path, &mut Command)) -> Self {
        let home = tempfile::tempdir().expect("tempdir");
        let mut up = omar(home.path());
        setup(home.path(), &mut up);
        let output = run(up.args(["up", "--no-ea", "--json"]), "");
        assert!(output.status.success(), "omar up: {}", text(&output));
        Self {
            record: serde_json::from_slice(&output.stdout).expect("session record"),
            home,
        }
    }

    fn name(&self) -> String {
        self.record["name"].as_str().unwrap().to_string()
    }

    fn omar(&self, args: &[&str], input: &str) -> Output {
        run(
            omar(self.home.path()).args(["-s", &self.name()]).args(args),
            input,
        )
    }

    fn restart(&mut self) {
        let down = self.omar(&["down", "--timeout", "30"], "");
        assert!(down.status.success(), "down: {}", text(&down));
        let up = run(
            omar(self.home.path()).args(["up", "-s", &self.name(), "--no-ea", "--json"]),
            "",
        );
        assert!(up.status.success(), "up again: {}", text(&up));
        self.record = serde_json::from_slice(&up.stdout).unwrap();
    }

    fn vault(&self) -> PathBuf {
        self.home.path().join(".omar/vault")
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.omar(&["down", "--force", "--timeout", "30"], "");
        let _ = Command::new("tmux")
            .args([
                "-L",
                self.record["tmux_server"].as_str().unwrap_or(""),
                "kill-server",
            ])
            .output();
    }
}

/// GET `path` from the session's daemon, with the local token if given: the
/// status code.
fn http(session: &Session, path: &str, token: Option<&str>) -> u16 {
    use std::io::Read;
    let address = session.record["url"]
        .as_str()
        .unwrap()
        .trim_start_matches("http://")
        .to_string();
    let mut stream = std::net::TcpStream::connect(&address).unwrap();
    let auth = token.map_or(String::new(), |token| {
        format!("Authorization: Bearer {token}\r\n")
    });
    write!(
        stream,
        "GET {path} HTTP/1.1\r\nHost: {address}\r\n{auth}Connection: close\r\n\r\n"
    )
    .unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    answer.split_whitespace().nth(1).unwrap().parse().unwrap()
}

fn ok(output: Output) -> String {
    assert!(output.status.success(), "{}", text(&output));
    text(&output)
}

fn fails(output: Output, says: &str) {
    assert!(
        !output.status.success(),
        "expected failure: {}",
        text(&output)
    );
    assert!(
        text(&output).contains(says),
        "{says:?} not in {}",
        text(&output)
    );
}

#[test]
fn secrets_go_through_a_locked_then_unlocked_session() {
    use std::os::unix::fs::PermissionsExt;
    let mut session = Session::up();
    // No password, so no vault: nothing to unlock, and the API asks nothing.
    fails(session.omar(&["unlock"], "pw\n"), "omar passwd");
    fails(session.omar(&["secret", "ls"], ""), "locked");
    assert!(!session.vault().exists());
    assert_eq!(http(&session, "/v1/chats", None), 200);

    // The first store asks for root's password first: it makes the vault
    // and unlocks the session with it, then saves the value.
    let first = ok(session.omar(&["secret", "set", "first"], "pw\nfirst-value-1\n"));
    assert!(
        first.contains("No password is set yet") && first.contains("Saved secret first"),
        "{first}"
    );
    // Setting the password names the user: this Linux account.
    assert!(
        first.contains(&format!("username {}", account())),
        "{first}"
    );
    let mode = std::fs::metadata(session.vault())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert!(ok(session.omar(&["secret", "ls"], "")).contains("first"));

    // Now the HTTP API wants a sign-in (browsers) or the session's local
    // token (local tools), which only this user can read.
    let directory = PathBuf::from(session.record["directory"].as_str().unwrap());
    let token_file = directory.join("serve.token");
    let mode = std::fs::metadata(&token_file).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let token = std::fs::read_to_string(&token_file).unwrap();
    assert_eq!(http(&session, "/v1/chats", None), 401);
    assert_eq!(http(&session, "/v1/chats", Some("forged")), 401);
    assert_eq!(http(&session, "/v1/chats", Some(&token)), 200);
    // The login screen itself, and the health check, are open.
    assert_eq!(http(&session, "/auth/me", None), 401);
    assert_eq!(http(&session, "/health", None), 200);
    // The CLI talks over the control socket, as before.
    assert!(ok(run(omar(session.home.path()).arg("ls"), "")).contains(&session.name()));
    ok(session.omar(&["info"], ""));
    ok(session.omar(&["attach", "--web", "--print-url"], ""));
    ok(session.omar(&["secret", "rm", "first"], ""));

    // A restart starts locked, with a new local token.
    session.restart();
    fails(session.omar(&["secret", "ls"], ""), "locked");
    assert_eq!(http(&session, "/v1/chats", Some(&token)), 401);
    fails(session.omar(&["unlock"], "wrong\n"), "wrong password");
    fails(session.omar(&["secret", "ls"], ""), "locked");
    assert!(ok(session.omar(&["unlock"], "pw\n")).contains("Unlocked"));

    let saved = ok(session.omar(&["secret", "set", "stripe/key"], &format!("{VALUE}\n")));
    assert!(!saved.contains("SENTINEL"), "{saved}");
    ok(session.omar(&["secret", "set", "pin"], "1234"));
    fails(
        session.omar(&["secret", "set", "bad name"], VALUE),
        "invalid secret name",
    );
    fails(
        session.omar(&["secret", "set", "omar/login"], VALUE),
        "OMAR's own",
    );
    fails(session.omar(&["secret", "set", "empty"], ""), "empty");
    let listed = ok(session.omar(&["secret", "ls"], ""));
    assert!(
        listed.contains("stripe/key") && listed.contains("…1234"),
        "{listed}"
    );
    assert!(
        listed.contains("pin") && listed.contains("(short)"),
        "{listed}"
    );
    assert!(!listed.contains("SENTINEL"), "{listed}");
    // A value's last 4 characters cannot drive the terminal that lists it.
    ok(session.omar(&["secret", "set", "esc"], "sk_live_abc\x1b[2J"));
    let listed = session.omar(&["secret", "ls"], "");
    let json = session.omar(&["--json", "secret", "ls"], "");
    for output in [&listed.stdout, &json.stdout] {
        assert!(
            !output.contains(&0x1b),
            "{}",
            String::from_utf8_lossy(output)
        );
    }
    assert!(ok(listed).contains("…\u{fffd}[2J"));
    ok(session.omar(&["secret", "rm", "esc"], ""));

    // `omar secret set` makes itself non-dumpable before it reads the value.
    #[cfg(target_os = "linux")]
    {
        let mut child = omar(session.home.path())
            .args(["-s", &session.name(), "secret", "set", "late"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let environ = format!("/proc/{}/environ", child.id());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
        loop {
            match std::fs::read(&environ) {
                Ok(_) => assert!(
                    std::time::Instant::now() < deadline,
                    "the client stayed dumpable while it waited for the value"
                ),
                Err(error) => {
                    assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"late-value-123")
            .unwrap();
        ok(child.wait_with_output().unwrap());
        ok(session.omar(&["secret", "rm", "late"], ""));
    }
    let json: Value =
        serde_json::from_slice(&session.omar(&["--json", "secret", "ls"], "").stdout).unwrap();
    assert_eq!(json[1]["name"], "stripe/key");
    assert_eq!(json[1]["last4"], "1234");

    // Never in plain text on disk, nor in the runtime's log.
    let raw = std::fs::read_to_string(session.vault()).unwrap();
    assert!(!raw.contains("SENTINEL") && !raw.contains("\"pw\""));
    let log = std::fs::read_to_string(directory.join("logs/runtime.log")).unwrap_or_default();
    assert!(!log.contains("SENTINEL"), "{log}");

    // The runtime is not dumpable: this user cannot read its memory or environment.
    #[cfg(target_os = "linux")]
    {
        let pid = session.record["pid"].as_u64().unwrap();
        let error = std::fs::read(format!("/proc/{pid}/environ")).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
    }

    assert!(ok(session.omar(&["secret", "rm", "pin"], "")).contains("Removed"));
    fails(
        session.omar(&["secret", "rm", "pin"], ""),
        "no secret named pin",
    );

    // Every start is locked again.
    session.restart();
    fails(session.omar(&["secret", "ls"], ""), "locked");

    // A new password, and a new vault key: the old password stops working,
    // the running session is locked again, every secret stays.
    ok(session.omar(&["unlock"], "pw\n"));
    ok(session.omar(&["secret", "ls"], ""));
    let rotated = ok(run(omar(session.home.path()).arg("passwd"), "pw\nnew-pw\n"));
    assert!(
        rotated.contains("running sessions are locked")
            && rotated.contains(&format!("username {}", account())),
        "{rotated}"
    );
    fails(session.omar(&["secret", "ls"], ""), "locked");
    fails(session.omar(&["unlock"], "pw\n"), "wrong password");
    ok(session.omar(&["unlock"], "new-pw\n"));
    assert!(ok(session.omar(&["secret", "ls"], "")).contains("stripe/key"));

    // A tampered record is refused, not misread.
    let mut json: Value =
        serde_json::from_str(&std::fs::read_to_string(session.vault()).unwrap()).unwrap();
    let data = json["records"]["stripe/key"]["data"]
        .as_str()
        .unwrap()
        .to_string();
    let flipped = if data.starts_with('A') { "B" } else { "A" };
    json["records"]["stripe/key"]["data"] = Value::String(format!("{flipped}{}", &data[1..]));
    std::fs::write(session.vault(), serde_json::to_vec(&json).unwrap()).unwrap();
    fails(session.omar(&["secret", "ls"], ""), "changed outside OMAR");
}

/// The Linux account running the tests, by uid (`id -un`, not `$USER`).
fn account() -> String {
    let output = Command::new("id").arg("-un").output().expect("id");
    String::from_utf8(output.stdout)
        .expect("utf-8")
        .trim()
        .to_string()
}

/// The first `omar passwd` tells the username: this Linux account's name,
/// even with `$USER` saying otherwise.
#[test]
fn the_first_password_tells_the_username_to_sign_in_with() {
    let home = tempfile::tempdir().expect("tempdir");
    let set = ok(run(
        omar(home.path()).arg("passwd").env("USER", "someone-else"),
        "pw\n",
    ));
    assert!(
        set.contains(&format!(
            "Password set. Sign in to Mission Control with username {} and",
            account()
        )),
        "{set}"
    );
}

/// `omar secret set backends/<name>` stores a backend's key only once the
/// test prompt `omar connect` runs does not fail, run by the session with
/// the CLI it would launch: here a fake claude that rejects every key and
/// says it back, which the error shows taken out.
#[test]
fn a_backend_key_is_refused_when_its_test_prompt_fails() {
    use std::os::unix::fs::PermissionsExt;
    let session = Session::up_with(|home, up| {
        let bin = home.join("bin");
        std::fs::create_dir(&bin).unwrap();
        let claude = bin.join("claude");
        std::fs::write(
            &claude,
            "#!/bin/sh\necho \"Invalid API key: $ANTHROPIC_API_KEY\" >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path = std::env::var("PATH").unwrap_or_default();
        up.env("PATH", format!("{}:{path}", bin.display()));
    });
    // No backend's key to keep: refused before a password is even asked.
    fails(
        session.omar(&["secret", "set", "backends/pi"], VALUE),
        "pi takes no API key from the vault",
    );
    let rejected = session.omar(
        &["secret", "set", "backends/claude"],
        &format!("pw\n{VALUE}\n"),
    );
    fails(
        rejected.clone(),
        "claude's test prompt failed with this key, so it was not saved: Invalid API key: [the key]",
    );
    assert!(!text(&rejected).contains("SENTINEL"), "{}", text(&rejected));
    let listed = ok(session.omar(&["secret", "ls"], ""));
    assert!(!listed.contains("backends/claude"), "{listed}");
    // Any other name is kept as typed, with no test.
    ok(session.omar(&["secret", "set", "stripe/key"], VALUE));
}

/// An administrator's `managed.toml` (`OMAR_MANAGED_CONFIG` here): no
/// daemon without root's password, then sign-in always, on its Unix socket
/// too, which only its group can reach; and no `omar upgrade`.
#[test]
fn a_managed_server_needs_a_password_serves_its_socket_and_refuses_upgrades() {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    let home = tempfile::tempdir().expect("tempdir");
    let policy = home.path().join("managed.toml");
    std::fs::write(
        &policy,
        "require_password = true\nself_upgrade = false\nnotice = \"Admins can read chats.\"\n",
    )
    .unwrap();
    let managed = |command: &mut Command| {
        command.env("OMAR_MANAGED_CONFIG", &policy);
    };
    let mut up = omar(home.path());
    managed(&mut up);
    fails(
        run(up.args(["up", "--no-ea", "--json"]), ""),
        "requires a password",
    );
    let mut upgrade = omar(home.path());
    managed(&mut upgrade);
    fails(
        run(upgrade.args(["upgrade", "0.0.1"]), ""),
        "upgrades on this server are managed by its administrator",
    );

    // In a directory no other user can write, nor any above it, as the
    // socket needs: under target/, not the shared temp directory.
    let run_dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    std::fs::set_permissions(run_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = run_dir.path().join("mc.sock");
    // No password yet: the socket is refused, even with no policy asking.
    fails(
        run(
            omar(home.path())
                .args(["up", "--no-ea", "--json", "--http-socket"])
                .arg(&socket),
            "",
        ),
        "with no password",
    );
    assert!(
        std::fs::symlink_metadata(&socket).is_err(),
        "no socket made"
    );

    ok(run(omar(home.path()).arg("passwd"), "pw\n"));
    // Everything signs in, so there is no read-only view to serve.
    let mut view = omar(home.path());
    managed(&mut view);
    fails(
        run(
            view.args(["up", "--no-ea", "--view-address", "127.0.0.1:0"]),
            "",
        ),
        "drop --view-address",
    );
    let session = Session {
        record: {
            let mut up = omar(home.path());
            managed(&mut up);
            let output = run(
                up.args(["up", "--no-ea", "--json", "--http-socket"])
                    .arg(&socket),
                "",
            );
            assert!(output.status.success(), "omar up: {}", text(&output));
            serde_json::from_slice(&output.stdout).expect("session record")
        },
        home,
    };
    assert_eq!(session.record["http_socket"], socket.to_str().unwrap());
    let metadata = std::fs::symlink_metadata(&socket).unwrap();
    assert!(metadata.file_type().is_socket());
    assert_eq!(metadata.permissions().mode() & 0o777, 0o660);
    let over_socket = |path: &str| {
        use std::io::Read;
        let mut stream = std::os::unix::net::UnixStream::connect(&socket).unwrap();
        write!(
            stream,
            "GET {path} HTTP/1.1\r\nHost: omar.example.com\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).unwrap();
        answer
    };
    assert!(over_socket("/v1/chats").starts_with("HTTP/1.1 401"));
    let notice = over_socket("/auth/notice");
    assert!(
        notice.contains(r#""notice":"Admins can read chats.""#),
        "{notice}"
    );
    assert_eq!(http(&session, "/v1/chats", None), 401);
    let down = session.omar(&["down", "--timeout", "30"], "");
    assert!(down.status.success(), "down: {}", text(&down));
    assert!(!socket.exists(), "the socket goes with the daemon");
    // A restart serves it again, unasked.
    ok(session.omar(&["up", "--no-ea"], ""));
    assert!(
        std::fs::symlink_metadata(&socket).is_ok(),
        "the socket is back"
    );
    let down = session.omar(&["down", "--timeout", "30"], "");
    assert!(down.status.success(), "down: {}", text(&down));
}
