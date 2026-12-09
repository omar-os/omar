use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::path::Path;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub runtime_url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discord_server: Option<DiscordServer>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub discord_server_setup_complete: bool,
    #[serde(default)]
    pub auto_chat: bool,
    #[serde(default = "slack")]
    pub platform: String,
    #[serde(alias = "workspaceId")]
    pub account_id: String,
    pub allowed_users: Vec<String>,
    #[serde(alias = "allowedChannels")]
    #[serde(default)]
    pub allowed_conversations: Vec<String>,
}
/// Opt-in server access. Channel IDs name text channels, not categories.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordServer {
    pub guild_id: String,
    pub channels: Vec<String>,
    /// Grants access across text channels; required in restricted mode when nonempty.
    #[serde(default)]
    pub allowed_roles: Vec<String>,
    /// Admit human server members in approved channels; never grants DM access.
    #[serde(default)]
    pub allow_all_members: bool,
}
impl DiscordServer {
    pub fn allows_channel(&self, parent: &str, roles: &[String]) -> bool {
        self.channels.iter().any(|channel| channel == parent)
            || self.allowed_roles.iter().any(|role| roles.contains(role))
    }

    pub fn allows_member(&self, users: &[String], sender: &str, roles: &[String]) -> bool {
        if self.allow_all_members {
            true
        } else if self.allowed_roles.is_empty() {
            users.iter().any(|user| user == sender)
        } else {
            self.allowed_roles.iter().any(|role| roles.contains(role))
        }
    }
}
fn is_false(value: &bool) -> bool {
    !value
}
fn slack() -> String {
    "slack".into()
}
impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let mut config: Self =
            serde_json::from_slice(&std::fs::read(path).context("Read messaging configuration")?)
                .context("Invalid messaging configuration")?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&mut self) -> Result<()> {
        let url = reqwest::Url::parse(&self.runtime_url).context("Invalid runtime URL")?;
        let chat = url
            .path()
            .strip_prefix("/chats/")
            .unwrap_or("")
            .trim_end_matches('/');
        ensure!(
            url.scheme() == "http"
                && matches!(url.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
                && ((self.auto_chat && matches!(url.path(), "" | "/"))
                    || (!chat.is_empty()
                        && chat.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
                        && (url.path() == format!("/chats/{chat}") || url.path() == format!("/chats/{chat}/")))),
            "runtimeUrl must be loopback HTTP scoped to /chats/<id>, or a runtime root with autoChat enabled"
        );
        ensure!(
            !self.platform.is_empty() && !self.account_id.is_empty(),
            "Missing messaging identity"
        );
        ensure!(
            self.allowed_users.iter().all(|id| !id.is_empty())
                && (!self.allowed_users.is_empty()
                    || (self.platform == "discord"
                        && self
                            .discord_server
                            .as_ref()
                            .is_some_and(|s| s.allow_all_members || !s.allowed_roles.is_empty()))),
            "Allowlists must contain IDs"
        );
        ensure!(
            if self.platform == "discord" { self.allowed_conversations.is_empty() }
            else if self.platform == "slack" { self.allowed_conversations.iter().all(|id| !id.is_empty()) }
            else { !self.allowed_conversations.is_empty() && self.allowed_conversations.iter().all(|id| !id.is_empty()) },
            "Discord DM channels are resolved from allowedUsers; Slack channel IDs must be nonempty when supplied; other platforms require allowedConversations"
        );
        if let Some(server) = &self.discord_server {
            let numeric =
                |v: &str| !v.is_empty() && v.len() <= 20 && v.bytes().all(|b| b.is_ascii_digit());
            ensure!(
                self.platform == "discord"
                    && numeric(&server.guild_id)
                    && !server.channels.is_empty()
                    && server.channels.iter().all(|v| numeric(v))
                    && server.allowed_roles.iter().all(|v| numeric(v) && v != &server.guild_id),
                "discordServer requires a numeric guildId, approved text channel IDs, and numeric allowedRoles excluding @everyone"
            );
        }
        self.runtime_url = url.as_str().trim_end_matches('/').to_string();
        Ok(())
    }
}

pub struct Selected<'a> {
    pub request: &'a Value,
    pub output_port: &'a str,
}
