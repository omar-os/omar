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
    let listed = vault.list(&key).unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|entry| (entry.name.as_str(), entry.last4.as_deref()))
            .collect::<Vec<_>>(),
        vec![("pin", None), ("stripe/api_key", Some("6789"))]
    );
    // Each knows when it was set.
    assert!(listed.iter().all(|entry| entry.changed.is_some()));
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
    // The documented shape: one wrap per user, a salt per purpose, an
    // algorithm id on every KDF entry and seal.
    let json: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(json["version"], 2);
    let kdf = &json["wraps"]["root"]["kdf"];
    for purpose in ["wrap", "signin"] {
        assert_eq!(kdf[purpose]["alg"], "argon2id");
        assert!(kdf[purpose]["salt"].is_string());
    }
    assert_ne!(kdf["wrap"]["salt"], kdf["signin"]["salt"]);
    assert!(kdf["wrap"]["hash"].is_null() && kdf["signin"]["hash"].is_string());
    assert_eq!(json["wraps"]["root"]["master"]["alg"], "xchacha20poly1305");
    assert_eq!(json["records"]["github/token"]["alg"], "xchacha20poly1305");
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
    // The master key's seal can't tell an edit from a wrong password.
    let (_home, vault) = self::vault();
    vault.create("pw").unwrap();
    edit(&vault, |json| {
        let master = &mut json["wraps"]["root"]["master"];
        master["data"] = flip(&master["data"]);
    });
    let error = vault.unlock(ROOT, "pw").err().unwrap();
    assert!(matches!(kind(&error), Some(VaultError::WrongPassword)));
    // No key derivation, or no file to speak of.
    let (_home, vault) = self::vault();
    vault.create("pw").unwrap();
    edit(&vault, |json| {
        json["wraps"]["root"]["kdf"]
            .as_object_mut()
            .unwrap()
            .remove("wrap");
    });
    let error = vault.unlock(ROOT, "pw").err().unwrap();
    assert!(matches!(kind(&error), Some(VaultError::Tampered(_))));
    fs::write(vault.path(), "not json").unwrap();
    let error = vault.unlock(ROOT, "pw").err().unwrap();
    assert!(matches!(kind(&error), Some(VaultError::Tampered(_))));
    // Another version is named, not misread.
    let (_home, vault) = self::vault();
    vault.create("pw").unwrap();
    edit(&vault, |json| json["version"] = 1.into());
    let error = vault.unlock(ROOT, "pw").err().unwrap();
    assert!(error.to_string().contains("has version 1"), "{error}");
}

#[test]
fn an_unknown_algorithm_is_refused_by_name() {
    for (path, field) in [("master", "alg"), ("kdf", "alg")] {
        let (_home, vault) = vault();
        vault.create("pw").unwrap();
        edit(&vault, |json| {
            let wrap = &mut json["wraps"]["root"];
            let entry = if path == "master" {
                &mut wrap["master"]
            } else {
                &mut wrap["kdf"]["wrap"]
            };
            entry[field] = "quantum-rot13".into();
        });
        let error = vault.unlock(ROOT, "pw").err().unwrap();
        assert!(
            matches!(kind(&error), Some(VaultError::Unsupported(alg)) if alg == "quantum-rot13"),
            "{path}: {error}"
        );
    }
    let (_home, vault) = vault();
    let key = vault.create("pw").unwrap();
    vault.set(&key, "a", b"value-of-a-123").unwrap();
    edit(&vault, |json| {
        json["records"]["a"]["alg"] = "quantum-rot13".into()
    });
    let error = vault.get(&key, "a").err().unwrap();
    assert!(matches!(kind(&error), Some(VaultError::Unsupported(_))));
}

#[test]
fn a_seal_relabelled_with_another_known_algorithm_is_refused() {
    // The id is bound into the associated data, so a seal can't be passed
    // off as another suite's, even one this omar reads.
    let (_home, vault) = vault();
    let key = vault.create("pw").unwrap();
    vault.set(&key, "a", b"value-of-a-123").unwrap();
    let store = vault.load().unwrap();
    let id = store.id.0.clone();
    let relabelled = |name: &str| {
        let mut sealed = seal(
            OLD_SEAL,
            &key.bytes,
            &record_aad(&id, name, SEAL),
            b"value-of-a-123",
        );
        sealed.alg = OLD_SEAL.into();
        serde_json::to_value(sealed).unwrap()
    };
    let forged = relabelled("a");
    edit(&vault, |json| json["records"]["a"] = forged);
    let error = vault.get(&key, "a").err().unwrap();
    assert!(matches!(kind(&error), Some(VaultError::Tampered(_))));
}

#[test]
fn unlock_moves_an_older_suite_onto_the_current_one_in_one_write() {
    // A vault as an older omar would have left it: the test-only older seal
    // on the master key and records, and cheaper Argon2id costs.
    let (_home, vault) = vault();
    let key = vault.create("pw").unwrap();
    vault.set(&key, "a", b"value-of-a-123").unwrap();
    vault.set(&key, "b", b"value-of-b-456").unwrap();
    {
        let _lock = Lock::acquire(vault.path()).unwrap();
        let mut store = vault.load().unwrap();
        let id = store.id.0.clone();
        for (name, sealed) in store.records.iter_mut() {
            let value = open(&key.bytes, &record_aad(&id, name, SEAL), sealed)
                .unwrap()
                .unwrap();
            *sealed = seal(
                OLD_SEAL,
                &key.bytes,
                &record_aad(&id, name, OLD_SEAL),
                &value,
            );
        }
        let wrap = store.wraps.get_mut(ROOT).unwrap();
        let mut kdf = new_kdf();
        kdf.m = 32;
        let wrapping = derive(&kdf, "pw").unwrap();
        wrap.master = seal(
            OLD_SEAL,
            wrapping.as_slice(),
            &master_aad(&id, ROOT, &kdf, OLD_SEAL),
            &key.bytes,
        );
        wrap.kdf.insert("wrap".into(), kdf);
        vault.write(&store).unwrap();
    }
    assert!(!vault.load().unwrap().is_current());
    // Read as it is, then brought onto the current suite by the unlock.
    assert_eq!(
        vault.get(&key, "a").unwrap().unwrap().as_slice(),
        b"value-of-a-123"
    );
    let unlocked = vault.unlock(ROOT, "pw").unwrap();
    let store = vault.load().unwrap();
    assert!(store.is_current());
    assert_eq!(store.wraps[ROOT].kdf["wrap"].m, ARGON2.0);
    assert!(store.records.values().all(|sealed| sealed.alg == SEAL));
    // Same master key: every holder of it keeps working.
    assert_eq!(*unlocked.bytes, *key.bytes);
    assert_eq!(
        vault.get(&key, "b").unwrap().unwrap().as_slice(),
        b"value-of-b-456"
    );
    vault.unlock(ROOT, "pw").unwrap();
    assert!(vault.unlock(ROOT, "wrong").is_err());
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
fn changing_the_password_rotates_the_master_key_and_keeps_every_secret() {
    let (_home, vault) = vault();
    let key = vault.create("old").unwrap();
    vault.set(&key, "k", b"kept-value").unwrap();
    vault
        .update(&key, &login_record(ROOT), |_| {
            Ok(Some(Zeroizing::new(b"{\"logins\":{}}".to_vec())))
        })
        .unwrap();
    let before = vault.load().unwrap();
    let error = vault.change_password(ROOT, "bad", "new").err().unwrap();
    assert!(matches!(kind(&error), Some(VaultError::WrongPassword)));
    vault.change_password(ROOT, "old", "new").unwrap();
    assert!(vault.unlock(ROOT, "old").is_err());
    let fresh = vault.unlock(ROOT, "new").unwrap();
    assert_eq!(
        vault.get(&fresh, "k").unwrap().unwrap().as_slice(),
        b"kept-value"
    );
    // A new master key: the old one opens nothing in the new file, and a
    // process holding it is locked.
    assert_ne!(*fresh.bytes, *key.bytes);
    let after = vault.load().unwrap();
    assert_eq!(after.id.0, before.id.0);
    assert_ne!(after.key.0, before.key.0);
    for (name, sealed) in &after.records {
        let aad = record_aad(&after.id.0, name, &sealed.alg);
        assert!(open(&key.bytes, &aad, sealed).unwrap().is_none());
    }
    for error in [
        vault.set(&key, "k2", b"refused").err().unwrap(),
        vault.get(&key, "k").err().unwrap(),
    ] {
        assert!(matches!(kind(&error), Some(VaultError::Locked)));
    }
    // Both salts are new, and the browser logins are gone.
    for purpose in ["wrap", "signin"] {
        assert_ne!(
            after.wraps[ROOT].kdf[purpose].salt.0,
            before.wraps[ROOT].kdf[purpose].salt.0
        );
    }
    assert!(!after.records.contains_key(&login_record(ROOT)));
    // Re-sealing is not a change of value: the date shown stays.
    assert_eq!(after.records["k"].changed, before.records["k"].changed);
    assert!(after.records["k"].changed.is_some());
    assert!(vault.check_signin(ROOT, "new").unwrap());
    assert!(!vault.check_signin(ROOT, "old").unwrap());
}

#[test]
fn a_holder_with_a_key_from_before_a_new_password_is_locked_again() {
    let (_home, vault) = vault();
    vault.create("old").unwrap();
    let holder = Holder::new(Vault::at(vault.path().parent().unwrap()));
    holder.unlock("old").unwrap();
    holder.set("x", b"value-x-123").unwrap();
    vault.change_password(ROOT, "old", "new").unwrap();
    assert!(holder.is_unlocked());
    let error = holder.list().err().unwrap();
    assert!(matches!(kind(&error), Some(VaultError::Locked)));
    assert!(!holder.is_unlocked());
    holder.unlock("new").unwrap();
    assert_eq!(holder.list().unwrap().len(), 1);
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

#[test]
fn each_locked_buffer_has_pages_of_its_own() {
    // SAFETY: sysconf takes a plain integer.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
    let (_home, vault) = vault();
    let one = vault.create("pw").unwrap();
    let two = vault.unlock(ROOT, "pw").unwrap();
    for key in [&one, &two] {
        assert_eq!(key.bytes.as_ptr() as usize % page, 0);
        assert_eq!(key.bytes.layout.size(), page);
    }
    // Different pages: munlock of one never unlocks the other.
    assert_ne!(one.bytes.as_ptr(), two.bytes.as_ptr());
    assert_eq!(*one.bytes, *two.bytes);
    let private = Locked::new(page + 1);
    assert_eq!(private.layout.size(), 2 * page);
    assert_eq!(private.len(), page + 1);
    assert!(private.iter().all(|&b| b == 0));
}

#[test]
fn a_failed_argon2_derivation_is_an_error_not_a_panic() {
    let kdf = Kdf {
        salt: Bytes(vec![0; 4]), // under Argon2's 8-byte minimum
        ..new_kdf()
    };
    let error = derive(&kdf, "pw").err().unwrap();
    assert!(format!("{error:#}").contains("cannot derive"), "{error:#}");
    derive(&new_kdf(), "pw").unwrap();
}

#[test]
fn set_many_writes_all_or_nothing() {
    let (_home, vault) = vault();
    let key = vault.create("pw").unwrap();
    vault
        .set_many(&key, &[("a", b"value-a-1"), ("b", b"value-b-1")])
        .unwrap();
    assert_eq!(vault.list(&key).unwrap().len(), 2);
    let before = fs::read(vault.path()).unwrap();
    let too_big = vec![b'x'; MAX_VALUE + 1];
    for second in [
        ("bad name", &b"new-b"[..]),
        ("b", b""),
        ("b", too_big.as_slice()),
    ] {
        assert!(vault.set_many(&key, &[("a", b"new-a"), second]).is_err());
        assert_eq!(fs::read(vault.path()).unwrap(), before);
    }
    assert_eq!(
        vault.get(&key, "a").unwrap().unwrap().as_slice(),
        b"value-a-1"
    );
}

#[test]
fn a_write_never_makes_a_vault_load_would_refuse() {
    let (_home, vault) = vault();
    let key = vault.create("pw").unwrap();
    let size = || fs::metadata(vault.path()).unwrap().len();
    let b64 = |len: u64| len.div_ceil(3) * 4;
    vault.set(&key, "a", b"12345678").unwrap();
    // A record's share of the file: fixed overhead + name + base64(value + tag).
    let start = size();
    vault.set(&key, "probe", b"1").unwrap();
    let overhead = size() - start - 5 - b64(17);
    assert!(vault.remove("probe").unwrap());
    assert_eq!(size(), start);
    // Fill to within one record of MAX_FILE, in one write.
    let filler = vec![b'f'; 48_000];
    let per_filler = overhead + 5 + b64(48_000 + 16);
    let low = overhead + 1 + b64(17);
    let count = (MAX_FILE - start - low) / per_filler;
    let names: Vec<String> = (0..count).map(|i| format!("f/{i:03}")).collect();
    let records: Vec<(&str, &[u8])> = names
        .iter()
        .map(|name| (name.as_str(), filler.as_slice()))
        .collect();
    vault.set_many(&key, &records).unwrap();
    // One last record that makes the file exactly MAX_FILE bytes.
    let rest = MAX_FILE - size();
    let encoded = ((rest - overhead - 1) / 4 * 4).min((MAX_VALUE as u64 + 16) / 3 * 4);
    let value = vec![b'v'; (encoded / 4 * 3 - 16) as usize];
    let name_len = (rest - overhead - encoded) as usize;
    assert!((1..=128).contains(&name_len), "{name_len}");
    vault.set(&key, &"n".repeat(name_len), &value).unwrap();
    assert_eq!(size(), MAX_FILE);
    assert_eq!(vault.list(&key).unwrap().len(), count as usize + 2);
    // One byte more is refused, and nothing changes.
    assert!(vault.remove(&"n".repeat(name_len)).unwrap());
    let before = fs::read(vault.path()).unwrap();
    let error = vault
        .set(&key, &"n".repeat(name_len + 1), &value)
        .err()
        .unwrap();
    assert!(error.to_string().contains("nothing was changed"), "{error}");
    assert_eq!(fs::read(vault.path()).unwrap(), before);
    vault.list(&key).unwrap();
}

#[test]
fn last4_never_carries_control_characters() {
    let (_home, vault) = vault();
    let key = vault.create("pw").unwrap();
    vault.set(&key, "a-esc", b"sk_live_abc\x1b[2J").unwrap();
    vault
        .set(&key, "b-bidi", "sk_live_abc\u{202e}xyz".as_bytes())
        .unwrap();
    vault
        .set(&key, "c-bell", b"sk_live_abc\x07\x07\r\n")
        .unwrap();
    vault
        .set(&key, "d-plain", "sk_live_é9f3a".as_bytes())
        .unwrap();
    let entries = vault.list(&key).unwrap();
    let hints: Vec<_> = entries.iter().map(|e| e.last4.clone().unwrap()).collect();
    assert_eq!(
        hints,
        [
            "\u{fffd}[2J",
            "\u{fffd}xyz",
            "\u{fffd}\u{fffd}\u{fffd}\u{fffd}",
            "9f3a"
        ]
    );
    let json = serde_json::to_string(&entries).unwrap();
    for bad in ["\x1b", "\\u001b", "\u{202e}", "\x07", "\\u0007"] {
        assert!(!json.contains(bad), "{json}");
    }
}

#[test]
fn an_edited_file_cannot_make_argon2_cost_without_bound() {
    for (field, cost) in [("m", u32::MAX), ("t", 1_000_000), ("p", 64)] {
        let (_home, vault) = vault();
        vault.create("pw").unwrap();
        edit(&vault, |json| {
            json["wraps"]["root"]["kdf"]["wrap"][field] = cost.into();
        });
        let started = std::time::Instant::now();
        let error = vault.unlock(ROOT, "pw").err().unwrap();
        assert!(
            matches!(kind(&error), Some(VaultError::Tampered(_))),
            "{field}: {error}"
        );
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }
}

#[test]
fn many_secrets_are_read_from_one_snapshot_and_removed_in_one_write() {
    let (_home, vault) = vault();
    let key = vault.create("pw").unwrap();
    vault
        .set_many(
            &key,
            &[
                ("a", b"value-a-1"),
                ("b", b"value-b-1"),
                ("c", b"value-c-1"),
            ],
        )
        .unwrap();
    let values = vault.get_many(&key, &["b", "missing", "a"]).unwrap();
    assert_eq!(
        values[0].as_deref().map(Vec::as_slice),
        Some(&b"value-b-1"[..])
    );
    assert!(values[1].is_none());
    assert_eq!(
        values[2].as_deref().map(Vec::as_slice),
        Some(&b"value-a-1"[..])
    );
    assert_eq!(vault.remove_many(&["a", "b", "missing"]).unwrap(), 2);
    let names: Vec<_> = vault
        .list(&key)
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, ["c"]);
}
