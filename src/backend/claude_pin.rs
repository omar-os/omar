//! An opt-in, exact Claude Code release owned by OMAR, independent of the
//! vendor's moving launcher. Runtime configs snapshot the selection at `up`.
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, ensure, Context, Result};
use sha2::{Digest, Sha256};

use crate::manager::shell_single_quote;

pub fn parse_version(value: &str) -> Result<String, String> {
    let parts: Vec<_> = value.split('.').collect();
    if parts.len() != 3
        || parts
            .iter()
            .any(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return Err(
            "use an exact Claude Code release such as 2.1.346, not latest/stable or a path".into(),
        );
    }
    Ok(value.to_owned())
}

/// Read just the pin, without Config's backend auto-detection/status probes.
/// A runtime's saved config takes precedence over the deployment environment.
pub fn selected() -> Result<Option<String>> {
    let path = std::env::var_os("OMAR_BACKEND_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::sessions::state_root().join("config.toml"));
    let saved = match fs::read_to_string(&path) {
        Ok(text) => {
            let config: toml::Value = toml::from_str(&text)
                .with_context(|| format!("reading backend selection in {}", path.display()))?;
            config
                .get("agent")
                .and_then(|a| a.get("claude_version"))
                .map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .context("agent.claude_version must be a string")
                })
                .transpose()?
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => return Err(error).with_context(|| format!("reading {}", path.display())),
    };
    saved
        .or_else(|| std::env::var("OMAR_CLAUDE_VERSION").ok())
        .map(|v| parse_version(&v).map_err(anyhow::Error::msg))
        .transpose()
}

fn directory(version: &str) -> PathBuf {
    crate::sessions::home_root()
        .join("backends/claude")
        .join(version)
}

pub fn launcher(version: &str) -> PathBuf {
    directory(version).join("bin/claude")
}

fn exact(path: &Path, version: &str) -> Result<()> {
    let mut command = Command::new(path);
    command
        .arg("--version")
        .env("DISABLE_AUTOUPDATER", "1")
        .env("DISABLE_UPDATES", "1");
    let actual = super::connection::run_command(
        command,
        std::time::Instant::now() + crate::backend_probe::BACKEND_VERSION_PROBE_TIMEOUT,
    )
    .filter(|output| output.success)
    .and_then(|output| {
        output
            .stdout
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())
            .map(|line| super::version::release(line).unwrap_or(line).to_owned())
    });
    ensure!(actual.as_deref() == Some(version),
        "selected Claude Code {version} is missing or reports a different version ({actual:?}); run `omar connect claude --version {version} --install-only` before starting this runtime");
    Ok(())
}

/// Replace only the executable, retaining literal assignments, wrappers,
/// quoting and every argument. Never fall back to the shared PATH launcher.
pub fn command(command: &str) -> Result<String> {
    let Some(version) = selected()? else {
        return Ok(command.into());
    };
    let path = launcher(&version);
    exact(&path, &version)?;
    replace_executable(command, &path)
}

fn replace_executable(command: &str, path: &Path) -> Result<String> {
    let (kind, end) =
        super::executable(command).context("cannot identify the pinned Claude executable")?;
    ensure!(
        kind == super::Kind::Claude,
        "cannot apply a Claude pin to another backend"
    );
    let mut offset = 0;
    let mut start = 0;
    while offset < end {
        start = offset + command[offset..].len() - command[offset..].trim_start().len();
        super::command_word(command, &mut offset)
            .context("cannot read the pinned Claude executable")?;
    }
    Ok(format!(
        "{}{}{}",
        &command[..start],
        shell_single_quote(&path.to_string_lossy()),
        &command[end..]
    ))
}

/// Publish only a fully installed selection. A failed install leaves the
/// previous config intact; live runtimes retain their own saved config.
pub fn save_selection(path: &Path, config: &crate::config::Config) -> Result<()> {
    let temp = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
    let cleanup = Temporary(temp.clone());
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&temp)?;
    file.write_all(toml::to_string_pretty(config)?.as_bytes())?;
    file.sync_all()?;
    fs::rename(&temp, path)?;
    drop(cleanup);
    Ok(())
}

struct Temporary(PathBuf);
impl Drop for Temporary {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

fn checksum(path: &Path) -> Result<String> {
    let mut file = fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut buffer = [0u8; 65536];
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn platform() -> Result<String> {
    let os = match std::env::consts::OS {
        "linux" => "linux",
        "macos" => "darwin",
        other => bail!("Claude version installation is unsupported on {other}"),
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "arm64",
        other => bail!("Claude version installation is unsupported on {other}"),
    };
    let suffix = if cfg!(target_env = "musl") {
        "-musl"
    } else {
        ""
    };
    Ok(format!("{os}-{arch}{suffix}"))
}

/// Install from Anthropic's versioned native release, checking its published
/// checksum. Nothing is written into ~/.local/bin or the vendor's versions.
/// The OMAR-owned launcher disables updates for every invocation, including
/// auth/status calls and commands with an `env -i` wrapper.
pub fn install(version: &str) -> Result<()> {
    parse_version(version).map_err(anyhow::Error::msg)?;
    let launch = launcher(version);
    if launch.exists() && exact(&launch, version).is_ok() {
        return Ok(());
    }
    let platform = platform()?;
    let base = format!("https://downloads.claude.ai/claude-code-releases/{version}");
    let manifest = Command::new("curl")
        .args([
            "-fsSL",
            "--proto",
            "=https",
            "--connect-timeout",
            "10",
            "--max-time",
            "30",
            &format!("{base}/manifest.json"),
        ])
        .output()
        .context("fetching Claude release manifest with curl")?;
    ensure!(
        manifest.status.success(),
        "could not fetch Claude Code {version}'s release manifest"
    );
    let manifest: serde_json::Value = serde_json::from_slice(&manifest.stdout)?;
    ensure!(
        manifest["version"] == version,
        "Claude release manifest has the wrong version"
    );
    let expected = manifest["platforms"][&platform]["checksum"]
        .as_str()
        .context("Claude release manifest has no checksum for this platform")?;
    let dir = directory(version);
    fs::create_dir_all(dir.join("bin"))?;
    let temp = dir.join(format!("download-{}", uuid::Uuid::new_v4()));
    let cleanup = Temporary(temp.clone());
    // Reuse a native vendor download only when it matches the release manifest.
    let cached = dirs::home_dir()
        .context("no home directory")?
        .join(".local/share/claude/versions")
        .join(version);
    if cached.is_file() && checksum(&cached)? == expected {
        fs::copy(cached, &temp)?;
    } else {
        let status = Command::new("curl")
            .args([
                "-fsSL",
                "--proto",
                "=https",
                "--connect-timeout",
                "10",
                "--max-time",
                "300",
                &format!("{base}/{platform}/claude"),
                "-o",
            ])
            .arg(&temp)
            .status()
            .context("downloading selected Claude release")?;
        ensure!(status.success(), "could not download Claude Code {version}");
    }
    ensure!(
        checksum(&temp)? == expected,
        "Claude Code {version} download checksum mismatch"
    );
    fs::set_permissions(&temp, fs::Permissions::from_mode(0o500))?;
    publish(version, &temp)?;
    drop(cleanup);
    println!(
        "Installed Claude Code {version} for OMAR at {}",
        launch.display()
    );
    Ok(())
}

fn publish(version: &str, downloaded: &Path) -> Result<()> {
    // A bad candidate must never replace a working retained executable.
    exact(downloaded, version)?;
    let dir = directory(version);
    fs::create_dir_all(dir.join("bin"))?;
    let binary = dir.join("claude");
    fs::rename(downloaded, &binary)?;
    let launch = launcher(version);
    let script = format!(
        "#!/bin/sh\nexport DISABLE_AUTOUPDATER=1 DISABLE_UPDATES=1\nexec {} \"$@\"\n",
        shell_single_quote(&binary.to_string_lossy())
    );
    let temp = dir.join(format!("launcher-{}", uuid::Uuid::new_v4()));
    let cleanup = Temporary(temp.clone());
    fs::write(&temp, script)?;
    fs::set_permissions(&temp, fs::Permissions::from_mode(0o500))?;
    fs::rename(&temp, &launch)?;
    drop(cleanup);
    exact(&launch, version)?;
    Ok(())
}

/// A sandbox is deployed as a pinned image, never downloaded into at run
/// time. Retain its native release only if the image actually contains the
/// host's selection; otherwise require a matching CLAUDE_VERSION build.
pub fn prepare_sandbox(version: &str) -> Result<()> {
    parse_version(version).map_err(anyhow::Error::msg)?;
    if exact(&launcher(version), version).is_err() {
        let native = dirs::home_dir()
            .context("no sandbox home")?
            .join(".local/share/claude/versions")
            .join(version);
        ensure!(native.is_file(),
            "sandbox image does not contain selected Claude Code {version}; rebuild the template with CLAUDE_VERSION={version}");
        let dir = directory(version);
        fs::create_dir_all(&dir)?;
        let temp = dir.join(format!("image-{}", uuid::Uuid::new_v4()));
        let cleanup = Temporary(temp.clone());
        fs::copy(native, &temp)?;
        fs::set_permissions(&temp, fs::Permissions::from_mode(0o500))?;
        publish(version, &temp)?;
        drop(cleanup);
    }
    let path = std::env::var_os("OMAR_BACKEND_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::sessions::state_root().join("config.toml"));
    let mut config = crate::config::Config::load(path.to_str())?;
    config.agent.claude_version = Some(version.to_owned());
    save_selection(&path, &config)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_requires_an_exact_release_not_a_channel_or_path() {
        for invalid in [
            "latest",
            "stable",
            "../2.1.346",
            "2.1",
            "2.1.346;exit",
            "2.1.346\n",
            "2.1.346-beta",
        ] {
            assert!(parse_version(invalid).is_err(), "{invalid:?}");
        }
        assert_eq!(parse_version("2.1.346").unwrap(), "2.1.346");
    }

    #[test]
    fn pin_replaces_only_the_executable_and_keeps_flags_and_wrappers() {
        let path = Path::new("/opt/omar releases/2.1.346/bin/claude");
        for (command, expected) in [
            (
                "claude --model 'haiku'",
                "'/opt/omar releases/2.1.346/bin/claude' --model 'haiku'",
            ),
            (
                "A=x env -i B=y '/usr/local/bin/claude' --settings 'a b.json'",
                "A=x env -i B=y '/opt/omar releases/2.1.346/bin/claude' --settings 'a b.json'",
            ),
            (
                "exec claude -p hi | tee out",
                "exec '/opt/omar releases/2.1.346/bin/claude' -p hi | tee out",
            ),
        ] {
            assert_eq!(replace_executable(command, path).unwrap(), expected);
        }
        assert!(replace_executable("echo claude", path).is_err());
    }

    #[test]
    fn missing_or_changed_selected_binary_never_falls_back_to_path() {
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("claude");
        assert!(exact(&cli, "2.1.346").is_err());
        fs::write(&cli, "#!/bin/sh\necho '2.1.353 (Claude Code)'\n").unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let error = exact(&cli, "2.1.346").unwrap_err().to_string();
        assert!(
            error.contains("2.1.353") && error.contains("--install-only"),
            "{error}"
        );
    }

    #[test]
    fn rejected_candidate_leaves_the_retained_release_usable() {
        let _lock = crate::test_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let previous_home = std::env::var_os("OMAR_HOME");
        std::env::set_var("OMAR_HOME", dir.path());
        let candidate = dir.path().join("candidate");
        fs::write(&candidate, "#!/bin/sh\necho '2.1.346 (Claude Code)'\n").unwrap();
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o500)).unwrap();
        publish("2.1.346", &candidate).unwrap();
        let retained = fs::read(directory("2.1.346").join("claude")).unwrap();
        fs::write(&candidate, "#!/bin/sh\necho '2.1.353 (Claude Code)'\n").unwrap();
        fs::set_permissions(&candidate, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(publish("2.1.346", &candidate).is_err());
        assert_eq!(
            fs::read(directory("2.1.346").join("claude")).unwrap(),
            retained
        );
        exact(&launcher("2.1.346"), "2.1.346").unwrap();
        match previous_home {
            Some(value) => std::env::set_var("OMAR_HOME", value),
            None => std::env::remove_var("OMAR_HOME"),
        }
    }

    #[test]
    fn both_assistant_and_protocol_workers_use_the_selected_release() {
        use super::super::{Backend, Launch};
        let _lock = crate::test_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let keys = [
            "OMAR_HOME",
            "OMAR_STATE_DIR",
            "OMAR_BACKEND_CONFIG",
            "OMAR_CLAUDE_VERSION",
            "OMAR_TUI_WORKFLOW_AGENTS",
        ];
        let saved: Vec<_> = keys.iter().map(std::env::var_os).collect();
        std::env::set_var("OMAR_HOME", dir.path());
        std::env::set_var("OMAR_BACKEND_CONFIG", dir.path().join("config.toml"));
        std::env::remove_var("OMAR_TUI_WORKFLOW_AGENTS");
        fs::write(
            dir.path().join("config.toml"),
            "[agent]\nclaude_version = '2.1.346'\n",
        )
        .unwrap();
        let cli = launcher("2.1.346");
        fs::create_dir_all(cli.parent().unwrap()).unwrap();
        fs::write(&cli, "#!/bin/sh\necho '2.1.346 (Claude Code)'\n").unwrap();
        fs::set_permissions(&cli, fs::Permissions::from_mode(0o700)).unwrap();
        let mut context = crate::manager::tests::test_mcp_context(dir.path());
        let prompt = dir.path().join("system.md");
        let backend = super::super::claude::Claude;
        let assistant = backend
            .ea_launch_command("claude --model haiku", &prompt, "test", &context)
            .unwrap();
        assert!(
            assistant.contains(&shell_single_quote(&cli.to_string_lossy())),
            "{assistant}"
        );
        assert!(assistant.contains("--model haiku"));
        context.topology = Some(crate::manager::TopologyMcpContext {
            team: "Probe".into(),
            agent: "probe.worker".into(),
            endpoint: "localhost:1".into(),
            token: "test".into(),
            attempt: None,
        });
        let worker = backend.launch_command(&Launch {
            base_command: "claude --dangerously-skip-permissions",
            prompt_file: &prompt,
            substitutions: &[],
            shell_expr: "test",
            context: &context,
        });
        let config = worker.rsplit_once("--config-file ").unwrap().1;
        let config = super::super::managed::unquote_single(config).unwrap();
        let config: crate::backend_runner::Config =
            serde_json::from_slice(&fs::read(config).unwrap()).unwrap();
        assert!(
            config
                .command
                .contains(&shell_single_quote(&cli.to_string_lossy())),
            "{}",
            config.command
        );
        assert_eq!(
            super::super::version::program(&backend),
            cli.to_string_lossy()
        );
        fs::write(&cli, "#!/bin/sh\necho '2.1.353 (Claude Code)'\n").unwrap();
        let status = super::super::connection::connection(&backend);
        assert!(matches!(status, super::super::Connection::Unknown { .. }));
        let reported = super::super::connection::describe(&backend, &status);
        assert_eq!(reported["selected_version"], "2.1.346");
        assert_eq!(reported["version"], "2.1.353");
        assert!(super::super::connection::check_sign_in(&backend).is_err());
        fs::write(
            dir.path().join("config.toml"),
            "[agent]\nclaude_version = 'latest'\n",
        )
        .unwrap();
        assert!(matches!(
            super::super::connection::connection(&backend),
            super::super::Connection::Unknown { .. }
        ));
        assert!(super::super::connection::check_sign_in(&backend).is_err());
        fs::write(
            dir.path().join("config.toml"),
            "[agent]\nclaude_version = '2.1.346'\n",
        )
        .unwrap();
        fs::remove_file(&cli).unwrap();
        let failed = backend
            .ea_launch_command("claude", &prompt, "test", &context)
            .unwrap();
        assert!(
            failed.contains("selected Claude Code 2.1.346 is missing"),
            "{failed}"
        );
        for (key, value) in keys.iter().zip(saved) {
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }

    #[test]
    fn sandbox_requires_the_selected_release_in_the_image() {
        let _lock = crate::test_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let keys = [
            "HOME",
            "OMAR_HOME",
            "OMAR_STATE_DIR",
            "OMAR_BACKEND_CONFIG",
            "OMAR_CLAUDE_VERSION",
        ];
        let saved: Vec<_> = keys.iter().map(std::env::var_os).collect();
        std::env::set_var("HOME", dir.path());
        std::env::set_var("OMAR_HOME", dir.path().join(".omar"));
        std::env::remove_var("OMAR_STATE_DIR");
        std::env::set_var("OMAR_BACKEND_CONFIG", dir.path().join(".omar/config.toml"));
        std::env::remove_var("OMAR_CLAUDE_VERSION");
        let error = prepare_sandbox("2.1.346").unwrap_err().to_string();
        assert!(error.contains("CLAUDE_VERSION=2.1.346"), "{error}");
        let native = dir.path().join(".local/share/claude/versions/2.1.346");
        fs::create_dir_all(native.parent().unwrap()).unwrap();
        fs::write(&native, "#!/bin/sh\n[ \"$DISABLE_UPDATES\" = 1 ] || exit 4\n[ \"$DISABLE_AUTOUPDATER\" = 1 ] || exit 5\necho '2.1.346 (Claude Code)'\n").unwrap();
        fs::set_permissions(&native, fs::Permissions::from_mode(0o700)).unwrap();
        prepare_sandbox("2.1.346").unwrap();
        fs::remove_file(native).unwrap();
        exact(&launcher("2.1.346"), "2.1.346").unwrap();
        assert_eq!(selected().unwrap().as_deref(), Some("2.1.346"));
        for (key, value) in keys.iter().zip(saved) {
            match value {
                Some(v) => std::env::set_var(key, v),
                None => std::env::remove_var(key),
            }
        }
    }

    #[test]
    fn runtime_selection_wins_over_a_newer_deployment_default() {
        let _lock = crate::test_env_lock();
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let before = std::env::var_os("OMAR_BACKEND_CONFIG");
        let version = std::env::var_os("OMAR_CLAUDE_VERSION");
        std::env::set_var("OMAR_BACKEND_CONFIG", &config);
        std::env::set_var("OMAR_CLAUDE_VERSION", "2.1.353");
        fs::write(&config, "[agent]\nclaude_version = '2.1.346'\n").unwrap();
        assert_eq!(selected().unwrap().as_deref(), Some("2.1.346"));
        fs::write(&config, "[agent]\nclaude_version = 'latest'\n").unwrap();
        assert!(selected().is_err());
        match before {
            Some(v) => std::env::set_var("OMAR_BACKEND_CONFIG", v),
            None => std::env::remove_var("OMAR_BACKEND_CONFIG"),
        }
        match version {
            Some(v) => std::env::set_var("OMAR_CLAUDE_VERSION", v),
            None => std::env::remove_var("OMAR_CLAUDE_VERSION"),
        }
    }
}
