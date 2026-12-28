//! `omar up` when the assistant's CLI is not installed: the daemon still
//! starts and serves Mission Control, over TCP and its `--http-socket`, says
//! which CLI is missing, and refuses chat messages with how to fix it; once
//! the CLI is installed, it no longer reports it missing.

use serde_json::Value;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Output, Stdio};

// Ends what these tests leave in tmux, agents' directories included.
#[path = "../src/test_tmux.rs"]
mod test_tmux;

/// `omar` with a `PATH` that has no `claude`: an empty directory before the
/// system's own, which the test checks hold none.
fn omar(home: &Path, bin: &Path) -> Command {
    let path = format!("{}:/usr/bin:/bin", bin.display());
    assert!(
        std::env::split_paths(&path).all(|dir| !dir.join("claude").exists()),
        "claude is installed on {path}; this test needs a PATH without it"
    );
    let mut command = Command::new(env!("CARGO_BIN_EXE_omar"));
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("OMAR_") || key == "TMUX" || key == "TMUX_PANE" {
            command.env_remove(key);
        }
    }
    command
        .env("HOME", home)
        .env("PATH", path)
        .current_dir(home);
    command
}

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

/// Send `request` and read the whole answer: its status and JSON body.
fn exchange(mut stream: impl Read + Write, request: String) -> (u16, Value) {
    stream.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).unwrap();
    let status = answer.split_whitespace().nth(1).unwrap().parse().unwrap();
    let body = answer.split_once("\r\n\r\n").map_or("", |(_, body)| body);
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

fn request(method: &str, path: &str, token: &str, body: &str) -> String {
    format!(
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

#[test]
fn a_missing_assistant_cli_still_serves_mission_control_and_says_so() {
    let home = tempfile::tempdir().expect("tempdir");
    let bin = home.path().join("bin");
    std::fs::create_dir(&bin).unwrap();
    // The socket's directory must be one no other user can write: under
    // target/, not the shared temp directory.
    let run_dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    std::fs::set_permissions(run_dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let socket = run_dir.path().join("mc.sock");
    let passwd = run(omar(home.path(), &bin).arg("passwd"), "pw\n");
    assert!(passwd.status.success(), "{passwd:?}");

    let up = run(
        omar(home.path(), &bin)
            .args(["up", "-s", "nocli", "--json", "--http-socket"])
            .arg(&socket),
        "",
    );
    let stderr = String::from_utf8_lossy(&up.stderr).to_string();
    struct Down<'a>(&'a Path, &'a Path, Value);
    impl Drop for Down<'_> {
        fn drop(&mut self) {
            let _ = run(
                omar(self.0, self.1).args(["-s", "nocli", "down", "--force", "--timeout", "30"]),
                "",
            );
            let _ = Command::new("tmux")
                .args([
                    "-L",
                    self.2["tmux_server"].as_str().unwrap_or(""),
                    "kill-server",
                ])
                .output();
        }
    }
    assert!(up.status.success(), "omar up failed: {stderr}");
    let record: Value = serde_json::from_slice(&up.stdout).expect("session record");
    let _down = Down(home.path(), &bin, record.clone());
    // Said where `omar up` was run, not only in the runtime's log.
    assert!(
        stderr.contains(
            "Warning: OMAR agent not started: claude is not installed (not found on PATH); \
             install it with `omar connect claude`, or pick another backend"
        ),
        "{stderr}"
    );

    let directory = Path::new(record["directory"].as_str().unwrap());
    let token = std::fs::read_to_string(directory.join("serve.token")).unwrap();
    let address = record["url"]
        .as_str()
        .unwrap()
        .trim_start_matches("http://");
    let tcp = || std::net::TcpStream::connect(address).unwrap();
    let unix = || std::os::unix::net::UnixStream::connect(&socket).unwrap();

    // Mission Control is served, on its socket too, and knows what is missing.
    let (status, health) = exchange(unix(), request("GET", "/health", &token, ""));
    assert_eq!((status, &health["status"]), (200, &Value::from("ok")));
    let (status, agent) = exchange(tcp(), request("GET", "/v1/agent", &token, ""));
    assert_eq!(status, 200, "{agent}");
    assert_eq!(agent["backend"], "claude");
    assert_eq!(agent["missing"], "claude");

    // A message is refused before it is shown, with the fix.
    let (status, sent) = exchange(
        tcp(),
        request("POST", "/v1/chat", &token, r#"{"text":"hi"}"#),
    );
    assert_eq!(status, 409, "{sent}");
    assert!(
        sent["error"]
            .as_str()
            .unwrap()
            .contains("install it with `omar connect claude`"),
        "{sent}"
    );
    let (_, chat) = exchange(tcp(), request("GET", "/v1/chat", &token, ""));
    assert_eq!(chat["messages"], Value::Array(vec![]), "{chat}");

    // Installed where `omar connect` puts CLIs: found without a restart.
    let local = home.path().join(".local/bin");
    std::fs::create_dir_all(&local).unwrap();
    let claude = local.join("claude");
    std::fs::write(&claude, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (_, agent) = exchange(tcp(), request("GET", "/v1/agent", &token, ""));
    assert_eq!(agent["missing"], Value::Null, "{agent}");
}
