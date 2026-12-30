//! The Secrets page's API, `/v1/secrets`, behind the daemon's usual gate (a
//! sign-in cookie or the local token once root has a password).
//!
//! Values go one way: in, on add, rotate or a backend's API key, and never
//! out. Every answer carries names, last four characters and dates only, and
//! nothing here logs a request. Requests arrive in a buffer wiped on drop.
//!
//! - `GET /v1/secrets`: whether root has a password and the vault is
//!   unlocked; each entry with the saved workflows whose `env` lines read it;
//!   the backends whose key the vault can hold.
//! - `POST /v1/secrets/password {password}`: root's first password. Makes the
//!   vault and signs this browser in (the caller sets the cookie).
//! - `POST /v1/secrets {name, value, replace}`: add (refused if it exists) or,
//!   with `replace`, rotate (refused if it does not).
//! - `POST /v1/secrets/remove {name}`.
//! - `POST /v1/secrets/backend {backend, value}` and
//!   `POST /v1/secrets/backend/remove {backend}`: a backend's API key, at
//!   `backends/<backend>`, stored once its test prompt works
//!   (`crate::grants::save_backend_key`): `{saved}`, with `untested` saying
//!   why when the prompt never reached the vendor; 422 when it failed.
//!
//! A webhook token (`webhooks/*`) is changed here like the operator's own, and
//! listed with its delivery path; the page makes the random value itself, so
//! that none comes out here. Entries under OMAR's other prefixes
//! (`topology::VAULT_RESERVED`) are listed
//! read-only, with where they are managed, except `omar/*`, which the vault
//! never lists: only the flow that owns each one checks what it holds.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;
use serde::Deserialize;
use serde_json::{json, Value};
use zeroize::Zeroizing;

use super::VaultError;
use crate::login::{user, Login, SignIn};

/// A saved workflow's program, wherever Mission Control keeps one: a chat's
/// workflow (its draft) or one it approved and ran.
pub struct Workflow {
    pub name: String,
    pub chat: String,
    pub chat_title: String,
    pub program: String,
}

pub enum Reply {
    Json(u16, Value),
    /// Root's first password was set: sign this browser in with the token.
    SignedIn(Value, Zeroizing<String>),
}

/// The message `omar passwd` prints, so both ways of setting it say who signs in.
pub fn password_set_message() -> String {
    format!(
        "Password set. Sign in to Mission Control with username {} and this password.",
        user()
    )
}

/// Fields borrowed from the wiped body where JSON needs no unescaping.
#[derive(Default, Deserialize)]
struct Form<'a> {
    #[serde(borrow, default)]
    name: Cow<'a, str>,
    #[serde(borrow, default)]
    value: Cow<'a, str>,
    #[serde(borrow, default)]
    password: Cow<'a, str>,
    #[serde(borrow, default)]
    backend: Cow<'a, str>,
    #[serde(default)]
    replace: bool,
}

/// One request; `route` is what follows `/v1/secrets` (empty for the list).
/// `check` runs a backend key's test prompt.
pub fn handle(
    login: &Login,
    method: &str,
    route: &str,
    body: &[u8],
    workflows: impl FnOnce() -> Vec<Workflow>,
    address: &crate::webhooks::Address,
    check: crate::grants::KeyChecker,
) -> Reply {
    let vault = login.vault();
    if method == "GET" && route.is_empty() {
        return match list(login, workflows, address) {
            Ok(value) => Reply::Json(200, value),
            Err(error) => failure(&error),
        };
    }
    if method != "POST" {
        return Reply::Json(404, json!({"error": "not found"}));
    }
    // serde's errors can quote the input, so none is passed on.
    let Ok(form) = serde_json::from_slice::<Form>(body) else {
        return Reply::Json(400, json!({"error": "invalid request"}));
    };
    if route == "/password" {
        return set_password(login, &Zeroizing::new(form.password.into_owned()));
    }
    if !vault.has_password() {
        return Reply::Json(
            409,
            json!({"error": "no password is set yet: set one first", "password": false}),
        );
    }
    let value = Zeroizing::new(form.value.into_owned());
    let result = match route {
        "" => save(login, &form.name, &value, form.replace),
        "/remove" => remove(login, &form.name),
        "/backend" => backend_name(&form.backend).and_then(|name| {
            ensure_value(&value)?;
            let backend = crate::backend::by_name(&form.backend).expect("a vault key backend");
            Ok(
                match crate::grants::save_backend_key(vault, backend, &value, check)? {
                    crate::grants::KeySaved::Tested => json!({"saved": name}),
                    crate::grants::KeySaved::Untested(why) => {
                        json!({"saved": name, "untested": why})
                    }
                },
            )
        }),
        "/backend/remove" => backend_name(&form.backend)
            .and_then(|name| Ok(json!({"removed": vault.remove(&name)?}))),
        _ => return Reply::Json(404, json!({"error": "not found"})),
    };
    match result {
        Ok(value) => Reply::Json(200, value),
        Err(error) => failure(&error),
    }
}

fn list(
    login: &Login,
    workflows: impl FnOnce() -> Vec<Workflow>,
    address: &crate::webhooks::Address,
) -> Result<Value> {
    let vault = login.vault();
    let backends: Vec<Value> = crate::grants::vault_key_backends()
        .into_iter()
        .map(|(backend, var)| json!({"backend": backend, "var": var}))
        .collect();
    let password = vault.has_password();
    let unlocked = password && vault.is_unlocked();
    let entries = if unlocked {
        match vault.list() {
            Ok(entries) => entries,
            // `omar passwd` since this daemon unlocked: locked again.
            Err(error) if matches!(super::kind(&error), Some(VaultError::Locked)) => Vec::new(),
            Err(error) => return Err(error),
        }
    } else {
        Vec::new()
    };
    let unlocked = unlocked && vault.is_unlocked();
    let mut uses: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    if !entries.is_empty() {
        let mut seen = BTreeSet::new();
        for workflow in workflows() {
            for id in crate::grants::vault_ids_in_source(&workflow.program) {
                if seen.insert((id.clone(), workflow.chat.clone(), workflow.name.clone())) {
                    uses.entry(id).or_default().push(json!({
                        "name": workflow.name,
                        "chat": workflow.chat,
                        "chatTitle": workflow.chat_title,
                    }));
                }
            }
        }
    }
    let secrets: Vec<Value> = entries
        .into_iter()
        .map(|entry| {
            let hook = crate::webhooks::Hook::from_entry(&entry.name)
                .ok()
                .flatten();
            json!({
                "hook": hook.map(|hook| json!({"path": hook.path(), "repo": hook.repo()})),
                "workflows": uses.remove(&entry.name).unwrap_or_default(),
                "managedBy": managed_by(&entry.name),
                "name": entry.name,
                "last4": entry.last4,
                "changed": entry.changed,
            })
        })
        .collect();
    Ok(json!({
        "password": password,
        "unlocked": unlocked,
        "user": password.then_some(user()),
        "secrets": secrets,
        "backends": backends,
        // Where a hook's path is; `publicUrl` is `omar up --url`, if given.
        "address": {
            "publicUrl": address.public,
            "localUrl": address.local,
            "reachable": address.reachable(),
        },
    }))
}

/// Where an entry under one of OMAR's own prefixes is changed, or None for
/// the operator's own secrets and webhook tokens, which this page changes.
fn managed_by(name: &str) -> Option<&'static str> {
    if name.starts_with(crate::webhooks::ENTRIES) {
        None
    } else if name.starts_with("backends/") {
        Some("backends")
    } else if name.starts_with("slack/") {
        Some("slack")
    } else if crate::topology::VAULT_RESERVED
        .iter()
        .any(|prefix| name.starts_with(prefix))
    {
        Some("omar")
    } else {
        None
    }
}

fn set_password(login: &Login, password: &str) -> Reply {
    let vault = login.vault();
    if vault.has_password() {
        return Reply::Json(
            409,
            json!({"error": "a password is already set; change it with omar passwd"}),
        );
    }
    if password.is_empty() {
        return Reply::Json(400, json!({"error": "the password is empty"}));
    }
    if let Err(error) = vault.create(password) {
        return failure(&error);
    }
    let message = password_set_message();
    match login.sign_in(user(), password) {
        Ok(SignIn::Token(token)) => {
            Reply::SignedIn(json!({"user": user(), "message": message}), token)
        }
        // Set, but this browser is not signed in: the login screen follows.
        Ok(_) => Reply::Json(200, json!({"user": user(), "message": message})),
        Err(error) => failure(&error),
    }
}

fn save(login: &Login, name: &str, value: &str, replace: bool) -> Result<Value> {
    let vault = login.vault();
    super::check_name(name)?;
    ensure_editable(name)?;
    ensure_value(value)?;
    let exists = vault.names()?.iter().any(|stored| stored == name);
    if exists && !replace {
        return Err(Refused(
            409,
            format!("{name} already exists; rotate it to replace its value"),
        )
        .into());
    }
    if !exists && replace {
        return Err(Refused(404, format!("no secret named {name}")).into());
    }
    vault.set(name, value.as_bytes())?;
    Ok(json!({"saved": name}))
}

fn remove(login: &Login, name: &str) -> Result<Value> {
    super::check_name(name)?;
    ensure_editable(name)?;
    if !login.vault().remove(name)? {
        return Err(Refused(404, format!("no secret named {name}")).into());
    }
    Ok(json!({"removed": name}))
}

fn ensure_editable(name: &str) -> Result<()> {
    match managed_by(name) {
        None => Ok(()),
        Some("backends") => Err(Refused(
            400,
            format!("{name} is a backend's API key: set it on the Backends page"),
        )
        .into()),
        Some("slack") => Err(Refused(
            400,
            format!("{name} is Slack's: change it with omar messaging slack login"),
        )
        .into()),
        Some(_) => Err(Refused(400, format!("{name} is OMAR's own")).into()),
    }
}

fn ensure_value(value: &str) -> Result<()> {
    if value.is_empty() {
        return Err(Refused(400, "the value is empty".into()).into());
    }
    Ok(())
}

fn backend_name(backend: &str) -> Result<String> {
    if !crate::grants::vault_key_backends()
        .iter()
        .any(|(name, _)| *name == backend)
    {
        return Err(Refused(
            400,
            format!("{backend:?} takes no API key from the vault; sign it in on the Backends page"),
        )
        .into());
    }
    Ok(crate::grants::backend_vault_id(backend))
}

/// A refusal with its own status.
#[derive(Debug, thiserror::Error)]
#[error("{1}")]
struct Refused(u16, String);

fn failure(error: &anyhow::Error) -> Reply {
    let status = match (error.downcast_ref::<Refused>(), super::kind(error)) {
        (Some(Refused(status, _)), _) => *status,
        _ if error.is::<crate::grants::KeyRejected>() => 422,
        (_, Some(VaultError::Locked)) => 423,
        (_, Some(VaultError::Missing)) => 409,
        (_, Some(VaultError::Tampered(_) | VaultError::Unsupported(_))) => 500,
        _ => 400,
    };
    let mut body = json!({"error": format!("{error:#}")});
    if status == 423 {
        body["locked"] = json!(true);
    }
    Reply::Json(status, body)
}
