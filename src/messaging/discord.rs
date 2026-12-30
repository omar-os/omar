//! Discord DMs and explicitly approved server channels. Workflow policy stays in the shared Gateway.
use super::{
    config::Config,
    runtime::{client, OmarRuntime},
    Destination, Gateway, Incoming, Messenger, Reply,
};
use anyhow::{ensure, Context, Result};
#[cfg(test)]
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    sync::Mutex,
    task::JoinSet,
    time::{timeout, Instant},
};
#[cfg(test)]
use tokio_tungstenite::tungstenite::Message;

pub(super) mod attachments;
mod gateway;
mod history;
pub(crate) use history::read_history;
mod server;

#[cfg(test)]
use gateway::{close_action, socket_loop};
use gateway::{connection, gateway_url, Identity, Reconnect, Session};

/// Metadata supplied by Discord; the bytes are downloaded only after authorization.
#[derive(Clone, Debug, serde::Deserialize)]
pub struct Attachment {
    id: String,
    filename: String,
    url: String,
    size: u64,
}

const DIRECT_MESSAGES: u64 = 1 << 12;

fn id(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|s| !s.is_empty() && s.len() <= 20 && s.bytes().all(|b| b.is_ascii_digit()))
}

/// A user's message: a default one (0), or a reply made with Discord's Reply action (19).
fn is_message(event: &Value) -> bool {
    matches!(event["type"].as_u64(), Some(0 | 19))
}

pub(super) fn normalize(
    event: &Value,
    bot: &str,
    channels: &HashMap<String, String>,
) -> Option<Incoming> {
    if event.get("guild_id").is_some()
        || !is_message(event)
        || event["author"]["bot"] == true
        || event.get("webhook_id").is_some()
    {
        return None;
    }
    let sender = id(&event["author"]["id"])?;
    let channel = id(&event["channel_id"])?;
    if sender == bot || channels.get(sender).map(String::as_str) != Some(channel) {
        return None;
    }
    let message = id(&event["id"])?;
    let attachments: Vec<Attachment> = serde_json::from_value(
        event
            .get("attachments")
            .cloned()
            .unwrap_or_else(|| json!([])),
    )
    .ok()?;
    let content = event["content"].as_str()?.trim();
    let command = if content.is_empty() && !attachments.is_empty() {
        "Files attached."
    } else {
        content
    };
    Some(Incoming {
        server_context: None,
        plain_text: true,
        platform: "discord".into(),
        account_id: bot.into(),
        sender_id: sender.into(),
        event_id: message.into(),
        command: command.into(),
        attachments,
        destination: Destination {
            platform: "discord".into(),
            account_id: bot.into(),
            conversation_id: channel.into(),
            thread_id: Some(message.into()),
        },
    })
}

fn slash_commands() -> Vec<Value> {
    [
        ("list", "List saved workflows from your connected local OMAR", vec![]),
        ("new-chat", "Start a fresh OMAR assistant conversation", vec![]),
        ("help", "Show OMAR commands and connection requirements", vec![]),
        ("run", "Run a saved workflow on your connected local OMAR",
            vec![json!({"name":"workflow","description":"Saved workflow name from /list","type":3,"required":true,"max_length":100})]),
    ].into_iter().map(|(name, description, options)| {
        json!({"name":name,"description":description,"type":1,"contexts":[0,1],"options":options})
    }).collect()
}

fn command_matches(saved: &Value, desired: &Value) -> bool {
    match desired {
        Value::Object(fields) => fields.iter().all(|(key, value)| {
            if key == "options" && value == &json!([]) && saved.get(key).is_none() {
                true
            } else {
                saved
                    .get(key)
                    .is_some_and(|entry| command_matches(entry, value))
            }
        }),
        Value::Array(values) => saved.as_array().is_some_and(|entries| {
            entries.len() == values.len()
                && entries
                    .iter()
                    .zip(values)
                    .all(|(entry, value)| command_matches(entry, value))
        }),
        _ => saved == desired,
    }
}

pub(super) fn normalize_slash(
    event: &Value,
    bot: &str,
    channels: &HashMap<String, String>,
) -> Option<Incoming> {
    if event.get("guild_id").is_some()
        || event["type"] != 2
        || event["data"]["type"] != 1
        || event["application_id"] != bot
        || event["user"]["bot"] == true
    {
        return None;
    }
    let sender = id(&event["user"]["id"])?;
    let channel = id(&event["channel_id"])?;
    if channels.get(sender).map(String::as_str) != Some(channel) {
        return None;
    }
    let options = match event["data"].get("options") {
        None => &[][..],
        Some(value) => value.as_array()?.as_slice(),
    };
    let command = match event["data"]["name"].as_str()? {
        "list" if options.is_empty() => "list".into(),
        "new-chat" if options.is_empty() => "new chat".into(),
        "help" if options.is_empty() => "help".into(),
        "run"
            if options.len() == 1
                && options[0]["name"] == "workflow"
                && options[0]["type"] == 3 =>
        {
            let name = options[0]["value"].as_str()?;
            super::control(&format!("run {name}"))?
        }
        _ => return None,
    };
    Some(Incoming {
        attachments: Vec::new(),
        server_context: None,
        plain_text: false,
        platform: "discord".into(),
        account_id: bot.into(),
        sender_id: sender.into(),
        event_id: id(&event["id"])?.into(),
        command,
        destination: Destination {
            platform: "discord".into(),
            account_id: bot.into(),
            conversation_id: channel.into(),
            thread_id: None,
        },
    })
}

pub(super) fn normalize_interaction(
    event: &Value,
    bot: &str,
    channels: &HashMap<String, String>,
) -> Option<Incoming> {
    if event["type"] == 2 {
        return normalize_slash(event, bot, channels);
    }
    if event.get("guild_id").is_some()
        || event["type"] != 3
        || event["data"]["component_type"] != 2
        || event["application_id"] != bot
        || event["user"]["bot"] == true
        || event["message"]["author"]["id"] != bot
    {
        return None;
    }
    let sender = id(&event["user"]["id"])?;
    let channel = id(&event["channel_id"])?;
    if channels.get(sender).map(String::as_str) != Some(channel) {
        return None;
    }
    let custom = event["data"]["custom_id"].as_str()?;
    let mut parts = custom.split(':');
    if parts.next()? != "omar" {
        return None;
    }
    let verb = parts.next()?;
    let token = parts.next()?;
    if !matches!(verb, "approve" | "revise" | "cancel")
        || parts.next().is_some()
        || uuid::Uuid::parse_str(token).ok()?.to_string() != token
    {
        return None;
    }
    Some(Incoming {
        attachments: Vec::new(),
        server_context: None,
        plain_text: false,
        platform: "discord".into(),
        account_id: bot.into(),
        sender_id: sender.into(),
        event_id: id(&event["id"])?.into(),
        command: format!("{verb} {token}"),
        destination: Destination {
            platform: "discord".into(),
            account_id: bot.into(),
            conversation_id: channel.into(),
            thread_id: Some(id(&event["message"]["id"])?.into()),
        },
    })
}

async fn acknowledge_interaction(base: &str, event: &Value) -> Result<()> {
    let interaction = id(&event["id"]).context("Invalid interaction ID")?;
    let token = event["token"]
        .as_str()
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 512
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        })
        .context("Invalid interaction token")?;
    // Acknowledge immediately, before compilation/model work. Never log the
    // callback URL: it contains a short-lived interaction credential.
    let response = client()?
        .post(format!(
            "{base}/interactions/{interaction}/{token}/callback"
        ))
        .json(&if event["type"] == 2 {
            json!({"type":4,"data":{"content":"Sent to the connected OMAR.","allowed_mentions":{"parse":[]}}})
        } else { json!({"type":6}) })
        .timeout(Duration::from_secs(2))
        .send()
        .await
        .map_err(|_| anyhow::anyhow!("Discord interaction acknowledgement failed"))?;
    ensure!(
        response.status().is_success(),
        "Discord interaction acknowledgement rejected"
    );
    Ok(())
}

// Text files are UTF-8, with generated header-safe attachment names. No new
// HTTP/multipart dependency is needed for this small fixed upload format.
fn multipart(payload: &Value, files: &[(String, Vec<u8>)]) -> (String, Vec<u8>) {
    let boundary = format!("omar-{}", uuid::Uuid::new_v4());
    let mut body=format!("--{boundary}\r\nContent-Disposition: form-data; name=\"payload_json\"\r\nContent-Type: application/json\r\n\r\n{}\r\n",payload).into_bytes();
    for (i, (name, bytes)) in files.iter().enumerate() {
        let mime = if name.ends_with(".png") {
            "image/png"
        } else {
            "text/plain; charset=utf-8"
        };
        body.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"files[{i}]\"; filename=\"{name}\"\r\nContent-Type: {mime}\r\n\r\n").as_bytes());
        body.extend_from_slice(bytes);
        body.extend_from_slice(b"\r\n");
    }
    body.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    (boundary, body)
}

fn message_parts(text: &str) -> Vec<String> {
    super::text_parts(text, 2000, char::len_utf16)
}

pub(super) struct DiscordApi {
    client: reqwest::Client,
    token: String,
    base: String,
    // Serial delivery also respects a global 429 and the last route's reset window.
    next_request: super::transport::RateLimit,
}
impl DiscordApi {
    fn new(token: String) -> Result<Self> {
        Ok(Self {
            client: client()?,
            token,
            base: "https://discord.com/api/v10".into(),
            next_request: super::transport::RateLimit::new(),
        })
    }
    async fn register_commands(&self, application: &str) -> Result<()> {
        let path = format!("/applications/{application}/commands");
        let saved = self.call(reqwest::Method::GET, &path, None).await?;
        let saved = saved.as_array().context("Invalid Discord command list")?;
        for command in slash_commands() {
            if !saved.iter().any(|entry| command_matches(entry, &command)) {
                self.call(reqwest::Method::POST, &path, Some(command))
                    .await?;
            }
        }
        Ok(())
    }

    pub(super) async fn call(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        timeout(
            Duration::from_secs(45),
            self.request(method, path, body, &[]),
        )
        .await
        .map_err(|_| anyhow::anyhow!("Discord API timed out"))?
    }
    async fn request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
        files: &[(String, Vec<u8>)],
    ) -> Result<Value> {
        let mut next = self.next_request.wait().await;
        for _ in 0..3 {
            tokio::time::sleep_until(*next).await;
            let mut request = self
                .client
                .request(method.clone(), format!("{}{path}", self.base))
                .header("Authorization", format!("Bot {}", self.token))
                .header(
                    "User-Agent",
                    "DiscordBot (https://github.com/omar-os/omar, 0.4)",
                )
                .timeout(Duration::from_secs(15));
            if let Some(body) = &body {
                if files.is_empty() {
                    request = request.json(body);
                } else {
                    let (boundary, bytes) = multipart(body, files);
                    request = request
                        .header(
                            "Content-Type",
                            format!("multipart/form-data; boundary={boundary}"),
                        )
                        .body(bytes);
                }
            }
            let mut response = request
                .send()
                .await
                .map_err(|_| anyhow::anyhow!("Discord API request failed"))?;
            let status = response.status();
            let remaining = response
                .headers()
                .get("x-ratelimit-remaining")
                .and_then(|v| v.to_str().ok())
                .map(str::to_owned);
            let reset = response
                .headers()
                .get("x-ratelimit-reset-after")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<f64>().ok());
            let mut bytes = Vec::new();
            while let Some(chunk) = response
                .chunk()
                .await
                .map_err(|_| anyhow::anyhow!("Discord API response failed"))?
            {
                ensure!(
                    bytes.len() + chunk.len() <= 128 * 1024,
                    "Discord API response too large"
                );
                bytes.extend_from_slice(&chunk);
            }
            let value: Value = serde_json::from_slice(&bytes)
                .map_err(|_| anyhow::anyhow!("Invalid Discord API response"))?;
            let delay = if status.as_u16() == 429 {
                value["retry_after"].as_f64()
            } else if remaining.as_deref() == Some("0") {
                reset
            } else {
                None
            };
            if let Some(seconds) = delay {
                super::transport::RateLimit::defer(&mut next, seconds)?;
            }
            if status.as_u16() == 429 {
                ensure!(delay.is_some(), "Missing Discord rate limit");
                continue;
            }
            // Never retry a message after an ambiguous network error or server failure.
            ensure!(
                status.is_success(),
                "Discord API returned HTTP {}",
                status.as_u16()
            );
            return Ok(value);
        }
        anyhow::bail!("Discord rate limit persists")
    }
}
impl Messenger for DiscordApi {
    async fn review(
        &self,
        destination: &Destination,
        proposal: &super::runtime::Proposal,
        token: &str,
    ) -> Result<()> {
        let review = super::proposal::prepare(proposal).await?;
        let graph_files = vec![("workflow.png".to_owned(), review.graph)];
        let payload = json!({"content":format!("**{}** — workflow preview",proposal.design.preview.team),"allowed_mentions":{"parse":[]},
            "attachments":[{"id":0,"filename":"workflow.png","description":"Checked workflow graph: teams, agents, ports and connections"}]});
        timeout(
            Duration::from_secs(45),
            self.request(
                reqwest::Method::POST,
                &format!("/channels/{}/messages", destination.conversation_id),
                Some(payload),
                &graph_files,
            ),
        )
        .await??;
        self.send(
            destination,
            Reply {
                text: review.summary,
                run_id: None,
            },
        )
        .await?;
        let files = review.files;
        let names = review.mappings;
        for (batch, mapping) in files.chunks(8).zip(names.chunks(8)) {
            let payload = json!({"content":format!("Review files:\n{}",mapping.join("\n")),"allowed_mentions":{"parse":[]},"flags":4,
                "attachments":batch.iter().enumerate().map(|(i,(name,_))|json!({"id":i,"filename":name})).collect::<Vec<_>>()});
            timeout(
                Duration::from_secs(45),
                self.request(
                    reqwest::Method::POST,
                    &format!("/channels/{}/messages", destination.conversation_id),
                    Some(payload),
                    batch,
                ),
            )
            .await??;
        }
        self.call(reqwest::Method::POST,&format!("/channels/{}/messages",destination.conversation_id),Some(json!({
            "content":"Approve and run this exact version? Run starts its agents locally. Revise asks for changes; Cancel starts nothing. Buttons expire in 30 minutes or when you send a new message.",
            "allowed_mentions":{"parse":[]},"flags":4,
            "components":[{"type":1,"components":[
                {"type":2,"style":3,"label":"Run workflow","custom_id":format!("omar:approve:{token}")},
                {"type":2,"style":2,"label":"Revise","custom_id":format!("omar:revise:{token}")},
                {"type":2,"style":4,"label":"Cancel","custom_id":format!("omar:cancel:{token}")}
            ]}]
        }))).await?;
        Ok(())
    }

    async fn send(&self, destination: &Destination, reply: Reply) -> Result<()> {
        ensure!(
            id(&json!(destination.conversation_id)).is_some(),
            "Invalid Discord destination"
        );
        for content in message_parts(&reply.text) {
            let mut body = json!({"content":content, "allowed_mentions":{"parse":[],"replied_user":false}, "flags":4});
            if let Some(message) = &destination.thread_id {
                body["message_reference"] =
                    json!({"message_id":message,"fail_if_not_exists":false});
            }
            self.call(
                reqwest::Method::POST,
                &format!("/channels/{}/messages", destination.conversation_id),
                Some(body),
            )
            .await?;
        }
        Ok(())
    }
}

struct SharedApi(Arc<DiscordApi>);
impl Messenger for SharedApi {
    async fn send(&self, destination: &Destination, reply: Reply) -> Result<()> {
        self.0.send(destination, reply).await
    }
    async fn review(
        &self,
        destination: &Destination,
        proposal: &super::runtime::Proposal,
        token: &str,
    ) -> Result<()> {
        self.0.review(destination, proposal, token).await
    }
}

pub(super) async fn account_id() -> Result<String> {
    let api = DiscordApi::new(super::credentials::discord_load()?)?;
    let identity = api.call(reqwest::Method::GET, "/users/@me", None).await?;
    ensure!(identity["bot"] == true, "Expected a Discord bot token");
    Ok(id(&identity["id"])
        .context("Missing Discord bot ID")?
        .into())
}

pub async fn run(mut config: Config) -> Result<()> {
    ensure!(
        config.platform == "discord",
        "Discord command requires a Discord configuration"
    );
    ensure!(
        id(&json!(config.account_id)).is_some()
            && config.allowed_users.iter().all(|u| id(&json!(u)).is_some()),
        "Discord IDs must be numeric"
    );
    let api = DiscordApi::new(super::credentials::discord_load()?)?;
    let identity = api.call(reqwest::Method::GET, "/users/@me", None).await?;
    ensure!(
        identity["bot"] == true && identity["id"].as_str() == Some(&config.account_id),
        "Discord bot does not match accountId"
    );
    api.register_commands(&config.account_id)
        .await
        .context("Could not register OMAR slash commands")?;
    let discovery = api.call(reqwest::Method::GET, "/gateway/bot", None).await?;
    ensure!(
        discovery["session_start_limit"]["remaining"]
            .as_u64()
            .is_some_and(|n| n > 0),
        "Discord session limit exhausted; try later"
    );
    let url = gateway_url(
        discovery["url"]
            .as_str()
            .context("Missing Discord Gateway URL")?,
    )?;
    super::runtime::bind_chat(&mut config).await?;
    let runtime = OmarRuntime::new(config.runtime_url.clone())?
        .for_messaging("discord".into(), config.account_id.clone());
    runtime.call("/v1/chat", None).await?;
    let mut channels = HashMap::new();
    // Resolve only one-to-one channels with approved recipients, never group DMs.
    for user in &config.allowed_users {
        let dm = api
            .call(
                reqwest::Method::POST,
                "/users/@me/channels",
                Some(json!({"recipient_id":user})),
            )
            .await;
        let dm = match dm {
            Ok(dm) => dm,
            Err(_) if config.discord_server.is_some() => {
                eprintln!(
                    "An approved user's DM could not be opened; server access remains enabled."
                );
                continue;
            }
            Err(error) => {
                return Err(error.context(
                    "Cannot open approved Discord DM; check mutual server and privacy settings",
                ))
            }
        };
        ensure!(
            dm["type"] == 1
                && dm["recipients"]
                    .as_array()
                    .is_some_and(|r| r.len() == 1 && r[0]["id"] == *user),
            "Expected a one-to-one Discord DM"
        );
        channels.insert(
            user.clone(),
            id(&dm["id"]).context("Missing Discord DM ID")?.to_string(),
        );
    }
    config.allowed_conversations = channels.values().cloned().collect();
    let api = Arc::new(api);
    let server = config
        .discord_server
        .clone()
        .map(|config_server| server::ServerRouter {
            config: config_server,
            users: config.allowed_users.clone(),
            bot: config.account_id.clone(),
            api: api.clone(),
            seen: Arc::new(Mutex::new(HashMap::new())),
        });
    let mut tasks = JoinSet::new();
    let (ordered, dispatcher) = gateway::ordered_queue();
    tasks.spawn(dispatcher);
    let identity = Identity {
        ordered,
        server,
        bot: config.account_id.clone(),
        token: api.token.clone(),
        channels,
        callback_base: api.base.clone(),
    };
    let gateway = Arc::new(Gateway::new(config, runtime, SharedApi(api)));
    let mut session = Session::default();
    let (mut stop, signal) = super::shutdown_signal();
    let mut delay = 5;
    let result = async {
        while !*stop.borrow() {
            let started = Instant::now();
            let resume_url = session.resume_url.clone().unwrap_or_else(|| url.clone());
            tokio::select! {
                _ = stop.changed() => break,
                result = connection(&resume_url, &identity, &mut session, gateway.clone(), &mut tasks) => match result {
                    Ok(Reconnect::Fatal) => anyhow::bail!("Discord rejected the connection; check bot token and configuration"),
                    Ok(Reconnect::Fresh) => session = Session::default(),
                    _ => eprintln!("Discord disconnected; reconnecting."),
                }
            }
            if started.elapsed() > Duration::from_secs(60) { delay = 5; }
            tokio::select! { _ = stop.changed() => break, _ = tokio::time::sleep(Duration::from_secs(delay)) => {} }
            delay = (delay * 2).min(30);
        }
        Ok(())
    }.await;
    tasks.abort_all();
    signal.abort();
    result
}

#[cfg(test)]
mod tests;
