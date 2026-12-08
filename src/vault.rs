//! The secrets vault: one encrypted file, `~/.omar/vault`, for every secret
//! OMAR holds (API keys, named secrets, Slack tokens).
//!
//! - Each record is sealed with XChaCha20-Poly1305 under a random 256-bit
//!   master key. The record's name is bound in as associated data, so an
//!   edited, swapped or renamed record is refused, never misread.
//! - The master key is wrapped once per user (`wraps`, keyed by user name;
//!   only `root` today, more with team accounts, #408). A wrap encapsulates
//!   the master key to the user's hybrid ML-KEM-768 + X25519 public key, so a
//!   wrap for a new user needs no one's password; HKDF-SHA256 combines both
//!   shared secrets, so the wrap holds while either primitive does.
//! - The user's private keys are sealed under a key Argon2id derives from
//!   their password. Each purpose a password serves has its own salt slot in
//!   `kdf` (`wrap` here; the sign-in hash gets its own).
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
//! - Transient secrets (the Argon2id working memory, the decrypted private
//!   keys) are zeroized after use; only the long-lived master key and the
//!   private keys are reliably mlock'd. By-value stack copies that the
//!   compiler makes (e.g. into `StaticSecret::from`) cannot be wiped.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{bail, ensure, Context, Result};
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{XChaCha20Poly1305, XNonce};
use ml_kem::array::typenum::Unsigned;
use ml_kem::kem::{Decapsulate, Encapsulate};
use ml_kem::{EncodedSizeUser, KemCore, MlKem768};
use rand_core::{OsRng, RngCore};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

/// The operator; the only user until team accounts (#408).
pub const ROOT: &str = "root";
/// Record names under this prefix are OMAR's own (e.g. the login record),
/// not the operator's to set or remove by hand.
pub const RESERVED: &str = "omar/";

const VERSION: u32 = 1;
const MAX_FILE: u64 = 16 * 1024 * 1024;
const MAX_VALUE: usize = 64 * 1024;

type DecapsulationKey = <MlKem768 as KemCore>::DecapsulationKey;

/// Errors a caller tells apart: the CLI and the gateway answer each its own way.
#[derive(Debug, thiserror::Error)]
pub enum VaultError {
    #[error("no vault yet; set root's password with `omar passwd`")]
    Missing,
    #[error("wrong password")]
    WrongPassword,
    #[error("the vault is locked; unlock it with `omar unlock`")]
    Locked,
    #[error(
        "the vault was changed outside OMAR ({0} failed its integrity check); it was not used"
    )]
    Tampered(String),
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

/// An XChaCha20-Poly1305 ciphertext (tag included) and its 192-bit nonce.
#[derive(Clone, Serialize, Deserialize)]
struct Sealed {
    nonce: Bytes,
    data: Bytes,
}

/// Argon2id parameters and salt for one purpose of one password.
#[derive(Clone, Serialize, Deserialize)]
struct Kdf {
    salt: Bytes,
    /// Memory in KiB.
    m: u32,
    t: u32,
    p: u32,
}

/// One user's way to the master key.
#[derive(Clone, Serialize, Deserialize)]
struct Wrap {
    /// By purpose: `wrap` opens `private`. Other purposes add their own entry.
    kdf: BTreeMap<String, Kdf>,
    mlkem_public: Bytes,
    x25519_public: Bytes,
    /// The ML-KEM decapsulation key then the X25519 secret, sealed under the
    /// Argon2id key.
    private: Sealed,
    mlkem_ciphertext: Bytes,
    x25519_ephemeral: Bytes,
    /// The master key, sealed under HKDF of both shared secrets.
    master: Sealed,
}

#[derive(Clone, Serialize, Deserialize)]
struct Store {
    version: u32,
    /// Random; bound into every seal, so nothing moves between vaults.
    id: Bytes,
    wraps: BTreeMap<String, Wrap>,
    records: BTreeMap<String, Sealed>,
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
}

impl MasterKey {
    fn new(vault: &[u8], fill: impl FnOnce(&mut [u8])) -> Self {
        let mut bytes = Locked::new(32);
        if !bytes.locked {
            static WARNED: std::sync::Once = std::sync::Once::new();
            let error = std::io::Error::last_os_error();
            WARNED.call_once(|| {
                eprintln!(
                    "warning: cannot lock the vault key in memory ({error}); it may be swapped \
                     to disk. Raise the locked-memory limit (ulimit -l) to fix."
                )
            });
        }
        fill(&mut bytes);
        Self {
            bytes,
            vault: vault.to_vec(),
        }
    }

    fn cipher(&self) -> XChaCha20Poly1305 {
        XChaCha20Poly1305::new((*self.bytes).into())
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

/// An ML-KEM shared secret, moved where it is wiped on drop.
fn zeroizing(mut secret: ml_kem::SharedKey<MlKem768>) -> Zeroizing<[u8; 32]> {
    let mut copy = Zeroizing::new([0u8; 32]);
    copy.copy_from_slice(&secret);
    secret.as_mut_slice().zeroize();
    copy
}

fn random<const N: usize>() -> [u8; N] {
    let mut bytes = [0u8; N];
    OsRng.fill_bytes(&mut bytes);
    bytes
}

fn aad(vault: &[u8], kind: &str, name: &str) -> Vec<u8> {
    let mut aad = b"omar-vault/1/".to_vec();
    aad.extend_from_slice(vault);
    aad.extend_from_slice(format!("/{kind}/{name}").as_bytes());
    aad
}

fn seal(cipher: &XChaCha20Poly1305, aad: &[u8], plain: &[u8]) -> Sealed {
    let nonce = random::<24>();
    let data = cipher
        .encrypt(XNonce::from_slice(&nonce), Payload { msg: plain, aad })
        .expect("XChaCha20-Poly1305 encryption cannot fail for in-memory input");
    Sealed {
        nonce: Bytes(nonce.to_vec()),
        data: Bytes(data),
    }
}

/// Like `open`, decrypted in place in `Locked` memory: for the private keys.
fn open_locked(cipher: &XChaCha20Poly1305, aad: &[u8], sealed: &Sealed) -> Option<Locked> {
    use chacha20poly1305::AeadInPlace;
    let data = &sealed.data.0;
    if sealed.nonce.0.len() != 24 || data.len() < 16 {
        return None;
    }
    let (body, tag) = data.split_at(data.len() - 16);
    let mut plain = Locked::new(body.len());
    plain.copy_from_slice(body);
    cipher
        .decrypt_in_place_detached(
            XNonce::from_slice(&sealed.nonce.0),
            aad,
            &mut plain,
            chacha20poly1305::Tag::from_slice(tag),
        )
        .ok()?;
    Some(plain)
}

fn open(cipher: &XChaCha20Poly1305, aad: &[u8], sealed: &Sealed) -> Option<Zeroizing<Vec<u8>>> {
    if sealed.nonce.0.len() != 24 {
        return None;
    }
    cipher
        .decrypt(
            XNonce::from_slice(&sealed.nonce.0),
            Payload {
                msg: &sealed.data.0,
                aad,
            },
        )
        .ok()
        .map(Zeroizing::new)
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
        salt: Bytes(random::<16>().to_vec()),
        m: ARGON2.0,
        t: ARGON2.1,
        p: ARGON2.2,
    }
}

/// Argon2id costs a vault file may ask for. The parameters are not
/// authenticated, so an edited file must not make unlock exhaust memory or
/// run for hours: 1 GiB, 16 passes, 8 lanes (the default is 64 MiB, 3, 1).
const ARGON2_MAX: (u32, u32, u32) = (1024 * 1024, 16, 8);

fn password_key(kdf: &Kdf, password: &str) -> Result<XChaCha20Poly1305> {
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
    Ok(XChaCha20Poly1305::new(key.as_slice().into()))
}

/// The key that seals a wrap's master key: HKDF-SHA256 over the ML-KEM and
/// X25519 shared secrets, bound to the vault, user, ciphertexts and keys.
fn wrap_key(
    vault: &[u8],
    user: &str,
    wrap: &Wrap,
    mlkem_secret: &[u8],
    x25519_secret: &[u8],
) -> XChaCha20Poly1305 {
    let mut ikm = Zeroizing::new(Vec::with_capacity(64));
    ikm.extend_from_slice(mlkem_secret);
    ikm.extend_from_slice(x25519_secret);
    let mut info = aad(vault, "wrap", user);
    for part in [
        &wrap.mlkem_ciphertext,
        &wrap.x25519_ephemeral,
        &wrap.x25519_public,
        &wrap.mlkem_public,
    ] {
        info.extend_from_slice(&(part.0.len() as u32).to_be_bytes());
        info.extend_from_slice(&part.0);
    }
    let mut key = Zeroizing::new([0u8; 32]);
    // Known limit: hkdf 0.12 keeps the PRK in HMAC state it does not zeroize
    // on drop. Swapping the KDF would change the format, so it stays.
    hkdf::Hkdf::<sha2::Sha256>::new(Some(b"omar-vault ML-KEM-768+X25519"), &ikm)
        .expand(&info, key.as_mut())
        .expect("32 bytes is a valid HKDF-SHA256 length");
    XChaCha20Poly1305::new(key.as_slice().into())
}

/// A new wrap of `master` for `user`, with fresh key pairs whose private half
/// `password` seals.
fn new_wrap(vault: &[u8], user: &str, password: &str, master: &MasterKey) -> Result<Wrap> {
    let (dk, ek) = MlKem768::generate(&mut OsRng);
    let x_secret = x25519_dalek::StaticSecret::random_from_rng(OsRng);
    let x_public = x25519_dalek::PublicKey::from(&x_secret);
    let (ciphertext, mlkem_secret) = ek
        .encapsulate(&mut OsRng)
        .map_err(|_| anyhow::anyhow!("ML-KEM encapsulation failed"))?;
    let mlkem_secret = zeroizing(mlkem_secret);
    let ephemeral = x25519_dalek::StaticSecret::random_from_rng(OsRng);
    let shared = ephemeral.diffie_hellman(&x_public);
    let kdf = new_kdf();
    let dk_len = <DecapsulationKey as EncodedSizeUser>::EncodedSize::USIZE;
    let mut private = Locked::new(dk_len + 32);
    let mut encoded = dk.as_bytes();
    private[..dk_len].copy_from_slice(&encoded);
    encoded.as_mut_slice().zeroize();
    private[dk_len..].copy_from_slice(x_secret.as_bytes());
    let mut wrap = Wrap {
        kdf: BTreeMap::from([("wrap".to_string(), kdf.clone())]),
        mlkem_public: Bytes(ek.as_bytes().to_vec()),
        x25519_public: Bytes(x_public.as_bytes().to_vec()),
        private: seal(
            &password_key(&kdf, password)?,
            &aad(vault, "private", user),
            &private,
        ),
        mlkem_ciphertext: Bytes(ciphertext.to_vec()),
        x25519_ephemeral: Bytes(
            x25519_dalek::PublicKey::from(&ephemeral)
                .as_bytes()
                .to_vec(),
        ),
        master: Sealed {
            nonce: Bytes(Vec::new()),
            data: Bytes(Vec::new()),
        },
    };
    let key = wrap_key(
        vault,
        user,
        &wrap,
        mlkem_secret.as_slice(),
        shared.as_bytes(),
    );
    wrap.master = seal(&key, &aad(vault, "master", user), &master.bytes);
    Ok(wrap)
}

/// The user's private keys, opened with their password.
fn open_private(vault: &[u8], user: &str, wrap: &Wrap, password: &str) -> Result<Locked> {
    let kdf = wrap
        .kdf
        .get("wrap")
        .context("the vault's wrap has no key derivation")?;
    open_locked(
        &password_key(kdf, password)?,
        &aad(vault, "private", user),
        &wrap.private,
    )
    .ok_or_else(|| VaultError::WrongPassword.into())
}

fn unwrap_master(vault: &[u8], user: &str, wrap: &Wrap, private: &[u8]) -> Result<MasterKey> {
    let tampered = || VaultError::Tampered(format!("{user}'s key wrap"));
    let dk_len = <DecapsulationKey as EncodedSizeUser>::EncodedSize::USIZE;
    ensure!(private.len() == dk_len + 32, tampered());
    let mut encoded = ml_kem::Encoded::<DecapsulationKey>::try_from(&private[..dk_len])
        .map_err(|_| tampered())?;
    let dk = DecapsulationKey::from_bytes(&encoded);
    encoded.as_mut_slice().zeroize();
    let ciphertext = ml_kem::Ciphertext::<MlKem768>::try_from(wrap.mlkem_ciphertext.0.as_slice())
        .map_err(|_| tampered())?;
    let mlkem_secret = zeroizing(dk.decapsulate(&ciphertext).map_err(|_| tampered())?);
    let mut x_bytes = Zeroizing::new([0u8; 32]);
    x_bytes.copy_from_slice(&private[dk_len..]);
    let x_secret = x25519_dalek::StaticSecret::from(*x_bytes);
    let ephemeral: [u8; 32] = wrap
        .x25519_ephemeral
        .0
        .as_slice()
        .try_into()
        .map_err(|_| tampered())?;
    let shared = x_secret.diffie_hellman(&ephemeral.into());
    ensure!(shared.was_contributory(), tampered());
    let key = wrap_key(
        vault,
        user,
        wrap,
        mlkem_secret.as_slice(),
        shared.as_bytes(),
    );
    let master = open(&key, &aad(vault, "master", user), &wrap.master).ok_or_else(tampered)?;
    ensure!(master.len() == 32, tampered());
    Ok(MasterKey::new(vault, |bytes| {
        bytes.copy_from_slice(&master)
    }))
}

// ---------------------------------------------------------------- the file

/// What `ls` shows of a secret: its name and, for one long enough not to give
/// itself away, its last four characters.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Entry {
    pub name: String,
    pub last4: Option<String>,
}

/// Record names: path-like segments of letters, digits, `.`, `_` and `-`,
/// e.g. `stripe/api_key`, so a program can refer to one as "vault/entry".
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

    pub fn exists(&self) -> bool {
        self.path.exists()
    }

    /// Make the vault, its master key, and root's wrap under `password`.
    pub fn create(&self, password: &str) -> Result<MasterKey> {
        ensure!(!password.is_empty(), "the password is empty");
        let _lock = Lock::acquire(&self.path)?;
        ensure!(!self.exists(), "{} already exists", self.path.display());
        let id = random::<16>().to_vec();
        let master = MasterKey::new(&id, |bytes| OsRng.fill_bytes(bytes));
        let store = Store {
            version: VERSION,
            wraps: BTreeMap::from([(ROOT.to_string(), new_wrap(&id, ROOT, password, &master)?)]),
            id: Bytes(id),
            records: BTreeMap::new(),
        };
        self.write(&store)?;
        Ok(master)
    }

    /// Derive `user`'s key from `password` and unwrap the master key.
    pub fn unlock(&self, user: &str, password: &str) -> Result<MasterKey> {
        let store = self.load()?;
        let wrap = store.wraps.get(user).ok_or(VaultError::WrongPassword)?;
        let private = open_private(&store.id.0, user, wrap, password)?;
        unwrap_master(&store.id.0, user, wrap, &private)
    }

    /// Re-seal `user`'s private keys under a new password, with a new salt.
    /// The master key, and so every record and unlocked process, is unchanged.
    pub fn change_password(&self, user: &str, current: &str, new: &str) -> Result<()> {
        ensure!(!new.is_empty(), "the password is empty");
        self.change(|store| {
            let id = store.id.0.clone();
            let wrap = store.wraps.get_mut(user).ok_or(VaultError::WrongPassword)?;
            let private = open_private(&id, user, wrap, current)?;
            // Proves the wrap is intact before it is re-sealed.
            unwrap_master(&id, user, wrap, &private)?;
            let kdf = new_kdf();
            wrap.private = seal(
                &password_key(&kdf, new)?,
                &aad(&id, "private", user),
                &private,
            );
            wrap.kdf.insert("wrap".into(), kdf);
            Ok(())
        })
    }

    /// Add or replace a secret.
    pub fn set(&self, key: &MasterKey, name: &str, value: &[u8]) -> Result<()> {
        self.set_many(key, &[(name, value)])
    }

    /// Add or replace several secrets in one write: all of them or none.
    pub fn set_many(&self, key: &MasterKey, records: &[(&str, &[u8])]) -> Result<()> {
        for (name, value) in records {
            check_name(name)?;
            ensure!(!value.is_empty(), "the value is empty");
            ensure!(
                value.len() <= MAX_VALUE,
                "the value is over {MAX_VALUE} bytes"
            );
        }
        self.change(|store| {
            ensure!(store.id.0 == key.vault, VaultError::Locked);
            let cipher = key.cipher();
            for (name, value) in records {
                let sealed = seal(&cipher, &aad(&store.id.0, "record", name), value);
                store.records.insert(name.to_string(), sealed);
            }
            Ok(())
        })
    }

    /// A secret's value, or None if there is no such record.
    #[cfg(test)]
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
        ensure!(store.id.0 == key.vault, VaultError::Locked);
        let cipher = key.cipher();
        names
            .iter()
            .map(|name| {
                store
                    .records
                    .get(*name)
                    .map(|sealed| {
                        open(&cipher, &aad(&store.id.0, "record", name), sealed)
                            .ok_or_else(|| VaultError::Tampered(format!("record {name:?}")).into())
                    })
                    .transpose()
            })
            .collect()
    }

    /// Every secret's name and hint. Opens each record, so one tampered
    /// record is reported rather than listed.
    pub fn list(&self, key: &MasterKey) -> Result<Vec<Entry>> {
        let store = self.load()?;
        ensure!(store.id.0 == key.vault, VaultError::Locked);
        store
            .records
            .iter()
            .map(|(name, sealed)| {
                let value = open(&key.cipher(), &aad(&store.id.0, "record", name), sealed)
                    .ok_or_else(|| VaultError::Tampered(format!("record {name:?}")))?;
                Ok(Entry {
                    name: name.clone(),
                    last4: last4(&value),
                })
            })
            .collect()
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
        let mut removed = 0;
        self.change(|store| {
            removed = names
                .iter()
                .filter(|name| store.records.remove(**name).is_some())
                .count();
            Ok(())
        })?;
        Ok(removed)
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
        let store: Store = serde_json::from_slice(&bytes)
            .map_err(|_| VaultError::Tampered("the file's format".into()))?;
        if store.version != VERSION {
            bail!(
                "{} has version {}; this omar reads version {VERSION}",
                self.path.display(),
                store.version
            );
        }
        Ok(store)
    }

    fn change(&self, apply: impl FnOnce(&mut Store) -> Result<()>) -> Result<()> {
        let _lock = Lock::acquire(&self.path)?;
        let mut store = self.load()?;
        apply(&mut store)?;
        self.write(&store)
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
fn last4(value: &[u8]) -> Option<String> {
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
/// password over the control socket (`omar unlock`), never by a key from
/// another process. Every operation reads the file afresh, so writes by
/// other processes (`omar passwd`, a Slack login) are seen at once.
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

    pub fn unlock(&self, password: &str) -> Result<()> {
        let key = self.vault.unlock(ROOT, password)?;
        *self.key.lock().unwrap() = Some(key);
        Ok(())
    }

    fn with_key<T>(&self, use_key: impl FnOnce(&MasterKey) -> Result<T>) -> Result<T> {
        let key = self.key.lock().unwrap();
        use_key(key.as_ref().ok_or(VaultError::Locked)?)
    }

    pub fn set(&self, name: &str, value: &[u8]) -> Result<()> {
        ensure!(
            !name.starts_with(RESERVED),
            "{RESERVED}* names are OMAR's own"
        );
        self.with_key(|key| self.vault.set(key, name, value))
    }

    pub fn list(&self) -> Result<Vec<Entry>> {
        self.with_key(|key| self.vault.list(key))
    }

    pub fn remove(&self, name: &str) -> Result<bool> {
        ensure!(
            !name.starts_with(RESERVED),
            "{RESERVED}* names are OMAR's own"
        );
        self.with_key(|_| self.vault.remove(name))
    }
}

pub mod cli;

#[cfg(test)]
mod tests;
