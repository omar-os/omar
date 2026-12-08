use super::*;
use serde_json::Value;

fn vault() -> (tempfile::TempDir, Vault) {
    let home = tempfile::tempdir().unwrap();
    let vault = Vault::at(home.path());
    (home, vault)
}

fn edit(vault: &Vault, change: impl FnOnce(&mut Value)) {
    let mut json: Value = serde_json::from_slice(&fs::read(vault.path()).unwrap()).unwrap();
    change(&mut json);
    fs::write(vault.path(), serde_json::to_vec(&json).unwrap()).unwrap();
}

fn flip(text: &Value) -> Value {
    let mut bytes = base64::engine::general_purpose::STANDARD
        .decode(text.as_str().unwrap())
        .unwrap();
    bytes[0] ^= 1;
    Value::String(base64::engine::general_purpose::STANDARD.encode(bytes))
}

fn kind(error: &anyhow::Error) -> Option<&VaultError> {
    error.downcast_ref::<VaultError>()
}

#[test]
fn secrets_round_trip_through_a_fresh_unlock() {
    let (_home, vault) = vault();
    let key = vault.create("hunter2").unwrap();
    vault
        .set(&key, "stripe/api_key", b"sk_live_0123456789")
        .unwrap();
    vault.set(&key, "pin", b"1234").unwrap();
    drop(key);
    let key = vault.unlock(ROOT, "hunter2").unwrap();
    assert_eq!(
        vault
            .get(&key, "stripe/api_key")
            .unwrap()
            .unwrap()
            .as_slice(),
        b"sk_live_0123456789"
    );
    assert!(vault.get(&key, "missing").unwrap().is_none());
    assert_eq!(
        vault.list(&key).unwrap(),
        vec![
            Entry {
                name: "pin".into(),
                last4: None
            },
            Entry {
                name: "stripe/api_key".into(),
                last4: Some("6789".into())
            },
        ]
    );
    vault.set(&key, "pin", b"rotated-pin-99").unwrap();
    assert_eq!(
        vault.get(&key, "pin").unwrap().unwrap().as_slice(),
        b"rotated-pin-99"
    );
    assert!(vault.remove("pin").unwrap());
    assert!(!vault.remove("pin").unwrap());
    assert_eq!(vault.list(&key).unwrap().len(), 1);
}

#[test]
fn nothing_is_stored_in_plain_text_and_the_file_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let (_home, vault) = vault();
    let key = vault.create("correct horse").unwrap();
    vault
        .set(&key, "github/token", b"ghp_SENTINELSECRET")
        .unwrap();
    let raw = fs::read_to_string(vault.path()).unwrap();
    for plain in ["ghp_SENTINELSECRET", "correct horse"] {
        assert!(!raw.contains(plain));
        let encoded = base64::engine::general_purpose::STANDARD.encode(plain);
        assert!(!raw.contains(&encoded[..encoded.len() - 4]));
    }
    assert_eq!(
        fs::metadata(vault.path()).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        fs::metadata(vault.path().with_extension("lock"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    // Only the vault and its lock: no temp file is left behind.
    assert_eq!(
        fs::read_dir(vault.path().parent().unwrap())
            .unwrap()
            .count(),
        2
    );
    // The documented shape: one wrap per user, a salt per purpose.
    let json: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(json["version"], 1);
    assert!(json["wraps"]["root"]["kdf"]["wrap"]["salt"].is_string());
    assert!(json["records"]["github/token"]["nonce"].is_string());
}

#[test]
fn a_wrong_password_is_refused_and_named() {
    let (_home, vault) = vault();
    vault.create("right").unwrap();
    let error = vault.unlock(ROOT, "wrong").err().unwrap();
    assert!(matches!(kind(&error), Some(VaultError::WrongPassword)));
    let error = vault.unlock("nobody", "right").err().unwrap();
    assert!(matches!(kind(&error), Some(VaultError::WrongPassword)));
    let error = Vault::at(Path::new("/nonexistent"))
        .unlock(ROOT, "x")
        .err()
        .unwrap();
    assert!(matches!(kind(&error), Some(VaultError::Missing)));
}

#[test]
fn a_tampered_record_is_refused_not_misread() {
    let (_home, vault) = vault();
    let key = vault.create("pw").unwrap();
    vault.set(&key, "a", b"value-of-a-123").unwrap();
    vault.set(&key, "b", b"value-of-b-456").unwrap();
    // A flipped ciphertext bit.
    edit(&vault, |json| {
        let data = &json["records"]["a"]["data"];
        json["records"]["a"]["data"] = flip(data);
    });
    let error = vault.get(&key, "a").err().unwrap();
    assert!(matches!(kind(&error), Some(VaultError::Tampered(_))));
    assert!(vault.list(&key).is_err());
    // A record moved under another name: the name is bound in.
    edit(&vault, |json| {
        json["records"]["a"] = json["records"]["b"].clone();
    });
    let error = vault.get(&key, "a").err().unwrap();
    assert!(matches!(kind(&error), Some(VaultError::Tampered(_))));
    assert_eq!(
        vault.get(&key, "b").unwrap().unwrap().as_slice(),
        b"value-of-b-456"
    );
}

#[test]
fn a_tampered_key_wrap_or_file_is_refused() {
    for field in [
        "master",
        "mlkem_ciphertext",
        "x25519_ephemeral",
        "x25519_public",
    ] {
        let (_home, vault) = vault();
        vault.create("pw").unwrap();
        edit(&vault, |json| {
            let wrap = &mut json["wraps"]["root"];
            if field == "master" {
                wrap["master"]["data"] = flip(&wrap["master"]["data"]);
            } else {
                wrap[field] = flip(&wrap[field]);
            }
        });
        let error = vault.unlock(ROOT, "pw").err().unwrap();
        assert!(
            matches!(kind(&error), Some(VaultError::Tampered(_))),
            "{field}: {error}"
        );
    }
    let (_home, vault) = vault();
    vault.create("pw").unwrap();
    fs::write(vault.path(), "not json").unwrap();
    let error = vault.unlock(ROOT, "pw").err().unwrap();
    assert!(matches!(kind(&error), Some(VaultError::Tampered(_))));
}

#[test]
fn a_key_never_writes_into_another_vault() {
    let (_one, first) = vault();
    let (_two, second) = vault();
    let key = first.create("pw").unwrap();
    second.create("pw").unwrap();
    let error = second.set(&key, "x", b"value").err().unwrap();
    assert!(matches!(kind(&error), Some(VaultError::Locked)));
}

#[test]
fn changing_the_password_keeps_every_secret() {
    let (_home, vault) = vault();
    let key = vault.create("old").unwrap();
    vault.set(&key, "k", b"kept-value").unwrap();
    let error = vault.change_password(ROOT, "bad", "new").err().unwrap();
    assert!(matches!(kind(&error), Some(VaultError::WrongPassword)));
    vault.change_password(ROOT, "old", "new").unwrap();
    assert!(vault.unlock(ROOT, "old").is_err());
    let fresh = vault.unlock(ROOT, "new").unwrap();
    assert_eq!(
        vault.get(&fresh, "k").unwrap().unwrap().as_slice(),
        b"kept-value"
    );
    // A key unlocked before the change still works: the master key is the same.
    vault.set(&key, "k2", b"also-fine").unwrap();
}

#[test]
fn creating_twice_or_empty_is_refused() {
    let (_home, vault) = vault();
    assert!(vault.create("").is_err());
    vault.create("pw").unwrap();
    assert!(vault.create("pw").is_err());
}

#[test]
fn names_and_values_are_checked() {
    for good in ["a", "stripe/api_key", "slack/bot_token", "A.b-c_9/x"] {
        check_name(good).unwrap();
    }
    for bad in [
        "",
        "/a",
        "a/",
        "a//b",
        "../a",
        "a/./b",
        "has space",
        "é",
        &"x".repeat(129),
    ] {
        assert!(check_name(bad).is_err(), "{bad:?}");
    }
    let (_home, vault) = vault();
    let key = vault.create("pw").unwrap();
    assert!(vault.set(&key, "x", b"").is_err());
    assert!(vault.set(&key, "x", &vec![b'a'; MAX_VALUE + 1]).is_err());
}

#[test]
fn a_holder_starts_locked_and_unlocks_only_with_the_password() {
    let (_home, vault) = vault();
    let key = vault.create("pw").unwrap();
    vault
        .set(&key, "slack/bot_token", b"xoxb-written-by-another-process")
        .unwrap();
    let holder = Holder::new(Vault::at(vault.path().parent().unwrap()));
    for result in [
        holder.list().map(|_| ()),
        holder.set("x", b"value"),
        holder.remove("x").map(|_| ()),
    ] {
        assert!(matches!(
            kind(&result.err().unwrap()),
            Some(VaultError::Locked)
        ));
    }
    assert!(matches!(
        kind(&holder.unlock("nope").err().unwrap()),
        Some(VaultError::WrongPassword)
    ));
    assert!(holder.list().is_err());
    holder.unlock("pw").unwrap();
    holder.set("x", b"value-x-123").unwrap();
    // Sees what other processes wrote, and they see its writes.
    assert_eq!(holder.list().unwrap().len(), 2);
    assert_eq!(
        vault.get(&key, "x").unwrap().unwrap().as_slice(),
        b"value-x-123"
    );
    assert!(holder.set("omar/login", b"value").is_err());
    assert!(holder.remove("omar/login").is_err());
    assert!(holder.remove("x").unwrap());
}

#[test]
fn errors_never_carry_values_or_passwords() {
    let (_home, vault) = vault();
    let key = vault.create("p@ss-SENTINEL").unwrap();
    vault.set(&key, "n", b"VALUE-SENTINEL-1").unwrap();
    edit(&vault, |json| {
        json["records"]["n"]["data"] = flip(&json["records"]["n"]["data"]);
    });
    let errors = [
        vault.get(&key, "n").err().unwrap(),
        vault.unlock(ROOT, "WRONG-SENTINEL").err().unwrap(),
        vault
            .set(&key, "bad name", b"VALUE-SENTINEL-2")
            .err()
            .unwrap(),
    ];
    for error in errors {
        let text = format!("{error:#}");
        assert!(!text.contains("SENTINEL"), "{text}");
    }
}

#[test]
fn the_control_socket_peer_is_this_user() {
    let (a, _b) = std::os::unix::net::UnixStream::pair().unwrap();
    assert!(peer_is_owner(&a));
}
