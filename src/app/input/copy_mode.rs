use crossterm::event::{KeyCode, KeyEventKind, KeyModifiers};

use crate::{
    app::{
        copy_search::{
            char_cell_width, display_width, next_match, query_ignores_case, CopySearchKey,
            CopySearchScan, PendingCopySearch, SearchDirection,
        },
        state::{CopyModeSelection, CopyModeState},
        App, AppState, Mode,
    },
    input::TerminalKey,
    selection::Selection,
    terminal::TerminalRuntimeRegistry,
};

impl App {
    pub(crate) fn handle_copy_mode_key(&mut self, key: TerminalKey) {
        if key.kind == KeyEventKind::Release {
            return;
        }
        if !self.state.copy_mode_search.active {
            match copy_mode_command_char(key) {
                Some('o') => {
                    self.state.exit_copy_mode(&self.terminal_runtimes, false);
                    self.launch_focused_scrollback(super::navigate::ScrollbackOpener::Pager);
                    return;
                }
                Some('O') => {
                    self.state.exit_copy_mode(&self.terminal_runtimes, false);
                    self.launch_focused_scrollback(super::navigate::ScrollbackOpener::Editor);
                    return;
                }
                _ => {}
            }
        }
        self.state
            .handle_copy_mode_key(&self.terminal_runtimes, key);
        if let Some(content) = self.state.request_clipboard_write.take() {
            if self
                .event_tx
                .try_send(crate::events::AppEvent::ClipboardWrite { content })
                .is_err()
            {
                tracing::warn!("failed to queue clipboard write event");
            }
        }
        self.start_requested_copy_search_scan();
    }

    pub(crate) fn start_requested_copy_search_scan(&mut self) {
        if let Some(key) = self.state.request_copy_search_scan.take() {
            self.start_copy_search_scan(key);
        }
    }

    /// Repeats a search on a thread that was too long for the main loop.
    fn start_copy_search_scan(&mut self, key: CopySearchKey) {
        let source = self
            .state
            .session_index()
            .and_then(|ws_idx| {
                self.state.runtime_for_pane_in_session_at(
                    &self.terminal_runtimes,
                    ws_idx,
                    key.pane_id,
                )
            })
            .map(|runtime| runtime.history_source());
        let (Some(source), Some(pending)) = (source, &self.state.copy_mode_search.pending) else {
            self.state.copy_mode_search.pending = None;
            return;
        };
        let repeat = pending.repeat(key, source);
        let tx = self.event_tx.clone();
        let spawned = std::thread::Builder::new()
            .name("gmux-copy-search".into())
            .spawn(move || {
                if let Some(scan) = repeat() {
                    let event = crate::events::AppEvent::CopySearchFinished(Box::new(scan));
                    let _ = tx.blocking_send(event);
                }
            });
        if let Err(err) = spawned {
            tracing::warn!(err = %err, "failed to start copy mode search thread");
            self.state.copy_mode_search.pending = None;
        }
    }

    pub(crate) fn handle_copy_mode_paste(&mut self, text: &str) -> bool {
        self.state.paste_copy_mode_search(text)
    }
}

impl AppState {
    pub(crate) fn enter_copy_mode(&mut self, terminal_runtimes: &TerminalRuntimeRegistry) {
        let Some(ws_idx) = self.session_index() else {
            return;
        };
        let Some(pane_id) = self.session().and_then(|ws| ws.focused_pane_id()) else {
            return;
        };
        let Some(info) = self.pane_info_by_id(pane_id).cloned() else {
            return;
        };
        if info.inner_rect.width == 0 || info.inner_rect.height == 0 {
            return;
        }

        let cursor = self
            .runtime_for_pane_in_session_at(terminal_runtimes, ws_idx, pane_id)
            .and_then(|rt| rt.cursor_state(info.inner_rect, true))
            .filter(|cursor| cursor.visible)
            .map(|cursor| {
                (
                    cursor.y.saturating_sub(info.inner_rect.y),
                    cursor.x.saturating_sub(info.inner_rect.x),
                )
            })
            .unwrap_or_else(|| (info.inner_rect.height.saturating_sub(1), 0));
        let entry_offset_from_bottom = self
            .pane_scroll_metrics(terminal_runtimes, pane_id)
            .map_or(0, |metrics| metrics.offset_from_bottom);

        self.clear_selection();
        self.copy_mode_search = Default::default();
        self.copy_mode = Some(CopyModeState {
            pane_id,
            cursor_row: cursor.0.min(info.inner_rect.height.saturating_sub(1)),
            cursor_col: cursor.1.min(info.inner_rect.width.saturating_sub(1)),
            entry_offset_from_bottom,
            selection: None,
        });
        self.mode = Mode::Copy;
    }

    pub(crate) fn handle_copy_mode_key(
        &mut self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        key: TerminalKey,
    ) {
        if self.copy_mode_search.active {
            self.handle_copy_mode_search_key(terminal_runtimes, key);
            return;
        }

        match key.code {
            KeyCode::Esc => {
                self.exit_copy_mode(terminal_runtimes, false);
                return;
            }
            KeyCode::Enter => {
                self.exit_copy_mode(terminal_runtimes, true);
                return;
            }
            KeyCode::Left => {
                self.move_copy_cursor(terminal_runtimes, 0, -1);
                return;
            }
            KeyCode::Down => {
                self.move_copy_cursor(terminal_runtimes, 1, 0);
                return;
            }
            KeyCode::Up => {
                self.move_copy_cursor(terminal_runtimes, -1, 0);
                return;
            }
            KeyCode::Right => {
                self.move_copy_cursor(terminal_runtimes, 0, 1);
                return;
            }
            KeyCode::PageUp => {
                self.scroll_copy_mode_page(terminal_runtimes, -1, false);
                return;
            }
            KeyCode::PageDown => {
                self.scroll_copy_mode_page(terminal_runtimes, 1, false);
                return;
            }
            KeyCode::Home => {
                self.copy_mode_line_edge(terminal_runtimes, false);
                return;
            }
            KeyCode::End => {
                self.copy_mode_line_edge(terminal_runtimes, true);
                return;
            }
            _ => {}
        }

        match (key.code, key.modifiers) {
            (KeyCode::Char('b'), mods) if mods.contains(KeyModifiers::CONTROL) => {
                self.scroll_copy_mode_page(terminal_runtimes, -1, false)
            }
            (KeyCode::Char('f'), mods) if mods.contains(KeyModifiers::CONTROL) => {
                self.scroll_copy_mode_page(terminal_runtimes, 1, false)
            }
            (KeyCode::Char('u'), mods) if mods.contains(KeyModifiers::CONTROL) => {
                self.scroll_copy_mode_page(terminal_runtimes, -1, true)
            }
            (KeyCode::Char('d'), mods) if mods.contains(KeyModifiers::CONTROL) => {
                self.scroll_copy_mode_page(terminal_runtimes, 1, true)
            }
            (KeyCode::Char('y'), mods) if mods.contains(KeyModifiers::CONTROL) => {
                self.scroll_copy_mode_lines(terminal_runtimes, -1, 1)
            }
            (KeyCode::Char('e'), mods) if mods.contains(KeyModifiers::CONTROL) => {
                self.scroll_copy_mode_lines(terminal_runtimes, 1, 1)
            }
            (KeyCode::Char('v'), mods) if mods.contains(KeyModifiers::CONTROL) => {
                self.begin_copy_mode_block_selection(terminal_runtimes)
            }
            _ => {}
        }

        let Some(ch) = copy_mode_command_char(key) else {
            return;
        };
        match ch {
            '/' => self.begin_copy_mode_search(SearchDirection::Forward),
            '?' => self.begin_copy_mode_search(SearchDirection::Backward),
            'n' => self.repeat_copy_mode_search(terminal_runtimes, false),
            'N' => self.repeat_copy_mode_search(terminal_runtimes, true),
            'q' => self.exit_copy_mode(terminal_runtimes, false),
            'y' => self.exit_copy_mode(terminal_runtimes, true),
            'v' | ' ' => self.begin_copy_mode_selection(terminal_runtimes),
            'V' => self.select_copy_mode_line(terminal_runtimes),
            'h' => self.move_copy_cursor(terminal_runtimes, 0, -1),
            'j' => self.move_copy_cursor(terminal_runtimes, 1, 0),
            'k' => self.move_copy_cursor(terminal_runtimes, -1, 0),
            'l' => self.move_copy_cursor(terminal_runtimes, 0, 1),
            'g' => self.copy_mode_history_top(terminal_runtimes),
            'G' => self.copy_mode_history_bottom(terminal_runtimes),
            '0' => self.copy_mode_line_edge(terminal_runtimes, false),
            '$' => self.copy_mode_line_edge(terminal_runtimes, true),
            '^' => self.copy_mode_first_non_blank(terminal_runtimes),
            'w' => self.copy_mode_word_motion(terminal_runtimes, WordMotion::NextStart),
            'b' => self.copy_mode_word_motion(terminal_runtimes, WordMotion::PreviousStart),
            'e' => self.copy_mode_word_motion(terminal_runtimes, WordMotion::NextEnd),
            '{' => self.copy_mode_paragraph(terminal_runtimes, -1),
            '}' => self.copy_mode_paragraph(terminal_runtimes, 1),
            '[' => self.copy_mode_prompt(terminal_runtimes, true),
            ']' => self.copy_mode_prompt(terminal_runtimes, false),
            _ => {}
        }
    }

    fn begin_copy_mode_search(&mut self, direction: SearchDirection) {
        self.copy_mode_search.prompt_direction = direction;
        self.copy_mode_search.query.clear();
        self.copy_mode_search.invalid_regex = None;
        self.copy_mode_search.active = true;
    }

    fn handle_copy_mode_search_key(
        &mut self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        key: TerminalKey,
    ) {
        match key.code {
            KeyCode::Esc => {
                self.copy_mode_search.query.clear();
                self.copy_mode_search.active = false;
            }
            KeyCode::Enter => {
                let query = if self.copy_mode_search.query.is_empty() {
                    self.copy_mode_search.last_query.clone()
                } else {
                    self.copy_mode_search.query.clone()
                };
                self.copy_mode_search.query.clear();
                self.copy_mode_search.active = false;
                if !query.is_empty() {
                    self.copy_mode_search.last_query = query;
                    self.copy_mode_search.direction = self.copy_mode_search.prompt_direction;
                    self.repeat_copy_mode_search(terminal_runtimes, false);
                }
            }
            KeyCode::Backspace => {
                self.copy_mode_search.query.pop();
            }
            KeyCode::Char('u') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.copy_mode_search.query.clear();
            }
            _ => {
                if let Some(ch) = copy_mode_command_char(key) {
                    self.copy_mode_search.query.push(ch);
                }
            }
        }
    }

    fn paste_copy_mode_search(&mut self, text: &str) -> bool {
        if self.mode != Mode::Copy || !self.copy_mode_search.active {
            return false;
        }

        self.copy_mode_search
            .query
            .extend(text.chars().filter(|ch| *ch == '\t' || !ch.is_control()));
        true
    }

    fn exit_copy_mode(&mut self, terminal_runtimes: &TerminalRuntimeRegistry, copy: bool) {
        let restore_scroll = self
            .copy_mode
            .map(|copy_mode| (copy_mode.pane_id, copy_mode.entry_offset_from_bottom));
        if copy {
            self.copy_selection(terminal_runtimes);
        } else {
            self.clear_selection();
        }
        if let Some((pane_id, offset_from_bottom)) = restore_scroll {
            self.set_pane_scroll_offset(terminal_runtimes, pane_id, offset_from_bottom);
        }
        self.copy_mode = None;
        self.copy_mode_search = Default::default();
        self.mode = if self.session().is_some() {
            Mode::Terminal
        } else {
            Mode::Navigate
        };
    }

    fn begin_copy_mode_selection(&mut self, terminal_runtimes: &TerminalRuntimeRegistry) {
        let Some(copy_mode) = self.copy_mode else {
            return;
        };
        let Some(info) = self.pane_info_by_id(copy_mode.pane_id).cloned() else {
            return;
        };
        if copy_mode.cursor_row >= info.inner_rect.height
            || copy_mode.cursor_col >= info.inner_rect.width
        {
            return;
        }

        let metrics = self.pane_scroll_metrics(terminal_runtimes, copy_mode.pane_id);
        self.selection = Some(Selection::anchor(
            copy_mode.pane_id,
            copy_mode.cursor_row,
            copy_mode.cursor_col,
            metrics,
        ));
        if let Some(copy_mode) = self.copy_mode.as_mut() {
            copy_mode.selection = Some(CopyModeSelection::Character);
        }
    }

    fn begin_copy_mode_block_selection(&mut self, terminal_runtimes: &TerminalRuntimeRegistry) {
        let Some(copy_mode) = self.copy_mode else {
            return;
        };
        let Some(info) = self.pane_info_by_id(copy_mode.pane_id).cloned() else {
            return;
        };
        if copy_mode.cursor_row >= info.inner_rect.height
            || copy_mode.cursor_col >= info.inner_rect.width
        {
            return;
        }

        let metrics = self.pane_scroll_metrics(terminal_runtimes, copy_mode.pane_id);
        self.selection = Some(Selection::rectangle_anchor(
            copy_mode.pane_id,
            copy_mode.cursor_row,
            copy_mode.cursor_col,
            metrics,
        ));
        if let Some(copy_mode) = self.copy_mode.as_mut() {
            copy_mode.selection = Some(CopyModeSelection::Block);
        }
    }

    fn select_copy_mode_line(&mut self, terminal_runtimes: &TerminalRuntimeRegistry) {
        let Some(mut copy_mode) = self.copy_mode else {
            return;
        };
        let Some(info) = self.pane_info_by_id(copy_mode.pane_id) else {
            return;
        };
        let end_col = info.inner_rect.width.saturating_sub(1);
        let metrics = self.pane_scroll_metrics(terminal_runtimes, copy_mode.pane_id);
        let anchor_row = Selection::absolute_row_for_viewport(copy_mode.cursor_row, metrics);
        self.selection = Some(Selection::line_range(
            copy_mode.pane_id,
            anchor_row,
            anchor_row,
            end_col,
        ));
        copy_mode.selection = Some(CopyModeSelection::Linewise { anchor_row });
        self.copy_mode = Some(copy_mode);
    }

    fn move_copy_cursor(
        &mut self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        row_delta: i16,
        col_delta: i16,
    ) {
        let Some(mut copy_mode) = self.copy_mode else {
            return;
        };
        let Some(info) = self.pane_info_by_id(copy_mode.pane_id).cloned() else {
            self.exit_copy_mode(terminal_runtimes, false);
            return;
        };

        if col_delta < 0 {
            copy_mode.cursor_col = copy_mode
                .cursor_col
                .saturating_sub(col_delta.unsigned_abs());
        } else if col_delta > 0 {
            copy_mode.cursor_col = copy_mode
                .cursor_col
                .saturating_add(col_delta as u16)
                .min(info.inner_rect.width.saturating_sub(1));
        }

        if row_delta < 0 {
            let delta = row_delta.unsigned_abs();
            if copy_mode.cursor_row >= delta {
                copy_mode.cursor_row -= delta;
            } else {
                self.scroll_pane_up(terminal_runtimes, copy_mode.pane_id, usize::from(delta));
                copy_mode.cursor_row = 0;
            }
        } else if row_delta > 0 {
            let delta = row_delta as u16;
            let bottom = info.inner_rect.height.saturating_sub(1);
            if copy_mode.cursor_row.saturating_add(delta) <= bottom {
                copy_mode.cursor_row += delta;
            } else {
                self.scroll_pane_down(terminal_runtimes, copy_mode.pane_id, usize::from(delta));
                copy_mode.cursor_row = bottom;
            }
        }

        self.copy_mode = Some(copy_mode);
        self.sync_copy_mode_selection(terminal_runtimes);
    }

    fn scroll_copy_mode_page(
        &mut self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        direction: i16,
        half_page: bool,
    ) {
        let Some(copy_mode) = self.copy_mode else {
            return;
        };
        let Some(info) = self.pane_info_by_id(copy_mode.pane_id).cloned() else {
            self.exit_copy_mode(terminal_runtimes, false);
            return;
        };
        let lines = copy_mode_page_lines(info.inner_rect.height, half_page);
        self.scroll_copy_mode_lines_with_state(
            terminal_runtimes,
            copy_mode,
            info,
            direction,
            lines,
        );
    }

    fn scroll_copy_mode_lines(
        &mut self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        direction: i16,
        lines: usize,
    ) {
        let Some(copy_mode) = self.copy_mode else {
            return;
        };
        let Some(info) = self.pane_info_by_id(copy_mode.pane_id).cloned() else {
            self.exit_copy_mode(terminal_runtimes, false);
            return;
        };
        self.scroll_copy_mode_lines_with_state(
            terminal_runtimes,
            copy_mode,
            info,
            direction,
            lines,
        );
    }

    fn scroll_copy_mode_lines_with_state(
        &mut self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        mut copy_mode: CopyModeState,
        info: crate::layout::PaneInfo,
        direction: i16,
        lines: usize,
    ) {
        if let Some(metrics) = self.pane_scroll_metrics(terminal_runtimes, copy_mode.pane_id) {
            if direction < 0 {
                let next_offset = metrics.offset_from_bottom.saturating_add(lines);
                if next_offset > metrics.max_offset_from_bottom {
                    let scrolled_lines = metrics
                        .max_offset_from_bottom
                        .saturating_sub(metrics.offset_from_bottom);
                    let cursor_lines = lines.saturating_sub(scrolled_lines);
                    self.set_pane_scroll_offset(
                        terminal_runtimes,
                        copy_mode.pane_id,
                        metrics.max_offset_from_bottom,
                    );
                    copy_mode.cursor_row = copy_mode
                        .cursor_row
                        .saturating_sub(cursor_lines.min(u16::MAX as usize) as u16);
                } else {
                    self.set_pane_scroll_offset(terminal_runtimes, copy_mode.pane_id, next_offset);
                }
            } else if metrics.offset_from_bottom < lines {
                let cursor_lines = lines.saturating_sub(metrics.offset_from_bottom);
                self.set_pane_scroll_offset(terminal_runtimes, copy_mode.pane_id, 0);
                copy_mode.cursor_row = copy_mode
                    .cursor_row
                    .saturating_add(cursor_lines.min(u16::MAX as usize) as u16)
                    .min(info.inner_rect.height.saturating_sub(1));
            } else {
                self.set_pane_scroll_offset(
                    terminal_runtimes,
                    copy_mode.pane_id,
                    metrics.offset_from_bottom - lines,
                );
            }
        } else if direction < 0 {
            self.scroll_pane_up(terminal_runtimes, copy_mode.pane_id, lines);
        } else {
            self.scroll_pane_down(terminal_runtimes, copy_mode.pane_id, lines);
        }
        self.copy_mode = Some(copy_mode);
        self.sync_copy_mode_selection(terminal_runtimes);
    }

    fn copy_mode_history_top(&mut self, terminal_runtimes: &TerminalRuntimeRegistry) {
        let Some(mut copy_mode) = self.copy_mode else {
            return;
        };
        let Some(metrics) = self.pane_scroll_metrics(terminal_runtimes, copy_mode.pane_id) else {
            return;
        };
        self.set_pane_scroll_offset(
            terminal_runtimes,
            copy_mode.pane_id,
            metrics.max_offset_from_bottom,
        );
        copy_mode.cursor_row = 0;
        self.copy_mode = Some(copy_mode);
        self.sync_copy_mode_selection(terminal_runtimes);
    }

    fn copy_mode_history_bottom(&mut self, terminal_runtimes: &TerminalRuntimeRegistry) {
        let Some(mut copy_mode) = self.copy_mode else {
            return;
        };
        let Some(info) = self.pane_info_by_id(copy_mode.pane_id) else {
            self.exit_copy_mode(terminal_runtimes, false);
            return;
        };
        self.set_pane_scroll_offset(terminal_runtimes, copy_mode.pane_id, 0);
        copy_mode.cursor_row = info.inner_rect.height.saturating_sub(1);
        self.copy_mode = Some(copy_mode);
        self.sync_copy_mode_selection(terminal_runtimes);
    }

    fn copy_mode_line_edge(&mut self, terminal_runtimes: &TerminalRuntimeRegistry, end: bool) {
        let Some(mut copy_mode) = self.copy_mode else {
            return;
        };
        let Some(info) = self.pane_info_by_id(copy_mode.pane_id) else {
            self.exit_copy_mode(terminal_runtimes, false);
            return;
        };
        copy_mode.cursor_col = if end {
            self.copy_mode_line_end_col(terminal_runtimes, copy_mode, info)
        } else {
            0
        };
        self.copy_mode = Some(copy_mode);
        self.sync_copy_mode_selection(terminal_runtimes);
    }

    fn copy_mode_line_end_col(
        &self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        copy_mode: CopyModeState,
        info: &crate::layout::PaneInfo,
    ) -> u16 {
        let max_col = info.inner_rect.width.saturating_sub(1);
        if copy_mode.selection == Some(CopyModeSelection::Block) {
            return self
                .copy_mode_block_line_end_col(terminal_runtimes, copy_mode, info)
                .unwrap_or(0)
                .min(max_col);
        }

        self.copy_mode_visible_row_text(terminal_runtimes, copy_mode.cursor_row)
            .map(|text| display_width(&text).saturating_sub(1))
            .unwrap_or(0)
            .min(max_col)
    }

    fn copy_mode_block_line_end_col(
        &self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        copy_mode: CopyModeState,
        info: &crate::layout::PaneInfo,
    ) -> Option<u16> {
        let selection = self.selection.as_ref()?;
        if !selection.is_rectangle() || selection.pane_id != copy_mode.pane_id {
            return None;
        }
        let ((start_row, _), (end_row, _)) = selection.ordered_cells();
        (start_row..=end_row).try_fold(0u16, |longest, row| {
            let row = usize::try_from(row).ok()?;
            let text = self.copy_mode_absolute_row_text(terminal_runtimes, copy_mode, info, row)?;
            Some(longest.max(display_width(&text).saturating_sub(1)))
        })
    }

    fn copy_mode_first_non_blank(&mut self, terminal_runtimes: &TerminalRuntimeRegistry) {
        let Some(mut copy_mode) = self.copy_mode else {
            return;
        };
        let Some(text) = self.copy_mode_visible_row_text(terminal_runtimes, copy_mode.cursor_row)
        else {
            return;
        };
        copy_mode.cursor_col = first_non_blank_col(&text).unwrap_or(0);
        self.copy_mode = Some(copy_mode);
        self.sync_copy_mode_selection(terminal_runtimes);
    }

    fn copy_mode_word_motion(
        &mut self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        motion: WordMotion,
    ) {
        let Some(mut copy_mode) = self.copy_mode else {
            return;
        };
        let Some(info) = self.pane_info_by_id(copy_mode.pane_id) else {
            self.exit_copy_mode(terminal_runtimes, false);
            return;
        };
        let Some(text) = self.copy_mode_visible_row_text(terminal_runtimes, copy_mode.cursor_row)
        else {
            return;
        };
        let Some(col) = word_motion_target(&text, copy_mode.cursor_col, motion) else {
            return;
        };
        copy_mode.cursor_col = col.min(info.inner_rect.width.saturating_sub(1));
        self.copy_mode = Some(copy_mode);
        self.sync_copy_mode_selection(terminal_runtimes);
    }

    fn copy_mode_paragraph(&mut self, terminal_runtimes: &TerminalRuntimeRegistry, direction: i16) {
        let Some(copy_mode) = self.copy_mode else {
            return;
        };
        let Some(pane_height) = self
            .pane_info_by_id(copy_mode.pane_id)
            .map(|info| info.inner_rect.height)
        else {
            self.exit_copy_mode(terminal_runtimes, false);
            return;
        };
        let limit = self
            .pane_scroll_metrics(terminal_runtimes, copy_mode.pane_id)
            .map(|metrics| metrics.max_offset_from_bottom + metrics.viewport_rows)
            .unwrap_or(pane_height as usize)
            .clamp(1, 1000);

        for _ in 0..limit {
            let before = self.copy_mode;
            let before_offset = self
                .pane_scroll_metrics(terminal_runtimes, copy_mode.pane_id)
                .map(|metrics| metrics.offset_from_bottom);

            self.move_copy_cursor(terminal_runtimes, direction, 0);

            let Some(after) = self.copy_mode else {
                return;
            };
            if self
                .copy_mode_visible_row_text(terminal_runtimes, after.cursor_row)
                .is_some_and(|text| text.trim().is_empty())
            {
                return;
            }

            let Some(after_metrics) = self.pane_scroll_metrics(terminal_runtimes, after.pane_id)
            else {
                continue;
            };
            let did_not_move =
                before == self.copy_mode && before_offset == Some(after_metrics.offset_from_bottom);
            let at_top = direction < 0
                && after.cursor_row == 0
                && after_metrics.offset_from_bottom == after_metrics.max_offset_from_bottom;
            let at_bottom = direction > 0
                && after.cursor_row + 1 >= pane_height
                && after_metrics.offset_from_bottom == 0;
            if did_not_move || at_top || at_bottom {
                return;
            }
        }
    }

    fn copy_mode_prompt(&mut self, terminal_runtimes: &TerminalRuntimeRegistry, backward: bool) {
        let Some(copy_mode) = self.copy_mode else {
            return;
        };
        let Some(info) = self.pane_info_by_id(copy_mode.pane_id).cloned() else {
            self.exit_copy_mode(terminal_runtimes, false);
            return;
        };
        let viewport_top = self
            .pane_scroll_metrics(terminal_runtimes, copy_mode.pane_id)
            .map_or(0, |metrics| {
                metrics
                    .max_offset_from_bottom
                    .saturating_sub(metrics.offset_from_bottom)
            });
        let row = viewport_top + usize::from(copy_mode.cursor_row);
        let prompt = self
            .session_index()
            .and_then(|ws_idx| {
                self.runtime_for_pane_in_session_at(terminal_runtimes, ws_idx, copy_mode.pane_id)
            })
            .and_then(|runtime| runtime.prompt_row(row, backward));
        if let Some(prompt) = prompt {
            self.move_copy_mode_cursor_to_absolute_row(
                terminal_runtimes,
                copy_mode,
                info,
                prompt,
                0,
            );
        }
    }

    fn copy_mode_visible_row_text(
        &self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        viewport_row: u16,
    ) -> Option<String> {
        let copy_mode = self.copy_mode?;
        let ws_idx = self.session_index()?;
        let info = self.pane_info_by_id(copy_mode.pane_id)?;
        if viewport_row >= info.inner_rect.height || info.inner_rect.width == 0 {
            return None;
        }
        let metrics = self.pane_scroll_metrics(terminal_runtimes, copy_mode.pane_id);
        let row_selection = Selection::range(
            copy_mode.pane_id,
            viewport_row,
            0,
            info.inner_rect.width.saturating_sub(1),
            metrics,
        );
        self.runtime_for_pane_in_session_at(terminal_runtimes, ws_idx, copy_mode.pane_id)?
            .extract_selection(&row_selection)
    }

    fn copy_mode_absolute_row_text(
        &self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        copy_mode: CopyModeState,
        info: &crate::layout::PaneInfo,
        absolute_row: usize,
    ) -> Option<String> {
        let ws_idx = self.session_index()?;
        if info.inner_rect.width == 0 {
            return None;
        }
        let absolute_row: u32 = absolute_row.try_into().ok()?;
        let row_selection = Selection::line_range(
            copy_mode.pane_id,
            absolute_row,
            absolute_row,
            info.inner_rect.width.saturating_sub(1),
        );
        self.runtime_for_pane_in_session_at(terminal_runtimes, ws_idx, copy_mode.pane_id)?
            .extract_selection(&row_selection)
    }

    /// Jump to the next match in the direction of the last search, or against it.
    fn repeat_copy_mode_search(
        &mut self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        reverse: bool,
    ) {
        let search = &mut self.copy_mode_search;
        let query = search.last_query.clone();
        if query.is_empty() {
            return;
        }
        let direction = if reverse {
            search.direction.reversed()
        } else {
            search.direction
        };
        if let Some(pending) = search.pending.as_mut() {
            if pending.is_for_query(&query) {
                pending.jumps.push(direction);
                return;
            }
        }
        search.pending = None;

        let Some(copy_mode) = self.copy_mode else {
            return;
        };
        let Some(width) = self
            .pane_info_by_id(copy_mode.pane_id)
            .map(|info| info.inner_rect.width)
        else {
            self.exit_copy_mode(terminal_runtimes, false);
            return;
        };
        let Some(source) = self
            .session_index()
            .and_then(|ws_idx| {
                self.runtime_for_pane_in_session_at(terminal_runtimes, ws_idx, copy_mode.pane_id)
            })
            .map(|runtime| runtime.history_source())
        else {
            return;
        };
        let key = CopySearchKey {
            pane_id: copy_mode.pane_id,
            ignore_case: self.copy_search_smart_case && query_ignores_case(&query),
            query,
            width,
            revision: source.content_revision(),
        };
        if self.copy_mode_search.searched.as_ref() == Some(&key) {
            self.jump_to_copy_mode_match(terminal_runtimes, direction);
            return;
        }

        let mut scan = match CopySearchScan::new(key, source) {
            Ok(scan) => scan,
            Err(err) => {
                self.copy_mode_search.clear_matches();
                self.copy_mode_search.invalid_regex = Some(err.to_string());
                return;
            }
        };
        self.copy_mode_search.invalid_regex = None;
        let pending = PendingCopySearch::new(&scan, direction);
        let finished = scan.run_inline();
        self.copy_mode_search.pending = Some(pending);
        if finished {
            self.finish_copy_search_scan(terminal_runtimes, scan);
            return;
        }
        let same_query = self
            .copy_mode_search
            .searched
            .as_ref()
            .is_some_and(|searched| searched.query == scan.key.query);
        if !same_query {
            self.copy_mode_search.clear_matches();
        }
        self.request_copy_search_scan = Some(scan.key);
    }

    /// Take over the matches of a scan and make the jumps that waited for it.
    /// Asks for another scan if the rows were replaced in the meantime, and does
    /// nothing if this one was given up.
    pub(crate) fn finish_copy_search_scan(
        &mut self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        mut scan: CopySearchScan,
    ) {
        let search = &mut self.copy_mode_search;
        let Some(mut pending) = search.pending.take_if(|pending| pending.is_for_scan(&scan)) else {
            return;
        };
        if !scan.catch_up() {
            search.clear_matches();
            search.pending = Some(pending);
            self.request_copy_search_scan = Some(scan.key);
            return;
        }
        search.matches = scan.matches;
        search.current_match = None;
        search.searched = Some(scan.key);
        for direction in std::mem::take(&mut pending.jumps) {
            self.jump_to_copy_mode_match(terminal_runtimes, direction);
        }
    }

    fn jump_to_copy_mode_match(
        &mut self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        direction: SearchDirection,
    ) {
        let Some(copy_mode) = self.copy_mode else {
            return;
        };
        let Some(info) = self.pane_info_by_id(copy_mode.pane_id).cloned() else {
            self.exit_copy_mode(terminal_runtimes, false);
            return;
        };
        if info.inner_rect.width == 0 || info.inner_rect.height == 0 {
            return;
        }
        let metrics = self.pane_scroll_metrics(terminal_runtimes, copy_mode.pane_id);
        let row = Selection::absolute_row_for_viewport(copy_mode.cursor_row, metrics);
        let search = &mut self.copy_mode_search;
        search.current_match = next_match(&search.matches, direction, row, copy_mode.cursor_col);
        let Some(found) = search.current_match.map(|index| search.matches[index]) else {
            return;
        };
        self.move_copy_mode_cursor_to_absolute_row(
            terminal_runtimes,
            copy_mode,
            info,
            found.row as usize,
            found.start_col,
        );
    }

    fn move_copy_mode_cursor_to_absolute_row(
        &mut self,
        terminal_runtimes: &TerminalRuntimeRegistry,
        mut copy_mode: CopyModeState,
        info: crate::layout::PaneInfo,
        absolute_row: usize,
        cursor_col: u16,
    ) {
        let pane_height = usize::from(info.inner_rect.height);
        let mut viewport_top = self
            .pane_scroll_metrics(terminal_runtimes, copy_mode.pane_id)
            .map(|metrics| {
                metrics
                    .max_offset_from_bottom
                    .saturating_sub(metrics.offset_from_bottom)
            })
            .unwrap_or(0);

        if let Some(metrics) = self.pane_scroll_metrics(terminal_runtimes, copy_mode.pane_id) {
            let viewport_bottom = viewport_top.saturating_add(pane_height).saturating_sub(1);
            let should_center = absolute_row < viewport_top || absolute_row >= viewport_bottom;
            if should_center {
                viewport_top = absolute_row.saturating_sub(pane_height / 2);
            }
            viewport_top = viewport_top.min(metrics.max_offset_from_bottom);
            self.set_pane_scroll_offset(
                terminal_runtimes,
                copy_mode.pane_id,
                metrics.max_offset_from_bottom.saturating_sub(viewport_top),
            );
        }

        copy_mode.cursor_row = absolute_row
            .saturating_sub(viewport_top)
            .min(usize::from(info.inner_rect.height.saturating_sub(1)))
            as u16;
        copy_mode.cursor_col = cursor_col.min(info.inner_rect.width.saturating_sub(1));
        self.copy_mode = Some(copy_mode);
        self.sync_copy_mode_selection(terminal_runtimes);
    }

    fn sync_copy_mode_selection(&mut self, terminal_runtimes: &TerminalRuntimeRegistry) {
        let Some(copy_mode) = self.copy_mode else {
            return;
        };
        let Some(selection) = copy_mode.selection else {
            return;
        };
        let Some(info) = self.pane_info_by_id(copy_mode.pane_id).cloned() else {
            return;
        };
        match selection {
            CopyModeSelection::Character => {
                let screen_col = info.inner_rect.x.saturating_add(copy_mode.cursor_col);
                let screen_row = info.inner_rect.y.saturating_add(copy_mode.cursor_row);
                self.update_selection_cursor(
                    terminal_runtimes,
                    copy_mode.pane_id,
                    screen_col,
                    screen_row,
                );
            }
            CopyModeSelection::Block => {
                let screen_col = info.inner_rect.x.saturating_add(copy_mode.cursor_col);
                let screen_row = info.inner_rect.y.saturating_add(copy_mode.cursor_row);
                self.update_selection_cursor(
                    terminal_runtimes,
                    copy_mode.pane_id,
                    screen_col,
                    screen_row,
                );
            }
            CopyModeSelection::Linewise { anchor_row } => {
                let metrics = self.pane_scroll_metrics(terminal_runtimes, copy_mode.pane_id);
                let cursor_row =
                    Selection::absolute_row_for_viewport(copy_mode.cursor_row, metrics);
                self.selection = Some(Selection::line_range(
                    copy_mode.pane_id,
                    anchor_row,
                    cursor_row,
                    info.inner_rect.width.saturating_sub(1),
                ));
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WordMotion {
    NextStart,
    PreviousStart,
    NextEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WordSpan {
    start: u16,
    end: u16,
}

fn first_non_blank_col(text: &str) -> Option<u16> {
    let mut col = 0u16;
    for ch in text.chars() {
        if !ch.is_whitespace() {
            return Some(col);
        }
        col = col.saturating_add(char_cell_width(ch));
    }
    None
}

fn word_motion_target(text: &str, cursor_col: u16, motion: WordMotion) -> Option<u16> {
    let spans = word_spans(text);
    match motion {
        WordMotion::NextStart => spans
            .iter()
            .enumerate()
            .find_map(|(idx, span)| {
                if cursor_col < span.start {
                    Some(span.start)
                } else if cursor_col >= span.start && cursor_col <= span.end {
                    spans.get(idx + 1).map(|next| next.start)
                } else {
                    None
                }
            })
            .or_else(|| {
                display_width(text)
                    .checked_sub(1)
                    .filter(|end_col| *end_col > cursor_col)
            }),
        WordMotion::PreviousStart => spans
            .iter()
            .rev()
            .find(|span| span.start < cursor_col)
            .map(|span| span.start),
        WordMotion::NextEnd => spans.iter().find_map(|span| {
            if cursor_col < span.end {
                Some(span.end)
            } else {
                None
            }
        }),
    }
}

fn word_spans(text: &str) -> Vec<WordSpan> {
    let mut spans = Vec::new();
    let mut col = 0u16;
    let mut start = None;

    for ch in text.chars() {
        let width = char_cell_width(ch);
        if ch.is_whitespace() {
            if let Some(start_col) = start.take() {
                spans.push(WordSpan {
                    start: start_col,
                    end: col.saturating_sub(1),
                });
            }
        } else if start.is_none() {
            start = Some(col);
        }
        col = col.saturating_add(width);
    }

    if let Some(start_col) = start {
        spans.push(WordSpan {
            start: start_col,
            end: col.saturating_sub(1),
        });
    }
    spans
}

fn copy_mode_page_lines(height: u16, half_page: bool) -> usize {
    if height <= 2 {
        1
    } else if half_page {
        usize::from(height / 2)
    } else {
        usize::from(height - 2)
    }
}

fn copy_mode_command_char(key: TerminalKey) -> Option<char> {
    if !key.modifiers.difference(KeyModifiers::SHIFT).is_empty() {
        return None;
    }

    if let Some(ch) = key.shifted_codepoint.and_then(char::from_u32) {
        return Some(ch);
    }

    let KeyCode::Char(ch) = key.code else {
        return None;
    };
    if key.modifiers.contains(KeyModifiers::SHIFT) {
        Some(shifted_ascii_char(ch).unwrap_or(ch))
    } else {
        Some(ch)
    }
}

fn shifted_ascii_char(ch: char) -> Option<char> {
    match ch {
        'a'..='z' => Some(ch.to_ascii_uppercase()),
        '1' => Some('!'),
        '2' => Some('@'),
        '3' => Some('#'),
        '4' => Some('$'),
        '5' => Some('%'),
        '6' => Some('^'),
        '7' => Some('&'),
        '8' => Some('*'),
        '9' => Some('('),
        '0' => Some(')'),
        '-' => Some('_'),
        '=' => Some('+'),
        '[' => Some('{'),
        ']' => Some('}'),
        '\\' => Some('|'),
        ';' => Some(':'),
        '\'' => Some('"'),
        ',' => Some('<'),
        '.' => Some('>'),
        '/' => Some('?'),
        '`' => Some('~'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::super::{app_for_mouse_test, numbered_lines_bytes, unique_temp_path, wait_for_file};
    use super::*;
    use crate::{events::AppEvent, workspace::Workspace};
    use ratatui::layout::Rect;
    use std::time::Duration;

    fn app_with_copy_runtime(
        runtime: impl FnOnce(u16, u16) -> crate::terminal::TerminalRuntime,
    ) -> (App, crate::layout::PaneId) {
        let mut app = app_for_mouse_test();
        let mut ws = Workspace::test_new("test");
        let pane_id = ws.tabs[0].root_pane;
        let pane_infos = ws.tabs[0].layout.panes(Rect::new(0, 0, 20, 5));
        let info = pane_infos[0].clone();
        ws.tabs[0].runtimes.insert(
            pane_id,
            runtime(info.inner_rect.width, info.inner_rect.height),
        );
        app.state.sessions = vec![ws];
        app.state.active_session = Some(0);
        app.state.selected_session = 0;
        app.state.mode = Mode::Terminal;
        app.state.view.pane_infos = pane_infos;
        (app, pane_id)
    }

    fn app_with_copy_screen(bytes: &[u8]) -> (App, crate::layout::PaneId) {
        app_with_copy_runtime(|cols, rows| {
            crate::terminal::TerminalRuntime::test_with_screen_bytes(cols, rows, bytes)
        })
    }

    fn app_with_copy_scrollback(bytes: &[u8]) -> (App, crate::layout::PaneId) {
        app_with_copy_runtime(|cols, rows| {
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                cols,
                rows,
                16 * 1024,
                bytes,
            )
        })
    }

    fn copy_mode_clipboard_text(app: &mut App) -> String {
        match app.event_rx.try_recv().expect("clipboard event") {
            AppEvent::ClipboardWrite { content } => {
                String::from_utf8(content).expect("utf8 clipboard")
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    fn copy_mode_viewport_top_row(app: &App, pane_id: crate::layout::PaneId) -> usize {
        let metrics = app
            .state
            .runtime_for_pane_in_session_at(&app.terminal_runtimes, 0, pane_id)
            .and_then(crate::terminal::TerminalRuntime::scroll_metrics)
            .expect("copy mode scroll metrics");
        metrics
            .max_offset_from_bottom
            .saturating_sub(metrics.offset_from_bottom)
    }

    fn copy_mode_offset_from_bottom(app: &App, pane_id: crate::layout::PaneId) -> usize {
        app.state
            .runtime_for_pane_in_session_at(&app.terminal_runtimes, 0, pane_id)
            .and_then(crate::terminal::TerminalRuntime::scroll_metrics)
            .expect("copy mode scroll metrics")
            .offset_from_bottom
    }

    fn copy_mode_scroll_metrics(
        app: &App,
        pane_id: crate::layout::PaneId,
    ) -> crate::pane::ScrollMetrics {
        app.state
            .runtime_for_pane_in_session_at(&app.terminal_runtimes, 0, pane_id)
            .and_then(crate::terminal::TerminalRuntime::scroll_metrics)
            .expect("copy mode scroll metrics")
    }

    fn copy_mode_cursor_absolute_row(app: &App, pane_id: crate::layout::PaneId) -> usize {
        copy_mode_viewport_top_row(app, pane_id)
            + usize::from(app.state.copy_mode.expect("copy mode").cursor_row)
    }

    fn enter_copy_mode_search(app: &mut App, query: &str) {
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('/'), KeyModifiers::empty()));
        for ch in query.chars() {
            app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char(ch), KeyModifiers::empty()));
        }
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Enter, KeyModifiers::empty()));
    }

    #[tokio::test]
    async fn enter_copy_mode_tracks_focused_pane() {
        let (mut app, pane_id) = app_with_copy_screen(b"alpha\nbeta\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        assert_eq!(app.state.mode, Mode::Copy);
        assert_eq!(app.state.copy_mode.expect("copy mode").pane_id, pane_id);
    }

    #[tokio::test]
    async fn copy_mode_ctrl_b_and_ctrl_f_use_full_page_size() {
        let bytes = numbered_lines_bytes(64);
        let (mut app, pane_id) = app_with_copy_scrollback(&bytes);
        app.state.enter_copy_mode(&app.terminal_runtimes);
        let height = app.state.copy_mode.expect("copy mode").cursor_row + 1;
        let expected_lines = copy_mode_page_lines(height, false);

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
        assert_eq!(copy_mode_offset_from_bottom(&app, pane_id), expected_lines);

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert_eq!(copy_mode_offset_from_bottom(&app, pane_id), 0);
        assert_eq!(app.state.mode, Mode::Copy);
    }

    #[tokio::test]
    async fn copy_mode_ctrl_y_and_ctrl_e_scroll_single_lines() {
        let bytes = numbered_lines_bytes(64);
        let (mut app, pane_id) = app_with_copy_scrollback(&bytes);
        app.state.enter_copy_mode(&app.terminal_runtimes);

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert_eq!(copy_mode_offset_from_bottom(&app, pane_id), 1);

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert_eq!(copy_mode_offset_from_bottom(&app, pane_id), 0);
        assert_eq!(app.state.mode, Mode::Copy);
    }

    #[tokio::test]
    async fn copy_mode_word_motions_use_visible_row_words() {
        let (mut app, _) = app_with_copy_screen(b"foo bar baz\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 0;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('w'), KeyModifiers::empty()));
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_col, 4);

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('e'), KeyModifiers::empty()));
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_col, 6);

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('b'), KeyModifiers::empty()));
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_col, 4);
    }

    #[tokio::test]
    async fn copy_mode_w_at_last_word_jumps_to_line_end() {
        let (mut app, _) = app_with_copy_screen(b"'combined',\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 0;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('w'), KeyModifiers::empty()));

        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_col, 10);
    }

    #[tokio::test]
    async fn copy_mode_brackets_jump_between_shell_prompts() {
        let mut bytes = Vec::new();
        for command in 0..3 {
            bytes.extend_from_slice(b"\x1b]133;A\x07$ \x1b]133;B\x07run\r\n\x1b]133;C\x07");
            for line in 0..6 {
                bytes.extend_from_slice(format!("out {command} {line}\r\n").as_bytes());
            }
            bytes.extend_from_slice(b"\x1b]133;D;0\x07");
        }
        let (mut app, pane_id) = app_with_copy_scrollback(&bytes);
        app.state.enter_copy_mode(&app.terminal_runtimes);
        let mut jump = |key: char| {
            app.state.handle_copy_mode_key(
                &app.terminal_runtimes,
                TerminalKey::new(KeyCode::Char(key), KeyModifiers::empty()),
            );
            copy_mode_cursor_absolute_row(&app, pane_id)
        };

        assert_eq!(['[', '[', '[', '['].map(&mut jump), [14, 7, 0, 0]);
        assert_eq!([']', ']', ']'].map(&mut jump), [7, 14, 14]);
    }

    #[tokio::test]
    async fn copy_mode_dollar_moves_to_visible_line_end() {
        let (mut app, _) = app_with_copy_screen(b"abc\r\n   \r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 0;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('$'), KeyModifiers::empty()));
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_col, 2);

        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 1;
            copy_mode.cursor_col = 2;
        }
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::End, KeyModifiers::empty()));
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_col, 0);
    }

    #[tokio::test]
    async fn copy_mode_slash_search_moves_to_visible_match() {
        let (mut app, _) = app_with_copy_screen(b"alpha\r\nbeta\r\ngamma\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 0;
        }

        enter_copy_mode_search(&mut app, "beta");

        let copy_mode = app.state.copy_mode.expect("copy mode");
        assert_eq!(copy_mode.cursor_row, 1);
        assert_eq!(copy_mode.cursor_col, 0);
        assert_eq!(app.state.copy_mode_search.last_query, "beta");
        assert_eq!(app.state.copy_mode_search.matches.len(), 1);
        assert_eq!(app.state.copy_mode_search.current_match, Some(0));
        assert!(!app.state.copy_mode_search.active);
    }

    #[tokio::test]
    async fn copy_mode_search_accepts_paste() {
        let (mut app, _) = app_with_copy_screen(b"alpha\r\nbeta\r\ngamma\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 0;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('/'), KeyModifiers::empty()));
        app.handle_paste("beta\n".to_string()).await;
        assert_eq!(app.state.copy_mode_search.query, "beta");
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Enter, KeyModifiers::empty()));

        let copy_mode = app.state.copy_mode.expect("copy mode");
        assert_eq!(copy_mode.cursor_row, 1);
        assert_eq!(copy_mode.cursor_col, 0);
        assert_eq!(app.state.copy_mode_search.last_query, "beta");
    }

    #[tokio::test]
    async fn copy_mode_slash_search_uses_regex() {
        let (mut app, _) = app_with_copy_screen(b"task-1\r\ntask-20\r\njob-3\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 0;
        }

        enter_copy_mode_search(&mut app, r"task-\d+");

        let copy_mode = app.state.copy_mode.expect("copy mode");
        assert_eq!(copy_mode.cursor_row, 1);
        assert_eq!(copy_mode.cursor_col, 0);
        assert_eq!(app.state.copy_mode_search.matches.len(), 2);
        assert_eq!(app.state.copy_mode_search.current_match, Some(1));
    }

    #[tokio::test]
    async fn copy_mode_invalid_regex_records_error_without_moving() {
        let (mut app, _) = app_with_copy_screen(b"alpha\r\nbeta\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 0;
        }

        enter_copy_mode_search(&mut app, "[");

        let copy_mode = app.state.copy_mode.expect("copy mode");
        assert_eq!(copy_mode.cursor_row, 0);
        assert_eq!(copy_mode.cursor_col, 0);
        assert_eq!(app.state.copy_mode_search.last_query, "[");
        assert!(app.state.copy_mode_search.matches.is_empty());
        assert_eq!(app.state.copy_mode_search.current_match, None);
        assert!(app.state.copy_mode_search.invalid_regex.is_some());
    }

    #[tokio::test]
    async fn copy_mode_slash_search_wraps_into_scrollback() {
        let mut text = String::new();
        for row in 0..32 {
            if row == 3 {
                text.push_str("needle row\r\n");
            } else {
                text.push_str(&format!("row {row:02}\r\n"));
            }
        }
        let (mut app, pane_id) = app_with_copy_scrollback(text.as_bytes());
        app.state.enter_copy_mode(&app.terminal_runtimes);

        enter_copy_mode_search(&mut app, "needle");

        assert_eq!(copy_mode_cursor_absolute_row(&app, pane_id), 3);
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_col, 0);
    }

    #[tokio::test]
    async fn copy_mode_search_centers_lower_match_instead_of_hint_row() {
        let mut text = String::new();
        for row in 0..32 {
            if row == 15 {
                text.push_str("needle row\r\n");
            } else {
                text.push_str(&format!("row {row:02}\r\n"));
            }
        }
        let (mut app, pane_id) = app_with_copy_scrollback(text.as_bytes());
        app.state.enter_copy_mode(&app.terminal_runtimes);

        let metrics = copy_mode_scroll_metrics(&app, pane_id);
        app.state.set_pane_scroll_offset(
            &app.terminal_runtimes,
            pane_id,
            metrics.max_offset_from_bottom.saturating_sub(5),
        );
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 0;
        }

        enter_copy_mode_search(&mut app, "needle");

        let pane_height = app
            .state
            .pane_info_by_id(pane_id)
            .expect("pane info")
            .inner_rect
            .height;
        assert_eq!(copy_mode_cursor_absolute_row(&app, pane_id), 15);
        assert_eq!(
            app.state.copy_mode.expect("copy mode").cursor_row,
            pane_height / 2
        );
    }

    #[tokio::test]
    async fn copy_mode_n_and_shift_n_repeat_last_search() {
        let (mut app, _) = app_with_copy_screen(b"one needle\r\ntwo needle\r\nthree needle\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 0;
        }

        enter_copy_mode_search(&mut app, "needle");
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_row, 0);
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_col, 4);
        assert_eq!(app.state.copy_mode_search.matches.len(), 3);
        assert_eq!(app.state.copy_mode_search.current_match, Some(0));

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('n'), KeyModifiers::empty()));
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_row, 1);
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_col, 4);
        assert_eq!(app.state.copy_mode_search.current_match, Some(1));

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('n'), KeyModifiers::SHIFT));
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_row, 0);
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_col, 4);
        assert_eq!(app.state.copy_mode_search.current_match, Some(0));
    }

    fn press(app: &mut App, ch: char) {
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char(ch), KeyModifiers::empty()));
    }

    #[tokio::test]
    async fn copy_mode_question_mark_searches_backward() {
        let (mut app, _) = app_with_copy_screen(b"needle\r\nneedle\r\nneedle\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 2;
            copy_mode.cursor_col = 0;
        }
        let row = |app: &App| app.state.copy_mode.expect("copy mode").cursor_row;

        press(&mut app, '?');
        for ch in "needle".chars() {
            press(&mut app, ch);
        }
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Enter, KeyModifiers::empty()));
        assert_eq!(row(&app), 1);
        press(&mut app, 'n');
        assert_eq!(row(&app), 0);
        press(&mut app, 'N');
        assert_eq!(row(&app), 1);

        enter_copy_mode_search(&mut app, "needle");
        assert_eq!(row(&app), 2);
        press(&mut app, 'n');
        assert_eq!(row(&app), 0);
    }

    #[tokio::test]
    async fn copy_mode_search_scans_again_only_after_output() {
        let (mut app, pane_id) = app_with_copy_screen(b"needle\r\nneedle\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        enter_copy_mode_search(&mut app, "needle");
        let first = app.state.copy_mode_search.searched.clone();
        assert!(first.is_some());
        press(&mut app, 'n');
        assert_eq!(app.state.copy_mode_search.searched, first);

        app.state
            .runtime_for_pane_in_session_at(&app.terminal_runtimes, 0, pane_id)
            .expect("runtime")
            .test_process_pty_bytes(b"needle\r\n");
        press(&mut app, 'n');
        assert_ne!(app.state.copy_mode_search.searched, first);
        assert_eq!(app.state.copy_mode_search.matches.len(), 3);
    }

    #[tokio::test]
    async fn copy_mode_search_ignores_case_only_with_smart_case() {
        for (smart_case, query, expected) in [
            (false, "needle", 1),
            (true, "needle", 2),
            (true, "Needle", 1),
        ] {
            let (mut app, _) = app_with_copy_screen(b"needle\r\nNeedle\r\n");
            app.state.copy_search_smart_case = smart_case;
            app.state.enter_copy_mode(&app.terminal_runtimes);
            enter_copy_mode_search(&mut app, query);
            assert_eq!(app.state.copy_mode_search.matches.len(), expected);
        }
    }

    #[tokio::test]
    async fn long_copy_mode_search_finishes_on_a_thread() {
        let bytes = numbered_lines_bytes(100_000);
        let (mut app, _) = app_with_copy_runtime(|cols, rows| {
            crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
                cols, rows, 10_000_000, &bytes,
            )
        });
        app.state.enter_copy_mode(&app.terminal_runtimes);
        enter_copy_mode_search(&mut app, r"\d+");
        assert!(app.state.copy_mode_search.pending.is_some());
        press(&mut app, 'n');

        for reflowed in [true, false] {
            let event = tokio::time::timeout(Duration::from_secs(20), app.event_rx.recv())
                .await
                .expect("search result in time")
                .expect("search result");
            if reflowed {
                let pane_id = app.state.copy_mode.expect("copy mode").pane_id;
                let info = app.state.pane_info_by_id(pane_id).expect("pane");
                let rows = info.inner_rect.height;
                app.state
                    .runtime_for_pane_in_session_at(&app.terminal_runtimes, 0, pane_id)
                    .expect("runtime")
                    .resize(rows, 33, 0, 0);
            }
            app.handle_internal_event(event);
            assert_eq!(app.state.copy_mode_search.pending.is_some(), reflowed);
        }
        let search = &app.state.copy_mode_search;
        assert!(search.matches.len() > 10_000);
        assert_eq!(search.current_match, Some(1));

        enter_copy_mode_search(&mut app, "0");
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Esc, KeyModifiers::empty()));
        if let Ok(Some(event)) =
            tokio::time::timeout(Duration::from_millis(100), app.event_rx.recv()).await
        {
            app.handle_internal_event(event);
        }
        assert!(app.state.copy_mode_search.matches.is_empty());
    }

    #[tokio::test]
    async fn copy_mode_search_extends_visual_selection() {
        let (mut app, _) = app_with_copy_screen(b"alpha\r\nbeta\r\ngamma\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 0;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('v'), KeyModifiers::empty()));
        enter_copy_mode_search(&mut app, "gamma");

        let selection = app.state.selection.as_ref().expect("selection");
        let ((start_row, start_col), (end_row, end_col)) = selection.ordered_cells();
        assert_eq!((start_row, start_col), (0, 0));
        assert_eq!((end_row, end_col), (2, 0));
    }

    #[tokio::test]
    async fn copy_mode_esc_cancels_search_prompt_without_moving() {
        let (mut app, _) = app_with_copy_screen(b"alpha\r\nbeta\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 0;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('/'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('b'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Esc, KeyModifiers::empty()));

        let copy_mode = app.state.copy_mode.expect("copy mode");
        assert_eq!(copy_mode.cursor_row, 0);
        assert_eq!(copy_mode.cursor_col, 0);
        assert!(!app.state.copy_mode_search.active);
        assert!(app.state.copy_mode_search.query.is_empty());
        assert!(app.state.copy_mode_search.last_query.is_empty());
    }

    #[tokio::test]
    async fn copy_mode_shift_v_y_copies_visible_line() {
        let (mut app, _) = app_with_copy_screen(b"alpha\r\nbeta\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 1;
            copy_mode.cursor_col = 2;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('v'), KeyModifiers::SHIFT));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('y'), KeyModifiers::empty()));

        assert_eq!(copy_mode_clipboard_text(&mut app), "beta");
        assert_eq!(app.state.mode, Mode::Terminal);
    }

    #[tokio::test]
    async fn copy_mode_shift_v_extends_linewise_down() {
        let (mut app, _) = app_with_copy_screen(b"alpha\r\nbeta\r\ngamma\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 2;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('v'), KeyModifiers::SHIFT));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('j'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('y'), KeyModifiers::empty()));

        assert_eq!(copy_mode_clipboard_text(&mut app), "alpha\nbeta");
    }

    #[tokio::test]
    async fn copy_mode_shift_v_extends_linewise_up() {
        let (mut app, _) = app_with_copy_screen(b"alpha\r\nbeta\r\ngamma\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 1;
            copy_mode.cursor_col = 2;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('v'), KeyModifiers::SHIFT));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('k'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('y'), KeyModifiers::empty()));

        assert_eq!(copy_mode_clipboard_text(&mut app), "alpha\nbeta");
    }

    #[tokio::test]
    async fn copy_mode_shift_v_reverses_without_character_tail() {
        let (mut app, _) = app_with_copy_screen(b"alpha\r\nbeta\r\ngamma\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 1;
            copy_mode.cursor_col = 2;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('v'), KeyModifiers::SHIFT));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('j'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('k'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('k'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('y'), KeyModifiers::empty()));

        assert_eq!(copy_mode_clipboard_text(&mut app), "alpha\nbeta");
    }

    #[tokio::test]
    async fn copy_mode_shift_v_horizontal_motion_keeps_linewise_selection() {
        let (mut app, _) = app_with_copy_screen(b"alpha\r\nbeta\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 1;
            copy_mode.cursor_col = 2;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('v'), KeyModifiers::SHIFT));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('h'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('l'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('y'), KeyModifiers::empty()));

        assert_eq!(copy_mode_clipboard_text(&mut app), "beta");
    }

    #[tokio::test]
    async fn copy_mode_ctrl_v_copies_rectangular_selection() {
        let (mut app, _) = app_with_copy_screen(b"abcdef\r\nABCDEF\r\nuvwxyz\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 1;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('j'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('l'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('l'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('y'), KeyModifiers::empty()));

        assert_eq!(copy_mode_clipboard_text(&mut app), "bcd\nBCD");
    }

    #[tokio::test]
    async fn copy_mode_ctrl_v_copies_rectangular_selection_up_left() {
        let (mut app, _) = app_with_copy_screen(b"abcdef\r\nABCDEF\r\nuvwxyz\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 1;
            copy_mode.cursor_col = 3;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('h'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('h'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('k'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('y'), KeyModifiers::empty()));

        assert_eq!(copy_mode_clipboard_text(&mut app), "bcd\nBCD");
    }

    #[tokio::test]
    async fn copy_mode_ctrl_v_dollar_uses_longest_selected_line() {
        let (mut app, _) = app_with_copy_screen(b"abcdef\r\nAB\r\nz\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 2;
            copy_mode.cursor_col = 0;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('k'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('k'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('$'), KeyModifiers::empty()));

        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_col, 5);
        let selection = app.state.selection.as_ref().expect("selection");
        let ((start_row, start_col), (end_row, end_col)) = selection.ordered_cells();
        assert_eq!((start_row, start_col), (0, 0));
        assert_eq!((end_row, end_col), (2, 5));
    }

    #[tokio::test]
    async fn copy_mode_ctrl_v_extends_rectangular_selection_into_scrollback() {
        let bytes = numbered_lines_bytes(64);
        let (mut app, pane_id) = app_with_copy_scrollback(&bytes);
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 3;
        }

        let anchor_row = copy_mode_viewport_top_row(&app, pane_id);
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('l'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('l'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('k'), KeyModifiers::empty()));
        let cursor_row = copy_mode_viewport_top_row(&app, pane_id);
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('y'), KeyModifiers::empty()));

        assert!(cursor_row < anchor_row);
        let expected = (cursor_row..=anchor_row)
            .map(|row| format!("{row:06}").chars().skip(3).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(copy_mode_clipboard_text(&mut app), expected);
    }

    #[tokio::test]
    async fn copy_mode_shift_v_page_up_keeps_linewise_scrollback_selection() {
        let bytes = numbered_lines_bytes(64);
        let (mut app, pane_id) = app_with_copy_scrollback(&bytes);
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 2;
        }

        let anchor_row = copy_mode_viewport_top_row(&app, pane_id);
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('v'), KeyModifiers::SHIFT));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::PageUp, KeyModifiers::empty()));
        let cursor_row = copy_mode_viewport_top_row(&app, pane_id);
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('y'), KeyModifiers::empty()));

        assert!(cursor_row < anchor_row);
        let expected = (cursor_row..=anchor_row)
            .map(|row| format!("{row:06}"))
            .collect::<Vec<_>>()
            .join("\n");
        assert_eq!(copy_mode_clipboard_text(&mut app), expected);
        assert_eq!(copy_mode_offset_from_bottom(&app, pane_id), 0);
    }

    #[tokio::test]
    async fn copy_mode_selection_scroll_survives_view_recompute() {
        let bytes = numbered_lines_bytes(64);
        let (mut app, pane_id) = app_with_copy_scrollback(&bytes);
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('v'), KeyModifiers::empty()));
        crate::ui::compute_view_with_runtime_registry(
            &mut app.state,
            &app.terminal_runtimes,
            Rect::new(0, 0, 20, 5),
        );
        assert!(app.state.selection_viewport_pin.is_none());

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('k'), KeyModifiers::empty()));
        let scrolled_offset = copy_mode_offset_from_bottom(&app, pane_id);
        assert!(scrolled_offset > 0);

        crate::ui::compute_view_with_runtime_registry(
            &mut app.state,
            &app.terminal_runtimes,
            Rect::new(0, 0, 20, 5),
        );

        assert_eq!(copy_mode_offset_from_bottom(&app, pane_id), scrolled_offset);
    }

    #[tokio::test]
    async fn copy_mode_page_up_uses_tmux_page_size() {
        let bytes = numbered_lines_bytes(64);
        let (mut app, pane_id) = app_with_copy_scrollback(&bytes);
        app.state.enter_copy_mode(&app.terminal_runtimes);
        let height = app.state.copy_mode.expect("copy mode").cursor_row + 1;
        let expected_lines = copy_mode_page_lines(height, false);

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::PageUp, KeyModifiers::empty()));

        assert_eq!(copy_mode_offset_from_bottom(&app, pane_id), expected_lines);
    }

    #[tokio::test]
    async fn copy_mode_ctrl_u_moves_cursor_when_history_top_clamps() {
        let bytes = numbered_lines_bytes(64);
        let (mut app, pane_id) = app_with_copy_scrollback(&bytes);
        app.state.enter_copy_mode(&app.terminal_runtimes);
        let bottom = app.state.copy_mode.expect("copy mode").cursor_row;
        let lines = copy_mode_page_lines(bottom + 1, true);
        let metrics = copy_mode_scroll_metrics(&app, pane_id);
        assert!(metrics.max_offset_from_bottom >= lines);
        app.state.set_pane_scroll_offset(
            &app.terminal_runtimes,
            pane_id,
            metrics.max_offset_from_bottom - lines + 1,
        );
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = bottom;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('u'), KeyModifiers::CONTROL));

        let copy_mode = app.state.copy_mode.expect("copy mode");
        let expected_cursor_delta = 1;
        assert_eq!(
            copy_mode_offset_from_bottom(&app, pane_id),
            metrics.max_offset_from_bottom
        );
        assert_eq!(
            copy_mode.cursor_row,
            bottom.saturating_sub(expected_cursor_delta as u16)
        );
    }

    #[tokio::test]
    async fn copy_mode_ctrl_d_moves_cursor_when_live_bottom_clamps() {
        let bytes = numbered_lines_bytes(64);
        let (mut app, pane_id) = app_with_copy_scrollback(&bytes);
        app.state.enter_copy_mode(&app.terminal_runtimes);
        let bottom = app.state.copy_mode.expect("copy mode").cursor_row;
        let lines = copy_mode_page_lines(bottom + 1, true);
        assert!(lines > 1);
        app.state
            .set_pane_scroll_offset(&app.terminal_runtimes, pane_id, lines - 1);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('d'), KeyModifiers::CONTROL));

        let copy_mode = app.state.copy_mode.expect("copy mode");
        assert_eq!(copy_mode_offset_from_bottom(&app, pane_id), 0);
        assert_eq!(copy_mode.cursor_row, 1);
    }

    #[tokio::test]
    async fn copy_mode_q_exits_and_returns_to_bottom_after_scrollback() {
        let bytes = numbered_lines_bytes(64);
        let (mut app, pane_id) = app_with_copy_scrollback(&bytes);
        app.state.enter_copy_mode(&app.terminal_runtimes);

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::PageUp, KeyModifiers::empty()));
        assert!(copy_mode_offset_from_bottom(&app, pane_id) > 0);

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('q'), KeyModifiers::empty()));

        assert_eq!(app.state.mode, Mode::Terminal);
        assert!(app.state.copy_mode.is_none());
        assert_eq!(copy_mode_offset_from_bottom(&app, pane_id), 0);
    }

    #[tokio::test]
    async fn copy_mode_q_restores_entry_scrollback_offset() {
        let bytes = numbered_lines_bytes(64);
        let (mut app, pane_id) = app_with_copy_scrollback(&bytes);
        let entry_offset = 3;
        app.state
            .set_pane_scroll_offset(&app.terminal_runtimes, pane_id, entry_offset);
        assert_eq!(copy_mode_offset_from_bottom(&app, pane_id), entry_offset);

        app.state.enter_copy_mode(&app.terminal_runtimes);
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::PageUp, KeyModifiers::empty()));
        assert!(copy_mode_offset_from_bottom(&app, pane_id) > entry_offset);

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('q'), KeyModifiers::empty()));

        assert_eq!(app.state.mode, Mode::Terminal);
        assert!(app.state.copy_mode.is_none());
        assert_eq!(copy_mode_offset_from_bottom(&app, pane_id), entry_offset);
    }

    #[tokio::test]
    async fn shifted_punctuation_keys_work_with_enhanced_key_reporting() {
        let (mut app, _) = app_with_copy_screen(b"foo\r\n\r\nbar\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 2;
            copy_mode.cursor_col = 2;
        }

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('6'), KeyModifiers::SHIFT));
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_col, 0);

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char(']'), KeyModifiers::SHIFT));
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_row, 3);

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('['), KeyModifiers::SHIFT));
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_row, 1);

        app.handle_copy_mode_key(
            TerminalKey::new(KeyCode::Char(']'), KeyModifiers::SHIFT)
                .with_shifted_codepoint('}' as u32),
        );
        assert_eq!(app.state.copy_mode.expect("copy mode").cursor_row, 3);
    }

    #[tokio::test]
    async fn copy_mode_v_y_copies_selection_and_exits() {
        let (mut app, _) = app_with_copy_screen(b"alpha\nbeta\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        if let Some(copy_mode) = app.state.copy_mode.as_mut() {
            copy_mode.cursor_row = 0;
            copy_mode.cursor_col = 0;
        }
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('v'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('l'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('l'), KeyModifiers::empty()));
        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('y'), KeyModifiers::empty()));

        match app.event_rx.try_recv().expect("clipboard event") {
            AppEvent::ClipboardWrite { content } => assert_eq!(content, b"alp"),
            other => panic!("unexpected event: {other:?}"),
        }
        assert_eq!(app.state.mode, Mode::Terminal);
        assert!(app.state.copy_mode.is_none());
    }

    #[tokio::test]
    async fn copy_mode_o_opens_scrollback_in_pager() {
        let (mut app, _) = app_with_copy_screen(b"alpha\r\nbeta\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        let output_path = unique_temp_path("copy-mode-pager");
        app.state.terminal_pager = format!("sh -c 'cp \"$1\" {}' sh", output_path.display());

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('o'), KeyModifiers::empty()));

        let content = wait_for_file(&output_path);
        assert!(content.contains("alpha"));
        assert!(content.contains("beta"));
        assert_eq!(app.state.mode, Mode::Terminal);
        assert!(app.state.copy_mode.is_none());

        let _ = std::fs::remove_file(output_path);
    }

    #[tokio::test]
    async fn copy_mode_shift_o_opens_scrollback_in_editor() {
        let (mut app, _) = app_with_copy_screen(b"alpha\r\nbeta\r\n");
        app.state.enter_copy_mode(&app.terminal_runtimes);
        let output_path = unique_temp_path("copy-mode-editor");
        app.state.terminal_editor = format!("sh -c 'cp \"$1\" {}' sh", output_path.display());

        app.handle_copy_mode_key(TerminalKey::new(KeyCode::Char('O'), KeyModifiers::SHIFT));

        let content = wait_for_file(&output_path);
        assert!(content.contains("alpha"));
        assert!(content.contains("beta"));
        assert_eq!(app.state.mode, Mode::Terminal);
        assert!(app.state.copy_mode.is_none());

        let _ = std::fs::remove_file(output_path);
    }
}
