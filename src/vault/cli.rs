//! `omar passwd`, `omar unlock` and `omar secret`, and the runtime's end of
//! them on its control socket. Passwords and values are typed with echo off
//! or piped on stdin, never taken from the command line, where `ps` and shell
//! history would show them.

use std::io::{BufRead, IsTerminal, Read};
use std::time::Duration;

use anyhow::{ensure, Context, Result};
use serde_json::{json, Value};
use zeroize::Zeroizing;

use super::{harden_process, Entry, Holder, Vault, ROOT};
use crate::sessions::{rpc, Session};

#[derive(clap::Subcommand)]
pub enum SecretAction {
    /// Add or replace a secret. The value is typed with echo off, or piped on
    /// stdin (one trailing newline is dropped); never an argument
    Set {
        /// e.g. stripe/api_key: letters, digits, '.', '_', '-', segments split by '/'
        name: String,
    },
    /// List the secrets: names, and the last 4 characters of values of 8 or more
    Ls,
    /// Remove a secret
    Rm { name: String },
}

/// One line: typed with echo off on a terminal, else read from stdin.
pub fn read_password(prompt: &str) -> Result<Zeroizing<String>> {
    if std::io::stdin().is_terminal() {
        return Ok(Zeroizing::new(rpassword::prompt_password(prompt)?));
    }
    let mut line = Zeroizing::new(String::new());
    std::io::stdin().lock().read_line(&mut line)?;
    let trimmed = line.trim_end_matches(['\r', '\n']).len();
    line.truncate(trimmed);
    Ok(line)
}

fn new_password() -> Result<Zeroizing<String>> {
    let password = read_password(&format!("New password for {ROOT}: "))?;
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
/// changes the password (piped: the current one, then the new one, a line each).
pub fn passwd() -> Result<()> {
    harden_process();
    let vault = Vault::at(&crate::sessions::home_root());
    if vault.exists() {
        let current = read_password(&format!("Current password for {ROOT}: "))?;
        let new = new_password()?;
        vault.change_password(ROOT, &current, &new)?;
        println!("Password for {ROOT} changed. Unlocked sessions stay unlocked; use the new password from now on.");
    } else {
        let new = new_password()?;
        vault.create(&new)?;
        println!(
            "Password for {ROOT} set; it unlocks the vault at {}. Every `omar up` starts locked: unlock with omar unlock -s NAME",
            vault.path().display()
        );
    }
    Ok(())
}

/// Send root's password to a running session, which derives the key itself.
pub fn unlock(session: &Session) -> Result<()> {
    harden_process();
    ensure!(
        Vault::at(&crate::sessions::home_root()).exists(),
        super::VaultError::Missing
    );
    let password = read_password(&format!("Password for {ROOT}: "))?;
    // Argon2id runs in the session; give it time.
    rpc(
        session,
        json!({"op": "unlock", "password": &*password}),
        Duration::from_secs(60),
    )?;
    println!("Unlocked the vault in session {}.", session.name);
    Ok(())
}

pub fn secret(session: &Session, action: &SecretAction, json_output: bool) -> Result<()> {
    let call = |operation| rpc(session, operation, Duration::from_secs(30));
    match action {
        SecretAction::Set { name } => {
            super::check_name(name)?;
            let value = read_value(name)?;
            call(json!({"op": "secret_set", "name": name, "value": &*value}))?;
            println!("Saved secret {name}.");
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
    let mut value = Zeroizing::new(String::new());
    std::io::stdin()
        .take(super::MAX_VALUE as u64 + 3)
        .read_to_string(&mut value)
        .context("the value must be UTF-8 text")?;
    for ending in ["\r\n", "\n"] {
        if value.ends_with(ending) {
            let len = value.len() - ending.len();
            value.truncate(len);
            break;
        }
    }
    Ok(value)
}

/// The control-socket operations `control` answers.
pub const OPERATIONS: [&str; 4] = ["unlock", "secret_set", "secret_ls", "secret_rm"];

/// The runtime's end: the vault operations of the control socket, or None
/// for any other operation. The caller has checked the peer is this user.
pub fn control(holder: &Holder, operation: &Value) -> Option<Result<Value>> {
    let text = |field: &str| {
        operation[field]
            .as_str()
            .with_context(|| format!("{field} is required"))
    };
    Some(match operation["op"].as_str()? {
        "unlock" => text("password")
            .and_then(|password| holder.unlock(password))
            .map(|()| json!({"unlocked": true})),
        "secret_set" => text("name").and_then(|name| {
            let value = text("value")?;
            holder.set(name, value.as_bytes())?;
            Ok(json!({"saved": name}))
        }),
        "secret_ls" => holder.list().map(|entries| json!(entries)),
        "secret_rm" => text("name")
            .and_then(|name| holder.remove(name))
            .map(|removed| json!({"removed": removed})),
        _ => return None,
    })
}
