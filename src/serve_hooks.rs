//! Webhook deliveries to physical actions declared `from webhook(...)`
//! (spec §4.4): `POST /hooks/<omar agent>/<team>/<action>`.
//!
//! The URL names the workflow, not a run, so it stays valid when the workflow
//! runs again; the active run of that team gets the event. It is on the
//! daemon's own ports, `omar up --url` included, and open without a sign-in,
//! so a delivery proves it knows the action's secret before anything else.
//! Until then every refusal is the same 401: it does not say which workflows
//! exist, run, or have a webhook.

use std::io::Read;

use super::*;
use crate::topology::{TriggerSource, Via, WebhookSender};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

pub(super) const PREFIX: &str = "/hooks/";

/// The most a delivery may carry: what any unauthenticated request may
/// already make the daemon read. GitHub sends at most 25 MB; its
/// pull-request events are tens of kilobytes.
pub(super) const MAX_BODY: usize = MAX_ATTACHMENT_BYTES;

/// Said to every delivery that does not prove it knows the secret, and to
/// every one no running workflow is there to check.
const UNPROVEN: &str = "not accepted: no running workflow takes webhooks at this URL, or the \
    delivery does not carry its secret";

/// The headers a delivery is judged by. One sent twice counts as not sent.
#[derive(Default)]
pub(super) struct Headers(Vec<(String, String)>);

impl Headers {
    pub(super) fn push(&mut self, line: &str) {
        if let Some((name, value)) = line.split_once(':') {
            self.0
                .push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }

    fn get(&self, name: &str) -> &str {
        let mut found = self.0.iter().filter(|(key, _)| key == name);
        match (found.next(), found.next()) {
            (Some((_, value)), None) => value,
            _ => "",
        }
    }
}

/// The path of a physical action's webhook on this daemon. An OMAR agent's
/// id, a team and an action are all identifiers, so none needs escaping.
pub(super) fn path(ea: EaId, team: &str, action: &str) -> String {
    format!("{PREFIX}{ea}/{team}/{action}")
}

/// HMAC-SHA256 (RFC 2104), which GitHub signs each delivery with.
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut block = [0u8; 64];
    if key.len() > block.len() {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|byte| byte ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|byte| byte ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

/// Whether `header` (`sha256=<hex>`) signs `body` with `secret`.
fn signed(secret: &[u8], body: &[u8], header: &str) -> bool {
    header
        .strip_prefix("sha256=")
        .and_then(decode_hex)
        .is_some_and(|claimed| crate::login::same(&claimed, &hmac_sha256(secret, body)))
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) {
        return None;
    }
    (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(hex.get(at..at + 2)?, 16).ok())
        .collect()
}

/// What the program receives: which event, and the few fields a review
/// workflow keys on. Absent fields are left out rather than null.
pub fn summary(event: &str, delivery: &str, payload: &Value) -> Value {
    let pull = &payload["pull_request"];
    let fields = [
        ("event", json!(event)),
        ("delivery", json!(delivery)),
        ("action", payload["action"].clone()),
        ("repo", payload["repository"]["full_name"].clone()),
        (
            "pr",
            pull["number"]
                .as_u64()
                .or_else(|| payload["number"].as_u64())
                .map_or(Value::Null, |number| json!(number)),
        ),
        (
            "sha",
            pull["head"]["sha"]
                .as_str()
                .or_else(|| payload["after"].as_str())
                .map_or(Value::Null, |sha| json!(sha)),
        ),
        ("sender", payload["sender"]["login"].clone()),
    ];
    Value::Object(
        fields
            .into_iter()
            .filter(|(_, value)| !value.is_null())
            .map(|(name, value)| (name.to_string(), value))
            .collect(),
    )
}

/// The run and action a delivery is for, and how to check it.
struct Target {
    context: Arc<Context_>,
    run_id: String,
    action: String,
    sender: WebhookSender,
    secret: Zeroizing<String>,
}

/// What a delivery to `route` (what follows [`PREFIX`]) is for: the active run
/// of that team, if it has that webhook.
fn target(workspaces: &Workspaces, route: &str) -> Option<Target> {
    let mut parts = route.split('/');
    let (ea, team, action) = (
        parts.next()?.parse::<EaId>().ok()?,
        parts.next()?,
        parts.next()?,
    );
    if parts.next().is_some() {
        return None;
    }
    // Only loaded contexts have a live run.
    let contexts: Vec<_> = workspaces
        .contexts
        .lock()
        .expect("workspaces poisoned")
        .values()
        .filter(|context| context.ea_id == ea)
        .cloned()
        .collect();
    contexts.into_iter().find_map(|context| {
        let (run_id, sender, secret) = context
            .live
            .lock()
            .expect("serve live runs poisoned")
            .iter()
            .filter(|(_, live)| live.team == team)
            .find_map(|(run_id, live)| {
                live.sources
                    .get(action)?
                    .iter()
                    .find_map(|source| match source {
                        TriggerSource::Webhook { sender, secret } => {
                            Some((run_id.clone(), *sender, live.secrets.value(secret)?))
                        }
                        _ => None,
                    })
            })?;
        Some(Target {
            context,
            run_id,
            action: action.to_string(),
            sender,
            secret,
        })
    })
}

/// Answer one delivery. `length` is its Content-Length, `None` without one.
pub(super) fn deliver(
    workspaces: &Workspaces,
    method: &str,
    path: &str,
    headers: &Headers,
    length: Option<usize>,
    body: &mut dyn Read,
) -> Result<(u16, Value)> {
    if method != "POST" {
        return Ok((405, json!({"error": "a webhook delivery is a POST"})));
    }
    let Some(length) = length else {
        return Ok((411, json!({"error": "Content-Length required"})));
    };
    if length > MAX_BODY {
        return Ok((413, json!({"error": "delivery too large"})));
    }
    let mut body = body.take(length as u64);
    let route = path
        .split('?')
        .next()
        .unwrap_or("")
        .trim_start_matches(PREFIX);
    let found = target(workspaces, route).filter(|target| match target.sender {
        // Checked against the body, below.
        WebhookSender::Github => !headers.get("x-hub-signature-256").is_empty(),
        WebhookSender::Bearer => {
            let (scheme, token) = headers
                .get("authorization")
                .split_once(' ')
                .unwrap_or_default();
            scheme.eq_ignore_ascii_case("bearer")
                && crate::login::same(token.trim().as_bytes(), target.secret.as_bytes())
        }
    });
    let Some(Target {
        context,
        run_id,
        action,
        sender,
        secret,
    }) = found
    else {
        // Read, not kept: closing on unread bytes would reset the connection
        // before the sender sees the answer.
        std::io::copy(&mut body, &mut std::io::sink())?;
        return Ok((401, json!({"error": UNPROVEN})));
    };
    // Grows as bytes arrive, so a claimed length reserves nothing.
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes)?;
    if bytes.len() != length {
        return Ok((
            400,
            json!({"error": "the body is shorter than its Content-Length"}),
        ));
    }
    if sender == WebhookSender::Github
        && !signed(
            secret.as_bytes(),
            &bytes,
            headers.get("x-hub-signature-256"),
        )
    {
        return Ok((401, json!({"error": UNPROVEN})));
    }
    let event = match sender {
        WebhookSender::Github => {
            let event = headers.get("x-github-event");
            // Sent once when the hook is created: proof the secret matches,
            // nothing a program should hear.
            if event == "ping" {
                return Ok((200, json!({"ok": "pong"})));
            }
            let payload: Value = match serde_json::from_slice(&bytes) {
                Ok(payload) => payload,
                Err(_) => {
                    return Ok((
                        400,
                        json!({"error": "the payload is not JSON; set the hook's content type to application/json"}),
                    ))
                }
            };
            summary(event, headers.get("x-github-delivery"), &payload).to_string()
        }
        WebhookSender::Bearer => match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => return Ok((400, json!({"error": "the body is not UTF-8 text"}))),
        },
    };
    let Ok(_admission) = context.admit() else {
        return Ok((
            503,
            json!({"error": "the workflow is not accepting events now"}),
        ));
    };
    let (status, answer) = schedule_event(
        &context,
        &run_id,
        &action,
        Via::Webhook,
        Scheduled::Text(event),
    );
    Ok(match status {
        202 => (202, json!({"tag": answer["tag"]})),
        400 => (400, answer),
        // Starting, stopping or gone since: the sender may retry.
        _ => (
            503,
            json!({"error": "the workflow is not accepting events now"}),
        ),
    })
}

/// A physical action of a run, and how to trigger it.
#[derive(Debug, Serialize, Deserialize, TS)]
pub struct TriggerAction {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    pub delay: Option<u64>,
    pub sources: Vec<TriggerSource>,
    /// Its webhook's path on this daemon, when it has one. The same for every
    /// run of the workflow.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[ts(optional)]
    pub webhook_path: Option<String>,
}

/// `GET /v1/runs/<id>/triggers`: what can trigger a run's physical actions.
#[derive(Debug, Serialize, Deserialize, TS)]
pub struct RunTriggers {
    pub run_id: String,
    pub team: String,
    /// `omar up --url`, when it is HTTPS: where a sender on the internet
    /// reaches `webhook_path`.
    pub public_url: Option<String>,
    /// This machine's own address for it, for local senders.
    pub local_url: String,
    pub actions: Vec<TriggerAction>,
}

/// The triggers of run `id`, from the program it runs (or ran).
pub(super) fn triggers(context: &Context_, public_url: Option<&str>, id: &str) -> (u16, Value) {
    let team = match context.runs.lock().expect("serve runs poisoned").get(id) {
        Some(record) => record.team.clone(),
        None => return (404, json!({"error": "unknown run"})),
    };
    let program = run_record_path(context, id).with_file_name("program.json");
    let state = fs::read(&program)
        .map_err(anyhow::Error::from)
        .and_then(|bytes| Ok(serde_json::from_slice(&bytes)?))
        .and_then(|bytecode| topology::verify(&bytecode));
    let state = match state {
        Ok(state) => state,
        Err(_) => return (404, json!({"error": "the run's program is no longer kept"})),
    };
    let actions = state
        .ports
        .into_iter()
        .filter(|(_, port)| port.physical())
        .map(|(name, port)| TriggerAction {
            webhook_path: port
                .sources
                .iter()
                .any(|source| source.via() == Via::Webhook)
                .then(|| path(context.ea_id, &team, &name)),
            name,
            ty: port.ty,
            delay: port.delay,
            sources: port.sources,
        })
        .collect();
    (
        200,
        json!(RunTriggers {
            run_id: id.to_string(),
            team,
            public_url: public_url.map(str::to_string),
            local_url: format!("http://{}", context.address),
            actions,
        }),
    )
}

/// `omar triggers`: the same, as steps to follow.
pub fn instructions(triggers: &Value) -> Result<String> {
    use std::fmt::Write;
    let triggers: RunTriggers = serde_json::from_value(triggers.clone())?;
    let mut out = String::new();
    if triggers.actions.is_empty() {
        writeln!(
            out,
            "{} has no physical action: nothing outside can trigger it.",
            triggers.team
        )?;
    }
    for action in &triggers.actions {
        writeln!(out, "{} : {}", action.name, action.ty)?;
        for source in &action.sources {
            match source {
                TriggerSource::Webhook { sender, secret } => {
                    let path = action.webhook_path.as_deref().unwrap_or_default();
                    let base = triggers.public_url.as_deref().unwrap_or(&triggers.local_url);
                    let url = format!("{base}{path}");
                    match sender {
                        WebhookSender::Github => writeln!(
                            out,
                            "  webhook from GitHub. On the repository: Settings > Webhooks > Add webhook\n    \
                             Payload URL   {url}\n    \
                             Content type  application/json\n    \
                             Secret        the value stored as {secret} (omar secret set {secret})\n    \
                             Events        the ones this action should hear, e.g. Pull requests"
                        )?,
                        WebhookSender::Bearer => writeln!(
                            out,
                            "  webhook from any sender: POST the value as the body\n    \
                             URL     {url}\n    \
                             Header  Authorization: Bearer <the value stored as {secret}>"
                        )?,
                    }
                    if triggers.public_url.is_none() {
                        writeln!(
                            out,
                            "    This address is this machine's only. For senders elsewhere: \
                             omar up --url https://YOUR-DOMAIN,\n    or, behind your own proxy, \
                             https://YOUR-DOMAIN{path}"
                        )?;
                    }
                }
                TriggerSource::Button { label } => writeln!(
                    out,
                    "  button \"{label}\" on the running workflow in Mission Control"
                )?,
                TriggerSource::Api {} => writeln!(
                    out,
                    "  api\n    omar schedule {} {}{}\n    POST {}/v1/runs/{}/actions/{} {{\"value\": ...}}",
                    triggers.run_id,
                    action.name,
                    if action.ty == "signal" { "" } else { " VALUE" },
                    triggers.local_url,
                    triggers.run_id,
                    action.name
                )?,
            }
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }

    #[test]
    fn hmac_matches_the_rfc_and_githubs_own_example() {
        // RFC 4231, test case 2.
        assert_eq!(
            hex(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // GitHub's documented example delivery.
        let header = "sha256=757107ea0eb2509fc211221cce984b8a37570b6d7586c22c46f4379c8b043e17";
        assert!(signed(
            b"It's a Secret to Everybody",
            b"Hello, World!",
            header
        ));
        assert!(!signed(b"wrong", b"Hello, World!", header));
        assert!(!signed(
            b"It's a Secret to Everybody",
            b"Hello, World?",
            header
        ));
        assert!(!signed(
            b"It's a Secret to Everybody",
            b"Hello, World!",
            "sha1=00"
        ));
    }

    #[test]
    fn a_pull_request_payload_is_summarised_and_absent_fields_left_out() {
        let payload = json!({"action":"synchronize","number":42,
            "pull_request":{"number":42,"head":{"sha":"abc123"}},
            "repository":{"full_name":"acme/widgets"},"sender":{"login":"dev"}});
        assert_eq!(
            summary("pull_request", "d-1", &payload),
            json!({"event":"pull_request","delivery":"d-1","action":"synchronize",
                   "repo":"acme/widgets","pr":42,"sha":"abc123","sender":"dev"})
        );
        assert_eq!(
            summary("push", "d-2", &json!({"after":"def"})),
            json!({"event":"push","delivery":"d-2","sha":"def"})
        );
    }

    #[test]
    fn a_header_sent_twice_counts_as_not_sent() {
        let mut headers = Headers::default();
        headers.push("Authorization: Bearer a\r\n");
        assert_eq!(headers.get("authorization"), "Bearer a");
        headers.push("authorization: Bearer b\r\n");
        assert_eq!(headers.get("authorization"), "");
    }

    /// The operator is told exactly what to enter, never the secret itself.
    #[test]
    fn instructions_name_the_url_the_entry_and_the_commands() {
        let mut triggers = json!(RunTriggers {
            run_id: "r1".into(),
            team: "PrIntake".into(),
            public_url: Some("https://omar.example.com".into()),
            local_url: "http://127.0.0.1:1".into(),
            actions: vec![TriggerAction {
                name: "intake.go".into(),
                ty: "string".into(),
                delay: None,
                sources: vec![
                    TriggerSource::Webhook {
                        sender: WebhookSender::Github,
                        secret: "hooks/github".into(),
                    },
                    TriggerSource::Button {
                        label: "Review now".into()
                    },
                    TriggerSource::Api {},
                ],
                webhook_path: Some(path(0, "PrIntake", "intake.go")),
            }],
        });
        let text = instructions(&triggers).unwrap();
        for expected in [
            "Payload URL   https://omar.example.com/hooks/0/PrIntake/intake.go",
            "Content type  application/json",
            "omar secret set hooks/github",
            "button \"Review now\"",
            "omar schedule r1 intake.go VALUE",
        ] {
            assert!(text.contains(expected), "{expected} not in\n{text}");
        }
        assert!(!text.contains("this machine's only"));
        triggers["public_url"] = Value::Null;
        let text = instructions(&triggers).unwrap();
        assert!(text.contains("http://127.0.0.1:1/hooks/0/PrIntake/intake.go"));
        assert!(text.contains("omar up --url"), "{text}");
    }
}
