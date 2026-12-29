use bytes::Bytes;

use crate::api::schema::{
    EventData, EventEnvelope, EventKind, Method, PaneDirection, PaneFocusParams, PaneInfo,
    PaneListParams, PanePopupParams, PaneReadParams, PaneReadResult, PaneRenameParams,
    PaneResizeParams, PaneSendInputParams, PaneSendKeysParams, PaneSendTextParams, PaneSplitParams,
    PaneTarget, ReadSource, ResponseResult,
};
use crate::app::{App, Mode};
use crate::layout::{NavDirection, PaneId};
use crate::pane::PaneHistorySource;
use crate::workspace::{PopupDimension, PopupGeometry, PopupPosition};

use super::super::api_helpers::{encode_api_keys, encode_api_text};
use super::responses::{encode_error, encode_success};

/// Reading this many rows takes well under a millisecond.
const MAX_INLINE_READ_LINES: usize = 1000;
const DEFAULT_READ_LINES: usize = 80;

fn requested_lines(params: &PaneReadParams) -> usize {
    params
        .lines
        .map_or(DEFAULT_READ_LINES, |lines| lines as usize)
}

struct PaneRead {
    tab_id: String,
    source: PaneHistorySource,
}

impl PaneRead {
    fn respond(self, id: String, params: PaneReadParams) -> String {
        let lines = requested_lines(&params);
        let truncated = params.source != ReadSource::Visible && self.source.total_rows() > lines;
        let text = self.source.read_pane(params.source, params.format, lines);
        encode_success(
            id,
            ResponseResult::PaneRead {
                read: PaneReadResult {
                    pane_id: params.pane_id,
                    tab_id: self.tab_id,
                    source: params.source,
                    format: params.format,
                    text,
                    revision: 0,
                    truncated,
                },
            },
        )
    }
}

impl App {
    pub(super) fn handle_pane_split(&mut self, id: String, params: PaneSplitParams) -> String {
        let Some((ws_idx, target_pane_id)) = self.parse_pane_id(&params.target_pane_id) else {
            return pane_not_found(id, &params.target_pane_id);
        };
        let Some(target_entry) = self.state.session_tab_entries().find(|entry| {
            entry.session_idx == ws_idx && entry.tab.panes.contains_key(&target_pane_id)
        }) else {
            return pane_not_found(id, &params.target_pane_id);
        };
        let target_tab_idx = target_entry.tab_idx;
        let Some(flat_tab_idx) = self.state.flattened_tab_index(ws_idx, target_tab_idx) else {
            return pane_not_found(id, &params.target_pane_id);
        };
        let (rows, cols) = self.state.estimate_pane_size();
        let split_cwd = params.cwd.map(std::path::PathBuf::from).or_else(|| {
            let follow_cwd = target_entry.tab.cwd_for_pane(
                target_pane_id,
                &self.state.terminals,
                &self.terminal_runtimes,
            );
            Some(self.resolve_new_terminal_cwd(follow_cwd))
        });
        let default_shell = self.state.default_shell.clone();
        let shell_mode = self.state.shell_mode;
        let pane_term = self.state.pane_term.clone();
        let scrollback_limit_bytes = self.state.pane_scrollback_limit_bytes;
        let host_terminal_theme = self.state.host_terminal_theme;
        let previous_focus = self.state.current_pane_focus_target();
        self.state.collapse_to_single_session();
        let ws_idx = 0;
        let Some(ws) = self.state.session_mut() else {
            return pane_not_found(id, &params.target_pane_id);
        };
        let direction = match params.direction {
            crate::api::schema::SplitDirection::Right => ratatui::layout::Direction::Horizontal,
            crate::api::schema::SplitDirection::Down => ratatui::layout::Direction::Vertical,
        };
        let split_result = if let Some(command) = params.command.as_deref() {
            ws.split_pane_command(
                target_pane_id,
                direction,
                rows,
                cols,
                split_cwd,
                command,
                &pane_term,
                scrollback_limit_bytes,
                host_terminal_theme,
                params.focus,
            )
        } else {
            ws.split_pane(
                target_pane_id,
                direction,
                rows,
                cols,
                split_cwd,
                scrollback_limit_bytes,
                host_terminal_theme,
                crate::pane::PaneShellConfig::new(&default_shell, shell_mode).with_term(&pane_term),
                params.focus,
            )
        };
        let (target_tab_idx, new_pane) = match split_result {
            Some(Ok(result)) => result,
            Some(Err(err)) => return encode_error(id, "pane_split_failed", err.to_string()),
            None => return pane_not_found(id, &params.target_pane_id),
        };
        debug_assert_eq!(target_tab_idx, flat_tab_idx);
        if params.focus {
            self.state.focus_session_tab(ws_idx, target_tab_idx);
            self.state
                .record_pane_focus_change(previous_focus, ws_idx, new_pane.pane_id);
            self.state.mode = Mode::Terminal;
        }
        self.terminal_runtimes
            .insert(new_pane.terminal.id.clone(), new_pane.runtime);
        self.state
            .remove_alias_shadowed_by_new_pane(new_pane.pane_id);
        self.state
            .terminals
            .insert(new_pane.terminal.id.clone(), new_pane.terminal);
        self.schedule_session_save();
        let pane = self.pane_info(ws_idx, new_pane.pane_id).unwrap();
        self.emit_event(EventEnvelope {
            event: EventKind::PaneCreated,
            data: EventData::PaneCreated { pane: pane.clone() },
        });

        encode_success(id, ResponseResult::PaneInfo { pane })
    }

    pub(super) fn handle_pane_popup(&mut self, id: String, params: PanePopupParams) -> String {
        let target_public_id = params.target_pane_id.clone();
        let focus = params.focus;
        let geometry = match popup_geometry_from_params(&params) {
            Ok(geometry) => geometry,
            Err(message) => return encode_error(id, "invalid_request", message),
        };
        let Some((ws_idx, target_pane_id)) = self.parse_pane_id(&target_public_id) else {
            return pane_not_found(id, &target_public_id);
        };
        let Some(target_entry) = self.state.session_tab_entries().find(|entry| {
            entry.session_idx == ws_idx && entry.tab.panes.contains_key(&target_pane_id)
        }) else {
            return pane_not_found(id, &target_public_id);
        };
        let target_tab_idx = target_entry.tab_idx;
        let Some(flat_tab_idx) = self.state.flattened_tab_index(ws_idx, target_tab_idx) else {
            return pane_not_found(id, &target_public_id);
        };
        let popup_cwd = params.cwd.map(std::path::PathBuf::from).or_else(|| {
            let follow_cwd = target_entry.tab.cwd_for_pane(
                target_pane_id,
                &self.state.terminals,
                &self.terminal_runtimes,
            );
            Some(self.resolve_new_terminal_cwd(follow_cwd))
        });
        let command = params
            .command
            .unwrap_or_else(|| self.state.default_shell.clone());
        let (rows, cols) = self.state.estimate_pane_size();
        let previous_focus = self.state.current_pane_focus_target();
        let pane_term = self.state.pane_term.clone();
        let scrollback_limit_bytes = self.state.pane_scrollback_limit_bytes;
        let host_terminal_theme = self.state.host_terminal_theme;
        self.state.collapse_to_single_session();
        let ws_idx = 0;
        let Some(ws) = self.state.session_mut() else {
            return pane_not_found(id, &params.target_pane_id);
        };
        let new_pane = match ws.spawn_popup_command_in_tab(
            flat_tab_idx,
            rows.max(3),
            cols.max(3),
            popup_cwd,
            &command,
            &[],
            &pane_term,
            scrollback_limit_bytes,
            host_terminal_theme,
            geometry,
            focus,
        ) {
            Some(Ok(new_pane)) => new_pane,
            Some(Err(err)) => return encode_error(id, "pane_popup_failed", err.to_string()),
            None => return pane_not_found(id, &target_public_id),
        };
        if focus {
            self.state.focus_session_tab(ws_idx, flat_tab_idx);
            self.state
                .record_pane_focus_change(previous_focus, ws_idx, new_pane.pane_id);
            self.state.mode = Mode::Terminal;
        }
        self.terminal_runtimes
            .insert(new_pane.terminal.id.clone(), new_pane.runtime);
        self.state
            .remove_alias_shadowed_by_new_pane(new_pane.pane_id);
        self.state
            .terminals
            .insert(new_pane.terminal.id.clone(), new_pane.terminal);
        self.schedule_session_save();
        let pane = self.pane_info(ws_idx, new_pane.pane_id).unwrap();
        self.emit_event(EventEnvelope {
            event: EventKind::PaneCreated,
            data: EventData::PaneCreated { pane: pane.clone() },
        });

        encode_success(id, ResponseResult::PaneInfo { pane })
    }

    pub(super) fn handle_pane_list(&mut self, id: String, params: PaneListParams) -> String {
        let PaneListParams {} = params;
        self.state.collapse_to_single_session();
        encode_success(
            id,
            ResponseResult::PaneList {
                panes: self.collect_panes(),
            },
        )
    }

    pub(super) fn handle_pane_get(&mut self, id: String, target: PaneTarget) -> String {
        let Some((ws_idx, _, pane_id)) = self.canonicalize_pane_target(&target.pane_id) else {
            return pane_not_found(id, &target.pane_id);
        };
        let Some(pane) = self.pane_info(ws_idx, pane_id) else {
            return pane_not_found(id, &target.pane_id);
        };

        encode_success(id, ResponseResult::PaneInfo { pane })
    }

    pub(super) fn handle_pane_focus(&mut self, id: String, params: PaneFocusParams) -> String {
        match (params.pane_id, params.direction) {
            (Some(pane_id), None) => {
                let Some((ws_idx, _, raw_pane_id)) = self.canonicalize_pane_target(&pane_id) else {
                    return pane_not_found(id, &pane_id);
                };
                self.state.focus_pane_in_session_at(ws_idx, raw_pane_id);
                self.state.mode = Mode::Terminal;
                let Some(pane) = self.pane_info_by_raw_id(raw_pane_id) else {
                    return pane_not_found(id, &pane_id);
                };
                encode_success(id, ResponseResult::PaneInfo { pane })
            }
            (None, Some(direction)) => {
                self.state.navigate_pane(nav_direction_from_api(direction));
                self.state.mode = Mode::Terminal;
                let Some(pane) = self.focused_pane_info() else {
                    return encode_error(id, "no_focused_pane", "no focused pane");
                };
                encode_success(id, ResponseResult::PaneInfo { pane })
            }
            (Some(_), Some(_)) => encode_error(
                id,
                "invalid_request",
                "pane.focus accepts either pane_id or direction, not both",
            ),
            (None, None) => encode_error(
                id,
                "invalid_request",
                "pane.focus requires pane_id or direction",
            ),
        }
    }

    pub(super) fn handle_pane_resize(&mut self, id: String, params: PaneResizeParams) -> String {
        if params.amount == 0 {
            return encode_error(
                id,
                "invalid_request",
                "pane.resize amount must be at least 1",
            );
        }
        if params.amount > 100 {
            return encode_error(
                id,
                "invalid_request",
                "pane.resize amount must be no greater than 100",
            );
        }

        let direction = nav_direction_from_api(params.direction);
        for _ in 0..params.amount {
            self.state.resize_pane(direction);
        }
        self.state.mode = Mode::Terminal;
        let Some(pane) = self.focused_pane_info() else {
            return encode_error(id, "no_focused_pane", "no focused pane");
        };

        encode_success(id, ResponseResult::PaneInfo { pane })
    }

    pub(super) fn handle_pane_rename(&mut self, id: String, params: PaneRenameParams) -> String {
        let Some((ws_idx, _, pane_id)) = self.canonicalize_pane_target(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some((_, pane_state)) = self.find_pane(pane_id).filter(|(idx, _)| *idx == ws_idx)
        else {
            return pane_not_found(id, &params.pane_id);
        };
        let terminal_id = pane_state.attached_terminal_id.clone();
        let Some(terminal) = self.state.terminals.get_mut(&terminal_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        match params.label.map(|label| label.trim().to_string()) {
            Some(label) if !label.is_empty() => terminal.set_manual_label(label),
            _ => terminal.clear_manual_label(),
        }
        self.state.mark_session_dirty();
        let Some(pane) = self.pane_info_by_raw_id(pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };

        encode_success(id, ResponseResult::PaneInfo { pane })
    }

    pub(super) fn handle_pane_read(&mut self, id: String, params: PaneReadParams) -> String {
        match self.pane_read(&params) {
            Some(read) => read.respond(id, params),
            None => pane_not_found(id, &params.pane_id),
        }
    }

    fn pane_read(&mut self, params: &PaneReadParams) -> Option<PaneRead> {
        let (ws_idx, tab_idx, pane_id) = self.canonicalize_pane_target(&params.pane_id)?;
        Some(PaneRead {
            tab_id: self.public_tab_id(ws_idx, tab_idx)?,
            source: self.lookup_runtime(ws_idx, pane_id)?.history_source(),
        })
    }

    /// Answer a request to read a lot of scrollback on a thread. Gives back any
    /// other request.
    pub(crate) fn offload_large_pane_read(
        &mut self,
        msg: crate::api::ApiRequestMessage,
    ) -> Option<crate::api::ApiRequestMessage> {
        let Method::PaneRead(params) = &msg.request.method else {
            return Some(msg);
        };
        if params.source == ReadSource::Visible || requested_lines(params) <= MAX_INLINE_READ_LINES
        {
            return Some(msg);
        }
        let Some(read) = self
            .pane_read(params)
            .filter(|read| read.source.total_rows() > MAX_INLINE_READ_LINES)
        else {
            return Some(msg);
        };
        let params = params.clone();
        let spawned = std::thread::Builder::new()
            .name("gmux-pane-read".into())
            .spawn(move || {
                let _ = msg.respond_to.send(read.respond(msg.request.id, params));
            });
        if let Err(err) = spawned {
            tracing::warn!(err = %err, "failed to start pane read thread");
        }
        None
    }

    pub(super) fn handle_pane_send_text(
        &mut self,
        id: String,
        params: PaneSendTextParams,
    ) -> String {
        let Some((ws_idx, _, pane_id)) = self.canonicalize_pane_target(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        if let Err(err) = runtime.try_send_bytes(Bytes::from(params.text)) {
            return encode_error(id, "pane_send_failed", err.to_string());
        }

        encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn handle_pane_send_input(
        &mut self,
        id: String,
        params: PaneSendInputParams,
    ) -> String {
        let Some((ws_idx, _, pane_id)) = self.canonicalize_pane_target(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let encoded_keys = match encode_api_keys(runtime, &params.keys) {
            Ok(encoded_keys) => encoded_keys,
            Err(key) => return encode_error(id, "invalid_key", format!("unsupported key {key}")),
        };
        if !params.text.is_empty() {
            let text_bytes = encode_api_text(runtime, &params.text);
            if let Err(err) = runtime.try_send_bytes(Bytes::from(text_bytes)) {
                return encode_error(id, "pane_send_failed", err.to_string());
            }
        }
        for bytes in encoded_keys {
            if let Err(err) = runtime.try_send_bytes(Bytes::from(bytes)) {
                return encode_error(id, "pane_send_failed", err.to_string());
            }
        }

        encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn handle_pane_close(&mut self, id: String, target: PaneTarget) -> String {
        let Some((ws_idx, _, pane_id)) = self.canonicalize_pane_target(&target.pane_id) else {
            return pane_not_found(id, &target.pane_id);
        };

        self.state.focus_pane_in_session_at(ws_idx, pane_id);
        self.state.close_pane();
        self.shutdown_detached_terminal_runtimes();
        self.schedule_session_save();
        self.emit_event(EventEnvelope {
            event: EventKind::PaneClosed,
            data: EventData::PaneClosed {
                pane_id: target.pane_id,
            },
        });

        encode_success(id, ResponseResult::Ok {})
    }

    pub(super) fn handle_pane_send_keys(
        &mut self,
        id: String,
        params: PaneSendKeysParams,
    ) -> String {
        let Some((ws_idx, _, pane_id)) = self.canonicalize_pane_target(&params.pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let Some(runtime) = self.lookup_runtime_sender(ws_idx, pane_id) else {
            return pane_not_found(id, &params.pane_id);
        };
        let encoded_keys = match encode_api_keys(runtime, &params.keys) {
            Ok(encoded_keys) => encoded_keys,
            Err(key) => return encode_error(id, "invalid_key", format!("unsupported key {key}")),
        };
        for bytes in encoded_keys {
            if let Err(err) = runtime.try_send_bytes(Bytes::from(bytes)) {
                return encode_error(id, "pane_send_failed", err.to_string());
            }
        }

        encode_success(id, ResponseResult::Ok {})
    }
}

pub(super) fn pane_not_found(id: String, pane_id: &str) -> String {
    encode_error(id, "pane_not_found", format!("pane {pane_id} not found"))
}

fn popup_geometry_from_params(params: &PanePopupParams) -> Result<PopupGeometry, String> {
    let default = PopupGeometry::default();
    Ok(PopupGeometry {
        width: match params.width.as_deref() {
            Some(value) => parse_popup_dimension("width", value)?,
            None => default.width,
        },
        height: match params.height.as_deref() {
            Some(value) => parse_popup_dimension("height", value)?,
            None => default.height,
        },
        x: match params.x.as_deref() {
            Some(value) => parse_popup_position("x", value)?,
            None => default.x,
        },
        y: match params.y.as_deref() {
            Some(value) => parse_popup_position("y", value)?,
            None => default.y,
        },
    })
}

fn parse_popup_dimension(name: &str, value: &str) -> Result<PopupDimension, String> {
    let value = value.trim();
    if let Some(percent) = value.strip_suffix('%') {
        let percent = percent
            .parse::<u16>()
            .map_err(|_| format!("popup {name} must be a cell count or percentage"))?;
        if !(1..=100).contains(&percent) {
            return Err(format!("popup {name} percentage must be 1..=100"));
        }
        return Ok(PopupDimension::Percent(percent));
    }
    let cells = value
        .parse::<u16>()
        .map_err(|_| format!("popup {name} must be a cell count or percentage"))?;
    if cells == 0 {
        return Err(format!("popup {name} must be greater than zero"));
    }
    Ok(PopupDimension::Cells(cells))
}

fn parse_popup_position(name: &str, value: &str) -> Result<PopupPosition, String> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("c") || value.eq_ignore_ascii_case("center") {
        return Ok(PopupPosition::Center);
    }
    if let Some(percent) = value.strip_suffix('%') {
        let percent = percent
            .parse::<u16>()
            .map_err(|_| format!("popup {name} must be a cell count, percentage, or center"))?;
        if percent > 100 {
            return Err(format!("popup {name} percentage must be 0..=100"));
        }
        return Ok(PopupPosition::Percent(percent));
    }
    let cells = value
        .parse::<u16>()
        .map_err(|_| format!("popup {name} must be a cell count, percentage, or center"))?;
    Ok(PopupPosition::Cells(cells))
}

fn nav_direction_from_api(direction: PaneDirection) -> NavDirection {
    match direction {
        PaneDirection::Left => NavDirection::Left,
        PaneDirection::Right => NavDirection::Right,
        PaneDirection::Up => NavDirection::Up,
        PaneDirection::Down => NavDirection::Down,
    }
}

impl App {
    pub(super) fn canonicalize_pane_target(
        &mut self,
        public_pane_id: &str,
    ) -> Option<(usize, usize, PaneId)> {
        let (_, pane_id) = self.parse_pane_id(public_pane_id)?;
        self.state.collapse_to_single_session();
        self.state.session_tab_entries().find_map(|entry| {
            entry.tab.panes.contains_key(&pane_id).then_some((
                entry.session_idx,
                entry.tab_idx,
                pane_id,
            ))
        })
    }

    fn focused_pane_info(&self) -> Option<PaneInfo> {
        let ws_idx = self.state.session_index()?;
        let pane_id = self.state.session()?.focused_pane_id()?;
        self.pane_info(ws_idx, pane_id)
    }

    fn pane_info_by_raw_id(&self, pane_id: crate::layout::PaneId) -> Option<PaneInfo> {
        self.state.session_tab_entries().find_map(|entry| {
            entry
                .tab
                .panes
                .contains_key(&pane_id)
                .then(|| self.pane_info(entry.session_idx, pane_id))
                .flatten()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{api::schema::SuccessResponse, config::Config, workspace::Workspace};

    fn app_with_session() -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            true,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.sessions = vec![Workspace::test_new("issue")];
        app.state.ensure_test_terminals();
        app
    }

    #[test]
    fn api_pane_close_closes_single_pane_session() {
        let mut app = app_with_session();
        let pane_id = app.state.sessions[0].tabs[0].root_pane;
        let public_pane_id = app.public_pane_id(0, pane_id).unwrap();

        let response = app.handle_pane_close(
            "req".into(),
            PaneTarget {
                pane_id: public_pane_id,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert!(app.state.sessions.is_empty());
    }

    #[tokio::test]
    async fn pane_read_returns_the_whole_scrollback_and_reports_truncation() {
        let mut app = app_with_session();
        let pane_id = app.state.sessions[0].tabs[0].root_pane;
        let terminal_id = app.state.sessions[0].terminal_id(pane_id).cloned().unwrap();
        let bytes: String = (1..=4000).map(|line| format!("line {line}\r\n")).collect();
        app.terminal_runtimes.insert(
            terminal_id,
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                80,
                24,
                50_000_000,
                bytes.as_bytes(),
            ),
        );
        let public_pane_id = app.public_pane_id(0, pane_id).unwrap();
        let mut read = |lines| {
            let (respond_to, response) = std::sync::mpsc::channel();
            app.handle_api_request_message(crate::api::ApiRequestMessage {
                request: crate::api::schema::Request {
                    id: "req".into(),
                    method: Method::PaneRead(PaneReadParams {
                        pane_id: public_pane_id.clone(),
                        source: ReadSource::Recent,
                        lines,
                        format: Default::default(),
                        strip_ansi: true,
                    }),
                },
                respond_to,
                response_written: None,
            });
            let response = response
                .recv_timeout(std::time::Duration::from_secs(20))
                .unwrap();
            let success: SuccessResponse = serde_json::from_str(&response).unwrap();
            assert_eq!(success.id, "req");
            let ResponseResult::PaneRead { read } = success.result else {
                panic!("expected pane read response");
            };
            (read.text, read.truncated)
        };

        let whole: String = (1..=4000).map(|line| format!("line {line}\n")).collect();
        assert_eq!(read(Some(u32::MAX)), (whole, false));
        // The last row of the pane is the blank one with the cursor.
        assert_eq!(read(Some(2)), ("line 4000\n".into(), true));
        let (text, truncated) = read(Some(3001));
        assert_eq!(text.lines().count(), 3000);
        assert!(truncated);
        assert!(read(None).1);
    }

    #[test]
    fn api_pane_focus_targets_pane() {
        let mut app = app_with_session();
        let pane_id = app.state.sessions[0].tabs[0].root_pane;
        let public_pane_id = app.public_pane_id(0, pane_id).unwrap();

        let response = app.handle_pane_focus(
            "req".into(),
            PaneFocusParams {
                pane_id: Some(public_pane_id.clone()),
                direction: None,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert_eq!(app.state.active_session, Some(0));
        assert_eq!(app.state.mode, Mode::Terminal);
        let ResponseResult::PaneInfo { pane } = success.result else {
            panic!("expected pane info response");
        };
        assert_eq!(pane.pane_id, public_pane_id);
        assert!(pane.focused);
    }

    #[test]
    fn api_pane_focus_collapses_legacy_workspace_target() {
        let mut app = app_with_session();
        let first = Workspace::test_new("one");
        let second = Workspace::test_new("two");
        let pane_id = second.tabs[0].root_pane;
        app.state.sessions = vec![first, second];
        app.state.ensure_test_terminals();
        app.state.active_session = Some(0);
        app.state.selected_session = 0;
        let public_pane_id = app.public_pane_id(1, pane_id).unwrap();

        let response = app.handle_pane_focus(
            "req".into(),
            PaneFocusParams {
                pane_id: Some(public_pane_id.clone()),
                direction: None,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        assert_eq!(success.id, "req");
        assert_eq!(app.state.sessions.len(), 1);
        assert_eq!(app.state.active_session, Some(0));
        assert_eq!(app.state.selected_session, 0);
        assert_eq!(app.state.sessions[0].active_tab, 1);
        let ResponseResult::PaneInfo { pane } = success.result else {
            panic!("expected pane info response");
        };
        assert_eq!(pane.pane_id, public_pane_id);
        assert!(pane.focused);
    }

    #[test]
    fn popup_geometry_accepts_cells_percent_and_center() {
        let geometry = popup_geometry_from_params(&PanePopupParams {
            target_pane_id: "p_1".into(),
            cwd: None,
            focus: true,
            command: None,
            width: Some("70%".into()),
            height: Some("12".into()),
            x: Some("C".into()),
            y: Some("25%".into()),
        })
        .unwrap();

        assert_eq!(geometry.width, PopupDimension::Percent(70));
        assert_eq!(geometry.height, PopupDimension::Cells(12));
        assert_eq!(geometry.x, PopupPosition::Center);
        assert_eq!(geometry.y, PopupPosition::Percent(25));
    }

    #[tokio::test]
    async fn api_pane_popup_creates_focused_non_tiled_pane() {
        let mut app = app_with_session();
        let root_pane = app.state.sessions[0].tabs[0].root_pane;
        let public_root_id = app.public_pane_id(0, root_pane).unwrap();

        let response = app.handle_pane_popup(
            "req".into(),
            PanePopupParams {
                target_pane_id: public_root_id,
                cwd: None,
                focus: true,
                command: Some("true".into()),
                width: Some("40".into()),
                height: Some("50%".into()),
                x: Some("center".into()),
                y: Some("1".into()),
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneInfo { pane } = success.result else {
            panic!("expected pane info response");
        };
        let popup_pane = app.state.sessions[0].focused_pane_id().unwrap();
        assert_ne!(popup_pane, root_pane);
        assert_eq!(app.state.sessions[0].tabs[0].layout.pane_count(), 1);
        assert!(app.state.sessions[0].tabs[0]
            .popup_panes
            .contains_key(&popup_pane));
        assert_eq!(pane.pane_id, app.public_pane_id(0, popup_pane).unwrap());
        assert!(pane.focused);

        let runtimes: Vec<_> = app.terminal_runtimes.drain().collect();
        for (_terminal_id, runtime) in runtimes {
            runtime.shutdown();
        }
    }

    #[tokio::test]
    async fn api_pane_popup_targets_flattened_tab_after_session_collapse() {
        let mut app = app_with_session();
        let first = Workspace::test_new("one");
        let second = Workspace::test_new("two");
        let target_pane = second.tabs[0].root_pane;
        app.state.sessions = vec![first, second];
        app.state.ensure_test_terminals();
        app.state.active_session = Some(0);
        app.state.selected_session = 0;
        let public_target_id = app.public_pane_id(1, target_pane).unwrap();

        let response = app.handle_pane_popup(
            "req".into(),
            PanePopupParams {
                target_pane_id: public_target_id,
                cwd: None,
                focus: true,
                command: Some("true".into()),
                width: None,
                height: None,
                x: None,
                y: None,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneInfo { pane } = success.result else {
            panic!("expected pane info response");
        };
        assert_eq!(app.state.sessions.len(), 1);
        assert_eq!(app.state.sessions[0].active_tab, 1);
        let (_, popup_pane) = app.parse_pane_id(&pane.pane_id).unwrap();
        assert!(!app.state.sessions[0].tabs[0]
            .popup_panes
            .contains_key(&popup_pane));
        assert!(app.state.sessions[0].tabs[1]
            .popup_panes
            .contains_key(&popup_pane));

        let runtimes: Vec<_> = app.terminal_runtimes.drain().collect();
        for (_terminal_id, runtime) in runtimes {
            runtime.shutdown();
        }
    }

    #[tokio::test]
    async fn api_pane_popup_exit_removes_popup_and_restores_focus() {
        let mut app = app_with_session();
        let root_pane = app.state.sessions[0].tabs[0].root_pane;
        let public_root_id = app.public_pane_id(0, root_pane).unwrap();

        let response = app.handle_pane_popup(
            "req".into(),
            PanePopupParams {
                target_pane_id: public_root_id,
                cwd: None,
                focus: true,
                command: Some("sleep 60".into()),
                width: None,
                height: None,
                x: None,
                y: None,
            },
        );

        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::PaneInfo { pane } = success.result else {
            panic!("expected pane info response");
        };
        let (_, popup_pane) = app.parse_pane_id(&pane.pane_id).unwrap();
        assert_eq!(app.state.sessions[0].focused_pane_id(), Some(popup_pane));

        app.handle_internal_event(crate::events::AppEvent::PaneDied {
            interrupted: false,
            pane_id: popup_pane,
        });

        assert!(!app.state.sessions[0].tabs[0]
            .popup_panes
            .contains_key(&popup_pane));
        assert_eq!(app.state.sessions[0].focused_pane_id(), Some(root_pane));

        let runtimes: Vec<_> = app.terminal_runtimes.drain().collect();
        for (_terminal_id, runtime) in runtimes {
            runtime.shutdown();
        }
    }

    #[test]
    fn api_pane_focus_rejects_ambiguous_target() {
        let mut app = app_with_session();

        let response = app.handle_pane_focus(
            "req".into(),
            PaneFocusParams {
                pane_id: Some("1-1".into()),
                direction: Some(PaneDirection::Left),
            },
        );

        let value: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["error"]["code"], "invalid_request");
    }

    #[test]
    fn api_pane_resize_rejects_zero_amount() {
        let mut app = app_with_session();

        let response = app.handle_pane_resize(
            "req".into(),
            PaneResizeParams {
                direction: PaneDirection::Right,
                amount: 0,
            },
        );

        let value: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["error"]["code"], "invalid_request");
    }
}
