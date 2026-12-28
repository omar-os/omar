//! Pi's native TUI and extension API, with a private per-pane delivery socket;
//! a workflow agent runs Pi in its RPC mode under OMAR's protocol runner
//! instead (`backend::pi::driver`).

pub(crate) mod driver;
pub(crate) mod events;
use std::io::{BufRead, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use super::{connection, managed, Connection, Login};
use super::{Backend, Kind, Launch, NotReady, PaneSetup, Readiness, Target, WRITE_TIMEOUT};
use crate::manager::{
    managed_agent_command, materialize_mcp_context_file, mcp_ea_dir, omar_server_exe,
    shell_single_quote, short_protocol_dir, write_private_file,
};
use anyhow::{Context, Result};

pub struct Pi;

impl Backend for Pi {
    fn kind(&self) -> Kind {
        Kind::Pi
    }
    fn aliases(&self) -> &'static [&'static str] {
        &["pi"]
    }
    fn executables(&self) -> &'static [&'static str] {
        &["pi"]
    }
    /// CI pins and tests these; `max` is tests/ci/backend_versions.json's newest
    /// compatible (`version::tests::ci_pins_stay_in_each_backends_tested_range`).
    fn tested(&self) -> Option<super::version::Tested> {
        Some(super::version::Tested {
            min: "0.85.1",
            max: "1.10.0",
        })
    }
    fn default_command(&self) -> &'static str {
        "pi"
    }
    /// Pi has no status command, so this lists the providers in its own
    /// store (names only), then the keys most people sign in with. The one
    /// place OMAR opens a credential file.
    fn connection(&self, _program: &str) -> Connection {
        let store = match agent_dir() {
            Some(dir) => std::fs::read_to_string(dir.join("auth.json")),
            None => Err(std::io::ErrorKind::NotFound.into()),
        };
        store_connection(store, connection::env_credential(connection::PROVIDER_KEYS))
    }
    fn install_command(&self) -> Option<&'static str> {
        Some("npm install -g @earendil-works/pi-coding-agent")
    }
    /// Pi signs in only from inside its TUI.
    fn login(&self, _headless: bool) -> Option<Login> {
        Some(Login {
            args: &[],
            note: Some("In pi, type /login and pick a provider, then /quit."),
        })
    }
    fn credential_vars(&self) -> &'static [&'static str] {
        connection::PROVIDER_KEYS
    }
    fn logout(&self) -> Option<Login> {
        Some(Login {
            args: &[],
            note: Some("In pi, type /logout and pick the provider, then /quit."),
        })
    }
    /// Its default model, through whichever provider that needs: a stored
    /// key can be rejected, or not reach that model.
    fn sign_in_check(&self, _program: &str) -> Option<Vec<&'static str>> {
        Some(vec![
            "-p",
            "--no-session",
            "--no-tools",
            connection::CHECK_PROMPT,
        ])
    }
    fn readiness(&self, _command: &str) -> Readiness {
        Readiness::Channel
    }
    /// `--model`, which also takes `provider/model`.
    fn model_flag(&self, model: &str) -> Option<String> {
        Some(format!(
            "--model {}",
            crate::manager::shell_single_quote(model)
        ))
    }
    /// A workflow agent, which nobody types into, runs under OMAR's protocol
    /// runner in Pi's RPC mode; everyone else gets the terminal UI.
    fn launch_command(&self, launch: &Launch<'_>) -> String {
        let protocol = super::protocol_agents(Kind::Pi, launch.context);
        let line = if protocol {
            launch_command(launch, false).and_then(|line| {
                managed_agent_command("pi", &line, launch.prompt_file, launch.context, None)
            })
        } else {
            launch_command(launch, true)
        };
        line.unwrap_or_else(|error| {
            format!(
                "printf '%s\\n' {} >&2; exit 1",
                shell_single_quote(&format!("OMAR Pi launch failed: {error:#}"))
            )
        })
    }
    fn prepare_pane(&self, _session: &str, command: &str) -> Result<PaneSetup> {
        if managed::managed_launch_socket(command).is_some() {
            return Ok(PaneSetup {
                command: command.to_string(),
                ..PaneSetup::default()
            });
        }
        let mut setup = PaneSetup::interactive(command);
        setup.stamp = launch_socket(command).map(|path| format!("pi:{}", path.display()));
        Ok(setup)
    }
    fn discover_and_deliver(&self, target: &Target<'_>, text: &str) -> Result<()> {
        let socket = target
            .stamp
            .and_then(|stamp| stamp.strip_prefix("pi:"))
            .filter(|s| !s.is_empty())
            .ok_or(NotReady("Pi extension has no delivery socket"))?;
        if !std::path::Path::new(socket).exists() {
            return Err(NotReady("Pi OMAR tools are not ready").into());
        }
        let reply = request(socket, serde_json::json!({"text": text}))
            .with_context(|| super::delivery_failed(target, "Pi extension"))?;
        anyhow::ensure!(reply["accepted"] == true, "Pi rejected delivery: {reply}");
        Ok(())
    }
    /// The extension's `ctx.abort()`, which Pi's own Esc calls.
    fn discover_and_interrupt(
        &self,
        target: &Target<'_>,
        _screen: &str,
    ) -> Result<super::Interrupt> {
        let Some(socket) = target.stamp.and_then(|stamp| stamp.strip_prefix("pi:")) else {
            return Ok(super::Interrupt::Unsupported);
        };
        let reply = request(socket, serde_json::json!({"abort": true}))
            .with_context(|| format!("interrupt {} via Pi extension", target.name))?;
        match reply["stopped"].as_bool() {
            Some(true) => Ok(super::Interrupt::Stopped),
            Some(false) => Ok(super::Interrupt::Idle),
            // An extension from before interrupts reads `abort` as a message.
            None => anyhow::bail!("Pi did not interrupt: {reply}"),
        }
    }
    /// The session file, which `--session` reopens; with none (a
    /// `--no-session` launch), the in-memory id it was opened with.
    /// Under the protocol runner, the one the runner read from Pi's state.
    fn conversation_id(&self, target: &Target<'_>) -> Option<String> {
        if let Some(stamp) = target.stamp.filter(|s| managed::from_stamp(s).is_some()) {
            return managed::conversation_id(stamp);
        }
        let socket = target.stamp?.strip_prefix("pi:")?;
        reported_conversation(&request(socket, serde_json::json!({"session": true})).ok()?)
    }
    /// An attempt's launch is `--no-session --session-id <native_session>`:
    /// an in-memory conversation with that id that reads nothing from disk.
    /// Pi before 0.80.3 ignores the id under `--no-session` and reports
    /// another, so the check fails closed.
    fn fresh_conversation(&self) -> bool {
        true
    }
}

fn reported_conversation(reply: &serde_json::Value) -> Option<String> {
    [&reply["session"], &reply["id"]]
        .into_iter()
        .find_map(|value| value.as_str().filter(|s| !s.is_empty()))
        .map(str::to_owned)
}

fn request(socket: &str, body: serde_json::Value) -> Result<serde_json::Value> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(WRITE_TIMEOUT))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    writeln!(stream, "{body}")?;
    let mut reply = String::new();
    std::io::BufReader::new(stream).read_line(&mut reply)?;
    Ok(serde_json::from_str(&reply)?)
}

fn launch_socket(command: &str) -> Option<PathBuf> {
    super::managed::unquote_single(command.split_once("OMAR_PI_SOCKET=")?.1).map(PathBuf::from)
}

/// Pi's line with OMAR's extension. In a terminal UI, the extension takes
/// OMAR's events over `delivery` (OMAR_PI_SOCKET); under the protocol runner,
/// which delivers them as prompts, it only provides OMAR's tools.
fn launch_command(launch: &Launch<'_>, delivery: bool) -> Result<String> {
    let context = launch.context;
    let dir = mcp_ea_dir(context)
        .context("Pi extension directory")?
        .join("pi-extension");
    for (name, body) in [
        ("index.js", include_str!("index.js")),
        ("omar-mcp.js", include_str!("omar-mcp.js")),
        ("delivery.js", include_str!("delivery.js")),
        ("package.json", include_str!("package.json")),
    ] {
        write_private_file(&dir.join(name), body.as_bytes())?;
    }
    let context_file = materialize_mcp_context_file(context).context("Pi MCP context")?;
    let socket = match delivery {
        true => format!(
            "OMAR_PI_SOCKET={} ",
            shell_single_quote(&short_protocol_dir()?.join("pi.sock").display().to_string())
        ),
        false => String::new(),
    };
    let binary = omar_server_exe().context("OMAR executable")?;
    let (_, end) = super::executable(launch.base_command).context("Pi executable")?;
    let words = shlex::split(launch.base_command).unwrap_or_default();
    let opens_a_session = |word: &String| {
        matches!(
            word.as_str(),
            "--session" | "--resume" | "-r" | "--continue" | "-c"
        ) || word.starts_with("--session=")
    };
    let attempt = context.topology.as_ref().and_then(|t| t.attempt.as_ref());
    // An attempt's conversation is new and in memory, whatever the operator
    // keeps: nothing on its line may name another.
    if let Some(word) = attempt.and_then(|_| {
        words.iter().find(|word| {
            opens_a_session(word) || *word == "--fork" || word.starts_with("--session-id")
        })
    }) {
        anyhow::bail!("an agent that resets its conversation (per lifetime) has a command that must not pass {word}");
    }
    let mut command = format!(
        "{} --approve{}{}",
        &launch.base_command[..end],
        match attempt {
            Some(attempt) => format!(
                " --no-session --session-id {}",
                shell_single_quote(&attempt.native_session)
            ),
            None if super::ephemeral_worker(context) => " --no-session".to_string(),
            None => String::new(),
        },
        &launch.base_command[end..]
    );
    if attempt.is_none() && !words.iter().any(opens_a_session) {
        if let Some(path) =
            super::saved_conversation(context, "pi").filter(|p| std::path::Path::new(p).is_file())
        {
            command.push_str(&format!(" --session {}", shell_single_quote(&path)));
        }
    }
    Ok(format!(
        "OMAR_BINARY={} OMAR_DIR={} OMAR_EA_ID={} OMAR_MCP_CONTEXT_FILE={} {socket}{} -e {} --system-prompt \"{}\"",
        shell_single_quote(&binary.display().to_string()), shell_single_quote(&context.omar_dir.display().to_string()), context.ea_id,
        shell_single_quote(&context_file.display().to_string()), command,
        shell_single_quote(&dir.join("index.js").display().to_string()), launch.shell_expr
    ))
}

/// Pi's sign-in from its store and any provider key. Only a missing store or
/// one that parses can say signed out; anything else is unknown.
fn store_connection(store: std::io::Result<String>, env: Option<String>) -> Connection {
    let stored = match store {
        Ok(text) => stored_providers(&text).ok_or("pi's auth.json is not a store OMAR can read"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(_) => Err("cannot read pi's auth.json"),
    };
    match (stored, env) {
        (Ok(names), _) if !names.is_empty() => Connection::connected(names.join(", ")),
        (_, Some(name)) => Connection::connected(name),
        (Ok(_), None) => Connection::SignedOut,
        (Err(reason), None) => Connection::unknown(reason),
    }
}

/// Where pi keeps its `auth.json`.
pub(crate) fn agent_dir() -> Option<PathBuf> {
    std::env::var_os("PI_CODING_AGENT_DIR")
        .map(PathBuf::from)
        .or_else(|| dirs::home_dir().map(|home| home.join(".pi").join("agent")))
}

/// `auth.json` maps each provider signed in through `/login` to its credential.
/// Only the names are kept; each credential is skipped as it is parsed.
fn stored_providers(text: &str) -> Option<Vec<String>> {
    serde_json::from_str::<std::collections::BTreeMap<String, serde::de::IgnoredAny>>(text)
        .ok()
        .map(|providers| providers.into_keys().collect())
}

#[cfg(test)]
mod tests {
    #[test]
    fn stored_providers_are_the_keys_of_auth_json() {
        use super::stored_providers;
        assert_eq!(
            stored_providers(r#"{"anthropic":{"type":"oauth"},"openai":{"type":"api_key"}}"#)
                .unwrap(),
            ["anthropic", "openai"]
        );
        assert_eq!(stored_providers("{}"), Some(vec![]));
        assert_eq!(stored_providers("not json"), None);
    }

    #[test]
    fn only_a_missing_or_empty_store_says_signed_out() {
        use super::{store_connection, Connection};
        use std::io::{Error, ErrorKind};
        let missing = || Err(Error::from(ErrorKind::NotFound));
        assert_eq!(store_connection(missing(), None), Connection::SignedOut);
        assert_eq!(
            store_connection(Ok("{}".into()), None),
            Connection::SignedOut
        );
        assert_eq!(
            store_connection(Ok(r#"{"openai":{}}"#.into()), None),
            Connection::connected("openai")
        );
        // Unreadable or corrupt: nobody knows, unless a key settles it.
        assert!(matches!(
            store_connection(Ok("{corrupt".into()), None),
            Connection::Unknown { .. }
        ));
        assert!(matches!(
            store_connection(Err(Error::from(ErrorKind::PermissionDenied)), None),
            Connection::Unknown { .. }
        ));
        assert_eq!(
            store_connection(Ok("{corrupt".into()), Some("OPENAI_API_KEY".into())),
            Connection::connected("OPENAI_API_KEY")
        );
    }

    use super::*;
    #[test]
    fn pi_launch_materializes_scoped_bridge_and_resumes_only_saved_chat() {
        // The terminal-UI fallback's launch.
        let _tui = crate::backend::TuiForTest::new();
        // A worker's launch line reads OMAR_PERSIST_WORKER_SESSIONS, which
        // another test sets under this lock.
        let _lock = crate::test_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let prompt = dir.path().join("prompt.md");
        std::fs::write(&prompt, "hello").unwrap();
        let mut context = crate::manager::tests::test_mcp_context(dir.path());
        context.serve = Some(crate::manager::ServeMcpContext {
            endpoint: "localhost:1".into(),
            token: "test".into(),
            main: false,
        });
        let session = dir.path().join("saved chat.jsonl");
        std::fs::write(&session, "{}").unwrap();
        super::super::remember_conversation(&context, "pi", session.to_str().unwrap()).unwrap();
        let command = crate::manager::build_agent_command(
            "env FOO=bar '/opt/Pi Agent/pi' --model test",
            &prompt,
            &[],
            &context,
        );
        assert!(
            command.contains("'/opt/Pi Agent/pi' --approve --model test"),
            "{command}"
        );
        assert!(command.contains(&format!(
            "--session {}",
            shell_single_quote(session.to_str().unwrap())
        )));
        let setup = Pi.prepare_pane("test", &command).unwrap();
        assert!(setup.stamp.unwrap().starts_with("pi:/tmp/omar-protocol-"));
        assert!(dir
            .path()
            .join("mcp/ea-0/pi-extension/delivery.js")
            .is_file());
        assert_eq!(Pi.readiness(&command), Readiness::Channel);
        context.agent_name = Some("worker".into());
        let worker = crate::manager::build_agent_command("pi", &prompt, &[], &context);
        assert!(!worker.contains("--session"));
        assert!(worker.contains("pi --approve --no-session"), "{worker}");
        assert!(!command.contains("--no-session"));
        assert_ne!(launch_socket(&command), launch_socket(&worker));
        context.agent_name = None;
        std::fs::remove_file(session).unwrap();
        assert!(
            !crate::manager::build_agent_command("pi", &prompt, &[], &context)
                .contains("--session")
        );
    }
    /// The command a protocol-runner launch line hands the runner.
    fn runner_command(line: &str) -> crate::backend::runner::Config {
        let config = line.rsplit_once("--config-file ").expect(line).1;
        let config = managed::unquote_single(config).unwrap();
        serde_json::from_slice(&std::fs::read(config).unwrap()).unwrap()
    }

    /// An attempt's worker opens an in-memory conversation with the id its
    /// attempt names, even where workers keep their sessions, and its line
    /// may name no other. It runs under the protocol runner, in Pi's RPC
    /// mode, unless OMAR_TUI_WORKFLOW_AGENTS keeps Pi in its TUI.
    #[test]
    fn an_attempt_opens_the_conversation_it_names_and_no_other() {
        let _lock = crate::test_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let prompt = dir.path().join("prompt.md");
        std::fs::write(&prompt, "hello").unwrap();
        let mut context = crate::manager::tests::test_mcp_context(dir.path());
        context.topology = Some(crate::manager::TopologyMcpContext {
            run: None,
            team: "Scoped".into(),
            agent: "t.coder".into(),
            endpoint: "localhost:1".into(),
            token: "t".into(),
            effect_schemas: Default::default(),
            attempt: Some(crate::manager::TopologyAttempt {
                id: "attempt".into(),
                key: "key".into(),
                native_session: "11111111-1111-4111-8111-111111111111".into(),
            }),
        });
        let pinned =
            "pi --approve --no-session --session-id '11111111-1111-4111-8111-111111111111' --model m";
        std::env::set_var("OMAR_PERSIST_WORKER_SESSIONS", "1");
        let line = crate::manager::build_agent_command("pi --model m", &prompt, &[], &context);
        std::env::set_var("OMAR_TUI_WORKFLOW_AGENTS", "claude, pi");
        let tui = crate::manager::build_agent_command("pi --model m", &prompt, &[], &context);
        std::env::remove_var("OMAR_TUI_WORKFLOW_AGENTS");
        std::env::remove_var("OMAR_PERSIST_WORKER_SESSIONS");

        assert!(line.contains("backend-runner --backend pi"), "{line}");
        let socket = managed::managed_launch_socket(&line).expect("a runner socket");
        assert_eq!(Pi.readiness(&line), Readiness::Channel);
        let config = runner_command(&line);
        assert_eq!((config.backend.as_str(), &config.socket), ("pi", &socket));
        let command = &config.command;
        assert!(command.contains(pinned), "{command}");
        assert!(!command.contains("--session "), "{command}");
        // OMAR's extension provides the tools; the runner, not the
        // extension, takes OMAR's events. RPC mode is the runner's to add.
        assert!(command.contains("pi-extension/index.js"), "{command}");
        assert!(!command.contains("OMAR_PI_SOCKET") && !command.contains("--mode "));
        assert_eq!(Pi.prepare_pane("t", &line).unwrap().stamp, None);
        // OMAR reads the conversation back from the runner.
        let stamp = managed::stamp(&line).unwrap();
        let target = Target {
            name: "t",
            pane_pid: std::process::id(),
            stamp: Some(&stamp),
        };
        assert_eq!(Pi.conversation_id(&target), None);
        std::fs::write(crate::backend::runner::session_file(&socket), "abc").unwrap();
        assert_eq!(Pi.conversation_id(&target).as_deref(), Some("abc"));
        let _ = std::fs::remove_dir_all(socket.parent().unwrap());

        // The fallback: the same line, in the TUI, with the delivery socket.
        assert!(!tui.contains("backend-runner"), "{tui}");
        assert!(
            tui.contains(pinned) && tui.contains("OMAR_PI_SOCKET="),
            "{tui}"
        );
        assert!(Pi
            .prepare_pane("t", &tui)
            .unwrap()
            .stamp
            .unwrap()
            .starts_with("pi:"));

        for flag in [
            "-c",
            "--continue",
            "--session x",
            "--session=x",
            "-r",
            "--fork x",
            "--session-id y",
        ] {
            let line =
                crate::manager::build_agent_command(&format!("pi {flag}"), &prompt, &[], &context);
            assert!(line.starts_with("printf "), "{flag}: {line}");
            assert!(line.contains("must not pass"), "{flag}: {line}");
        }
        assert!(Pi.fresh_conversation());
    }

    /// The file `--session` reopens wins; a conversation with none is known
    /// by its id.
    #[test]
    fn a_conversation_is_its_file_or_else_its_id() {
        use serde_json::json;
        assert_eq!(
            reported_conversation(&json!({"session": null, "id": "x"})),
            Some("x".into())
        );
        assert_eq!(
            reported_conversation(&json!({"session": "/f.jsonl", "id": "x"})),
            Some("/f.jsonl".into())
        );
        assert_eq!(
            reported_conversation(&json!({"session": "", "id": "x"})),
            Some("x".into())
        );
        assert_eq!(reported_conversation(&json!({})), None);
        assert_eq!(reported_conversation(&json!({"id": ""})), None);
    }

    #[test]
    fn missing_pi_extension_is_retryable_without_terminal_input() {
        let target = Target {
            name: "pi-test",
            pane_pid: 0,
            stamp: Some("pi:/nonexistent/omar.sock"),
        };
        assert!(Pi.deliver(&target, "hello").unwrap_err().is::<NotReady>());
    }
    #[test]
    fn pi_detection_only_classifies_executable_position() {
        for command in [
            "pi",
            "'/opt/Pi Agent/pi'",
            "env FOO=pi pi",
            "exec pi",
            "X=pi command pi",
        ] {
            assert_eq!(
                super::super::detect(command).map(Backend::kind),
                Some(Kind::Pi),
                "{command}"
            );
        }
        for command in [
            "echo pi",
            "cat '/opt/Pi Agent/pi'",
            "env FOO=pi bash -c pi",
            "echo hi; pi",
            "echo hi | pi",
            "env -u pi echo hi",
        ] {
            assert!(super::super::detect(command).is_none(), "{command}");
        }
    }
}
