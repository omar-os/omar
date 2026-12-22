//! Mission Control on a Unix socket (`omar up --http-socket`), for a proxy
//! on the same machine that terminates HTTPS. The socket is mode 0660, in a
//! group of the operator's choosing: the proxy, in that group, can connect;
//! other users cannot. See `Serve::serve_unix` for how its requests are taken.

use std::fs;
use std::io;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The socket at its path; removed on drop unless something replaced it.
pub struct HttpSocket {
    path: PathBuf,
    /// Device and inode, to recognise it.
    id: (u64, u64),
}

impl HttpSocket {
    /// Listen at `path`. A socket of ours left there by a daemon that is gone
    /// is replaced; one that still answers, or anything else, is not.
    pub fn bind(path: &Path, group: Option<&str>) -> Result<(UnixListener, Self)> {
        let gid = group.map(group_id).transpose()?;
        let name = path
            .file_name()
            .with_context(|| format!("{} names no file", path.display()))?;
        let parent = match path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent,
            _ => Path::new("."),
        };
        let existing = fs::symlink_metadata(path).ok();
        check_parent(parent, existing.as_ref())?;
        if let Some(metadata) = existing {
            anyhow::ensure!(
                metadata.file_type().is_socket(),
                "{} exists and is not a socket",
                path.display()
            );
            anyhow::ensure!(
                metadata.uid() == euid(),
                "{} is another user's socket",
                path.display()
            );
            match UnixStream::connect(path) {
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                    fs::remove_file(path)?
                }
                Ok(_) => anyhow::bail!("{} is served by a running daemon", path.display()),
                Err(error) => {
                    return Err(error).with_context(|| format!("cannot check {}", path.display()))
                }
            }
        }
        // Bound in a fresh private directory, given its mode and group there,
        // then linked into place: no one can connect before both are set, and
        // a socket that appeared at `path` meanwhile is never replaced.
        let staging = loop {
            let staging = parent.join(format!(
                ".{}.{}",
                name.to_string_lossy(),
                uuid::Uuid::new_v4().simple()
            ));
            match fs::DirBuilder::new().mode(0o700).create(&staging) {
                Ok(()) => break staging,
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("cannot serve on {}", path.display()))
                }
            }
        };
        let staged = staging.join("s");
        let bound = (|| {
            let listener = UnixListener::bind(&staged)?;
            fs::set_permissions(&staged, fs::Permissions::from_mode(0o660))?;
            if let Some(gid) = gid {
                std::os::unix::fs::chown(&staged, None, Some(gid)).with_context(|| {
                    format!(
                        "cannot give the socket to group {}: is this user in it?",
                        group.unwrap_or_default()
                    )
                })?;
            }
            fs::hard_link(&staged, path)?;
            Ok::<_, anyhow::Error>(listener)
        })();
        let _ = fs::remove_file(&staged);
        let _ = fs::remove_dir(&staging);
        let listener = bound.with_context(|| format!("cannot serve on {}", path.display()))?;
        let metadata = fs::symlink_metadata(path)?;
        Ok((
            listener,
            Self {
                path: path.to_path_buf(),
                id: (metadata.dev(), metadata.ino()),
            },
        ))
    }
}

/// Only this user (or root) may rename or unlink in `parent`, so what is
/// checked at the socket's path stays what is removed there. A shared
/// directory will do if sticky and any socket already there is ours.
fn check_parent(parent: &Path, existing: Option<&fs::Metadata>) -> Result<()> {
    let dir =
        fs::File::open(parent).with_context(|| format!("cannot open {}", parent.display()))?;
    let metadata = dir.metadata()?;
    anyhow::ensure!(metadata.is_dir(), "{} is not a directory", parent.display());
    anyhow::ensure!(
        metadata.uid() == euid() || metadata.uid() == 0,
        "{} belongs to another user: put the socket in a directory of this user's or root's",
        parent.display()
    );
    let mode = metadata.mode();
    let sticky = mode & 0o1000 != 0 && existing.is_none_or(|socket| socket.uid() == euid());
    anyhow::ensure!(
        mode & 0o022 == 0 || sticky,
        "{} is writable by other users: put the socket in a directory only this user can write",
        parent.display()
    );
    Ok(())
}

fn euid() -> u32 {
    // SAFETY: geteuid cannot fail.
    unsafe { libc::geteuid() }
}

impl Drop for HttpSocket {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.path).is_ok_and(|m| (m.dev(), m.ino()) == self.id) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Copy one connection both ways to `backend` until both sides end.
pub fn relay(client: UnixStream, backend: SocketAddr) -> Result<()> {
    client.set_nonblocking(false)?;
    let upstream = TcpStream::connect(backend)?;
    let (mut from_client, mut to_upstream) = (client.try_clone()?, upstream.try_clone()?);
    let forward = std::thread::spawn(move || {
        let _ = io::copy(&mut from_client, &mut to_upstream);
        let _ = to_upstream.shutdown(Shutdown::Write);
    });
    let (mut upstream, mut client) = (upstream, client);
    let _ = io::copy(&mut upstream, &mut client);
    let _ = client.shutdown(Shutdown::Both);
    let _ = forward.join();
    Ok(())
}

fn group_id(name: &str) -> Result<u32> {
    let c_name = std::ffi::CString::new(name)?;
    // SAFETY: plain old data, filled in by getgrnam_r.
    let mut group: libc::group = unsafe { std::mem::zeroed() };
    let mut buffer = vec![0 as libc::c_char; 64 * 1024];
    let mut found = std::ptr::null_mut();
    // SAFETY: every pointer is valid for the call; `buffer`'s length goes with it.
    let code = unsafe {
        libc::getgrnam_r(
            c_name.as_ptr(),
            &mut group,
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    anyhow::ensure!(code == 0 && !found.is_null(), "no group named {name}");
    Ok(group.gr_gid)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        // Short: a socket path must fit in about 100 bytes.
        let dir = std::env::temp_dir().join(format!(
            "omar-hs-{}",
            &uuid::Uuid::new_v4().to_string()[..8]
        ));
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        dir
    }

    /// A group this user is in other than its own, which a new socket would
    /// not get unasked.
    fn other_group() -> Option<(String, u32)> {
        // SAFETY: getgroups fills at most `len` gids; getgrgid's result is
        // read at once.
        let own = unsafe { libc::getegid() };
        let mut gids = vec![0 as libc::gid_t; 256];
        let count = unsafe { libc::getgroups(gids.len() as libc::c_int, gids.as_mut_ptr()) };
        gids.truncate(count.max(0) as usize);
        gids.into_iter().filter(|&gid| gid != own).find_map(|gid| {
            let group = unsafe { libc::getgrgid(gid) };
            (!group.is_null()).then(|| {
                let name = unsafe { std::ffi::CStr::from_ptr((*group).gr_name) };
                (name.to_string_lossy().into_owned(), gid)
            })
        })
    }

    #[test]
    fn the_socket_is_0660_and_goes_on_drop() {
        let path = scratch().join("mc.sock");
        let (_listener, socket) = HttpSocket::bind(&path, None).unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(metadata.file_type().is_socket());
        assert_eq!(metadata.mode() & 0o777, 0o660);
        // Nothing staged is left beside it.
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        UnixStream::connect(&path).unwrap();
        drop(socket);
        assert!(!path.exists());
    }

    #[test]
    fn the_socket_is_given_to_the_group_named() {
        let Some((name, gid)) = other_group() else {
            eprintln!("skipped: this user is in no group but its own");
            return;
        };
        let path = scratch().join("mc.sock");
        let (_listener, _socket) = HttpSocket::bind(&path, Some(&name)).unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert_eq!(metadata.gid(), gid);
        assert_eq!(metadata.mode() & 0o777, 0o660);
    }

    #[test]
    fn a_directory_others_can_write_is_refused_unless_sticky() {
        let dir = scratch();
        let path = dir.join("mc.sock");
        for mode in [0o777, 0o775] {
            fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
            let error = HttpSocket::bind(&path, None).err().unwrap().to_string();
            assert!(error.contains("writable by other users"), "{error}");
            assert!(!path.exists());
        }
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o1777)).unwrap();
        let (_listener, socket) = HttpSocket::bind(&path, None).unwrap();
        drop(socket);
        assert!(!path.exists());
    }

    #[test]
    fn a_dead_socket_is_replaced_and_a_live_one_or_a_file_is_not() {
        let dir = scratch();
        let path = dir.join("mc.sock");
        drop(UnixListener::bind(&path).unwrap());
        let (_live, socket) = HttpSocket::bind(&path, None).unwrap();
        let error = HttpSocket::bind(&path, None).err().unwrap().to_string();
        assert!(error.contains("served by a running daemon"), "{error}");
        drop(socket);
        let file = dir.join("file");
        fs::write(&file, "keep me").unwrap();
        let error = HttpSocket::bind(&file, None).err().unwrap().to_string();
        assert!(error.contains("not a socket"), "{error}");
        assert_eq!(fs::read_to_string(&file).unwrap(), "keep me");
    }

    #[test]
    fn a_group_that_does_not_exist_is_named() {
        let path = scratch().join("mc.sock");
        let error = HttpSocket::bind(&path, Some("omar-no-such-group"))
            .err()
            .unwrap()
            .to_string();
        assert_eq!(error, "no group named omar-no-such-group");
        assert!(!path.exists());
    }

    #[test]
    fn a_replaced_socket_is_left_alone() {
        let path = scratch().join("mc.sock");
        let (_listener, socket) = HttpSocket::bind(&path, None).unwrap();
        fs::remove_file(&path).unwrap();
        let _other = UnixListener::bind(&path).unwrap();
        drop(socket);
        assert!(path.exists());
    }
}
