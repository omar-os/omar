//! Mission Control on a Unix socket (`omar up --http-socket`), for a proxy
//! on the same machine that terminates HTTPS. The socket is mode 0660, in a
//! group of the operator's choosing: the proxy, in that group, can connect;
//! other users cannot. See `Serve::serve_unix` for how its requests are taken.

use std::fs;
use std::io;
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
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
        // Where it really is: every step below is by this path, checked.
        let parent = fs::canonicalize(parent)
            .with_context(|| format!("cannot open {}", parent.display()))?;
        let path = parent.join(name);
        let existing = fs::symlink_metadata(&path).ok();
        check_dirs(&parent, existing.as_ref())?;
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
            match UnixStream::connect(&path) {
                Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {
                    remove_if_same(&path, (metadata.dev(), metadata.ino()))?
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
            // Mode and group set without following a symlink. Not by umask
            // around bind: umask is the process's, so other threads' new
            // files would lose bits too (a new 0700 directory becomes 0600).
            let c_staged = std::ffi::CString::new(staged.as_os_str().as_encoded_bytes())?;
            // SAFETY: a valid NUL-terminated path, read for the call only.
            let code = unsafe {
                libc::fchmodat(
                    libc::AT_FDCWD,
                    c_staged.as_ptr(),
                    0o660,
                    libc::AT_SYMLINK_NOFOLLOW,
                )
            };
            if code != 0 {
                return Err(io::Error::last_os_error().into());
            }
            if let Some(gid) = gid {
                std::os::unix::fs::lchown(&staged, None, Some(gid)).with_context(|| {
                    format!(
                        "cannot give the socket to group {}: is this user in it?",
                        group.unwrap_or_default()
                    )
                })?;
            }
            let metadata = fs::symlink_metadata(&staged)?;
            fs::hard_link(&staged, &path)?;
            Ok::<_, anyhow::Error>((listener, (metadata.dev(), metadata.ino())))
        })();
        let _ = fs::remove_file(&staged);
        let _ = fs::remove_dir(&staging);
        let (listener, id) =
            bound.with_context(|| format!("cannot serve on {}", path.display()))?;
        Ok((listener, Self { path, id }))
    }
}

/// Only this user (or root) may rename or unlink in any directory down to
/// `parent`, so what is checked at the socket's path stays what is there.
/// `parent` itself may be shared if sticky and any socket already there is
/// ours.
fn check_dirs(parent: &Path, existing: Option<&fs::Metadata>) -> Result<()> {
    for dir in parent.ancestors() {
        let metadata =
            fs::symlink_metadata(dir).with_context(|| format!("cannot open {}", dir.display()))?;
        anyhow::ensure!(metadata.is_dir(), "{} is not a directory", dir.display());
        anyhow::ensure!(
            metadata.uid() == euid() || metadata.uid() == 0,
            "{} belongs to another user: put the socket in a directory of this user's or root's",
            dir.display()
        );
        let mode = metadata.mode();
        let sticky = dir == parent
            && mode & 0o1000 != 0
            && existing.is_none_or(|socket| socket.uid() == euid());
        anyhow::ensure!(
            mode & 0o022 == 0 || sticky,
            "{} is writable by other users: put the socket in a directory only this user can write",
            dir.display()
        );
    }
    Ok(())
}

/// Unlink `path` if it is still the file `id` names, not following a link.
fn remove_if_same(path: &Path, id: (u64, u64)) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if (metadata.dev(), metadata.ino()) == id => fs::remove_file(path),
        _ => Ok(()),
    }
}

/// `omar up --http-socket` needs root's password, as beyond loopback: the
/// socket is there for a proxy that puts Mission Control online.
pub fn check_password(home: &Path, path: &Path) -> Result<()> {
    anyhow::ensure!(
        crate::vault::Vault::at(home).exists(),
        "refusing to serve {} with no password: no browser could sign in. \
         Set root's password first: omar passwd",
        path.display()
    );
    Ok(())
}

fn euid() -> u32 {
    // SAFETY: geteuid cannot fail.
    unsafe { libc::geteuid() }
}

impl Drop for HttpSocket {
    fn drop(&mut self) {
        let _ = remove_if_same(&self.path, self.id);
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
    use std::os::unix::fs::PermissionsExt;

    /// Under target/, not the shared, sticky temp directory, which no
    /// socket's ancestor may be. Short: a socket path must fit in about 100
    /// bytes.
    fn scratch() -> PathBuf {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/hs");
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        check_dirs(&root, None).expect("the checkout must be writable by this user alone");
        let dir = root.join(&uuid::Uuid::new_v4().to_string()[..8]);
        fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
        dir
    }

    fn mkdir(path: &Path, mode: u32) -> PathBuf {
        fs::create_dir(path).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        path.to_path_buf()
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

    #[test]
    fn a_symlinked_parent_is_checked_where_it_leads() {
        // Safe as named (link -> a 0700 directory), not where it leads.
        let dir = scratch();
        let open = mkdir(&dir.join("o"), 0o777);
        let real = mkdir(&open.join("r"), 0o700);
        std::os::unix::fs::symlink(&real, dir.join("l")).unwrap();
        let error = HttpSocket::bind(&dir.join("l/mc.sock"), None)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("writable by other users"), "{error}");
        assert!(error.contains(&open.display().to_string()), "{error}");
        assert_eq!(fs::read_dir(&real).unwrap().count(), 0);
    }

    #[test]
    fn an_ancestor_others_can_write_is_refused_even_if_sticky() {
        // Another user could rename `inner` away and put a symlink there.
        let dir = scratch();
        let open = mkdir(&dir.join("o"), 0o777);
        let inner = mkdir(&open.join("i"), 0o700);
        for mode in [0o777, 0o1777, 0o775] {
            fs::set_permissions(&open, fs::Permissions::from_mode(mode)).unwrap();
            let error = HttpSocket::bind(&inner.join("mc.sock"), None)
                .err()
                .unwrap()
                .to_string();
            assert!(error.contains("writable by other users"), "{error}");
            assert_eq!(fs::read_dir(&inner).unwrap().count(), 0);
        }
    }

    #[test]
    fn a_symlink_at_the_socket_name_is_not_followed() {
        let dir = scratch();
        let vault = dir.join("vault");
        fs::write(&vault, "secret").unwrap();
        fs::set_permissions(&vault, fs::Permissions::from_mode(0o600)).unwrap();
        let path = dir.join("mc.sock");
        std::os::unix::fs::symlink(&vault, &path).unwrap();
        let error = HttpSocket::bind(&path, None).err().unwrap().to_string();
        assert!(error.contains("not a socket"), "{error}");
        // Planted after bind: drop leaves the link and what it names alone.
        let other = dir.join("other.sock");
        let (_listener, socket) = HttpSocket::bind(&other, None).unwrap();
        fs::remove_file(&other).unwrap();
        std::os::unix::fs::symlink(&vault, &other).unwrap();
        drop(socket);
        assert!(fs::symlink_metadata(&other).unwrap().is_symlink());
        let metadata = fs::metadata(&vault).unwrap();
        assert_eq!(metadata.mode() & 0o7777, 0o600);
        assert_eq!(fs::read_to_string(&vault).unwrap(), "secret");
    }

    #[test]
    fn omar_up_http_socket_with_no_password_is_refused() {
        let home = scratch();
        let path = home.join("mc.sock");
        let error = check_password(&home, &path).err().unwrap().to_string();
        assert!(error.contains("with no password"), "{error}");
        fs::write(home.join("vault"), "").unwrap();
        check_password(&home, &path).unwrap();
    }
}
