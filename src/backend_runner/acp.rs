//! Cursor: the Agent Client Protocol (`cursor-agent acp`), JSON-RPC over
//! stdio. One session, a `session/prompt` per turn.

use anyhow::{Context, Result};
use serde_json::json;

use super::{Config, Driver, Engine, Sessions};
use crate::manager::McpLaunchContext;

pub(crate) struct Acp {
    engine: Engine,
    session: String,
}

impl Acp {
    pub(crate) async fn start(
        config: &Config,
        context: &McpLaunchContext,
        sessions: &Sessions<'_>,
    ) -> Result<Self> {
        let mut engine = Engine::start(&format!("{} acp", config.command), config, context)?;
        let session = tokio::time::timeout(std::time::Duration::from_secs(45), async {
            engine.rpc("initialize", json!({"protocolVersion":1,"clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false},"terminal":false},"clientInfo":{"name":"omar","version":env!("CARGO_PKG_VERSION")}})).await?;
            engine.rpc("authenticate", json!({"methodId":"cursor_login"})).await?;
            let previous = sessions.current().await;
            let mut params = json!({"cwd":std::env::current_dir()?,"mcpServers":[{"name":"omar","command":std::env::current_exe()?,"args":["mcp-server","--context-file",config.context_file],"env":[]}]});
            let mut method = if let Some(session) = previous { params["sessionId"] = session.into(); "session/load" } else { "session/new" };
            let result = match engine.rpc(method, params.clone()).await {
                Ok(result) => result,
                Err(error) if method == "session/load" => {
                    eprintln!("Could not resume Cursor session: {error:#}; restoring saved chat context.");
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
        Ok(Self { engine, session })
    }
}

impl Driver for Acp {
    async fn turn(
        &mut self,
        prompt: &str,
        _sessions: &Sessions<'_>,
        trace: Option<&mut crate::trace::ProviderTurn>,
        _io: &mut super::TurnIo,
    ) -> Result<()> {
        let result = self
            .engine
            .rpc_with_trace(
                "session/prompt",
                json!({"sessionId":self.session,"prompt":[{"type":"text","text":prompt}]}),
                trace,
            )
            .await?;
        anyhow::ensure!(
            result["stopReason"] != "cancelled",
            "Cursor cancelled the turn; message remains pending"
        );
        Ok(())
    }
    async fn exited(&mut self) -> Result<std::process::ExitStatus> {
        Ok(self.engine.child.wait().await?)
    }
}
