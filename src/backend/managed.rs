//! The client side of OMAR's protocol runner: a backend process OMAR owns,
//! with a durable inbox that never writes to a terminal composer.

use std::io::Write;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;

use anyhow::Result;

use super::WRITE_TIMEOUT;

/// The stamp a session carries when its launch line names a runner socket.
pub(crate) fn stamp(command: &str) -> Option<String> {
    managed_launch_socket(command).map(|socket| format!("managed:{}", socket.display()))
}

pub(crate) fn from_stamp(stamp: &str) -> Option<PathBuf> {
    let rest = stamp.strip_prefix("managed:")?;
    (!rest.is_empty()).then(|| PathBuf::from(rest))
}

/// The native conversation the runner behind `stamp` holds, once it has one.
pub(crate) fn conversation_id(stamp: &str) -> Option<String> {
    let socket = from_stamp(stamp)?;
    std::fs::read_to_string(crate::backend::runner::session_file(&socket))
        .ok()
        .filter(|id| !id.trim().is_empty())
}

/// Hand a message to the runner's inbox. A reply names the accepted message;
/// anything else is a rejection, and nothing was queued.
pub(crate) fn deliver(socket: &std::path::Path, text: &str) -> Result<()> {
    let reply = request(socket, &serde_json::json!({"text": text}))?;
    anyhow::ensure!(
        reply["accepted"].is_string(),
        "protocol inbox rejected message: {reply}"
    );
    Ok(())
}

/// Hand a message from the operator to the runner: it joins the running
/// turn when the backend can take it mid-turn, else waits for the next one.
pub(crate) fn deliver_operator(socket: &std::path::Path, text: &str) -> Result<()> {
    let reply = request(socket, &serde_json::json!({"text": text, "operator": true}))?;
    anyhow::ensure!(
        reply["accepted"].is_string(),
        "protocol inbox rejected message: {reply}"
    );
    Ok(())
}

/// Ask the runner to stop its turn through the backend's protocol.
pub(crate) fn interrupt(socket: &std::path::Path) -> Result<super::Interrupt> {
    let reply = request(socket, &serde_json::json!({"interrupt": true}))?;
    Ok(if reply["interrupted"] == true {
        super::Interrupt::Stopped
    } else {
        super::Interrupt::Idle
    })
}

fn request(socket: &std::path::Path, request: &serde_json::Value) -> Result<serde_json::Value> {
    use std::io::BufRead;
    let mut stream = UnixStream::connect(socket)?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    stream.set_read_timeout(Some(WRITE_TIMEOUT))?;
    writeln!(stream, "{request}")?;
    let mut reply = String::new();
    std::io::BufReader::new(stream).read_line(&mut reply)?;
    Ok(serde_json::from_str(&reply)?)
}

/// The backend line a runner launch keeps in its config, for tests that
/// check what the backend is started with.
#[cfg(test)]
pub(crate) fn runner_command(line: &str) -> String {
    let path = line
        .split("--config-file ")
        .nth(1)
        .and_then(unquote_single)
        .expect("a runner launch");
    let config: crate::backend::runner::Config =
        serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    config.command
}

/// Read the per-pane endpoint without changing or interpreting CODEX_HOME.
/// Preserve support for already-running legacy launches during the transition.
pub(crate) fn managed_launch_socket(command: &str) -> Option<PathBuf> {
    let assignment = command.split_once("export OMAR_AGENT_SOCKET=")?.1;
    unquote_single(assignment).map(PathBuf::from)
}

/// Undo `shell_single_quote`: read one `'...'` word, in which a literal quote
/// appears as `'\''`.
pub(crate) fn unquote_single(text: &str) -> Option<String> {
    let mut rest = text.strip_prefix('\'')?;
    let mut out = String::new();
    loop {
        let (chunk, tail) = rest.split_once('\'')?;
        out.push_str(chunk);
        match tail.strip_prefix("\\''") {
            // An escaped quote: the word continues.
            Some(tail) => {
                out.push('\'');
                rest = tail;
            }
            // Anything else closes the word.
            None => return Some(out),
        }
    }
}
