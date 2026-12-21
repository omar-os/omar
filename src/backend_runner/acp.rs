//! The Agent Client Protocol, JSON-RPC over stdio: Cursor (`cursor-agent
//! acp`) and Antigravity (`agy acp`). One session, a `session/prompt` per
//! turn, `session/cancel` to stop it, `session/request_permission` asked of
//! the host.
//!
//! Neither agent takes a message into a running turn: a second
//! `session/prompt` cancels the first (verified on cursor-agent 2026.12.15
//! and agy 1.6.1), so an operator's message waits for the next turn.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};

use super::{Config, Driver, Engine, Sessions};
use crate::manager::McpLaunchContext;

pub(crate) struct Acp {
    engine: Engine,
    session: String,
    mapper: super::acp_events::Mapper,
    /// The agent's name, for the pane and errors.
    name: &'static str,
    /// Whether a permission request goes to Mission Control: for agents an
    /// operator chats with. A workflow agent's is cancelled (unless its
    /// launch allows every tool, as `--yolo`/`--force` or
    /// `--dangerously-skip-permissions` say).
    host_approvals: bool,
}

/// The flags that let an agent run every tool unasked.
pub(crate) fn allows_everything(command: &str) -> bool {
    command.split_whitespace().any(|word| {
        matches!(
            word,
            "--yolo" | "--force" | "-f" | "--dangerously-skip-permissions"
        )
    })
}

/// The runner's whole command. Cursor's ACP server refuses a new session in
/// a workspace it was never told to trust ("Workspace Trust Required"), so
/// a line that allows nothing on its own gets `--trust`.
pub(crate) fn launch_line(backend: &str, command: &str) -> String {
    let trusts = allows_everything(command) || command.split_whitespace().any(|w| w == "--trust");
    if backend == "cursor" && !trusts {
        format!("{command} --trust acp")
    } else {
        format!("{command} acp")
    }
}

impl Acp {
    pub(crate) async fn start(
        config: &Config,
        context: &McpLaunchContext,
        sessions: &Sessions<'_>,
    ) -> Result<Self> {
        let name = if config.backend == "agy" {
            "Antigravity"
        } else {
            "Cursor"
        };
        let mut engine = Engine::start(
            &launch_line(&config.backend, &config.command),
            config,
            context,
        )?;
        let session = tokio::time::timeout(std::time::Duration::from_secs(45), async {
            engine.rpc("initialize", json!({"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},"clientInfo":{"name":"omar","version":env!("CARGO_PKG_VERSION")}})).await?;
            // Cursor signs in with its own login; Antigravity rejects that
            // method and needs no call.
            if config.backend == "cursor" {
                engine.rpc("authenticate", json!({"methodId":"cursor_login"})).await?;
            }
            let previous = sessions.current().await;
            let mut params = json!({"cwd":std::env::current_dir()?,"mcpServers":[{"name":"omar","command":std::env::current_exe()?,"args":["mcp-server","--context-file",config.context_file],"env":[]}]});
            let mut method = if let Some(session) = previous { params["sessionId"] = session.into(); "session/load" } else { "session/new" };
            let result = match engine.rpc(method, params.clone()).await {
                Ok(result) => result,
                Err(error) if method == "session/load" => {
                    eprintln!("Could not resume {name} session: {error:#}; restoring saved chat context.");
                    method = "session/new";
                    params.as_object_mut().unwrap().remove("sessionId");
                    engine.rpc(method, params.clone()).await?
                }
                Err(error) => return Err(error),
            };
            let session = if method == "session/load" { params["sessionId"].as_str() } else { result["sessionId"].as_str() }.context("ACP omitted sessionId")?.to_owned();
            sessions.record(&session).await?;
            Ok::<_, anyhow::Error>(session)
        }).await.context("ACP startup timed out")??;
        Ok(Self {
            mapper: super::acp_events::Mapper::new(&session),
            engine,
            session,
            name,
            host_approvals: context.topology.is_none(),
        })
    }

    /// Answer a permission request with the option of `kind` (`allow_once`
    /// or `reject_once`), or cancelled when it offers none.
    async fn answer(&mut self, id: &Value, options: &Value, kind: &str) -> Result<()> {
        let chosen = options
            .as_array()
            .and_then(|options| options.iter().find(|o| o["kind"] == kind))
            .and_then(|o| o["optionId"].as_str());
        let outcome = match chosen {
            Some(option) => json!({"outcome":"selected","optionId":option}),
            None => json!({"outcome":"cancelled"}),
        };
        self.engine
            .write(json!({"jsonrpc":"2.0","id":id,"result":{"outcome":outcome}}))
            .await
    }
}

impl Driver for Acp {
    async fn turn(
        &mut self,
        prompt: &str,
        _sessions: &Sessions<'_>,
        mut trace: Option<&mut crate::trace::ProviderTurn>,
        io: &mut super::TurnIo,
    ) -> Result<()> {
        use crate::agent_events::Event;
        self.engine.next_id += 1;
        let request = self.engine.next_id;
        self.engine
            .write(json!({"jsonrpc":"2.0","id":request,"method":"session/prompt","params":{"sessionId":self.session,"prompt":[{"type":"text","text":prompt}]}}))
            .await?;
        let mut interrupted = false;
        // Permission requests waiting for the operator: approval id → the
        // request's id and options.
        let mut asked: std::collections::HashMap<String, (Value, Value)> = Default::default();
        loop {
            let message = tokio::select! {
                message = self.engine.next() => message.with_context(|| format!("{} exited mid-turn", self.name))?,
                control = io.control() => {
                    match control {
                        // Not offered (`steers` is false): a steer never comes.
                        super::Control::Steer { .. } => {}
                        super::Control::Interrupt => {
                            interrupted = true;
                            for (id, (request, _)) in asked.drain() {
                                self.engine.write(json!({"jsonrpc":"2.0","id":request,"result":{"outcome":{"outcome":"cancelled"}}})).await?;
                                io.emit(Event::ApprovalResolution { id, decision: "deny".into(), by: "cancelled".into() });
                            }
                            self.engine
                                .write(json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":self.session}}))
                                .await?;
                        }
                        super::Control::Approve { id, allow } => {
                            if let Some((request, options)) = asked.remove(&id) {
                                self.answer(&request, &options, if allow { "allow_once" } else { "reject_once" }).await?;
                                io.emit(Event::ApprovalResolution {
                                    id,
                                    decision: if allow { "allow" } else { "deny" }.into(),
                                    by: "operator".into(),
                                });
                            }
                        }
                    }
                    continue;
                }
            };
            let mapped = self.mapper.map(&message);
            if message["id"] == request && message.get("method").is_none() {
                io.emit_all(mapped);
                for (id, _) in asked.drain() {
                    io.emit(Event::ApprovalResolution {
                        id,
                        decision: "deny".into(),
                        by: "cancelled".into(),
                    });
                }
                if let Some(error) = message.get("error") {
                    bail!("{} refused the turn: {error}", self.name);
                }
                if interrupted {
                    println!("\n[interrupted]");
                    io.emit(Event::status("idle", Some("interrupted".into())));
                    return Ok(());
                }
                anyhow::ensure!(
                    message["result"]["stopReason"] != "cancelled",
                    "{} cancelled the turn; message remains pending",
                    self.name
                );
                return Ok(());
            }
            match message["method"].as_str() {
                Some("session/update") => {
                    let update = &message["params"]["update"];
                    if matches!(
                        update["sessionUpdate"].as_str(),
                        Some("tool_call" | "tool_call_update")
                    ) {
                        if let Some(turn) = trace.as_deref_mut() {
                            turn.tool(
                                &update["toolCallId"],
                                update["kind"].as_str().unwrap_or("tool"),
                                update["status"].as_str().unwrap_or("pending"),
                            );
                        }
                    }
                    if update["sessionUpdate"] == "agent_message_chunk" {
                        if let Some(text) = update["content"]["text"].as_str() {
                            print!("{text}");
                            std::io::Write::flush(&mut std::io::stdout())?;
                        }
                    }
                    io.emit_all(mapped);
                }
                Some("session/request_permission") => {
                    let options = message["params"]["options"].clone();
                    let id = super::codex_events::request_id(&message["id"]);
                    io.emit_all(mapped);
                    if self.engine.allow_permissions {
                        self.answer(&message["id"], &options, "allow_once").await?;
                        io.emit(Event::ApprovalResolution {
                            id,
                            decision: "allow".into(),
                            by: "policy".into(),
                        });
                    } else if self.host_approvals && !interrupted {
                        println!(
                            "\n? {} asks for permission; answer it in Mission Control",
                            self.name
                        );
                        asked.insert(id, (message["id"].clone(), options));
                    } else {
                        eprintln!("Permission requested; use an explicitly authorized --yolo/--force launch to allow unattended tools.");
                        self.engine
                            .write(json!({"jsonrpc":"2.0","id":message["id"],"result":{"outcome":{"outcome":"cancelled"}}}))
                            .await?;
                        io.emit(Event::ApprovalResolution {
                            id,
                            decision: "deny".into(),
                            by: "policy".into(),
                        });
                    }
                }
                Some(_) if message.get("id").is_some() => {
                    self.engine
                        .write(json!({"jsonrpc":"2.0","id":message["id"],"error":{"code":-32601,"message":"Unsupported client method"}}))
                        .await?;
                }
                _ => io.emit_all(mapped),
            }
        }
    }
    async fn exited(&mut self) -> Result<std::process::ExitStatus> {
        Ok(self.engine.child.wait().await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manager::shell_single_quote;

    #[test]
    fn cursor_is_told_to_trust_its_workspace_unless_its_line_does() {
        assert_eq!(
            launch_line("cursor", "cursor-agent"),
            "cursor-agent --trust acp"
        );
        assert_eq!(
            launch_line("cursor", "cursor-agent --yolo"),
            "cursor-agent --yolo acp"
        );
        assert_eq!(
            launch_line("agy", "agy --dangerously-skip-permissions"),
            "agy --dangerously-skip-permissions acp"
        );
        assert!(allows_everything("agy --dangerously-skip-permissions"));
        assert!(!allows_everything("cursor-agent --trust"));
    }

    /// An operator's allow answers with the request's allow option, an
    /// interrupt is `session/cancel`, and the cancelled turn ends cleanly.
    #[tokio::test]
    async fn approval_and_interrupt_use_the_protocol() {
        use crate::agent_events::Event;
        let dir = tempfile::tempdir().unwrap();
        let log = shell_single_quote(&dir.path().join("log").to_string_lossy());
        let script = format!(
            r#"read l; echo "$l" >> {log}
echo '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"s","update":{{"sessionUpdate":"tool_call","toolCallId":"t","title":"Terminal","kind":"execute","status":"in_progress","rawInput":{{"command":"rm x"}}}}}}}}'
echo '{{"jsonrpc":"2.0","id":0,"method":"session/request_permission","params":{{"sessionId":"s","toolCall":{{"toolCallId":"t","title":"rm x"}},"options":[{{"optionId":"yes","kind":"allow_once"}},{{"optionId":"no","kind":"reject_once"}}]}}}}'
read l; echo "$l" >> {log}
read l; echo "$l" >> {log}
echo '{{"jsonrpc":"2.0","id":1,"result":{{"stopReason":"cancelled"}}}}'
cat >/dev/null
"#
        );
        std::fs::write(dir.path().join("acp.sh"), script).unwrap();
        let context: McpLaunchContext = serde_json::from_value(json!({
            "omar_dir": dir.path(), "ea_id": 0, "session_prefix": "test",
            "default_command": "", "default_workdir": dir.path(), "health_idle_warning": 0
        }))
        .unwrap();
        let config = Config {
            backend: "cursor".into(),
            command: format!(
                "sh {}",
                shell_single_quote(&dir.path().join("acp.sh").to_string_lossy())
            ),
            context_file: dir.path().join("context"),
            prompt_file: dir.path().join("prompt"),
            socket: dir.path().join("socket"),
            initial_session: None,
            events: None,
        };
        let queue = super::super::Queue {
            path: dir.path().join("inbox"),
            state: tokio::sync::Mutex::new(Default::default()),
            changed: tokio::sync::Notify::new(),
        };
        let sessions = Sessions {
            queue: &queue,
            context: &context,
            backend: "cursor",
            file: dir.path().join("session"),
        };
        let mut acp = Acp {
            engine: Engine::start(&config.command, &config, &context).unwrap(),
            session: "s".into(),
            mapper: super::super::acp_events::Mapper::new("s"),
            name: "Cursor",
            host_approvals: true,
        };
        let (mut io, controls, _events) = super::super::TurnIo::test();
        let pause = || tokio::time::sleep(std::time::Duration::from_millis(300));
        let (result, ()) = tokio::join!(acp.turn("go", &sessions, None, &mut io), async {
            pause().await;
            controls
                .send(super::super::Control::Approve {
                    id: "0".into(),
                    allow: true,
                })
                .unwrap();
            pause().await;
            controls.send(super::super::Control::Interrupt).unwrap();
        });
        let _ = acp.engine.child.kill().await;
        result.unwrap();
        let sent: Vec<Value> = std::fs::read_to_string(dir.path().join("log"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(sent[0]["method"], "session/prompt");
        assert_eq!(
            sent[1],
            json!({"jsonrpc":"2.0","id":0,"result":{"outcome":{"outcome":"selected","optionId":"yes"}}})
        );
        assert_eq!(
            sent[2],
            json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}})
        );
        let events = io.recorded();
        for wanted in [
            Event::ApprovalResolution {
                id: "0".into(),
                decision: "allow".into(),
                by: "operator".into(),
            },
            Event::tool_result("t", "turn cancelled", None, true),
            Event::status("idle", Some("interrupted".into())),
        ] {
            assert!(events.contains(&wanted), "{wanted:?} not in {events:?}");
        }
    }
}
