//! What a session daemon leaves for whoever supervises it.
//!
//! - `<session dir>/daemon.pid`: its PID while it runs, for a systemd unit's
//!   `PIDFile=`. `daemon.running` holds the same, as systemd deletes a
//!   `PIDFile=` when the process dies. Both go on a clean shutdown, so either
//!   found at start means the previous run died without one (SIGKILL, OOM, a
//!   panic).
//! - `<session dir>/logs/crash-<UTC time>-<pid>.txt`: a report when it
//!   panics, or when a start finds the previous run died uncleanly, which no
//!   hook sees. The last `KEEP` are kept.
//!
//! Reports never dump the environment, and pass through `redact` like
//! everything else the runtime keeps, so provided keys show as names.

use std::backtrace::Backtrace;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::PermissionsExt;
use std::panic;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::Instant;

pub const PID_FILE: &str = "daemon.pid";
/// Only this daemon removes it: the unclean-exit marker.
const RUNNING: &str = "daemon.running";
/// Crash reports kept per session.
const KEEP: usize = 20;
const LOG_TAIL_LINES: usize = 200;
/// At most this much of runtime.log is read for its tail.
const LOG_TAIL_BYTES: u64 = 64 * 1024;

static STARTED: OnceLock<Instant> = OnceLock::new();

/// Write `pid` to `<directory>/daemon.pid` in one rename, mode 0644, and
/// to the unclean-exit marker.
pub fn write_pid(directory: &Path, pid: u32) -> io::Result<()> {
    fs::write(directory.join(RUNNING), format!("{pid}\n"))?;
    let tmp = directory.join(format!(".{PID_FILE}.{pid}.tmp"));
    fs::write(&tmp, format!("{pid}\n"))?;
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o644))?;
    fs::rename(&tmp, directory.join(PID_FILE))
}

/// Removes the PID file and marker when the daemon returns, but not when it
/// unwinds from a panic: then they are the next start's evidence.
pub struct PidFile(PathBuf);

impl PidFile {
    pub fn new(directory: &Path) -> Self {
        Self(directory.to_path_buf())
    }
}

impl Drop for PidFile {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            let _ = fs::remove_file(self.0.join(PID_FILE));
            let _ = fs::remove_file(self.0.join(RUNNING));
        }
    }
}

/// At start, before `write_pid`: a marker or PID file left by an earlier run
/// means it never shut down cleanly. Records that as a crash report and
/// returns the warning to log, which `omar up` repeats to whoever started it.
pub fn check_previous(directory: &Path, own: u32) -> Option<String> {
    let text = fs::read_to_string(directory.join(RUNNING))
        .or_else(|_| fs::read_to_string(directory.join(PID_FILE)))
        .ok()?;
    let previous = text.trim().parse::<u32>().ok();
    if previous == Some(own) {
        return None;
    }
    let pid = previous.map_or("unknown".to_string(), |pid| pid.to_string());
    let logs = directory.join("logs");
    let panicked = previous.and_then(|pid| report_of(&logs, pid));
    let cause = match &panicked {
        Some(report) => format!("It panicked first; see {}.", report.display()),
        None => "No panic was recorded: it was killed (SIGKILL, the OOM killer) \
                 or the machine went down."
            .to_string(),
    };
    let body = format!(
        "previous daemon exited uncleanly (pid {pid})\n\n\
         detected: {now} by pid {own}\n\
         version:  {version}\n\n\
         {cause}\n\n\
         runtime.log, last {LOG_TAIL_LINES} lines:\n{tail}",
        now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        version = version(),
        tail = log_tail(directory),
    );
    let at = match write_report(&logs, previous.unwrap_or(0), &body) {
        Ok(path) => format!("; see {}", path.display()),
        Err(error) => format!("; crash report not written: {error}"),
    };
    Some(format!(
        "Warning: previous daemon exited uncleanly (pid {pid}){at}"
    ))
}

/// Install the daemon's panic hook: a crash report in `<directory>/logs`, a
/// one-line pointer to it on stderr, then the previous hook.
pub fn install_crash_hook(directory: PathBuf) {
    STARTED.get_or_init(Instant::now);
    let previous = panic::take_hook();
    panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
            .unwrap_or("<non-string panic payload>");
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown>".into());
        let report = panic_report(
            thread.name().unwrap_or("unnamed"),
            message,
            &location,
            &Backtrace::force_capture(),
            &directory,
        );
        match write_report(&directory.join("logs"), std::process::id(), &report) {
            Ok(path) => {
                eprintln!(
                    "omar session daemon panicked; crash report: {}",
                    path.display()
                );
                crate::sd_notify::notify(&format!("STATUS=panicked; see {}", path.display()));
            }
            Err(error) => eprintln!("omar session daemon panicked; crash report failed: {error}"),
        }
        previous(info);
    }));
}

fn version() -> String {
    format!(
        "{} (commit {})",
        env!("CARGO_PKG_VERSION"),
        env!("OMAR_BUILD_COMMIT")
    )
}

/// Redacted, or withheld when redaction is unavailable.
fn redacted(text: &str) -> String {
    crate::redact::try_text(text).unwrap_or_else(|| "[withheld: redaction unavailable]".into())
}

fn panic_report(
    thread: &str,
    message: &str,
    location: &str,
    backtrace: &Backtrace,
    directory: &Path,
) -> String {
    let uptime = STARTED
        .get()
        .map_or(0.0, |start| start.elapsed().as_secs_f64());
    format!(
        "omar session daemon panicked\n\n\
         time:     {now}\n\
         pid:      {pid}\n\
         session:  {session}\n\
         thread:   {thread}\n\
         location: {location}\n\
         version:  {version}\n\
         uptime:   {uptime:.3}s\n\n\
         message:\n{message}\n\n\
         backtrace:\n{backtrace}\n\n\
         runtime.log, last {LOG_TAIL_LINES} lines:\n{tail}",
        now = chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        pid = std::process::id(),
        session = directory
            .file_name()
            .map(|name| name.to_string_lossy())
            .unwrap_or_default(),
        version = version(),
        message = redacted(message),
        tail = log_tail(directory),
    )
}

/// The last `LOG_TAIL_LINES` lines of runtime.log, redacted.
fn log_tail(directory: &Path) -> String {
    let read = || -> io::Result<String> {
        let mut file = fs::File::open(directory.join("logs/runtime.log"))?;
        let start = file.metadata()?.len().saturating_sub(LOG_TAIL_BYTES);
        file.seek(SeekFrom::Start(start))?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let text = String::from_utf8_lossy(&bytes);
        // Past the cut, the first line is partial.
        let lines: Vec<&str> = text.lines().skip(usize::from(start > 0)).collect();
        Ok(lines[lines.len().saturating_sub(LOG_TAIL_LINES)..].join("\n"))
    };
    match read() {
        Ok(tail) => redacted(&tail),
        Err(error) => format!("[unavailable: {error}]"),
    }
}

/// An existing report about `pid`.
fn report_of(logs: &Path, pid: u32) -> Option<PathBuf> {
    let suffix = format!("-{pid}.txt");
    reports(logs)
        .into_iter()
        .rev()
        .find(|path| path.to_string_lossy().ends_with(&suffix))
}

/// The crash reports in `logs`, oldest first: names start with the time.
fn reports(logs: &Path) -> Vec<PathBuf> {
    let mut reports: Vec<PathBuf> = fs::read_dir(logs)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with("crash-") && name.ends_with(".txt"))
        })
        .collect();
    reports.sort();
    reports
}

/// Write a new report about `pid`, then drop all but the last `KEEP`.
fn write_report(logs: &Path, pid: u32, body: &str) -> io::Result<PathBuf> {
    fs::create_dir_all(logs)?;
    let time = chrono::Utc::now().format("%Y%m%dT%H%M%S%.3fZ");
    let mut written = None;
    for attempt in 0..16 {
        let name = match attempt {
            0 => format!("crash-{time}-{pid}.txt"),
            n => format!("crash-{time}-{n}-{pid}.txt"),
        };
        let path = logs.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                file.write_all(body.as_bytes())?;
                written = Some(path);
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
    let path = written.ok_or_else(|| io::Error::other("crash report names exhausted"))?;
    let reports = reports(logs);
    for old in &reports[..reports.len().saturating_sub(KEEP)] {
        let _ = fs::remove_file(old);
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pid_file_is_atomic_0644_and_overwrites_a_stale_one() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join(PID_FILE), "999999\n").unwrap();
        write_pid(dir.path(), 4242).unwrap();
        let path = dir.path().join(PID_FILE);
        assert_eq!(fs::read_to_string(&path).unwrap(), "4242\n");
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
        // No temporary file is left beside it and the marker.
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
        drop(PidFile::new(dir.path()));
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            0,
            "a clean return removes the PID file and marker"
        );
    }

    #[test]
    fn a_stale_pid_file_is_reported_as_an_unclean_exit() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("logs")).unwrap();
        fs::write(dir.path().join("logs/runtime.log"), "last words\n").unwrap();
        assert_eq!(check_previous(dir.path(), 1), None, "no file, no report");
        fs::write(dir.path().join(PID_FILE), "999999\n").unwrap();
        let warning = check_previous(dir.path(), 1).unwrap();
        assert!(
            warning.starts_with("Warning: previous daemon exited uncleanly (pid 999999); see "),
            "{warning}"
        );
        let reports = reports(&dir.path().join("logs"));
        assert_eq!(reports.len(), 1);
        let report = fs::read_to_string(&reports[0]).unwrap();
        assert!(report.contains("previous daemon exited uncleanly (pid 999999)"));
        assert!(report.contains("No panic was recorded"), "{report}");
        assert!(report.contains("last words"), "{report}");
        // systemd deleted the `PIDFile=` of a killed daemon: the marker stays.
        fs::remove_file(dir.path().join(PID_FILE)).unwrap();
        fs::write(dir.path().join(RUNNING), "888888\n").unwrap();
        let warning = check_previous(dir.path(), 1).unwrap();
        assert!(warning.contains("(pid 888888)"), "{warning}");
        fs::remove_file(dir.path().join(RUNNING)).unwrap();
        // Its own PID (an exec'd foreground start) is not a previous run.
        fs::write(dir.path().join(PID_FILE), "7\n").unwrap();
        assert_eq!(check_previous(dir.path(), 7), None);
    }

    #[test]
    fn only_the_last_reports_are_kept() {
        let dir = tempfile::tempdir().unwrap();
        for n in 0..KEEP + 5 {
            fs::write(dir.path().join(format!("crash-2020{n:04}-1.txt")), "").unwrap();
        }
        write_report(dir.path(), 2, "new").unwrap();
        let kept = reports(dir.path());
        assert_eq!(kept.len(), KEEP);
        assert!(kept[0].ends_with("crash-20200006-1.txt"), "{kept:?}");
        assert!(kept.last().unwrap().to_string_lossy().ends_with("-2.txt"));
    }

    #[test]
    fn a_panic_writes_a_report_with_a_backtrace_and_no_secret_values() {
        let _serial = crate::panic_hook::tests::hook_lock().lock().unwrap();
        let _restore = crate::panic_hook::tests::PanicHookGuard::new();
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("logs")).unwrap();
        let secret = "sk-test-0123456789abcdef";
        fs::write(
            dir.path().join("logs/runtime.log"),
            format!("agent printed {secret}\n"),
        )
        .unwrap();
        let _redact = crate::redact::register([("TEST_API_KEY", secret)]);
        install_crash_hook(dir.path().to_path_buf());
        let result = panic::catch_unwind(|| panic!("crash-report-test with {secret}"));
        assert!(result.is_err());

        let reports = reports(&dir.path().join("logs"));
        assert_eq!(reports.len(), 1, "{reports:?}");
        let name = reports[0]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert!(
            name.ends_with(&format!("-{}.txt", std::process::id())),
            "{name}"
        );
        let report = fs::read_to_string(&reports[0]).unwrap();
        assert!(
            report.contains("crash-report-test with [secret TEST_API_KEY]"),
            "{report}"
        );
        assert!(
            report.contains("agent printed [secret TEST_API_KEY]"),
            "{report}"
        );
        assert!(!report.contains(secret), "secret leaked: {report}");
        assert!(report.contains("location: src/daemon_run.rs:"), "{report}");
        assert!(report.contains(env!("OMAR_BUILD_COMMIT")), "{report}");
        // Forced, whatever RUST_BACKTRACE says: frames name this test.
        assert!(
            report.contains("a_panic_writes_a_report_with_a_backtrace"),
            "backtrace missing: {report}"
        );
    }
}
