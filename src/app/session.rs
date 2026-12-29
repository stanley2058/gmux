use std::time::{Duration, Instant};

use super::{App, SESSION_SAVE_DEBOUNCE};
use crate::persist::{HistoryUpdate, SessionUpdate, SessionWriter};

/// Directory changes and newly started programs do not mark the session dirty,
/// so its structure is compared with the saved one at this interval.
const PERIODIC_SAVE_INTERVAL: Duration = Duration::from_secs(30);

/// How long the layout from before a pane was killed outlives that pane on disk.
/// Longer than systemd waits at shutdown before it kills what is left.
const INTERRUPTED_HOLD: Duration = Duration::from_secs(120);

#[derive(Default)]
pub(crate) struct SessionPersistence {
    writer: SessionWriter,
    periodic_due: Option<Instant>,
    /// Set while the disk holds the layout from before panes were killed.
    interrupted_hold: Option<Instant>,
    finished: bool,
}

impl App {
    pub(super) fn schedule_session_save(&mut self) {
        if !self.no_session {
            self.session_save_deadline = Some(Instant::now() + SESSION_SAVE_DEBOUNCE);
        }
    }

    pub(crate) fn sync_session_save_schedule(&mut self) {
        if self.state.session_dirty {
            self.state.session_dirty = false;
            self.schedule_session_save();
        }
    }

    fn persists_session(&self) -> bool {
        !self.no_session && !self.persistence.finished
    }

    /// Runs the saves that are due. Capturing is cheap; formatting and writing
    /// happen on the writer thread.
    pub(crate) fn save_session_if_due(&mut self, now: Instant) {
        if self
            .session_save_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.session_save_deadline = None;
            if self.persists_session() {
                self.persistence.interrupted_hold = None;
                self.persistence.periodic_due = Some(now + PERIODIC_SAVE_INTERVAL);
                self.submit_session_save(true);
            }
            return;
        }

        if !self.persists_session() || self.session_save_deadline.is_some() {
            return;
        }
        if self.persistence.periodic_due.is_some_and(|due| now < due) {
            return;
        }
        let first = self.persistence.periodic_due.is_none();
        self.persistence.periodic_due = Some(now + PERIODIC_SAVE_INTERVAL);
        // An empty session after panes were killed is not the user closing it.
        if first || self.state.session().is_none() {
            return;
        }
        if let Some(until) = self.persistence.interrupted_hold {
            if now < until {
                return;
            }
            self.persistence.interrupted_hold = None;
        }
        self.submit_session_save(false);
    }

    pub(crate) fn next_periodic_save(&self) -> Option<Instant> {
        self.persists_session()
            .then_some(self.persistence.periodic_due)
            .flatten()
    }

    fn submit_session_save(&mut self, with_history: bool) {
        self.state.collapse_to_single_session();
        let session = self.state.session();
        let (session_update, history_update) = if session.is_none() {
            (SessionUpdate::Clear, Some(HistoryUpdate::Clear))
        } else {
            let capture = crate::persist::capture_unresolved(
                session,
                &self.state.terminals,
                &self.terminal_runtimes,
                self.state.restore_processes,
            );
            let history = with_history.then(|| {
                if self.persist_pane_history {
                    HistoryUpdate::Save(crate::persist::capture_history(
                        session,
                        &self.terminal_runtimes,
                    ))
                } else {
                    HistoryUpdate::Clear
                }
            });
            (SessionUpdate::Save(capture), history)
        };
        self.persistence
            .writer
            .submit(Some(session_update), history_update);
    }

    /// Writes the final state and ignores every later change, so that panes
    /// dying during shutdown cannot shrink or erase the saved session.
    pub(crate) fn finish_session_persistence(&mut self) {
        if !self.persists_session() {
            return;
        }
        let saved_before_interruption = self.persistence.interrupted_hold.is_some()
            && self.session_save_deadline.is_none()
            && !self.state.session_dirty;
        self.persistence.finished = true;
        self.session_save_deadline = None;
        if !saved_before_interruption {
            self.submit_session_save(true);
        }
        self.persistence.writer.flush();
    }

    /// Saves the layout while a killed pane is still part of it. Shells that die
    /// from a signal usually do so because the whole host or login session is
    /// going down, and the user never asked for those panes to be closed.
    pub(crate) fn keep_session_before_interrupted_exit(&mut self) {
        if !self.persists_session() {
            return;
        }
        self.sync_session_save_schedule();
        let already_kept =
            self.persistence.interrupted_hold.is_some() && self.session_save_deadline.is_none();
        if !already_kept && self.state.session().is_some() {
            self.submit_session_save(true);
        }
        self.session_save_deadline = None;
        self.persistence.interrupted_hold = Some(Instant::now() + INTERRUPTED_HOLD);
    }

    /// Runs a change that is a consequence of a killed pane rather than a user
    /// action, without letting it replace the kept layout.
    pub(crate) fn without_ending_interrupted_hold<R>(
        &mut self,
        change: impl FnOnce(&mut Self) -> R,
    ) -> R {
        let held = self.persistence.interrupted_hold.is_some()
            && self.session_save_deadline.is_none()
            && !self.state.session_dirty;
        let result = change(self);
        if held {
            self.state.session_dirty = false;
            self.session_save_deadline = None;
        }
        result
    }

    pub(crate) fn clear_saved_pane_history(&mut self) {
        if self.persists_session() {
            self.persistence
                .writer
                .submit(None, Some(HistoryUpdate::Clear));
        }
    }

    /// Stops writing the session files before another server takes them over.
    #[cfg(unix)]
    pub(crate) fn release_session_files(&mut self) {
        self.persistence.writer.discard();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::AppEvent;
    use crate::layout::PaneId;

    struct TestApp {
        app: App,
        dir: std::path::PathBuf,
        _env: std::sync::MutexGuard<'static, ()>,
    }

    impl TestApp {
        /// App with one tab per pane and its own session directory.
        fn new(name: &str, panes: usize) -> Self {
            let env = crate::test_support::env_lock();
            let dir = std::env::temp_dir()
                .join(format!("gmux-app-session-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            std::env::set_var("XDG_CONFIG_HOME", &dir);
            let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut app = App::new(
                &crate::config::Config::default(),
                true,
                None,
                api_rx,
                crate::api::EventHub::default(),
            );
            let mut session = crate::workspace::Workspace::test_new("test");
            for _ in 1..panes {
                session.test_split(ratatui::layout::Direction::Horizontal);
            }
            app.state.sessions = vec![session];
            app.state.active_session = Some(0);
            app.state.ensure_test_terminals();
            app.no_session = false;
            Self {
                app,
                dir,
                _env: env,
            }
        }

        fn panes(&self) -> Vec<PaneId> {
            self.app.state.sessions[0].tabs[0].layout.pane_ids()
        }

        fn kill(&mut self, pane_id: PaneId) {
            self.app.handle_internal_event(AppEvent::PaneDied {
                pane_id,
                interrupted: true,
            });
            self.app.sync_session_save_schedule();
        }

        fn run_due_saves(&mut self, after: Duration) {
            self.app.save_session_if_due(Instant::now() + after);
            self.app.persistence.writer.flush();
        }

        fn saved_panes(&mut self) -> Option<usize> {
            self.app.persistence.writer.flush();
            crate::persist::load().map(|loaded| loaded.snapshot.tabs[0].panes.len())
        }
    }

    impl Drop for TestApp {
        fn drop(&mut self) {
            std::env::remove_var("XDG_CONFIG_HOME");
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn panes_killed_before_the_server_stops_stay_in_the_saved_session() {
        let mut test = TestApp::new("killed", 3);
        for pane_id in test.panes() {
            test.kill(pane_id);
            test.run_due_saves(SESSION_SAVE_DEBOUNCE * 2);
        }
        assert!(test.app.state.session().is_none());

        test.app.finish_session_persistence();

        assert_eq!(test.saved_panes(), Some(3));
    }

    #[tokio::test]
    async fn a_default_session_does_not_replace_the_one_that_was_killed() {
        let mut test = TestApp::new("replaced", 3);
        for pane_id in test.panes() {
            test.kill(pane_id);
        }
        assert!(test.app.ensure_default_session());

        test.app.finish_session_persistence();

        assert_eq!(test.saved_panes(), Some(3));
        for (_, runtime) in test.app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[test]
    fn closing_the_last_pane_clears_the_saved_session() {
        let mut test = TestApp::new("closed", 1);
        test.app.state.session_dirty = true;
        test.app.sync_session_save_schedule();
        test.run_due_saves(SESSION_SAVE_DEBOUNCE);
        assert_eq!(test.saved_panes(), Some(1));

        let pane_id = test.panes()[0];
        test.app.handle_internal_event(AppEvent::PaneDied {
            pane_id,
            interrupted: false,
        });
        test.app.finish_session_persistence();

        assert_eq!(test.saved_panes(), None);
    }

    #[test]
    fn user_change_after_a_killed_pane_is_saved() {
        let mut test = TestApp::new("resumed", 3);
        let panes = test.panes();
        test.kill(panes[0]);
        assert_eq!(test.saved_panes(), Some(3));

        test.app.state.session_dirty = true;
        test.app.sync_session_save_schedule();
        test.kill(panes[1]);
        assert_eq!(test.saved_panes(), Some(2));
    }

    #[test]
    fn killed_pane_is_dropped_from_the_saved_session_after_the_hold() {
        let mut test = TestApp::new("expired", 2);
        let pane_id = test.panes()[0];
        test.run_due_saves(Duration::ZERO);
        test.kill(pane_id);
        test.run_due_saves(INTERRUPTED_HOLD / 2);
        assert_eq!(test.saved_panes(), Some(2));

        test.run_due_saves(INTERRUPTED_HOLD * 2);
        assert_eq!(test.saved_panes(), Some(1));
    }

    #[test]
    fn nothing_is_saved_after_the_final_save() {
        let mut test = TestApp::new("frozen", 2);
        test.app.finish_session_persistence();
        assert_eq!(test.saved_panes(), Some(2));

        for pane_id in test.panes() {
            test.app.handle_internal_event(AppEvent::PaneDied {
                pane_id,
                interrupted: false,
            });
        }
        test.app.sync_session_save_schedule();
        test.run_due_saves(Duration::from_secs(3600));
        test.app.finish_session_persistence();

        assert_eq!(test.saved_panes(), Some(2));
    }

    #[test]
    fn periodic_save_picks_up_changes_that_are_not_marked() {
        let mut test = TestApp::new("periodic", 1);
        test.app.finish_session_persistence();
        test.app.persistence.finished = false;
        test.run_due_saves(Duration::ZERO);

        test.app.state.sessions[0].tabs[0].custom_name = Some("renamed".to_string());
        test.run_due_saves(PERIODIC_SAVE_INTERVAL * 2);

        let saved = crate::persist::load().unwrap().snapshot;
        assert_eq!(saved.tabs[0].custom_name.as_deref(), Some("renamed"));
    }
}
