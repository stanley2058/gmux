use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};

use crate::{
    app::{App, Mode},
    input::TerminalKey,
    layout::PaneId,
};

/// More keys than anyone holds at once. The limit only matters for hosts that
/// never report releases.
const MAX_HELD_KEYS: usize = 16;

/// Keys whose press gmux has seen, and the pane that received the press. A
/// release must reach the same pane, and none if gmux used the press itself.
#[derive(Default)]
pub(crate) struct HeldKeys(Vec<(KeyCode, Option<PaneId>)>);

impl HeldKeys {
    pub(crate) fn press(&mut self, key: &TerminalKey, pane: Option<PaneId>) {
        self.take(key);
        if self.0.len() == MAX_HELD_KEYS {
            self.0.remove(0);
        }
        self.0.push((identity(key.code), pane));
    }

    fn take_modifiers(&mut self) -> Vec<(KeyCode, PaneId)> {
        let modifiers = self
            .0
            .extract_if(.., |(code, _)| is_state_key(*code))
            .collect::<Vec<_>>();
        modifiers
            .into_iter()
            .filter_map(|(code, pane)| Some((code, pane?)))
            .collect()
    }

    fn take(&mut self, key: &TerminalKey) -> Option<Option<PaneId>> {
        // The press of a shifted key can arrive as plain text while its release
        // names the unshifted key.
        let shifted = key
            .shifted_codepoint
            .and_then(char::from_u32)
            .map(|c| identity(KeyCode::Char(c)));
        let code = identity(key.code);
        let index = self
            .0
            .iter()
            .position(|(held, _)| *held == code || Some(*held) == shifted)?;
        Some(self.0.remove(index).1)
    }
}

/// The key without the parts that a modifier can change while it is held.
fn identity(code: KeyCode) -> KeyCode {
    match code {
        KeyCode::Char(c) => KeyCode::Char(c.to_ascii_lowercase()),
        KeyCode::BackTab => KeyCode::Tab,
        code => code,
    }
}

/// Modifier and lock keys. They only reach gmux while a program asked for all
/// keys, and must not end a selection or a mode.
fn is_state_key(code: KeyCode) -> bool {
    matches!(
        code,
        KeyCode::Modifier(_) | KeyCode::CapsLock | KeyCode::NumLock | KeyCode::ScrollLock
    )
}

/// Result of offering a key event to the pass-through path.
pub(crate) enum PassThrough {
    /// The event is an ordinary key press or repeat.
    NotApplicable,
    Forwarded {
        terminal_id: String,
    },
    Dropped,
}

impl App {
    /// Handles the key events that never trigger a gmux binding: releases,
    /// modifiers and locks. Panes that did not ask for them see nothing.
    pub(crate) fn pass_through_key_event(&mut self, key: TerminalKey) -> PassThrough {
        let focused = (self.state.mode == Mode::Terminal)
            .then(|| self.state.session()?.focused_pane_id())
            .flatten();
        let pane = if key.kind == KeyEventKind::Release {
            self.suppressed_repeat_keys
                .remove(&(key.code, key.modifiers));
            self.held_keys.take(&key).unwrap_or(focused)
        } else if is_state_key(key.code) {
            let pane = focused;
            if key.kind == KeyEventKind::Press {
                self.held_keys.press(&key, pane);
            }
            pane
        } else {
            return PassThrough::NotApplicable;
        };
        if pane.is_some() && pane == focused {
            self.send_to_synchronized_panes(|runtime| runtime.encode_terminal_key(key));
        }
        pane.and_then(|pane| self.send_key_unnoticed(pane, key))
            .map_or(PassThrough::Dropped, |terminal_id| PassThrough::Forwarded {
                terminal_id,
            })
    }

    /// Outside terminal mode the outer terminal stops reporting modifiers, so
    /// the panes that saw one pressed would never see it released.
    pub(crate) fn release_modifiers_after_mode_change(&mut self, previous_mode: Mode) {
        if previous_mode != Mode::Terminal || self.state.mode == Mode::Terminal {
            return;
        }
        for (code, pane) in self.held_keys.take_modifiers() {
            let release =
                TerminalKey::new(code, KeyModifiers::empty()).with_kind(KeyEventKind::Release);
            self.send_to_synchronized_panes(|runtime| runtime.encode_terminal_key(release));
            self.send_key_unnoticed(pane, release);
        }
    }

    fn send_key_unnoticed(&self, pane: PaneId, key: TerminalKey) -> Option<String> {
        let runtime = self.state.runtime_for_pane(&self.terminal_runtimes, pane)?;
        let bytes = runtime.encode_terminal_key(key);
        if bytes.is_empty() || runtime.try_send_bytes(bytes.into()).is_err() {
            return None;
        }
        self.state
            .sessions
            .iter()
            .find_map(|session| session.terminal_id(pane))
            .map(ToString::to_string)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::input::app_for_mouse_test;
    use crate::terminal::TerminalRuntime;
    use crate::workspace::Workspace;
    use bytes::Bytes;
    use tokio::sync::mpsc::Receiver;

    fn app_with_pane(setup: &[u8]) -> (App, Receiver<Bytes>) {
        let mut app = app_for_mouse_test();
        let mut session = Workspace::test_new("test");
        let pane = session.tabs[0].root_pane;
        let (runtime, rx) = TerminalRuntime::test_with_channel(80, 24);
        runtime.test_process_pty_bytes(setup);
        session.tabs[0].runtimes.insert(pane, runtime);
        app.state.sessions = vec![session];
        app.state.active_session = Some(0);
        app.state.selected_session = 0;
        app.state.mode = Mode::Terminal;
        (app, rx)
    }

    fn received(rx: &mut Receiver<Bytes>) -> String {
        let mut all = Vec::new();
        while let Ok(bytes) = rx.try_recv() {
            all.extend_from_slice(&bytes);
        }
        all.escape_ascii().to_string()
    }

    #[tokio::test]
    async fn modifier_is_released_when_the_prefix_ends_its_reports() {
        let (mut app, mut rx) = app_with_pane(b"\x1b[>11u");
        app.route_client_input(b"\x1b[57442;5u".to_vec());
        assert_eq!(received(&mut rx), "\\x1b[57442;5u");

        app.route_client_input(b"\x1b[98;5u".to_vec());
        assert_eq!(app.state.mode, Mode::Prefix);
        assert_eq!(received(&mut rx), "\\x1b[57442;1:3u");
        app.route_client_input(b"\x1b[57442;1:3u".to_vec());
        assert_eq!(received(&mut rx), "");
    }

    #[tokio::test]
    async fn prefix_sent_to_the_pane_is_released_there() {
        let (mut app, mut rx) = app_with_pane(b"\x1b[>3u");
        for _ in 0..2 {
            app.route_client_input(b"\x1b[98;5u".to_vec());
            app.route_client_input(b"\x1b[98;5:3u".to_vec());
        }
        assert_eq!(received(&mut rx), "\\x1b[98;5u\\x1b[98;5:3u");
    }

    #[tokio::test]
    async fn releases_reach_only_panes_that_asked() {
        for (setup, expected) in [
            (&b""[..], "a"),
            (b"\x1b[>1u", "a"),
            (b"\x1b[>3u", "a\\x1b[97;1:3u"),
        ] {
            let (mut app, mut rx) = app_with_pane(setup);
            app.route_client_input(b"a\x1b[97;1:3u".to_vec());
            assert_eq!(received(&mut rx), expected);
        }
    }

    #[tokio::test]
    async fn releases_reach_synchronized_panes_that_asked() {
        let (mut app, mut focused_rx) = app_with_pane(b"");
        let session = &mut app.state.sessions[0];
        let focused = session.tabs[0].root_pane;
        let other = session.test_split(ratatui::layout::Direction::Vertical);
        session.tabs[0].layout.focus_pane(focused);
        session.tabs[0].synchronized = true;
        let (runtime, mut other_rx) = TerminalRuntime::test_with_channel(80, 24);
        runtime.test_process_pty_bytes(b"\x1b[>3u");
        let terminal_id = session.terminal_id(other).cloned().unwrap();
        app.terminal_runtimes.insert(terminal_id, runtime);

        app.route_client_input(b"a\x1b[97;1:3u".to_vec());
        assert_eq!(received(&mut focused_rx), "a");
        assert_eq!(received(&mut other_rx), "a\\x1b[97;1:3u");
    }

    #[tokio::test]
    async fn release_of_a_key_that_gmux_used_is_dropped() {
        let (mut app, mut rx) = app_with_pane(b"\x1b[>3u");
        // ctrl+b is the default prefix, and esc returns to the terminal.
        app.route_client_input(b"\x1b[98;5u".to_vec());
        assert_eq!(app.state.mode, Mode::Prefix);
        app.route_client_input(b"\x1b[98;5:3u\x1b[27u".to_vec());
        assert_eq!(app.state.mode, Mode::Terminal);
        app.route_client_input(b"\x1b[27;1:3u".to_vec());
        assert_eq!(received(&mut rx), "");
    }

    #[tokio::test]
    async fn release_never_runs_a_binding() {
        let (mut app, mut rx) = app_with_pane(b"\x1b[>3u");
        app.route_client_input(b"\x1b[98;5:3u".to_vec());
        assert_eq!(app.state.mode, Mode::Terminal);
        assert_eq!(received(&mut rx), "\\x1b[98;5:3u");
    }

    #[tokio::test]
    async fn release_reaches_the_pane_that_got_the_press() {
        let (mut app, mut rx) = app_with_pane(b"\x1b[>11u");
        app.route_client_input(b"\x1b[57442;5u".to_vec());
        app.route_client_input(b"\x1b[98;5u\x1b[98;5:3u\x1b[57442;1:3u".to_vec());
        assert_eq!(app.state.mode, Mode::Prefix);
        assert_eq!(received(&mut rx), "\\x1b[57442;5u\\x1b[57442;1:3u");
    }

    #[tokio::test]
    async fn modifier_keys_do_not_end_prefix_mode() {
        let (mut app, mut rx) = app_with_pane(b"\x1b[>8u");
        app.route_client_input(b"\x1b[98;5u\x1b[57441;2u".to_vec());
        assert_eq!(app.state.mode, Mode::Prefix);
        assert_eq!(received(&mut rx), "");
    }

    #[test]
    fn shifted_release_matches_a_press_sent_as_text() {
        let mut held = HeldKeys::default();
        let pane = PaneId::alloc();
        let parse = |sequence| crate::input::parse_terminal_key_sequence(sequence).unwrap();
        held.press(&parse("!"), Some(pane));
        assert_eq!(held.take(&parse("\x1b[49:33;2:3u")), Some(Some(pane)));
        held.press(&parse("A"), None);
        assert_eq!(held.take(&parse("\x1b[97;1:3u")), Some(None));
        for c in 'a'..='z' {
            held.press(
                &TerminalKey::from(crossterm::event::KeyEvent::from(KeyCode::Char(c))),
                None,
            );
        }
        assert_eq!(held.0.len(), MAX_HELD_KEYS);
    }
}
