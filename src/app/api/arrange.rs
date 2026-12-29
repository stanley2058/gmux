//! Requests that rearrange tabs and panes.

use ratatui::layout::Direction;

use crate::api::schema::{
    EventData, EventEnvelope, EventKind, PaneBreakParams, PaneJoinParams, PaneSwapParams,
    PaneZoomParams, ResponseResult, SplitDirection, SwapDirection, TabLayoutParams, TabMoveParams,
    TabSynchronizeParams,
};
use crate::app::{App, Mode};
use crate::layout::PaneId;
use crate::workspace::ArrangeError;

use super::panes::pane_not_found;
use super::responses::{encode_error, encode_success};
use super::tabs::tab_not_found;

impl App {
    pub(super) fn handle_pane_zoom(&mut self, id: String, params: PaneZoomParams) -> String {
        let (tab_idx, pane_id) = match self.pane_or_focused(params.pane_id.as_deref()) {
            Ok(target) => target,
            Err(missing) => return pane_not_found(id, &missing),
        };
        if let Err(err) = self.state.zoom_pane(tab_idx, pane_id, params.zoomed) {
            return arrange_error(id, err);
        }
        self.tab_response(id, tab_idx)
    }

    pub(super) fn handle_pane_swap(&mut self, id: String, params: PaneSwapParams) -> String {
        let (tab_idx, pane_id) = match self.pane_or_focused(params.pane_id.as_deref()) {
            Ok(target) => target,
            Err(missing) => return pane_not_found(id, &missing),
        };
        let target = match (params.target_pane_id, params.direction) {
            (Some(target), None) => match self.pane_or_focused(Some(&target)) {
                Ok((_, target)) => target,
                Err(missing) => return pane_not_found(id, &missing),
            },
            (None, Some(direction)) => {
                match self.state.neighbor_pane(
                    tab_idx,
                    pane_id,
                    direction == SwapDirection::Previous,
                ) {
                    Some(target) => target,
                    None => return arrange_error(id, ArrangeError::OnlyPane),
                }
            }
            _ => {
                return encode_error(
                    id,
                    "invalid_request",
                    "pass either target_pane_id or direction",
                )
            }
        };
        match self.state.swap_panes(pane_id, target) {
            Ok(tab_idx) => self.tab_response(id, tab_idx),
            Err(err) => arrange_error(id, err),
        }
    }

    pub(super) fn handle_pane_join(&mut self, id: String, params: PaneJoinParams) -> String {
        let source = self.pane_or_focused(Some(&params.pane_id));
        let target = self.pane_or_focused(params.target_pane_id.as_deref());
        let ((source_tab, pane_id), (_, target)) = match (source, target) {
            (Ok(source), Ok(target)) => (source, target),
            (Err(missing), _) | (_, Err(missing)) => return pane_not_found(id, &missing),
        };
        let direction = match params.direction {
            SplitDirection::Right => Direction::Horizontal,
            SplitDirection::Down => Direction::Vertical,
        };
        let source_tab_id = self.public_tab_id(0, source_tab);
        let (tab_idx, removed_tab) = match self.state.join_pane(pane_id, target, direction) {
            Ok(joined) => joined,
            Err(err) => return arrange_error(id, err),
        };
        if let (Some(_), Some(tab_id)) = (removed_tab, source_tab_id) {
            self.emit_event(EventEnvelope {
                event: EventKind::TabClosed,
                data: EventData::TabClosed { tab_id },
            });
        }
        if params.focus {
            self.state.focus_pane_in_session_at(0, pane_id);
            self.state.mode = Mode::Terminal;
        }
        self.tab_response(id, tab_idx)
    }

    pub(super) fn handle_pane_break(&mut self, id: String, params: PaneBreakParams) -> String {
        let (_, pane_id) = match self.pane_or_focused(params.pane_id.as_deref()) {
            Ok(target) => target,
            Err(missing) => return pane_not_found(id, &missing),
        };
        let label = params.label.filter(|label| !label.trim().is_empty());
        let tab_idx = match self.state.break_pane(pane_id, label) {
            Ok(tab_idx) => tab_idx,
            Err(err) => return arrange_error(id, err),
        };
        if params.focus {
            self.state.focus_pane_in_session_at(0, pane_id);
            self.state.mode = Mode::Terminal;
        }
        if let Some(tab) = self.tab_info(0, tab_idx) {
            self.emit_event(EventEnvelope {
                event: EventKind::TabCreated,
                data: EventData::TabCreated { tab },
            });
        }
        match self.tab_created_result(0, tab_idx) {
            Some(result) => encode_success(id, result),
            None => encode_error(id, "pane_break_failed", "the new tab is gone"),
        }
    }

    pub(super) fn handle_pane_focus_last(&mut self, id: String) -> String {
        self.state.collapse_to_single_session();
        self.state.last_pane();
        let pane = self
            .state
            .session()
            .and_then(|session| session.focused_pane_id())
            .and_then(|pane_id| self.pane_info(0, pane_id));
        match pane {
            Some(pane) => encode_success(id, ResponseResult::PaneInfo { pane }),
            None => encode_error(id, "pane_not_found", "no focused pane"),
        }
    }

    pub(super) fn handle_tab_focus_last(&mut self, id: String) -> String {
        self.state.collapse_to_single_session();
        let last = self
            .state
            .session()
            .and_then(|session| session.last_used_tab());
        let Some(tab_idx) = last else {
            return encode_error(id, "tab_not_found", "no other tab was used yet");
        };
        self.state.switch_tab(tab_idx);
        self.tab_response(id, tab_idx)
    }

    pub(super) fn handle_tab_move(&mut self, id: String, params: TabMoveParams) -> String {
        let source = match self.tab_or_active(params.tab_id.as_deref()) {
            Ok(tab_idx) => tab_idx,
            Err(missing) => return tab_not_found(id, &missing),
        };
        let count = self.state.session().map_or(0, |session| session.tabs.len());
        if !(1..=count).contains(&params.position) {
            return encode_error(
                id,
                "invalid_request",
                format!("position must be 1..={count}"),
            );
        }
        let target = params.position - 1;
        self.state
            .move_tab(source, if target > source { target + 1 } else { target });
        self.tab_response(id, target)
    }

    pub(super) fn handle_tab_layout(&mut self, id: String, params: TabLayoutParams) -> String {
        let tab_idx = match self.tab_or_active(params.tab_id.as_deref()) {
            Ok(tab_idx) => tab_idx,
            Err(missing) => return tab_not_found(id, &missing),
        };
        self.state.apply_preset_layout(tab_idx, params.layout);
        self.tab_response(id, tab_idx)
    }

    pub(super) fn handle_tab_synchronize(
        &mut self,
        id: String,
        params: TabSynchronizeParams,
    ) -> String {
        let tab_idx = match self.tab_or_active(params.tab_id.as_deref()) {
            Ok(tab_idx) => tab_idx,
            Err(missing) => return tab_not_found(id, &missing),
        };
        self.state.set_synchronized_input(tab_idx, params.enabled);
        self.tab_response(id, tab_idx)
    }

    /// Tab and pane of a public id, or the focused ones. Gives back the id if
    /// there is no such pane.
    pub(super) fn pane_or_focused(
        &mut self,
        public_id: Option<&str>,
    ) -> Result<(usize, PaneId), String> {
        if let Some(public_id) = public_id {
            return self
                .canonicalize_pane_target(public_id)
                .map(|(_, tab_idx, pane_id)| (tab_idx, pane_id))
                .ok_or_else(|| public_id.to_string());
        }
        self.state.collapse_to_single_session();
        self.state
            .session()
            .and_then(|session| Some((session.active_tab, session.focused_pane_id()?)))
            .ok_or_else(|| "focused".to_string())
    }

    fn tab_or_active(&mut self, public_id: Option<&str>) -> Result<usize, String> {
        if let Some(public_id) = public_id {
            let flat_tab_idx = self
                .parse_tab_id(public_id)
                .and_then(|(ws_idx, tab_idx)| self.state.flattened_tab_index(ws_idx, tab_idx))
                .ok_or_else(|| public_id.to_string())?;
            self.state.collapse_to_single_session();
            return Ok(flat_tab_idx);
        }
        self.state.collapse_to_single_session();
        self.state
            .session()
            .filter(|session| !session.tabs.is_empty())
            .map(|session| session.active_tab)
            .ok_or_else(|| "active".to_string())
    }

    fn tab_response(&self, id: String, tab_idx: usize) -> String {
        match self.tab_info(0, tab_idx) {
            Some(tab) => encode_success(id, ResponseResult::TabInfo { tab }),
            None => tab_not_found(id, &format!("t_{}", tab_idx + 1)),
        }
    }
}

fn arrange_error(id: String, err: ArrangeError) -> String {
    encode_error(id, "arrange_failed", err.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::{Method, Request};
    use crate::layout::PresetLayout;
    use crate::workspace::Workspace;

    fn app_with_two_panes() -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let mut session = Workspace::test_new("s");
        session.test_split(Direction::Horizontal);
        app.state.sessions = vec![session];
        app.state.active_session = Some(0);
        app.state.ensure_test_terminals();
        app
    }

    fn call(app: &mut App, method: Method) -> serde_json::Value {
        let response = app.handle_api_request(Request {
            id: "req".into(),
            method,
        });
        serde_json::from_str(&response).unwrap()
    }

    fn pane_ids(app: &App, tab_idx: usize) -> Vec<String> {
        app.state.sessions[0].tabs[tab_idx]
            .layout
            .pane_ids()
            .into_iter()
            .map(|id| app.public_pane_id(0, id).unwrap())
            .collect()
    }

    #[test]
    fn zoom_toggles_or_sets_and_focuses_the_pane() {
        let mut app = app_with_two_panes();
        let zoom = |zoomed| {
            Method::PaneZoom(PaneZoomParams {
                pane_id: Some("p_1".into()),
                zoomed,
            })
        };
        for (zoomed, expected) in [
            (None, true),
            (Some(true), true),
            (None, false),
            (Some(false), false),
        ] {
            let response = call(&mut app, zoom(zoomed));
            assert_eq!(response["result"]["tab"]["zoomed"], expected);
        }
        let first = app.state.sessions[0].tabs[0].root_pane;
        assert_eq!(app.state.sessions[0].tabs[0].layout.focused(), first);
    }

    #[test]
    fn swap_takes_a_pane_or_a_direction() {
        let mut app = app_with_two_panes();
        let swap = |target: Option<&str>, direction| {
            Method::PaneSwap(PaneSwapParams {
                pane_id: Some("p_1".into()),
                target_pane_id: target.map(str::to_string),
                direction,
            })
        };
        call(&mut app, swap(Some("p_2"), None));
        assert_eq!(pane_ids(&app, 0), ["p_2", "p_1"]);
        call(&mut app, swap(None, Some(SwapDirection::Previous)));
        assert_eq!(pane_ids(&app, 0), ["p_1", "p_2"]);
        let response = call(&mut app, swap(None, None));
        assert_eq!(response["error"]["code"], "invalid_request");
        let response = call(&mut app, swap(Some("p_1"), None));
        assert_eq!(response["error"]["code"], "arrange_failed");
    }

    #[test]
    fn break_and_join_keep_pane_ids() {
        let mut app = app_with_two_panes();
        let response = call(
            &mut app,
            Method::PaneBreak(PaneBreakParams {
                pane_id: Some("p_1".into()),
                label: Some("logs".into()),
                focus: true,
            }),
        );
        assert_eq!(response["result"]["root_pane"]["pane_id"], "p_1");
        assert_eq!(response["result"]["tab"]["focused"], true);
        assert_eq!(pane_ids(&app, 0), ["p_2"]);
        assert_eq!(pane_ids(&app, 1), ["p_1"]);

        let response = call(
            &mut app,
            Method::PaneJoin(PaneJoinParams {
                pane_id: "p_1".into(),
                target_pane_id: Some("p_2".into()),
                direction: SplitDirection::Down,
                focus: false,
            }),
        );
        assert_eq!(response["result"]["tab"]["pane_count"], 2);
        assert_eq!(app.state.sessions[0].tabs.len(), 1);
        assert_eq!(pane_ids(&app, 0), ["p_2", "p_1"]);
    }

    #[test]
    fn tabs_move_to_a_position_and_back_to_the_last_used() {
        let mut app = app_with_two_panes();
        app.state.sessions[0].test_add_tab(Some("b"));
        app.state.sessions[0].test_add_tab(Some("c"));
        app.state.ensure_test_terminals();
        app.state.switch_tab(1);
        app.state.switch_tab(2);

        let response = call(
            &mut app,
            Method::TabMove(TabMoveParams {
                tab_id: None,
                position: 1,
            }),
        );
        assert_eq!(response["result"]["tab"]["label"], "c");
        assert_eq!(response["result"]["tab"]["number"], 1);
        let response = call(&mut app, Method::TabFocusLast(Default::default()));
        assert_eq!(response["result"]["tab"]["label"], "b");
        let response = call(
            &mut app,
            Method::TabMove(TabMoveParams {
                tab_id: None,
                position: 4,
            }),
        );
        assert_eq!(response["error"]["code"], "invalid_request");
    }

    #[test]
    fn layouts_apply_to_the_active_tab() {
        let mut app = app_with_two_panes();
        call(
            &mut app,
            Method::TabLayout(TabLayoutParams {
                tab_id: None,
                layout: PresetLayout::EvenVertical,
            }),
        );
        let area = ratatui::layout::Rect::new(0, 0, 80, 40);
        let panes = app.state.sessions[0].tabs[0].layout.panes(area);
        assert!(panes.iter().all(|pane| pane.rect.width == 80));
    }

    #[tokio::test]
    async fn synchronized_input_reaches_every_visible_pane() {
        let mut app = app_with_two_panes();
        let mut outputs = Vec::new();
        for pane_id in app.state.sessions[0].tabs[0].layout.pane_ids() {
            let terminal_id = app.state.sessions[0].terminal_id(pane_id).cloned().unwrap();
            let (runtime, output) =
                crate::terminal::TerminalRuntime::test_with_channel_and_scrollback_bytes(
                    40, 10, 4096, b"", 8,
                );
            app.terminal_runtimes.insert(terminal_id, runtime);
            outputs.push(output);
        }
        app.state.mode = Mode::Terminal;
        let received = |outputs: &mut Vec<tokio::sync::mpsc::Receiver<bytes::Bytes>>| {
            outputs
                .iter_mut()
                .map(|output| {
                    let mut bytes = Vec::new();
                    while let Ok(chunk) = output.try_recv() {
                        bytes.extend_from_slice(&chunk);
                    }
                    String::from_utf8(bytes).unwrap()
                })
                .collect::<Vec<_>>()
        };

        app.route_client_input(b"a".to_vec());
        assert_eq!(received(&mut outputs), ["", "a"]);

        let response = call(&mut app, Method::TabSynchronize(Default::default()));
        assert_eq!(response["result"]["tab"]["synchronized"], true);
        app.route_client_input(b"b".to_vec());
        app.route_client_input(b"\x1b[200~paste\x1b[201~".to_vec());
        assert_eq!(received(&mut outputs), ["bpaste", "bpaste"]);

        app.state.toggle_zoom();
        app.route_client_input(b"c".to_vec());
        assert_eq!(received(&mut outputs), ["", "c"]);
        app.state.toggle_zoom();

        call(
            &mut app,
            Method::TabSynchronize(TabSynchronizeParams {
                tab_id: None,
                enabled: Some(false),
            }),
        );
        app.route_client_input(b"d".to_vec());
        assert_eq!(received(&mut outputs), ["", "d"]);
    }
}
