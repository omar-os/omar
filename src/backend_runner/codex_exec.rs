//! Codex's fallback when its TUI cannot attach to an app-server: one
//! `codex exec --json` process per turn, resuming the thread the first opened.

use anyhow::{bail, Context, Result};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

use super::{spawn, Config, Driver, Sessions};
use crate::manager::McpLaunchContext;

pub(crate) struct CodexExec<'a> {
    config: &'a Config,
    context: &'a McpLaunchContext,
}

impl<'a> CodexExec<'a> {
    pub(crate) fn new(config: &'a Config, context: &'a McpLaunchContext) -> Self {
        Self { config, context }
    }
}

impl Driver for CodexExec<'_> {
    async fn turn(
        &mut self,
        prompt: &str,
        sessions: &Sessions<'_>,
        mut trace: Option<&mut crate::trace::ProviderTurn>,
        _io: &mut super::TurnIo,
    ) -> Result<()> {
        let resume = sessions
            .current()
            .await
            .map(|session| format!(" resume {}", crate::manager::shell_single_quote(&session)))
            .unwrap_or_default();
        let command = format!("{} --json{resume} -", self.config.command);
        let mut child = spawn(&command, self.config, self.context)?;
        let mut input = child.stdin.take().context("codex stdin")?;
        input.write_all(prompt.as_bytes()).await?;
        input.shutdown().await?;
        drop(input);
        let mut output = BufReader::new(child.stdout.take().context("codex stdout")?).lines();
        let mut completed = false;
        while let Some(line) = output.next_line().await? {
            let event: Value = serde_json::from_str(&line).context("invalid Codex exec JSON")?;
            if let Some(turn) = trace.as_deref_mut() {
                turn.codex_event(&event);
            }
            match event["type"].as_str() {
                Some("thread.started") => {
                    let session = event["thread_id"]
                        .as_str()
                        .context("Codex omitted thread_id")?;
                    sessions.record(session).await?;
                }
                Some("item.completed") if event["item"]["type"] == "agent_message" => {
                    if let Some(text) = event["item"]["text"].as_str() {
                        println!("{text}");
                    }
                }
                Some("turn.completed") => completed = true,
                Some("turn.failed" | "error") => bail!("Codex exec turn failed: {event}"),
                _ => {}
            }
        }
        anyhow::ensure!(
            child.wait().await?.success() && completed,
            "Codex exec exited without completing its turn"
        );
        Ok(())
    }
    async fn exited(&mut self) -> Result<std::process::ExitStatus> {
        std::future::pending().await
    }
}
