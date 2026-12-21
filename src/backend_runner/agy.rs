//! Antigravity: one long-lived `agy --input-format stream-json
//! --output-format stream-json` process, a user event per turn.

use anyhow::Result;
use serde_json::json;

use super::{Config, Driver, Engine, Sessions};
use crate::manager::McpLaunchContext;

pub(crate) struct Agy(Engine);

impl Agy {
    pub(crate) async fn start(
        config: &Config,
        context: &McpLaunchContext,
        sessions: &Sessions<'_>,
    ) -> Result<Self> {
        let mut command = config.command.clone();
        if let Some(session) = sessions.current().await {
            command.push_str(&format!(
                " --conversation {}",
                crate::manager::shell_single_quote(&session)
            ));
        }
        command.push_str(" --input-format stream-json --output-format stream-json");
        Ok(Self(Engine::start(&command, config, context)?))
    }
}

impl Driver for Agy {
    async fn turn(
        &mut self,
        prompt: &str,
        sessions: &Sessions<'_>,
        mut trace: Option<&mut crate::trace::ProviderTurn>,
        _io: &mut super::TurnIo,
    ) -> Result<()> {
        let engine = &mut self.0;
        engine
            .write(json!({"event":"user","message":{"content":prompt}}))
            .await?;
        loop {
            let event = engine.next().await?;
            if event["event"] == "init" {
                if let Some(session) = event["conversation_id"].as_str() {
                    sessions.record(session).await?;
                }
            }
            if let Some(text) = event["step_update"]["text_delta"].as_str() {
                print!("{text}");
                std::io::Write::flush(&mut std::io::stdout())?;
            }
            if event["event"] == "result" {
                if let Some(turn) = trace.as_deref_mut() {
                    turn.usage(&event["result"]);
                }
                anyhow::ensure!(
                    event["result"]["status"] == "SUCCESS",
                    "Antigravity turn failed: {}",
                    event["result"]
                );
                return Ok(());
            }
        }
    }
    async fn exited(&mut self) -> Result<std::process::ExitStatus> {
        Ok(self.0.child.wait().await?)
    }
}
