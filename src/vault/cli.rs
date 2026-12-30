//! `omar passwd`, `omar unlock` and `omar secret`, and the runtime's end of
//! them on its control socket. Passwords and values are typed with echo off
//! or piped on stdin, never taken from the command line, where `ps` and shell
//! history would show them.

use std::io::{IsTerminal, Read};
use std::time::Duration;

use anyhow::{bail, ensure, Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use zeroize::Zeroizing;

use super::{harden_process, Entry, Holder, Vault, ROOT};
use crate::login::user;
use crate::sessions::{rpc, Session};

#[derive(clap::Subcommand)]
pub enum SecretAction {
    /// Add or replace a secret. The value is typed with echo off, or piped on
    /// stdin (one trailing newline is dropped); never an argument
    Set {
        /// e.g. stripe/api_key: letters, digits, '.', '_', '-', segments split by '/'
        name: String,
    },
    /// Make the token a webhook's callers must send, and print it, once
    ///
    /// For `physical action ... from Webhook("NAME")`, or with --github
    /// `from GitHub("OWNER/REPO")`. Also prints the delivery URL and what to
    /// enter at the caller.
    Webhook {
        /// The webhook's name, e.g. review-button; with --github the repository, e.g. omar-os/omar
        name: String,
        /// A GitHub repository's webhook
        #[arg(long)]
        github: bool,
        /// Replace the token if there is one: callers with the old one stop working
        #[arg(long)]
        replace: bool,
    },
    /// List the secrets: names, and the last 4 characters of values of 8 or more
    Ls,
    /// Remove a secret
    Rm { name: String },
}

const MAX_PASSWORD: usize = 4096;

/// Up to `limit` bytes of stdin (to the first newline if `line`), read from
/// fd 0 straight into a buffer wiped on drop. Not through std's stdin, whose
/// process-wide buffer keeps a copy that is never wiped; a line is read a
/// byte at a time so the next line stays for the next read.
fn read_stdin(limit: usize, line: bool) -> Result<Zeroizing<Vec<u8>>> {
    use std::os::fd::FromRawFd;
    // SAFETY: fd 0 is open for the process's life; ManuallyDrop never closes it.
    let mut stdin = std::mem::ManuallyDrop::new(unsafe { std::fs::File::from_raw_fd(0) });
    let mut buffer = Zeroizing::new(vec![0u8; limit + 1]);
    let mut len = 0;
    while len <= limit {
        let end = if line { len + 1 } else { limit + 1 };
        match stdin.read(&mut buffer[len..end]) {
            Ok(0) => break,
            Ok(read) => {
                len += read;
                if line && buffer[len - 1] == b'\n' {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error.into()),
        }
    }
    ensure!(len <= limit, "the input is over {limit} bytes");
    buffer.truncate(len);
    Ok(buffer)
}

/// Bytes as text, moved (not copied); invalid bytes are wiped too.
fn into_text(mut bytes: Zeroizing<Vec<u8>>, what: &str) -> Result<Zeroizing<String>> {
    String::from_utf8(std::mem::take(&mut *bytes))
        .map(Zeroizing::new)
        .map_err(|error| {
            drop(Zeroizing::new(error.into_bytes()));
            anyhow::anyhow!("the {what} must be UTF-8 text")
        })
}

/// One line: typed with echo off on a terminal, else read from stdin.
pub fn read_password(prompt: &str) -> Result<Zeroizing<String>> {
    if std::io::stdin().is_terminal() {
        return Ok(Zeroizing::new(rpassword::prompt_password(prompt)?));
    }
    let mut line = read_stdin(MAX_PASSWORD, true)?;
    let trimmed = line.len()
        - line
            .iter()
            .rev()
            .take_while(|b| matches!(b, b'\r' | b'\n'))
            .count();
    line.truncate(trimmed);
    into_text(line, "password")
}

fn new_password() -> Result<Zeroizing<String>> {
    let password = read_password(&format!("New password for {}: ", user()))?;
    ensure!(!password.is_empty(), "the password is empty");
    if std::io::stdin().is_terminal() {
        ensure!(
            *read_password("Again: ")? == *password,
            "the passwords don't match"
        );
    }
    Ok(password)
}

/// Set root's password: the first time it makes the vault; after that it
/// changes the password and the vault's key (piped: the current one, then the
/// new one, a line each).
pub fn passwd() -> Result<()> {
    harden_process();
    let vault = Vault::at(&crate::sessions::home_root());
    if vault.exists() {
        let current = read_password(&format!("Current password for {}: ", user()))?;
        let new = new_password()?;
        vault.change_password(ROOT, &current, &new)?;
        println!(
            "Password for {name} changed, and the vault's key with it: running sessions are locked \
             and every browser is signed out. Unlock with omar unlock -s NAME, or sign in \
             (username {name}).",
            name = user()
        );
    } else {
        create(&vault)?;
    }
    Ok(())
}

/// Ask for root's first password and make the vault with it.
fn create(vault: &Vault) -> Result<Zeroizing<String>> {
    let password = new_password()?;
    vault.create(&password)?;
    println!(
        "Password set. Sign in to Mission Control with username {} and this password.\n\
         It also encrypts the vault ({}); each session starts locked: omar unlock -s NAME, or \
         sign in.",
        user(),
        vault.path().display()
    );
    Ok(password)
}

/// The first time something is stored there is no vault yet: ask for root's
/// password, which makes one. False if there already was one.
pub fn create_if_missing() -> Result<Option<Zeroizing<String>>> {
    let vault = Vault::at(&crate::sessions::home_root());
    if vault.exists() {
        return Ok(None);
    }
    eprintln!(
        "No password is set yet. Set one for {} first: it encrypts the secrets, and from \
         now on every browser signs in to Mission Control with it.",
        user()
    );
    create(&vault).map(Some)
}

/// Send root's password to a running session, which derives the key itself.
pub fn unlock(session: &Session) -> Result<()> {
    harden_process();
    ensure!(
        Vault::at(&crate::sessions::home_root()).exists(),
        super::VaultError::Missing
    );
    let password = read_password(&format!("Password for {}: ", user()))?;
    unlock_session(session, &password)?;
    println!("Unlocked the vault in session {}.", session.name);
    Ok(())
}

fn unlock_session(session: &Session, password: &str) -> Result<()> {
    let password = base64(password.as_bytes());
    // Argon2id runs in the session; give it time.
    rpc(
        session,
        VaultOp {
            op: "unlock",
            password: Some(&password),
            ..VaultOp::default()
        },
        Duration::from_secs(60),
    )?;
    Ok(())
}

pub fn secret(session: &Session, action: &SecretAction, json_output: bool) -> Result<()> {
    let call = |operation| rpc(session, operation, Duration::from_secs(30));
    match action {
        SecretAction::Set { name } => {
            harden_process();
            super::check_name(name)?;
            // A backend's key is tested first, as `omar connect` does.
            let backend = crate::grants::key_backend(name)?;
            if let Some(password) = create_if_missing()? {
                unlock_session(session, &password)?;
            }
            let value = base64(read_value(name)?.as_bytes());
            if let Some(backend) = backend {
                println!(
                    "Checking {} with a test prompt and this key…",
                    backend.kind().name()
                );
            }
            let saved = rpc(
                session,
                VaultOp {
                    op: "secret_set",
                    name: Some(name),
                    value: Some(&value),
                    ..VaultOp::default()
                },
                // The test prompt has 90s.
                Duration::from_secs(if backend.is_some() { 120 } else { 30 }),
            )?;
            match backend {
                Some(backend) => crate::backend::connect::print_saved(
                    backend,
                    &match saved["untested"].as_str() {
                        Some(why) => crate::grants::KeySaved::Untested(why.to_string()),
                        None => crate::grants::KeySaved::Tested,
                    },
                ),
                None => println!("Saved secret {name}."),
            }
        }
        SecretAction::Webhook {
            name,
            github,
            replace,
        } => {
            harden_process();
            let hook = crate::webhooks::Hook::from_command(name, *github)?;
            let entry = hook.entry();
            if let Some(password) = create_if_missing()? {
                unlock_session(session, &password)?;
            }
            let value = crate::webhooks::generate();
            rpc(
                session,
                VaultOp {
                    op: if *replace {
                        "secret_set"
                    } else {
                        "webhook_add"
                    },
                    name: Some(&entry),
                    value: Some(&base64(value.as_bytes())),
                    ..VaultOp::default()
                },
                Duration::from_secs(30),
            )?;
            let address = crate::webhooks::Address {
                public: session.https_url.clone(),
                local: session.url.clone(),
            };
            if json_output {
                let out = json!({
                    "name": entry,
                    "value": *value,
                    "url": format!("{}{}", address.base(), hook.path()),
                    "reachable": address.reachable(),
                });
                println!("{}", serde_json::to_string_pretty(&out)?);
                return Ok(());
            }
            println!("The token of {hook}, shown only now:\n\n  {}\n", *value);
            print!("{}", hook.setup(&address).replace("TOKEN", &value));
        }
        SecretAction::Rm { name } => {
            let removed = call(json!({"op": "secret_rm", "name": name}))?;
            if removed["removed"] == true {
                println!("Removed secret {name}.");
            } else {
                anyhow::bail!("no secret named {name}");
            }
        }
        SecretAction::Ls => {
            let entries: Vec<Entry> = serde_json::from_value(call(json!({"op": "secret_ls"}))?)?;
            if json_output {
                println!("{}", serde_json::to_string_pretty(&entries)?);
            } else if entries.is_empty() {
                println!("No secrets yet. Add one: omar secret set NAME");
            } else {
                let width = entries
                    .iter()
                    .map(|e| e.name.len())
                    .max()
                    .unwrap_or(0)
                    .max(4);
                println!("{:<width$}  LAST 4", "NAME");
                for entry in entries {
                    // The vault already replaced control characters in last4.
                    let hint = entry
                        .last4
                        .map_or("(short)".to_string(), |s| format!("…{s}"));
                    println!("{:<width$}  {hint}", entry.name);
                }
            }
        }
    }
    Ok(())
}

fn read_value(name: &str) -> Result<Zeroizing<String>> {
    if std::io::stdin().is_terminal() {
        return Ok(Zeroizing::new(rpassword::prompt_password(format!(
            "Value for {name}: "
        ))?));
    }
    let mut value = read_stdin(super::MAX_VALUE + 2, false)?;
    for ending in [&b"\r\n"[..], b"\n"] {
        if value.ends_with(ending) {
            let len = value.len() - ending.len();
            value.truncate(len);
            break;
        }
    }
    into_text(value, "value")
}

/// A vault operation on the control socket. Passwords and values travel as
/// base64, which has nothing to escape, so the runtime borrows them straight
/// from its wiped frame buffer: an escaped JSON string would be copied
/// through serde_json's scratch buffer, which is never wiped.
#[derive(Default, Serialize, Deserialize)]
struct VaultOp<'a> {
    op: &'a str,
    #[serde(borrow, default, skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(borrow, default, skip_serializing_if = "Option::is_none")]
    password: Option<&'a str>,
    #[serde(borrow, default, skip_serializing_if = "Option::is_none")]
    value: Option<&'a str>,
}

/// Base64 of a secret, written into a wiped buffer of the exact size.
fn base64(secret: &[u8]) -> Zeroizing<String> {
    let len = base64::encoded_len(secret.len(), true).expect("a value under MAX_FRAME");
    let mut text = Zeroizing::new(vec![0u8; len]);
    base64::engine::general_purpose::STANDARD
        .encode_slice(secret, &mut text[..])
        .expect("the buffer has the encoded length");
    into_text(text, "base64").expect("base64 is ASCII")
}

/// A base64 field decoded into a wiped buffer.
fn decode(field: Option<&str>, what: &str) -> Result<Zeroizing<Vec<u8>>> {
    let text = field.with_context(|| format!("{what} is required"))?;
    let mut bytes = Zeroizing::new(vec![0u8; base64::decoded_len_estimate(text.len())]);
    let len = base64::engine::general_purpose::STANDARD
        .decode_slice(text, &mut bytes[..])
        .map_err(|_| anyhow::anyhow!("{what} is not base64"))?;
    bytes.truncate(len);
    Ok(bytes)
}

/// The control-socket operations `control` answers.
pub const OPERATIONS: [&str; 5] = [
    "unlock",
    "secret_set",
    "webhook_add",
    "secret_ls",
    "secret_rm",
];

/// The runtime's end of a vault operation: `frame` is the whole control
/// frame, in the caller's wiped buffer; secrets are read from it in place.
/// The caller has checked the operation is in OPERATIONS and the peer is
/// this user. A backend's API key is stored only if `check` does not fail
/// it (`crate::grants::save_backend_key`).
pub fn control(holder: &Holder, frame: &[u8], check: crate::grants::KeyChecker) -> Result<Value> {
    #[derive(Deserialize)]
    struct Frame<'a> {
        #[serde(borrow)]
        operation: VaultOp<'a>,
    }
    // serde's errors can quote the input, so none is passed on.
    let Frame { operation } =
        serde_json::from_slice(frame).map_err(|_| anyhow::anyhow!("invalid vault request"))?;
    let name = || operation.name.context("name is required");
    match operation.op {
        "unlock" => {
            let password = decode(operation.password, "password")?;
            let password =
                std::str::from_utf8(&password).map_err(|_| super::VaultError::WrongPassword)?;
            holder.unlock(password)?;
            Ok(json!({"unlocked": true}))
        }
        "secret_set" => {
            let name = name()?;
            let value = decode(operation.value, "value")?;
            let Some(backend) = crate::grants::key_backend(name)? else {
                holder.set(name, &value)?;
                return Ok(json!({"saved": name}));
            };
            let key = std::str::from_utf8(&value)
                .map_err(|_| anyhow::anyhow!("the API key is not UTF-8 text"))?;
            Ok(
                match crate::grants::save_backend_key(holder, backend, key, check)? {
                    crate::grants::KeySaved::Tested => json!({"saved": name}),
                    crate::grants::KeySaved::Untested(why) => {
                        json!({"saved": name, "untested": why})
                    }
                },
            )
        }
        "webhook_add" => {
            let name = name()?;
            let hook = crate::webhooks::Hook::from_entry(name)?
                .with_context(|| format!("{name} is not a webhook's token"))?;
            holder.add_webhook(&hook, &decode(operation.value, "value")?)?;
            Ok(json!({"saved": name}))
        }
        "secret_ls" => Ok(json!(holder.list()?)),
        "secret_rm" => Ok(json!({"removed": holder.remove(name()?)?})),
        other => bail!("unknown vault operation {other:?}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(operation: VaultOp) -> Vec<u8> {
        serde_json::to_vec(&json!({ "operation": operation })).unwrap()
    }

    /// For a secret that is no backend's key: there is nothing to test.
    fn untested(_: &dyn crate::backend::Backend, _: &str) -> crate::backend::KeyCheck {
        panic!("only a backend's key has a test prompt")
    }

    /// `omar secret set backends/<name>` takes the path `omar connect` → a
    /// does: the key is stored only if its test prompt does not fail.
    #[test]
    fn a_backend_key_set_on_the_socket_is_tested_like_omar_connect() {
        use crate::backend::KeyCheck;
        fn fake(backend: &dyn crate::backend::Backend, key: &str) -> KeyCheck {
            assert_eq!(backend.kind().name(), "claude");
            match key {
                "sk-works" => KeyCheck::Works,
                "sk-offline" => KeyCheck::Untested("claude is not installed here".into()),
                _ => KeyCheck::Failed("Invalid API key: [the key]".into()),
            }
        }
        let home = tempfile::tempdir().unwrap();
        Vault::at(home.path()).create("pw").unwrap();
        let holder = Holder::new(Vault::at(home.path()));
        holder.unlock("pw").unwrap();
        let set = |name: &str, value: &str, check: crate::grants::KeyChecker| {
            let value = base64(value.as_bytes());
            control(
                &holder,
                &frame(VaultOp {
                    op: "secret_set",
                    name: Some(name),
                    value: Some(&value),
                    ..VaultOp::default()
                }),
                check,
            )
        };
        let stored = |name: &str| {
            holder.read(&[name]).unwrap()[0]
                .as_deref()
                .map(|value| String::from_utf8(value.to_vec()).unwrap())
        };

        let rejected = format!("{:#}", set("backends/claude", "sk-typo", fake).unwrap_err());
        assert_eq!(
            rejected,
            "claude's test prompt failed with this key, so it was not saved: Invalid API key: [the key]"
        );
        assert_eq!(stored("backends/claude"), None);

        assert_eq!(
            set("backends/claude", "sk-offline", fake).unwrap(),
            json!({"saved": "backends/claude", "untested": "claude is not installed here"})
        );
        assert_eq!(stored("backends/claude").as_deref(), Some("sk-offline"));
        assert_eq!(
            set("backends/claude", "sk-works", fake).unwrap(),
            json!({"saved": "backends/claude"})
        );
        assert_eq!(stored("backends/claude").as_deref(), Some("sk-works"));

        // No key for these to read: refused before any test prompt.
        for (name, said) in [
            ("backends/pi", "pi takes no API key from the vault"),
            (
                "backends/opencode",
                "opencode takes no API key from the vault",
            ),
            ("backends/nope", "no backend is named \"nope\""),
            ("backends/Claude", "name it backends/claude"),
        ] {
            let error = format!("{:#}", set(name, "sk-works", untested).unwrap_err());
            assert!(error.contains(said), "{error}");
            assert_eq!(stored(name), None);
        }
        // Any other name is stored as given.
        assert_eq!(
            set("stripe/api_key", "sk_test", untested).unwrap(),
            json!({"saved": "stripe/api_key"})
        );
        assert_eq!(stored("stripe/api_key").as_deref(), Some("sk_test"));
    }

    /// Of calls at once, one makes the token; the others are refused, saying
    /// how to replace it, and leave it as it is.
    #[test]
    fn a_webhook_gets_a_first_token_once() {
        let home = tempfile::tempdir().unwrap();
        Vault::at(home.path()).create("pw").unwrap();
        // As two sessions share a vault: each its own holder.
        let add = |name: &str, token: &str| {
            let holder = Holder::new(Vault::at(home.path()));
            holder.unlock("pw").unwrap();
            let operation = frame(VaultOp {
                op: "webhook_add",
                name: Some(name),
                value: Some(&base64(token.as_bytes())),
                ..VaultOp::default()
            });
            control(&holder, &operation, untested)
                .map(|_| token.to_string())
                .map_err(|error| format!("{error:#}"))
        };
        let results: Vec<_> = std::thread::scope(|scope| {
            let calls: Vec<_> = (0..4)
                .map(|n| scope.spawn(move || add("webhooks/ci", &format!("token-{n}"))))
                .collect();
            calls.into_iter().map(|call| call.join().unwrap()).collect()
        });
        let made: Vec<_> = results.iter().flatten().collect();
        assert_eq!(made.len(), 1, "{results:?}");
        for refused in results.iter().filter_map(|result| result.as_ref().err()) {
            assert!(
                refused.contains("stop its callers from working")
                    && refused.ends_with("omar secret webhook --replace ci"),
                "{refused}"
            );
        }
        let holder = Holder::new(Vault::at(home.path()));
        holder.unlock("pw").unwrap();
        let stored = holder.read(&["webhooks/ci"]).unwrap().pop().flatten();
        assert_eq!(stored.unwrap().as_slice(), made[0].as_bytes());
        assert!(add("stripe/api_key", "x")
            .unwrap_err()
            .contains("not a webhook's token"));
    }

    #[test]
    fn secrets_cross_the_socket_as_base64_and_are_read_in_place() {
        let home = tempfile::tempdir().unwrap();
        let password = "pw with \"quotes\" and \\ SENTINEL";
        Vault::at(home.path()).create(password).unwrap();
        let holder = Holder::new(Vault::at(home.path()));
        let encoded = base64(password.as_bytes());
        assert_eq!(
            *encoded,
            base64::engine::general_purpose::STANDARD.encode(password)
        );
        let unlock = frame(VaultOp {
            op: "unlock",
            password: Some(&encoded),
            ..VaultOp::default()
        });
        assert!(!String::from_utf8_lossy(&unlock).contains("SENTINEL"));
        control(&holder, &unlock, untested).unwrap();
        let value = "line\n\"SENTINEL\"\\";
        let encoded = base64(value.as_bytes());
        control(
            &holder,
            &frame(VaultOp {
                op: "secret_set",
                name: Some("k"),
                value: Some(&encoded),
                ..VaultOp::default()
            }),
            untested,
        )
        .unwrap();
        let key = Vault::at(home.path()).unlock(ROOT, password).unwrap();
        assert_eq!(
            Vault::at(home.path())
                .get(&key, "k")
                .unwrap()
                .unwrap()
                .as_slice(),
            value.as_bytes()
        );
        // Not base64, or escaped (which serde_json would copy): refused,
        // without the value in the error.
        for bad in [
            br#"{"operation":{"op":"secret_set","name":"k","value":"SENTINEL!"}}"#.as_slice(),
            br#"{"operation":{"op":"secret_set","name":"k","value":"SENTINEL\n"}}"#,
            br#"{"operation":{"op":"unlock","password":"SENTINEL\"x"}}"#,
        ] {
            let error = format!("{:#}", control(&holder, bad, untested).unwrap_err());
            assert!(!error.contains("SENTINEL"), "{error}");
        }
    }
}
