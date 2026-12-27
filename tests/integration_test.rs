//! Integration tests for OMAR
//!
//! These tests require tmux to be installed and will create/destroy
//! test sessions during execution.

use serde_json::{json, Value};
use std::cell::RefCell;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};
use std::sync::OnceLock;
use std::thread;
use std::time::Duration;
use uuid::Uuid;

mod agent_tmux;

const TEST_PREFIX: &str = "omar-test-";
static FALLBACK_TMUX_SERVER: OnceLock<String> = OnceLock::new();

/// Every test home gets one runtime session, created on first use and shut
/// down when the test thread ends. Commands target it with `-s`, and tmux
/// helpers address its dedicated server.
struct TestSession {
    home: PathBuf,
    record: Value,
}

impl Drop for TestSession {
    fn drop(&mut self) {
        let id = self.record["name"].as_str().unwrap_or_default().to_string();
        let _ = Command::new(omar_bin())
            .args(["down", "-s", &id, "--force", "--timeout", "5"])
            .env("HOME", &self.home)
            .output();
        let _ = Command::new("tmux")
            .args(["-L", self.tmux_server(), "kill-server"])
            .output();
    }
}

impl TestSession {
    fn tmux_server(&self) -> &str {
        self.record["tmux_server"].as_str().expect("tmux server")
    }
}

thread_local! {
    static SESSION: RefCell<Option<TestSession>> = const { RefCell::new(None) };
}

/// A temporary HOME that shuts its session down before the directory goes.
/// The thread-local session alone drops only when the test thread ends, after
/// the directory is gone, so `omar down` could not find it and the daemon
/// outlived the test.
struct TestHome(tempfile::TempDir);

impl TestHome {
    fn path(&self) -> &Path {
        self.0.path()
    }
}

impl Drop for TestHome {
    fn drop(&mut self) {
        let session = SESSION.with(|cell| {
            let mut cell = cell.borrow_mut();
            if cell
                .as_ref()
                .is_some_and(|session| session.home == self.path())
            {
                cell.take()
            } else {
                None
            }
        });
        drop(session);
    }
}

fn test_home() -> TestHome {
    TestHome(tempfile::tempdir().expect("temp home"))
}

/// Every runtime log under the test home, so a failed `up` explains itself.
fn runtime_logs(home: &Path) -> String {
    let Ok(sessions) = std::fs::read_dir(home.join(".omar").join("sessions")) else {
        return String::new();
    };
    sessions
        .flatten()
        .filter_map(|entry| {
            let log = entry.path().join("logs").join("runtime.log");
            let text = std::fs::read_to_string(&log).ok()?;
            Some(format!("---- {} ----\n{text}", log.display()))
        })
        .collect()
}

fn session_for(home: &Path) -> Value {
    session_with_env(home, &[])
}

/// `session_for`, with `env` added to the `omar up` that starts the session.
fn session_with_env(home: &Path, env: &[(&str, &str)]) -> Value {
    if let Some(record) = SESSION.with(|cell| {
        cell.borrow()
            .as_ref()
            .filter(|session| session.home == home)
            .map(|session| session.record.clone())
    }) {
        return record;
    }
    let mut command = Command::new(omar_bin());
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
    let output = command
        .args(["up", "--no-ea", "--json"])
        .env("HOME", home)
        .envs(env.iter().copied())
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run omar up");
    assert!(
        output.status.success(),
        "omar up failed: {}\n{}",
        String::from_utf8_lossy(&output.stderr),
        runtime_logs(home)
    );
    let record: Value = serde_json::from_slice(&output.stdout).expect("session record");
    SESSION.with(|cell| {
        *cell.borrow_mut() = Some(TestSession {
            home: home.to_path_buf(),
            record: record.clone(),
        })
    });
    record
}

/// The session's private state directory, where `~/.omar` used to be.
fn omar_dir(home: &Path) -> PathBuf {
    PathBuf::from(session_for(home)["directory"].as_str().expect("directory"))
}

fn test_tmux_server() -> String {
    SESSION
        .with(|cell| cell.borrow().as_ref().map(|s| s.tmux_server().to_string()))
        .unwrap_or_else(|| {
            FALLBACK_TMUX_SERVER
                .get_or_init(|| format!("omar-test-{}", Uuid::new_v4()))
                .clone()
        })
}

fn tmux_command() -> Command {
    tmux_on(&test_tmux_server())
}

fn tmux_on(server: &str) -> Command {
    let mut cmd = Command::new("tmux");
    cmd.args(["-L", server]);
    cmd
}

/// tmux on the server the session is on.
fn tmux_for(session_name: &str) -> Command {
    tmux_on(&agent_tmux::server_of(&test_tmux_server(), session_name))
}

/// One `list-sessions` line per session, the agents' included.
fn list_all_sessions(format: &str) -> String {
    agent_tmux::servers(&test_tmux_server())
        .iter()
        .filter_map(|server| {
            let output = tmux_on(server)
                .args(["list-sessions", "-F", format])
                .output()
                .ok()?;
            output.status.success().then_some(output.stdout)
        })
        .map(|listed| String::from_utf8_lossy(&listed).into_owned())
        .collect()
}

/// A command that runs outside any session: internal commands such as
/// `mcp-server --context-file`, which carry their own context.
fn omar_internal(home: &Path) -> Command {
    session_for(home);
    let mut cmd = Command::new(omar_bin());
    for key in [
        "TMUX",
        "TMUX_PANE",
        "OMAR_SESSION_ID",
        "OMAR_STATE_DIR",
        "OMAR_TMUX_SERVER",
        "OMAR_HOME",
        "OMAR_EA_ID",
    ] {
        cmd.env_remove(key);
    }
    cmd.env("HOME", home);
    cmd
}

fn omar_command(home: &Path) -> Command {
    let session = session_for(home);
    let mut cmd = Command::new(omar_bin());
    for key in [
        "TMUX",
        "TMUX_PANE",
        "OMAR_SESSION_ID",
        "OMAR_STATE_DIR",
        "OMAR_TMUX_SERVER",
        "OMAR_HOME",
        "OMAR_EA_ID",
    ] {
        cmd.env_remove(key);
    }
    cmd.args(["-s", session["name"].as_str().expect("session name")])
        .env("HOME", home);
    cmd
}

/// Helper to run tmux commands
fn tmux(args: &[&str]) -> Result<String, String> {
    let target = args.iter().position(|arg| *arg == "-t");
    let output = target
        .map_or_else(tmux_command, |at| tmux_for(args[at + 1]))
        .args(args)
        .output()
        .map_err(|e| format!("Failed to run tmux: {}", e))?;

    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).to_string())
    } else {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // "no server running" is not an error for cleanup
        if stderr.contains("no server running")
            || stderr.contains("no sessions")
            || stderr.contains("error connecting to")
        {
            Ok(String::new())
        } else {
            Err(stderr.to_string())
        }
    }
}

// Receive literal input instead of executing it in an interactive shell.
// Disabling terminal echo ensures assertions observe bytes read by cat.
const INPUT_RECEIVER: &str = "stty -echo; printf 'RECEIVER_READY\\n'; exec cat";

fn wait_for_pane_output(session: &str, expected: &str) -> String {
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let output =
            tmux(&["capture-pane", "-t", session, "-p"]).expect("failed to capture receiver pane");
        if output.contains(expected) {
            return output;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Session {session} did not output {expected:?}: {output}"
        );
        thread::sleep(Duration::from_millis(20));
    }
}

/// Kill a specific tmux session if it exists. Scoped per-test so
/// concurrent tests don't clobber each other's sessions. Use this both
/// at the start of a test (to clear leftovers from a prior failed run)
/// and at the end (so the next run starts clean).
fn cleanup_session(session_name: &str) {
    let _ = tmux(&["kill-session", "-t", session_name]);
}

/// Check if tmux is available
fn tmux_available() -> bool {
    tmux_command()
        .arg("-V")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn omar_bin() -> &'static str {
    env!("CARGO_BIN_EXE_omar")
}

fn bootstrap_cli_home(home: &Path) {
    let output = omar_command(home)
        .arg("list")
        .output()
        .expect("Failed to bootstrap omar home");
    assert!(
        output.status.success(),
        "bootstrap failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

struct McpCliServer {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

impl McpCliServer {
    fn start(home: &Path, default_command: &str) -> Self {
        bootstrap_cli_home(home);

        let session = session_for(home);
        let context = json!({
            "omar_dir": omar_dir(home),
            "ea_id": 0,
            "session_prefix": "omar-agent-",
            "default_command": default_command,
            "default_workdir": env!("CARGO_MANIFEST_DIR"),
            "health_idle_warning": 15,
            "tmux_server": session["tmux_server"],
        });
        let context_path = home.join("mcp-context.json");
        fs::write(
            &context_path,
            serde_json::to_vec_pretty(&context).expect("serialize MCP context"),
        )
        .expect("write MCP context");

        // An internal command: it takes everything from the context file, not
        // from a session selector.
        let mut child = omar_internal(home)
            .args([
                "mcp-server",
                "--context-file",
                context_path.to_str().expect("utf8 context path"),
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("Failed to start omar mcp-server");

        let stdin = child.stdin.take().expect("mcp stdin");
        let stdout = BufReader::new(child.stdout.take().expect("mcp stdout"));
        let mut server = Self {
            child,
            stdin,
            stdout,
            next_id: 1,
        };

        let init = server.request("initialize", json!({}))["result"].clone();
        assert_eq!(
            init["serverInfo"]["name"].as_str(),
            Some("omar"),
            "unexpected initialize response: {}",
            init
        );
        server
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.next_id;
        self.next_id += 1;
        let request = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let payload = serde_json::to_vec(&request).expect("serialize request");
        write!(self.stdin, "Content-Length: {}\r\n\r\n", payload.len()).expect("write header");
        self.stdin.write_all(&payload).expect("write payload");
        self.stdin.flush().expect("flush request");

        let response = read_mcp_response(&mut self.stdout);
        assert_eq!(
            response["id"].as_u64(),
            Some(id),
            "response id mismatch: {}",
            response
        );
        response
    }

    fn tool_call(&mut self, name: &str, arguments: Value) -> Value {
        let response = self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        );
        let result = response["result"].clone();
        assert_eq!(
            result["isError"].as_bool(),
            Some(false),
            "tool {} failed: {}",
            name,
            result
        );
        result["structuredContent"].clone()
    }

    fn tool_call_result(&mut self, name: &str, arguments: Value) -> Value {
        self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        )["result"]
            .clone()
    }
}

impl Drop for McpCliServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn read_mcp_response(reader: &mut BufReader<ChildStdout>) -> Value {
    let mut content_length = None;
    loop {
        let mut line = String::new();
        let bytes = reader.read_line(&mut line).expect("read mcp header");
        assert!(
            bytes > 0,
            "unexpected EOF while reading MCP response header"
        );
        if line == "\r\n" {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length:") {
            content_length = Some(value.trim().parse::<usize>().expect("valid Content-Length"));
        }
    }
    let length = content_length.expect("Content-Length header present");
    let mut payload = vec![0u8; length];
    reader
        .read_exact(&mut payload)
        .expect("read mcp response body");
    serde_json::from_slice(&payload).expect("parse mcp response")
}

fn cli_output(home: &Path, args: &[&str]) -> String {
    let output = omar_command(home)
        .args(args)
        .output()
        .unwrap_or_else(|err| panic!("Failed to run omar {:?}: {}", args, err));
    assert!(
        output.status.success(),
        "omar {:?} failed: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).to_string()
}

fn tmux_has_session(session_name: &str) -> bool {
    tmux_for(session_name)
        .args(["has-session", "-t", session_name])
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

fn tmux_session_attached(session_name: &str) -> bool {
    list_all_sessions("#{session_name}|#{session_attached}")
        .lines()
        .filter_map(|line| line.split_once('|'))
        .find_map(|(name, attached)| {
            if name == session_name {
                Some(attached == "1")
            } else {
                None
            }
        })
        .unwrap_or(false)
}

fn script_available() -> bool {
    Command::new("script")
        .arg("--help")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn attach_session_in_tmux_background(session_name: &str) -> Option<Child> {
    if script_available() {
        let mut command = Command::new("script");
        command
            .env("TERM", "xterm-256color")
            .args([
                "-qec",
                &format!(
                    "tmux -L {} attach-session -t {}",
                    agent_tmux::server_of(&test_tmux_server(), session_name),
                    session_name
                ),
                "/dev/null",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command.spawn().ok()
    } else {
        None
    }
}

fn wait_for_tmux_session_attached(session_name: &str) -> bool {
    for _ in 0..20 {
        if tmux_session_attached(session_name) {
            return true;
        }
        thread::sleep(Duration::from_millis(100));
    }
    false
}

#[test]
fn test_tmux_available() {
    assert!(
        tmux_available(),
        "tmux must be installed to run these tests"
    );
}

#[test]
fn test_create_and_list_session() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    let session_name = format!("{}create-list", TEST_PREFIX);
    cleanup_session(&session_name);

    // Create a session
    let result = tmux(&["new-session", "-d", "-s", &session_name, "sleep", "60"]);
    assert!(result.is_ok(), "Failed to create session: {:?}", result);

    // Give it a moment to start
    thread::sleep(Duration::from_millis(100));

    // List sessions
    let output = tmux(&["list-sessions", "-F", "#{session_name}"]).unwrap();
    assert!(
        output.contains(&session_name),
        "Session not found in list: {}",
        output
    );

    // Cleanup
    let _ = tmux(&["kill-session", "-t", &session_name]);
}

#[test]
fn test_capture_pane() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    let session_name = format!("{}capture", TEST_PREFIX);
    cleanup_session(&session_name);

    // Use a plain shell so personal shell startup and prompt plugins cannot
    // consume keystrokes or delay the output this test is checking.
    let result = tmux(&["new-session", "-d", "-s", &session_name, "/bin/sh"]);
    assert!(result.is_ok(), "Failed to create session: {:?}", result);
    tmux(&[
        "send-keys",
        "-t",
        &session_name,
        "printf 'HELLO_%s_TEST\\n' OMAR",
        "Enter",
    ])
    .unwrap();

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let output = loop {
        let output = tmux(&["capture-pane", "-t", &session_name, "-p"]).unwrap();
        if output.contains("HELLO_OMAR_TEST") || std::time::Instant::now() >= deadline {
            break output;
        }
        thread::sleep(Duration::from_millis(50));
    };
    assert!(
        output.contains("HELLO_OMAR_TEST"),
        "Expected output not found: {}",
        output
    );

    // Cleanup
    let _ = tmux(&["kill-session", "-t", &session_name]);
}

#[test]
fn test_kill_session() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    let session_name = format!("{}kill", TEST_PREFIX);
    cleanup_session(&session_name);

    // Create a session
    let _ = tmux(&["new-session", "-d", "-s", &session_name, "sleep", "60"]);
    thread::sleep(Duration::from_millis(100));

    // Verify it exists
    let output = tmux(&["list-sessions", "-F", "#{session_name}"]).unwrap();
    assert!(output.contains(&session_name));

    // Kill it
    let result = tmux(&["kill-session", "-t", &session_name]);
    assert!(result.is_ok());

    // Verify it's gone
    thread::sleep(Duration::from_millis(100));
    let output = tmux(&["list-sessions", "-F", "#{session_name}"]).unwrap_or_default();
    assert!(
        !output.contains(&session_name),
        "Session should be killed: {}",
        output
    );
}

#[test]
fn test_session_activity() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    let session_name = format!("{}activity", TEST_PREFIX);
    cleanup_session(&session_name);

    // Create a session
    let _ = tmux(&["new-session", "-d", "-s", &session_name, "sleep", "60"]);
    thread::sleep(Duration::from_millis(100));

    // Get activity timestamp
    let output = tmux(&[
        "display-message",
        "-t",
        &session_name,
        "-p",
        "#{session_activity}",
    ])
    .unwrap();

    let activity: i64 = output.trim().parse().expect("Activity should be a number");
    assert!(activity > 0, "Activity timestamp should be positive");

    // Cleanup
    let _ = tmux(&["kill-session", "-t", &session_name]);
}

#[test]
fn test_has_session() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    let session_name = format!("{}has-session", TEST_PREFIX);
    cleanup_session(&session_name);

    // Check non-existent session
    let result = tmux_command()
        .args(["has-session", "-t", &session_name])
        .output()
        .unwrap();
    assert!(!result.status.success());

    // Create session
    let _ = tmux(&["new-session", "-d", "-s", &session_name, "sleep", "60"]);
    thread::sleep(Duration::from_millis(100));

    // Check existing session
    let result = tmux_command()
        .args(["has-session", "-t", &session_name])
        .output()
        .unwrap();
    assert!(result.status.success());

    // Cleanup
    let _ = tmux(&["kill-session", "-t", &session_name]);
}

#[test]
fn test_send_keys() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    let session_name = format!("{}send-keys", TEST_PREFIX);
    cleanup_session(&session_name);

    // Create a session with a shell
    let _ = tmux(&["new-session", "-d", "-s", &session_name]);
    thread::sleep(Duration::from_millis(200));

    // Send a command
    let result = tmux(&[
        "send-keys",
        "-t",
        &session_name,
        "echo SENT_BY_OMAR",
        "Enter",
    ]);
    assert!(result.is_ok());

    // Give it time to execute
    thread::sleep(Duration::from_millis(500));

    // Capture and verify
    let output = tmux(&["capture-pane", "-t", &session_name, "-p"]).unwrap();
    assert!(
        output.contains("SENT_BY_OMAR"),
        "Sent command not found: {}",
        output
    );

    // Cleanup
    let _ = tmux(&["kill-session", "-t", &session_name]);
}

/// Test that spawning with a custom (non-claude) command works.
/// This validates opencode and other backend compatibility: omar should
/// start any command in a tmux session and inject tasks via send-keys.
#[test]
fn test_spawn_custom_command() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    let session_name = format!("{}custom-cmd", TEST_PREFIX);
    cleanup_session(&session_name);

    // Spawn a session with a non-claude command (simulates opencode or other backend)
    let result = tmux(&["new-session", "-d", "-s", &session_name, "bash"]);
    assert!(
        result.is_ok(),
        "Should spawn session with custom command: {:?}",
        result
    );

    thread::sleep(Duration::from_millis(300));

    // Verify session is running
    let check = tmux_command()
        .args(["has-session", "-t", &session_name])
        .output()
        .unwrap();
    assert!(
        check.status.success(),
        "Session with custom command should be running"
    );

    // Simulate the universal send-keys task injection pattern
    // (this is how omar sends tasks to any backend, including opencode)
    let task_text = "echo TASK_INJECTED_VIA_SENDKEYS";
    let _ = tmux(&["send-keys", "-t", &session_name, "-l", task_text]);
    let _ = tmux(&["send-keys", "-t", &session_name, "Enter"]);

    thread::sleep(Duration::from_millis(500));

    // Verify the task was injected and executed
    let output = tmux(&["capture-pane", "-t", &session_name, "-p"]).unwrap();
    assert!(
        output.contains("TASK_INJECTED_VIA_SENDKEYS"),
        "Task should be injected via send-keys: {}",
        output
    );

    // Cleanup
    let _ = tmux(&["kill-session", "-t", &session_name]);
}

/// Bare invocation and both help flags show the quick start and grouped help.
#[test]
fn test_omar_help() {
    for args in [vec![], vec!["--help"], vec!["-h"]] {
        let output = Command::new(omar_bin())
            .args(&args)
            .output()
            .expect("Failed to run omar");
        assert_eq!(
            output.status.code(),
            Some(if args.is_empty() { 2 } else { 0 })
        );
        let help = if args.is_empty() {
            String::from_utf8_lossy(&output.stderr)
        } else {
            String::from_utf8_lossy(&output.stdout)
        };
        assert!(
            help.starts_with(
                "Quick start:
  A session is a background OMAR server; detach with z or close the browser to
  leave agents running, or use omar down to pause workflows and stop it.

  omar up -s dev --tui      Start a session and open it
  omar attach -s dev --tui  Reopen it later (--web for the browser)
  omar down -s dev          Pause it; `omar up -s dev` resumes it
  omar rm -s dev            Delete it and all its state (cannot be undone)
"
            ),
            "Help should start with session commands: {help}"
        );
        assert!(
            help.contains("Independent agent runtimes and topology orchestration"),
            "Help should contain description: {help}"
        );
        assert!(
            help.contains("Sessions:\n"),
            "Help should retain command groups: {help}"
        );
    }
}

#[test]
fn test_omar_list_empty() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    // Isolate HOME so we don't read the developer's live `~/.omar/` nor
    // race against other tests that bootstrap their own omar dir.
    let home = test_home();

    let output = omar_command(home.path())
        .arg("list")
        .output()
        .expect("Failed to run omar list");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("No agent sessions") || stdout.contains("NAME"),
        "Unexpected output: {}",
        stdout
    );
}

#[test]
fn test_omar_spawn_and_kill() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    // Per-test unique agent name: tmux sessions are process-global so even
    // with isolated HOME, a parallel test running the same CLI would race
    // on the tmux daemon. The uuid suffix pins this test's session.
    let home = test_home();
    let agent_name = format!("test-spawn-{}", &Uuid::new_v4().to_string()[..8]);

    // Spawn a new agent.
    let output = omar_command(home.path())
        .args(["spawn", "-n", &agent_name, "-c", "sleep 60"])
        .output()
        .expect("Failed to run omar spawn");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("Spawned agent: {}", agent_name)),
        "Should confirm spawn: {}",
        stdout
    );

    // Resolve the full spawned session name — prefix depends on active OMAR agent.
    thread::sleep(Duration::from_millis(200));
    let suffix = format!("-{}", agent_name);
    let all_sessions = list_all_sessions("#{session_name}");
    let full_session = all_sessions
        .lines()
        .find(|line| *line == agent_name || line.ends_with(&suffix))
        .map(ToString::to_string)
        .unwrap_or_else(|| panic!("Expected a spawned session ending with {:?}", suffix));

    let result = tmux_for(&full_session)
        .args(["has-session", "-t", &full_session])
        .output()
        .unwrap();
    assert!(result.status.success(), "Session should exist after spawn");

    // `list` should show the agent (displayed without prefix).
    let output = omar_command(home.path())
        .arg("list")
        .output()
        .expect("Failed to run omar list");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&agent_name),
        "List should show spawned agent: {}",
        stdout
    );

    // Kill the agent (short name).
    let output = omar_command(home.path())
        .args(["kill", &agent_name])
        .output()
        .expect("Failed to run omar kill");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&format!("Killed agent: {}", agent_name)),
        "Should confirm kill: {}",
        stdout
    );

    // Verify session is gone.
    thread::sleep(Duration::from_millis(100));
    let result = tmux_for(&full_session)
        .args(["has-session", "-t", &full_session])
        .output()
        .unwrap();
    assert!(
        !result.status.success(),
        "Session should not exist after kill"
    );
}

/// `omar up` run by a Codex agent inherits Codex's tool environment, which
/// sets NO_COLOR=1. Agents draw into tmux and Mission Control, not that
/// terminal: a daemon passing it on made a Codex OMAR agent render monochrome.
#[test]
fn test_daemon_launched_agents_do_not_inherit_launcher_no_color() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    let home = test_home();
    // Written before the session exists: `up` takes it as the template.
    let template = home.path().join(".omar");
    fs::create_dir_all(&template).expect("template dir");
    fs::write(
        template.join("config.toml"),
        r#"
[agent]
default_command = "sh -c 'echo color=${NO_COLOR-unset}; exec sleep 600'"
"#,
    )
    .expect("write test config.toml");
    session_with_env(home.path(), &[("NO_COLOR", "1")]);

    // The daemon, not this CLI, launches the OMAR agent.
    let output = omar_command(home.path())
        .args(["ea", "start", "0"])
        .output()
        .expect("Failed to run omar ea start");
    assert!(
        output.status.success(),
        "ea start failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let mut pane = String::new();
    for _ in 0..50 {
        pane = tmux(&["capture-pane", "-p", "-t", "omar-agent-ea-0"]).unwrap_or_default();
        if pane.contains("color=") {
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(pane.contains("color=unset"), "OMAR agent pane: {pane}");
}

#[test]
fn test_mcp_delete_ea_refuses_attached_session() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }
    if !script_available() {
        eprintln!("Skipping test: script utility unavailable");
        return;
    }

    let home = test_home();
    let mut server = McpCliServer::start(home.path(), "bash");

    let created = server.tool_call("create_ea", json!({ "name": "attached-ea" }));
    let ea_id = created["id"].as_u64().expect("created OMAR agent id") as u32;

    let ea_dir = omar_dir(home.path()).join(format!("ea/{}", ea_id));
    std::fs::create_dir_all(&ea_dir).expect("ea state dir");
    std::fs::write(ea_dir.join("sentinel.txt"), b"keep").expect("state sentinel");

    let session_name = format!("omar-agent-{}-attached-delete", ea_id);
    tmux(&["new-session", "-d", "-s", &session_name, "sleep", "600"])
        .expect("Failed to create attached worker session");

    let mut attachment = match attach_session_in_tmux_background(&session_name) {
        Some(child) => child,
        None => {
            eprintln!("Skipping test: script utility unavailable");
            return;
        }
    };
    if !wait_for_tmux_session_attached(&session_name) {
        attachment
            .kill()
            .expect("failed to stop attached script harness");
        attachment
            .wait()
            .expect("failed to wait attached script harness");
        let _ = tmux(&["kill-session", "-t", &session_name]);
        eprintln!("Skipping test: failed to attach session");
        return;
    }

    let delete = server.tool_call_result("delete_ea", json!({ "ea_id": ea_id }));
    assert_eq!(delete["isError"].as_bool(), Some(true));
    let err = delete["content"][0]["text"].as_str().unwrap_or("");
    assert!(
        err.contains("Cannot delete OMAR agent")
            || err.contains("Cannot delete attached")
            || err.contains("Cannot delete attached session"),
        "expected attached guard error: {}",
        err
    );
    assert!(
        ea_dir.join("sentinel.txt").exists(),
        "delete_ea should not remove state on attached refusal"
    );
    assert!(
        tmux_has_session(&session_name),
        "attached worker session should remain after refused delete"
    );

    attachment
        .kill()
        .expect("failed to stop attached script harness");
    attachment
        .wait()
        .expect("failed to wait attached script harness");

    thread::sleep(Duration::from_millis(200));
    let _ = server.tool_call("delete_ea", json!({ "ea_id": ea_id }));
    assert!(
        !tmux_has_session(&session_name),
        "attached worker session should be removed after detached delete"
    );
    assert!(
        !ea_dir.exists(),
        "OMAR agent state should be removed after successful delete"
    );
}

#[test]
fn test_omar_kill_refuses_attached_session() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }
    if !script_available() {
        eprintln!("Skipping test: script utility unavailable");
        return;
    }

    let home = test_home();
    let agent_name = format!("kill-attached-{}", &Uuid::new_v4().to_string()[..8]);
    let session_name = format!("{}{}", "omar-agent-0-", agent_name);
    let spawn_output = omar_command(home.path())
        .args(["spawn", "-n", &agent_name, "-c", "sleep 600"])
        .output()
        .expect("Failed to run omar spawn");
    assert!(
        spawn_output.status.success(),
        "omar spawn failed: {}",
        String::from_utf8_lossy(&spawn_output.stderr)
    );
    assert!(
        tmux_has_session(&session_name),
        "expected spawned session to exist"
    );

    thread::sleep(Duration::from_millis(300));

    let mut attachment = match attach_session_in_tmux_background(&session_name) {
        Some(child) => child,
        None => {
            eprintln!("Skipping test: script utility unavailable");
            return;
        }
    };
    if !wait_for_tmux_session_attached(&session_name) {
        attachment
            .kill()
            .expect("failed to stop attached script harness");
        attachment
            .wait()
            .expect("failed to wait attached script harness");
        let _ = omar_command(home.path())
            .args(["kill", &agent_name])
            .output()
            .expect("Failed to clean up omar agent");
        eprintln!("Skipping test: failed to attach session");
        return;
    }

    let output = omar_command(home.path())
        .args(["kill", agent_name.as_str()])
        .output()
        .expect("Failed to run omar kill");

    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !output.status.success(),
        "kill must fail for attached session"
    );
    assert!(
        stderr.contains("Cannot kill attached session")
            || stdout.contains("Cannot kill attached session"),
        "expected attached guard error: stdout={stdout} stderr={stderr}"
    );

    assert!(
        tmux_has_session(&session_name),
        "attached session must remain after refused kill"
    );

    attachment
        .kill()
        .expect("failed to stop attached script harness");
    attachment
        .wait()
        .expect("failed to wait attached script harness");

    thread::sleep(Duration::from_millis(200));

    let _ = omar_command(home.path())
        .args(["kill", &agent_name])
        .output()
        .expect("Failed to run omar kill");

    assert!(
        !tmux_has_session(&session_name),
        "session should be removed after detached kill"
    );
}

#[test]
fn test_omar_event_cli_roundtrip() {
    let home = test_home();

    let output = omar_command(home.path())
        .args([
            "--ea",
            "Default",
            "ea",
            "event",
            "schedule",
            "--receiver",
            "ea",
            "--payload",
            "cli-test-payload",
            "--sender",
            "cli-test",
            "--in-seconds",
            "60",
        ])
        .output()
        .expect("Failed to run omar event schedule");
    assert!(
        output.status.success(),
        "schedule failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("Scheduled event: cli-test -> ea"),
        "unexpected schedule output: {}",
        stdout
    );
    let event_id = stdout
        .lines()
        .find_map(|line| line.strip_prefix("Event id: "))
        .expect("event id line in schedule output")
        .trim()
        .to_string();

    let output = omar_command(home.path())
        .args(["--ea", "Default", "ea", "event", "list"])
        .output()
        .expect("Failed to run omar event list");
    assert!(
        output.status.success(),
        "list failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&event_id) && stdout.contains("cli-test-payload"),
        "event missing from list output: {}",
        stdout
    );

    let output = omar_command(home.path())
        .args(["--ea", "Default", "ea", "event", "cancel", &event_id])
        .output()
        .expect("Failed to run omar event cancel");
    assert!(
        output.status.success(),
        "cancel failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains(&event_id),
        "cancel output should mention event id: {}",
        stdout
    );

    let output = omar_command(home.path())
        .args(["--ea", "Default", "ea", "event", "list"])
        .output()
        .expect("Failed to run omar event list after cancel");
    assert!(
        output.status.success(),
        "final list failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("No scheduled events found"),
        "expected empty event list after cancel: {}",
        stdout
    );
}

/// Register a project by writing directly to the OMAR agent's tasks.md file.
///
/// `spawn_agent` now requires an existing `project_id`. This helper is only
/// used by legacy-path tests that need to pre-seed on-disk project state
/// without exercising `add_project`.
/// Format: one numbered line `N. Project name`; IDs are not renumbered.
fn register_project(home: &Path, project_name: &str) -> usize {
    let tasks_md = omar_dir(home).join("ea/0/tasks.md");
    fs::create_dir_all(tasks_md.parent().expect("tasks.md parent")).expect("mk ea dir");
    let existing = fs::read_to_string(&tasks_md).unwrap_or_default();
    let next_id = existing
        .lines()
        .filter_map(|line| {
            let line = line.trim();
            line.find(". ")
                .and_then(|dot| line[..dot].parse::<usize>().ok())
        })
        .max()
        .unwrap_or(0)
        + 1;
    let mut contents = existing;
    if !contents.is_empty() && !contents.ends_with('\n') {
        contents.push('\n');
    }
    contents.push_str(&format!("{}. {}\n", next_id, project_name));
    fs::write(&tasks_md, contents).expect("write tasks.md");
    next_id
}

#[test]
fn test_omar_mcp_server_tools_list_via_cli() {
    let home = test_home();
    let mut server = McpCliServer::start(home.path(), "bash");

    let response = server.request("tools/list", json!({}));
    let tools = response["result"]["tools"].as_array().expect("tools array");
    let names: Vec<&str> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();

    // spawn_agent is the single spawn-path tool.
    assert!(names.contains(&"spawn_agent"), "names: {:?}", names);
    assert!(names.contains(&"schedule_omar_event"), "names: {:?}", names);
    assert!(names.contains(&"kill_agent"), "names: {:?}", names);

    // Task-lifecycle MCP tools are gone in the metadata-only model.
    assert!(
        !names.contains(&"check_task"),
        "check_task should not exist: {:?}",
        names
    );
    assert!(
        !names.contains(&"complete_task"),
        "complete_task should not exist: {:?}",
        names
    );
    assert!(
        !names.contains(&"replace_stuck_task_agent"),
        "replace_stuck_task_agent should not exist: {:?}",
        names
    );

    // Pre-rework spawn aliases must be gone.
    assert!(
        !names.contains(&"spawn_agent_session"),
        "spawn_agent_session should not exist: {:?}",
        names
    );
    assert!(
        !names.contains(&"create_task"),
        "create_task should not exist: {:?}",
        names
    );

    // notify_parent was collapsed into schedule_omar_event and must not reappear.
    assert!(
        !names.contains(&"notify_parent"),
        "notify_parent was collapsed into schedule_omar_event and must not appear in the tool list: {:?}",
        names
    );

    // spawn_agent schema must NOT include a `track` property — the rework
    // intentionally removed any mode flag on the spawn path.
    let spawn_agent = tools
        .iter()
        .find(|tool| tool["name"].as_str() == Some("spawn_agent"))
        .expect("spawn_agent tool entry");
    let props = &spawn_agent["inputSchema"]["properties"];
    assert!(
        props.get("track").is_none(),
        "spawn_agent schema must not have a `track` property: {}",
        spawn_agent["inputSchema"]
    );
    assert_eq!(
        props["reasoning_effort"]["enum"],
        json!(["low", "medium", "high", "xhigh"]),
        "spawn_agent schema must advertise Codex reasoning effort enum: {}",
        spawn_agent["inputSchema"]
    );
    assert_eq!(
        props["backend"]["enum"],
        json!(["claude", "codex", "cursor", "opencode", "pi", "agy"]),
        "spawn_agent schema must advertise supported backend enum: {}",
        spawn_agent["inputSchema"]
    );
    // Sanity-check required fields.
    let required: Vec<&str> = spawn_agent["inputSchema"]["required"]
        .as_array()
        .expect("required array")
        .iter()
        .filter_map(|v| v.as_str())
        .collect();
    assert!(
        required.contains(&"name")
            && required.contains(&"project_id")
            && required.contains(&"task"),
        "spawn_agent required must include name, project_id, and task: {:?}",
        required
    );
}

#[test]
fn test_omar_mcp_server_spawn_agent_raw_command_via_cli() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    let home = test_home();
    let mut server = McpCliServer::start(home.path(), "bash");
    let suffix = &Uuid::new_v4().to_string()[..8];
    let name = format!("mcp-agent-{}", suffix);
    let project_name = format!("raw-cmd-{}", suffix);
    let project_id = register_project(home.path(), &project_name);

    // Raw-command form still requires explicit dashboard metadata.
    let spawned = server.tool_call(
        "spawn_agent",
        json!({
            "name": name,
            "project_id": project_id,
            "task": "watch sleep demo",
            "command": "sleep 30",
        }),
    );
    assert_eq!(spawned["agent_name"].as_str(), Some(name.as_str()));
    assert_eq!(spawned["project_id"].as_u64(), Some(project_id as u64));
    assert_eq!(
        spawned["project_name"].as_str(),
        Some(project_name.as_str())
    );
    assert!(
        spawned.get("task_id").is_none(),
        "raw demo should not acquire autonomous task supervision: {}",
        spawned
    );

    let listed = cli_output(home.path(), &["list"]);
    assert!(
        listed.contains(&name),
        "CLI list should show MCP-spawned agent: {}",
        listed
    );

    let worker_tasks_path = omar_dir(home.path()).join("ea/0/worker_tasks.json");
    let worker_tasks = fs::read_to_string(&worker_tasks_path).expect("worker_tasks.json");
    assert!(
        worker_tasks.contains(&format!("\"omar-agent-0-{}\": \"watch sleep demo\"", name)),
        "worker_tasks.json should store explicit task metadata: {}",
        worker_tasks
    );

    let agent_projects_path = omar_dir(home.path()).join("ea/0/agent_projects.json");
    let agent_projects = fs::read_to_string(&agent_projects_path).expect("agent_projects.json");
    assert!(
        agent_projects.contains(&format!("\"omar-agent-0-{}\": {}", name, project_id)),
        "agent_projects.json should store project ownership: {}",
        agent_projects
    );

    let task_registry_path = omar_dir(home.path()).join("ea/0/task_registry.json");
    assert!(
        !task_registry_path.exists(),
        "task_registry.json should not be created"
    );

    let summary = server.tool_call("get_agent_summary", json!({ "name": name }));
    assert_eq!(summary["task"].as_str(), Some("watch sleep demo"));

    let killed = server.tool_call("kill_agent", json!({ "name": name }));
    assert_eq!(killed["status"].as_str(), Some("killed"));
    let agent_projects = fs::read_to_string(&agent_projects_path).expect("agent_projects.json");
    assert!(
        !agent_projects.contains(&format!("\"omar-agent-0-{}\"", name)),
        "kill_agent should remove project ownership: {}",
        agent_projects
    );

    let listed = cli_output(home.path(), &["list"]);
    assert!(
        !listed.contains(&name),
        "CLI list should not show killed agent: {}",
        listed
    );
}

/// A Codex whose app-server exits at startup, as 0.178 did on a config
/// setting it rejects (issue #560).
fn failing_codex(home: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let bin = home.join("fake-codex");
    fs::create_dir_all(&bin).unwrap();
    let codex = bin.join("codex");
    fs::write(
        &codex,
        "#!/bin/sh\ncase \" $* \" in *\" app-server \"*)\n  echo 'Error: unknown configuration field features.bogus' >&2; exit 1 ;;\nesac\nsleep 60\n",
    )
    .unwrap();
    fs::set_permissions(&codex, fs::Permissions::from_mode(0o755)).unwrap();
    codex
}

/// `ea start` fails with the app-server's error instead of reporting an
/// assistant that is already gone.
#[test]
fn test_ea_start_reports_a_backend_that_dies_at_startup() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }
    let home = test_home();
    let codex = failing_codex(home.path());
    // Written before the session exists: `up` takes it as the template.
    let template = home.path().join(".omar");
    fs::create_dir_all(&template).unwrap();
    fs::write(
        template.join("config.toml"),
        format!("[agent]\ndefault_command = \"{}\"\n", codex.display()),
    )
    .unwrap();

    let output = omar_command(home.path())
        .args(["ea", "start", "0"])
        .output()
        .expect("Failed to run omar ea start");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "ea start should fail: {stderr}");
    assert!(
        stderr.contains("unknown configuration field features.bogus"),
        "ea start should carry the app-server's error: {stderr}"
    );
    assert!(!tmux_has_session("omar-agent-ea-0"));
}

/// `omar up` fails when its assistant dies at startup, and the runtime log
/// says why.
#[test]
fn test_up_fails_when_the_assistant_dies_at_startup() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }
    let home = test_home();
    let codex = failing_codex(home.path());
    let template = home.path().join(".omar");
    fs::create_dir_all(&template).unwrap();
    fs::write(
        template.join("config.toml"),
        format!("[agent]\ndefault_command = \"{}\"\n", codex.display()),
    )
    .unwrap();
    let mut command = Command::new(omar_bin());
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
    let output = command
        .args(["up", "--json"])
        .env("HOME", home.path())
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("run omar up");
    let logs = runtime_logs(home.path());
    assert!(
        !output.status.success(),
        "omar up should fail: {}",
        String::from_utf8_lossy(&output.stdout)
    );
    assert!(
        logs.contains("omar-agent-ea-0 exited (status 1)")
            && logs.contains("unknown configuration field features.bogus"),
        "runtime log should carry the app-server's error: {logs}"
    );
}

/// spawn_agent fails with the app-server's error and leaves no session.
#[test]
fn test_spawn_agent_reports_a_backend_that_dies_at_startup() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }
    let home = test_home();
    let codex = failing_codex(home.path());

    let mut server = McpCliServer::start(home.path(), "bash");
    let name = format!("dies-{}", &Uuid::new_v4().to_string()[..8]);
    let project_id = register_project(home.path(), "launch failure");
    let result = server.tool_call_result(
        "spawn_agent",
        json!({
            "name": name,
            "project_id": project_id,
            "task": "never runs",
            "command": codex.to_str().unwrap(),
        }),
    );
    assert_eq!(result["isError"].as_bool(), Some(true), "{result}");
    let error = result["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        error.contains("unknown configuration field features.bogus"),
        "spawn_agent should carry the app-server's error: {error}"
    );
    assert!(!tmux_has_session(&format!("omar-agent-0-{name}")));
}

#[test]
fn test_spawn_agent_task_is_durable_and_visible_via_cli() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    let home = test_home();
    let mut server = McpCliServer::start(home.path(), "bash");
    let suffix = &Uuid::new_v4().to_string()[..8];
    let agent_name = format!("task-agent-{}", suffix);
    let project_name = format!("task-project-{}", suffix);

    // Project lifecycle is now explicit: add_project first, then spawn_agent with project_id.
    let added = server.tool_call("add_project", json!({ "name": project_name }));
    let project_id = added["project_id"].as_u64().expect("project id");
    assert_eq!(added["name"].as_str(), Some(project_name.as_str()));

    let created = server.tool_call(
        "spawn_agent",
        json!({
            "name": agent_name,
            "project_id": project_id,
            "task": "echo tracked-task-test",
            "supervise": true,
            "command": "sleep 30",
        }),
    );
    assert_eq!(created["agent_name"].as_str(), Some(agent_name.as_str()));
    assert_eq!(created["project_id"].as_u64(), Some(project_id as u64));
    assert_eq!(
        created["project_name"].as_str(),
        Some(project_name.as_str())
    );
    assert!(
        created["task_id"].as_str().is_some(),
        "spawn_agent must return a durable task_id: {}",
        created
    );

    let listed = cli_output(home.path(), &["list"]);
    assert!(
        listed.contains(&agent_name),
        "CLI list should show spawned agent: {}",
        listed
    );

    let summary = server.tool_call("get_agent_summary", json!({ "name": agent_name }));
    assert_eq!(summary["task"].as_str(), Some("echo tracked-task-test"));
    let durable = server.tool_call("get_task", json!({"task_id":created["task_id"]}));
    let content: Value = serde_json::from_str(durable["content"].as_str().unwrap()).unwrap();
    assert_eq!(content["assignment"], "echo tracked-task-test");
    assert_eq!(durable["status"], "running");

    let worker_tasks = fs::read_to_string(omar_dir(home.path()).join("ea/0/worker_tasks.json"))
        .expect("worker_tasks.json");
    assert!(
        worker_tasks.contains("echo tracked-task-test"),
        "worker_tasks.json should preserve task text: {}",
        worker_tasks
    );

    let task_registry_path = omar_dir(home.path()).join("ea/0/task_registry.json");
    assert!(
        !task_registry_path.exists(),
        "task_registry.json should not be created"
    );

    let projects = server.tool_call("list_projects", json!({}));
    let projects = projects["projects"].as_array().expect("projects array");
    assert!(
        projects
            .iter()
            .any(|project| project["name"].as_str() == Some(project_name.as_str())),
        "project should remain registered: {:?}",
        projects
    );
}

#[test]
fn test_spawn_agent_requires_explicit_parent_when_project_has_pm() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    let home = test_home();
    let mut server = McpCliServer::start(home.path(), "bash");
    let suffix = &Uuid::new_v4().to_string()[..8];
    let project_name = format!("ownership-project-{}", suffix);
    let pm_name = format!("ownership-pm-{}", suffix);
    let worker_name = format!("ownership-worker-{}", suffix);

    let added = server.tool_call("add_project", json!({ "name": project_name }));
    let project_id = added["project_id"].as_u64().expect("project id");

    server.tool_call(
        "spawn_agent",
        json!({
            "name": pm_name,
            "project_id": project_id,
            "task": "monitor ownership test",
            "command": "sleep 30",
        }),
    );

    let rejected = server.request(
        "tools/call",
        json!({
            "name": "spawn_agent",
            "arguments": {
                "name": worker_name,
                "project_id": project_id,
                "task": "should be parented",
                "command": "sleep 30",
            },
        }),
    );
    let result = rejected["result"].clone();
    assert_eq!(
        result["isError"].as_bool(),
        Some(true),
        "unparented worker should be rejected: {}",
        result
    );
    let error_text = result["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        error_text.contains("already has active supervisor agent") && error_text.contains(&pm_name),
        "unexpected spawn_agent error: {}",
        error_text
    );

    let spawned = server.tool_call(
        "spawn_agent",
        json!({
            "name": worker_name,
            "project_id": project_id,
            "task": "explicitly parented worker",
            "command": "sleep 30",
            "parent": pm_name,
        }),
    );
    assert_eq!(spawned["agent_name"].as_str(), Some(worker_name.as_str()));

    let parents_path = omar_dir(home.path()).join("ea/0/agent_parents.json");
    let parents: Value =
        serde_json::from_str(&fs::read_to_string(&parents_path).expect("agent_parents.json"))
            .expect("parse agent_parents.json");
    let worker_session = format!("omar-agent-0-{}", worker_name);
    let pm_session = format!("omar-agent-0-{}", pm_name);
    assert_eq!(
        parents.get(&worker_session).and_then(Value::as_str),
        Some(pm_session.as_str())
    );

    let _ = server.tool_call("kill_agent", json!({ "name": worker_name }));
    let _ = server.tool_call("kill_agent", json!({ "name": pm_name }));
}

#[test]
fn test_spawn_agent_rejects_parent_from_different_project() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    let home = test_home();
    let mut server = McpCliServer::start(home.path(), "bash");
    let suffix = &Uuid::new_v4().to_string()[..8];
    let pm_name = format!("cross-pm-{}", suffix);
    let worker_name = format!("cross-worker-{}", suffix);

    let project_a = server.tool_call(
        "add_project",
        json!({ "name": format!("cross-project-a-{}", suffix) }),
    )["project_id"]
        .as_u64()
        .expect("project a id");
    let project_b = server.tool_call(
        "add_project",
        json!({ "name": format!("cross-project-b-{}", suffix) }),
    )["project_id"]
        .as_u64()
        .expect("project b id");

    server.tool_call(
        "spawn_agent",
        json!({
            "name": pm_name,
            "project_id": project_a,
            "task": "monitor project a",
            "command": "sleep 30",
        }),
    );

    let rejected = server.request(
        "tools/call",
        json!({
            "name": "spawn_agent",
            "arguments": {
                "name": worker_name,
                "project_id": project_b,
                "task": "wrong-project parent",
                "command": "sleep 30",
                "parent": pm_name,
            },
        }),
    );
    let result = rejected["result"].clone();
    assert_eq!(
        result["isError"].as_bool(),
        Some(true),
        "cross-project parent should be rejected: {}",
        result
    );
    let error_text = result["content"][0]["text"].as_str().unwrap_or_default();
    assert!(
        error_text.contains("belongs to project") && error_text.contains(&project_b.to_string()),
        "unexpected spawn_agent error: {}",
        error_text
    );

    let _ = server.tool_call("kill_agent", json!({ "name": pm_name }));
}

#[test]
fn test_complete_project_blocks_on_running_agent() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    let home = test_home();
    let mut server = McpCliServer::start(home.path(), "bash");
    let suffix = &Uuid::new_v4().to_string()[..8];
    let agent_name = format!("project-agent-{}", suffix);
    let project_name = format!("project-{}", suffix);

    let added = server.tool_call("add_project", json!({ "name": project_name }));
    let project_id = added["project_id"].as_u64().expect("project id");

    server.tool_call(
        "spawn_agent",
        json!({
            "name": agent_name,
            "project_id": project_id,
            "task": "echo running-agent",
            "command": "sleep 30",
        }),
    );

    let resp = server.request(
        "tools/call",
        json!({
            "name": "complete_project",
            "arguments": { "project_id": project_id },
        }),
    );
    let result = resp["result"].clone();
    assert_eq!(
        result["isError"].as_bool(),
        Some(true),
        "complete_project should block while tracked agent runs: {}",
        result
    );
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("still has active agent sessions"),
        "unexpected error: {}",
        result
    );

    let listed = cli_output(home.path(), &["list"]);
    assert!(
        listed.contains(&agent_name),
        "blocked project completion should not tear down the running session: {}",
        listed
    );

    let _ = server.tool_call("kill_agent", json!({ "name": agent_name }));
    let completed_project =
        server.tool_call("complete_project", json!({ "project_id": project_id }));
    assert_eq!(completed_project["status"].as_str(), Some("completed"));
    assert_eq!(
        completed_project["name"].as_str(),
        Some(project_name.as_str())
    );
}

/// Regression test for the Claude Code XML-to-JSON coercion workaround:
/// integer-typed MCP fields (project_id, ea_id, delay_seconds, etc.) must
/// also accept JSON string values. Agents calling via raw MCP JSON-RPC
/// always get integers, but the XML harness can stringify them.
#[test]
fn test_integer_fields_accept_strings() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }
    let home = test_home();
    let mut server = McpCliServer::start(home.path(), "bash");
    let suffix = &Uuid::new_v4().to_string()[..8];
    let agent_name = format!("flex-agent-{}", suffix);
    let project_name = format!("flex-project-{}", suffix);

    let added = server.tool_call("add_project", json!({ "name": project_name }));
    let project_id = added["project_id"].as_u64().expect("project id");

    // Pass project_id as a STRING rather than integer. Pre-fix this errored
    // with `invalid type: string "1", expected usize`.
    let created = server.tool_call(
        "spawn_agent",
        json!({
            "name": agent_name,
            "project_id": project_id.to_string(),
            "task": "echo flex-int-test",
            "command": "sleep 30",
        }),
    );
    assert_eq!(
        created["status"].as_str(),
        Some("running"),
        "spawn_agent should accept string project_id, got {}",
        created
    );
    assert!(
        created.get("task_id").is_none(),
        "raw demo should not acquire autonomous task supervision: {}",
        created
    );

    // schedule_omar_event delay_seconds also accepts strings.
    let scheduled = server.tool_call(
        "schedule_omar_event",
        json!({
            "receiver": agent_name,
            "payload": "hello",
            "delay_seconds": "2",
        }),
    );
    assert!(
        scheduled["id"].is_string(),
        "schedule_omar_event should accept string delay_seconds, got {}",
        scheduled
    );

    // complete_project accepts string project_id too; with a running tracked
    // worker it should type-coerce successfully and then block on lifecycle.
    let resp = server.request(
        "tools/call",
        json!({
            "name": "complete_project",
            "arguments": { "project_id": project_id.to_string() },
        }),
    );
    let result = resp["result"].clone();
    assert_eq!(
        result["isError"].as_bool(),
        Some(true),
        "complete_project should accept string project_id and then lifecycle-block, got {}",
        result
    );
    assert!(
        result["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .contains("still has active agent sessions"),
        "unexpected error: {}",
        result
    );

    let listed = cli_output(home.path(), &["list"]);
    assert!(
        listed.contains(&agent_name),
        "project removal should not kill the running agent: {}",
        listed
    );

    let _ = server.tool_call("kill_agent", json!({ "name": agent_name }));
}

/// Test that `deliver_to_tmux` routes messages to OMAR-agent-scoped session names.
///
/// Session naming (from `ea::ea_prefix` + receiver, or `ea::ea_manager_session`):
///   - OMAR agent 0 worker "recv":  "omar-agent-0-recv"
///   - OMAR agent 1 worker "recv":  "omar-agent-1-recv"
///   - OMAR agent 0 manager ("ea"): "omar-agent-ea-0"
///   - OMAR agent 1 manager ("ea"): "omar-agent-ea-1"
///
/// The test creates one session per OMAR agent, delivers a distinct message to each by
/// replicating the exact tmux send-keys pattern used by `deliver_to_tmux`, then
/// asserts that each session received only its own message (OMAR agent isolation).
#[test]
fn test_deliver_to_tmux_ea_scoped() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    // OMAR-agent-scoped session names: ea_prefix(ea_id, "omar-agent-") + receiver
    //   ea_prefix(0, "omar-agent-") = "omar-agent-0-"
    //   ea_prefix(1, "omar-agent-") = "omar-agent-1-"
    const BASE_PREFIX: &str = "omar-agent-";
    let ea0_session = format!("{}0-deliver-recv", BASE_PREFIX);
    let ea1_session = format!("{}1-deliver-recv", BASE_PREFIX);

    // Pre-cleanup
    let _ = tmux(&["kill-session", "-t", &ea0_session]);
    let _ = tmux(&["kill-session", "-t", &ea1_session]);

    // Create one agent session per OMAR agent
    let r0 = tmux(&["new-session", "-d", "-s", &ea0_session, INPUT_RECEIVER]);
    assert!(
        r0.is_ok(),
        "Failed to create OMAR agent 0 session '{}': {:?}",
        ea0_session,
        r0
    );
    let r1 = tmux(&["new-session", "-d", "-s", &ea1_session, INPUT_RECEIVER]);
    assert!(
        r1.is_ok(),
        "Failed to create OMAR agent 1 session '{}': {:?}",
        ea1_session,
        r1
    );

    wait_for_pane_output(&ea0_session, "RECEIVER_READY");
    wait_for_pane_output(&ea1_session, "RECEIVER_READY");

    // Deliver distinct messages replicating deliver_to_tmux's exact tmux operations:
    //   tmux send-keys -t <target> -l <message>
    //   tmux send-keys -t <target> Enter
    let msg_ea0 = "DELIVER_EA0_ONLY";
    let msg_ea1 = "DELIVER_EA1_ONLY";

    tmux(&["send-keys", "-t", &ea0_session, "-l", msg_ea0]).unwrap();
    tmux(&["send-keys", "-t", &ea0_session, "Enter"]).unwrap();

    tmux(&["send-keys", "-t", &ea1_session, "-l", msg_ea1]).unwrap();
    tmux(&["send-keys", "-t", &ea1_session, "Enter"]).unwrap();

    let out0 = wait_for_pane_output(&ea0_session, msg_ea0);
    let out1 = wait_for_pane_output(&ea1_session, msg_ea1);

    // OMAR agent isolation: messages must not cross OMAR agent boundaries
    assert!(
        !out0.contains(msg_ea1),
        "OMAR agent 0 session must NOT contain OMAR agent 1's message '{}': {}",
        msg_ea1,
        out0
    );
    assert!(
        !out1.contains(msg_ea0),
        "OMAR agent 1 session must NOT contain OMAR agent 0's message '{}': {}",
        msg_ea0,
        out1
    );

    // Verify the OMAR-agent-scoped session name format
    assert!(
        ea0_session.starts_with(&format!("{}0-", BASE_PREFIX)),
        "OMAR agent 0 session '{}' should start with '{}0-'",
        ea0_session,
        BASE_PREFIX
    );
    assert!(
        ea1_session.starts_with(&format!("{}1-", BASE_PREFIX)),
        "OMAR agent 1 session '{}' should start with '{}1-'",
        ea1_session,
        BASE_PREFIX
    );

    // Manager session convention: ea_manager_session(ea_id, base_prefix)
    //   = "{base_prefix}ea-{ea_id}"  (e.g., "omar-agent-ea-0", "omar-agent-ea-1")
    let mgr0 = format!("{}ea-0", BASE_PREFIX);
    let mgr1 = format!("{}ea-1", BASE_PREFIX);
    assert_ne!(
        mgr0, mgr1,
        "Manager sessions must be distinct across OMAR agents"
    );
    assert!(
        mgr0.starts_with(BASE_PREFIX),
        "OMAR agent 0 manager session '{}' must start with '{}'",
        mgr0,
        BASE_PREFIX
    );
    assert!(
        mgr1.starts_with(BASE_PREFIX),
        "OMAR agent 1 manager session '{}' must start with '{}'",
        mgr1,
        BASE_PREFIX
    );

    // Cleanup
    let _ = tmux(&["kill-session", "-t", &ea0_session]);
    let _ = tmux(&["kill-session", "-t", &ea1_session]);
}

/// Test the full OMAR-agent-scoped scheduler event delivery cycle.
///
/// The scheduler's `run_event_loop` calls `deliver_to_tmux(ea_id, receiver, ...)`,
/// which routes the formatted event payload to the session:
///   `ea_prefix(ea_id, base_prefix) + receiver`  (for non-manager receivers)
///
/// This test validates:
///   1. Two OMAR agents can have same-named agents without session conflicts.
///   2. A formatted event payload (as `format_delivery` produces) is delivered
///      correctly to each OMAR-agent-scoped session.
///   3. Events do not leak across OMAR agent boundaries (isolation invariant).
#[test]
fn test_scheduler_event_delivery_cycle_ea_scoped() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    const BASE_PREFIX: &str = "omar-agent-";

    // Both OMAR agents have a same-named agent "sched-recv".
    // ea_prefix(0, BASE_PREFIX) + "sched-recv" = "omar-agent-0-sched-recv"
    // ea_prefix(1, BASE_PREFIX) + "sched-recv" = "omar-agent-1-sched-recv"
    let ea0_session = format!("{}0-sched-recv", BASE_PREFIX);
    let ea1_session = format!("{}1-sched-recv", BASE_PREFIX);

    // Pre-cleanup
    let _ = tmux(&["kill-session", "-t", &ea0_session]);
    let _ = tmux(&["kill-session", "-t", &ea1_session]);

    // Create one session per OMAR agent
    let r0 = tmux(&["new-session", "-d", "-s", &ea0_session, INPUT_RECEIVER]);
    assert!(
        r0.is_ok(),
        "Failed to create OMAR agent 0 session '{}': {:?}",
        ea0_session,
        r0
    );
    let r1 = tmux(&["new-session", "-d", "-s", &ea1_session, INPUT_RECEIVER]);
    assert!(
        r1.is_ok(),
        "Failed to create OMAR agent 1 session '{}': {:?}",
        ea1_session,
        r1
    );

    wait_for_pane_output(&ea0_session, "RECEIVER_READY");
    wait_for_pane_output(&ea1_session, "RECEIVER_READY");

    // Simulate format_delivery output for a single event (as run_event_loop would generate):
    //   "[EVENT at t=<ts>]\nFrom <sender>: <payload>"
    let ts: u64 = 999_000_000_000;
    let payload_ea0 = format!("[EVENT at t={}]\nFrom ea-test: sched-ea0-only", ts);
    let payload_ea1 = format!("[EVENT at t={}]\nFrom ea-test: sched-ea1-only", ts);

    // Deliver to each session via the same tmux send-keys pattern as deliver_to_tmux
    tmux(&["send-keys", "-t", &ea0_session, "-l", &payload_ea0]).unwrap();
    tmux(&["send-keys", "-t", &ea0_session, "Enter"]).unwrap();

    tmux(&["send-keys", "-t", &ea1_session, "-l", &payload_ea1]).unwrap();
    tmux(&["send-keys", "-t", &ea1_session, "Enter"]).unwrap();

    // Wait for each complete event to be consumed, not just for input echo.
    let out0 = wait_for_pane_output(&ea0_session, &payload_ea0);
    let out1 = wait_for_pane_output(&ea1_session, &payload_ea1);

    // OMAR agent isolation: events must not cross OMAR agent boundaries
    assert!(
        !out0.contains("sched-ea1-only"),
        "OMAR agent 0 session must NOT contain OMAR agent 1's event: {}",
        out0
    );
    assert!(
        !out1.contains("sched-ea0-only"),
        "OMAR agent 1 session must NOT contain OMAR agent 0's event: {}",
        out1
    );

    // Verify session names match the OMAR-agent-scoped prefix convention
    assert_eq!(
        ea0_session,
        format!("{}0-sched-recv", BASE_PREFIX),
        "OMAR agent 0 session name must follow ea_prefix(0, ...) + receiver"
    );
    assert_eq!(
        ea1_session,
        format!("{}1-sched-recv", BASE_PREFIX),
        "OMAR agent 1 session name must follow ea_prefix(1, ...) + receiver"
    );

    // Cleanup
    let _ = tmux(&["kill-session", "-t", &ea0_session]);
    let _ = tmux(&["kill-session", "-t", &ea1_session]);
}

/// Verifies the OMAR agent's manager-notes contract end-to-end without relying on an
/// LLM: an OMAR agent persists state by running a shell heredoc command that writes
/// `~/.omar/manager_notes_ea<ID>.md`, and a subsequently spawned OMAR agent session
/// must load those notes verbatim into its startup prompt at
/// `~/.omar/ea/<ID>/ea_prompt_combined.md`. This is the contract documented in
/// `prompts/executive-assistant.md` and matches main's behavior, where there
/// is no MCP write path for notes — only the OMAR agent's own shell.
#[test]
fn test_manager_notes_shell_write_persists_across_ea_restart() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }

    let home = test_home();
    let session_prefix = format!("omar-notes-{}-", Uuid::new_v4());

    // Override default_command so `omar ea start` runs a tame shell
    // instead of invoking a real backend (which isn't installed in CI). The
    // shell stays alive long enough for us to drive it with `tmux send-keys`.
    // Written before the session exists: `up` takes it as the template.
    let template = home.path().join(".omar");
    fs::create_dir_all(&template).expect("template dir");
    let config_path = template.join("config.toml");
    fs::write(
        &config_path,
        format!(
            r#"
[dashboard]
session_prefix = "{session_prefix}"

[agent]
default_command = "exec bash"
"#
        ),
    )
    .expect("write test config.toml");
    bootstrap_cli_home(home.path());
    let omar_dir = omar_dir(home.path());

    // OMAR agent 0's manager session under the test tmux server.
    let manager_session = format!("{session_prefix}ea-0");
    cleanup_session(&manager_session);

    // First "OMAR agent spawn": render the OMAR agent prompt, create a tmux session running
    // bash, attach (no-op without a TTY but harmless). The combined prompt
    // file gets written to disk before the session is created.
    let output = omar_command(home.path())
        .args(["ea", "start", "0"])
        .output()
        .expect("Failed to run omar manager start (1)");
    assert!(
        output.status.success(),
        "first manager start failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    // Confirm the manager session exists and is running bash.
    assert!(
        tmux_has_session(&manager_session),
        "first manager start did not create session {}",
        manager_session,
    );

    // Sanity: the rendered prompt contains the documented heredoc instruction
    // — i.e. the OMAR agent is told to write notes via shell, not via an MCP tool.
    let combined_prompt = omar_dir.join("ea/0/ea_prompt_combined.md");
    let prompt_content = fs::read_to_string(&combined_prompt)
        .expect("ea_prompt_combined.md must exist after first manager start");
    // The combined prompt is written before sed-substitution of {{EA_ID}};
    // for non-claude backends the substitution still happens at backend
    // launch via build_agent_command's sed (claude alone pre-resolves on
    // disk because it loads via --system-prompt-file). The test config uses
    // `exec bash` which falls through to the inline path, so the on-disk
    // prompt keeps the placeholder.
    assert!(
        prompt_content.contains("cat > ~/.omar/manager_notes_ea{{EA_ID}}.md << 'NOTES'"),
        "prompt must instruct the OMAR agent to write notes via shell heredoc; got:\n{}",
        prompt_content,
    );
    // No MCP append-note tool should be advertised — main has no such tool
    // either, and we deleted `append_manager_note` end-to-end.
    assert!(
        !prompt_content.contains("append_manager_note"),
        "prompt must not reference append_manager_note (deleted): {}",
        prompt_content,
    );

    // Drive the bash session with the exact heredoc the prompt teaches. This
    // is the OMAR agent's "write via shell" path; it must land at the correct file.
    let notes_path = omar_dir.join("manager_notes_ea0.md");
    assert!(
        !notes_path.exists(),
        "manager_notes_ea0.md must not exist before first write",
    );

    thread::sleep(Duration::from_millis(1000));

    let heredoc = format!(
        "cat > {} << 'NOTES'\n\
# Manager Notes\n\n\
## Active Tasks\n\
- Project id=1 \"Build REST API\" -> Agent: rest-api (running)\n\n\
## Notes\n\
- User prefers TypeScript\n\
NOTES",
        notes_path.display()
    );

    for line in heredoc.lines() {
        let _ = tmux(&["send-keys", "-t", &manager_session, "-l", "--", line]);
        let _ = tmux(&["send-keys", "-t", &manager_session, "Enter"]);
        thread::sleep(Duration::from_millis(100));
    }

    // Wait for the heredoc body to land. `cat > file` opens (and creates)
    // the target file immediately, before reading stdin — so a bare
    // `path.exists()` check would race ahead of the heredoc and read an
    // empty file. Poll for the actual content marker instead.
    let mut written = String::new();
    let mut wrote = false;
    for _ in 0..200 {
        if let Ok(content) = fs::read_to_string(&notes_path) {
            if content.contains("User prefers TypeScript") {
                written = content;
                wrote = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
    if !wrote {
        if let Ok(content) = fs::read_to_string(&notes_path) {
            println!(
                "--- ON-DISK NOTES CONTENT ---\n{}\n--------------------",
                content
            );
        } else {
            println!("--- ON-DISK NOTES CONTENT: file not found ---");
        }
        if let Ok(pane_content) = tmux(&["capture-pane", "-p", "-t", &manager_session]) {
            println!(
                "--- TMUX PANE CONTENT ---\n{}\n--------------------",
                pane_content
            );
        } else {
            println!("--- TMUX PANE CONTENT: failed to capture ---");
        }
    }
    assert!(
        wrote,
        "OMAR agent never wrote expected content into {} via shell heredoc",
        notes_path.display(),
    );

    assert!(
        written.contains("User prefers TypeScript"),
        "notes body: {}",
        written
    );
    assert!(
        written.contains("Project id=1 \"Build REST API\""),
        "notes body: {}",
        written,
    );

    // Tear down the first OMAR agent session before re-spawning. `omar ea start`
    // will reuse a live session instead of rebuilding the prompt, so we MUST
    // kill it to exercise the second-spawn path.
    cleanup_session(&manager_session);
    assert!(
        !tmux_has_session(&manager_session),
        "first session not killed"
    );

    // Second "OMAR agent spawn": same OMAR agent id, fresh tmux session. The newly built
    // combined prompt must contain the manager notes verbatim under the
    // documented "Manager Notes (from previous session)" header.
    fs::remove_file(&combined_prompt).ok();

    let output = omar_command(home.path())
        .args(["ea", "start", "0"])
        .output()
        .expect("Failed to run omar manager start (2)");
    assert!(
        output.status.success(),
        "second manager start failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );

    let prompt_after = fs::read_to_string(&combined_prompt)
        .expect("ea_prompt_combined.md must exist after second manager start");
    assert!(
        prompt_after.contains("## Manager Notes (from previous session)"),
        "second prompt missing notes section header:\n{}",
        prompt_after,
    );
    // Verbatim load: every non-empty line of the on-disk notes must appear in
    // the rendered prompt with no transformation.
    for line in written.lines().filter(|l| !l.trim().is_empty()) {
        assert!(
            prompt_after.contains(line),
            "second prompt missing notes line {:?}; full prompt:\n{}",
            line,
            prompt_after,
        );
    }

    cleanup_session(&manager_session);
}

/// A run that is never admitted leaves no session of its own behind: not one
/// whose program is missing, nor one the runtime refuses to compile.
#[test]
fn a_run_never_admitted_leaves_no_session() {
    let home = tempfile::tempdir().expect("temp home");
    let omarc = home.path().join("omarc");
    fs::write(&omarc, "#!/bin/sh\necho refused >&2\nexit 1\n").expect("write omarc");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&omarc, fs::Permissions::from_mode(0o755)).expect("chmod omarc");
    }
    let program = home.path().join("Refused.omar");
    fs::write(
        &program,
        "team T[a : Stub] { input i : string }\nmain M { t = T() }\n",
    )
    .expect("write program");
    let missing = home.path().join("Missing.omar");
    for path in [&missing, &program] {
        let mut command = Command::new(omar_bin());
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
        let output = command
            .args(["run", path.to_str().unwrap(), "--fg"])
            .env("HOME", home.path())
            .env("OMARC_BIN", &omarc)
            .output()
            .expect("run omar run");
        assert!(!output.status.success(), "{path:?} was admitted");
        let omar = home.path().join(".omar");
        let left: Vec<_> = ["registry", "sessions"]
            .iter()
            .flat_map(|dir| fs::read_dir(omar.join(dir)).into_iter().flatten().flatten())
            .map(|entry| entry.file_name())
            .filter(|name| name != ".lock")
            .collect();
        assert!(
            left.is_empty(),
            "{path:?} left {left:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
}

/// `omar` with no session environment of its own, as a service would run it.
fn service_omar(home: &Path) -> Command {
    let mut cmd = Command::new(omar_bin());
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("OMAR_") || key == "TMUX" || key == "TMUX_PANE" {
            cmd.env_remove(key);
        }
    }
    cmd.env("HOME", home)
        .current_dir(env!("CARGO_MANIFEST_DIR"));
    cmd
}

/// Stops a named session when the test ends, passing or not.
struct NamedSession<'a>(&'a Path, &'a str);

impl Drop for NamedSession<'_> {
    fn drop(&mut self) {
        let _ = service_omar(self.0)
            .args(["down", "-s", self.1, "--force", "--timeout", "5"])
            .output();
    }
}

fn up_named(home: &Path, name: &str, env: &[(&str, &str)]) -> (Value, String) {
    let output = service_omar(home)
        .args(["up", "-s", name, "--no-ea", "--json"])
        .envs(env.iter().copied())
        .output()
        .expect("run omar up");
    let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
    assert!(
        output.status.success(),
        "omar up failed: {stderr}\n{}",
        runtime_logs(home)
    );
    (
        serde_json::from_slice(&output.stdout).expect("session record"),
        stderr,
    )
}

fn down_named(home: &Path, name: &str) {
    let output = service_omar(home)
        .args(["down", "-s", name])
        .output()
        .expect("run omar down");
    assert!(
        output.status.success(),
        "omar down failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn pid_alive(pid: u64) -> bool {
    Command::new("kill")
        .args(["-0", &pid.to_string()])
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

/// A systemd unit tracks the daemon through `PIDFile=`: `omar up` returns
/// with daemon.pid naming the live daemon, `omar down` removes it, and a
/// stale one (the daemon was SIGKILLed) is reported and overwritten.
#[test]
fn test_daemon_pid_file_tracks_the_daemon_and_reports_an_unclean_exit() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }
    let home = test_home();
    let name = "pidfile";
    let _session = NamedSession(home.path(), name);
    let (record, _) = up_named(home.path(), name, &[]);
    let directory = PathBuf::from(record["directory"].as_str().unwrap());
    let pid_file = directory.join("daemon.pid");
    let pid = record["pid"].as_u64().unwrap();
    assert_eq!(fs::read_to_string(&pid_file).unwrap(), format!("{pid}\n"));
    assert!(pid_alive(pid), "daemon {pid} is not running");

    down_named(home.path(), name);
    assert!(!pid_file.exists(), "omar down left daemon.pid");
    assert!(!directory.join("daemon.running").exists());
    // As a unit's `ExecStop=omar down` needs: the process is gone too.
    assert!(!pid_alive(pid), "daemon {pid} outlived omar down");

    // As a SIGKILLed daemon leaves it.
    fs::write(&pid_file, "999999\n").unwrap();
    let (record, stderr) = up_named(home.path(), name, &[]);
    let pid = record["pid"].as_u64().unwrap();
    assert_eq!(fs::read_to_string(&pid_file).unwrap(), format!("{pid}\n"));
    assert!(
        stderr.contains("Warning: previous daemon exited uncleanly (pid 999999); see "),
        "omar up did not report it: {stderr}"
    );
    let reports: Vec<_> = fs::read_dir(directory.join("logs"))
        .unwrap()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("crash-") && name.ends_with("-999999-unclean.txt"))
        .collect();
    assert_eq!(reports.len(), 1, "crash reports: {reports:?}");
    down_named(home.path(), name);
}

/// Under a `Type=notify` unit the daemon, not `omar up`, reports READY with
/// its own PID as MAINPID, and STOPPING when it shuts down.
#[test]
fn test_daemon_notifies_systemd_readiness_and_main_pid() {
    if !tmux_available() {
        eprintln!("Skipping test: tmux not available");
        return;
    }
    let home = test_home();
    let name = "notify";
    let _session = NamedSession(home.path(), name);
    let socket_path = home.path().join("notify.sock");
    let socket = std::os::unix::net::UnixDatagram::bind(&socket_path).unwrap();
    socket
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let receive = || {
        let mut buffer = [0u8; 512];
        let len = socket.recv(&mut buffer).expect("sd_notify datagram");
        String::from_utf8_lossy(&buffer[..len]).into_owned()
    };
    let (record, _) = up_named(
        home.path(),
        name,
        &[("NOTIFY_SOCKET", socket_path.to_str().unwrap())],
    );
    let pid = record["pid"].as_u64().unwrap();
    assert_eq!(receive(), format!("READY=1\nMAINPID={pid}"));
    down_named(home.path(), name);
    assert_eq!(receive(), "STOPPING=1");
}
