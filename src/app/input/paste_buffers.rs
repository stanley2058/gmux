//! The paste buffer picker.

use crossterm::event::{KeyCode, KeyEvent, MouseButton, MouseEvent, MouseEventKind};
use ratatui::layout::Position;
use tokio::sync::mpsc::error::TrySendError;

use super::modal::leave_modal;
use crate::app::{state::Mode, App, AppState};

const WHEEL_ROWS: isize = 3;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct PasteBufferPicker {
    pub(crate) selected: usize,
    pub(crate) scroll: usize,
}

impl App {
    pub(crate) fn handle_paste_buffer_key(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Up | KeyCode::Char('k') => self.state.move_paste_buffer_selection(-1),
            KeyCode::Down | KeyCode::Char('j') => self.state.move_paste_buffer_selection(1),
            KeyCode::Home | KeyCode::Char('g') => {
                self.state.move_paste_buffer_selection(isize::MIN)
            }
            KeyCode::End | KeyCode::Char('G') => self.state.move_paste_buffer_selection(isize::MAX),
            KeyCode::Enter => self.paste_selected_buffer(),
            KeyCode::Char('d') | KeyCode::Delete => self.state.delete_selected_paste_buffer(),
            KeyCode::Esc | KeyCode::Char('q') => leave_modal(&mut self.state),
            _ => {}
        }
    }

    pub(super) fn handle_paste_buffer_mouse(&mut self, mouse: MouseEvent) {
        let layout = crate::ui::paste_buffer_picker_layout(self.state.screen_rect());
        let Some(layout) = layout else {
            if matches!(mouse.kind, MouseEventKind::Down(_)) {
                leave_modal(&mut self.state);
            }
            return;
        };
        let position = Position::new(mouse.column, mouse.row);
        let row = layout
            .list
            .contains(position)
            .then(|| self.state.paste_buffer_picker.scroll + usize::from(mouse.row - layout.list.y))
            .filter(|index| *index < self.state.paste_buffers.len());
        match mouse.kind {
            MouseEventKind::Moved => {
                if let Some(index) = row {
                    self.state.paste_buffer_picker.selected = index;
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                if let Some(index) = row {
                    self.state.paste_buffer_picker.selected = index;
                    self.paste_selected_buffer();
                } else if layout.paste.contains(position) {
                    self.paste_selected_buffer();
                } else if layout.delete.contains(position) {
                    self.state.delete_selected_paste_buffer();
                } else if layout.close.contains(position) || !layout.popup.contains(position) {
                    leave_modal(&mut self.state);
                }
            }
            MouseEventKind::ScrollUp => self.state.move_paste_buffer_selection(-WHEEL_ROWS),
            MouseEventKind::ScrollDown => self.state.move_paste_buffer_selection(WHEEL_ROWS),
            _ => {}
        }
    }

    fn paste_selected_buffer(&mut self) {
        let Some(text) = self
            .state
            .paste_buffers
            .nth(self.state.paste_buffer_picker.selected)
            .map(|buffer| buffer.text.clone())
        else {
            return;
        };
        leave_modal(&mut self.state);
        self.paste_into_focused_pane(&text);
    }

    /// Paste without waiting for the pane. Returns whether it took the text.
    pub(crate) fn paste_into_focused_pane(&mut self, text: &str) -> bool {
        let Some(pane_id) = self.state.session().and_then(|ws| ws.focused_pane_id()) else {
            return false;
        };
        let Some(runtime) = self
            .state
            .focused_runtime_in_session(&self.terminal_runtimes)
        else {
            return false;
        };
        match runtime.try_send_bytes(bytes::Bytes::from(runtime.paste_payload(text))) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.show_refused_input_feedback();
                return false;
            }
            Err(TrySendError::Closed(_)) => return false,
        }
        self.send_to_synchronized_panes(|runtime| runtime.paste_payload(text).into_bytes());
        self.arm_input_render_bypass(pane_id);
        true
    }
}

impl AppState {
    pub(crate) fn open_paste_buffer_picker(&mut self) {
        self.paste_buffer_picker = PasteBufferPicker::default();
        self.mode = Mode::PasteBuffers;
    }

    fn move_paste_buffer_selection(&mut self, rows: isize) {
        let last = self.paste_buffers.len().saturating_sub(1);
        let height = crate::ui::paste_buffer_picker_layout(self.screen_rect())
            .map_or(1, |layout| usize::from(layout.list.height).max(1));
        let picker = &mut self.paste_buffer_picker;
        picker.selected = picker.selected.saturating_add_signed(rows).min(last);
        picker.scroll = picker
            .scroll
            .min(picker.selected)
            .max((picker.selected + 1).saturating_sub(height));
    }

    fn delete_selected_paste_buffer(&mut self) {
        let name = self
            .paste_buffers
            .nth(self.paste_buffer_picker.selected)
            .map(|buffer| buffer.name.clone());
        if let Some(name) = name {
            self.delete_paste_buffer(&name);
        }
    }

    pub(crate) fn delete_paste_buffer(&mut self, name: &str) {
        self.paste_buffers.remove(name);
        self.move_paste_buffer_selection(0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Workspace;
    use crossterm::event::KeyModifiers;
    use ratatui::{backend::TestBackend, layout::Rect, Terminal};

    fn app_with_buffers(count: usize) -> (App, tokio::sync::mpsc::Receiver<bytes::Bytes>) {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.sessions = vec![Workspace::test_new("s")];
        app.state.active_session = Some(0);
        app.state.ensure_test_terminals();
        app.state.view.terminal_area = Rect::new(0, 0, 80, 24);
        let pane = app.state.sessions[0].tabs[0].root_pane;
        let terminal = app.state.sessions[0].terminal_id(pane).unwrap().clone();
        let (runtime, sent) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        app.terminal_runtimes.insert(terminal, runtime);
        for index in 0..count {
            app.state
                .paste_buffers
                .record_copy(format!("text {index}").as_bytes());
        }
        app.state.open_paste_buffer_picker();
        (app, sent)
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_paste_buffer_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn mouse(app: &mut App, kind: MouseEventKind, rect: Rect, row: u16) {
        app.handle_mouse(MouseEvent {
            kind,
            column: rect.x,
            row: rect.y + row,
            modifiers: KeyModifiers::NONE,
        });
    }

    fn picker_rects() -> (Rect, Rect, Rect) {
        let layout = crate::ui::paste_buffer_picker_layout(Rect::new(0, 0, 80, 24)).unwrap();
        (layout.list, layout.delete, layout.close)
    }

    fn drawn(app: &App) -> String {
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal
            .draw(|frame| crate::ui::render(&app.state, frame))
            .unwrap();
        terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[tokio::test]
    async fn keys_pick_delete_and_paste() {
        let (mut app, mut sent) = app_with_buffers(3);
        press(&mut app, KeyCode::Down);
        press(&mut app, KeyCode::Char('d'));
        assert_eq!(app.state.paste_buffers.len(), 2);
        press(&mut app, KeyCode::Enter);
        assert_eq!(sent.recv().await.unwrap(), "text 0");
        assert_eq!(app.state.mode, Mode::Terminal);
    }

    #[tokio::test]
    async fn long_lists_scroll_to_the_selection() {
        let (mut app, _sent) = app_with_buffers(40);
        assert!(drawn(&app).contains("text 39"));
        press(&mut app, KeyCode::End);
        let height = usize::from(picker_rects().0.height);
        assert_eq!(app.state.paste_buffer_picker.selected, 39);
        assert_eq!(app.state.paste_buffer_picker.scroll, 40 - height);
        assert!(drawn(&app).contains("text 0"));
        press(&mut app, KeyCode::Up);
        assert_eq!(app.state.paste_buffer_picker.scroll, 40 - height);
        press(&mut app, KeyCode::Home);
        assert_eq!(app.state.paste_buffer_picker.scroll, 0);
    }

    #[tokio::test]
    async fn mouse_can_do_everything_the_keys_can() {
        let click = MouseEventKind::Down(MouseButton::Left);
        let (list, delete, close) = picker_rects();
        let (mut app, mut sent) = app_with_buffers(3);
        mouse(&mut app, MouseEventKind::Moved, list, 1);
        mouse(&mut app, click, delete, 0);
        assert_eq!(app.state.paste_buffers.len(), 2);
        mouse(&mut app, click, list, 1);
        assert_eq!(sent.recv().await.unwrap(), "text 0");

        app.state.open_paste_buffer_picker();
        mouse(&mut app, click, list, 2);
        assert_eq!(app.state.mode, Mode::PasteBuffers, "an empty row");
        mouse(&mut app, click, close, 0);
        assert_eq!(app.state.mode, Mode::Terminal);
        assert!(sent.try_recv().is_err());
    }

    #[tokio::test]
    async fn hovering_another_row_requests_a_render() {
        let (mut app, _sent) = app_with_buffers(3);
        let (list, ..) = picker_rects();
        let mut hover = |row| {
            let event = MouseEvent {
                kind: MouseEventKind::Moved,
                column: list.x,
                row: list.y + row,
                modifiers: KeyModifiers::NONE,
            };
            app.route_client_events(vec![crate::raw_input::RawInputEvent::Mouse(event)], true)
                .visual_change
        };
        assert!(hover(1));
        assert!(!hover(1));
        assert!(hover(2));
    }

    #[tokio::test]
    async fn a_pane_that_reads_nothing_refuses_the_paste_visibly() {
        let (mut app, _sent) = app_with_buffers(1);
        let accepted = (0..10_000)
            .take_while(|_| app.paste_into_focused_pane("text"))
            .count();
        assert!(accepted < 10_000);
        assert!(app.state.copy_feedback.is_some());
    }

    #[tokio::test]
    async fn empty_picker_only_closes() {
        let (mut app, mut sent) = app_with_buffers(0);
        assert!(drawn(&app).contains("nothing was copied yet"));
        for code in [KeyCode::Down, KeyCode::Char('d'), KeyCode::Enter] {
            press(&mut app, code);
        }
        assert_eq!(app.state.mode, Mode::PasteBuffers);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.state.mode, Mode::Terminal);
        assert!(sent.try_recv().is_err());
    }
}
