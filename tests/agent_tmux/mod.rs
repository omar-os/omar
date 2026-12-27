//! Where an OMAR session's agents are in tmux: each on a server of its own,
//! named from the session's server and the agent's tmux session
//! (`TmuxClient::on` in src/tmux/client.rs).
#![allow(dead_code)]

use sha2::{Digest, Sha256};
use std::path::PathBuf;

fn hash(text: &str, length: usize) -> String {
    format!("{:x}", Sha256::digest(text.as_bytes()))[..length].to_string()
}

fn socket_directory() -> PathBuf {
    PathBuf::from(std::env::var("TMUX_TMPDIR").unwrap_or_else(|_| "/tmp".into()))
        .join(format!("tmux-{}", unsafe { libc::getuid() }))
}

/// The server `session` is on: its own, or the shared one for a session the
/// test itself made there.
pub fn server_of(shared: &str, session: &str) -> String {
    let session = session.trim_start_matches('=').trim_end_matches(':');
    let own = format!("omar.{}.{}", hash(shared, 8), hash(session, 12));
    if socket_directory().join(&own).exists() {
        own
    } else {
        shared.to_string()
    }
}

/// The shared server and every agent's, including those that have ended.
pub fn servers(shared: &str) -> Vec<String> {
    let prefix = format!("omar.{}.", hash(shared, 8));
    let agents = std::fs::read_dir(socket_directory())
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with(&prefix));
    std::iter::once(shared.to_string()).chain(agents).collect()
}
