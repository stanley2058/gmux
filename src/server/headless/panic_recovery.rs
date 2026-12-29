//! Keeps the server alive when its main loop panics.
//!
//! The server owns every shell, so unwinding out of the loop would kill them
//! all. A panic instead costs the event or the frame that caused it.
//!
//! Continuing is sound because panics only leave Rust data half updated, never
//! invalid, and none can unwind through libghostty. What can be left behind is
//! an inconsistent UI, so frames are rebuilt from scratch after a panic, and a
//! second panic in quick succession also closes whatever overlay, drag or
//! selection was active. When panics keep coming the state itself is damaged:
//! the session is saved and the server exits.

use std::collections::VecDeque;
use std::io;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::{Duration, Instant};

use tracing::error;

use super::HeadlessServer;

const PANIC_WINDOW: Duration = Duration::from_secs(10);
/// Each event panic consumes its event, so a held key that keeps panicking gets
/// more room than a frame that cannot be drawn.
const MAX_EVENT_PANICS: usize = 32;
const MAX_RENDER_PANICS: usize = 8;

const MIN_RENDER_RETRY_DELAY: Duration = Duration::from_millis(100);
const MAX_RENDER_RETRY_DELAY: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PanicPhase {
    Events,
    Render,
}

#[derive(Debug, PartialEq, Eq)]
enum PanicResponse {
    Continue,
    ResetUi,
    GiveUp,
}

/// Recent main-loop panics, and when the next frame may be tried after one.
#[derive(Debug, Default)]
pub(super) struct PanicHistory {
    events: VecDeque<Instant>,
    renders: VecDeque<Instant>,
    render_retry: Option<RenderRetry>,
}

#[derive(Clone, Copy, Debug)]
struct RenderRetry {
    at: Instant,
    delay: Duration,
}

impl PanicHistory {
    fn record(&mut self, phase: PanicPhase, now: Instant) -> PanicResponse {
        for panics in [&mut self.events, &mut self.renders] {
            while panics
                .front()
                .is_some_and(|at| now.duration_since(*at) >= PANIC_WINDOW)
            {
                panics.pop_front();
            }
        }
        match phase {
            PanicPhase::Events => self.events.push_back(now),
            PanicPhase::Render => {
                self.renders.push_back(now);
                let delay = self.render_retry.map_or(MIN_RENDER_RETRY_DELAY, |retry| {
                    (retry.delay * 2).min(MAX_RENDER_RETRY_DELAY)
                });
                self.render_retry = Some(RenderRetry {
                    at: now + delay,
                    delay,
                });
            }
        }
        if self.events.len() >= MAX_EVENT_PANICS || self.renders.len() >= MAX_RENDER_PANICS {
            PanicResponse::GiveUp
        } else if self.events.len() + self.renders.len() >= 2 {
            PanicResponse::ResetUi
        } else {
            PanicResponse::Continue
        }
    }

    pub(super) fn render_succeeded(&mut self) {
        self.render_retry = None;
    }

    /// When the next frame may be tried, if that is still ahead.
    pub(super) fn render_blocked_until(&self, now: Instant) -> Option<Instant> {
        self.render_retry
            .map(|retry| retry.at)
            .filter(|retry_at| *retry_at > now)
    }
}

/// Runs `work`, or returns `None` if it panicked. The panic hook has reported
/// the panic by then.
pub(super) fn catch<T>(work: impl FnOnce() -> T) -> Option<T> {
    catch_unwind(AssertUnwindSafe(work)).ok()
}

impl HeadlessServer {
    /// Whether the state may still be damaged by a recent panic.
    pub(super) fn is_recovering_from_panic(&self) -> bool {
        self.recovering_until
            .is_some_and(|until| Instant::now() < until)
    }

    /// Prepares the loop to continue after a panic, or fails once the server
    /// has been shut down because panics keep coming.
    pub(super) fn recover_from_panic(
        &mut self,
        history: &mut PanicHistory,
        phase: PanicPhase,
    ) -> io::Result<()> {
        let now = Instant::now();
        // A session saved while recovering may already hold damaged state.
        let session_is_sound = !self.is_recovering_from_panic();
        let response = history.record(phase, now);
        self.recovering_until = Some(now + PANIC_WINDOW);
        error!(?phase, ?response, "recovering from a main loop panic");
        if !self.app.no_session && session_is_sound {
            catch(crate::persist::keep_session_before_panic_recovery);
        }
        match response {
            PanicResponse::Continue => {}
            PanicResponse::ResetUi => self.reset_transient_ui(),
            PanicResponse::GiveUp => {
                self.shut_down_after_panics();
                return Err(io::Error::other(format!(
                    "server stopped after repeated panics; see {}",
                    crate::server::crash_report::crash_file_path().display()
                )));
            }
        }
        self.last_app_frame = None;
        self.app.full_redraw_pending = true;
        for client in self.clients.values_mut() {
            client.request_full_redraw();
        }
        Ok(())
    }

    fn reset_transient_ui(&mut self) {
        let state = &mut self.app.state;
        state.mode = state.terminal_or_navigate_mode();
        state.context_menu = None;
        state.drag = None;
        state.tab_press = None;
        state.selection = None;
        state.selection_autoscroll = None;
        state.selection_viewport_pin = None;
        state.right_click_passthrough = None;
        state.copy_mode = None;
        state.copy_mode_search = Default::default();
        state.copy_feedback = None;
        state.navigator = Default::default();
        state.keybind_help.scroll = 0;
        state.settings.edit = None;
        state.toast = None;
        state.creating_new_tab = false;
        state.requested_new_tab_name = None;
        state.rename_pane_target = None;
        state.tab_scroll = 0;
        state.pane_panel_scroll = 0;
        state.mobile_switcher_scroll = 0;
    }

    /// Every step is guarded on its own, so damaged state in one does not skip
    /// the others.
    fn shut_down_after_panics(&mut self) {
        error!("too many main loop panics, saving the session and exiting");
        catch(|| {
            // Saving without a session deletes the saved one. After a crash an
            // empty state is more likely damage than intent.
            let has_tabs = self
                .app
                .state
                .session()
                .is_some_and(|session| !session.tabs.is_empty());
            if has_tabs {
                self.app.finish_session_persistence();
            } else {
                self.app.release_session_files();
                self.app.no_session = true;
            }
        });
        catch(|| self.initiate_shutdown());
        self.shutting_down = true;
        catch(|| self.complete_shutdown());
    }

    /// Runs a live handoff so that a panic in it either gives the panes back to
    /// this server or leaves them to the new one, never to both.
    pub(super) fn perform_guarded_live_handoff(
        &mut self,
        params: crate::api::schema::ServerLiveHandoffParams,
    ) -> io::Result<()> {
        self.handoff_committed = false;
        match catch(|| self.perform_live_handoff(params)) {
            Some(result) => result,
            None => self.recover_from_handoff_panic(),
        }
    }

    #[cfg(unix)]
    fn recover_from_handoff_panic(&mut self) -> io::Result<()> {
        if self.handoff_committed {
            error!("live handoff panicked after the new server took over, exiting");
            for (_, runtime) in self.app.terminal_runtimes.drain_for_handoff() {
                runtime.preserve_for_handoff();
            }
            self.shutting_down = true;
            self.app.state.should_quit = true;
            self.app.no_session = true;
            return Ok(());
        }

        // Dropping the handoff connection has told the new server to give up.
        let sockets_removed = crate::ipc::socket_file_identity(&self.client_socket_path)
            .map_or(true, |identity| identity != self.client_socket_identity);
        if sockets_removed {
            if let Err(err) = self.wait_then_restore_public_sockets_after_failed_handoff() {
                error!(err = %err, "failed to restore public sockets after a handoff panic");
            }
        }
        let terminal_ids = self
            .app
            .terminal_runtimes
            .iter()
            .map(|(terminal_id, _)| terminal_id.clone())
            .collect::<Vec<_>>();
        self.rollback_handoff_before_commit(
            &crate::server::handoff::handoff_socket_path(),
            &terminal_ids,
        );
        Err(io::Error::other(
            "live handoff panicked and was rolled back",
        ))
    }

    #[cfg(not(unix))]
    fn recover_from_handoff_panic(&mut self) -> io::Result<()> {
        Err(io::Error::other("live handoff panicked"))
    }
}

/// Panics that tests ask the main loop to raise.
#[cfg(test)]
#[derive(Debug, Default)]
pub(super) struct InjectedPanics {
    pub(super) events: u32,
    pub(super) renders: u32,
    /// Raised after the next frame that does not panic.
    pub(super) quit_once_rendered: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
}

#[cfg(test)]
impl InjectedPanics {
    pub(super) fn on_events(&mut self) {
        if let Some(left) = self.events.checked_sub(1) {
            self.events = left;
            panic!("injected event panic");
        }
    }

    pub(super) fn on_render(&mut self) {
        if let Some(left) = self.renders.checked_sub(1) {
            self.renders = left;
            panic!("injected render panic");
        }
        if let Some(quit) = &self.quit_once_rendered {
            quit.store(true, std::sync::atomic::Ordering::Release);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_panics_never_give_up() {
        let mut history = PanicHistory::default();
        let mut now = Instant::now();

        for _ in 0..200 {
            assert_eq!(
                history.record(PanicPhase::Render, now),
                PanicResponse::Continue
            );
            history.render_succeeded();
            now += PANIC_WINDOW;
        }
    }

    #[test]
    fn repeated_render_panics_back_off_then_give_up() {
        let mut history = PanicHistory::default();
        let start = Instant::now();
        let mut now = start;
        let mut responses = Vec::new();

        while responses.last() != Some(&PanicResponse::GiveUp) {
            responses.push(history.record(PanicPhase::Render, now));
            let retry_at = history.render_blocked_until(now).unwrap();
            assert!(retry_at - now >= MIN_RENDER_RETRY_DELAY);
            assert!(retry_at - now <= MAX_RENDER_RETRY_DELAY);
            now = retry_at;
            assert_eq!(history.render_blocked_until(now), None);
        }

        assert_eq!(responses.len(), MAX_RENDER_PANICS);
        assert_eq!(responses[0], PanicResponse::Continue);
        assert_eq!(responses[1], PanicResponse::ResetUi);
        assert!(now - start < PANIC_WINDOW);
    }

    #[test]
    fn successful_frame_resets_the_retry_delay() {
        let mut history = PanicHistory::default();
        let now = Instant::now();
        history.record(PanicPhase::Render, now);
        history.record(PanicPhase::Render, now);

        history.render_succeeded();
        assert_eq!(history.render_blocked_until(now), None);
        history.record(PanicPhase::Render, now);

        assert_eq!(
            history.render_blocked_until(now),
            Some(now + MIN_RENDER_RETRY_DELAY)
        );
    }

    #[test]
    fn handoff_panic_before_the_commit_keeps_this_server_running() {
        let mut server = crate::server::headless::tests::test_headless_server();
        server.handoff_in_progress = true;

        let result = server.recover_from_handoff_panic();

        assert!(result.is_err());
        assert!(!server.handoff_in_progress);
        assert!(!server.shutting_down);
    }

    #[test]
    fn handoff_panic_after_the_commit_leaves_the_panes_to_the_new_server() {
        let mut server = crate::server::headless::tests::test_headless_server();
        server.handoff_in_progress = true;
        server.handoff_committed = true;
        server.app.no_session = false;

        let result = server.recover_from_handoff_panic();

        assert!(result.is_ok());
        assert!(server.shutting_down);
        assert!(
            server.app.no_session,
            "the new server owns the saved session"
        );
    }
}
