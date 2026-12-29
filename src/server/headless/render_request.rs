//! Decides whether pending changes are worth a render, and how much to redraw.

use std::collections::HashSet;
use std::time::Instant;

use super::{ClientConnectionMode, HeadlessServer};
use crate::app::AppState;
use crate::layout::PaneId;

/// What became of an attempt to draw only the pane that received input.
pub(super) enum FocusedRender {
    Done,
    TryRetained,
    NeedsFull,
}

/// The panes attached clients can see.
pub(super) struct VisiblePanes<'a> {
    state: &'a AppState,
    has_app_client: bool,
    attached_terminals: Vec<&'a str>,
}

impl VisiblePanes<'_> {
    /// A pane that no tab holds counts as visible, so that its output is
    /// rendered once instead of staying pending.
    pub(super) fn contains(&self, pane_id: PaneId) -> bool {
        let shown_by_app = self
            .state
            .view
            .pane_infos
            .iter()
            .any(|info| info.id == pane_id);
        (self.has_app_client && (shown_by_app || self.terminal_of(pane_id).is_none()))
            || self.attached_directly(pane_id)
    }

    pub(super) fn attached_directly(&self, pane_id: PaneId) -> bool {
        !self.attached_terminals.is_empty()
            && self
                .terminal_of(pane_id)
                .is_none_or(|terminal| self.attached_terminals.contains(&terminal.as_str()))
    }

    fn terminal_of(&self, pane_id: PaneId) -> Option<String> {
        self.state
            .session_tab_entries()
            .find_map(|entry| entry.tab.panes.get(&pane_id))
            .map(|pane| pane.attached_terminal_id.to_string())
    }
}

impl HeadlessServer {
    pub(super) fn visible_panes(&self) -> VisiblePanes<'_> {
        let mut visible = VisiblePanes {
            state: &self.app.state,
            has_app_client: false,
            attached_terminals: Vec::new(),
        };
        for client in self
            .clients
            .values()
            .filter(|client| client.writer.is_some())
        {
            match &client.mode {
                ClientConnectionMode::TerminalAttach { terminal_id } => {
                    visible.attached_terminals.push(terminal_id);
                }
                ClientConnectionMode::App => visible.has_app_client |= client.is_full_app_client(),
            }
        }
        visible
    }

    pub(super) fn shows_directly_attached(&self, panes: &HashSet<PaneId>) -> bool {
        let visible = self.visible_panes();
        panes
            .iter()
            .any(|pane_id| visible.attached_directly(*pane_id))
    }

    /// Whether a render would show a client something new.
    pub(super) fn render_request_is_visible(&self) -> bool {
        if !self.app.render_dirty.is_pending() {
            return false;
        }
        let visible = self.visible_panes();
        self.app
            .render_dirty
            .affects(|pane_id| visible.contains(*pane_id))
    }
    /// Renders what changed, redrawing everything if `needs_full_render`.
    pub(super) fn render_pending(&mut self, now: Instant, needs_full_render: bool) {
        let request = self.app.take_render_request();
        let mut partial = !needs_full_render
            && !request.everything
            && !self.shows_directly_attached(&request.panes);
        if !partial {
            crate::render_prof::event("retained_gate.needs_full_render");
        }
        let mut rendered_focused_latency = false;
        if partial && !request.panes.is_empty() && self.focused_latency_active(now) {
            match self.render_focused_latency_update_and_stream(now) {
                FocusedRender::Done => rendered_focused_latency = true,
                FocusedRender::TryRetained => {}
                FocusedRender::NeedsFull => partial = false,
            }
        }
        if rendered_focused_latency {
            crate::render_prof::event("focused_latency.rendered");
        } else if !(partial && self.render_retained_pty_update_and_stream()) {
            crate::render_prof::event("full_render.invoke");
            self.render_and_stream();
        }
        if !rendered_focused_latency {
            self.clear_latency_background_dirty();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::super::tests::{
        read_server_frame, retained_test_server, test_client_writer, test_workspace,
    };
    use super::super::{ClientConnection, ServerRenderDebug, FOCUSED_INPUT_LATENCY_WINDOW};
    use super::*;
    use crate::protocol::{FrameData, RenderEncoding};
    use crate::server::client_outbox::testing::RenderReceiver;

    fn next_frame(receiver: &RenderReceiver) -> FrameData {
        read_server_frame(receiver.recv_timeout(Duration::from_secs(5)).unwrap()).frame
    }

    fn write_to_pane(server: &HeadlessServer, pane_id: PaneId, bytes: &[u8]) {
        server
            .app
            .state
            .runtime_for_pane_in_session_at(&server.app.terminal_runtimes, 0, pane_id)
            .expect("runtime")
            .test_process_pty_bytes(bytes);
        server.app.render_dirty.request_pane(pane_id);
    }

    fn add_hidden_pane(server: &mut HeadlessServer) -> PaneId {
        let mut hidden = test_workspace("hidden");
        let pane_id = hidden.focused_pane_id().unwrap();
        server.app.state.sessions[0]
            .tabs
            .push(hidden.tabs.remove(0));
        pane_id
    }

    #[tokio::test]
    async fn output_of_a_hidden_pane_requests_no_render_and_keeps_the_bypass() {
        let (mut server, _client, visible) = retained_test_server(b"aaaa");
        let hidden = add_hidden_pane(&mut server);
        server.render_and_stream();
        server.app.arm_input_render_bypass(visible);

        server.app.render_dirty.request_pane(hidden);
        assert!(!server.render_request_is_visible());
        assert!(!server.app.input_render_bypass_due());

        server.app.render_dirty.request_pane(visible);
        assert!(server.render_request_is_visible());
        assert!(server.app.input_render_bypass_due());

        server.render_pending(Instant::now(), false);
        assert!(!server.app.render_dirty.is_pending());
        assert_eq!(server.app.input_render_bypass, None);
    }

    #[tokio::test]
    async fn output_requests_no_render_without_clients() {
        let (mut server, _client, visible) = retained_test_server(b"aaaa");
        server.render_and_stream();
        server.clients.clear();
        server.app.render_dirty.request_pane(visible);
        assert!(!server.render_request_is_visible());
    }

    #[tokio::test]
    async fn a_directly_attached_client_sees_output_next_to_an_app_client() {
        let (mut server, app_client, visible) = retained_test_server(b"aaaa");
        let (writer, _control, attached_client) = test_client_writer();
        let mut attached = ClientConnection::new(
            (80, 24),
            crate::kitty_graphics::HostCellSize::default(),
            crate::terminal_theme::TerminalTheme::default(),
            None,
            2,
            RenderEncoding::SemanticFrame,
            Some(writer),
        );
        let terminal_id = server.app.state.sessions[0]
            .terminal_id(visible)
            .unwrap()
            .clone();
        let runtime = server.app.state.sessions[0]
            .test_runtimes
            .remove(&visible)
            .unwrap();
        server
            .app
            .terminal_runtimes
            .insert(terminal_id.clone(), runtime);
        server.app.state.terminals.insert(
            terminal_id.clone(),
            crate::terminal::TerminalState::new(terminal_id.clone(), "/tmp".into()),
        );
        attached.mode = ClientConnectionMode::TerminalAttach {
            terminal_id: terminal_id.to_string(),
        };
        server.clients.insert(2, attached);
        server.render_and_stream();
        next_frame(&app_client);
        next_frame(&attached_client);

        write_to_pane(&server, visible, b"\rZ");
        server.render_pending(Instant::now(), false);
        for client in [&app_client, &attached_client] {
            assert!(next_frame(client).cells().any(|cell| cell.symbol == "Z"));
        }
    }

    #[tokio::test]
    async fn input_echo_over_a_hyperlink_is_drawn() {
        let (mut server, client, pane_id) = retained_test_server(b"link");
        server.render_and_stream();
        let mut frame = next_frame(&client);
        let inner = server.app.state.view.pane_infos[0].inner_rect;
        frame.hyperlinks = vec!["https://example.com".to_owned()];
        frame.cell_mut(inner.x, inner.y).hyperlink = Some(0);
        server.store_app_frame_snapshot(frame, ServerRenderDebug::default());

        let now = Instant::now();
        server.focused_input_pane_id = Some(pane_id);
        server.focused_input_deadline = Some(now + FOCUSED_INPUT_LATENCY_WINDOW);
        write_to_pane(&server, pane_id, b"\rplain");
        server.render_pending(now, false);

        let drawn = next_frame(&client);
        assert_eq!(drawn.cell(inner.x, inner.y).symbol, "p");
        assert!(drawn.cells().all(|cell| cell.hyperlink.is_none()));
    }
}
