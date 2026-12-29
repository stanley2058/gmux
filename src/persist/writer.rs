//! Background writer for session files.
//!
//! The event loop hands over captures and never waits for formatting or disk
//! writes. Only the newest capture matters, so there is a single waiting slot.

use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use super::io::{self, SessionFiles};
use super::snapshot::{HistoryCapture, SessionCapture, SessionSnapshot};

pub enum SessionUpdate {
    Save(SessionCapture),
    Clear,
}

pub enum HistoryUpdate {
    Save(HistoryCapture),
    Clear,
}

struct SaveJob {
    files: SessionFiles,
    session: Option<SessionUpdate>,
    history: Option<HistoryUpdate>,
}

impl SaveJob {
    /// Parts the newer job leaves alone still have to reach the disk.
    fn replacing(self, older: Option<SaveJob>) -> SaveJob {
        let Some(older) = older.filter(|older| older.files == self.files) else {
            return self;
        };
        SaveJob {
            files: self.files,
            session: self.session.or(older.session),
            history: self.history.or(older.history),
        }
    }
}

#[derive(Default)]
struct WriterState {
    waiting: Option<SaveJob>,
    writing: bool,
    closed: bool,
    disk: DiskState,
}

/// What this process knows about the files. Owned by whoever is writing.
#[derive(Default)]
struct DiskState {
    prepared: bool,
    saved: Option<(SessionFiles, SessionSnapshot)>,
}

#[derive(Default)]
struct Shared {
    state: Mutex<WriterState>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, WriterState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn wait<'a>(&self, state: MutexGuard<'a, WriterState>) -> MutexGuard<'a, WriterState> {
        self.changed
            .wait(state)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Writes the waiting job, if any, without holding the lock.
    fn write_waiting<'a>(
        &'a self,
        mut state: MutexGuard<'a, WriterState>,
    ) -> MutexGuard<'a, WriterState> {
        let Some(job) = state.waiting.take() else {
            return state;
        };
        state.writing = true;
        let mut disk = std::mem::take(&mut state.disk);
        drop(state);
        // A panic while formatting one capture must not end saving for good or
        // leave `finish` waiting forever.
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            write_job(job, &mut disk);
        }));
        if result.is_err() {
            tracing::error!("session save panicked");
        }
        let mut state = self.lock();
        state.disk = disk;
        state.writing = false;
        self.changed.notify_all();
        state
    }

    fn run(&self) {
        let mut state = self.lock();
        while !state.closed {
            state = if state.waiting.is_some() && !state.writing {
                self.write_waiting(state)
            } else {
                self.wait(state)
            };
        }
    }
}

#[derive(Default)]
pub struct SessionWriter {
    shared: Arc<Shared>,
    worker_started: bool,
}

impl SessionWriter {
    /// Queues an update and returns immediately. `None` leaves that file alone.
    pub fn submit(&mut self, session: Option<SessionUpdate>, history: Option<HistoryUpdate>) {
        self.submit_job(SaveJob {
            files: SessionFiles::current(),
            session,
            history,
        });
    }

    fn submit_job(&mut self, job: SaveJob) {
        self.queue(job);
        if !self.worker_started {
            let shared = self.shared.clone();
            match std::thread::Builder::new()
                .name("gmux-session-save".to_string())
                .spawn(move || shared.run())
            {
                Ok(_) => self.worker_started = true,
                Err(err) => {
                    tracing::warn!(err = %err, "failed to spawn session save thread");
                    self.flush();
                }
            }
        }
    }

    /// Returns once everything submitted is on disk.
    pub fn flush(&mut self) {
        let state = self.wait_until_idle();
        drop(self.shared.write_waiting(state));
    }

    /// Drops the waiting update and returns once nothing is being written, so
    /// that another process can take over the files.
    #[cfg(unix)]
    pub fn discard(&mut self) {
        self.shared.lock().waiting = None;
        drop(self.wait_until_idle());
    }

    fn queue(&self, job: SaveJob) {
        let mut state = self.shared.lock();
        state.waiting = Some(job.replacing(state.waiting.take()));
        self.shared.changed.notify_all();
    }

    fn wait_until_idle(&self) -> MutexGuard<'_, WriterState> {
        let mut state = self.shared.lock();
        while state.writing {
            state = self.shared.wait(state);
        }
        state
    }
}

impl Drop for SessionWriter {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.changed.notify_all();
    }
}

fn write_job(job: SaveJob, disk: &mut DiskState) {
    let files = job.files;
    if !disk.prepared {
        disk.prepared = true;
        io::remove_abandoned_temp_files(&files);
        if let Err(err) = io::keep_unreadable_history(&files) {
            tracing::warn!(err = %err, "failed to keep an unreadable session history file");
        }
    }

    match job.session {
        Some(SessionUpdate::Save(capture)) => {
            let snapshot = capture.resolve();
            let unchanged = disk
                .saved
                .as_ref()
                .is_some_and(|(at, saved)| *at == files && *saved == snapshot)
                && files.session.exists();
            if !unchanged {
                disk.saved = None;
                if let Err(err) = io::save_session(&files, &snapshot) {
                    crate::logging::session_save_failed(&files.session, &err.to_string());
                    return;
                }
                crate::logging::session_saved(&files.session, snapshot.tabs.len());
                disk.saved = Some((files.clone(), snapshot));
            }
        }
        Some(SessionUpdate::Clear) => {
            disk.saved = None;
            if let Err(err) = io::clear_session(&files) {
                crate::logging::session_clear_failed(&files.session, &err.to_string());
                return;
            }
            crate::logging::session_cleared(&files.session);
        }
        None => {}
    }

    let history_result = match job.history {
        Some(HistoryUpdate::Save(capture)) => io::save_history(&files, &capture.resolve()),
        Some(HistoryUpdate::Clear) => io::clear_path(&files.history),
        None => Ok(()),
    };
    if let Err(err) = history_result {
        crate::logging::session_save_failed(&files.history, &err.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persist::snapshot::{parse_snapshot, test_snapshot, SNAPSHOT_VERSION};

    fn temp_files(name: &str) -> SessionFiles {
        let dir =
            std::env::temp_dir().join(format!("gmux-writer-tests-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        SessionFiles::in_dir(&dir)
    }

    fn save(name: &str) -> Option<SessionUpdate> {
        Some(SessionUpdate::Save(SessionCapture::from_snapshot(
            test_snapshot(name),
        )))
    }

    fn job(
        files: &SessionFiles,
        session: Option<SessionUpdate>,
        history: Option<HistoryUpdate>,
    ) -> SaveJob {
        SaveJob {
            files: files.clone(),
            session,
            history,
        }
    }

    fn stored_name(files: &SessionFiles) -> String {
        let content = std::fs::read_to_string(&files.session).unwrap();
        parse_snapshot(&content).unwrap().tabs[0]
            .custom_name
            .clone()
            .unwrap()
    }

    #[test]
    fn newest_waiting_save_wins_and_keeps_an_older_history_update() {
        let files = temp_files("newest");
        std::fs::write(
            &files.history,
            format!("{{\"version\":{SNAPSHOT_VERSION},\"tabs\":[]}}"),
        )
        .unwrap();
        let mut writer = SessionWriter::default();
        // Holding the writer busy keeps every job in the waiting slot.
        writer.shared.lock().writing = true;
        writer.submit_job(job(&files, save("first"), Some(HistoryUpdate::Clear)));
        for i in 0..50 {
            writer.submit_job(job(&files, save(&format!("later {i}")), None));
        }
        assert!(!files.session.exists());
        writer.shared.lock().writing = false;

        writer.flush();

        assert_eq!(stored_name(&files), "later 49");
        assert!(!files.history.exists());
    }

    #[test]
    fn worker_writes_without_a_flush() {
        let files = temp_files("worker");
        let mut writer = SessionWriter::default();
        writer.submit_job(job(&files, save("background"), None));

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !files.session.exists() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        assert_eq!(stored_name(&files), "background");
    }

    #[test]
    fn unchanged_session_is_not_written_again() {
        use std::os::unix::fs::MetadataExt;

        let files = temp_files("unchanged");
        let inode = || std::fs::metadata(&files.session).unwrap().ino();
        let mut writer = SessionWriter::default();
        writer.submit_job(job(&files, save("same"), None));
        writer.flush();
        let first = inode();

        writer.submit_job(job(&files, save("same"), None));
        writer.flush();
        assert_eq!(inode(), first);

        std::fs::remove_file(&files.session).unwrap();
        writer.submit_job(job(&files, save("same"), None));
        writer.flush();
        assert_eq!(stored_name(&files), "same");

        writer.submit_job(job(&files, save("other"), None));
        writer.flush();
        assert_eq!(stored_name(&files), "other");
    }

    #[test]
    fn discarded_save_never_reaches_the_disk() {
        let files = temp_files("discard");
        let mut writer = SessionWriter::default();
        writer.queue(job(&files, save("stale"), None));

        writer.discard();
        writer.flush();

        assert!(!files.session.exists());
    }
}
