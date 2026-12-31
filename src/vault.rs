//! The secrets vault: one encrypted file, `~/.omar/vault`, for every secret
//! OMAR holds (API keys, named secrets, Slack tokens, browser logins). It
//! exists once root has a password; with none, there is no vault.
//!
//! - Root's password goes through Argon2id (its own salt, `kdf.wrap`) to a
//!   key that seals a random 256-bit master key (XChaCha20-Poly1305), once
//!   per user (`wraps`, keyed by user name; only `root` until team
//!   accounts, #408, which can add other wrap kinds beside this one).
//! - The master key seals each record (XChaCha20-Poly1305). Associated data
//!   binds the vault id, the kind, the name and the algorithm ids, so an
//!   edited, swapped, renamed or relabelled seal is refused, never misread.
//! - Browser sign-in checks a separate Argon2id hash with a salt of its own
//!   (`kdf.signin`), never derived from or equal to `kdf.wrap`, so it can be
//!   checked while the vault is locked and says nothing about the wrapping
//!   key.
//! - Every KDF entry and every seal names its algorithm (`alg`). Unknown ids
//!   are refused; anything not on the current suite is re-sealed on the next
//!   unlock or `omar passwd`, in one locked atomic write (`migrate`).
//! - `omar passwd` changes the password AND the master key: every record is
//!   re-sealed under a new random key, both salts change, browser logins are
//!   dropped, all in one write. The old master key opens nothing after.
//! - Nothing is ever written in plain text. Writes go to a 0600 temp file
//!   renamed into place, under an exclusive lock on `vault.lock`.
//!
//! An unlocked master key lives only in memory: on a page of its own,
//! mlock'd (best effort) and zeroized on drop. Each process derives it itself
//! from the password; it is never handed from one process to another.
//!
//! Known limits:
//! - Each record is authenticated on its own, so the vault does not detect a
//!   rollback to an earlier vault file (which revives an earlier password and
//!   earlier values) or the removal of a whole record. Editing, swapping or
//!   renaming a record is still refused.
//! - Record names, the KDF costs and salts are not secret: anyone with the
//!   file sees which secrets exist, not their values.
//! - Transient secrets (the Argon2id working memory, decrypted values) are
//!   zeroized after use; only the long-lived master key is reliably mlock'd.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, ensure, Context, Result};
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

/// The operator; the only user until team accounts (#408).
pub const ROOT: &str = "root";
/// Record names under this prefix are OMAR's own (e.g. the login record),
/// not the operator's to set or remove by hand.
pub const RESERVED: &str = "omar/";

const VERSION: u32 = 2;
const MAX_FILE: u64 = 16 * 1024 * 1024;
const MAX_VALUE: usize = 64 * 1024;

/// The current suite: what every new KDF entry and seal uses, and what
/// `migrate` brings everything else to.
const KDF: &str = "argon2id";
const SEAL: &str = "xchacha20poly1305";
/// A second, older seal that only tests know: it stands in for whatever
/// suite a later OMAR moves away from, so migration is exercised.
#[cfg(test)]
const OLD_SEAL: &str = "test-chacha20poly1305";

/// Errors a caller tells apart: the CLI and the login screen answer each its
/// own way.
#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("no password is set, so there is no vault yet; set one with `omar passwd`")]
    Missing,
    #[error("wrong password")]
    WrongPassword,
    #[error("the vault is locked; unlock it with `omar unlock` or sign in to Mission Control")]
    Locked,
    #[error(
        "the vault was changed outside OMAR ({0} failed its integrity check); it was not used"
    )]
    Tampered(String),
    #[error("the vault uses {0:?}, which this omar does not know; it was written by a newer omar")]
    Unsupported(String),
}

// ---------------------------------------------------------------- format

/// Bytes, stored as standard base64.
#[derive(Clone, PartialEq)]
struct Bytes(Vec<u8>);

impl Serialize for Bytes {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&base64::engine::general_purpose::STANDARD.encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for Bytes {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        base64::engine::general_purpose::STANDARD
            .decode(text)
            .map(Bytes)
            .map_err(serde::de::Error::custom)
    }
}

/// An AEAD ciphertext (tag included), its nonce, and the AEAD's id.
#[derive(Clone, Serialize, Deserialize)]
struct Sealed {
    alg: String,
    nonce: Bytes,
    data: Bytes,
    /// Records only: when the value was last set, in Unix seconds, for the
    /// Secrets page. Plain and not bound into the seal: editing it changes
    /// only the date shown. Absent on records from before it was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    changed: Option<u64>,
}

/// A password KDF's id, parameters and salt, for one purpose of one password.
#[derive(Clone, Serialize, Deserialize)]
struct Kdf {
    alg: String,
    salt: Bytes,
    /// Memory in KiB.
    m: u32,
    t: u32,
    p: u32,
    /// `signin` only: the KDF output itself, to compare a password with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hash: Option<Bytes>,
}

/// One user's way to the master key.
#[derive(Clone, Serialize, Deserialize)]
struct Wrap {
    /// By purpose: `wrap` derives the key that opens `master`; `signin`
    /// holds the hash a browser sign-in is checked against.
    kdf: BTreeMap<String, Kdf>,
    /// The master key, sealed under the `wrap` key.
    master: Sealed,
}

#[derive(Clone, Serialize, Deserialize)]
struct Store {
    version: u32,
    /// Random; bound into every seal, so nothing moves between vaults.
    id: Bytes,
    /// Random, new with each master key: a process holding an older key
    /// (from before `omar passwd`) knows it is out of date.
    key: Bytes,
    wraps: BTreeMap<String, Wrap>,
    records: BTreeMap<String, Sealed>,
}

impl Store {
    /// Whether everything is on the current suite.
    fn is_current(&self) -> bool {
        self.wraps.values().all(|wrap| {
            wrap.master.alg == SEAL
                && wrap
                    .kdf
                    .values()
                    .all(|kdf| kdf.alg == KDF && (kdf.m, kdf.t, kdf.p) == ARGON2)
        }) && self.records.values().all(|sealed| sealed.alg == SEAL)
    }
}

// ---------------------------------------------------------------- key memory

/// Bytes of key material on pages of their own: mlock'd so they are not
/// swapped to disk (best effort), then zeroized, munlock'd and freed on drop.
/// Pages of their own because mlock and munlock work on whole pages: freeing
/// one buffer must never unlock a page that holds another.
struct Locked {
    ptr: std::ptr::NonNull<u8>,
    len: usize,
    layout: std::alloc::Layout,
    locked: bool,
}

// SAFETY: a Locked owns its allocation alone, like a Box<[u8]>.
unsafe impl Send for Locked {}
// SAFETY: shared access is read-only, like &[u8].
unsafe impl Sync for Locked {}

impl Locked {
    fn new(len: usize) -> Self {
        // SAFETY: sysconf takes a plain integer.
        let page = (unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).max(4096) as usize;
        let layout = std::alloc::Layout::from_size_align(len.max(1).next_multiple_of(page), page)
            .expect("a whole number of pages is a valid layout");
        // SAFETY: the layout's size is not zero.
        let ptr = std::ptr::NonNull::new(unsafe { std::alloc::alloc_zeroed(layout) })
            .unwrap_or_else(|| std::alloc::handle_alloc_error(layout));
        // SAFETY: the range is this allocation.
        let locked = unsafe { libc::mlock(ptr.as_ptr().cast(), layout.size()) } == 0;
        Self {
            ptr,
            len,
            layout,
            locked,
        }
    }
}

impl std::ops::Deref for Locked {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: `len` initialized bytes of this live allocation.
        unsafe { std::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl std::ops::DerefMut for Locked {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as in deref, and `&mut self` makes the access unique.
        unsafe { std::slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for Locked {
    fn drop(&mut self) {
        self.zeroize();
        // SAFETY: this allocation, which nothing uses after this.
        unsafe {
            if self.locked {
                libc::munlock(self.ptr.as_ptr().cast(), self.layout.size());
            }
            std::alloc::dealloc(self.ptr.as_ptr(), self.layout);
        }
    }
}

/// The unlocked master key, in `Locked` memory.
pub struct MasterKey {
    bytes: Locked,
    /// The vault it opens, so a key never writes into a replaced vault.
    vault: Vec<u8>,
    /// Which master key of that vault it is (`Store::key`): `omar passwd`
    /// replaces it, and a process holding the old one is locked again.
    id: Vec<u8>,
}

impl MasterKey {
    fn from(bytes: Locked, store: &Store) -> Self {
        if !bytes.locked {
            static WARNED: std::sync::Once = std::sync::Once::new();
            WARNED.call_once(|| {
                eprintln!(
                    "warning: cannot lock the vault key in memory; it may be swapped to disk. \
                     Raise the locked-memory limit (ulimit -l) to fix."
                )
            });
        }
        Self {
            bytes,
            vault: store.id.0.clone(),
            id: store.key.0.clone(),
        }
    }

    /// A new random master key for `store`, whose `key` id it takes.
    fn generate(store: &mut Store) -> Self {
        store.key = Bytes(random::<16>().to_vec());
        let mut bytes = Locked::new(32);
        OsRng.fill_bytes(&mut bytes);
        Self::from(bytes, store)
    }

    /// Whether this is `store`'s current master key.
    fn opens(&self, store: &Store) -> bool {
        store.id.0 == self.vault && store.key.0 == self.id
    }
}

/// Keep other processes of this user from reading this one's memory: on
/// Linux not dumpable (no ptrace attach, /proc/PID/mem or core dump); on
/// macOS, no core dump (ptrace by the same user still needs the debugger
/// entitlement or root on a hardened system).
pub fn harden_process() {
    #[cfg(target_os = "linux")]
    // SAFETY: PR_SET_DUMPABLE takes plain integers.
    if unsafe { libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0) } != 0 {
        eprintln!(
            "warning: cannot make this process non-dumpable: {}",
            std::io::Error::last_os_error()
        );
    }
    #[cfg(target_os = "macos")]
    {
        let none = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: a valid rlimit for RLIMIT_CORE.
        if unsafe { libc::setrlimit(libc::RLIMIT_CORE, &none) } != 0 {
            eprintln!(
                "warning: cannot turn off core dumps: {}",
                std::io::Error::last_os_error()
            );
        }
    }
}

/// Whether the peer of a Unix socket runs as this process's user: the
/// control socket's check before it takes a password or a secret.
pub fn peer_is_owner(stream: &std::os::unix::net::UnixStream) -> bool {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    // SAFETY: geteuid cannot fail.
    let me = unsafe { libc::geteuid() };
    #[cfg(target_os = "linux")]
    {
        let mut cred = libc::ucred {
            pid: 0,
            uid: u32::MAX,
            gid: 0,
        };
        let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
        // SAFETY: `cred` and `len` are valid out-pointers of the right size.
        let ok = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_PEERCRED,
                (&mut cred as *mut libc::ucred).cast(),
                &mut len,
            )
        } == 0;
        ok && cred.uid == me
    }
    #[cfg(not(target_os = "linux"))]
    {
        let (mut uid, mut gid) = (u32::MAX, 0);
        // SAFETY: valid out-pointers.
        unsafe { libc::getpeereid(fd, &mut uid, &mut gid) == 0 && uid == me }
    }
}

// ---------------------------------------------------------------- crypto

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    OsRng.fill_bytes(&mut bytes);
    bytes
}

/// Associated data: each part length-prefixed, so no two different lists of
/// parts give the same bytes.
fn aad(parts: &[&[u8]]) -> Vec<u8> {
    let mut aad = b"omar-vault/2".to_vec();
    for part in parts {
        aad.extend_from_slice(&(part.len() as u32).to_be_bytes());
        aad.extend_from_slice(part);
    }
    aad
}

fn record_aad(vault: &[u8], name: &str, seal: &str) -> Vec<u8> {
    aad(&[vault, b"record", name.as_bytes(), seal.as_bytes()])
}

fn master_aad(vault: &[u8], user: &str, kdf: &Kdf, seal: &str) -> Vec<u8> {
    aad(&[
        vault,
        b"master",
        user.as_bytes(),
        kdf.alg.as_bytes(),
        seal.as_bytes(),
    ])
}

/// Seal `plain` with the AEAD `alg` (one this omar knows) under a 256-bit key.
fn seal(alg: &str, key: &[u8], aad: &[u8], plain: &[u8]) -> Sealed {
    let payload = Payload { msg: plain, aad };
    let (nonce, data) = match alg {
        SEAL => {
            // 192-bit nonces: safe to pick at random for any number of seals.
            let nonce = random::<24>();
            let data = XChaCha20Poly1305::new(key.into())
                .encrypt(XNonce::from_slice(&nonce), payload)
                .expect("XChaCha20-Poly1305 encryption cannot fail for in-memory input");
            (nonce.to_vec(), data)
        }
        #[cfg(test)]
        OLD_SEAL => {
            let nonce = random::<12>();
            let data = chacha20poly1305::ChaCha20Poly1305::new(key.into())
                .encrypt(chacha20poly1305::Nonce::from_slice(&nonce), payload)
                .expect("ChaCha20-Poly1305 encryption cannot fail for in-memory input");
            (nonce.to_vec(), data)
        }
        other => unreachable!("only a known AEAD seals, not {other:?}"),
    };
    Sealed {
        changed: None,
        alg: alg.to_string(),
        nonce: Bytes(nonce),
        data: Bytes(data),
    }
}

/// Decrypt `sealed` into `plain` (its ciphertext without the tag, copied in
/// by the caller). False if it fails authentication; an error if its AEAD is
/// one this omar does not know.
fn open_in_place(key: &[u8], aad: &[u8], sealed: &Sealed, plain: &mut [u8]) -> Result<bool> {
    use chacha20poly1305::AeadInPlace;
    let data = &sealed.data.0;
    let tag = chacha20poly1305::Tag::from_slice(&data[data.len() - 16..]);
    let nonce = &sealed.nonce.0;
    Ok(match sealed.alg.as_str() {
        SEAL => {
            nonce.len() == 24
                && XChaCha20Poly1305::new(key.into())
                    .decrypt_in_place_detached(XNonce::from_slice(nonce), aad, plain, tag)
                    .is_ok()
        }
        #[cfg(test)]
        OLD_SEAL => {
            nonce.len() == 12
                && chacha20poly1305::ChaCha20Poly1305::new(key.into())
                    .decrypt_in_place_detached(
                        chacha20poly1305::Nonce::from_slice(nonce),
                        aad,
                        plain,
                        tag,
                    )
                    .is_ok()
        }
        other => return Err(VaultError::Unsupported(other.to_string()).into()),
    })
}

/// A record's value, or None if it fails authentication.
fn open(key: &[u8], aad: &[u8], sealed: &Sealed) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let Some(body) = sealed.data.0.len().checked_sub(16) else {
        return Ok(None);
    };
    let mut plain = Zeroizing::new(sealed.data.0[..body].to_vec());
    Ok(open_in_place(key, aad, sealed, &mut plain)?.then_some(plain))
}

/// Like `open`, decrypted in place in `Locked` memory: for the master key.
fn open_locked(key: &[u8], aad: &[u8], sealed: &Sealed) -> Result<Option<Locked>> {
    let Some(body) = sealed.data.0.len().checked_sub(16) else {
        return Ok(None);
    };
    let mut plain = Locked::new(body);
    plain.copy_from_slice(&sealed.data.0[..body]);
    Ok(open_in_place(key, aad, sealed, &mut plain)?.then_some(plain))
}

/// Argon2id, 64 MiB and 3 passes (RFC 9106's second recommendation, one
/// lane): about a second per guess, paid once per unlock.
#[cfg(not(test))]
const ARGON2: (u32, u32, u32) = (64 * 1024, 3, 1);
/// Unit tests run many derivations; the parameters travel in the file.
#[cfg(test)]
const ARGON2: (u32, u32, u32) = (64, 1, 1);

fn new_kdf() -> Kdf {
    Kdf {
        alg: KDF.to_string(),
        salt: Bytes(random::<16>().to_vec()),
        m: ARGON2.0,
        t: ARGON2.1,
        p: ARGON2.2,
        hash: None,
    }
}

/// A sign-in hash of `password` under a new salt of its own. Same costs as
/// the wrap, so it is no cheaper to guess against than the vault itself.
fn new_signin(password: &str) -> Result<Kdf> {
    let mut kdf = new_kdf();
    kdf.hash = Some(Bytes(derive(&kdf, password)?.to_vec()));
    Ok(kdf)
}

/// Argon2id costs a vault file may ask for. The parameters are not
/// authenticated, so an edited file must not make unlock exhaust memory or
/// run for hours: 1 GiB, 16 passes, 8 lanes (the default is 64 MiB, 3, 1).
const ARGON2_MAX: (u32, u32, u32) = (1024 * 1024, 16, 8);

/// The 256-bit output of `kdf` (Argon2id v1.3) over `password`.
fn derive(kdf: &Kdf, password: &str) -> Result<Zeroizing<[u8; 32]>> {
    ensure!(kdf.alg == KDF, VaultError::Unsupported(kdf.alg.clone()));
    ensure!(
        kdf.m <= ARGON2_MAX.0 && kdf.t <= ARGON2_MAX.1 && kdf.p <= ARGON2_MAX.2,
        VaultError::Tampered("the key derivation's costs".into())
    );
    let params = argon2::Params::new(kdf.m, kdf.t, kdf.p, Some(32))
        .map_err(|e| anyhow::anyhow!("invalid Argon2id parameters in the vault: {e}"))?;
    // Argon2id's working memory is derived from the password: our own buffer,
    // mlock'd while in use (best effort and quietly: 64 MiB is often over
    // `ulimit -l`), wiped after, on failure too. Its edge pages may hold other
    // heap data, never `Locked` memory, so munlock cannot unlock a key.
    let mut blocks = Zeroizing::new(vec![argon2::Block::default(); params.block_count()]);
    let (start, len) = (
        blocks.as_ptr().cast::<libc::c_void>(),
        std::mem::size_of_val(blocks.as_slice()),
    );
    // SAFETY: the range is `blocks`' allocation, alive until after munlock.
    unsafe { libc::mlock(start, len) };
    let mut key = Zeroizing::new([0u8; 32]);
    let result = argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
        .hash_password_into_with_memory(
            password.as_bytes(),
            &kdf.salt.0,
            key.as_mut(),
            blocks.as_mut_slice(),
        );
    blocks.iter_mut().for_each(Zeroize::zeroize);
    // SAFETY: as for mlock.
    unsafe { libc::munlock(start, len) };
    result.map_err(|e| anyhow::anyhow!("cannot derive the password key: {e}"))?;
    Ok(key)
}

/// A new wrap of `master` for `user` under `password`: new salts for both
/// purposes, on the current suite.
fn new_wrap(vault: &[u8], user: &str, password: &str, master: &MasterKey) -> Result<Wrap> {
    let kdf = new_kdf();
    let key = derive(&kdf, password)?;
    let sealed = seal(
        SEAL,
        key.as_slice(),
        &master_aad(vault, user, &kdf, SEAL),
        &master.bytes,
    );
    Ok(Wrap {
        kdf: BTreeMap::from([
            ("wrap".to_string(), kdf),
            ("signin".to_string(), new_signin(password)?),
        ]),
        master: sealed,
    })
}

/// The master key, opened with `user`'s password.
fn unwrap(store: &Store, user: &str, password: &str) -> Result<MasterKey> {
    let wrap = store.wraps.get(user).ok_or(VaultError::WrongPassword)?;
    let tampered = || VaultError::Tampered(format!("{user}'s key wrap"));
    let kdf = wrap.kdf.get("wrap").ok_or_else(tampered)?;
    let key = derive(kdf, password)?;
    let master = open_locked(
        key.as_slice(),
        &master_aad(&store.id.0, user, kdf, &wrap.master.alg),
        &wrap.master,
    )?
    .ok_or(VaultError::WrongPassword)?;
    ensure!(master.len() == 32, tampered());
    Ok(MasterKey::from(master, store))
}

// ---------------------------------------------------------------- the file

/// The record that holds `user`'s browser logins (`crate::login`).
pub fn login_record(user: &str) -> String {
    format!("{RESERVED}login/{user}")
}

/// Equal, in time that depends only on the lengths.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn kind(error: &anyhow::Error) -> Option<&VaultError> {
    error.downcast_ref::<VaultError>()
}

/// What `ls` shows of a secret: its name and, for one long enough not to give
/// itself away, its last four characters.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub name: String,
    pub last4: Option<String>,
    /// When it was last set, in Unix seconds, if the vault knows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub changed: Option<u64>,
}

/// Record names: path-like segments of letters, digits, `.`, `_` and `-`,
/// e.g. `stripe/api_key`.
pub fn check_name(name: &str) -> Result<()> {
    ensure!(
        !name.is_empty()
            && name.len() <= 128
            && name.split('/').all(|segment| {
                !segment.is_empty()
                    && segment != "."
                    && segment != ".."
                    && segment
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
            }),
        "invalid secret name {name:?}: use letters, digits, '.', '_' and '-', in segments split by '/'"
    );
    Ok(())
}

fn check_value(value: &[u8]) -> Result<()> {
    ensure!(!value.is_empty(), "the value is empty");
    ensure!(
        value.len() <= MAX_VALUE,
        "the value is over {MAX_VALUE} bytes"
    );
    Ok(())
}

/// A record's value under `key`, or None if there is no such record.
fn open_record(store: &Store, key: &MasterKey, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
    let Some(sealed) = store.records.get(name) else {
        return Ok(None);
    };
    let value = open(
        &key.bytes,
        &record_aad(&store.id.0, name, &sealed.alg),
        sealed,
    )?
    .ok_or_else(|| VaultError::Tampered(format!("record {name:?}")))?;
    Ok(Some(value))
}

/// `changed`: when the value was set; a re-seal of the same value keeps it.
fn seal_record(
    store: &Store,
    key: &MasterKey,
    name: &str,
    value: &[u8],
    changed: Option<u64>,
) -> Sealed {
    Sealed {
        changed,
        ..seal(
            SEAL,
            &key.bytes,
            &record_aad(&store.id.0, name, SEAL),
            value,
        )
    }
}

/// Now, in Unix seconds.
fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The vault file under one OMAR home.
pub struct Vault {
    path: PathBuf,
}

impl Vault {
    pub fn at(home: &Path) -> Self {
        Self {
            path: home.join("vault"),
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Whether root has a password: the vault exists exactly when one is set.
    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// Make the vault, its master key, and root's wrap under `password`.
    pub fn create(&self, password: &str) -> Result<MasterKey> {
        ensure!(!password.is_empty(), "the password is empty");
        let _lock = Lock::acquire(&self.path)?;
        ensure!(!self.exists(), "{} already exists", self.path.display());
        let mut store = Store {
            version: VERSION,
            id: Bytes(random::<16>().to_vec()),
            key: Bytes(Vec::new()),
            wraps: BTreeMap::new(),
            records: BTreeMap::new(),
        };
        let master = MasterKey::generate(&mut store);
        store.wraps.insert(
            ROOT.to_string(),
            new_wrap(&store.id.0, ROOT, password, &master)?,
        );
        self.write(&store)?;
        Ok(master)
    }

    /// Derive `user`'s key from `password` and unwrap the master key. Brings
    /// anything not on the current suite onto it first (`migrate`).
    pub fn unlock(&self, user: &str, password: &str) -> Result<MasterKey> {
        let store = self.load()?;
        let key = unwrap(&store, user, password)?;
        if !store.is_current() {
            self.migrate(user, password, &key)?;
        }
        Ok(key)
    }

    /// Re-seal every wrap, KDF entry and record that is not on the current
    /// suite, in one locked write: the hook a change of algorithms goes
    /// through. Wraps are re-made with `user`'s password (new salts); the
    /// master key, and so every unlocked process, is unchanged.
    fn migrate(&self, user: &str, password: &str, key: &MasterKey) -> Result<()> {
        self.change(|store| {
            ensure!(key.opens(store), VaultError::Locked);
            // With one user, root's wrap is every wrap. Team accounts (#408)
            // must re-wrap other users at their own next unlock.
            let wrap = new_wrap(&store.id.0, user, password, key)?;
            store.wraps.insert(user.to_string(), wrap);
            let old: Vec<String> = store
                .records
                .iter()
                .filter(|(_, sealed)| sealed.alg != SEAL)
                .map(|(name, _)| name.clone())
                .collect();
            for name in old {
                let value = open_record(store, key, &name)?.expect("listed above");
                let changed = store.records[&name].changed;
                let sealed = seal_record(store, key, &name, &value, changed);
                store.records.insert(name, sealed);
            }
            Ok(())
        })
    }

    /// A new password AND a new master key: every record re-sealed under a
    /// new random key, new salts for both purposes, and `user`'s login
    /// record dropped (signing every browser out), in one write. The old
    /// master key opens nothing in the new file, and every process holding
    /// it is locked again.
    pub fn change_password(&self, user: &str, current: &str, new: &str) -> Result<()> {
        ensure!(!new.is_empty(), "the password is empty");
        self.change(|store| {
            let old = unwrap(store, user, current)?;
            let mut values = Vec::new();
            for name in store.records.keys() {
                if *name != login_record(user) {
                    values.push((
                        name.clone(),
                        open_record(store, &old, name)?.expect("a record"),
                        store.records[name].changed,
                    ));
                }
            }
            let master = MasterKey::generate(store);
            store.records = values
                .iter()
                .map(|(name, value, changed)| {
                    (
                        name.clone(),
                        seal_record(store, &master, name, value, *changed),
                    )
                })
                .collect();
            // Only root has a wrap until team accounts (#408), which must
            // re-wrap the new key for every user.
            store.wraps =
                BTreeMap::from([(user.to_string(), new_wrap(&store.id.0, user, new, &master)?)]);
            Ok(())
        })
    }

    /// Whether `password` is `user`'s, by the sign-in hash: needs no key, so
    /// it works while the vault is locked. An unknown user, or no vault, is
    /// checked against a hash no password matches, so every refusal takes
    /// as long.
    pub fn check_signin(&self, user: &str, password: &str) -> Result<bool> {
        let store = match self.load() {
            Ok(store) => Some(store),
            Err(error) if matches!(kind(&error), Some(VaultError::Missing)) => None,
            Err(error) => return Err(error),
        };
        let real = store
            .as_ref()
            .and_then(|store| store.wraps.get(user)?.kdf.get("signin"))
            .filter(|kdf| kdf.hash.is_some());
        let dummy = Kdf {
            salt: Bytes(vec![0; 16]),
            ..new_kdf()
        };
        let kdf = real.unwrap_or(&dummy);
        let digest = derive(kdf, password)?;
        let stored = kdf.hash.as_ref().map_or(&[][..], |hash| &hash.0[..]);
        Ok(real.is_some() && same(digest.as_slice(), stored))
    }

    /// Add or replace a secret.
    #[cfg(test)]
    pub fn set(&self, key: &MasterKey, name: &str, value: &[u8]) -> Result<()> {
        self.set_many(key, &[(name, value)])
    }

    /// Add or replace several secrets in one write: all of them or none.
    pub fn set_many(&self, key: &MasterKey, records: &[(&str, &[u8])]) -> Result<()> {
        for (name, value) in records {
            check_name(name)?;
            check_value(value)?;
        }
        self.change(|store| {
            ensure!(key.opens(store), VaultError::Locked);
            for (name, value) in records {
                let sealed = seal_record(store, key, name, value, Some(now()));
                store.records.insert(name.to_string(), sealed);
            }
            Ok(())
        })
    }

    /// Add or replace a secret if `allow`, told whether there is one, lets it:
    /// asked under the vault's lock.
    fn set_if(
        &self,
        key: &MasterKey,
        name: &str,
        value: &[u8],
        allow: impl FnOnce(bool) -> Result<()>,
    ) -> Result<()> {
        check_name(name)?;
        check_value(value)?;
        self.change(|store| {
            ensure!(key.opens(store), VaultError::Locked);
            allow(store.records.contains_key(name))?;
            let sealed = seal_record(store, key, name, value, Some(now()));
            store.records.insert(name.to_string(), sealed);
            Ok(())
        })
    }

    /// A secret's value, or None if there is no such record.
    pub fn get(&self, key: &MasterKey, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        Ok(self.get_many(key, &[name])?.pop().flatten())
    }

    /// Several secrets' values, in order, from one reading of the file.
    pub fn get_many(
        &self,
        key: &MasterKey,
        names: &[&str],
    ) -> Result<Vec<Option<Zeroizing<Vec<u8>>>>> {
        let store = self.load()?;
        ensure!(key.opens(&store), VaultError::Locked);
        names
            .iter()
            .map(|name| open_record(&store, key, name))
            .collect()
    }

    /// Read, change and write back one record under the vault's lock, so two
    /// processes changing it never lose each other's writes. `change` gets
    /// the value (None if there is no record) and returns the new one (None
    /// removes the record).
    pub fn update(
        &self,
        key: &MasterKey,
        name: &str,
        change: impl FnOnce(Option<&[u8]>) -> Result<Option<Zeroizing<Vec<u8>>>>,
    ) -> Result<()> {
        check_name(name)?;
        self.change(|store| {
            ensure!(key.opens(store), VaultError::Locked);
            let value = open_record(store, key, name)?;
            match change(value.as_deref().map(Vec::as_slice))? {
                Some(new) => {
                    check_value(&new)?;
                    let sealed = seal_record(store, key, name, &new, Some(now()));
                    store.records.insert(name.to_string(), sealed);
                }
                None => {
                    store.records.remove(name);
                }
            }
            Ok(())
        })
    }

    /// Every secret's name and hint. Opens each record, so one tampered
    /// record is reported rather than listed.
    pub fn list(&self, key: &MasterKey) -> Result<Vec<Entry>> {
        let store = self.load()?;
        ensure!(key.opens(&store), VaultError::Locked);
        store
            .records
            .keys()
            .map(|name| {
                let value = open_record(&store, key, name)?.expect("a record");
                Ok(Entry {
                    name: name.clone(),
                    last4: last4(&value),
                    changed: store.records[name].changed,
                })
            })
            .collect()
    }

    /// Every record's name. Needs no key: names are not secret (see the
    /// module's known limits), and a run decides from them whether it needs
    /// the vault unlocked at all. Empty when there is no vault.
    pub fn names(&self) -> Result<Vec<String>> {
        if !self.exists() {
            return Ok(Vec::new());
        }
        Ok(self.load()?.records.into_keys().collect())
    }

    /// Remove a secret; whether there was one. Needs no key: anyone who can
    /// write the file can already delete from it.
    pub fn remove(&self, name: &str) -> Result<bool> {
        Ok(self.remove_many(&[name])? == 1)
    }

    /// Remove several secrets in one write; how many there were.
    pub fn remove_many(&self, names: &[&str]) -> Result<usize> {
        if !self.exists() {
            return Ok(0);
        }
        self.change(|store| {
            Ok(names
                .iter()
                .filter(|name| store.records.remove(**name).is_some())
                .count())
        })
    }

    fn load(&self) -> Result<Store> {
        let file = match File::open(&self.path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(VaultError::Missing.into())
            }
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read {}", self.path.display()))
            }
        };
        let mut bytes = Vec::new();
        file.take(MAX_FILE + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MAX_FILE,
            "{} is too large",
            self.path.display()
        );
        #[derive(Deserialize)]
        struct Version {
            version: u32,
        }
        let version = serde_json::from_slice::<Version>(&bytes)
            .map_err(|_| VaultError::Tampered("the file's format".into()))?
            .version;
        if version != VERSION {
            bail!(
                "{} has version {version}; this omar reads version {VERSION}",
                self.path.display(),
            );
        }
        let store: Store = serde_json::from_slice(&bytes)
            .map_err(|_| VaultError::Tampered("the file's format".into()))?;
        // An AEAD tag is 16 bytes: anything shorter was cut.
        ensure!(
            store
                .wraps
                .values()
                .map(|wrap| &wrap.master)
                .chain(store.records.values())
                .all(|sealed| sealed.data.0.len() >= 16),
            VaultError::Tampered("the file's format".into())
        );
        Ok(store)
    }

    fn change<T>(&self, apply: impl FnOnce(&mut Store) -> Result<T>) -> Result<T> {
        let _lock = Lock::acquire(&self.path)?;
        let mut store = self.load()?;
        let result = apply(&mut store)?;
        self.write(&store)?;
        Ok(result)
    }

    /// Replace the file with `store`, mode 0600, atomically.
    fn write(&self, store: &Store) -> Result<()> {
        let parent = self.path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;
        let tmp = parent.join(format!(".vault-{}.tmp", uuid::Uuid::new_v4()));
        let bytes = serde_json::to_vec_pretty(store)?;
        // What `load` would refuse is never written.
        ensure!(
            bytes.len() as u64 <= MAX_FILE,
            "the vault would be over {} MiB; nothing was changed",
            MAX_FILE >> 20
        );
        let result = (|| -> Result<()> {
            let mut file = crate::paths::create_private_file(&tmp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            fs::rename(&tmp, &self.path)?;
            File::open(parent)?.sync_all()?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result.with_context(|| format!("cannot write {}", self.path.display()))
    }
}

/// The last four characters, with control and bidi-override characters
/// replaced by U+FFFD so a value cannot drive the terminal that lists it.
pub(crate) fn last4(value: &[u8]) -> Option<String> {
    let text = std::str::from_utf8(value).ok()?;
    let count = text.chars().count();
    (count >= 8).then(|| {
        text.chars()
            .skip(count - 4)
            .map(|c| match c {
                '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => {
                    char::REPLACEMENT_CHARACTER
                }
                c if c.is_control() => char::REPLACEMENT_CHARACTER,
                c => c,
            })
            .collect()
    })
}

/// An exclusive `flock` on `<vault>.lock`, released when the file closes.
struct Lock {
    _file: File,
}

impl Lock {
    fn acquire(path: &Path) -> Result<Self> {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path.with_extension("lock"))
            .context("cannot open the vault lock")?;
        // SAFETY: a valid descriptor this function owns.
        ensure!(
            unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) } == 0,
            "cannot lock the vault: {}",
            std::io::Error::last_os_error()
        );
        Ok(Self { _file: file })
    }
}

// ---------------------------------------------------------------- serve

/// The vault as `omar serve` holds it: locked at start, unlocked by the
/// password (`omar unlock` over the control socket, or a sign-in on the
/// login screen), never by a key from another process. Every operation reads
/// the file afresh, so writes by other processes (`omar passwd`, a Slack
/// login) are seen at once; after `omar passwd` the key held here opens
/// nothing, so it is dropped and the vault is locked again.
pub struct Holder {
    vault: Vault,
    key: Mutex<Option<MasterKey>>,
}

impl Holder {
    pub fn new(vault: Vault) -> Self {
        Self {
            vault,
            key: Mutex::new(None),
        }
    }

    /// Whether root has a password (so the vault exists).
    pub fn has_password(&self) -> bool {
        self.vault.exists()
    }

    /// Root's first password, set from Mission Control: makes the vault
    /// and keeps it unlocked here, as `omar secret set` does for its session.
    pub fn create(&self, password: &str) -> Result<()> {
        let key = self.vault.create(password)?;
        *self.key.lock().unwrap() = Some(key);
        Ok(())
    }

    pub fn unlock(&self, password: &str) -> Result<()> {
        let key = self.vault.unlock(ROOT, password)?;
        *self.key.lock().unwrap() = Some(key);
        Ok(())
    }

    pub fn is_unlocked(&self) -> bool {
        self.key.lock().unwrap().is_some()
    }

    /// Whether `password` is `user`'s; see `Vault::check_signin`.
    pub fn check_signin(&self, user: &str, password: &str) -> Result<bool> {
        self.vault.check_signin(user, password)
    }

    fn with_key<T>(&self, use_key: impl FnOnce(&Vault, &MasterKey) -> Result<T>) -> Result<T> {
        let mut key = self.key.lock().unwrap();
        let result = use_key(&self.vault, key.as_ref().ok_or(VaultError::Locked)?);
        if result
            .as_ref()
            .is_err_and(|error| matches!(kind(error), Some(VaultError::Locked)))
        {
            // A key from before `omar passwd`: it opens nothing now.
            *key = None;
        }
        result
    }

    pub fn set(&self, name: &str, value: &[u8]) -> Result<()> {
        self.set_if(name, value, |_| Ok(()))
    }

    /// [`Holder::set`], if `allow`, told whether there is one already, lets it:
    /// asked under the vault's lock, so of two first saves only one succeeds.
    pub fn set_if(
        &self,
        name: &str,
        value: &[u8],
        allow: impl FnOnce(bool) -> Result<()>,
    ) -> Result<()> {
        ensure!(
            !name.starts_with(RESERVED),
            "{RESERVED}* names are OMAR's own"
        );
        // A webhook token under a name no source reads would never be used.
        crate::webhooks::Hook::from_entry(name)?;
        self.with_key(|vault, key| vault.set_if(key, name, value, allow))
    }

    /// A webhook's first token. Refused if it has one: checked and written
    /// under the vault's lock, so of two calls at once only one succeeds.
    pub fn add_webhook(&self, hook: &crate::webhooks::Hook, token: &[u8]) -> Result<()> {
        self.with_key(|vault, key| {
            vault.update(key, &hook.entry(), |stored| {
                ensure!(
                    stored.is_none(),
                    "{hook} already has a token, and a new one would stop its callers from working. \
                     To replace it anyway: {}",
                    hook.command(true)
                );
                Ok(Some(Zeroizing::new(token.to_vec())))
            })
        })
    }

    /// The operator's secrets; OMAR's own records (`omar/*`) are not listed.
    pub fn list(&self) -> Result<Vec<Entry>> {
        let mut entries = self.with_key(|vault, key| vault.list(key))?;
        entries.retain(|entry| !entry.name.starts_with(RESERVED));
        Ok(entries)
    }

    pub fn remove(&self, name: &str) -> Result<bool> {
        ensure!(
            !name.starts_with(RESERVED),
            "{RESERVED}* names are OMAR's own"
        );
        self.with_key(|vault, key| {
            // Locked if the key is out of date, like every other operation.
            vault.get_many(key, &[])?;
            vault.remove(name)
        })
    }

    /// Every record's name; see `Vault::names`.
    pub fn names(&self) -> Result<Vec<String>> {
        self.vault.names()
    }

    /// Several records' values, in order, None for one that is missing.
    /// OMAR's own records are never read through this.
    pub fn read(&self, names: &[&str]) -> Result<Vec<Option<Zeroizing<Vec<u8>>>>> {
        ensure!(
            !names.iter().any(|name| name.starts_with(RESERVED)),
            "{RESERVED}* names are OMAR's own"
        );
        self.with_key(|vault, key| vault.get_many(key, names))
    }

    /// One of OMAR's own records (`omar/*`).
    pub(crate) fn own(&self, name: &str) -> Result<Option<Zeroizing<Vec<u8>>>> {
        debug_assert!(name.starts_with(RESERVED));
        self.with_key(|vault, key| vault.get(key, name))
    }

    /// Change one of OMAR's own records; see `Vault::update`.
    pub(crate) fn update_own(
        &self,
        name: &str,
        change: impl FnOnce(Option<&[u8]>) -> Result<Option<Zeroizing<Vec<u8>>>>,
    ) -> Result<()> {
        debug_assert!(name.starts_with(RESERVED));
        self.with_key(|vault, key| vault.update(key, name, change))
    }
}

pub mod cli;
pub mod web;

#[cfg(test)]
mod tests;
