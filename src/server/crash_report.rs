//! Leaves a trace of every server panic.
//!
//! An auto-started server has no stderr, so the default panic message is lost.

use std::backtrace::Backtrace;
use std::fs;
use std::io::{self, Write};
use std::panic::PanicHookInfo;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CRASH_FILE_NAME: &str = "gmux-server-crash.log";
const MAX_CRASH_FILE_BYTES: u64 = 1024 * 1024;

/// Capturing a backtrace takes milliseconds, and a panic that recurs on every
/// PTY read would otherwise fill the disk.
const MAX_REPORTS_PER_WINDOW: u32 = 20;
const REPORT_WINDOW: Duration = Duration::from_secs(60);

pub(crate) fn crash_file_path() -> PathBuf {
    crate::session::data_dir().join(CRASH_FILE_NAME)
}

/// Records server panics in the crash file and the server log.
pub(crate) fn install_panic_hook() {
    let path = crash_file_path();
    let budget = Mutex::new(ReportBudget::default());
    let previous_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let allowed = budget
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .allow(Instant::now());
        if !allowed {
            return;
        }
        let report = CrashReport::capture(info);
        // The crash file comes first: it takes no lock the panicking thread
        // could be holding.
        let file_error = report.append_to(&path).err();
        report.log();
        if let Some(err) = file_error {
            tracing::warn!(path = %path.display(), err = %err, "failed to write crash file");
        }
        previous_hook(info);
    }));
}

#[derive(Default)]
struct ReportBudget {
    window_started: Option<Instant>,
    reports: u32,
}

impl ReportBudget {
    fn allow(&mut self, now: Instant) -> bool {
        let expired = self
            .window_started
            .is_none_or(|started| now.duration_since(started) >= REPORT_WINDOW);
        if expired {
            self.window_started = Some(now);
            self.reports = 0;
        }
        self.reports = self.reports.saturating_add(1);
        self.reports <= MAX_REPORTS_PER_WINDOW
    }
}

struct CrashReport {
    message: String,
    location: String,
    thread: String,
    backtrace: String,
}

impl CrashReport {
    fn capture(info: &PanicHookInfo<'_>) -> Self {
        let payload = info.payload();
        let message = payload
            .downcast_ref::<&str>()
            .map(|message| (*message).to_owned())
            .or_else(|| payload.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic payload".to_owned());
        Self {
            message,
            location: info
                .location()
                .map_or_else(|| "unknown".to_owned(), ToString::to_string),
            thread: std::thread::current()
                .name()
                .unwrap_or("unnamed")
                .to_owned(),
            backtrace: Backtrace::force_capture().to_string(),
        }
    }

    fn log(&self) {
        tracing::error!(
            event = "server.panic",
            subsystem = "server",
            outcome = "error",
            thread = %self.thread,
            location = %self.location,
            version = crate::build_info::BASE_VERSION,
            build_commit = crate::build_info::build_commit(),
            "server panicked: {}\n{}",
            self.message,
            self.backtrace
        );
    }

    fn append_to(&self, path: &Path) -> io::Result<()> {
        if fs::metadata(path).is_ok_and(|meta| meta.len() >= MAX_CRASH_FILE_BYTES) {
            fs::rename(path, crate::logging::rotated_log_path(path, 1))?;
        }
        let unix_time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let entry = format!(
            "=== gmux server panic ===\n\
             unix time: {unix_time}\n\
             pid: {}\n\
             version: {}\n\
             build commit: {}\n\
             thread: {}\n\
             location: {}\n\
             message: {}\n\
             backtrace:\n{}\n\n",
            std::process::id(),
            crate::build_info::BASE_VERSION,
            crate::build_info::build_commit(),
            self.thread,
            self.location,
            self.message,
            self.backtrace,
        );
        crate::logging::open_private_append(path)?.write_all(entry.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn temp_crash_path(name: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = PathBuf::from(format!(
            "/tmp/gmux-crash-{name}-{}-{nanos}",
            std::process::id()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir.join(CRASH_FILE_NAME)
    }

    fn report(message: &str) -> CrashReport {
        CrashReport {
            message: message.to_owned(),
            location: "src/example.rs:1:2".to_owned(),
            thread: "worker".to_owned(),
            backtrace: "0: frame".to_owned(),
        }
    }

    const HOOK_TEST_CHILD: &str = "GMUX_TEST_PANIC_HOOK_CHILD";

    /// The hook is process-wide, so it runs in a child copy of this test.
    #[test]
    fn hook_reports_a_worker_panic_to_the_crash_file_and_the_log() {
        if std::env::var_os(HOOK_TEST_CHILD).is_some() {
            crate::logging::init_file_logging("gmux-server.log");
            install_panic_hook();
            let worker = std::thread::Builder::new()
                .name("doomed-worker".to_owned())
                .spawn(|| panic!("deliberate {}", "failure"))
                .unwrap();
            assert!(worker.join().is_err());
            return;
        }

        let crash_path = temp_crash_path("hook");
        let home = crash_path.parent().unwrap();
        let data_dir = home.join(crate::config::app_dir_name());
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "server::crash_report::tests::hook_reports_a_worker_panic_to_the_crash_file_and_the_log",
            ])
            .env(HOOK_TEST_CHILD, "1")
            .env("HOME", home)
            .env("XDG_CONFIG_HOME", home)
            .env_remove("GMUX_SESSION")
            .env_remove("GMUX_LOG")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success());

        for file in [CRASH_FILE_NAME, "gmux-server.log"] {
            let text = fs::read_to_string(data_dir.join(file)).unwrap();
            for expected in [
                "deliberate failure",
                "doomed-worker",
                "crash_report.rs",
                crate::build_info::build_commit(),
            ] {
                assert!(text.contains(expected), "{file} lacks {expected:?}: {text}");
            }
        }
        let _ = fs::remove_dir_all(home);
    }

    #[test]
    fn crash_file_is_private_and_keeps_every_report() {
        let path = temp_crash_path("append");

        report("first").append_to(&path).unwrap();
        report("second").append_to(&path).unwrap();

        let text = fs::read_to_string(&path).unwrap();
        for expected in [
            "message: first",
            "message: second",
            "thread: worker",
            "location: src/example.rs:1:2",
            "0: frame",
            crate::build_info::build_commit(),
        ] {
            assert!(text.contains(expected), "missing {expected:?} in {text}");
        }
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn full_crash_file_is_rotated() {
        let path = temp_crash_path("rotate");
        fs::write(&path, vec![b'x'; MAX_CRASH_FILE_BYTES as usize]).unwrap();

        report("fresh").append_to(&path).unwrap();

        assert!(fs::metadata(&path).unwrap().len() < 1024);
        assert!(crate::logging::rotated_log_path(&path, 1).exists());
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn report_budget_limits_a_burst_and_recovers() {
        let mut budget = ReportBudget::default();
        let start = Instant::now();

        let allowed = (0..100).filter(|_| budget.allow(start)).count();

        assert_eq!(allowed, MAX_REPORTS_PER_WINDOW as usize);
        assert!(budget.allow(start + REPORT_WINDOW));
    }
}
