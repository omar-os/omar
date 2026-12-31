//! The machine's upgrade service, for an omar its user cannot install over.
//!
//! `/etc/omar/upgrade-service.toml`, or the file `OMAR_UPGRADE_SERVICE_CONFIG`
//! names, holds `socket`: the Unix socket of a service that installs builds
//! for whoever connects, told apart by the kernel's peer credentials. The file
//! is read on each request, never at start, so a bad one stops no daemon.

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde_json::{json, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::upgrade::Status;

const DEFAULT_PATH: &str = "/etc/omar/upgrade-service.toml";
pub const NO_ANSWER: &str = "the upgrade service does not answer; try again in a minute";
/// For the whole exchange, connecting included.
const PATIENCE: Duration = Duration::from_secs(5);
const MAX_ANSWER: usize = 64 * 1024;

pub fn config_path() -> PathBuf {
    std::env::var_os("OMAR_UPGRADE_SERVICE_CONFIG")
        .map_or_else(|| PathBuf::from(DEFAULT_PATH), PathBuf::from)
}

/// Unknown keys are ignored: a later build may know them.
#[derive(Debug, Deserialize)]
pub struct Service {
    socket: PathBuf,
}

/// What `GET /v1/upgrade` answers. Both keys must be there: without a status,
/// the page would stop following its upgrade.
#[derive(Deserialize)]
pub struct State {
    #[serde(deserialize_with = "Option::deserialize")]
    pub refusal: Option<String>,
    #[serde(deserialize_with = "Option::deserialize")]
    pub status: Option<Status>,
}

/// The service the file at `config` names: none without the file, and why not
/// if the file is no good.
pub fn find(config: &Path) -> Option<Result<Service, String>> {
    let parsed = match std::fs::read_to_string(config) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return None,
        Err(error) => Err(format!("cannot read {}: {error}", config.display())),
        Ok(text) => toml::from_str::<Service>(&text)
            .map_err(|error| {
                let why = error.message().replace('\n', "; ");
                format!("invalid {}: {why}", config.display())
            })
            .and_then(|service| {
                if service.socket.is_absolute() {
                    Ok(service)
                } else {
                    Err(format!(
                        "socket in {} is not an absolute path",
                        config.display()
                    ))
                }
            }),
    };
    Some(parsed.map_err(|reason| format!("the upgrade service is not set up correctly: {reason}")))
}

impl Service {
    /// This user's last upgrade, and why another would be refused. `None`
    /// when the service gives no proper answer; so does `start`.
    pub fn state(&self) -> Option<State> {
        match self.ask("GET", "")? {
            (200, body) => serde_json::from_value(body).ok(),
            _ => None,
        }
    }

    /// Ask for an upgrade: the code and body to answer the browser with.
    pub fn start(&self, target: &str) -> Option<(u16, Value)> {
        let (code, mut body) = self.ask("POST", &json!({ "target": target }).to_string())?;
        let status = |body: &Value| serde_json::from_value::<Status>(body.clone()).ok();
        match code {
            202 => body = json!(status(&body)?),
            409 => {
                body["error"].as_str()?;
                body["status"] = json!(status(&body["status"])?);
            }
            400 | 403 | 413 | 429 | 500 => {
                body["error"].as_str()?;
            }
            // Never a 401: the page would reload to sign in.
            _ => return None,
        }
        Some((code, body))
    }

    fn ask(&self, method: &str, body: &str) -> Option<(u16, Value)> {
        // Not std's blocking socket: its connect has no timeout, and waits
        // for as long as a stuck service's queue is full.
        let (code, body) = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?
            .block_on(async {
                tokio::time::timeout(PATIENCE, exchange(&self.socket, method, body)).await
            })
            .ok()??;
        Some((code, serde_json::from_slice(&body).ok()?))
    }
}

async fn exchange(socket: &Path, method: &str, body: &str) -> Option<(u16, Vec<u8>)> {
    let mut stream = tokio::net::UnixStream::connect(socket).await.ok()?;
    let request = format!(
        "{method} /v1/upgrade HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\
         Content-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    // A refusal can come before all of it is read, and still counts.
    let _ = stream.write_all(request.as_bytes()).await;
    let mut answer = Vec::new();
    loop {
        if stream.read_buf(&mut answer).await.ok()? == 0 || answer.len() > MAX_ANSWER {
            return None;
        }
        if let Some(complete) = parse(&answer) {
            return Some(complete);
        }
    }
}

/// The code and body of an HTTP answer, once all of it is there. An answer
/// that can be read two ways is none.
fn parse(answer: &[u8]) -> Option<(u16, Vec<u8>)> {
    let number = |text: &str| {
        text.bytes()
            .all(|b| b.is_ascii_digit())
            .then(|| text.parse().ok())?
    };
    let end = answer.windows(4).position(|four| four == b"\r\n\r\n")?;
    let mut lines = std::str::from_utf8(&answer[..end]).ok()?.split("\r\n");
    let (code, _) = lines.next()?.strip_prefix("HTTP/1.1 ")?.split_once(' ')?;
    let mut length = None;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        if name.eq_ignore_ascii_case("transfer-encoding") {
            return None;
        }
        if name.eq_ignore_ascii_case("content-length")
            && length.replace(number(value.trim())?).is_some()
        {
            return None;
        }
    }
    let body = answer[end + 4..].get(..length?)?;
    let code = (code.len() == 3).then(|| number(code))??;
    Some((u16::try_from(code).ok()?, body.to_vec()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixListener;
    use std::sync::mpsc;
    use std::time::Instant;

    const STATUS: &str = r#"{"id":"5f0c1e0b7a2d4c3e9f8a6b5c4d3e2f10","target":"latest","stage":"downloading","from":"v0.5.1","to":null,"message":null,"error":null}"#;

    /// A service that answers each request with the next of `answers`, and
    /// what it was sent. With none left, it says nothing and hangs up.
    fn stand_in(dir: &Path, answers: Vec<String>) -> (Service, mpsc::Receiver<String>) {
        let socket = dir.join("upgrade.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let (sender, requests) = mpsc::channel();
        std::thread::spawn(move || {
            for answer in answers {
                let (mut stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let (mut request, mut length) = (String::new(), 0);
                while !request.ends_with("\r\n\r\n") {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    if let Some(value) = line.strip_prefix("Content-Length: ") {
                        length = value.trim().parse().unwrap();
                    }
                    request.push_str(&line);
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                request.push_str(std::str::from_utf8(&body).unwrap());
                sender.send(request).unwrap();
                if answer.is_empty() {
                    // Silent: holds the connection until the other side goes.
                    let _ = reader.read(&mut [0]);
                }
                let _ = stream.write_all(answer.as_bytes());
            }
        });
        (Service { socket }, requests)
    }

    fn http(code: u16, body: &str) -> String {
        format!(
            "HTTP/1.1 {code} Any\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    }

    #[test]
    fn the_state_and_every_listed_answer_are_relayed() {
        let dir = tempfile::tempdir().unwrap();
        let waiting = STATUS.replace("downloading", "waiting");
        let busy = format!(r#"{{"error":"an upgrade is already in progress","status":{STATUS}}}"#);
        let refused = r#"{"error":"a reason"}"#;
        let mut answers = vec![
            http(200, r#"{"refusal": null, "status": null}"#),
            http(200, &format!(r#"{{"refusal":"off","status":{STATUS}}}"#)),
            http(202, &waiting),
            http(409, &busy),
        ];
        let plain = [400, 403, 413, 429, 500];
        answers.extend(plain.map(|code| http(code, refused)));
        let (service, requests) = stand_in(dir.path(), answers);

        let idle = service.state().unwrap();
        assert!(idle.refusal.is_none() && idle.status.is_none());
        let sent = requests.recv().unwrap();
        assert!(sent.starts_with("GET /v1/upgrade HTTP/1.1\r\n"), "{sent}");
        assert!(sent.contains("\r\nHost: localhost\r\n"), "{sent}");
        assert!(sent.contains("\r\nConnection: close\r\n"), "{sent}");
        let state = service.state().unwrap();
        assert_eq!(state.refusal.as_deref(), Some("off"));
        assert_eq!(state.status.unwrap().from, "v0.5.1");
        requests.recv().unwrap();

        // The browser gets the service's status, with the pid it ignores.
        let mut expected: Value = serde_json::from_str(&waiting).unwrap();
        expected["pid"] = json!(0);
        assert_eq!(service.start("latest"), Some((202, expected)));
        let sent = requests.recv().unwrap();
        assert!(sent.starts_with("POST /v1/upgrade HTTP/1.1\r\n"), "{sent}");
        assert!(
            sent.ends_with("\r\n\r\n{\"target\":\"latest\"}"),
            "only a target: {sent}"
        );
        let (code, body) = service.start("dev").unwrap();
        assert_eq!(
            (code, &body["status"]["stage"]),
            (409, &json!("downloading"))
        );
        assert_eq!(body["error"], "an upgrade is already in progress");
        for code in plain {
            let refused = serde_json::from_str(refused).unwrap();
            assert_eq!(service.start("dev"), Some((code, refused)));
        }
    }

    #[test]
    fn improper_answers_are_none() {
        let nonsense = STATUS.replace("downloading", "teleporting");
        let oversized = format!(
            r#"{{"refusal":"{}","status":null}}"#,
            "x".repeat(MAX_ANSWER)
        );
        let (ok, accepted) = ("HTTP/1.1 200 OK", "HTTP/1.1 202 Accepted");
        let framed = |get: &str, post: &str, header: &str| {
            let answer = |line: &str, body: &str| {
                format!(
                    "{line}\r\nContent-Length: {}\r\n{header}\r\n{body}",
                    body.len()
                )
            };
            let idle = r#"{"refusal":null,"status":null}"#;
            (answer(get, idle), answer(post, STATUS))
        };
        // The same answers framed properly are taken.
        let dir = tempfile::tempdir().unwrap();
        let (get, post) = framed(ok, accepted, "");
        let (service, _requests) = stand_in(dir.path(), vec![get, post]);
        assert!(service.state().is_some());
        assert_eq!(service.start("dev").unwrap().0, 202);
        for (get, post) in [
            // Cut short.
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 99\r\n\r\n{".into(),
                "HTTP/1.1 202".into(),
            ),
            (http(200, &oversized), http(400, &oversized)),
            // Proper bodies, framed wrongly.
            framed("HTTP/1.1 2000 OK", "HTTP/1.1 2020 Accepted", ""),
            framed("HTTP/1.1 20 OK", "HTTP/1.1 +02 Accepted", ""),
            framed("HTTP/1.1200 OK", "HTTP/2 202 Accepted", ""),
            framed(ok, accepted, "Content-Length: 2\r\n"),
            framed(ok, accepted, "content-length: 9999\r\n"),
            framed(ok, accepted, "Transfer-Encoding: chunked\r\n"),
            framed(ok, accepted, "not a header\r\n"),
            (http(200, "<html>"), http(202, "<html>")),
            (http(200, "{}"), http(202, "{}")),
            (
                http(200, &format!(r#"{{"refusal":null,"status":{nonsense}}}"#)),
                http(202, &nonsense),
            ),
            (http(200, "[]"), http(409, r#"{"error":"busy"}"#)),
            (
                http(401, r#"{"error":"sign in"}"#),
                http(401, r#"{"error":"sign in"}"#),
            ),
            (
                http(404, r#"{"error":"no"}"#),
                http(404, r#"{"error":"no"}"#),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (service, _requests) = stand_in(dir.path(), vec![get.clone(), post.clone()]);
            assert!(service.state().is_none(), "{:.200}", get);
            assert_eq!(service.start("dev"), None, "{:.200}", post);
        }
    }

    #[test]
    fn a_service_that_never_answers_is_given_up_on() {
        let dir = tempfile::tempdir().unwrap();
        // Accepts, reads, and says nothing.
        let (silent, _requests) = stand_in(dir.path(), vec![String::new()]);
        let started = Instant::now();
        assert!(silent.state().is_none());
        // Never accepts, its queue full: std's connect would wait for good.
        let socket = dir.path().join("full.sock");
        let _listener = UnixListener::bind(&socket).unwrap();
        let _queued: Vec<_> = std::iter::from_fn(|| {
            let queued = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(tokio::net::UnixStream::connect(&socket))
                .ok()?;
            Some(queued.into_std().unwrap())
        })
        .take(5000)
        .collect();
        assert!(Service { socket }.state().is_none());
        assert!(started.elapsed() < PATIENCE * 3);
        // Nobody listens at all.
        let socket = dir.path().join("gone.sock");
        assert!(Service { socket }.start("dev").is_none());
    }

    #[test]
    fn only_an_absolute_socket_is_a_service_and_later_keys_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("upgrade-service.toml");
        assert!(find(&config).is_none(), "no file, no service");
        std::fs::write(
            &config,
            "socket = \"/run/example/upgrade.sock\"\nlater = 1\n",
        )
        .unwrap();
        let service = find(&config).unwrap().unwrap();
        assert_eq!(service.socket, Path::new("/run/example/upgrade.sock"));
        for (bad, why) in [
            ("socket = \"upgrade.sock\"\n", "not an absolute path"),
            ("sockets = 1\n", "missing field `socket`"),
            ("socket = \n", "invalid "),
        ] {
            std::fs::write(&config, bad).unwrap();
            let error = find(&config).unwrap().unwrap_err();
            assert!(
                error.starts_with("the upgrade service is not set up correctly: ")
                    && error.contains(why)
                    && !error.contains('\n'),
                "{error}"
            );
        }
        let error = find(dir.path()).unwrap().unwrap_err();
        assert!(error.contains("cannot read"), "{error}");
    }
}
