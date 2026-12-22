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
    /// Listen at `path`. A socket left there by a daemon that is gone is
    /// replaced; one that still answers, or anything not a socket, is not.
    pub fn bind(path: &Path, group: Option<&str>) -> Result<(UnixListener, Self)> {
        let gid = group.map(group_id).transpose()?;
        if let Ok(metadata) = fs::symlink_metadata(path) {
            anyhow::ensure!(
                metadata.file_type().is_socket(),
                "{} exists and is not a socket",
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
        // Bound in a private directory, given its mode and group there, then
        // linked into place: no one can connect before both are set, and a
        // socket that appeared at `path` meanwhile is never replaced.
        let name = path
            .file_name()
            .with_context(|| format!("{} names no file", path.display()))?;
        let staging = path.with_file_name(format!(
            ".{}.{}",
            name.to_string_lossy(),
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&staging);
        let bound = fs::DirBuilder::new()
            .mode(0o700)
            .create(&staging)
            .map_err(anyhow::Error::from)
            .and_then(|()| {
                let staged = staging.join("s");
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
                Ok(listener)
            });
        let _ = fs::remove_dir_all(&staging);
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
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn own_group() -> (String, u32) {
        // SAFETY: getegid cannot fail; getgrgid's result is read at once.
        let gid = unsafe { libc::getegid() };
        let group = unsafe { libc::getgrgid(gid) };
        assert!(!group.is_null(), "this test's group has a name");
        let name = unsafe { std::ffi::CStr::from_ptr((*group).gr_name) };
        (name.to_string_lossy().into_owned(), gid)
    }

    #[test]
    fn the_socket_is_0660_in_its_group_and_goes_on_drop() {
        let path = scratch().join("mc.sock");
        let (name, gid) = own_group();
        let (_listener, socket) = HttpSocket::bind(&path, Some(&name)).unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        assert!(metadata.file_type().is_socket());
        assert_eq!(metadata.mode() & 0o777, 0o660);
        assert_eq!(metadata.gid(), gid);
        // Nothing staged is left beside it.
        assert_eq!(fs::read_dir(path.parent().unwrap()).unwrap().count(), 1);
        UnixStream::connect(&path).unwrap();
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
