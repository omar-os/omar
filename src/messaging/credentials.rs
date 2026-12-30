//! Local messaging credentials. Secrets never enter workflow config or logs.
//! Slack's tokens are in the vault; Discord's are still a private file.
use crate::vault::{MasterKey, Vault};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::Mutex;
use zeroize::Zeroizing;

/// Slack's tokens, wiped on drop; moved, never cloned.
pub struct Credentials {
    bot_token: Zeroizing<String>,
    app_token: Zeroizing<String>,
}

impl Credentials {
    fn validate(&self) -> Result<()> {
        for (token, prefix) in [(&self.bot_token, "xoxb-"), (&self.app_token, "xapp-")] {
            ensure!(token.starts_with(prefix) && token.len() > prefix.len() && token.len() <= 4096
                && token.is_ascii() && !token.bytes().any(|b| b.is_ascii_whitespace() || b.is_ascii_control()),
                "Invalid Slack token format; run `omar messaging slack login` to configure both tokens");
        }
        Ok(())
    }
    pub fn into_tokens(self) -> (Zeroizing<String>, Zeroizing<String>) {
        (self.bot_token, self.app_token)
    }
}

/// Slack's two tokens, as vault records: `omar secret ls` lists them too.
const BOT: &str = "slack/bot_token";
const APP: &str = "slack/app_token";

const SETUP: &str =
    "Configure Slack once with `omar messaging slack login`, or set SLACK_BOT_TOKEN and SLACK_APP_TOKEN";

type Token = Zeroizing<String>;

fn text(name: &str, value: Option<Zeroizing<Vec<u8>>>) -> Result<Option<Token>> {
    value
        .map(|mut value| {
            String::from_utf8(std::mem::take(&mut *value))
                .map(Zeroizing::new)
                .map_err(|error| {
                    drop(Zeroizing::new(error.into_bytes()));
                    anyhow::anyhow!("{name} is not text")
                })
        })
        .transpose()
}
/// Both tokens in one vault write: never one without the other.
fn save(vault: &Vault, key: &MasterKey, credentials: &Credentials) -> Result<()> {
    credentials.validate()?;
    vault.set_many(
        key,
        &[
            (BOT, credentials.bot_token.as_bytes()),
            (APP, credentials.app_token.as_bytes()),
        ],
    )
}
/// The saved tokens, from one reading of the vault; either may be missing.
fn read(vault: &Vault, key: &MasterKey) -> Result<(Option<Token>, Option<Token>)> {
    let mut values = vault.get_many(key, &[BOT, APP])?.into_iter();
    Ok((
        text(BOT, values.next().flatten())?,
        text(APP, values.next().flatten())?,
    ))
}
/// Each token from the environment, else saved: a saved token is needed only
/// where the environment has none.
fn resolve(
    saved: impl FnOnce() -> Result<(Option<Token>, Option<Token>)>,
    bot: Option<Token>,
    app: Option<Token>,
) -> Result<Credentials> {
    let (saved_bot, saved_app) = if bot.is_none() || app.is_none() {
        saved().context(SETUP)?
    } else {
        (None, None)
    };
    let credentials = Credentials {
        bot_token: bot.or(saved_bot).context(SETUP)?,
        app_token: app.or(saved_app).context(SETUP)?,
    };
    credentials.validate()?;
    Ok(credentials)
}

/// This process's key to the vault: derived from root's password, typed once
/// per process (a connector reads the tokens more than once), never handed
/// over by another process. `store`: with no password yet, ask for one,
/// which makes the vault.
fn with_vault<T>(
    store: bool,
    use_vault: impl FnOnce(&Vault, &MasterKey) -> Result<T>,
) -> Result<T> {
    static KEY: Mutex<Option<MasterKey>> = Mutex::new(None);
    let vault = Vault::at(&crate::sessions::home_root());
    let mut key = KEY.lock().unwrap();
    if key.is_none() {
        ensure!(store || vault.exists(), crate::vault::VaultError::Missing);
        ensure!(
            std::io::stdin().is_terminal(),
            "Slack's tokens are in the vault, which needs its password: run this in a terminal, or set SLACK_BOT_TOKEN and SLACK_APP_TOKEN"
        );
        crate::vault::harden_process();
        let password = match crate::vault::cli::create_if_missing()? {
            Some(password) => password,
            None => crate::vault::cli::read_password(&format!(
                "Password for {} (opens the vault): ",
                crate::login::user()
            ))?,
        };
        *key = Some(vault.unlock(crate::vault::ROOT, &password)?);
    }
    use_vault(&vault, key.as_ref().unwrap())
}

pub fn load() -> Result<Credentials> {
    resolve(
        || with_vault(false, read),
        std::env::var("SLACK_BOT_TOKEN").ok().map(Zeroizing::new),
        std::env::var("SLACK_APP_TOKEN").ok().map(Zeroizing::new),
    )
}

pub fn login() -> Result<()> {
    eprintln!(
        "Save Slack tokens in the OMAR vault (hidden input; encrypted under the sign-in password)."
    );
    with_vault(true, |vault, key| {
        let credentials = Credentials {
            bot_token: Zeroizing::new(rpassword::prompt_password("Slack bot token (xoxb-): ")?),
            app_token: Zeroizing::new(rpassword::prompt_password("Slack app token (xapp-): ")?),
        };
        save(vault, key, &credentials)
    })?;
    println!("Saved Slack credentials in the vault as {BOT} and {APP}. Slack validates them when the connector starts.");
    println!("Environment variables override saved tokens. Run `omar messaging slack logout` to remove the saved copy.");
    Ok(())
}

fn remove(vault: &Vault) -> Result<()> {
    vault.remove_many(&[BOT, APP])?;
    Ok(())
}
pub fn logout() -> Result<()> {
    remove(&Vault::at(&crate::sessions::home_root()))?;
    println!("Removed saved Slack credentials. Exported environment tokens and running connectors are unchanged; Slack tokens are not revoked.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    fn z(text: &str) -> Zeroizing<String> {
        Zeroizing::new(text.into())
    }
    fn tokens() -> Credentials {
        Credentials {
            bot_token: z("xoxb-test-bot"),
            app_token: z("xapp-test-app"),
        }
    }
    fn saved_bot(vault: &Vault, key: &MasterKey) -> Token {
        resolve(|| read(vault, key), None, None)
            .unwrap()
            .into_tokens()
            .0
    }
    fn vault() -> (tempfile::TempDir, Vault, MasterKey) {
        let home = tempfile::tempdir().unwrap();
        let vault = Vault::at(home.path());
        let key = vault.create("pw").unwrap();
        (home, vault, key)
    }

    #[test]
    fn saved_credentials_roundtrip_and_rotation_are_sealed_in_the_vault() {
        let (_home, vault, key) = vault();
        save(&vault, &key, &tokens()).unwrap();
        assert_eq!(*saved_bot(&vault, &key), "xoxb-test-bot");
        assert!(!std::fs::read_to_string(vault.path())
            .unwrap()
            .contains("xoxb-test-bot"));
        let rotated = Credentials {
            bot_token: z("xoxb-rotated"),
            ..tokens()
        };
        save(&vault, &key, &rotated).unwrap();
        assert_eq!(*saved_bot(&vault, &key), "xoxb-rotated");
        let names: Vec<_> = vault
            .list(&key)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, [APP, BOT]);
    }
    #[test]
    fn environment_overrides_saved_tokens_individually_and_as_pair() {
        let (_home, vault, key) = vault();
        let pair = resolve(
            || panic!("the vault is not needed when both are set"),
            Some(z("xoxb-environment")),
            Some(z("xapp-environment")),
        )
        .unwrap();
        assert_eq!(*pair.app_token, "xapp-environment");
        save(&vault, &key, &tokens()).unwrap();
        assert_eq!(
            *resolve(|| read(&vault, &key), Some(z("xoxb-override")), None)
                .unwrap()
                .app_token,
            "xapp-test-app"
        );
        assert_eq!(
            *resolve(|| read(&vault, &key), None, Some(z("xapp-override")))
                .unwrap()
                .bot_token,
            "xoxb-test-bot"
        );
        assert!(resolve(|| read(&vault, &key), Some(z("")), None).is_err());
    }
    #[test]
    fn an_environment_token_fills_in_for_a_missing_saved_one() {
        let (_home, vault, key) = vault();
        vault.set(&key, APP, b"xapp-only-saved").unwrap();
        let pair = resolve(|| read(&vault, &key), Some(z("xoxb-environment")), None).unwrap();
        assert_eq!(*pair.bot_token, "xoxb-environment");
        assert_eq!(*pair.app_token, "xapp-only-saved");
        assert!(resolve(|| read(&vault, &key), None, Some(z("xapp-environment"))).is_err());
    }
    #[test]
    fn missing_credentials_explain_one_time_setup() {
        let (_home, vault, key) = vault();
        assert!(format!(
            "{:#}",
            resolve(|| read(&vault, &key), None, None).err().unwrap()
        )
        .contains("slack login"));
    }
    #[test]
    fn invalid_or_multiline_tokens_are_not_saved_or_echoed_in_errors() {
        let (_home, vault, key) = vault();
        for token in [
            "private-invalid",
            "xoxb-",
            "xoxb-contains secret",
            "xoxb-line\nbreak",
        ] {
            let credentials = Credentials {
                bot_token: z(token),
                ..tokens()
            };
            let error = save(&vault, &key, &credentials).unwrap_err();
            assert!(!error.to_string().contains(token));
            assert!(vault.list(&key).unwrap().is_empty());
        }
    }
    #[test]
    fn logout_is_idempotent_and_keeps_other_secrets() {
        let (_home, vault, key) = vault();
        remove(&vault).unwrap();
        save(&vault, &key, &tokens()).unwrap();
        vault.set(&key, "other", b"other-value").unwrap();
        remove(&vault).unwrap();
        remove(&vault).unwrap();
        let names: Vec<_> = vault
            .list(&key)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["other"]);
    }
}

#[derive(Serialize, Deserialize)]
struct DiscordCredentials {
    token: String,
}
fn discord_path() -> Result<PathBuf> {
    Ok(dirs::config_dir()
        .context("Cannot locate user configuration directory")?
        .join("omar/credentials/discord.json"))
}
fn validate_discord(token: &str) -> Result<()> {
    ensure!(
        !token.is_empty()
            && token.len() <= 4096
            && token.is_ascii()
            && !token
                .bytes()
                .any(|b| b.is_ascii_whitespace() || b.is_ascii_control()),
        "Invalid Discord token format; run `omar messaging discord login`"
    );
    Ok(())
}
pub(super) fn discord_load() -> Result<String> {
    let token = match std::env::var("DISCORD_BOT_TOKEN") {
        Ok(token) => token,
        Err(std::env::VarError::NotPresent) => {
            let saved: DiscordCredentials = super::credential_store::read(&discord_path()?)
                .context(
                "Configure Discord with `omar messaging discord login`, or set DISCORD_BOT_TOKEN",
            )?;
            saved.token
        }
        Err(_) => anyhow::bail!("Invalid DISCORD_BOT_TOKEN"),
    };
    validate_discord(&token)?;
    Ok(token)
}
pub(super) fn discord_login() -> Result<()> {
    eprintln!("Save Discord bot token locally (hidden input; protected by Unix file permissions).");
    let token = rpassword::prompt_password("Discord bot token: ")?;
    validate_discord(&token)?;
    super::credential_store::save(&discord_path()?, &DiscordCredentials { token })?;
    println!("Saved Discord credentials. Discord validates the token at connector startup. DISCORD_BOT_TOKEN overrides the saved token.");
    Ok(())
}
pub(super) fn discord_logout() -> Result<()> {
    super::credential_store::remove(&discord_path()?)?;
    println!("Removed saved Discord credentials. Environment tokens and running connectors are unchanged; the token is not revoked.");
    Ok(())
}

#[cfg(test)]
mod discord_tests {
    use super::*;
    #[test]
    fn discord_store_is_private_and_does_not_overwrite_its_neighbours() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let other = dir.path().join("credentials/other.json");
        let discord = dir.path().join("credentials/discord.json");
        super::super::credential_store::save(&other, &serde_json::json!({"k": "v"})).unwrap();
        let original = std::fs::read(&other).unwrap();
        super::super::credential_store::save(
            &discord,
            &DiscordCredentials {
                token: "fixture-discord-token".into(),
            },
        )
        .unwrap();
        let saved: DiscordCredentials = super::super::credential_store::read(&discord).unwrap();
        assert_eq!(saved.token, "fixture-discord-token");
        assert_eq!(
            std::fs::metadata(&discord).unwrap().permissions().mode() & 0o777,
            0o600
        );
        super::super::credential_store::remove(&discord).unwrap();
        assert_eq!(std::fs::read(&other).unwrap(), original);
        for token in ["", "private token", "private\nsecret"] {
            let error = validate_discord(token).unwrap_err();
            if !token.is_empty() {
                assert!(!error.to_string().contains(token));
            }
        }
    }
}

pub(super) fn ensure(platform: &str) -> Result<()> {
    let result = if platform == "slack" {
        load().map(|_| ())
    } else {
        discord_load().map(|_| ())
    };
    match result {
        Ok(()) => Ok(()),
        Err(error) if !std::io::stdin().is_terminal() => Err(error),
        // A wrong password or missing vault is not missing tokens.
        Err(error) if error.downcast_ref::<crate::vault::VaultError>().is_some() => Err(error),
        Err(_) => {
            if platform == "slack" {
                login()?;
                load().map(|_| ())
            } else {
                discord_login()?;
                discord_load().map(|_| ())
            }
        }
    }
}
