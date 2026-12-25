//! systemd's readiness protocol (sd_notify(3)), for a session daemon run by a
//! `Type=notify` unit: newline-separated `KEY=VALUE` assignments in one
//! datagram to the Unix socket `NOTIFY_SOCKET` names. A leading `@` names a
//! socket in the abstract namespace. Without `NOTIFY_SOCKET` nothing is sent.
//!
//! `omar up` detaches the daemon, so the unit needs `NotifyAccess=all`; the
//! daemon's `MAINPID=` then hands systemd the process to watch.
//!
//! Mission Control's upgrade stops the daemon and starts its successor from a
//! detached `omar upgrade`, which gets the socket: it claims `MAINPID` before
//! the stop (sent as a hand-off, so the daemon skips `STOPPING=1`) and hands
//! it to the successor after.

use std::ffi::{OsStr, OsString};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixDatagram;
use std::path::Path;
use std::sync::OnceLock;

static SOCKET: OnceLock<Option<OsString>> = OnceLock::new();

/// Names, for a detached `omar upgrade`, the session the unit supervises;
/// other sessions it restarts are not this unit's.
pub const SESSION_VAR: &str = "OMAR_NOTIFY_SESSION";

/// Take `NOTIFY_SOCKET` out of the environment, before any thread starts.
/// The daemon reports for itself; the tmux server and agents it starts must
/// not inherit a channel to its supervisor.
pub fn take_from_env() {
    let socket = std::env::var_os("NOTIFY_SOCKET");
    std::env::remove_var("NOTIFY_SOCKET");
    let _ = SOCKET.set(socket);
}

/// The supervisor's socket, for a successor to report to.
pub fn socket() -> Option<&'static OsStr> {
    SOCKET.get()?.as_deref()
}

/// In a detached `omar upgrade`: the unit's socket, if `session` is the one
/// whose Mission Control started it (`SESSION_VAR`).
pub fn unit_socket_for(session: &str) -> Option<OsString> {
    if std::env::var(SESSION_VAR).ok().as_deref() != Some(session) {
        return None;
    }
    std::env::var_os("NOTIFY_SOCKET")
}

/// Send `state` to the supervisor, if there is one. Best effort: a failure is
/// logged, never fatal.
pub fn notify(state: &str) {
    if let Some(Some(socket)) = SOCKET.get() {
        if let Err(error) = send(socket, state) {
            eprintln!(
                "Warning: sd_notify to {}: {error}",
                socket.to_string_lossy()
            );
        }
    }
}

/// One datagram with `state` to the socket at `address`, in `NOTIFY_SOCKET`'s
/// syntax: an absolute path, or `@name` for an abstract socket (Linux only).
pub fn send(address: &OsStr, state: &str) -> io::Result<()> {
    let socket = UnixDatagram::unbound()?;
    let bytes = address.as_bytes();
    match bytes.first() {
        Some(b'/') => socket.send_to(state.as_bytes(), Path::new(address))?,
        #[cfg(target_os = "linux")]
        Some(b'@') => {
            use std::os::linux::net::SocketAddrExt;
            let address = std::os::unix::net::SocketAddr::from_abstract_name(&bytes[1..])?;
            socket.send_to_addr(state.as_bytes(), &address)?
        }
        _ => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "unsupported NOTIFY_SOCKET address",
            ))
        }
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn receive(socket: &UnixDatagram) -> String {
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut buffer = [0u8; 512];
        let len = socket.recv(&mut buffer).unwrap();
        String::from_utf8_lossy(&buffer[..len]).into_owned()
    }

    #[test]
    fn sends_ready_and_mainpid_to_a_path_socket() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notify.sock");
        let listener = UnixDatagram::bind(&path).unwrap();
        send(path.as_os_str(), "READY=1\nMAINPID=4242").unwrap();
        assert_eq!(receive(&listener), "READY=1\nMAINPID=4242");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn sends_to_an_abstract_socket() {
        use std::os::linux::net::SocketAddrExt;
        let name = format!("omar-sd-notify-test-{}", uuid::Uuid::new_v4());
        let address = std::os::unix::net::SocketAddr::from_abstract_name(name.as_bytes()).unwrap();
        let listener = UnixDatagram::bind_addr(&address).unwrap();
        send(OsStr::new(&format!("@{name}")), "STOPPING=1").unwrap();
        assert_eq!(receive(&listener), "STOPPING=1");
    }

    #[test]
    fn rejects_a_relative_address() {
        let error = send(OsStr::new("relative.sock"), "READY=1").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }
}
