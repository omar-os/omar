//! An administrator's policy for the daemons on a machine:
//! `/etc/omar/managed.toml`, or the file `OMAR_MANAGED_CONFIG` names. No file,
//! no policy. Not a boundary against this Unix user, who can run any omar;
//! separate Unix users keep users apart.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::Deserialize;

const DEFAULT_PATH: &str = "/etc/omar/managed.toml";
/// Said wherever an upgrade is refused under `self_upgrade = false`.
pub const UPGRADE_REFUSAL: &str = "upgrades on this server are managed by its administrator";

/// Unknown keys are refused rather than ignored, so a misspelt
/// `require_password` fails closed.
#[derive(Clone, Debug, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Managed {
    /// The daemon starts only once root has a password, and then always asks
    /// for a sign-in (or this user's local token), even if the vault goes.
    pub require_password: bool,
    /// `omar upgrade` and Mission Control's upgrade may run.
    pub self_upgrade: bool,
    /// Shown to every browser as a banner, before and after sign-in.
    pub notice: Option<String>,
    /// Read from a file, rather than the no-file default.
    #[serde(skip)]
    pub from_file: bool,
}

impl Default for Managed {
    fn default() -> Self {
        Self {
            require_password: false,
            self_upgrade: true,
            notice: None,
            from_file: false,
        }
    }
}

impl Managed {
    pub fn load() -> Result<Self> {
        let path = std::env::var_os("OMAR_MANAGED_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_PATH));
        Self::load_from(&path)
    }

    fn load_from(path: &Path) -> Result<Self> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => text,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self::default())
            }
            Err(error) => {
                return Err(error).with_context(|| format!("cannot read {}", path.display()))
            }
        };
        let mut managed: Self =
            toml::from_str(&text).with_context(|| format!("invalid {}", path.display()))?;
        managed.notice = managed
            .notice
            .map(|notice| notice.trim().to_string())
            .filter(|notice| !notice.is_empty());
        managed.from_file = true;
        Ok(managed)
    }

    /// Why a daemon of the home at `home` may not start, if it may not.
    pub fn check_start(&self, home: &Path) -> Result<()> {
        anyhow::ensure!(
            !self.require_password || crate::vault::Vault::at(home).exists(),
            "this server requires a password before OMAR starts: set root's password first with omar passwd"
        );
        Ok(())
    }

    pub fn check_upgrade(&self) -> Result<()> {
        anyhow::ensure!(self.self_upgrade, "{UPGRADE_REFUSAL}");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("omar-managed-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn no_file_is_no_policy() {
        let managed = Managed::load_from(&scratch().join("managed.toml")).unwrap();
        assert!(!managed.require_password && managed.self_upgrade && managed.notice.is_none());
        assert!(!managed.from_file);
        managed.check_start(&scratch()).unwrap();
        managed.check_upgrade().unwrap();
    }

    #[test]
    fn each_key_is_read_and_a_misspelt_one_is_refused() {
        let dir = scratch();
        let path = dir.join("managed.toml");
        std::fs::write(
            &path,
            "require_password = true\nself_upgrade = false\nnotice = \"  Admins can read chats. \"\n",
        )
        .unwrap();
        let managed = Managed::load_from(&path).unwrap();
        assert!(managed.from_file);
        assert_eq!(managed.notice.as_deref(), Some("Admins can read chats."));
        let error = managed.check_upgrade().unwrap_err().to_string();
        assert_eq!(error, UPGRADE_REFUSAL);
        let error = managed.check_start(&dir).unwrap_err().to_string();
        assert!(error.contains("omar passwd"), "{error}");
        std::fs::write(&path, "require_pasword = true\n").unwrap();
        let error = format!("{:#}", Managed::load_from(&path).unwrap_err());
        assert!(error.contains("require_pasword"), "{error}");
    }

    #[test]
    fn a_password_lets_a_daemon_start() {
        let home = scratch();
        crate::vault::Vault::at(&home)
            .create("correct horse")
            .unwrap();
        let managed = Managed {
            require_password: true,
            ..Managed::default()
        };
        managed.check_start(&home).unwrap();
    }
}
