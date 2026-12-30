//! Webhook deliveries to physical actions, by their `from` sources (spec
//! §4.4): `POST /hooks/<source>` (`crate::webhooks`).
//!
//! The route is on the daemon's own ports, `omar up --url` included, and open
//! without a sign-in, so a delivery proves it holds its source's token before
//! anything else. Until then every refusal is the same 401: it does not say
//! which sources exist. The token is read from the vault for each delivery,
//! so a new one counts at once.

use std::io::Read;

use super::*;
use crate::webhooks::Hook;
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

/// The most a delivery may carry: what any unauthenticated request may
/// already make the daemon read. GitHub sends at most 25 MB; its
/// pull-request events are tens of kilobytes.
pub(super) const MAX_BODY: usize = MAX_ATTACHMENT_BYTES;

/// Said to every delivery that does not carry its source's token.
const UNPROVEN: &str = "not accepted: there is no webhook at this URL, or the delivery does not \
    carry its token";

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

/// Every physical action, in every live run on this daemon, that admits
/// `hook`: the one place that says where a delivery goes.
fn targets(workspaces: &Workspaces, hook: &Hook) -> Vec<(Arc<Context_>, String, String)> {
    // Only loaded contexts have a live run.
    let contexts: Vec<_> = workspaces
        .contexts
        .lock()
        .expect("workspaces poisoned")
        .values()
        .cloned()
        .collect();
    let mut found = Vec::new();
    for context in contexts {
        let live = context.live.lock().expect("serve live runs poisoned");
        for (run, live) in live.iter() {
            for (action, hooks) in &live.hooks {
                if hooks.contains(hook) {
                    found.push((context.clone(), run.clone(), action.clone()));
                }
            }
        }
    }
    found
}

/// What the vault says of a delivery's token.
enum Token {
    Stored(Zeroizing<Vec<u8>>),
    /// No such source: checked against a value nobody has, so that it takes
    /// as long as a wrong token.
    None,
    /// The vault is locked or cannot be read, whatever the source.
    Unavailable,
}

fn token(vault: &crate::vault::Holder, hook: Option<&Hook>) -> Token {
    if !vault.has_password() {
        return Token::None;
    }
    let entry = hook.map(Hook::entry);
    match vault.read(&entry.iter().map(String::as_str).collect::<Vec<_>>()) {
        Ok(read) => match read.into_iter().next().flatten() {
            Some(token) => Token::Stored(token),
            None => Token::None,
        },
        Err(_) => Token::Unavailable,
    }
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
    // Read, not kept: closing on unread bytes would reset the connection
    // before the sender sees the answer.
    let refuse = |body: &mut dyn Read, status: u16, error: &str| {
        std::io::copy(body, &mut std::io::sink())?;
        Ok((status, json!({ "error": error })))
    };
    let hook = Hook::from_path(path.split('?').next().unwrap_or(""));
    let (token, known) = match token(workspaces.login.vault(), hook.as_ref()) {
        Token::Stored(token) => (token, true),
        Token::None => (Zeroizing::new(vec![0; 32]), false),
        Token::Unavailable => {
            return refuse(
                &mut body,
                503,
                "OMAR cannot check deliveries now: its vault is locked or unreadable. Send it again later",
            )
        }
    };
    let signature = headers.get("x-hub-signature-256");
    if !matches!(hook, Some(Hook::GitHub(_))) {
        let (scheme, sent) = headers
            .get("authorization")
            .split_once(' ')
            .unwrap_or_default();
        // Digests, so that the time taken says nothing of the token's length.
        let same = crate::login::same(
            &Sha256::digest(sent.trim().as_bytes()),
            &Sha256::digest(token.as_slice()),
        );
        if !(same && known && scheme.eq_ignore_ascii_case("bearer")) {
            return refuse(&mut body, 401, UNPROVEN);
        }
    } else if signature.is_empty() {
        return refuse(&mut body, 401, UNPROVEN);
    }
    // Grows as bytes arrive, so a claimed length reserves nothing.
    let mut bytes = Vec::new();
    body.read_to_end(&mut bytes)?;
    if bytes.len() != length {
        return Ok((
            400,
            json!({"error": "the body is shorter than its Content-Length"}),
        ));
    }
    let event = match &hook {
        Some(Hook::GitHub(repo)) => {
            let signed = signed(&token, &bytes, signature);
            if !(signed && known) {
                return Ok((401, json!({"error": UNPROVEN})));
            }
            match github_event(repo, headers, &bytes) {
                Ok(Some(event)) => event,
                Ok(None) => return Ok((200, json!({"ok": "pong"}))),
                Err((status, error)) => return Ok((status, json!({ "error": error }))),
            }
        }
        _ => match String::from_utf8(bytes) {
            Ok(text) => text,
            Err(_) => return Ok((400, json!({"error": "the body is not UTF-8 text"}))),
        },
    };
    let hook = hook.expect("only a known source gets here");
    Ok(schedule(targets(workspaces, &hook), &event))
}

/// What a signed GitHub delivery tells the program, or `None` for a `ping`:
/// sent once when the hook is created, proof that the secret matches and
/// nothing a program should hear.
fn github_event(
    repo: &str,
    headers: &Headers,
    body: &[u8],
) -> std::result::Result<Option<String>, (u16, String)> {
    let payload: Value = serde_json::from_slice(body).map_err(|_| {
        let why = "the payload is not JSON; set the hook's content type to application/json";
        (400, why.to_string())
    })?;
    let event = headers.get("x-github-event");
    let from = payload["repository"]["full_name"].as_str();
    // An organization's hook pings without a repository.
    if !(event == "ping" && from.is_none())
        && !from.is_some_and(|from| from.eq_ignore_ascii_case(repo))
    {
        return Err((
            403,
            format!(
                "this URL takes deliveries from {repo}, not {}",
                from.unwrap_or("one that names no repository")
            ),
        ));
    }
    let delivery = headers.get("x-github-delivery");
    Ok((event != "ping").then(|| summary(event, delivery, &payload).to_string()))
}

/// Give `event` to each target. Accepted if any took it, so that a sender
/// does not repeat it to those; the answer says which did not, and why.
fn schedule(targets: Vec<(Arc<Context_>, String, String)>, event: &str) -> (u16, Value) {
    let (mut events, mut refused) = (Vec::new(), Vec::new());
    let mut full = None;
    for (context, run_id, action) in targets {
        let Ok(_admission) = context.admit() else {
            continue;
        };
        let event = Scheduled::Text(event.to_string());
        match schedule_event(&context, &run_id, &action, event) {
            (202, answer) => events.push(json!({"action": action, "tag": answer["tag"]})),
            (400, answer) => refused.push(json!({"action": action, "error": answer["error"]})),
            (429, answer) => {
                refused.push(json!({"action": action, "error": answer["error"]}));
                full = Some(answer["error"].clone());
            }
            // Starting, stopping or gone since: as if it were not there.
            _ => {}
        }
    }
    match (events.is_empty(), refused.is_empty()) {
        (true, true) => (
            503,
            json!({"error": "no running workflow is taking events from this source now"}),
        ),
        (true, false) => match full {
            Some(error) => (429, json!({"error": error, "refused": refused})),
            None => (
                400,
                json!({"error": "the value does not fit", "refused": refused}),
            ),
        },
        (false, true) => (202, json!({ "events": events })),
        (false, false) => (202, json!({"events": events, "refused": refused})),
    }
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
}
