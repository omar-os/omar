//! Discord Gateway session, heartbeat and reconnect handling.
use super::{acknowledge_interaction, normalize, normalize_interaction, server, DIRECT_MESSAGES};
use crate::messaging::{Gateway, Messenger};
use anyhow::{ensure, Context, Result};
use futures_util::{future::BoxFuture, SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{collections::HashMap, sync::Arc, time::Duration};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinSet,
    time::{timeout, Instant},
};
use tokio_tungstenite::tungstenite::Message;

#[derive(Default)]
pub(super) struct Session {
    pub(super) sequence: Option<u64>,
    pub(super) session_id: Option<String>,
    pub(super) resume_url: Option<String>,
}
impl Session {
    pub(super) fn identify(&self, token: &str) -> Value {
        self.identify_with_intents(token, DIRECT_MESSAGES)
    }
    pub(super) fn identify_with_intents(&self, token: &str, intents: u64) -> Value {
        match (&self.session_id, self.sequence) {
            (Some(session), Some(sequence)) => {
                json!({"op":6,"d":{"token":token,"session_id":session,"seq":sequence}})
            }
            _ => json!({"op":2,"d":{"token":token,"intents":intents,
                "properties":{"os":std::env::consts::OS,"browser":"omar","device":"omar"}}}),
        }
    }
    pub(super) fn ready(&mut self, value: &Value, bot: &str) -> Result<()> {
        ensure!(value["user"]["id"] == bot, "Discord identity changed");
        let url = value["resume_gateway_url"]
            .as_str()
            .context("Missing Discord resume URL")?;
        gateway_url(url)?;
        self.session_id = Some(
            value["session_id"]
                .as_str()
                .filter(|v| !v.is_empty())
                .context("Missing Discord session")?
                .into(),
        );
        self.resume_url = Some(url.into());
        Ok(())
    }
}
pub(super) fn gateway_url(raw: &str) -> Result<String> {
    let mut url = reqwest::Url::parse(raw).context("Invalid Discord Gateway URL")?;
    ensure!(
        url.scheme() == "wss"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url.fragment().is_none()
            && url
                .host_str()
                .is_some_and(|h| h == "discord.gg" || h.ends_with(".discord.gg")),
        "Invalid Discord Gateway host"
    );
    url.set_query(Some("v=10&encoding=json"));
    Ok(url.into())
}
#[derive(Debug)]
pub(super) enum Reconnect {
    Resume,
    Fresh,
    Fatal,
}
pub(super) fn close_action(code: u16) -> Reconnect {
    match code {
        4004 | 4010..=4014 => Reconnect::Fatal,
        4007 | 4009 => Reconnect::Fresh,
        _ => Reconnect::Resume,
    }
}

/// Events that take turns, admitted in the order Discord sent them.
const ORDERED_CAPACITY: usize = 64;
type Job = BoxFuture<'static, ()>;

/// One queue for the whole run, across reconnects: a single worker routes
/// and runs each job in turn, so a later event (a Run click) never overtakes
/// an earlier one in the same thread (the message that invalidates it).
/// Turns are serialized by the Gateway anyway, so this costs no concurrency.
pub(super) fn ordered_queue() -> (mpsc::Sender<Job>, impl std::future::Future<Output = ()>) {
    let (sender, mut jobs) = mpsc::channel::<Job>(ORDERED_CAPACITY);
    (sender, async move {
        while let Some(job) = jobs.recv().await {
            job.await;
        }
    })
}

/// Acknowledge an interaction off the socket loop, bounded by the callback's
/// own timeout. The job awaits the result: nothing runs unacknowledged.
fn acknowledge(tasks: &mut JoinSet<()>, base: &str, event: &Value) -> oneshot::Receiver<bool> {
    let (done, acknowledged) = oneshot::channel();
    let (base, event) = (base.to_owned(), event.clone());
    tasks.spawn(async move {
        let _ = done.send(acknowledge_interaction(&base, &event).await.is_ok());
    });
    acknowledged
}

/// Run a message in its turn; read-only commands do not hold up the queue.
async fn take_turn<R, M>(gateway: Arc<Gateway<R, M>>, message: crate::messaging::Incoming)
where
    R: super::super::runtime::Runtime + 'static,
    M: Messenger + 'static,
{
    if Gateway::<R, M>::bypasses_queue(&message) {
        tokio::spawn(async move { gateway.handle_queued(message).await });
    } else {
        gateway.handle_queued(message).await;
    }
}

pub(super) struct Identity {
    pub(super) ordered: mpsc::Sender<Job>,
    pub(super) token: String,
    pub(super) bot: String,
    pub(super) channels: HashMap<String, String>,
    pub(super) callback_base: String,
    pub(super) server: Option<server::ServerRouter>,
}

pub(super) async fn connection<
    R: super::super::runtime::Runtime + 'static,
    M: Messenger + 'static,
>(
    url: &str,
    identity: &Identity,
    session: &mut Session,
    gateway: Arc<Gateway<R, M>>,
    tasks: &mut JoinSet<()>,
) -> Result<Reconnect> {
    let (socket, _) = timeout(
        Duration::from_secs(15),
        tokio_tungstenite::connect_async(gateway_url(url)?),
    )
    .await??;
    socket_loop(socket, identity, session, gateway, tasks).await
}

pub(super) async fn socket_loop<R, M, S>(
    mut socket: tokio_tungstenite::WebSocketStream<S>,
    identity: &Identity,
    session: &mut Session,
    gateway: Arc<Gateway<R, M>>,
    tasks: &mut JoinSet<()>,
) -> Result<Reconnect>
where
    R: super::super::runtime::Runtime + 'static,
    M: Messenger + 'static,
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let hello = timeout(Duration::from_secs(15), socket.next())
        .await?
        .context("Discord disconnected before Hello")??;
    if let Message::Close(frame) = &hello {
        return Ok(frame
            .as_ref()
            .map(|f| close_action(u16::from(f.code)))
            .unwrap_or(Reconnect::Resume));
    }
    let Message::Text(raw) = hello else {
        anyhow::bail!("Missing Discord Hello");
    };
    let hello: Value = serde_json::from_str(&raw)?;
    ensure!(hello["op"] == 10, "Missing Discord Hello");
    let ms = hello["d"]["heartbeat_interval"]
        .as_u64()
        .context("Missing heartbeat interval")?;
    ensure!((1000..=120000).contains(&ms), "Invalid heartbeat interval");
    let interval = Duration::from_millis(ms);
    let jitter = u64::from_le_bytes(uuid::Uuid::new_v4().as_bytes()[..8].try_into().unwrap()) % ms;
    let mut heartbeat =
        tokio::time::interval_at(Instant::now() + Duration::from_millis(jitter), interval);
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    timeout(
        Duration::from_secs(5),
        socket.send(Message::Text(
            if identity.server.is_some() {
                session.identify_with_intents(&identity.token, DIRECT_MESSAGES | 1 | (1 << 9))
            } else {
                session.identify(&identity.token)
            }
            .to_string(),
        )),
    )
    .await??;
    let mut pending_ack = false;
    let ready_deadline = tokio::time::sleep(Duration::from_secs(30));
    tokio::pin!(ready_deadline);
    let mut ready = false;
    loop {
        tokio::select! {
            _ = &mut ready_deadline, if !ready => anyhow::bail!("Discord readiness timed out"),
            _ = heartbeat.tick() => {
                ensure!(!pending_ack, "Discord heartbeat not acknowledged");
                timeout(Duration::from_secs(5), socket.send(Message::Text(json!({"op":1,"d":session.sequence}).to_string()))).await??;
                pending_ack = true;
            }
            done = tasks.join_next(), if !tasks.is_empty() => {
                if done.is_some_and(|r| r.is_err()) { eprintln!("Discord message processing failed."); }
            }
            frame = socket.next() => {
                let Some(frame) = frame else { return Ok(Reconnect::Resume); };
                match frame? {
                    Message::Text(raw) => {
                        ensure!(raw.len() <= 256 * 1024, "Discord event too large");
                        let event: Value = serde_json::from_str(&raw)?;
                        if let Some(seq) = event["s"].as_u64() { session.sequence = Some(seq); }
                        match event["op"].as_u64() {
                            Some(0) => match event["t"].as_str() {
                                Some("READY") => { session.ready(&event["d"], &identity.bot)?; ready = true; eprintln!("Discord connected (DMs{}).", if identity.server.is_some() { " + approved server channels" } else { "" }); }
                                Some("RESUMED") => { ready = true; eprintln!("Discord connection resumed."); }
                                Some("INTERACTION_CREATE" | "MESSAGE_CREATE") if event["d"].get("guild_id").is_some() => {
                                    if let Some(router) = &identity.server {
                                        let interaction = event["t"] == "INTERACTION_CREATE";
                                        if tasks.len() < 64 && identity.ordered.capacity() > 0 && router.accepts(&event["d"], interaction) {
                                            let acknowledged = interaction.then(|| acknowledge(tasks, &identity.callback_base, &event["d"]));
                                            let router=router.clone(); let event=event["d"].clone();
                                            let gateway=gateway.clone();
                                            // Admitted now, in dispatch order; routed and run in turn.
                                            let _ = identity.ordered.try_send(Box::pin(async move {
                                                if let Some(acknowledged) = acknowledged {
                                                    if acknowledged.await != Ok(true) { return; }
                                                }
                                                match router.route(&event, interaction).await {
                                                    Ok(Some(message)) => take_turn(gateway, message).await,
                                                    Ok(None) => {},
                                                    Err(_) => eprintln!("Discord server routing failed; no request was retried."),
                                                }
                                            }));
                                        }
                                    }
                                },
                                Some("INTERACTION_CREATE") => if let Some(message) = normalize_interaction(&event["d"], &identity.bot, &identity.channels) {
                                    if tasks.len() < 64 && identity.ordered.capacity() > 0 {
                                        let acknowledged = acknowledge(tasks, &identity.callback_base, &event["d"]);
                                        let gateway = gateway.clone();
                                        if identity.server.is_some() {
                                            let _ = identity.ordered.try_send(Box::pin(async move { if acknowledged.await == Ok(true) { take_turn(gateway, message).await; } }));
                                        } else {
                                            tasks.spawn(async move { if acknowledged.await == Ok(true) { gateway.handle(message).await; } });
                                        }
                                    }
                                },
                                Some("MESSAGE_CREATE") => if let Some(message) = normalize(&event["d"], &identity.bot, &identity.channels) {
                                    // Bound task creation; retained gateway state survives reconnects.
                                    if tasks.len() < 64 && identity.ordered.capacity() > 0 {
                                        let gateway = gateway.clone();
                                        if identity.server.is_some() { let _ = identity.ordered.try_send(Box::pin(take_turn(gateway, message))); } else { tasks.spawn(async move { gateway.handle(message).await; }); }
                                    }
                                },
                                _ => {}
                            },
                            Some(1) => { timeout(Duration::from_secs(5), socket.send(Message::Text(json!({"op":1,"d":session.sequence}).to_string()))).await??; pending_ack = true; }
                            Some(7) => return Ok(Reconnect::Resume),
                            Some(9) => return Ok(if event["d"] == true { Reconnect::Resume } else { Reconnect::Fresh }),
                            Some(11) => pending_ack = false,
                            _ => {}
                        }
                    }
                    Message::Ping(data) => { timeout(Duration::from_secs(5), socket.send(Message::Pong(data))).await??; }
                    Message::Close(frame) => return Ok(frame.map(|f| close_action(u16::from(f.code))).unwrap_or(Reconnect::Resume)),
                    _ => {}
                }
            }
        }
    }
}
