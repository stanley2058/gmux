//! Applies server messages that show something: frames, images, notifications,
//! and clipboard writes.

use std::sync::Arc;

use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::queue;
use tracing::{debug, warn};

use super::output::{ClientOutput, SemanticFrame};
use super::worker::Worker;
use super::ClientLoopEvent;
use crate::host_state::HostState;
use crate::protocol::{FrameData, FrameUpdate, NotifyKind, ServerMessage};

/// Turns server messages into terminal output, on the thread that reads them.
pub(super) struct Presenter {
    output: ClientOutput,
    clipboard: Worker,
    notifications: Worker,
    /// Last semantic frame and its sequence number, the base for the next update.
    frame: Option<(u64, Arc<FrameData>)>,
    /// Whether the server was asked for a full frame that did not arrive yet.
    awaiting_full_frame: bool,
    mouse_capture_active: bool,
    host_state: HostState,
}

impl Presenter {
    pub(super) fn new(output: ClientOutput, clipboard: Worker, mouse_capture_active: bool) -> Self {
        Self {
            output,
            clipboard,
            notifications: Worker::spawn("notifications"),
            frame: None,
            awaiting_full_frame: false,
            mouse_capture_active,
            host_state: HostState::default(),
        }
    }

    /// Handles `message`, or returns what the main loop has to do about it.
    ///
    /// Waits while the terminal is too slow to take more output.
    pub(super) fn handle(&mut self, message: ServerMessage) -> Option<ClientLoopEvent> {
        match message {
            ServerMessage::Frame(update) => return self.show_update(update),
            ServerMessage::Terminal(frame) => self.output.terminal_frame(frame),
            ServerMessage::Graphics { bytes } => self.output.graphics(bytes),
            ServerMessage::Notify { kind, message } => self.notify(kind, message),
            ServerMessage::Clipboard { data } => self.copy(&data),
            ServerMessage::MouseCapture { enabled } => self.set_mouse_capture(enabled),
            ServerMessage::Bell => self.output.control(b"\x07".to_vec()),
            ServerMessage::QueryHostColors => {
                let cursor_color_changed = self.host_state.cursor_color.is_some();
                let query = crate::terminal_theme::color_query(cursor_color_changed);
                self.output.control(query.into_bytes());
            }
            ServerMessage::HostState(state) => self.apply_host_state(state),
            message => return Some(ClientLoopEvent::ServerMessage(message)),
        }
        None
    }

    fn show_update(&mut self, update: FrameUpdate) -> Option<ClientLoopEvent> {
        let base = self.frame.as_ref().map(|(seq, frame)| (*seq, &**frame));
        let Ok(frame) = update.apply(base) else {
            warn!(
                seq = update.seq,
                "frame update does not match the current frame"
            );
            return (!std::mem::replace(&mut self.awaiting_full_frame, true))
                .then_some(ClientLoopEvent::FrameOutOfSync);
        };
        self.awaiting_full_frame = false;
        let frame = Arc::new(frame);
        self.frame = Some((update.seq, frame.clone()));
        self.output.semantic_frame(SemanticFrame {
            frame,
            graphics: update.graphics,
            images_shown: update.images_shown,
            changed_cells: update.rows.iter().map(|row| row.cells.len()).sum(),
            debug_timing: update.debug_timing,
        });
        None
    }

    fn set_mouse_capture(&mut self, enabled: bool) {
        if enabled == self.mouse_capture_active {
            return;
        }
        self.mouse_capture_active = enabled;
        let mut bytes = Vec::new();
        let written = if enabled {
            queue!(bytes, EnableMouseCapture)
        } else {
            queue!(bytes, DisableMouseCapture)
        };
        if let Err(err) = written {
            warn!(err = %err, "failed to encode mouse capture change");
        }
        self.output.control(bytes);
    }

    fn apply_host_state(&mut self, state: HostState) {
        let mut bytes = Vec::new();
        state.write_change(&self.host_state, &mut bytes);
        self.host_state = state;
        self.output.control(bytes);
    }

    fn notify(&self, kind: NotifyKind, message: String) {
        debug!(?kind, message, "received notification from server");
        match kind {
            NotifyKind::Toast => {
                let (title, body) = crate::terminal_notify::split_message(&message);
                if let Some(sequence) = crate::terminal_notify::notification_sequence(title, body) {
                    self.output.control(sequence);
                }
            }
            NotifyKind::SystemToast => self.notifications.run(move || {
                let (title, body) = crate::terminal_notify::split_message(&message);
                if let Err(err) = crate::platform::show_desktop_notification(title, body) {
                    warn!(err = %err, "failed to emit system notification");
                }
            }),
        }
    }

    fn copy(&self, data: &str) {
        let Some(bytes) = decode_clipboard_payload(data) else {
            warn!("received invalid clipboard payload from server");
            return;
        };
        let output = self.output.clone();
        self.clipboard.run(move || {
            if let Some(sequence) = crate::selection::copy_to_clipboard(&bytes) {
                output.control(sequence.into_bytes());
            }
        });
    }
}

/// Decode a clipboard payload forwarded by the server.
fn decode_clipboard_payload(data: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(data).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::CellData;

    fn frame(text: &str) -> FrameData {
        let cells = text
            .chars()
            .map(|character| CellData::plain(&character.to_string()))
            .collect::<Vec<_>>();
        let width = cells.len() as u16;
        FrameData::from_cells(cells, width, 1)
    }

    #[test]
    fn decode_clipboard_payload_decodes_base64() {
        assert_eq!(decode_clipboard_payload("dGVzdA=="), Some(b"test".to_vec()));
    }

    #[test]
    fn decode_clipboard_payload_rejects_invalid_base64() {
        assert_eq!(decode_clipboard_payload("not-base64!!!"), None);
    }

    #[test]
    fn a_full_frame_is_requested_once_after_losing_sync() {
        let mut presenter = Presenter::new(ClientOutput::default(), Worker::spawn("test"), false);
        let (first, second) = (frame("ab"), frame("ac"));
        let unusable = FrameUpdate::new(2, Some((1, &first)), &second);
        assert!(matches!(
            presenter.handle(ServerMessage::Frame(unusable.clone())),
            Some(ClientLoopEvent::FrameOutOfSync)
        ));
        assert!(presenter
            .handle(ServerMessage::Frame(unusable.clone()))
            .is_none());

        let full = FrameUpdate::new(3, None, &second);
        assert!(presenter.handle(ServerMessage::Frame(full)).is_none());
        assert_eq!(*presenter.frame.as_ref().unwrap().1, second);
        assert!(presenter.handle(ServerMessage::Frame(unusable)).is_some());
    }
}
