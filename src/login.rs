//! Who may use a session's daemon once root has a password: a browser signed
//! in on the login screen, or a local tool holding this serve's token. With
//! no password (no vault), nothing is asked, as before; but a daemon serving
//! beyond loopback (`--listen`) always asks.
//!
//! - One user, the vault's `root`, who signs in as the Linux account running
//!   the daemon (`ubuntu`, say: its effective uid's name) or as `root`, the
//!   name before. The password is checked against the vault's sign-in hash
//!   (its own Argon2id salt), which needs no key, so it works while the vault
//!   is locked; a sign-in then unlocks the vault in this daemon if it is
//!   locked.
//! - A sign-in is a 256-bit random token in an `HttpOnly; Secure;
//!   SameSite=Strict` cookie, 14 days. Only its SHA-256 is kept, in the
//!   sealed vault record `omar/login/root`, tagged with this daemon's random
//!   instance id: a restart (which locks the vault anyway) signs every
//!   browser out, and a copy of the vault cannot be replayed as a cookie.
//! - 5 wrong passwords in a row lock sign-in for a minute (in memory).
//! - Local tools (the CLI's HTTP clients, messaging connectors) send the
//!   per-serve token from a 0600 file in the session's directory: it proves
//!   the caller is this Unix user, as the control socket's peer check does.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use base64::Engine;
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::vault::{Holder, VaultError};

/// The vault's one user: the operator, who can do everything.
const USER: &str = crate::vault::ROOT;

/// The name to sign in with: the Linux account running this process, by its
/// effective uid (not `$USER`, which the environment sets), or `root` if it
/// has no name.
pub fn user() -> &'static str {
    static NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    NAME.get_or_init(|| account_name().unwrap_or_else(|| USER.to_string()))
}

/// Whether `name` signs in as the one user: this account's name, or `root`,
/// which every release before took (and existing scripts may send).
pub fn accepts(name: &str) -> bool {
    name == user() || name == USER
}

fn account_name() -> Option<String> {
    let mut entry = std::mem::MaybeUninit::<libc::passwd>::uninit();
    let mut found = std::ptr::null_mut();
    let mut buffer = vec![0 as libc::c_char; 4096];
    // SAFETY: geteuid cannot fail; getpwuid_r writes only into `entry` and
    // `buffer`, whose length it is given, and sets `found` to `entry` or null.
    let status = unsafe {
        libc::getpwuid_r(
            libc::geteuid(),
            entry.as_mut_ptr(),
            buffer.as_mut_ptr(),
            buffer.len(),
            &mut found,
        )
    };
    if status != 0 || found.is_null() {
        return None;
    }
    // SAFETY: found, so `entry` is filled and its name points into `buffer`.
    let name = unsafe { std::ffi::CStr::from_ptr(entry.assume_init().pw_name) };
    let name = name.to_str().ok()?;
    (!name.is_empty()).then(|| name.to_string())
}

/// How long a sign-in lasts (unless the daemon restarts first).
pub const LOGIN_SECONDS: u64 = 14 * 24 * 60 * 60;
/// Wrong passwords before anyone must wait, and how long.
const ATTEMPTS: u32 = 5;
const LOCKOUT: Duration = Duration::from_secs(60);
/// The local token's file, in the session's directory.
const TOKEN_FILE: &str = "serve.token";

/// The sealed login record.
#[derive(Default, Serialize, Deserialize)]
struct Record {
    /// By the SHA-256 of each login token, hex.
    logins: BTreeMap<String, Entry>,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    expires: u64,
    /// The session directory of the daemon that signed it in (one vault
    /// serves every session), and that daemon's instance id.
    session: String,
    serve: String,
}

pub enum SignIn {
    /// The token the browser keeps.
    Token(Zeroizing<String>),
    WrongPassword,
    LockedOut(Duration),
}

pub struct Login {
    vault: Arc<Holder>,
    session: String,
    instance: String,
    /// This daemon listens beyond loopback: sign-in is required even if the
    /// vault is removed while it runs.
    public: AtomicBool,
    token: Zeroizing<String>,
    /// Wrong passwords in a row, and when the last one came. In memory, not
    /// in the sealed record: failures come exactly when no one has given the
    /// password that unlocks it.
    failures: Mutex<(u32, Instant)>,
}

impl Login {
    /// Root's logins for the daemon of the session in `directory`, which
    /// gets a new local token file.
    pub fn new(vault: Arc<Holder>, directory: &Path) -> Result<Self> {
        let token = random_token();
        write_token(directory, &token)?;
        Ok(Self {
            vault,
            session: directory.display().to_string(),
            instance: random_token().to_string(),
            public: AtomicBool::new(false),
            token,
            failures: Mutex::new((0, Instant::now())),
        })
    }

    pub fn vault(&self) -> &Arc<Holder> {
        &self.vault
    }

    /// From now on, require a sign-in or the local token whatever happens.
    pub fn set_public(&self) {
        self.public.store(true, Ordering::SeqCst);
    }

    /// Whether requests must carry a sign-in or the local token.
    pub fn required(&self) -> bool {
        self.public.load(Ordering::SeqCst) || self.vault.has_password()
    }

    /// Whether `token` is this daemon's local token.
    pub fn is_local(&self, token: &str) -> bool {
        same(token.as_bytes(), self.token.as_bytes())
    }

    pub fn sign_in(&self, user: &str, password: &str) -> Result<SignIn> {
        if let Some(wait) = self.locked_out() {
            return Ok(SignIn::LockedOut(wait));
        }
        // Checked against a hash either way, so a wrong name or an unset
        // password takes as long to refuse as a wrong password.
        if !(self.vault.check_signin(USER, password)? && accepts(user)) {
            self.failed();
            return Ok(SignIn::WrongPassword);
        }
        *self.failures.lock().expect("failures poisoned") = (0, Instant::now());
        if !self.vault.is_unlocked() {
            // The hash matched, so a refusal here means the file was edited.
            self.vault.unlock(password).map_err(|error| {
                match error.downcast_ref::<VaultError>() {
                    Some(VaultError::WrongPassword) => {
                        VaultError::Tampered(format!("{USER}'s sign-in hash")).into()
                    }
                    _ => error,
                }
            })?;
        }
        let token = random_token();
        let digest = digest(&token);
        self.change(|record| {
            let now = now();
            record.logins.retain(|_, entry| {
                entry.expires > now
                    // Earlier runs of this daemon: their cookies are dead.
                    && (entry.session != self.session || entry.serve == self.instance)
            });
            record.logins.insert(
                digest,
                Entry {
                    expires: now + LOGIN_SECONDS,
                    session: self.session.clone(),
                    serve: self.instance.clone(),
                },
            );
        })?;
        Ok(SignIn::Token(token))
    }

    /// Whether a cookie's token is a live sign-in here. Locked, none is.
    pub fn resolve(&self, token: &str) -> bool {
        let name = crate::vault::login_record(USER);
        let Ok(Some(value)) = self.vault.own(&name) else {
            return false;
        };
        serde_json::from_slice::<Record>(&value).is_ok_and(|record| {
            record
                .logins
                .get(&digest(token))
                .is_some_and(|entry| entry.serve == self.instance && entry.expires > now())
        })
    }

    /// Sign one browser out.
    pub fn end(&self, token: &str) -> Result<()> {
        if !self.vault.is_unlocked() {
            return Ok(());
        }
        let digest = digest(token);
        self.change(|record| {
            record.logins.remove(&digest);
        })
    }

    fn change(&self, apply: impl FnOnce(&mut Record)) -> Result<()> {
        self.vault
            .update_own(&crate::vault::login_record(USER), |value| {
                let mut record: Record = match value {
                    Some(value) => serde_json::from_slice(value)?,
                    None => Record::default(),
                };
                apply(&mut record);
                Ok(Some(Zeroizing::new(serde_json::to_vec(&record)?)))
            })
    }

    fn locked_out(&self) -> Option<Duration> {
        let (count, since) = *self.failures.lock().expect("failures poisoned");
        let elapsed = since.elapsed();
        (count >= ATTEMPTS && elapsed < LOCKOUT).then(|| LOCKOUT - elapsed)
    }

    fn failed(&self) {
        let mut failures = self.failures.lock().expect("failures poisoned");
        if failures.1.elapsed() >= LOCKOUT {
            failures.0 = 0;
        }
        failures.0 += 1;
        failures.1 = Instant::now();
    }
}

fn random_token() -> Zeroizing<String> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    OsRng.fill_bytes(bytes.as_mut());
    Zeroizing::new(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes.as_slice()))
}

fn digest(token: &str) -> String {
    format!("{:x}", Sha256::digest(token.as_bytes()))
}

/// Equal, in time that depends only on the lengths.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn token_path(directory: &Path) -> PathBuf {
    directory.join(TOKEN_FILE)
}

/// Replace the token file: mode 0600 from creation, renamed into place.
fn write_token(directory: &Path, token: &str) -> Result<()> {
    use std::io::Write;
    std::fs::create_dir_all(directory)?;
    let tmp = directory.join(format!(".{TOKEN_FILE}-{}.tmp", uuid::Uuid::new_v4()));
    let mut file = crate::paths::create_private_file(&tmp)?;
    file.write_all(token.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, token_path(directory))?;
    Ok(())
}

/// The local token of the daemon of the session in `directory`, if it runs.
pub fn local_token(directory: &Path) -> Option<Zeroizing<String>> {
    std::fs::read_to_string(token_path(directory))
        .ok()
        .map(Zeroizing::new)
}

/// The local token of the running session served at `url` (its own
/// loopback address), for a local tool that calls its HTTP API.
pub fn local_token_for(url: &str) -> Option<Zeroizing<String>> {
    let wanted = reqwest::Url::parse(url).ok()?;
    crate::sessions::discover()
        .ok()?
        .into_iter()
        .find(|session| {
            reqwest::Url::parse(&session.url).is_ok_and(|own| {
                own.host_str() == wanted.host_str()
                    && own.port_or_known_default() == wanted.port_or_known_default()
            })
        })
        .and_then(|session| local_token(&session.directory))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vault::Vault;

    const PASSWORD: &str = "correct horse battery";

    fn login(home: &Path) -> Login {
        let vault = Arc::new(Holder::new(Vault::at(home)));
        Login::new(vault, &home.join("session")).unwrap()
    }

    fn signed_in(result: SignIn) -> Zeroizing<String> {
        match result {
            SignIn::Token(token) => token,
            _ => panic!("not signed in"),
        }
    }

    fn refused(result: SignIn) -> bool {
        matches!(result, SignIn::WrongPassword)
    }

    #[test]
    fn no_password_means_nothing_is_asked() {
        let home = tempfile::tempdir().unwrap();
        let login = login(home.path());
        assert!(!login.required());
        assert!(refused(login.sign_in(USER, "").unwrap()));
        Vault::at(home.path()).create(PASSWORD).unwrap();
        assert!(login.required());
        // Serving beyond loopback, it is asked even with no password.
        let public = Login::new(
            Arc::new(Holder::new(Vault::at(&home.path().join("other")))),
            &home.path().join("public"),
        )
        .unwrap();
        assert!(!public.required());
        public.set_public();
        assert!(public.required());
    }

    #[test]
    fn a_sign_in_unlocks_and_its_token_is_sealed_in_the_vault() {
        let home = tempfile::tempdir().unwrap();
        Vault::at(home.path()).create(PASSWORD).unwrap();
        let login = login(home.path());
        assert!(!login.vault.is_unlocked());
        assert!(refused(login.sign_in(USER, "correct horse").unwrap()));
        assert!(refused(login.sign_in("admin", PASSWORD).unwrap()));
        // A wrong password leaves the vault locked.
        assert!(!login.vault.is_unlocked());

        let token = signed_in(login.sign_in(USER, PASSWORD).unwrap());
        assert!(login.vault.is_unlocked());
        assert!(login.resolve(&token));
        assert!(!login.resolve("forged"));
        // Neither the token nor its hash is on disk in plain text.
        let stored = std::fs::read_to_string(home.path().join("vault")).unwrap();
        assert!(stored.contains("\"omar/login/root\""), "{stored}");
        assert!(!stored.contains(token.as_str()));
        assert!(!stored.contains(&digest(&token)));

        let other = signed_in(login.sign_in(USER, PASSWORD).unwrap());
        login.end(&other).unwrap();
        assert!(!login.resolve(&other));
        assert!(login.resolve(&token));
    }

    #[test]
    fn signs_in_as_this_account_or_root_and_nothing_else() {
        let home = tempfile::tempdir().unwrap();
        Vault::at(home.path()).create(PASSWORD).unwrap();
        let login = login(home.path());
        // This process's account, by its uid, whatever $USER says.
        let expected = std::process::Command::new("id")
            .arg("-un")
            .output()
            .unwrap();
        assert_eq!(user(), String::from_utf8(expected.stdout).unwrap().trim());
        signed_in(login.sign_in(user(), PASSWORD).unwrap());
        signed_in(login.sign_in("root", PASSWORD).unwrap());
        for wrong in ["admin", "", "Root", &format!("{} ", user())] {
            assert!(
                refused(login.sign_in(wrong, PASSWORD).unwrap()),
                "{wrong:?}"
            );
        }
        // The account's name with the wrong password is refused like any other.
        assert!(refused(login.sign_in(user(), "wrong").unwrap()));
    }

    #[test]
    fn five_wrong_passwords_lock_sign_in_for_a_minute() {
        let home = tempfile::tempdir().unwrap();
        Vault::at(home.path()).create(PASSWORD).unwrap();
        let login = login(home.path());
        for _ in 0..ATTEMPTS {
            assert!(refused(login.sign_in(USER, "wrong").unwrap()));
        }
        // Even the right password waits.
        let SignIn::LockedOut(wait) = login.sign_in(USER, PASSWORD).unwrap() else {
            panic!("not locked out");
        };
        assert!(wait <= LOCKOUT && wait > LOCKOUT - Duration::from_secs(5));
        // A minute later it is open again.
        login.failures.lock().unwrap().1 = Instant::now() - LOCKOUT;
        signed_in(login.sign_in(USER, PASSWORD).unwrap());
    }

    #[test]
    fn a_new_password_signs_every_browser_out_and_locks_the_daemon() {
        let home = tempfile::tempdir().unwrap();
        let vault = Vault::at(home.path());
        vault.create(PASSWORD).unwrap();
        let login = login(home.path());
        let token = signed_in(login.sign_in(USER, PASSWORD).unwrap());
        vault
            .change_password(USER, PASSWORD, "a different one")
            .unwrap();
        assert!(!login.resolve(&token));
        assert!(!login.vault.is_unlocked());
        assert!(refused(login.sign_in(USER, PASSWORD).unwrap()));
        let new = signed_in(login.sign_in(USER, "a different one").unwrap());
        assert!(login.resolve(&new));
    }

    #[test]
    fn a_restart_signs_its_browsers_out_but_not_another_sessions() {
        let home = tempfile::tempdir().unwrap();
        Vault::at(home.path()).create(PASSWORD).unwrap();
        let before = login(home.path());
        let old = signed_in(before.sign_in(USER, PASSWORD).unwrap());
        let other = Login::new(
            Arc::new(Holder::new(Vault::at(home.path()))),
            &home.path().join("other-session"),
        )
        .unwrap();
        let others = signed_in(other.sign_in(USER, PASSWORD).unwrap());
        // The same session restarted: a new instance, locked.
        let after = login(home.path());
        assert!(!after.resolve(&old));
        signed_in(after.sign_in(USER, PASSWORD).unwrap());
        assert!(!after.resolve(&old));
        assert!(other.resolve(&others));
    }

    #[test]
    fn the_local_token_is_private_and_changes_with_each_start() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let first = login(home.path());
        let directory = home.path().join("session");
        let token = local_token(&directory).unwrap();
        assert!(first.is_local(&token));
        assert!(!first.is_local("forged"));
        assert_eq!(
            std::fs::metadata(token_path(&directory))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        let second = login(home.path());
        assert!(!second.is_local(&token));
        assert!(second.is_local(&local_token(&directory).unwrap()));
    }

    #[test]
    fn an_edited_sign_in_hash_does_not_open_the_vault() {
        let home = tempfile::tempdir().unwrap();
        Vault::at(home.path()).create(PASSWORD).unwrap();
        // Someone copies in the sign-in slot of a vault with their own password.
        let theirs = tempfile::tempdir().unwrap();
        Vault::at(theirs.path()).create("mallory").unwrap();
        let read = |home: &Path| -> serde_json::Value {
            serde_json::from_slice(&std::fs::read(home.join("vault")).unwrap()).unwrap()
        };
        let mut ours = read(home.path());
        ours["wraps"]["root"]["kdf"]["signin"] =
            read(theirs.path())["wraps"]["root"]["kdf"]["signin"].clone();
        std::fs::write(home.path().join("vault"), ours.to_string()).unwrap();
        let Err(error) = login(home.path()).sign_in(USER, "mallory") else {
            panic!("signed in");
        };
        assert!(
            matches!(
                error.downcast_ref::<VaultError>(),
                Some(VaultError::Tampered(_))
            ),
            "{error}"
        );
    }
}
