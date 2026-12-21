//! Which release of each backend's CLI is installed, and how it stands
//! against the releases OMAR declares: the oldest it supports and the newest
//! it is tested with ([`Tested`], declared by each backend). CI pins the same
//! releases; `ci_pins_stay_in_each_backends_tested_range` fails when they
//! disagree.
use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::Backend;

/// Releases of a backend's CLI that OMAR stands behind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Tested {
    /// Oldest supported. Older is an error: update the CLI.
    pub min: &'static str,
    /// Newest CI runs. Newer is a warning: untested, may break.
    pub max: &'static str,
}

/// Where to report a CLI release that breaks OMAR.
const ISSUES: &str = "https://github.com/omar-os/omar/issues";

/// The release word of a `--version` line: "2.1.353 (Claude Code)",
/// "codex-cli 0.163.0", "2026.10.22-27dcf5f", "v1.2.3".
pub fn release(line: &str) -> Option<&str> {
    line.split_whitespace()
        .map(|word| word.strip_prefix('v').unwrap_or(word))
        .find(|word| word.starts_with(|c: char| c.is_ascii_digit()))
}

/// A release's leading dotted numbers; a build suffix ("-27dcf5f") is not
/// ordered.
fn numbers(release: &str) -> Vec<u64> {
    release
        .split(|c: char| !(c.is_ascii_digit() || c == '.'))
        .next()
        .unwrap_or("")
        .split('.')
        .map_while(|part| part.parse().ok())
        .collect()
}

/// Release order, missing parts counting as 0.
pub fn compare(a: &str, b: &str) -> Ordering {
    let (a, b) = (numbers(a), numbers(b));
    (0..a.len().max(b.len()))
        .map(|i| {
            let part = |n: &[u64]| n.get(i).copied().unwrap_or(0);
            part(&a).cmp(&part(&b))
        })
        .find(|order| order.is_ne())
        .unwrap_or(Ordering::Equal)
}

/// How `version` stands against `backend`'s tested range: an error when
/// older than supported, a warning when newer than tested, else nothing.
pub fn warning(backend: &dyn Backend, version: &str) -> Option<Value> {
    let tested = backend.tested()?;
    let name = backend.kind().name();
    if compare(version, tested.min).is_lt() {
        Some(json!({
            "level": "error",
            "message": format!(
                "{name} {version} is older than {}, the oldest release OMAR supports; update {name}",
                tested.min
            ),
        }))
    } else if compare(version, tested.max).is_gt() {
        Some(json!({
            "level": "warning",
            "message": format!(
                "{name} {version} is newer than {}, the newest release OMAR is tested with; it may break, report issues at {ISSUES}",
                tested.max
            ),
        }))
    } else {
        None
    }
}

/// `version` and how it stands, added to a backend's description.
pub fn annotate(value: &mut Value, backend: &dyn Backend, version: Option<&str>) {
    if let Some(tested) = backend.tested() {
        value["tested"] = json!({"min": tested.min, "max": tested.max});
    }
    let Some(version) = version else { return };
    value["version"] = version.into();
    if let Some(warning) = warning(backend, version) {
        value["version_warning"] = warning;
    }
}

/// The release each CLI last reported in this process, and when.
static SEEN: Mutex<Option<HashMap<String, (String, Instant)>>> = Mutex::new(None);

fn remember(program: &str, version: &str) {
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    seen.get_or_insert_with(HashMap::new)
        .insert(program.to_string(), (version.to_string(), Instant::now()));
}

/// What `program` last reported here, if it was asked within `age`.
fn seen_within(program: &str, age: Duration) -> Option<String> {
    let seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    let (version, at) = seen.as_ref()?.get(program)?;
    (at.elapsed() <= age).then(|| version.clone())
}

/// Run `program --version`: `None` when it does not run or fails, else its
/// release (or its first line, when that has no release in it).
pub fn probe(program: &str) -> Option<String> {
    let deadline = Instant::now() + crate::backend_probe::BACKEND_VERSION_PROBE_TIMEOUT;
    let output = super::connection::run_until(program, &["--version"], deadline)?;
    if !output.success {
        return None;
    }
    let line = output.stdout.lines().map(str::trim).find(|l| !l.is_empty());
    let version = line.map(|line| release(line).unwrap_or(line)).unwrap_or("");
    remember(program, version);
    Some(version.to_string())
}

/// The release a status check last saw, for its report. A status check
/// probes first, so this never runs a CLI.
pub fn known(program: &str) -> Option<String> {
    seen_within(program, Duration::MAX).filter(|v| !v.is_empty())
}

/// A just-seen release is reused for a launch; older, the CLI is asked again,
/// since it may have updated itself.
const LAUNCH_REUSE: Duration = Duration::from_secs(60);

/// The release a launch runs: a recent status check's, else asked now.
pub fn launching(program: &str) -> Option<String> {
    seen_within(program, LAUNCH_REUSE)
        .or_else(|| probe(program))
        .filter(|v| !v.is_empty())
}

/// The executable a backend's default command runs, as `--version` is asked.
pub fn program(backend: &dyn Backend) -> String {
    if backend.kind() == super::Kind::Claude {
        if let Ok(Some(version)) = super::claude_pin::selected() {
            return super::claude_pin::launcher(&version)
                .to_string_lossy()
                .into_owned();
        }
    }
    let command = backend.default_command();
    command
        .split_whitespace()
        .next()
        .unwrap_or(command)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{of, Kind, ASSISTANT};

    /// Each CLI's real `--version` output, as it prints it.
    #[test]
    fn each_backends_version_line_parses_to_its_release() {
        for (line, expected) in [
            ("2.1.353 (Claude Code)", "2.1.353"),
            ("codex-cli 0.163.0", "0.163.0"),
            ("2026.10.22-27dcf5f", "2026.10.22-27dcf5f"),
            ("1.19.5", "1.19.5"),
            ("1.4.0", "1.4.0"),
            ("1.6.1", "1.6.1"),
            ("tool v0.2.0", "0.2.0"),
        ] {
            assert_eq!(release(line), Some(expected), "{line}");
        }
        assert_eq!(release("no version here"), None);
    }

    #[test]
    fn releases_compare_by_number_not_text() {
        assert!(compare("2.1.353", "2.1.274").is_gt());
        assert!(compare("0.99.0", "0.163.0").is_lt());
        assert!(compare("1.4", "1.4.0").is_eq());
        assert!(compare("2026.10.22-27dcf5f", "2026.10.22-0000000").is_eq());
        assert!(compare("2026.10.22-27dcf5f", "2026.9.30-abc").is_gt());
    }

    #[test]
    fn a_release_outside_the_tested_range_warns_and_older_than_supported_is_an_error() {
        let claude = of(Kind::Claude);
        let tested = claude.tested().unwrap();
        assert_eq!(warning(claude, tested.min), None);
        assert_eq!(warning(claude, tested.max), None);

        let old = warning(claude, "0.0.1").unwrap();
        assert_eq!(old["level"], "error");
        assert!(old["message"].as_str().unwrap().contains(tested.min));

        let new = warning(claude, "999.0.0").unwrap();
        assert_eq!(new["level"], "warning");
        let message = new["message"].as_str().unwrap();
        assert!(
            message.contains("may break") && message.contains(ISSUES),
            "{message}"
        );

        let mut value = json!({});
        annotate(&mut value, claude, Some("999.0.0"));
        assert_eq!(value["version"], "999.0.0");
        assert_eq!(value["tested"]["max"], tested.max);
        assert_eq!(value["version_warning"], new);
        // A backend with no declared range has nothing to warn about.
        assert_eq!(warning(of(Kind::Antigravity), "0.0.1"), None);
    }

    #[test]
    fn a_probe_reads_the_release_and_a_launch_reuses_it() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let cli = dir.path().join("fake-cli");
        std::fs::write(&cli, "#!/bin/sh\necho 'fake-cli 3.2.1'\necho noise >&2\n").unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let program = cli.to_str().unwrap();
        assert_eq!(probe(program).as_deref(), Some("3.2.1"));
        assert_eq!(known(program).as_deref(), Some("3.2.1"));
        // Reused without asking: the CLI is gone, yet the launch knows it.
        std::fs::remove_file(&cli).unwrap();
        assert_eq!(launching(program).as_deref(), Some("3.2.1"));
        assert_eq!(probe(program), None);
    }

    /// One pin found in a file CI runs or builds from.
    struct Pin {
        backend: Kind,
        file: String,
        version: String,
    }

    /// Where a backend's release is pinned, as the text after which it
    /// follows (past any of ` =:-'"@`, so `${PI_VERSION:-0.85.1}` too).
    fn pin_markers(kind: Kind) -> &'static [&'static str] {
        match kind {
            Kind::Claude => &["@anthropic-ai/claude-code", "CLAUDE_VERSION"],
            Kind::Codex => &["@openai/codex", "CODEX_VERSION"],
            Kind::Opencode => &["opencode-ai", "OPENCODE_VERSION"],
            Kind::Pi => &["pi-coding-agent", "PI_VERSION"],
            Kind::Cursor => &["CURSOR_VERSION"],
            _ => &[],
        }
    }

    /// Files whose pins decide what CI and sandboxes run.
    fn pinned_files(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut files = Vec::new();
        let mut dirs = vec![
            root.join(".github/workflows"),
            root.join("tests/ci"),
            root.join("sandbox/omar-sandbox"),
            root.join("src/backend/pi"),
        ];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                let path = entry.path();
                if path.is_dir() {
                    if path.file_name().is_some_and(|n| n != "node_modules") {
                        dirs.push(path);
                    }
                } else {
                    files.push(path);
                }
            }
        }
        files
    }

    fn pins_in(text: &str, file: &str) -> Vec<Pin> {
        let mut pins = Vec::new();
        for kind in ASSISTANT {
            for marker in pin_markers(kind) {
                for (at, _) in text.match_indices(marker) {
                    let rest = text[at + marker.len()..]
                        .trim_start_matches([' ', '=', ':', '-', '\'', '"', '@']);
                    let version: String = rest
                        .chars()
                        .take_while(|c| c.is_ascii_alphanumeric() || *c == '.' || *c == '-')
                        .collect();
                    if version.starts_with(|c: char| c.is_ascii_digit()) {
                        pins.push(Pin {
                            backend: kind,
                            file: file.to_string(),
                            version,
                        });
                    }
                }
            }
        }
        pins
    }

    #[test]
    fn pins_are_found_however_a_file_spells_them() {
        let pins = pins_in(
            "npm install -g @anthropic-ai/claude-code@2.1.274 opencode-ai@1.18.31\n\
             npm install -g @anthropic-ai/claude-code@latest \"opencode-ai@$OPENCODE_VERSION\"\n\
             ARG CURSOR_VERSION=2026.10.22-27dcf5f\nPI_VERSION = '0.85.1'\nPI_VERSION=\"${PI_VERSION:-0.85.1}\"\n\
             \"@earendil-works/pi-coding-agent\": \"0.85.1\"\n",
            "f",
        );
        let found: Vec<_> = pins
            .iter()
            .map(|p| (p.backend.name(), p.version.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("claude", "2.1.274"),
                ("cursor", "2026.10.22-27dcf5f"),
                ("opencode", "1.18.31"),
                ("pi", "0.85.1"),
                ("pi", "0.85.1"),
                ("pi", "0.85.1"),
            ]
        );
    }

    /// CI tests what each backend declares. A backend in the compatibility
    /// ledger (tests/ci/backend_versions.json, kept by the nightly) declares
    /// as `max` its newest compatible release there, and a `min` it records;
    /// any other's `max` is pinned somewhere CI runs. No pin leaves the range.
    #[test]
    fn ci_pins_stay_in_each_backends_tested_range() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let ledger: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(root.join("tests/ci/backend_versions.json")).unwrap(),
        )
        .unwrap();
        let mut pins = Vec::new();
        for path in pinned_files(root) {
            if let Ok(text) = std::fs::read_to_string(&path) {
                let file = path.strip_prefix(root).unwrap().display().to_string();
                pins.extend(pins_in(&text, &file));
            }
        }
        let mut problems = Vec::new();
        for kind in ASSISTANT {
            let backend = of(kind);
            let name = kind.name();
            let mine: Vec<_> = pins.iter().filter(|p| p.backend == kind).collect();
            let Some(tested) = backend.tested() else {
                for pin in mine {
                    problems.push(format!(
                        "{}: pins {name} {} but {name} declares no tested range",
                        pin.file, pin.version
                    ));
                }
                continue;
            };
            for pin in &mine {
                if compare(&pin.version, tested.min).is_lt()
                    || compare(&pin.version, tested.max).is_gt()
                {
                    problems.push(format!(
                        "{}: pins {name} {}, outside its declared range {}..={}",
                        pin.file, pin.version, tested.min, tested.max
                    ));
                }
            }
            if let Some(results) = ledger[name]["results"].as_array() {
                let compatible: Vec<&str> = results
                    .iter()
                    .filter(|r| r["result"] == "compatible")
                    .filter_map(|r| r["version"].as_str())
                    .collect();
                let newest = compatible.iter().copied().max_by(|a, b| compare(a, b));
                if newest != Some(tested.max) {
                    problems.push(format!(
                        "{name} declares {} as tested, but the ledger's newest compatible is {newest:?}",
                        tested.max
                    ));
                }
                if !compatible.contains(&tested.min) {
                    problems.push(format!(
                        "{name} declares {} as supported, but the ledger has no compatible result for it",
                        tested.min
                    ));
                }
            } else if !mine.iter().any(|p| compare(&p.version, tested.max).is_eq()) {
                problems.push(format!(
                    "{name} declares {} as tested, but nothing CI runs pins it",
                    tested.max
                ));
            }
        }
        assert!(
            problems.is_empty(),
            "backend pins and tested ranges disagree (src/backend/<backend>.rs `tested`):\n{}",
            problems.join("\n")
        );
    }
}
