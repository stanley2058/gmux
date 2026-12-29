use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use crossterm::event::{KeyEventKind, KeyModifiers};
use ratatui::style::{Color, Modifier, Style};
use ratatui::{layout::Rect, Frame};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::{debug, error};
use unicode_width::UnicodeWidthChar;

use crate::layout::PaneId;
use crate::protocol::{self, CellData, CellSymbol};
#[cfg(unix)]
use crate::server::handoff_screens::{PaneScreens, PrimaryScreen, PrimaryScreenLayout};
use crate::sync::RecoveringMutex;

use super::{
    compression::{CompressionSlice, IdleCompression},
    effects::{PaneAlert, PaneEffects},
    input::{
        ghostty_encodes_legacy_key, ghostty_key_event_from_terminal_key,
        ghostty_mouse_encoder_for_terminal, ghostty_mouse_event_from_button_kind,
        ghostty_mouse_event_from_motion_kind, ghostty_mouse_event_from_wheel_kind,
    },
    kitty_keyboard::KittyKeyboardTracker,
    kitty_notification::{KittyNotification, KittyNotificationParser},
    osc::{
        contains_scrollback_clear_sequence, current_transient_default_color_owner,
        foreground_job_for_scrollback_clear, is_default_color_set_osc,
        maybe_filter_primary_screen_scrollback_clear, restore_host_terminal_theme_if_needed,
        write_host_accent_colors, write_host_terminal_theme, OscTracker,
    },
    render_hold::{HoldWatch, RenderHold},
};

const DEFAULT_DETECTION_ROWS: usize = 24;
const KITTY_GRAPHICS_REDRAW_SETTLE: Duration = Duration::from_millis(20);
/// Enough for real source-file copies while bounding what a program can queue.
const CLIPBOARD_WRITE_MAX_BYTES: usize = 192 * 1024;
const MODE_MOUSE_X10: u16 = 9;
const MODE_MOUSE_PRESS_RELEASE: u16 = 1000;
const MODE_MOUSE_BUTTON_MOTION: u16 = 1002;
const MODE_MOUSE_ANY_MOTION: u16 = 1003;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScrollMetrics {
    pub offset_from_bottom: usize,
    pub max_offset_from_bottom: usize,
    pub viewport_rows: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalCursorState {
    pub x: u16,
    pub y: u16,
    pub visible: bool,
    /// DECSCUSR parameter (0–6). 0 means terminal default.
    pub shape: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TerminalDirtyPatch {
    pub rows: Vec<(u16, Vec<CellData>)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TerminalDirtyPatchOutcome {
    Clean,
    Patch(TerminalDirtyPatch),
    Fallback,
}

/// The style of a cursor whose shape the program did not choose. No escape
/// sequence selects it, so it tells that case apart from a chosen block.
const UNCHOSEN_CURSOR_STYLE: crate::ghostty::CursorVisualStyle =
    crate::ghostty::CursorVisualStyle::BlockHollow;

fn decscusr_cursor_shape(style: crate::ghostty::CursorVisualStyle, blinking: bool) -> u8 {
    match (style, blinking) {
        (UNCHOSEN_CURSOR_STYLE, _) => 0,
        (crate::ghostty::CursorVisualStyle::Block, true) => 1,
        (crate::ghostty::CursorVisualStyle::Block, false) => 2,
        (crate::ghostty::CursorVisualStyle::Underline, true) => 3,
        (crate::ghostty::CursorVisualStyle::Underline, false) => 4,
        (crate::ghostty::CursorVisualStyle::Bar, true) => 5,
        (crate::ghostty::CursorVisualStyle::Bar, false) => 6,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputState {
    pub alternate_screen: bool,
    pub application_cursor: bool,
    pub bracketed_paste: bool,
    pub focus_reporting: bool,
    pub mouse_protocol_mode: crate::input::MouseProtocolMode,
    pub mouse_protocol_encoding: crate::input::MouseProtocolEncoding,
    pub mouse_alternate_scroll: bool,
    #[serde(default)]
    pub modify_other_keys: bool,
}

impl InputState {
    pub fn mouse_reporting_enabled(self) -> bool {
        self.mouse_protocol_mode.reporting_enabled()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ProcessBytesResult {
    pub request_render: bool,
    pub render_delay: Option<Duration>,
    /// The caller has to call [`PaneTerminal::watch_render_hold`] until it ends.
    pub watch_render_hold: bool,
    pub clipboard_writes: Vec<Vec<u8>>,
    pub alerts: Vec<PaneAlert>,
    pub terminal_responses: Vec<Bytes>,
}

pub(crate) struct GhosttyPaneTerminal {
    // A panic cannot interrupt a libghostty call, so the terminal is consistent
    // whenever this lock is released.
    pub core: RecoveringMutex<GhosttyPaneCore>,
    key_encoder: RecoveringMutex<crate::ghostty::KeyEncoder>,
    pending_pty_responses: Arc<RecoveringMutex<Vec<Bytes>>>,
    pending_clipboard_writes: Arc<RecoveringMutex<Vec<Vec<u8>>>>,
    effects: Arc<RecoveringMutex<PaneEffects>>,
}

pub(crate) struct GhosttyPaneCore {
    pub terminal: crate::ghostty::Terminal,
    /// Read it through [`GhosttyPaneCore::refresh_frame`].
    pub render_state: crate::ghostty::RenderState,
    render_hold: RenderHold,
    drawn_details: DrawnDetails,
    pub kitty_keyboard: KittyKeyboardTracker,
    pub initial_default_foreground: Option<crate::ghostty::RgbColor>,
    pub initial_default_background: Option<crate::ghostty::RgbColor>,
    pub host_terminal_theme: crate::terminal_theme::TerminalTheme,
    pub transient_default_color_owner_pgid: Option<u32>,
    pub osc_tracker: OscTracker,
    kitty_notification: KittyNotificationParser,
}

impl GhosttyPaneCore {
    /// Updates `render_state` to the terminal, unless the program is in the
    /// middle of drawing a frame.
    fn refresh_frame(&mut self) -> Result<(), crate::ghostty::Error> {
        if self.is_held() {
            return Ok(());
        }
        self.render_state.update(&self.terminal)
    }

    fn is_held(&self) -> bool {
        // Resizing ends a hold without any output.
        self.render_hold.is_active(Instant::now())
            && self
                .terminal
                .mode_get(crate::ghostty::MODE_SYNCHRONIZED_OUTPUT)
                .unwrap_or(false)
    }
}

pub(crate) struct PaneTerminal {
    pub(crate) ghostty: GhosttyPaneTerminal,
    compression: IdleCompression,
    content_revision: AtomicU64,
}

/// What decides which row a line of text is on, apart from dropped rows.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RowLayout {
    columns: u16,
    screen: crate::ghostty::ActiveScreen,
}

impl RowLayout {
    fn of(core: &GhosttyPaneCore) -> Option<Self> {
        Some(Self {
            columns: core.terminal.cols().ok()?,
            screen: core.terminal.active_screen().ok()?,
        })
    }
}

/// Row numbers of a pane, counted from the top of the scrollback. A full
/// scrollback drops its oldest rows on output, and that moves every other row.
pub(crate) struct PinnedRows {
    pane: Arc<PaneTerminal>,
    /// The newest row of the scrollback, which is dropped last, and its number.
    newest: Option<(crate::ghostty::TrackedRow, u32)>,
    layout: RowLayout,
}

pub(crate) struct RowSlice {
    /// How many rows were dropped since the last call.
    pub dropped: usize,
    pub text: String,
    pub is_last: bool,
}

/// The rows are no longer the ones that were pinned.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RowsReplaced;

impl PinnedRows {
    pub(crate) fn columns(&self) -> u16 {
        self.layout.columns
    }

    /// How many rows were dropped since the last call.
    pub(crate) fn dropped(&mut self) -> Result<usize, RowsReplaced> {
        let core = self.pane.ghostty.core.lock().map_err(|_| RowsReplaced)?;
        Self::count_dropped(&core, &mut self.newest, self.layout)
    }

    /// The text of up to `count` rows from `first` on, one line per row. Blank
    /// rows at the end are left out. `first` still counts rows that were dropped
    /// since the last call.
    pub(crate) fn read(&mut self, first: usize, count: usize) -> Result<RowSlice, RowsReplaced> {
        self.pane.compression.touch();
        let core = self.pane.ghostty.core.lock().map_err(|_| RowsReplaced)?;
        let dropped = Self::count_dropped(&core, &mut self.newest, self.layout)?;
        let first = first.saturating_sub(dropped);
        let total = core.terminal.total_rows().map_err(|_| RowsReplaced)?;
        let end = total.min(first + count);
        let text = if first < end {
            core.terminal
                .read_text_rows(first as u32, end as u32 - 1)
                .map_err(|_| RowsReplaced)?
        } else {
            String::new()
        };
        Ok(RowSlice {
            dropped,
            text,
            is_last: end == total || first >= end,
        })
    }

    fn count_dropped(
        core: &GhosttyPaneCore,
        newest: &mut Option<(crate::ghostty::TrackedRow, u32)>,
        layout: RowLayout,
    ) -> Result<usize, RowsReplaced> {
        if RowLayout::of(core) != Some(layout) {
            return Err(RowsReplaced);
        }
        let Some((tracked, row)) = newest else {
            return Ok(0);
        };
        let now = tracked.row().ok_or(RowsReplaced)?;
        let dropped = row.checked_sub(now).ok_or(RowsReplaced)?;
        *row = now;
        Ok(dropped as usize)
    }
}

impl Drop for PinnedRows {
    fn drop(&mut self) {
        // The terminal must not be in use while it forgets the row.
        let _core = self
            .pane
            .ghostty
            .core
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.newest = None;
    }
}

impl PaneTerminal {
    pub(crate) fn new(ghostty: GhosttyPaneTerminal) -> Self {
        Self {
            ghostty,
            compression: IdleCompression::default(),
            content_revision: AtomicU64::new(0),
        }
    }

    /// Changes whenever the text of the pane may have changed.
    pub fn content_revision(&self) -> u64 {
        self.content_revision.load(Ordering::Acquire)
    }

    /// Only after the change is made, or a reader could take the old text for
    /// the new revision.
    fn content_changed(&self) {
        self.content_revision.fetch_add(1, Ordering::Release);
    }

    /// Row numbers that stay valid while the pane prints. See [`PinnedRows`].
    pub(crate) fn pin_rows(self: &Arc<Self>) -> Option<PinnedRows> {
        let mut core = self.ghostty.core.lock().ok()?;
        let newest = core.terminal.scrollback_rows().ok()?.checked_sub(1);
        let newest = match newest.and_then(|row| u32::try_from(row).ok()) {
            Some(row) => Some((core.terminal.track_row(row).ok()?, row)),
            None => None,
        };
        let layout = RowLayout::of(&core)?;
        drop(core);
        Some(PinnedRows {
            pane: self.clone(),
            newest,
            layout,
        })
    }

    /// Compress scrollback in the background whenever the pane is quiet.
    pub fn start_idle_compression(self: &Arc<Self>) {
        self.compression.start(self);
    }

    pub(super) fn compress_slice(&self, activity: &mut Option<u64>) -> CompressionSlice {
        self.ghostty.compress_slice(activity)
    }

    pub fn process_pty_bytes(
        &self,
        pane_id: PaneId,
        shell_pid: u32,
        bytes: &[u8],
        response_writer: &mpsc::Sender<Bytes>,
    ) -> ProcessBytesResult {
        self.compression.touch();
        let result = self
            .ghostty
            .process_pty_bytes(pane_id, shell_pid, bytes, response_writer);
        self.content_changed();
        result
    }

    pub fn watch_render_hold(&self) -> HoldWatch {
        self.ghostty.watch_render_hold()
    }

    pub fn resize(
        &self,
        rows: u16,
        cols: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Vec<Bytes> {
        self.compression.touch();
        let responses = self
            .ghostty
            .resize(rows, cols, cell_width_px, cell_height_px);
        self.content_changed();
        responses
    }

    pub fn scroll_up(&self, lines: usize) {
        self.compression.touch();
        self.ghostty.scroll_up(lines);
    }

    pub fn scroll_down(&self, lines: usize) {
        self.compression.touch();
        self.ghostty.scroll_down(lines);
    }

    pub fn scroll_reset(&self) {
        self.compression.touch();
        self.ghostty.scroll_reset();
    }

    pub fn set_scroll_offset_from_bottom(&self, lines: usize) {
        self.compression.touch();
        self.ghostty.set_scroll_offset_from_bottom(lines);
    }

    pub fn scroll_metrics(&self) -> Option<ScrollMetrics> {
        self.ghostty.scroll_metrics()
    }

    pub fn input_state(&self) -> Option<InputState> {
        self.ghostty.input_state()
    }

    pub fn cursor_state(&self) -> Option<TerminalCursorState> {
        self.ghostty.cursor_state()
    }

    pub fn visible_text(&self) -> String {
        self.ghostty.visible_text()
    }

    pub fn visible_ansi(&self) -> String {
        self.ghostty.visible_ansi()
    }

    #[cfg(unix)]
    pub fn handoff_screens(&self) -> std::io::Result<PaneScreens> {
        self.ghostty.handoff_screens()
    }

    pub fn recent_text(&self, lines: usize) -> String {
        self.compression.touch();
        self.ghostty.recent_text(lines)
    }

    pub fn recent_ansi(&self, lines: usize) -> String {
        self.compression.touch();
        self.ghostty.recent_ansi(lines)
    }

    pub fn recent_unwrapped_text(&self, lines: usize) -> String {
        self.compression.touch();
        self.ghostty.recent_unwrapped_text(lines)
    }

    pub fn recent_unwrapped_ansi(&self, lines: usize) -> String {
        self.compression.touch();
        self.ghostty.recent_unwrapped_ansi(lines)
    }

    pub fn reported_cwd(&self) -> Option<String> {
        let core = self.ghostty.core.lock().ok()?;
        core.terminal.reported_cwd().ok()
    }

    /// The nearest row before or after `row` where a shell prompt starts,
    /// counted from the top of the scrollback.
    pub fn prompt_row(&self, row: usize, backward: bool) -> Option<usize> {
        self.compression.touch();
        let core = self.ghostty.core.lock().ok()?;
        let starts_prompt = |row: &usize| {
            u32::try_from(*row).is_ok_and(|row| core.terminal.row_starts_prompt(row) == Ok(true))
        };
        if backward {
            (0..row).rev().find(starts_prompt)
        } else {
            let total = core.terminal.scrollbar().ok()?.total;
            (row + 1..total).find(starts_prompt)
        }
    }

    pub fn extract_selection(&self, selection: &crate::selection::Selection) -> Option<String> {
        self.compression.touch();
        self.ghostty.extract_selection(selection)
    }

    pub fn render(&self, frame: &mut Frame, area: Rect, show_cursor: bool) {
        self.ghostty.render(frame, area, show_cursor);
    }

    pub fn collect_dirty_patch(
        &self,
        area_width: u16,
        area_height: u16,
    ) -> TerminalDirtyPatchOutcome {
        self.ghostty.collect_dirty_patch(area_width, area_height)
    }

    pub fn try_collect_dirty_patch(
        &self,
        area_width: u16,
        area_height: u16,
    ) -> Option<TerminalDirtyPatchOutcome> {
        self.ghostty
            .try_collect_dirty_patch(area_width, area_height)
    }

    pub fn visible_hyperlinks(&self, area: Rect) -> Vec<((u16, u16), String, String)> {
        self.ghostty.visible_hyperlinks(area)
    }

    pub(crate) fn take_drawn_details(&self) -> DrawnDetails {
        self.ghostty.take_drawn_details()
    }

    pub fn kitty_image_placements_with_data_filter<F>(
        &self,
        needs_data: F,
    ) -> Vec<crate::ghostty::KittyImagePlacement>
    where
        F: FnMut(crate::ghostty::KittyImageDescriptor) -> bool,
    {
        self.ghostty
            .kitty_image_placements_with_data_filter(needs_data)
    }

    pub fn apply_host_terminal_theme(&self, theme: crate::terminal_theme::TerminalTheme) {
        self.ghostty.apply_host_terminal_theme(theme);
    }

    pub fn has_transient_default_color_override(&self) -> bool {
        self.ghostty.has_transient_default_color_override()
    }

    pub fn maybe_restore_host_terminal_theme(&self, pane_id: PaneId, shell_pid: u32) -> bool {
        self.ghostty
            .maybe_restore_host_terminal_theme(pane_id, shell_pid)
    }

    pub fn keyboard_protocol(
        &self,
        fallback: crate::input::KeyboardProtocol,
    ) -> crate::input::KeyboardProtocol {
        self.ghostty.keyboard_protocol().unwrap_or(fallback)
    }

    pub fn kitty_keyboard_state_ansi(&self) -> Option<String> {
        self.ghostty
            .kitty_keyboard_state_ansi()
            .filter(|ansi| !ansi.is_empty())
    }

    pub fn encode_terminal_key(
        &self,
        key: crate::input::TerminalKey,
        protocol: crate::input::KeyboardProtocol,
    ) -> Vec<u8> {
        self.ghostty.encode_terminal_key(key, protocol)
    }

    pub fn host_state(&self) -> crate::host_state::HostState {
        self.ghostty.host_state()
    }

    pub fn color_scheme_report(&self) -> Option<&'static [u8]> {
        self.ghostty.color_scheme_report()
    }

    pub fn encode_mouse_button(
        &self,
        kind: crossterm::event::MouseEventKind,
        column: u16,
        row: u16,
        modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        self.ghostty
            .encode_mouse_button(kind, column, row, modifiers)
    }

    pub fn encode_mouse_motion(
        &self,
        kind: crossterm::event::MouseEventKind,
        column: u16,
        row: u16,
        modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        self.ghostty
            .encode_mouse_motion(kind, column, row, modifiers)
    }

    pub fn encode_mouse_wheel(
        &self,
        kind: crossterm::event::MouseEventKind,
        column: u16,
        row: u16,
        modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        self.ghostty
            .encode_mouse_wheel(kind, column, row, modifiers)
    }
}

impl GhosttyPaneTerminal {
    pub fn new(
        mut terminal: crate::ghostty::Terminal,
        _response_writer: mpsc::Sender<Bytes>,
    ) -> std::io::Result<Self> {
        terminal
            .set_default_cursor_style(UNCHOSEN_CURSOR_STYLE)
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let pending_pty_responses = Arc::new(RecoveringMutex::new(Vec::new()));
        let callback_responses = pending_pty_responses.clone();
        terminal
            .set_write_pty_callback(move |bytes| {
                if let Ok(mut responses) = callback_responses.lock() {
                    responses.push(Bytes::copy_from_slice(bytes));
                }
            })
            .map_err(|e| std::io::Error::other(e.to_string()))?;
        let pending_clipboard_writes = Arc::new(RecoveringMutex::new(Vec::new()));
        let callback_clipboard_writes = pending_clipboard_writes.clone();
        terminal
            .set_clipboard_write_callback(move |text| {
                if text.len() > CLIPBOARD_WRITE_MAX_BYTES {
                    return false;
                }
                callback_clipboard_writes
                    .lock()
                    .map(|mut writes| writes.push(text.to_vec()))
                    .is_ok()
            })
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        let effects = Arc::new(RecoveringMutex::new(PaneEffects::default()));
        let callback_effects = effects.clone();
        terminal
            .set_effect_callback(move |effect| {
                if let Ok(mut effects) = callback_effects.lock() {
                    effects.record(effect, Instant::now());
                }
            })
            .map_err(|e| std::io::Error::other(e.to_string()))?;

        let mut render_state =
            crate::ghostty::RenderState::new().map_err(|e| std::io::Error::other(e.to_string()))?;
        let initial_colors = render_state
            .update(&terminal)
            .ok()
            .and_then(|_| render_state.colors().ok());
        let initial_default_foreground = initial_colors.map(|colors| colors.foreground);
        let initial_default_background = initial_colors.map(|colors| colors.background);
        let mut key_encoder =
            crate::ghostty::KeyEncoder::new().map_err(|e| std::io::Error::other(e.to_string()))?;
        key_encoder.set_from_terminal(&terminal);
        Ok(Self {
            core: RecoveringMutex::new(GhosttyPaneCore {
                terminal,
                render_state,
                render_hold: RenderHold::default(),
                drawn_details: DrawnDetails::default(),
                kitty_keyboard: KittyKeyboardTracker::default(),
                initial_default_foreground,
                initial_default_background,
                host_terminal_theme: crate::terminal_theme::TerminalTheme::default(),
                transient_default_color_owner_pgid: None,
                osc_tracker: OscTracker::default(),
                kitty_notification: KittyNotificationParser::default(),
            }),
            key_encoder: RecoveringMutex::new(key_encoder),
            pending_pty_responses,
            pending_clipboard_writes,
            effects,
        })
    }

    pub fn apply_host_terminal_theme(&self, theme: crate::terminal_theme::TerminalTheme) {
        if let Ok(mut core) = self.core.lock() {
            let previous = std::mem::replace(&mut core.host_terminal_theme, theme);
            write_host_accent_colors(&mut core.terminal, theme);
            let defaults =
                |theme: crate::terminal_theme::TerminalTheme| (theme.foreground, theme.background);
            // Applying these drops what the program set.
            if defaults(theme) != defaults(previous) {
                core.transient_default_color_owner_pgid = None;
                write_host_terminal_theme(&mut core.terminal, theme);
            }
        }
    }

    pub fn has_transient_default_color_override(&self) -> bool {
        self.core
            .lock()
            .map(|core| core.transient_default_color_owner_pgid.is_some())
            .unwrap_or(false)
    }

    pub fn maybe_restore_host_terminal_theme(&self, pane_id: PaneId, shell_pid: u32) -> bool {
        {
            let Ok(core) = self.core.lock() else {
                return false;
            };
            if !should_probe_host_terminal_theme_restore(&core) {
                return false;
            }
        }

        let foreground_job = crate::platform::foreground_job(shell_pid);
        let Ok(mut core) = self.core.lock() else {
            return false;
        };

        let alternate_screen = core
            .terminal
            .active_screen()
            .map(|screen| screen == crate::ghostty::ActiveScreen::Alternate)
            .unwrap_or(false);
        restore_host_terminal_theme_if_needed(
            &mut core,
            pane_id,
            shell_pid,
            alternate_screen,
            foreground_job.as_ref(),
        )
    }

    pub fn process_pty_bytes(
        &self,
        pane_id: PaneId,
        shell_pid: u32,
        bytes: &[u8],
        _response_writer: &mpsc::Sender<Bytes>,
    ) -> ProcessBytesResult {
        crate::render_prof::counter("pty.bytes", bytes.len() as u64);
        // Only this thread changes the active screen, so the answer stays valid
        // while the lock is released for the process lookup.
        let scrollback_clear_job = (shell_pid > 0
            && self.primary_screen_active()
            && contains_scrollback_clear_sequence(bytes))
        .then(|| foreground_job_for_scrollback_clear(shell_pid))
        .flatten();
        let Ok(mut core) = self.core.lock() else {
            error!(pane = pane_id.raw(), "ghostty core lock poisoned in reader");
            return ProcessBytesResult {
                request_render: false,
                render_delay: None,
                watch_render_hold: false,
                clipboard_writes: Vec::new(),
                alerts: Vec::new(),
                terminal_responses: Vec::new(),
            };
        };

        let mut default_color_observation = false;
        let mut notification_replies = Vec::new();
        {
            let GhosttyPaneCore {
                osc_tracker,
                kitty_notification,
                ..
            } = &mut *core;
            osc_tracker.observe(bytes, |osc| {
                default_color_observation |= is_default_color_set_osc(osc);
                match kitty_notification.osc(osc) {
                    Some(KittyNotification::Show { title, body }) => {
                        if let Ok(mut effects) = self.effects.lock() {
                            effects.notify(&title, &body, Instant::now());
                        }
                    }
                    Some(KittyNotification::Reply(reply)) => {
                        notification_replies.push(reply.into())
                    }
                    None => {}
                }
            });
        }
        if shell_pid > 0 && default_color_observation {
            if let Some(owner_pgid) = current_transient_default_color_owner(shell_pid) {
                core.transient_default_color_owner_pgid = Some(owner_pgid);
                debug!(
                    pane = pane_id.raw(),
                    owner_pgid, "tracked transient default color override"
                );
            }
        }

        let alternate_screen = core
            .terminal
            .active_screen()
            .map(|screen| screen == crate::ghostty::ActiveScreen::Alternate)
            .unwrap_or(false);
        let filtered_bytes = if shell_pid > 0 {
            maybe_filter_primary_screen_scrollback_clear(
                bytes,
                alternate_screen,
                scrollback_clear_job.as_ref(),
            )
        } else {
            Cow::Borrowed(bytes)
        };
        if filtered_bytes.len() != bytes.len() {
            debug!(
                pane = pane_id.raw(),
                shell_pid, "ignored scrollback clear sequence for droid compatibility"
            );
        }

        core.kitty_keyboard.observe(filtered_bytes.as_ref());
        let write_started = crate::render_prof::timer();
        let GhosttyPaneCore {
            terminal,
            render_state,
            render_hold,
            ..
        } = &mut *core;
        let captured_frame = terminal.write_capturing_hold(filtered_bytes.as_ref(), render_state);
        if captured_frame {
            render_hold.begin(Instant::now());
        } else if !terminal
            .mode_get(crate::ghostty::MODE_SYNCHRONIZED_OUTPUT)
            .unwrap_or(false)
        {
            render_hold.end();
        }
        let watch_render_hold = render_hold.needs_watcher();
        // Programs ask for something every terminal answers right after this, and
        // give up on the notification reply when that comes first.
        let mut terminal_responses: Vec<Bytes> = notification_replies;
        terminal_responses.append(&mut self.drain_pending_pty_responses());
        let clipboard_writes = self.drain_pending_clipboard_writes();
        let cursor_color = core
            .terminal
            .cursor_color_override()
            .map(|color| [color.r, color.g, color.b]);
        let alerts = self.effects.lock().map_or_else(
            |_| Vec::new(),
            |mut effects| {
                effects.cursor_color = cursor_color;
                effects.take_alerts()
            },
        );
        crate::render_prof::duration_since("pty.ghostty_write", write_started);

        let has_kitty_graphics_sequence = crate::kitty_graphics::is_enabled()
            && contains_kitty_graphics_sequence(filtered_bytes.as_ref());
        if has_kitty_graphics_sequence {
            debug!(pane = pane_id.raw(), "processed kitty graphics sequence");
        }
        if let Ok(mut key_encoder) = self.key_encoder.lock() {
            key_encoder.set_from_terminal(&core.terminal);
        }
        let held = core.is_held();
        // The program finished a frame and began the next one in the same output.
        let frame_completed = captured_frame
            && !matches!(core.render_state.dirty(), Ok(crate::ghostty::Dirty::Clean));
        let request_render = (!held || frame_completed) && !has_kitty_graphics_sequence;
        let render_delay = ((!held || frame_completed) && has_kitty_graphics_sequence)
            .then_some(KITTY_GRAPHICS_REDRAW_SETTLE);
        if request_render {
            crate::render_prof::event("pty.request_render");
        }
        if render_delay.is_some() {
            crate::render_prof::event("pty.request_render_delayed");
        }
        if held {
            crate::render_prof::event("pty.synchronized_output_suppressed");
        }
        ProcessBytesResult {
            request_render,
            render_delay,
            watch_render_hold,
            clipboard_writes,
            alerts,
            terminal_responses,
        }
    }

    /// What to send a program that asked to hear when colors switch between light
    /// and dark.
    pub fn color_scheme_report(&self) -> Option<&'static [u8]> {
        let core = self.core.lock().ok()?;
        let asked = core
            .terminal
            .mode_get(crate::ghostty::MODE_COLOR_SCHEME_REPORTS)
            .unwrap_or(false);
        match core.host_terminal_theme.appearance().filter(|_| asked)? {
            crate::terminal_theme::Appearance::Dark => Some(b"\x1b[?997;1n"),
            crate::terminal_theme::Appearance::Light => Some(b"\x1b[?997;2n"),
        }
    }

    /// What this pane wants from the outer terminal while it has the focus.
    pub fn host_state(&self) -> crate::host_state::HostState {
        let (progress, cursor_color) = self.effects.lock().map_or((None, None), |effects| {
            (effects.progress(), effects.cursor_color)
        });
        crate::host_state::HostState {
            all_keys: self.key_reporting().reports_all_keys(),
            progress,
            cursor_color,
        }
    }

    pub fn watch_render_hold(&self) -> HoldWatch {
        match self.core.lock() {
            Ok(mut core) => core.render_hold.watch(Instant::now()),
            Err(_) => HoldWatch::Ended,
        }
    }

    fn primary_screen_active(&self) -> bool {
        self.core
            .lock()
            .ok()
            .and_then(|core| core.terminal.active_screen().ok())
            .is_some_and(|screen| screen == crate::ghostty::ActiveScreen::Primary)
    }

    fn drain_pending_pty_responses(&self) -> Vec<Bytes> {
        self.pending_pty_responses
            .lock()
            .map(|mut responses| std::mem::take(&mut *responses))
            .unwrap_or_default()
    }

    fn drain_pending_clipboard_writes(&self) -> Vec<Vec<u8>> {
        self.pending_clipboard_writes
            .lock()
            .map(|mut writes| std::mem::take(&mut *writes))
            .unwrap_or_default()
    }

    pub fn seed_history_ansi(&self, ansi: &str) {
        if ansi.is_empty() {
            return;
        }
        let Ok(mut core) = self.core.lock() else {
            return;
        };
        core.terminal.write(ansi.as_bytes());
        if let Ok(mut key_encoder) = self.key_encoder.lock() {
            key_encoder.set_from_terminal(&core.terminal);
        }
    }

    /// Fills the primary screen of a new terminal. It must still be active.
    #[cfg(unix)]
    pub fn seed_handoff_primary_screen(&self, screen: &PrimaryScreen) {
        self.seed_history_ansi(&screen.ansi);
        let Some(layout) = &screen.layout else {
            return;
        };
        let Ok(mut core) = self.core.lock() else {
            return;
        };
        let (Ok(rows), Ok(total_rows)) = (core.terminal.rows(), core.terminal.total_rows()) else {
            return;
        };
        // Without scrollback the row count never grows past the screen.
        let missing_rows = layout.total_rows.saturating_sub(total_rows);
        let mut ansi = format!("\x1b[m\x1b[{rows};1H");
        ansi.extend(std::iter::repeat_n('\n', missing_rows));
        ansi.push_str(&layout.cursor_ansi);
        core.terminal.write(ansi.as_bytes());
    }

    pub fn seed_handoff_alternate_screen_ansi(&self, ansi: &str) {
        if ansi.is_empty() {
            return;
        }
        let Ok(mut core) = self.core.lock() else {
            return;
        };
        if core.terminal.active_screen().ok() != Some(crate::ghostty::ActiveScreen::Alternate) {
            core.terminal.write(b"\x1b[?1049h");
        }
        // Entering the screen kept the position of the primary cursor.
        core.terminal.write(b"\x1b[H");
        core.terminal.write(ansi.as_bytes());
        if let Ok(mut key_encoder) = self.key_encoder.lock() {
            key_encoder.set_from_terminal(&core.terminal);
        }
    }

    pub fn seed_handoff_input_state(&self, input_state: InputState) {
        let Ok(mut core) = self.core.lock() else {
            return;
        };

        if input_state.alternate_screen {
            core.terminal.write(b"\x1b[?1049h");
        }
        let _ = core.terminal.mode_set(
            crate::ghostty::MODE_APPLICATION_CURSOR_KEYS,
            input_state.application_cursor,
        );
        let _ = core.terminal.mode_set(
            crate::ghostty::MODE_BRACKETED_PASTE,
            input_state.bracketed_paste,
        );
        let _ = core.terminal.mode_set(
            crate::ghostty::MODE_FOCUS_EVENT,
            input_state.focus_reporting,
        );
        let _ = core.terminal.mode_set(
            crate::ghostty::MODE_MOUSE_ALTERNATE_SCROLL,
            input_state.mouse_alternate_scroll,
        );

        for mode in [
            MODE_MOUSE_X10,
            MODE_MOUSE_PRESS_RELEASE,
            MODE_MOUSE_BUTTON_MOTION,
            MODE_MOUSE_ANY_MOTION,
        ] {
            let _ = core.terminal.mode_set(mode, false);
        }
        let mouse_mode = match input_state.mouse_protocol_mode {
            crate::input::MouseProtocolMode::None => None,
            crate::input::MouseProtocolMode::Press => Some(MODE_MOUSE_X10),
            crate::input::MouseProtocolMode::PressRelease => Some(MODE_MOUSE_PRESS_RELEASE),
            crate::input::MouseProtocolMode::ButtonMotion => Some(MODE_MOUSE_BUTTON_MOTION),
            crate::input::MouseProtocolMode::AnyMotion => Some(MODE_MOUSE_ANY_MOTION),
        };
        if let Some(mode) = mouse_mode {
            let _ = core.terminal.mode_set(mode, true);
        }

        let _ = core
            .terminal
            .mode_set(crate::ghostty::MODE_MOUSE_UTF8, false);
        let _ = core
            .terminal
            .mode_set(crate::ghostty::MODE_MOUSE_SGR, false);
        match input_state.mouse_protocol_encoding {
            crate::input::MouseProtocolEncoding::Default => {}
            crate::input::MouseProtocolEncoding::Utf8 => {
                let _ = core
                    .terminal
                    .mode_set(crate::ghostty::MODE_MOUSE_UTF8, true);
            }
            crate::input::MouseProtocolEncoding::Sgr => {
                let _ = core.terminal.mode_set(crate::ghostty::MODE_MOUSE_SGR, true);
            }
        }

        if input_state.modify_other_keys {
            core.terminal.write(b"\x1b[>4;2m");
        }

        if let Ok(mut key_encoder) = self.key_encoder.lock() {
            key_encoder.set_from_terminal(&core.terminal);
        }
    }

    pub fn seed_keyboard_protocol_flags(&self, flags: u16) {
        if flags == 0 {
            return;
        }
        self.seed_keyboard_protocol_ansi(&format!("\x1b[>{flags}u"));
    }

    pub fn seed_keyboard_protocol_ansi(&self, ansi: &str) {
        if ansi.is_empty() {
            return;
        }
        let Ok(mut core) = self.core.lock() else {
            return;
        };
        core.kitty_keyboard.observe(ansi.as_bytes());
        core.terminal.write(ansi.as_bytes());
        if let Ok(mut key_encoder) = self.key_encoder.lock() {
            key_encoder.set_from_terminal(&core.terminal);
        }
    }

    pub fn resize(
        &self,
        rows: u16,
        cols: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) -> Vec<Bytes> {
        if let Ok(mut core) = self.core.lock() {
            let offset_from_bottom = core
                .terminal
                .scrollbar()
                .ok()
                .map(|scrollbar| {
                    scrollbar
                        .total
                        .saturating_sub(scrollbar.offset + scrollbar.len)
                })
                .unwrap_or(0);
            let bottom_before_resize = ghostty_detection_text(&core)
                .map(|text| !text.trim().is_empty())
                .unwrap_or(false);
            let resize_recovery_probe_lines = usize::from(rows)
                .saturating_mul(8)
                .max(DEFAULT_DETECTION_ROWS);
            let replay_ansi = if core.terminal.active_screen().ok()
                == Some(crate::ghostty::ActiveScreen::Primary)
                && bottom_before_resize
            {
                ghostty_recent_ansi(&core.terminal, resize_recovery_probe_lines, true)
                    .ok()
                    .filter(|ansi| !ansi.trim().is_empty())
            } else {
                None
            };

            let _ = core
                .terminal
                .resize(cols, rows, cell_width_px, cell_height_px);
            let terminal_responses = self.drain_pending_pty_responses();

            let bottom_is_blank = ghostty_detection_text(&core)
                .map(|text| text.trim().is_empty())
                .unwrap_or(false);
            if bottom_is_blank {
                if let Some(ansi) = replay_ansi.as_deref() {
                    core.terminal.scroll_viewport_bottom();
                    core.terminal.write(ansi.as_bytes());
                }
            }
            ghostty_restore_scroll_offset_from_bottom(&mut core.terminal, offset_from_bottom);
            if offset_from_bottom > 0 {
                let mut remaining = offset_from_bottom.min(resize_recovery_probe_lines);
                while remaining > 0
                    && ghostty_visible_text(&mut core)
                        .map(|text| text.trim().is_empty())
                        .unwrap_or(false)
                {
                    core.terminal.scroll_viewport_delta(1);
                    remaining -= 1;
                }
            }
            terminal_responses
        } else {
            Vec::new()
        }
    }

    /// Do one bounded slice of compression unless the terminal is in use or
    /// changed since the slice that recorded `activity`.
    fn compress_slice(&self, activity: &mut Option<u64>) -> CompressionSlice {
        let Ok(mut core) = self.core.try_lock() else {
            return CompressionSlice::Busy;
        };
        let Ok(current) = core.terminal.compression_activity() else {
            return CompressionSlice::Done;
        };
        if *activity != Some(current) {
            *activity = Some(current);
            return CompressionSlice::Busy;
        }
        let started = crate::render_prof::timer();
        let progress = core.terminal.compress_step();
        crate::render_prof::duration_since("pty.compress_slice", started);
        match progress {
            Ok(crate::ghostty::CompressionProgress::Pending) => CompressionSlice::Pending,
            _ => CompressionSlice::Done,
        }
    }

    pub fn scroll_up(&self, lines: usize) {
        if let Ok(mut core) = self.core.lock() {
            core.terminal.scroll_viewport_delta(-(lines as isize));
        }
    }

    pub fn scroll_down(&self, lines: usize) {
        if let Ok(mut core) = self.core.lock() {
            core.terminal.scroll_viewport_delta(lines as isize);
        }
    }

    pub fn scroll_reset(&self) {
        if let Ok(mut core) = self.core.lock() {
            core.terminal.scroll_viewport_bottom();
        }
    }

    pub fn set_scroll_offset_from_bottom(&self, lines: usize) {
        if let Ok(mut core) = self.core.lock() {
            core.terminal.scroll_viewport_bottom();
            if lines > 0 {
                core.terminal.scroll_viewport_delta(-(lines as isize));
            }
        }
    }

    pub fn scroll_metrics(&self) -> Option<ScrollMetrics> {
        let Ok(core) = self.core.lock() else {
            return None;
        };
        let scrollbar = core.terminal.scrollbar().ok()?;
        Some(ScrollMetrics {
            offset_from_bottom: scrollbar
                .total
                .saturating_sub(scrollbar.offset + scrollbar.len),
            max_offset_from_bottom: scrollbar.total.saturating_sub(scrollbar.len),
            viewport_rows: scrollbar.len,
        })
    }

    pub fn keyboard_protocol(&self) -> Option<crate::input::KeyboardProtocol> {
        let Ok(core) = self.core.lock() else {
            return None;
        };
        Some(crate::input::KeyboardProtocol::from_kitty_flags(
            core.terminal.kitty_keyboard_flags().ok()? as u16,
        ))
    }

    pub fn kitty_keyboard_state_ansi(&self) -> Option<String> {
        let core = self.core.lock().ok()?;
        core.kitty_keyboard.replay_ansi()
    }

    pub fn input_state(&self) -> Option<InputState> {
        let Ok(core) = self.core.lock() else {
            return None;
        };
        let alternate_screen =
            core.terminal.active_screen().ok()? == crate::ghostty::ActiveScreen::Alternate;
        let application_cursor = core
            .terminal
            .mode_get(crate::ghostty::MODE_APPLICATION_CURSOR_KEYS)
            .ok()?;
        let bracketed_paste = core
            .terminal
            .mode_get(crate::ghostty::MODE_BRACKETED_PASTE)
            .ok()?;
        let focus_reporting = core
            .terminal
            .mode_get(crate::ghostty::MODE_FOCUS_EVENT)
            .ok()?;
        let mouse_sgr = core
            .terminal
            .mode_get(crate::ghostty::MODE_MOUSE_SGR)
            .ok()?;
        let mouse_utf8 = core
            .terminal
            .mode_get(crate::ghostty::MODE_MOUSE_UTF8)
            .ok()?;
        let mouse_alternate_scroll = core
            .terminal
            .mode_get(crate::ghostty::MODE_MOUSE_ALTERNATE_SCROLL)
            .ok()?;
        let mouse_protocol_mode = if core.terminal.mode_get(MODE_MOUSE_ANY_MOTION).ok()? {
            crate::input::MouseProtocolMode::AnyMotion
        } else if core.terminal.mode_get(MODE_MOUSE_BUTTON_MOTION).ok()? {
            crate::input::MouseProtocolMode::ButtonMotion
        } else if core.terminal.mode_get(MODE_MOUSE_PRESS_RELEASE).ok()? {
            crate::input::MouseProtocolMode::PressRelease
        } else if core.terminal.mode_get(MODE_MOUSE_X10).ok()? {
            crate::input::MouseProtocolMode::Press
        } else {
            crate::input::MouseProtocolMode::None
        };
        let mouse_protocol_encoding = if mouse_sgr {
            crate::input::MouseProtocolEncoding::Sgr
        } else if mouse_utf8 {
            crate::input::MouseProtocolEncoding::Utf8
        } else {
            crate::input::MouseProtocolEncoding::Default
        };
        Some(InputState {
            alternate_screen,
            application_cursor,
            bracketed_paste,
            focus_reporting,
            mouse_protocol_mode,
            mouse_protocol_encoding,
            mouse_alternate_scroll,
            modify_other_keys: core.terminal.modify_other_keys().ok()?,
        })
    }

    pub fn cursor_state(&self) -> Option<TerminalCursorState> {
        let mut core = self.core.lock().ok()?;
        core.refresh_frame().ok()?;
        let render_state = &core.render_state;
        let cursor = render_state.cursor_viewport().ok()??;
        let shape = render_state
            .cursor_visual_style()
            .ok()
            .zip(render_state.cursor_blinking().ok())
            .map(|(style, blinking)| decscusr_cursor_shape(style, blinking))
            .unwrap_or(0);
        Some(TerminalCursorState {
            x: cursor.x,
            y: cursor.y,
            visible: render_state.cursor_visible().ok()?,
            shape,
        })
    }

    pub fn encode_terminal_key(
        &self,
        key: crate::input::TerminalKey,
        protocol: crate::input::KeyboardProtocol,
    ) -> Vec<u8> {
        let Ok(mut encoder) = self.key_encoder.lock() else {
            return crate::input::encode_terminal_key(key, protocol);
        };
        let reporting = encoder.reporting();
        if key.kind == KeyEventKind::Release && !reporting.reports_releases() {
            return Vec::new();
        }
        let gmux_encoding = if reporting.is_legacy() {
            !ghostty_encodes_legacy_key(key.code)
        } else {
            // Ghostty has no hyper and meta modifiers.
            key.modifiers
                .intersects(KeyModifiers::HYPER | KeyModifiers::META)
        };
        if gmux_encoding {
            return crate::input::encode_terminal_key(key, protocol);
        }

        let Some(event) = ghostty_key_event_from_terminal_key(key) else {
            return crate::input::encode_terminal_key(key, protocol);
        };
        match encoder.encode(&event) {
            Ok(bytes) if !bytes.is_empty() || !reporting.is_legacy() => bytes,
            Ok(_) | Err(_) => crate::input::encode_terminal_key(key, protocol),
        }
    }

    fn key_reporting(&self) -> crate::ghostty::KeyReporting {
        self.key_encoder
            .lock()
            .map(|encoder| encoder.reporting())
            .unwrap_or_default()
    }

    pub fn encode_mouse_button(
        &self,
        kind: crossterm::event::MouseEventKind,
        column: u16,
        row: u16,
        modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        let Ok(core) = self.core.lock() else {
            return None;
        };
        let mut encoder = ghostty_mouse_encoder_for_terminal(&core.terminal)?;
        let event = ghostty_mouse_event_from_button_kind(kind, column, row, modifiers)?;
        encoder.encode(&event).ok()
    }

    pub fn encode_mouse_motion(
        &self,
        kind: crossterm::event::MouseEventKind,
        column: u16,
        row: u16,
        modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        let Ok(core) = self.core.lock() else {
            return None;
        };
        if !core.terminal.mode_get(MODE_MOUSE_ANY_MOTION).ok()? {
            return None;
        }
        let mut encoder = ghostty_mouse_encoder_for_terminal(&core.terminal)?;
        let event = ghostty_mouse_event_from_motion_kind(kind, column, row, modifiers)?;
        encoder.encode(&event).ok()
    }

    pub fn encode_mouse_wheel(
        &self,
        kind: crossterm::event::MouseEventKind,
        column: u16,
        row: u16,
        modifiers: crossterm::event::KeyModifiers,
    ) -> Option<Vec<u8>> {
        let Ok(core) = self.core.lock() else {
            return None;
        };
        let mut encoder = ghostty_mouse_encoder_for_terminal(&core.terminal)?;
        let event = ghostty_mouse_event_from_wheel_kind(kind, column, row, modifiers)?;
        encoder.encode(&event).ok()
    }

    pub fn visible_text(&self) -> String {
        self.core
            .lock()
            .ok()
            .and_then(|mut core| ghostty_visible_text(&mut core).ok())
            .unwrap_or_default()
    }

    pub fn visible_ansi(&self) -> String {
        self.core
            .lock()
            .ok()
            .and_then(|core| ghostty_visible_ansi(&core).ok())
            .unwrap_or_default()
    }

    /// Everything needed to rebuild both screens in another process.
    #[cfg(unix)]
    pub fn handoff_screens(&self) -> std::io::Result<PaneScreens> {
        let Ok(core) = self.core.lock() else {
            return Ok(PaneScreens::default());
        };
        let terminal = &core.terminal;
        if terminal.active_screen().ok() != Some(crate::ghostty::ActiveScreen::Alternate) {
            return Ok(PaneScreens {
                primary: handoff_primary_screen(terminal),
                alternate: None,
            });
        }

        let mut alternate = terminal
            .read_ansi_terminal_snapshot()
            .ok()
            .filter(|ansi| !ansi.trim().is_empty());
        // The snapshot restores tab stops last, which moves the cursor. In
        // origin mode the position would be relative to an unknown region.
        if let (Some(ansi), Ok(cursor), Ok(false)) = (
            alternate.as_mut(),
            terminal.read_cursor_ansi(),
            terminal.mode_get(crate::ghostty::MODE_ORIGIN),
        ) {
            ansi.push_str(&cursor);
        }
        // Only the active screen can be read, and mode 47 switches without
        // erasing. The program goes on here if the handoff fails, so that is done
        // on a copy. The cursor is the one the application saved when it entered
        // the alternate screen.
        let mut copy = terminal.copy_text_state().map_err(std::io::Error::other)?;
        copy.write(b"\x1b[?47l\x1b8");
        let primary = handoff_primary_screen(&copy);
        Ok(PaneScreens { primary, alternate })
    }

    #[cfg(test)]
    pub fn detection_text(&self) -> String {
        self.core
            .lock()
            .ok()
            .and_then(|core| ghostty_detection_text(&core).ok())
            .unwrap_or_default()
    }

    pub fn recent_text(&self, lines: usize) -> String {
        self.core
            .lock()
            .ok()
            .and_then(|core| ghostty_recent_text(&core, lines).ok())
            .unwrap_or_default()
    }

    pub fn recent_ansi(&self, lines: usize) -> String {
        self.core
            .lock()
            .ok()
            .and_then(|core| ghostty_recent_ansi(&core.terminal, lines, false).ok())
            .unwrap_or_default()
    }

    pub fn recent_unwrapped_text(&self, lines: usize) -> String {
        self.core
            .lock()
            .ok()
            .and_then(|core| ghostty_recent_text_unwrapped(&core, lines).ok())
            .unwrap_or_default()
    }

    pub fn recent_unwrapped_ansi(&self, lines: usize) -> String {
        self.core
            .lock()
            .ok()
            .and_then(|core| ghostty_recent_ansi(&core.terminal, lines, true).ok())
            .unwrap_or_default()
    }

    pub fn extract_selection(&self, selection: &crate::selection::Selection) -> Option<String> {
        self.core
            .lock()
            .ok()
            .and_then(|mut core| ghostty_extract_selection(&mut core, selection).ok())
    }

    pub fn visible_hyperlinks(&self, area: Rect) -> Vec<((u16, u16), String, String)> {
        self.core
            .lock()
            .ok()
            .and_then(|mut core| ghostty_visible_hyperlinks(&mut core, area).ok())
            .unwrap_or_default()
    }

    /// Takes what the last [`Self::render`] could not put into its buffer.
    pub(crate) fn take_drawn_details(&self) -> DrawnDetails {
        self.core
            .lock()
            .map(|mut core| std::mem::take(&mut core.drawn_details))
            .unwrap_or_default()
    }

    pub fn kitty_image_placements_with_data_filter<F>(
        &self,
        needs_data: F,
    ) -> Vec<crate::ghostty::KittyImagePlacement>
    where
        F: FnMut(crate::ghostty::KittyImageDescriptor) -> bool,
    {
        self.core
            .lock()
            .ok()
            .and_then(|core| {
                core.terminal
                    .kitty_image_placements_with_data_filter(needs_data)
                    .ok()
            })
            .unwrap_or_default()
    }

    pub fn render(&self, frame: &mut Frame, area: Rect, show_cursor: bool) {
        let total_started = crate::render_prof::timer();
        let Ok(mut core) = self.core.lock() else {
            return;
        };
        let host_theme = core.host_terminal_theme;
        let initial_default_foreground = core.initial_default_foreground;
        let initial_default_background = core.initial_default_background;
        let update_started = crate::render_prof::timer();
        if core.refresh_frame().is_err() {
            return;
        }
        let GhosttyPaneCore {
            terminal,
            render_state,
            drawn_details,
            ..
        } = &mut *core;
        *drawn_details = DrawnDetails::default();
        crate::render_prof::duration_since("pane.render.update", update_started);
        let setup_started = crate::render_prof::timer();
        let colors = render_state.colors().ok();
        let default_bg = colors
            .and_then(|c| ghostty_default_bg(c.background, host_theme, initial_default_background));
        let default_fg = colors
            .and_then(|c| ghostty_default_fg(c.foreground, host_theme, initial_default_foreground));
        let resolved_fg = colors.map(|c| ghostty_color(c.foreground));
        let resolved_bg = colors.map(|c| ghostty_color(c.background));
        let hide_kitty_placeholders = crate::kitty_graphics::is_enabled();

        let mut row_iterator = match crate::ghostty::RowIterator::new() {
            Ok(iterator) => iterator,
            Err(_) => return,
        };
        let mut row_cells = match crate::ghostty::RowCells::new() {
            Ok(cells) => cells,
            Err(_) => return,
        };
        crate::render_prof::duration_since("pane.render.setup", setup_started);
        let cells_started = crate::render_prof::timer();
        {
            let buf = frame.buffer_mut();
            let mut rows = match render_state.populate_row_iterator(&mut row_iterator) {
                Ok(rows) => rows,
                Err(_) => return,
            };
            let mut grapheme_codepoints = Vec::new();
            let mut symbol_scratch = String::new();
            let mut y = 0u16;
            while y < area.height && rows.next() {
                let mut cells = match rows.populate_cells(&mut row_cells) {
                    Ok(cells) => cells,
                    Err(_) => break,
                };
                let mut x = 0u16;
                while x < area.width && cells.next() {
                    let basic = cells.basic_data().unwrap_or_default();
                    let cell_style = ghostty_cell_style(
                        &cells,
                        &basic,
                        default_fg,
                        default_bg,
                        resolved_fg,
                        resolved_bg,
                    );
                    let symbol = match ghostty_buffer_symbol_into(
                        &cells,
                        &basic,
                        hide_kitty_placeholders,
                        &mut grapheme_codepoints,
                        &mut symbol_scratch,
                    ) {
                        Ok(symbol) => symbol,
                        Err(_) => {
                            symbol_scratch.clear();
                            symbol_scratch.push_str(ghostty_blank_symbol_for_width(basic.wide));
                            symbol_scratch.as_str()
                        }
                    };
                    let cell = &mut buf[(area.x + x, area.y + y)];
                    cell.reset();
                    cell.set_symbol(symbol);
                    cell.set_style(cell_style.style);
                    let position = (area.x + x, area.y + y);
                    if let Some(decorations) = ghostty_cell_decorations(&basic.style) {
                        drawn_details.decorations.push((position, decorations));
                    }
                    if basic.has_hyperlink {
                        if let Ok(Some(uri)) = terminal.viewport_hyperlink_uri(x, y.into()) {
                            drawn_details
                                .hyperlinks
                                .push((position, symbol.to_owned(), uri));
                        }
                    }
                    x += 1;
                }
                while x < area.width {
                    let cell = &mut buf[(area.x + x, area.y + y)];
                    ghostty_reset_cell(cell, default_fg, default_bg);
                    x += 1;
                }
                y += 1;
            }
            while y < area.height {
                for x in 0..area.width {
                    let cell = &mut buf[(area.x + x, area.y + y)];
                    ghostty_reset_cell(cell, default_fg, default_bg);
                }
                y += 1;
            }
        }
        crate::render_prof::duration_since("pane.render.cells", cells_started);

        let clear_dirty_started = crate::render_prof::timer();
        ghostty_clear_render_dirty(render_state, area.height);
        crate::render_prof::duration_since("pane.render.clear_dirty", clear_dirty_started);

        let cursor_started = crate::render_prof::timer();
        if show_cursor && render_state.cursor_visible().ok() == Some(true) {
            if let Ok(Some(cursor)) = render_state.cursor_viewport() {
                if cursor.x < area.width && cursor.y < area.height {
                    frame.set_cursor_position((area.x + cursor.x, area.y + cursor.y));
                }
            }
        }
        crate::render_prof::duration_since("pane.render.cursor", cursor_started);
        crate::render_prof::duration_since("pane.render.total", total_started);
    }

    pub fn collect_dirty_patch(
        &self,
        area_width: u16,
        area_height: u16,
    ) -> TerminalDirtyPatchOutcome {
        self.core
            .lock()
            .ok()
            .map(|mut core| ghostty_collect_dirty_patch(&mut core, area_width, area_height))
            .unwrap_or(TerminalDirtyPatchOutcome::Fallback)
    }

    pub fn try_collect_dirty_patch(
        &self,
        area_width: u16,
        area_height: u16,
    ) -> Option<TerminalDirtyPatchOutcome> {
        self.core
            .try_lock()
            .ok()
            .map(|mut core| ghostty_collect_dirty_patch(&mut core, area_width, area_height))
    }
}

type VisibleHyperlinks = Vec<((u16, u16), String, String)>;

/// Parts of a drawn frame that a ratatui buffer has no room for, by position.
#[derive(Debug, Default)]
pub(crate) struct DrawnDetails {
    pub(crate) hyperlinks: Vec<((u16, u16), String, String)>,
    pub(crate) decorations: Vec<((u16, u16), protocol::CellDecorations)>,
}

impl DrawnDetails {
    pub(crate) fn append(&mut self, mut other: Self) {
        self.hyperlinks.append(&mut other.hyperlinks);
        self.decorations.append(&mut other.decorations);
    }
}

fn ghostty_clear_render_dirty(render_state: &mut crate::ghostty::RenderState, area_height: u16) {
    let Ok(mut row_iterator) = crate::ghostty::RowIterator::new() else {
        return;
    };
    let Ok(mut rows) = render_state.populate_row_iterator(&mut row_iterator) else {
        return;
    };
    let mut y = 0u16;
    while y < area_height && rows.next() {
        let _ = rows.clear_dirty();
        y += 1;
    }
    let _ = render_state.set_dirty(crate::ghostty::Dirty::Clean);
}

fn ghostty_collect_dirty_patch(
    core: &mut GhosttyPaneCore,
    area_width: u16,
    area_height: u16,
) -> TerminalDirtyPatchOutcome {
    let prof_started = crate::render_prof::timer();
    macro_rules! finish {
        ($outcome:expr) => {{
            let outcome = $outcome;
            if let Some(started) = prof_started {
                crate::render_prof::duration("dirty_collect.total", started.elapsed());
                match &outcome {
                    TerminalDirtyPatchOutcome::Clean => {
                        crate::render_prof::event("dirty_collect.clean");
                    }
                    TerminalDirtyPatchOutcome::Fallback => {
                        crate::render_prof::event("dirty_collect.fallback");
                    }
                    TerminalDirtyPatchOutcome::Patch(patch) => {
                        crate::render_prof::event("dirty_collect.patch");
                        crate::render_prof::counter("dirty_collect.rows", patch.rows.len() as u64);
                        let cells = patch.rows.iter().map(|(_, cells)| cells.len() as u64).sum();
                        crate::render_prof::counter("dirty_collect.cells", cells);
                    }
                }
            }
            return outcome;
        }};
    }
    macro_rules! fallback {
        ($reason:literal) => {{
            crate::render_prof::event(concat!("dirty_fallback.", $reason));
            finish!(TerminalDirtyPatchOutcome::Fallback);
        }};
    }

    let host_theme = core.host_terminal_theme;
    let initial_default_foreground = core.initial_default_foreground;
    let initial_default_background = core.initial_default_background;
    if core.refresh_frame().is_err() {
        fallback!("render_state_update_error");
    }
    let render_state = &mut core.render_state;
    let patch_all_rows = match render_state.dirty() {
        Ok(crate::ghostty::Dirty::Clean) => finish!(TerminalDirtyPatchOutcome::Clean),
        Ok(crate::ghostty::Dirty::Partial) => false,
        Ok(crate::ghostty::Dirty::Full) => true,
        Err(_) => fallback!("dirty_read_error"),
    };

    let colors = render_state.colors().ok();
    let default_bg = colors
        .and_then(|c| ghostty_default_bg(c.background, host_theme, initial_default_background));
    let default_fg = colors
        .and_then(|c| ghostty_default_fg(c.foreground, host_theme, initial_default_foreground));
    let resolved_fg = colors.map(|c| ghostty_color(c.foreground));
    let resolved_bg = colors.map(|c| ghostty_color(c.background));
    let hide_kitty_placeholders = crate::kitty_graphics::is_enabled();

    let Ok(mut row_iterator) = crate::ghostty::RowIterator::new() else {
        fallback!("row_iterator_new_error");
    };
    let Ok(mut row_cells) = crate::ghostty::RowCells::new() else {
        fallback!("row_cells_new_error");
    };
    let Ok(mut rows) = render_state.populate_row_iterator(&mut row_iterator) else {
        fallback!("populate_rows_error");
    };
    let mut grapheme_codepoints = Vec::new();
    let mut symbol_scratch = String::new();
    let mut patch_rows = Vec::new();
    let mut y = 0u16;
    while y < area_height && rows.next() {
        let Ok(dirty) = rows.dirty() else {
            fallback!("row_dirty_read_error");
        };
        if dirty || patch_all_rows {
            match rows.selection() {
                Ok(None) => {}
                Ok(Some(_)) => fallback!("row_selection_present"),
                Err(_) => fallback!("row_selection_error"),
            }
            let Ok(mut cells) = rows.populate_cells(&mut row_cells) else {
                fallback!("populate_cells_error");
            };
            let mut patch_cells = Vec::with_capacity(usize::from(area_width));
            let mut x = 0u16;
            while x < area_width && cells.next() {
                let Ok(basic) = cells.basic_data() else {
                    fallback!("basic_data_error");
                };
                if basic.has_hyperlink {
                    fallback!("hyperlink_present");
                }
                let cell_style = ghostty_cell_style(
                    &cells,
                    &basic,
                    default_fg,
                    default_bg,
                    resolved_fg,
                    resolved_bg,
                );
                let symbol = match ghostty_buffer_symbol_into(
                    &cells,
                    &basic,
                    hide_kitty_placeholders,
                    &mut grapheme_codepoints,
                    &mut symbol_scratch,
                ) {
                    Ok(symbol) => CellSymbol::new(symbol),
                    Err(_) => CellSymbol::new(ghostty_blank_symbol_for_width(basic.wide)),
                };
                patch_cells.push(cell_data_from_terminal_style(symbol, cell_style));
                x += 1;
            }
            while x < area_width {
                patch_cells.push(blank_cell_data(default_fg, default_bg));
                x += 1;
            }
            patch_rows.push((y, patch_cells));
        }
        y += 1;
    }

    let dirty_ys: std::collections::HashSet<u16> = patch_rows.iter().map(|(row, _)| *row).collect();
    if !dirty_ys.is_empty() {
        let Ok(mut clear_row_iterator) = crate::ghostty::RowIterator::new() else {
            fallback!("clear_row_iterator_new_error");
        };
        let Ok(mut clear_rows) = render_state.populate_row_iterator(&mut clear_row_iterator) else {
            fallback!("clear_populate_rows_error");
        };
        let mut clear_y = 0u16;
        while clear_y < area_height && clear_rows.next() {
            if (patch_all_rows || dirty_ys.contains(&clear_y)) && clear_rows.clear_dirty().is_err()
            {
                fallback!("clear_dirty_error");
            }
            clear_y += 1;
        }
    }
    if render_state
        .set_dirty(crate::ghostty::Dirty::Clean)
        .is_err()
    {
        fallback!("set_clean_error");
    }

    finish!(TerminalDirtyPatchOutcome::Patch(TerminalDirtyPatch {
        rows: patch_rows
    }));
}

fn ghostty_visible_hyperlinks(
    core: &mut GhosttyPaneCore,
    area: Rect,
) -> Result<VisibleHyperlinks, crate::ghostty::Error> {
    core.refresh_frame()?;
    let GhosttyPaneCore {
        terminal,
        render_state,
        ..
    } = core;
    let mut row_iterator = crate::ghostty::RowIterator::new()?;
    let mut row_cells = crate::ghostty::RowCells::new()?;
    let mut rows = render_state.populate_row_iterator(&mut row_iterator)?;
    let mut links = Vec::new();
    let mut y = 0u16;
    while y < area.height && rows.next() {
        let mut cells = rows.populate_cells(&mut row_cells)?;
        let mut x = 0u16;
        while x < area.width && cells.next() {
            if cells.has_hyperlink()? {
                if let Some(uri) = terminal.viewport_hyperlink_uri(x, y.into())? {
                    links.push(((area.x + x, area.y + y), ghostty_cell_symbol(&cells)?, uri));
                }
            }
            x += 1;
        }
        y += 1;
    }
    Ok(links)
}

fn ghostty_cell_decorations(
    style: &crate::ghostty::CellStyle,
) -> Option<protocol::CellDecorations> {
    let underline_style = protocol::normalize_underline_style(style.underline);
    (underline_style != protocol::UNDERLINE_NONE
        || style.underline_color.is_some()
        || style.overline)
        .then(|| protocol::CellDecorations {
            underline_color: protocol::color_to_u32(
                style
                    .underline_color
                    .map(ghostty_cell_color)
                    .unwrap_or(Color::Reset),
            ),
            underline_style,
            overline: style.overline,
        })
}

fn ghostty_visible_text(core: &mut GhosttyPaneCore) -> Result<String, crate::ghostty::Error> {
    core.refresh_frame()?;
    let render_state = &mut core.render_state;
    let mut row_iterator = crate::ghostty::RowIterator::new()?;
    let mut row_cells = crate::ghostty::RowCells::new()?;
    let mut rows = render_state.populate_row_iterator(&mut row_iterator)?;
    let mut lines = Vec::new();
    while rows.next() {
        let mut cells = rows.populate_cells(&mut row_cells)?;
        lines.push(ghostty_line_from_cells(&mut cells)?);
    }
    trim_trailing_blank_rows(&mut lines);
    Ok(lines_to_text(lines))
}

#[cfg(unix)]
fn handoff_primary_screen(terminal: &crate::ghostty::Terminal) -> Option<PrimaryScreen> {
    let ansi = ghostty_recent_ansi(terminal, usize::MAX, true).ok()?;
    if ansi.trim().is_empty() {
        return None;
    }
    let layout = terminal
        .total_rows()
        .and_then(|total_rows| {
            Ok(PrimaryScreenLayout {
                total_rows,
                cursor_ansi: terminal.read_cursor_ansi()?,
            })
        })
        .ok();
    Some(PrimaryScreen { ansi, layout })
}

fn ghostty_visible_ansi(core: &GhosttyPaneCore) -> Result<String, crate::ghostty::Error> {
    let rows = core.terminal.rows()?;
    let cols = core.terminal.cols()?;
    if rows == 0 || cols == 0 {
        return Ok(String::new());
    }
    core.terminal.read_ansi_viewport(
        (0, 0),
        (cols.saturating_sub(1), u32::from(rows.saturating_sub(1))),
        false,
    )
}

fn ghostty_detection_text(core: &GhosttyPaneCore) -> Result<String, crate::ghostty::Error> {
    let lines = core
        .terminal
        .rows()
        .ok()
        .map(|rows| usize::from(rows).max(1))
        .unwrap_or(DEFAULT_DETECTION_ROWS);
    ghostty_recent_text(core, lines)
}

fn ghostty_recent_text(
    core: &GhosttyPaneCore,
    lines: usize,
) -> Result<String, crate::ghostty::Error> {
    let total_rows = core.terminal.total_rows()?;
    let cols = core.terminal.cols()?;
    if total_rows == 0 || cols == 0 {
        return Ok(String::new());
    }
    let start = total_rows.saturating_sub(lines) as u32;
    let text = core.terminal.read_text_rows(start, total_rows as u32 - 1)?;
    let mut recent = String::with_capacity(text.len() + 1);
    let mut end = 0;
    for line in text.split('\n') {
        push_line_without_image_placeholders(line, &mut recent);
        recent.truncate(
            recent
                .trim_end_matches(|ch: char| ch != '\n' && ch.is_whitespace())
                .len(),
        );
        if !recent.ends_with('\n') && !recent.is_empty() {
            end = recent.len();
        }
        recent.push('\n');
    }
    // Drop blank rows at the end.
    recent.truncate(end);
    if !recent.is_empty() {
        recent.push('\n');
    }
    Ok(recent)
}

/// A placeholder cell of a kitty image is a private character with diacritics
/// that name the part of the image. It reads as a blank.
fn push_line_without_image_placeholders(line: &str, out: &mut String) {
    let placeholder = char::from_u32(crate::ghostty::KITTY_UNICODE_PLACEHOLDER);
    if !line.chars().any(|ch| Some(ch) == placeholder) {
        out.push_str(line);
        return;
    }
    let mut in_placeholder = false;
    for ch in line.chars() {
        if Some(ch) == placeholder {
            in_placeholder = true;
            out.push(' ');
        } else if !(in_placeholder && ch.width() == Some(0)) {
            in_placeholder = false;
            out.push(ch);
        }
    }
}

fn ghostty_recent_text_unwrapped(
    core: &GhosttyPaneCore,
    lines: usize,
) -> Result<String, crate::ghostty::Error> {
    let total_rows = core.terminal.total_rows()?;
    let cols = core.terminal.cols()?;
    if total_rows == 0 || cols == 0 {
        return Ok(String::new());
    }
    let start = total_rows.saturating_sub(lines) as u32;
    let end = total_rows.saturating_sub(1) as u32;
    core.terminal
        .read_text_screen((0, start), (cols.saturating_sub(1), end), false)
}

fn ghostty_recent_ansi(
    terminal: &crate::ghostty::Terminal,
    lines: usize,
    unwrap: bool,
) -> Result<String, crate::ghostty::Error> {
    let total_rows = terminal.total_rows()?;
    let cols = terminal.cols()?;
    if total_rows == 0 || cols == 0 {
        return Ok(String::new());
    }
    let start = total_rows.saturating_sub(lines) as u32;
    let end = total_rows.saturating_sub(1) as u32;
    terminal.read_ansi_screen((0, start), (cols.saturating_sub(1), end), false, unwrap)
}

fn ghostty_restore_scroll_offset_from_bottom(
    terminal: &mut crate::ghostty::Terminal,
    offset_from_bottom: usize,
) {
    terminal.scroll_viewport_bottom();
    if offset_from_bottom == 0 {
        return;
    }
    let Ok(scrollbar) = terminal.scrollbar() else {
        return;
    };
    let max_offset = scrollbar.total.saturating_sub(scrollbar.len);
    let offset = offset_from_bottom.min(max_offset).min(isize::MAX as usize) as isize;
    if offset > 0 {
        terminal.scroll_viewport_delta(-offset);
    }
}

fn ghostty_extract_selection(
    core: &mut GhosttyPaneCore,
    selection: &crate::selection::Selection,
) -> Result<String, crate::ghostty::Error> {
    let ((start_row, start_col), (end_row, end_col)) = selection.ordered_cells();
    core.terminal.read_text_screen(
        (start_col, start_row),
        (end_col, end_row),
        selection.is_rectangle(),
    )
}

fn ghostty_line_from_cells(
    cells: &mut crate::ghostty::RowCellIter<'_>,
) -> Result<String, crate::ghostty::Error> {
    let mut line = String::new();
    while cells.next() {
        // The wide character before it already covers this cell.
        if cells.basic_data()?.wide != crate::ghostty::CellWide::SpacerTail {
            line.push_str(&ghostty_cell_symbol(cells)?);
        }
    }
    Ok(line.trim_end().to_string())
}

fn ghostty_cell_symbol(
    cells: &crate::ghostty::RowCellIter<'_>,
) -> Result<String, crate::ghostty::Error> {
    let basic = cells.basic_data()?;
    let mut codepoints = Vec::new();
    let mut text = String::new();
    ghostty_basic_cell_text_into(cells, &basic, &mut codepoints, &mut text)?;
    if text.chars().next().map(u32::from) == Some(crate::ghostty::KITTY_UNICODE_PLACEHOLDER) {
        return Ok(" ".to_string());
    }
    if text.is_empty() {
        return Ok(" ".to_string());
    }
    Ok(text)
}

pub(super) fn ghostty_blank_symbol_for_width(wide: crate::ghostty::CellWide) -> &'static str {
    match wide {
        crate::ghostty::CellWide::Wide => "  ",
        crate::ghostty::CellWide::SpacerTail => "",
        crate::ghostty::CellWide::Narrow | crate::ghostty::CellWide::SpacerHead => " ",
    }
}

/// The text of a cell, exactly as wide as Ghostty laid it out. Nothing else in
/// gmux or the outer terminal has to agree with that width, so whoever draws the
/// text must not derive the position of the next cell from it.
fn ghostty_buffer_symbol_into<'a>(
    cells: &crate::ghostty::RowCellIter<'_>,
    basic: &crate::ghostty::CellBasicData,
    hide_kitty_placeholders: bool,
    grapheme_codepoints: &mut Vec<u32>,
    symbol_scratch: &'a mut String,
) -> Result<&'a str, crate::ghostty::Error> {
    symbol_scratch.clear();
    match basic.wide {
        crate::ghostty::CellWide::SpacerTail => {}
        crate::ghostty::CellWide::SpacerHead => symbol_scratch.push(' '),
        crate::ghostty::CellWide::Narrow | crate::ghostty::CellWide::Wide => {
            if hide_kitty_placeholders
                && basic.codepoint == crate::ghostty::KITTY_UNICODE_PLACEHOLDER
            {
                symbol_scratch.push(' ');
            } else {
                ghostty_basic_cell_text_into(cells, basic, grapheme_codepoints, symbol_scratch)?;
            }
            if symbol_scratch.is_empty() {
                symbol_scratch.push(' ');
            }
        }
    }

    Ok(symbol_scratch.as_str())
}

fn ghostty_basic_cell_text_into(
    cells: &crate::ghostty::RowCellIter<'_>,
    basic: &crate::ghostty::CellBasicData,
    grapheme_codepoints: &mut Vec<u32>,
    text: &mut String,
) -> Result<(), crate::ghostty::Error> {
    text.clear();
    grapheme_codepoints.clear();
    // libghostty-vt keeps some control characters as cells. The host would act on them or
    // drop them, and the rest of the row would shift.
    if char::from_u32(basic.codepoint).is_some_and(char::is_control) {
        return Ok(());
    }
    if basic.graphemes_len > 0 {
        return cells.grapheme_text_into(grapheme_codepoints, text);
    }
    if basic.has_text {
        if let Some(ch) = char::from_u32(basic.codepoint) {
            text.push(ch);
        }
    }
    Ok(())
}

fn ghostty_reset_cell(
    cell: &mut ratatui::buffer::Cell,
    default_fg: Option<Color>,
    default_bg: Option<Color>,
) {
    cell.reset();
    cell.set_symbol(" ");
    if let Some(bg) = default_bg {
        cell.set_bg(bg);
    }
    if let Some(fg) = default_fg {
        cell.set_fg(fg);
    }
}

fn blank_cell_data(default_fg: Option<Color>, default_bg: Option<Color>) -> CellData {
    cell_data_from_style(
        CellSymbol::SPACE,
        ghostty_default_style(default_fg, default_bg),
    )
}

fn cell_data_from_style(symbol: CellSymbol, style: Style) -> CellData {
    let underline_style = if style.add_modifier.contains(Modifier::UNDERLINED) {
        protocol::UNDERLINE_SINGLE
    } else {
        protocol::UNDERLINE_NONE
    };
    cell_data_from_terminal_style(
        symbol,
        TerminalCellStyle {
            style,
            underline_style,
            overline: false,
        },
    )
}

#[derive(Clone, Copy)]
struct TerminalCellStyle {
    style: Style,
    underline_style: protocol::UnderlineStyle,
    overline: bool,
}

fn cell_data_from_terminal_style(symbol: CellSymbol, cell_style: TerminalCellStyle) -> CellData {
    CellData {
        symbol,
        fg: protocol::color_to_u32(cell_style.style.fg.unwrap_or(Color::Reset)),
        bg: protocol::color_to_u32(cell_style.style.bg.unwrap_or(Color::Reset)),
        modifier: protocol::modifier_to_u16(cell_style.style.add_modifier),
        underline_color: protocol::color_to_u32(
            cell_style.style.underline_color.unwrap_or(Color::Reset),
        ),
        underline_style: protocol::normalize_underline_style(cell_style.underline_style),
        overline: cell_style.overline,
        skip: false,
        hyperlink: None,
    }
}

fn ghostty_default_style(default_fg: Option<Color>, default_bg: Option<Color>) -> Style {
    let mut style = Style::default();
    if let Some(fg) = default_fg {
        style = style.fg(fg);
    }
    if let Some(bg) = default_bg {
        style = style.bg(bg);
    }
    style
}

fn ghostty_cell_style(
    cells: &crate::ghostty::RowCellIter<'_>,
    basic: &crate::ghostty::CellBasicData,
    default_fg: Option<Color>,
    default_bg: Option<Color>,
    resolved_fg: Option<Color>,
    resolved_bg: Option<Color>,
) -> TerminalCellStyle {
    let mut fg = match basic.style.fg_color {
        Some(color) => Some(ghostty_cell_color(color)),
        None => cells
            .fg_color()
            .ok()
            .flatten()
            .map(ghostty_color)
            .or(default_fg),
    };
    let mut bg = match basic.style.bg_color {
        Some(color) => Some(ghostty_cell_color(color)),
        None => cells
            .content_bg_color()
            .ok()
            .flatten()
            .map(ghostty_cell_color)
            .or_else(|| cells.bg_color().ok().flatten().map(ghostty_color))
            .or(default_bg),
    };
    if basic.style.invisible {
        fg = bg.or(default_bg);
    }
    if basic.style.inverse {
        // When the background is transparent (None), resolve it to the
        // actual terminal background color before swapping.  Otherwise
        // the swapped fg becomes None (Color::Reset) which the host
        // terminal renders as its default foreground — the same hue as
        // the new bg, making inverse text invisible.
        if bg.is_none() {
            bg = resolved_bg;
        }
        if fg.is_none() {
            fg = resolved_fg;
        }
        std::mem::swap(&mut fg, &mut bg);
    }

    let mut style = ghostty_default_style(fg, bg);
    if let Some(underline_color) = basic.style.underline_color.map(ghostty_cell_color) {
        style = style.underline_color(underline_color);
    }
    let mut modifiers = Modifier::empty();
    if basic.style.bold {
        modifiers |= Modifier::BOLD;
    }
    if basic.style.italic {
        modifiers |= Modifier::ITALIC;
    }
    if basic.style.faint {
        modifiers |= Modifier::DIM;
    }
    if basic.style.blink {
        modifiers |= Modifier::SLOW_BLINK;
    }
    let underline_style = protocol::normalize_underline_style(basic.style.underline);
    if underline_style != protocol::UNDERLINE_NONE {
        modifiers |= Modifier::UNDERLINED;
    }
    if basic.style.strikethrough {
        modifiers |= Modifier::CROSSED_OUT;
    }
    TerminalCellStyle {
        style: style.add_modifier(modifiers),
        underline_style,
        overline: basic.style.overline,
    }
}

fn ghostty_default_fg(
    color: crate::ghostty::RgbColor,
    host_theme: crate::terminal_theme::TerminalTheme,
    initial_default_foreground: Option<crate::ghostty::RgbColor>,
) -> Option<Color> {
    if let Some(host_foreground) = host_theme.foreground {
        if host_foreground == terminal_theme_color(color) {
            None
        } else {
            Some(ghostty_color(color))
        }
    } else if initial_default_foreground.is_some_and(|initial| initial != color) {
        Some(ghostty_color(color))
    } else {
        None
    }
}

fn ghostty_default_bg(
    color: crate::ghostty::RgbColor,
    host_theme: crate::terminal_theme::TerminalTheme,
    initial_default_background: Option<crate::ghostty::RgbColor>,
) -> Option<Color> {
    if let Some(host_background) = host_theme.background {
        if host_background == terminal_theme_color(color) {
            None
        } else {
            Some(ghostty_color(color))
        }
    } else if initial_default_background.is_some_and(|initial| initial != color) {
        Some(ghostty_color(color))
    } else {
        None
    }
}

fn terminal_theme_color(color: crate::ghostty::RgbColor) -> crate::terminal_theme::RgbColor {
    crate::terminal_theme::RgbColor {
        r: color.r,
        g: color.g,
        b: color.b,
    }
}

fn ghostty_cell_color(color: crate::ghostty::CellColor) -> Color {
    match color {
        crate::ghostty::CellColor::Palette(index) => Color::Indexed(index),
        crate::ghostty::CellColor::Rgb(color) => ghostty_color(color),
    }
}

fn ghostty_color(color: crate::ghostty::RgbColor) -> Color {
    Color::Rgb(color.r, color.g, color.b)
}

fn lines_to_text(lines: Vec<String>) -> String {
    let text = lines.join("\n");
    if text.is_empty() {
        text
    } else {
        format!("{text}\n")
    }
}

pub(super) fn trim_trailing_blank_rows(rows: &mut Vec<String>) {
    while rows.last().is_some_and(|row| row.trim().is_empty()) {
        rows.pop();
    }
}

fn contains_kitty_graphics_sequence(bytes: &[u8]) -> bool {
    bytes.windows(3).any(|window| window == b"\x1b_G")
}

fn should_probe_host_terminal_theme_restore(core: &GhosttyPaneCore) -> bool {
    if core.transient_default_color_owner_pgid.is_none() || core.host_terminal_theme.is_empty() {
        return false;
    }

    !core
        .terminal
        .active_screen()
        .map(|screen| screen == crate::ghostty::ActiveScreen::Alternate)
        .unwrap_or(false)
}

#[cfg(test)]
mod stress_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{layout::Rect, style::Color};
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;

    struct KittyGraphicsEnabledGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        previous: bool,
    }

    impl Drop for KittyGraphicsEnabledGuard {
        fn drop(&mut self) {
            crate::kitty_graphics::set_enabled(self.previous);
        }
    }

    fn set_kitty_graphics_enabled_for_test(enabled: bool) -> KittyGraphicsEnabledGuard {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        let lock = LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = crate::kitty_graphics::is_enabled();
        crate::kitty_graphics::set_enabled(enabled);
        KittyGraphicsEnabledGuard {
            _lock: lock,
            previous,
        }
    }

    fn write_numbered_lines(terminal: &mut crate::ghostty::Terminal, count: usize) {
        for i in 0..count {
            terminal.write(format!("{i:06}\r\n").as_bytes());
        }
    }

    fn write_wrapped_contract_lines(terminal: &mut crate::ghostty::Terminal, count: usize) {
        for i in 0..count {
            terminal.write(format!("WRAP-{i:03}-abcdefghijklmnopqrstuvwxyz\r\n").as_bytes());
        }
        terminal.write(b"END");
    }

    fn current_palette_color(pane: &GhosttyPaneTerminal, index: u8) -> crate::ghostty::RgbColor {
        let mut core = pane.core.lock().unwrap();
        let GhosttyPaneCore {
            terminal,
            render_state,
            ..
        } = &mut *core;
        render_state.update(terminal).unwrap();
        render_state.colors().unwrap().palette[usize::from(index)]
    }

    fn expected_osc_rgb_response(
        command: &str,
        color: crate::ghostty::RgbColor,
        terminator: &str,
    ) -> Bytes {
        let [r, g, b] = [color.r, color.g, color.b].map(|value| u16::from(value) * 257);
        Bytes::from(format!(
            "\x1b]{command};rgb:{r:04x}/{g:04x}/{b:04x}{terminator}"
        ))
    }

    fn expected_xtgettcap_response(cap_hex: &str, value: Option<&[u8]>) -> Bytes {
        let mut response = format!("\x1bP1+r{cap_hex}").into_bytes();
        if let Some(value) = value {
            response.push(b'=');
            append_upper_hex(value, &mut response);
        }
        response.extend_from_slice(b"\x1b\\");
        Bytes::from(response)
    }

    fn append_upper_hex(bytes: &[u8], output: &mut Vec<u8>) {
        const HEX: &[u8; 16] = b"0123456789ABCDEF";
        for &byte in bytes {
            output.push(HEX[usize::from(byte >> 4)]);
            output.push(HEX[usize::from(byte & 0x0f)]);
        }
    }

    fn render_bench_seconds() -> Duration {
        std::env::var("GMUX_RENDER_BENCH_SECONDS")
            .ok()
            .and_then(|value| value.parse::<f64>().ok())
            .filter(|seconds| *seconds > 0.0)
            .map(Duration::from_secs_f64)
            .unwrap_or_else(|| Duration::from_secs(3))
    }

    fn complex_scene_frame(cols: u16, rows: u16, frame_index: usize) -> Vec<u8> {
        let mut frame = String::with_capacity(usize::from(cols) * usize::from(rows) * 16);
        frame.push_str("\x1b[H");
        for y in 0..rows {
            for x in 0..cols {
                let fg = 16 + ((usize::from(x) * 5 + usize::from(y) * 7 + frame_index) % 216);
                let bg = 16 + ((usize::from(x) * 11 + usize::from(y) * 3 + frame_index * 2) % 216);
                let style = match (usize::from(x) + usize::from(y) + frame_index) % 8 {
                    0 => "1",
                    1 => "3",
                    2 => "4",
                    3 => "7",
                    4 => "9",
                    5 => "1;4",
                    6 => "3;7",
                    _ => "0",
                };
                let ch = match (usize::from(x) + usize::from(y) * 3 + frame_index) % 12 {
                    0 => 'a',
                    1 => 'Z',
                    2 => '0',
                    3 => '#',
                    4 => '░',
                    5 => '▒',
                    6 => '▓',
                    7 => '█',
                    8 => 'λ',
                    9 => '界',
                    10 => '✓',
                    _ => '·',
                };
                frame.push_str(&format!("\x1b[{style};38;5;{fg};48;5;{bg}m{ch}"));
            }
            if y + 1 < rows {
                frame.push_str("\x1b[0m\r\n");
            }
        }
        frame.push_str("\x1b[0m");
        frame.into_bytes()
    }

    fn sorted_micros(values: &[u128]) -> Vec<u128> {
        let mut sorted = values.to_vec();
        sorted.sort_unstable();
        sorted
    }

    fn percentile(sorted_values: &[u128], percentile: usize) -> u128 {
        if sorted_values.is_empty() {
            return 0;
        }
        let index = ((sorted_values.len() - 1) * percentile) / 100;
        sorted_values[index]
    }

    fn average_micros(values: &[u128]) -> u128 {
        if values.is_empty() {
            return 0;
        }
        values.iter().sum::<u128>() / values.len() as u128
    }

    fn print_bench_stats(label: &str, values: &[u128]) {
        let sorted = sorted_micros(values);
        println!(
            "{label}: avg={}us p50={}us p95={}us max={}us",
            average_micros(values),
            percentile(&sorted, 50),
            percentile(&sorted, 95),
            sorted.last().copied().unwrap_or_default()
        );
    }

    #[test]
    #[ignore = "render benchmark; run with `just bench-render-pipeline`"]
    fn render_pipeline_complex_scene_benchmark() {
        const COLS: u16 = 160;
        const ROWS: u16 = 48;
        const PRECOMPUTED_FRAMES: usize = 96;

        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(COLS, ROWS, 1_000_000).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        let frames: Vec<Vec<u8>> = (0..PRECOMPUTED_FRAMES)
            .map(|frame_index| complex_scene_frame(COLS, ROWS, frame_index))
            .collect();
        let backend = ratatui::backend::TestBackend::new(COLS, ROWS);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        let area = Rect::new(0, 0, COLS, ROWS);
        let bench_for = render_bench_seconds();
        let deadline = Instant::now() + bench_for;
        let mut frame_index = 0usize;
        let mut write_us = Vec::new();
        let mut render_us = Vec::new();
        let mut frame_us = Vec::new();
        let mut checksum = 0usize;

        while Instant::now() < deadline || frame_index < PRECOMPUTED_FRAMES {
            let frame_started = Instant::now();
            let ansi = &frames[frame_index % frames.len()];
            let write_started = Instant::now();
            pane.process_pty_bytes(pane_id, 0, ansi, &tx);
            write_us.push(write_started.elapsed().as_micros());

            let render_started = Instant::now();
            terminal
                .draw(|frame| pane.render(frame, area, false))
                .unwrap();
            render_us.push(render_started.elapsed().as_micros());

            checksum ^= terminal.backend().buffer()[(0, 0)].symbol().len();
            frame_us.push(frame_started.elapsed().as_micros());
            frame_index += 1;
        }
        std::hint::black_box(checksum);

        println!(
            "render_pipeline_complex_scene: frames={} cols={} rows={} seconds={:.2}",
            frame_index,
            COLS,
            ROWS,
            bench_for.as_secs_f64()
        );
        print_bench_stats("write_pty", &write_us);
        print_bench_stats("pane_render", &render_us);
        print_bench_stats("write_plus_render", &frame_us);
    }

    #[test]
    fn decscusr_cursor_shape_preserves_blinking_variants() {
        assert_eq!(
            decscusr_cursor_shape(crate::ghostty::CursorVisualStyle::Block, true),
            1
        );
        assert_eq!(
            decscusr_cursor_shape(crate::ghostty::CursorVisualStyle::Block, false),
            2
        );
        assert_eq!(
            decscusr_cursor_shape(crate::ghostty::CursorVisualStyle::Underline, true),
            3
        );
        assert_eq!(
            decscusr_cursor_shape(crate::ghostty::CursorVisualStyle::Underline, false),
            4
        );
        assert_eq!(
            decscusr_cursor_shape(crate::ghostty::CursorVisualStyle::Bar, true),
            5
        );
        assert_eq!(
            decscusr_cursor_shape(crate::ghostty::CursorVisualStyle::Bar, false),
            6
        );
        assert_eq!(
            decscusr_cursor_shape(crate::ghostty::CursorVisualStyle::BlockHollow, false),
            0
        );
    }

    #[test]
    fn host_terminal_theme_restore_probe_skips_when_no_transient_override() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        let core = pane.core.lock().unwrap();

        assert!(!should_probe_host_terminal_theme_restore(&core));
    }

    #[test]
    fn host_terminal_theme_restore_probe_skips_when_host_theme_unknown() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        {
            let mut core = pane.core.lock().unwrap();
            core.transient_default_color_owner_pgid = Some(42);
        }
        let core = pane.core.lock().unwrap();

        assert!(!should_probe_host_terminal_theme_restore(&core));
    }

    #[test]
    fn host_terminal_theme_restore_probe_skips_on_alternate_screen() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        terminal.write(b"\x1b[?1049h");
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        {
            let mut core = pane.core.lock().unwrap();
            core.transient_default_color_owner_pgid = Some(42);
            core.host_terminal_theme = crate::terminal_theme::TerminalTheme {
                foreground: Some(crate::terminal_theme::RgbColor {
                    r: 0xaa,
                    g: 0xbb,
                    b: 0xcc,
                }),
                background: Some(crate::terminal_theme::RgbColor {
                    r: 0x11,
                    g: 0x22,
                    b: 0x33,
                }),
                ..Default::default()
            };
        }
        let core = pane.core.lock().unwrap();

        assert!(!should_probe_host_terminal_theme_restore(&core));
    }

    #[test]
    fn host_terminal_theme_restore_probe_runs_when_restore_is_pending() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        {
            let mut core = pane.core.lock().unwrap();
            core.transient_default_color_owner_pgid = Some(42);
            core.host_terminal_theme = crate::terminal_theme::TerminalTheme {
                foreground: Some(crate::terminal_theme::RgbColor {
                    r: 0xaa,
                    g: 0xbb,
                    b: 0xcc,
                }),
                background: Some(crate::terminal_theme::RgbColor {
                    r: 0x11,
                    g: 0x22,
                    b: 0x33,
                }),
                ..Default::default()
            };
        }
        let core = pane.core.lock().unwrap();

        assert!(should_probe_host_terminal_theme_restore(&core));
    }

    #[test]
    fn ghostty_render_can_suppress_cursor_position() {
        let (tx, _rx) = mpsc::channel(4);
        let mut first_terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        first_terminal.write(b"left");
        let first = GhosttyPaneTerminal::new(first_terminal, tx.clone()).unwrap();

        let mut second_terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        second_terminal.write(b"r\r\nb");
        let second = GhosttyPaneTerminal::new(second_terminal, tx).unwrap();

        let backend = ratatui::backend::TestBackend::new(40, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| {
                first.render(frame, Rect::new(0, 0, 20, 5), true);
                second.render(frame, Rect::new(20, 0, 20, 5), false);
            })
            .unwrap();

        terminal.backend_mut().assert_cursor_position((4, 0));
    }

    #[test]
    fn ghostty_keyboard_protocol_tracks_live_terminal_flags() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        terminal.write(b"\x1b[>3u");
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        assert_eq!(
            pane.keyboard_protocol(),
            Some(crate::input::KeyboardProtocol::Kitty { flags: 3 })
        );
    }

    #[test]
    fn ghostty_plain_text_chars_still_encode_as_text() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        let encoded = pane.encode_terminal_key(
            crate::input::TerminalKey::new(
                crossterm::event::KeyCode::Char('a'),
                crossterm::event::KeyModifiers::empty(),
            ),
            crate::input::KeyboardProtocol::Legacy,
        );

        assert_eq!(encoded, b"a");
    }

    #[test]
    fn ghostty_key_encoding_honors_application_cursor_mode() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        terminal
            .mode_set(crate::ghostty::MODE_APPLICATION_CURSOR_KEYS, true)
            .unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        let encoded = pane.encode_terminal_key(
            crate::input::TerminalKey::new(
                crossterm::event::KeyCode::Up,
                crossterm::event::KeyModifiers::empty(),
            ),
            crate::input::KeyboardProtocol::Legacy,
        );

        assert_eq!(encoded, b"\x1bOA");
    }

    #[test]
    fn ghostty_seed_handoff_input_state_restores_input_modes() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        pane.seed_handoff_input_state(InputState {
            alternate_screen: true,
            application_cursor: true,
            bracketed_paste: true,
            focus_reporting: true,
            mouse_protocol_mode: crate::input::MouseProtocolMode::ButtonMotion,
            mouse_protocol_encoding: crate::input::MouseProtocolEncoding::Sgr,
            mouse_alternate_scroll: true,
            modify_other_keys: true,
        });

        assert_eq!(
            pane.input_state(),
            Some(InputState {
                alternate_screen: true,
                application_cursor: true,
                bracketed_paste: true,
                focus_reporting: true,
                mouse_protocol_mode: crate::input::MouseProtocolMode::ButtonMotion,
                mouse_protocol_encoding: crate::input::MouseProtocolEncoding::Sgr,
                mouse_alternate_scroll: true,
                modify_other_keys: true,
            })
        );

        let encoded = pane.encode_terminal_key(
            crate::input::TerminalKey::new(
                crossterm::event::KeyCode::Up,
                crossterm::event::KeyModifiers::empty(),
            ),
            crate::input::KeyboardProtocol::Legacy,
        );
        assert_eq!(encoded, b"\x1bOA");

        let key = crate::input::parse_terminal_key_sequence("\x1b[13;2u").unwrap();
        let encoded = pane.encode_terminal_key(key, crate::input::KeyboardProtocol::Legacy);
        assert_eq!(encoded, b"\x1b[27;2;13~");
    }

    #[cfg(unix)]
    fn handoff_test_terminal(rows: u16, bytes: &[u8]) -> GhosttyPaneTerminal {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(40, rows, 1_000_000).unwrap();
        terminal.write(bytes);
        GhosttyPaneTerminal::new(terminal, tx).unwrap()
    }

    #[cfg(unix)]
    fn screen_state(pane: &GhosttyPaneTerminal) -> (String, String, usize, (u16, u16)) {
        let core = pane.core.lock().unwrap();
        let text = ghostty_recent_text(&core, usize::MAX).unwrap();
        let total_rows = core.terminal.total_rows().unwrap();
        let cursor = core.terminal.cursor_position().unwrap();
        drop(core);
        (pane.visible_text(), text, total_rows, cursor)
    }

    #[cfg(unix)]
    fn rebuilt_from_handoff(source: &GhosttyPaneTerminal, rows: u16) -> GhosttyPaneTerminal {
        let screens = source.handoff_screens().unwrap();
        let restored = handoff_test_terminal(rows, b"");
        restored.seed_handoff_primary_screen(screens.primary.as_ref().unwrap());
        restored.seed_handoff_input_state(source.input_state().unwrap());
        if let Some(alternate) = &screens.alternate {
            restored.seed_handoff_alternate_screen_ansi(alternate);
        }
        restored
    }

    #[cfg(unix)]
    #[test]
    fn handoff_keeps_the_primary_screen_in_place() {
        let lines: String = (0..200)
            .map(|line| format!("history line {line}\r\n"))
            .collect();
        for tail in [
            "$ prompt",
            "$ \x1b[2J\x1b[Hcleared\r\n$ ",
            "status\x1b[2;5H",
            "a line that is longer than the forty columns of this terminal\r\n",
            "$ \x1b[31ma command that is forty columns long!!",
            "$ a command that ends in a wide letter 界",
            "$ a command with its last letter erased\x1b7!\x1b[X\x1b8",
            "status\x1b[2;1Ha full line above the end of the screen.",
        ] {
            for alternate in ["", "\x1b[?1049h\x1b[H"] {
                let output = format!("{lines}{alternate}{tail}");
                let source = handoff_test_terminal(6, output.as_bytes());

                let restored = rebuilt_from_handoff(&source, 6);

                assert_eq!(screen_state(&restored), screen_state(&source), "{output:?}");
                for pane in [&source, &restored] {
                    pane.core.lock().unwrap().terminal.write(b"next");
                }
                assert_eq!(screen_state(&restored), screen_state(&source), "{output:?}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn handoff_keeps_the_primary_screen_behind_an_alternate_one() {
        let lines: String = (0..200)
            .map(|line| format!("history line {line}\r\n"))
            .collect();
        let source = handoff_test_terminal(
            6,
            format!("{lines}$ editor\x1b[?1049h\x1b[2J\x1b[3;4Hediting").as_bytes(),
        );
        let before = screen_state(&source);

        let restored = rebuilt_from_handoff(&source, 6);

        assert_eq!(
            screen_state(&source),
            before,
            "reading must not disturb the source"
        );
        assert_eq!(screen_state(&restored), before);
        for pane in [&source, &restored] {
            pane.core.lock().unwrap().terminal.write(b"\x1b[?1049l");
        }
        let (visible, history, total_rows, _) = screen_state(&source);
        assert!(visible.contains("$ editor"));
        assert!(history.contains("history line 0\n"));
        assert_eq!(total_rows, 201);
        assert_eq!(screen_state(&restored), screen_state(&source));
    }

    #[cfg(unix)]
    #[test]
    fn handoff_keeps_the_character_set_of_an_alternate_screen() {
        for charset in ["\x1b(0", "\x1b)0\x0e"] {
            let output = format!("$ editor\x1b[?1049h\x1b[H{}{charset}", "q".repeat(40));
            let source = handoff_test_terminal(6, output.as_bytes());
            let restored = rebuilt_from_handoff(&source, 6);
            for pane in [&source, &restored] {
                pane.core.lock().unwrap().terminal.write(b"q");
            }
            assert!(source.visible_text().contains("q\n─"));
            assert_eq!(screen_state(&restored), screen_state(&source));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_handoff_that_fails_leaves_the_saved_cursor_alone() {
        let output = b"$ editor\x1b[?1049h\x1b[3;4H\x1b[31m\x1b7\x1b[m\x1b[1;1Hready";
        let source = handoff_test_terminal(6, output);
        let untouched = handoff_test_terminal(6, output);
        source.handoff_screens().unwrap();
        for pane in [&source, &untouched] {
            pane.core.lock().unwrap().terminal.write(b"!\x1b8Z");
        }
        assert_eq!(screen_state(&source), screen_state(&untouched));
        assert_eq!(source.visible_ansi(), untouched.visible_ansi());
    }

    #[cfg(unix)]
    #[test]
    fn a_handoff_that_fails_in_the_middle_of_a_sequence_leaves_no_trace() {
        let lines: String = (0..200).map(|line| format!("line {line}\r\n")).collect();
        let sequences: [(&[u8], &[u8]); 4] = [
            (b"\x1b[3", b"1m"),
            (b"\x1b]0;ti", b"tle\x07"),
            (b"\x1b_Ga=t,f=24,s=1,v=1;AA", b"AA\x1b\\"),
            (&"é".as_bytes()[..1], &"é".as_bytes()[1..]),
        ];
        for (start, rest) in sequences {
            let mut output =
                format!("{lines}\x1b[?1049h\x1b[3;4H\x1b[7m\x1b7\x1b[m\x1b[1;1Hediting")
                    .into_bytes();
            output.extend(start);
            let source = handoff_test_terminal(6, &output);
            let untouched = handoff_test_terminal(6, &output);
            let primary = source.handoff_screens().unwrap().primary.unwrap();
            assert!(primary.ansi.contains("line 0\r\n"));
            for pane in [&source, &untouched] {
                let mut core = pane.core.lock().unwrap();
                core.terminal.write(rest);
                core.terminal.write(b"Z\x1b8Q");
            }
            assert_eq!(screen_state(&source), screen_state(&untouched));
            assert_eq!(source.visible_ansi(), untouched.visible_ansi());
        }
    }

    #[test]
    fn ghostty_seed_handoff_alternate_screen_ansi_restores_visible_content() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(40, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        pane.seed_handoff_input_state(InputState {
            alternate_screen: true,
            application_cursor: false,
            bracketed_paste: false,
            focus_reporting: false,
            mouse_protocol_mode: crate::input::MouseProtocolMode::ButtonMotion,
            mouse_protocol_encoding: crate::input::MouseProtocolEncoding::Sgr,
            mouse_alternate_scroll: false,
            modify_other_keys: false,
        });
        pane.seed_handoff_alternate_screen_ansi("HANDOFF-ALT");

        assert!(pane
            .input_state()
            .is_some_and(|input_state| input_state.alternate_screen));
        assert!(pane.visible_text().contains("HANDOFF-ALT"));
        assert!(pane
            .encode_mouse_button(
                crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                1,
                1,
                crossterm::event::KeyModifiers::empty(),
            )
            .is_some());
    }

    #[test]
    fn ghostty_seed_handoff_captured_alternate_screen_ansi_preserves_mouse_modes() {
        let (source_tx, _source_rx) = mpsc::channel(4);
        let mut source_terminal = crate::ghostty::Terminal::new(40, 5, 0).unwrap();
        source_terminal.write(b"\x1b[?1049h\x1b[2JHANDOFF-ALT\x1b[?1002h\x1b[?1006h");
        let source = GhosttyPaneTerminal::new(source_terminal, source_tx).unwrap();
        let input_state = source.input_state().expect("source input state");
        let ansi = source.visible_ansi();

        let (restored_tx, _restored_rx) = mpsc::channel(4);
        let restored_terminal = crate::ghostty::Terminal::new(40, 5, 0).unwrap();
        let restored = GhosttyPaneTerminal::new(restored_terminal, restored_tx).unwrap();
        restored.seed_handoff_input_state(input_state);
        restored.seed_handoff_alternate_screen_ansi(&ansi);

        assert!(restored.visible_text().contains("HANDOFF-ALT"));
        assert_eq!(restored.input_state(), Some(input_state));
        assert!(restored
            .encode_mouse_button(
                crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                1,
                1,
                crossterm::event::KeyModifiers::empty(),
            )
            .is_some());
    }

    #[test]
    fn ghostty_handoff_seeded_mouse_modes_survive_resize() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        let input_state = InputState {
            alternate_screen: true,
            application_cursor: false,
            bracketed_paste: false,
            focus_reporting: false,
            mouse_protocol_mode: crate::input::MouseProtocolMode::ButtonMotion,
            mouse_protocol_encoding: crate::input::MouseProtocolEncoding::Sgr,
            mouse_alternate_scroll: false,
            modify_other_keys: false,
        };

        pane.seed_handoff_input_state(input_state);
        pane.seed_handoff_alternate_screen_ansi("HANDOFF-ALT");
        let _ = pane.resize(18, 54, 8, 16);

        let restored_state = pane.input_state().expect("input state after resize");
        assert_eq!(
            restored_state.mouse_protocol_mode,
            input_state.mouse_protocol_mode
        );
        assert_eq!(
            restored_state.mouse_protocol_encoding,
            input_state.mouse_protocol_encoding
        );
        assert_eq!(
            restored_state.alternate_screen,
            input_state.alternate_screen
        );
        assert!(pane
            .encode_mouse_button(
                crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
                1,
                1,
                crossterm::event::KeyModifiers::empty(),
            )
            .is_some());
    }

    #[test]
    fn ghostty_key_encoder_updates_after_terminal_mode_changes() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);

        let before = pane.encode_terminal_key(
            crate::input::TerminalKey::new(
                crossterm::event::KeyCode::Up,
                crossterm::event::KeyModifiers::empty(),
            ),
            crate::input::KeyboardProtocol::Legacy,
        );
        assert_eq!(before, b"\x1b[A");

        pane.process_pty_bytes(pane_id, 0, b"\x1b[?1h", &tx);

        let after = pane.encode_terminal_key(
            crate::input::TerminalKey::new(
                crossterm::event::KeyCode::Up,
                crossterm::event::KeyModifiers::empty(),
            ),
            crate::input::KeyboardProtocol::Legacy,
        );
        assert_eq!(after, b"\x1bOA");
    }

    #[test]
    fn ghostty_key_encoder_updates_after_kitty_flag_changes() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        let key = crate::input::TerminalKey::new(
            crossterm::event::KeyCode::Enter,
            crossterm::event::KeyModifiers::CONTROL | crossterm::event::KeyModifiers::SHIFT,
        );

        let before = pane.encode_terminal_key(key, crate::input::KeyboardProtocol::Legacy);
        pane.process_pty_bytes(pane_id, 0, b"\x1b[>1u", &tx);
        let after = pane.encode_terminal_key(key, crate::input::KeyboardProtocol::Legacy);

        assert_ne!(before, after);
        assert_eq!(after, b"\x1b[13;6u");
    }

    #[test]
    fn ghostty_kitty_pane_encodes_shift_enter_as_csi_u() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        pane.process_pty_bytes(pane_id, 0, b"\x1b[>5u", &tx);

        let key = crate::input::parse_terminal_key_sequence("\x1b[13;2u").unwrap();
        let encoded = pane.encode_terminal_key(key, crate::input::KeyboardProtocol::Legacy);

        assert_eq!(
            pane.keyboard_protocol(),
            Some(crate::input::KeyboardProtocol::Kitty { flags: 5 })
        );
        assert_eq!(encoded, b"\x1b[13;2u");
    }

    #[test]
    fn ghostty_seed_keyboard_protocol_flags_restores_shift_enter_encoding() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        pane.seed_keyboard_protocol_flags(5);

        let key = crate::input::parse_terminal_key_sequence("\x1b[13;2u").unwrap();
        let encoded = pane.encode_terminal_key(key, crate::input::KeyboardProtocol::Legacy);

        assert_eq!(
            pane.keyboard_protocol(),
            Some(crate::input::KeyboardProtocol::Kitty { flags: 5 })
        );
        assert_eq!(encoded, b"\x1b[13;2u");
    }

    #[test]
    fn ghostty_keyboard_protocol_state_replays_nested_stack() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        pane.process_pty_bytes(pane_id, 0, b"\x1b[>1u\x1b[>5u", &tx);

        let ansi = pane.kitty_keyboard_state_ansi().unwrap();

        let (restored_tx, _restored_rx) = mpsc::channel(4);
        let restored_terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let restored = GhosttyPaneTerminal::new(restored_terminal, restored_tx).unwrap();
        restored.seed_keyboard_protocol_ansi(&ansi);
        assert_eq!(
            restored.keyboard_protocol(),
            Some(crate::input::KeyboardProtocol::Kitty { flags: 5 })
        );

        let (pop_tx, _pop_rx) = mpsc::channel(4);
        restored.process_pty_bytes(pane_id, 0, b"\x1b[<u", &pop_tx);
        assert_eq!(
            restored.keyboard_protocol(),
            Some(crate::input::KeyboardProtocol::Kitty { flags: 1 })
        );
    }

    #[test]
    fn ghostty_modify_other_keys_mode_one_preserves_shift_enter() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        pane.process_pty_bytes(pane_id, 0, b"\x1b[>4;1m", &tx);

        let key = crate::input::parse_terminal_key_sequence("\x1b[13;2u").unwrap();
        let encoded = pane.encode_terminal_key(key, crate::input::KeyboardProtocol::Legacy);

        assert_eq!(encoded, b"\x1b[27;2;13~");
    }

    #[test]
    fn ghostty_kitty_pane_encodes_parsed_legacy_alt_backspace_as_csi_u() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        pane.process_pty_bytes(pane_id, 0, b"\x1b[>1u", &tx);

        let key = crate::input::parse_terminal_key_sequence("\x1b\x7f").unwrap();
        let encoded = pane.encode_terminal_key(key, crate::input::KeyboardProtocol::Legacy);

        assert_eq!(encoded, b"\x1b[127;3u");
    }

    #[test]
    fn ghostty_key_encoders_are_isolated_per_pane() {
        let (tx, _rx) = mpsc::channel(4);
        let first = GhosttyPaneTerminal::new(
            crate::ghostty::Terminal::new(80, 24, 0).unwrap(),
            tx.clone(),
        )
        .unwrap();
        let second = GhosttyPaneTerminal::new(
            crate::ghostty::Terminal::new(80, 24, 0).unwrap(),
            tx.clone(),
        )
        .unwrap();

        first.process_pty_bytes(PaneId::from_raw(1), 0, b"\x1b[?1h", &tx);

        let first_encoded = first.encode_terminal_key(
            crate::input::TerminalKey::new(
                crossterm::event::KeyCode::Up,
                crossterm::event::KeyModifiers::empty(),
            ),
            crate::input::KeyboardProtocol::Legacy,
        );
        let second_encoded = second.encode_terminal_key(
            crate::input::TerminalKey::new(
                crossterm::event::KeyCode::Up,
                crossterm::event::KeyModifiers::empty(),
            ),
            crate::input::KeyboardProtocol::Legacy,
        );

        assert_eq!(first_encoded, b"\x1bOA");
        assert_eq!(second_encoded, b"\x1b[A");
    }

    #[test]
    fn ghostty_mouse_button_encoding_uses_live_terminal_state() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        terminal.write(b"\x1b[?1000h\x1b[?1006h");
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        let encoded = pane.encode_mouse_button(
            crossterm::event::MouseEventKind::Up(crossterm::event::MouseButton::Left),
            11,
            9,
            crossterm::event::KeyModifiers::empty(),
        );

        assert_eq!(encoded.as_deref(), Some(&b"\x1b[<0;12;10m"[..]));
    }

    #[test]
    fn ghostty_mouse_drag_encoding_uses_motion_reporting_state() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        terminal.write(b"\x1b[?1002h\x1b[?1006h");
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        let encoded = pane.encode_mouse_button(
            crossterm::event::MouseEventKind::Drag(crossterm::event::MouseButton::Left),
            4,
            6,
            crossterm::event::KeyModifiers::SHIFT,
        );

        assert_eq!(encoded.as_deref(), Some(&b"\x1b[<36;5;7M"[..]));
    }

    #[test]
    fn ghostty_mouse_moved_encoding_uses_any_motion_state() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        terminal.write(b"\x1b[?1003h\x1b[?1006h");
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        let encoded = pane.encode_mouse_motion(
            crossterm::event::MouseEventKind::Moved,
            4,
            6,
            crossterm::event::KeyModifiers::empty(),
        );

        assert_eq!(encoded.as_deref(), Some(&b"\x1b[<35;5;7M"[..]));
    }

    #[test]
    fn ghostty_mouse_sgr_pixels_downgrades_to_cell_coordinates() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        terminal.write(b"\x1b[?1003h\x1b[?1006h\x1b[?1016h");
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        let encoded = pane.encode_mouse_motion(
            crossterm::event::MouseEventKind::Moved,
            4,
            6,
            crossterm::event::KeyModifiers::empty(),
        );

        assert_eq!(encoded.as_deref(), Some(&b"\x1b[<35;5;7M"[..]));
    }

    fn render_cells_to_symbols(
        terminal: &mut crate::ghostty::Terminal,
    ) -> Vec<(crate::ghostty::CellWide, String)> {
        let mut render_state = crate::ghostty::RenderState::new().unwrap();
        render_state.update(terminal).unwrap();

        let mut row_iterator = crate::ghostty::RowIterator::new().unwrap();
        let mut rows = render_state
            .populate_row_iterator(&mut row_iterator)
            .unwrap();
        let mut row_cells = crate::ghostty::RowCells::new().unwrap();
        let mut grapheme_codepoints = Vec::new();
        let mut symbol_scratch = String::new();
        let mut out = Vec::new();

        if rows.next() {
            let mut cells = rows.populate_cells(&mut row_cells).unwrap();
            while cells.next() {
                let basic = cells.basic_data().unwrap_or_default();
                let symbol = ghostty_buffer_symbol_into(
                    &cells,
                    &basic,
                    false,
                    &mut grapheme_codepoints,
                    &mut symbol_scratch,
                )
                .unwrap()
                .to_string();
                out.push((basic.wide, symbol));
            }
        }

        out
    }

    #[test]
    fn grapheme_cluster_mode_renders_flag_emoji_in_single_wide_cell() {
        let mut terminal = crate::ghostty::Terminal::new(40, 1, 0).unwrap();
        terminal.write("🇧🇷".as_bytes());

        let cells = render_cells_to_symbols(&mut terminal);

        assert!(
            cells
                .iter()
                .any(|(wide, symbol)| *wide == crate::ghostty::CellWide::Wide && symbol == "🇧🇷"),
            "expected a wide cell containing the full flag grapheme, got {cells:?}"
        );
    }

    #[test]
    fn grapheme_cluster_mode_renders_zwj_family_in_single_wide_cell() {
        let mut terminal = crate::ghostty::Terminal::new(40, 1, 0).unwrap();
        terminal.write("👨\u{200d}👩\u{200d}👧".as_bytes());

        let cells = render_cells_to_symbols(&mut terminal);

        assert!(
            cells
                .iter()
                .any(|(wide, symbol)| *wide == crate::ghostty::CellWide::Wide
                    && symbol == "👨\u{200d}👩\u{200d}👧"),
            "expected a wide cell containing the full ZWJ grapheme, got {cells:?}"
        );
    }

    #[test]
    fn pane_scrollback_controls_reach_top_without_ui_interference() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(80, 3, 100).unwrap();
        write_numbered_lines(&mut terminal, 1000);
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        let before = pane.scroll_metrics().expect("scroll metrics before scroll");
        assert!(before.max_offset_from_bottom > 0);
        assert_eq!(before.offset_from_bottom, 0);

        pane.set_scroll_offset_from_bottom(before.max_offset_from_bottom);

        let after = pane.scroll_metrics().expect("scroll metrics after scroll");
        assert_eq!(after.offset_from_bottom, after.max_offset_from_bottom);
        assert!(pane.visible_text().contains("000000"));
    }

    #[test]
    fn detection_text_stays_at_bottom_when_viewport_is_scrolled() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(80, 3, 100).unwrap();
        write_numbered_lines(&mut terminal, 10);
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        let bottom_snapshot = pane.detection_text();
        assert_eq!(bottom_snapshot, pane.recent_text(3));
        assert!(bottom_snapshot.contains("000009"));

        let before = pane.scroll_metrics().expect("scroll metrics before scroll");
        pane.set_scroll_offset_from_bottom(before.max_offset_from_bottom);

        assert!(pane.visible_text().contains("000000"));
        assert_eq!(pane.detection_text(), bottom_snapshot);
    }

    #[test]
    fn extract_selection_reads_screen_rows_not_current_viewport() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(8, 3, 1024).unwrap();
        write_numbered_lines(&mut terminal, 8);
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        pane.set_scroll_offset_from_bottom(3);
        let metrics = pane
            .scroll_metrics()
            .expect("scroll metrics after initial scroll");
        let mut selection =
            crate::selection::Selection::anchor(PaneId::from_raw(1), 0, 0, Some(metrics));
        selection.drag(5, 2, Rect::new(0, 0, 8, 3), Some(metrics));

        pane.scroll_reset();

        let text = pane
            .extract_selection(&selection)
            .expect("selection should extract text");
        assert_eq!(text, "000003\n000004\n000005");
    }

    #[test]
    fn recent_unwrapped_text_ignores_soft_wraps() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(5, 3, 100).unwrap();
        terminal.write(b"ABCDEFGHIJ");
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        assert_eq!(pane.recent_text(3), "ABCDE\nFGHIJ\n");
        assert_eq!(pane.recent_unwrapped_text(3), "ABCDEFGHIJ");
    }

    #[test]
    fn visible_ansi_preserves_cell_style_sequences() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(20, 3, 100).unwrap();
        terminal.write(b"\x1b[31;1mred\x1b[0m plain");
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        let ansi = pane.visible_ansi();
        assert!(ansi.contains("red"));
        assert!(ansi.contains("plain"));
        assert!(ansi.contains("\x1b["));
    }

    #[test]
    fn recent_ansi_can_read_styled_scrollback() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(20, 3, 100).unwrap();
        terminal.write(b"\x1b[34mblue\x1b[0m\r\nline2\r\nline3\r\nline4");
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        let ansi = pane.recent_ansi(4);
        assert!(ansi.contains("blue"));
        assert!(ansi.contains("line4"));
        assert!(ansi.contains("\x1b["));
    }

    #[test]
    fn resize_reflow_keeps_scrolled_viewport_and_bottom_detection_sane() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(12, 4, 10_000).unwrap();
        write_wrapped_contract_lines(&mut terminal, 40);
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        let bottom_snapshot = pane.detection_text();
        assert!(bottom_snapshot.contains("END"));

        let initial = pane.scroll_metrics().expect("initial scroll metrics");
        assert!(initial.max_offset_from_bottom > 0);
        pane.set_scroll_offset_from_bottom(initial.max_offset_from_bottom / 2);
        assert!(!pane.visible_text().trim().is_empty());

        for (rows, cols) in [(4, 10), (4, 7), (6, 18), (3, 9), (5, 12)] {
            pane.resize(rows, cols, 0, 0);

            let metrics = pane.scroll_metrics().expect("scroll metrics after resize");
            assert_eq!(metrics.viewport_rows, rows as usize);
            assert!(metrics.offset_from_bottom <= metrics.max_offset_from_bottom);
            assert!(
                metrics.offset_from_bottom > 0,
                "resize should preserve a scrolled viewport instead of jumping to bottom"
            );
            assert!(metrics.max_offset_from_bottom > 0);
            let visible = pane.visible_text();
            assert!(
                !visible.trim().is_empty(),
                "visible text should not be empty after resize to {rows}x{cols}; metrics={metrics:?}; detection={:?}; recent={:?}",
                pane.detection_text(),
                pane.recent_text(6)
            );
            assert!(
                pane.detection_text().contains("END"),
                "bottom detection should remain independent from the scrolled viewport after resize"
            );
        }
    }

    #[test]
    fn resize_recovery_does_not_replay_history_when_visible_screen_was_blank() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(20, 3, 10_000).unwrap();
        terminal.write(b"old history\r\n\x1b[2J\x1b[H");
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        assert!(pane.visible_text().trim().is_empty());
        assert!(pane.detection_text().trim().is_empty());

        pane.resize(3, 20, 0, 0);

        assert!(pane.visible_text().trim().is_empty());
        assert!(pane.detection_text().trim().is_empty());
        assert!(pane.recent_text(3).trim().is_empty());
    }

    #[test]
    fn resize_recovery_does_not_replay_scrolled_history_over_blank_bottom() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(20, 3, 10_000).unwrap();
        write_numbered_lines(&mut terminal, 20);
        terminal.write(b"\x1b[2J\x1b[H");
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        assert!(pane.detection_text().trim().is_empty());
        let metrics = pane.scroll_metrics().expect("scroll metrics");
        pane.set_scroll_offset_from_bottom(metrics.max_offset_from_bottom);
        assert!(!pane.visible_text().trim().is_empty());

        pane.resize(3, 20, 0, 0);

        assert!(pane.detection_text().trim().is_empty());
        assert!(pane.recent_text(3).trim().is_empty());
    }

    #[test]
    fn resize_returns_in_band_size_report_response() {
        let (tx, _rx) = mpsc::channel(4);
        let mut terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        terminal.mode_set(2048, true).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();

        let responses = pane.resize(40, 100, 9, 18);

        assert_eq!(
            responses,
            vec![Bytes::from_static(b"\x1B[48;40;100;720;900t")]
        );
    }

    #[test]
    fn synchronized_output_suppresses_intermediate_render_requests_until_batch_ends() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 0).unwrap();
        let pane_terminal = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);

        pane_terminal.collect_dirty_patch(80, 24);
        let begin = pane_terminal.process_pty_bytes(pane_id, 0, b"\x1b[?2026h", &tx);
        assert!(!begin.request_render);

        let body = pane_terminal.process_pty_bytes(pane_id, 0, b"hello", &tx);
        assert!(!body.request_render);

        let end = pane_terminal.process_pty_bytes(pane_id, 0, b"\x1b[?2026l", &tx);
        assert!(end.request_render);
    }

    fn drawn_text(pane: &GhosttyPaneTerminal) -> String {
        let area = Rect::new(0, 0, 10, 2);
        let backend = ratatui::backend::TestBackend::new(area.width, area.height);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, area, false))
            .unwrap();
        let cells = terminal.backend().buffer().content();
        let text: String = cells.iter().map(|cell| cell.symbol()).collect();
        text.trim_end().to_owned()
    }

    #[test]
    fn an_unfinished_synchronized_frame_is_never_drawn() {
        let output = b"\x1b[Hnew\x1b[?2026h\x1b[2J\x1b[Hhalf";
        for split in 0..=output.len() {
            let (tx, _rx) = mpsc::channel(4);
            let terminal = crate::ghostty::Terminal::new(10, 2, 0).unwrap();
            let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
            let pane_id = PaneId::from_raw(1);
            pane.process_pty_bytes(pane_id, 0, b"old", &tx);
            pane.process_pty_bytes(pane_id, 0, &output[..split], &tx);
            let result = pane.process_pty_bytes(pane_id, 0, &output[split..], &tx);
            if split == 0 {
                assert!(result.request_render, "the finished part is new");
            }
            assert_eq!(drawn_text(&pane), "new", "split at {split}");
            assert!(pane.cursor_state().is_some_and(|cursor| cursor.x == 3));
            assert!(matches!(
                pane.collect_dirty_patch(10, 2),
                TerminalDirtyPatchOutcome::Clean
            ));

            let end = pane.process_pty_bytes(pane_id, 0, b"!\x1b[?2026l", &tx);
            assert!(end.request_render);
            assert_eq!(drawn_text(&pane), "half!");
        }
    }

    #[test]
    fn resizing_shows_a_synchronized_frame_in_progress() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(8, 2, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        pane.process_pty_bytes(PaneId::from_raw(1), 0, b"\x1b[?2026hhalf", &tx);
        assert_eq!(drawn_text(&pane), "");
        pane.resize(2, 10, 8, 16);
        assert_eq!(drawn_text(&pane), "half");
    }

    #[test]
    fn seeded_history_is_rendered_on_next_draw() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 100).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        pane.seed_history_ansi("restored history");

        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let row = (0..16).map(|x| buffer[(x, 0)].symbol()).collect::<String>();
        assert_eq!(row, "restored history");
    }

    #[test]
    fn render_leaves_unknown_host_default_background_transparent() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        {
            let mut core = pane.core.lock().unwrap();
            core.terminal.write(b"hi");
        }

        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();

        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), "h");
        assert_eq!(buffer[(0, 0)].style().fg, Some(Color::Reset));
        assert_eq!(buffer[(0, 0)].style().bg, Some(Color::Reset));
        assert_eq!(buffer[(2, 0)].symbol(), " ");
        assert_eq!(buffer[(2, 0)].style().fg, Some(Color::Reset));
        assert_eq!(buffer[(2, 0)].style().bg, Some(Color::Reset));
    }

    #[test]
    fn render_blanks_kitty_unicode_placeholders_when_graphics_enabled() {
        let _kitty_graphics = set_kitty_graphics_enabled_for_test(true);
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();
        {
            let mut core = pane.core.lock().unwrap();
            core.terminal
                .write("before\u{10eeee}\u{0305}\u{0305}after".as_bytes());
        }

        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();

        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), "b");
        assert_eq!(buffer[(6, 0)].symbol(), " ");
        assert_eq!(buffer[(7, 0)].symbol(), "a");
        assert_eq!(pane.visible_text().lines().next(), Some("before after"));
        assert_eq!(pane.recent_text(5), "before after\n");
    }

    #[test]
    fn render_keeps_explicit_cell_foreground_when_host_is_unknown() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        {
            let mut core = pane.core.lock().unwrap();
            core.terminal.write(b"\x1b[38;2;68;85;102mhi\x1b[0m");
        }

        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let expected_fg = Some(Color::Rgb(0x44, 0x55, 0x66));
        assert_eq!(buffer[(0, 0)].symbol(), "h");
        assert_eq!(buffer[(0, 0)].style().fg, expected_fg);
        assert_eq!(buffer[(2, 0)].symbol(), " ");
        assert_eq!(buffer[(2, 0)].style().fg, Some(Color::Reset));
    }

    #[test]
    fn render_keeps_explicit_cell_background_when_host_is_unknown() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        {
            let mut core = pane.core.lock().unwrap();
            core.terminal.write(b"\x1b[48;2;68;85;102mhi\x1b[0m");
        }

        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let expected_bg = Some(Color::Rgb(0x44, 0x55, 0x66));
        assert_eq!(buffer[(0, 0)].symbol(), "h");
        assert_eq!(buffer[(0, 0)].style().bg, expected_bg);
        assert_eq!(buffer[(2, 0)].symbol(), " ");
        assert_eq!(buffer[(2, 0)].style().bg, Some(Color::Reset));
    }

    #[test]
    fn render_preserves_palette_colors_instead_of_flattening_to_rgb() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        {
            let mut core = pane.core.lock().unwrap();
            core.terminal.write(
                b"\x1b[31mR\x1b[0m \x1b[38;5;171mI\x1b[0m \x1b[48;5;4mB\x1b[0m \x1b[38;2;1;2;3mT",
            );
        }

        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();

        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), "R");
        assert_eq!(buffer[(0, 0)].style().fg, Some(Color::Indexed(1)));
        assert_eq!(buffer[(2, 0)].symbol(), "I");
        assert_eq!(buffer[(2, 0)].style().fg, Some(Color::Indexed(171)));
        assert_eq!(buffer[(4, 0)].symbol(), "B");
        assert_eq!(buffer[(4, 0)].style().bg, Some(Color::Indexed(4)));
        assert_eq!(buffer[(6, 0)].symbol(), "T");
        assert_eq!(buffer[(6, 0)].style().fg, Some(Color::Rgb(1, 2, 3)));
    }

    #[test]
    fn render_preserves_palette_background_fill_cells() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        {
            let mut core = pane.core.lock().unwrap();
            core.terminal.write(b"\x1b[48;5;4m\x1b[K");
        }

        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();

        let buffer = terminal.backend().buffer();
        for x in 0..20 {
            assert_eq!(buffer[(x, 0)].symbol(), " ");
            assert_eq!(buffer[(x, 0)].style().bg, Some(Color::Indexed(4)));
        }
    }

    #[test]
    fn render_preserves_rgb_background_fill_cells() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        {
            let mut core = pane.core.lock().unwrap();
            core.terminal.write(b"\x1b[48;2;17;34;51m\x1b[K");
        }

        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();

        let buffer = terminal.backend().buffer();
        for x in 0..20 {
            assert_eq!(buffer[(x, 0)].symbol(), " ");
            assert_eq!(buffer[(x, 0)].style().bg, Some(Color::Rgb(17, 34, 51)));
        }
    }

    #[test]
    fn process_pty_bytes_returns_libghostty_query_responses_without_queuing_input() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1b[6n", &tx);

        assert_eq!(result.terminal_responses.len(), 1);
        assert!(String::from_utf8_lossy(&result.terminal_responses[0]).contains('R'));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_returns_xtgettcap_truecolor_query_responses_without_queuing_input() {
        let (tx, mut rx) = mpsc::channel(8);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);

        let result = pane.process_pty_bytes(
            pane_id,
            0,
            b"\x1bP+q5463;524742;73657472676266;73657472676262\x1b\\",
            &tx,
        );

        assert_eq!(
            result.terminal_responses,
            vec![
                expected_xtgettcap_response("5463", None),
                expected_xtgettcap_response("524742", Some(b"8")),
                expected_xtgettcap_response("73657472676266", Some(b"\\E[38:2:%p1%d:%p2%d:%p3%dm")),
                expected_xtgettcap_response("73657472676262", Some(b"\\E[48:2:%p1%d:%p2%d:%p3%dm")),
            ]
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_returns_split_xtgettcap_query_response() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1bP+q4", &tx);
        assert!(result.terminal_responses.is_empty());
        assert!(rx.try_recv().is_err());
        let result = pane.process_pty_bytes(pane_id, 0, b"D73\x1b", &tx);
        assert_eq!(
            result.terminal_responses,
            vec![expected_xtgettcap_response(
                "4D73",
                Some(b"\\E]52;%p1%s;%p2%s\\007")
            )]
        );
        assert!(rx.try_recv().is_err());
        let result = pane.process_pty_bytes(pane_id, 0, b"\\", &tx);

        assert!(result.terminal_responses.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_orders_device_attribute_reply_before_following_xtgettcap_reply() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1b[c\x1bP+q5463\x1b\\", &tx);

        assert_eq!(result.terminal_responses.len(), 2);
        assert!(String::from_utf8_lossy(&result.terminal_responses[0]).contains('c'));
        assert_eq!(
            result.terminal_responses[1],
            expected_xtgettcap_response("5463", None)
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_orders_xtgettcap_reply_before_following_device_attribute_reply() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1bP+q5463\x1b\\\x1b[c", &tx);

        assert_eq!(result.terminal_responses.len(), 2);
        assert_eq!(
            result.terminal_responses[0],
            expected_xtgettcap_response("5463", None)
        );
        assert!(String::from_utf8_lossy(&result.terminal_responses[1]).contains('c'));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_orders_xtgettcap_reply_before_following_default_color_reply() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        pane.apply_host_terminal_theme(crate::terminal_theme::TerminalTheme {
            foreground: None,
            background: Some(crate::terminal_theme::RgbColor {
                r: 0x00,
                g: 0x2b,
                b: 0x36,
            }),
            ..Default::default()
        });

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1bP+q5463\x1b\\\x1b]11;?\x07", &tx);

        assert_eq!(
            result.terminal_responses,
            vec![
                expected_xtgettcap_response("5463", None),
                Bytes::from_static(b"\x1b]11;rgb:0000/2b2b/3636\x07"),
            ]
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_recovers_xtgettcap_after_osc_bel_terminator() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1b]0;title\x07\x1bP+q5463\x1b\\", &tx);

        assert_eq!(
            result.terminal_responses,
            vec![expected_xtgettcap_response("5463", None)]
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_ignores_unknown_and_unsupported_xtgettcap_queries() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1bP+q6E6F7065;4D7\x1b\\", &tx);

        assert!(result.terminal_responses.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_returns_underline_color_xtgettcap_query_responses() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1bP+q5375;536574756C63\x1b\\", &tx);

        assert_eq!(
            result.terminal_responses,
            vec![
                expected_xtgettcap_response("5375", None),
                expected_xtgettcap_response(
                    "536574756C63",
                    Some(b"\\E[58:2::%p1%{65536}%/%d:%p1%{256}%/%{255}%&%d:%p1%{255}%&%d%;m")
                ),
            ]
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_returns_extended_underline_xtgettcap_query_response() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1bP+q536D756C78\x1b\\", &tx);

        assert_eq!(
            result.terminal_responses,
            vec![expected_xtgettcap_response(
                "536D756C78",
                Some(b"\\E[4:%p1%dm")
            )]
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn render_preserves_underline_color() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        {
            let mut core = pane.core.lock().unwrap();
            core.terminal.write(b"\x1b[4m\x1b[58:2::17:34:51mU");
        }

        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();

        let style = terminal.backend().buffer()[(0, 0)].style();
        assert!(style.add_modifier.contains(Modifier::UNDERLINED));
        assert_eq!(style.underline_color, Some(Color::Rgb(17, 34, 51)));
    }

    #[test]
    fn drawn_decorations_preserve_underline_shape_color_and_overline() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        {
            let mut core = pane.core.lock().unwrap();
            core.terminal
                .write(b"\x1b[4:3m\x1b[58:2::17:34:51m\x1b[53mU");
        }

        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();
        let decorations = pane.take_drawn_details().decorations;

        assert_eq!(decorations.len(), 1);
        let (position, decoration) = decorations[0];
        assert_eq!(position, (0, 0));
        assert_eq!(decoration.underline_style, crate::protocol::UNDERLINE_CURLY);
        assert_eq!(
            decoration.underline_color,
            crate::protocol::color_to_u32(Color::Rgb(17, 34, 51))
        );
        assert!(decoration.overline);
    }

    #[test]
    fn dirty_patch_preserves_underline_shape_color_and_overline() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();
        {
            let mut core = pane.core.lock().unwrap();
            core.terminal
                .write(b"\x1b[4:5m\x1b[58:2::17:34:51m\x1b[53mU");
        }

        match pane.collect_dirty_patch(20, 5) {
            TerminalDirtyPatchOutcome::Patch(patch) => {
                let cell = &patch.rows[0].1[0];
                assert_eq!(cell.underline_style, crate::protocol::UNDERLINE_DASHED);
                assert_eq!(
                    cell.underline_color,
                    crate::protocol::color_to_u32(Color::Rgb(17, 34, 51))
                );
                assert!(cell.overline);
            }
            other => panic!("expected dirty patch, got {other:?}"),
        }
    }

    #[test]
    fn dirty_patch_collects_full_dirty_repaint() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();
        {
            let mut core = pane.core.lock().unwrap();
            core.terminal
                .write(b"\x1b[H\x1b[2Jfull dirty repaint\r\nsecond row");
        }

        match pane.collect_dirty_patch(20, 5) {
            TerminalDirtyPatchOutcome::Patch(patch) => {
                assert_eq!(patch.rows.len(), 5);
                assert_eq!(patch.rows[0].1[0].symbol, "f");
                assert_eq!(patch.rows[1].1[0].symbol, "s");
            }
            other => panic!("expected full dirty patch, got {other:?}"),
        }
    }

    #[test]
    fn process_pty_bytes_orders_default_color_reply_before_following_device_attribute_reply() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        pane.apply_host_terminal_theme(crate::terminal_theme::TerminalTheme {
            foreground: None,
            background: Some(crate::terminal_theme::RgbColor {
                r: 0x00,
                g: 0x2b,
                b: 0x36,
            }),
            ..Default::default()
        });

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1b]11;?\x07\x1b[c", &tx);

        assert_eq!(result.terminal_responses.len(), 2);
        assert_eq!(
            result.terminal_responses[0],
            Bytes::from_static(b"\x1b]11;rgb:0000/2b2b/3636\x07")
        );
        assert!(String::from_utf8_lossy(&result.terminal_responses[1]).contains('c'));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_returns_palette_color_query_response_without_queuing_input() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        let color = current_palette_color(&pane, 0);

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1b]4;0;?\x07", &tx);

        assert_eq!(
            result.terminal_responses,
            vec![expected_osc_rgb_response("4;0", color, "\x07")]
        );
        assert!(rx.try_recv().is_err());
    }

    fn pane() -> GhosttyPaneTerminal {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        GhosttyPaneTerminal::new(terminal, tx).unwrap()
    }

    fn write(pane: &GhosttyPaneTerminal, bytes: &[u8]) -> ProcessBytesResult {
        let (tx, _rx) = mpsc::channel(4);
        pane.process_pty_bytes(PaneId::from_raw(1), 0, bytes, &tx)
    }

    #[test]
    fn bells_and_notifications_of_every_kind_become_alerts() {
        let pane = pane();
        let notification = |title: &str, body: &str| PaneAlert::Notification {
            title: title.into(),
            body: body.into(),
        };
        assert_eq!(write(&pane, b"\x07").alerts, [PaneAlert::Bell]);
        assert_eq!(
            write(
                &pane,
                b"\x1b]9;from iterm\x07\x1b]777;notify;from;urxvt\x1b\\"
            )
            .alerts,
            [
                notification("", "from iterm"),
                notification("from", "urxvt")
            ]
        );
        assert_eq!(write(&pane, b"\x1b]99;i=1:d=0;from\x1b").alerts, []);
        assert_eq!(
            write(&pane, b"\\\x1b]99;i=1:p=body;kitty\x1b\\").alerts,
            [notification("from", "kitty")]
        );
        // Bells that end a sequence are not rung.
        assert_eq!(write(&pane, b"\x1b]0;title\x07").alerts, []);
    }

    #[test]
    fn kitty_notification_support_is_reported_before_device_attributes() {
        let replies = write(&pane(), b"\x1b]99;i=x:p=?;\x1b\\\x1b[c").terminal_responses;
        assert_eq!(replies.len(), 2);
        assert_eq!(&replies[0][..], b"\x1b]99;i=x:p=?;p=title,body\x1b\\");
        assert!(replies[1].starts_with(b"\x1b[?"));
    }

    #[test]
    fn host_state_follows_what_the_program_asked_for() {
        let pane = pane();
        assert_eq!(pane.host_state(), crate::host_state::HostState::default());
        write(
            &pane,
            b"\x1b[>8u\x1b]9;4;1;30\x1b\\\x1b]12;rgb:01/02/03\x1b\\",
        );
        let state = pane.host_state();
        assert!(state.all_keys);
        assert_eq!(state.progress.unwrap().percent, Some(30));
        assert_eq!(state.cursor_color, Some([1, 2, 3]));
        write(&pane, b"\x1b[<u\x1b]9;4;0\x1b\\\x1b]112\x1b\\");
        assert_eq!(pane.host_state(), crate::host_state::HostState::default());
    }

    #[test]
    fn color_queries_are_answered_with_the_host_colors() {
        use crate::terminal_theme::{DefaultColorKind, RgbColor, TerminalTheme};

        let pane = pane();
        let color = |value| RgbColor {
            r: value,
            g: value,
            b: value,
        };
        let query = b"\x1b]12;?\x07\x1b]4;3;?\x07\x1b[?996n";
        assert_eq!(pane.color_scheme_report(), None);
        let builtin = write(&pane, query).terminal_responses;
        assert_eq!(builtin.len(), 1, "{builtin:?}");

        let theme = TerminalTheme::default()
            .with_color(DefaultColorKind::Background, color(0xf0))
            .with_color(DefaultColorKind::Cursor, color(0x11))
            .with_color(DefaultColorKind::Palette(3), color(0x22));
        pane.apply_host_terminal_theme(theme);
        assert_eq!(
            write(&pane, query).terminal_responses.concat(),
            b"\x1b]12;rgb:1111/1111/1111\x07\x1b]4;3;rgb:2222/2222/2222\x07\x1b[?997;2n"
        );
        assert_eq!(pane.host_state().cursor_color, None);

        // Only programs that asked are told.
        assert_eq!(pane.color_scheme_report(), None);
        write(&pane, b"\x1b[?2031h");
        assert_eq!(pane.color_scheme_report(), Some(&b"\x1b[?997;2n"[..]));

        // An unrelated change keeps what the program set.
        write(&pane, b"\x1b]11;rgb:01/01/01\x07\x1b]4;3;rgb:33/33/33\x07");
        pane.apply_host_terminal_theme(theme.with_color(DefaultColorKind::Palette(3), color(0x44)));
        assert_eq!(
            write(&pane, b"\x1b]11;?\x07\x1b]4;3;?\x07")
                .terminal_responses
                .concat(),
            b"\x1b]11;rgb:0101/0101/0101\x07\x1b]4;3;rgb:3333/3333/3333\x07"
        );
    }

    #[test]
    fn cursor_shape_is_the_host_default_until_the_program_picks_one() {
        let pane = pane();
        let shape = |bytes: &[u8]| {
            write(&pane, bytes);
            pane.cursor_state().unwrap().shape
        };
        assert_eq!(shape(b"$ "), 0);
        assert_eq!(shape(b"\x1b[2 q"), 2);
        assert_eq!(shape(b"\x1b[5 q"), 5);
        assert_eq!(shape(b"\x1b[0 q"), 0);
        assert_eq!(shape(b"\x1b[1 q"), 1);
        assert_eq!(shape(b"\x1bc"), 0);
    }

    #[test]
    fn process_pty_bytes_returns_split_palette_color_query_response() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        let color = current_palette_color(&pane, 255);

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1b]4;25", &tx);
        assert!(result.terminal_responses.is_empty());
        assert!(rx.try_recv().is_err());
        let result = pane.process_pty_bytes(pane_id, 0, b"5;?\x1b", &tx);
        assert_eq!(
            result.terminal_responses,
            vec![expected_osc_rgb_response("4;255", color, "\x1b\\")]
        );
        assert!(rx.try_recv().is_err());
        let result = pane.process_pty_bytes(pane_id, 0, b"\\", &tx);

        assert!(result.terminal_responses.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_ignores_malformed_palette_color_queries() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);

        let result = pane.process_pty_bytes(
            pane_id,
            0,
            b"\x1b]4;;?\x07\x1b]4;-1;?\x07\x1b]4;256;?\x07\x1b]4;0;rgb:1111/2222/3333\x07",
            &tx,
        );

        assert!(result.terminal_responses.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_answers_every_color_in_one_palette_query() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let expected = [0, 1]
            .map(|index| {
                let color = current_palette_color(&pane, index);
                expected_osc_rgb_response(&format!("4;{index}"), color, "\x07")
            })
            .concat();

        let result = pane.process_pty_bytes(PaneId::from_raw(1), 0, b"\x1b]4;0;?;1;?\x07", &tx);

        assert_eq!(result.terminal_responses.concat(), expected);
    }

    #[test]
    fn process_pty_bytes_forwards_clipboard_writes_up_to_the_limit() {
        use base64::Engine;

        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let largest = vec![b'a'; CLIPBOARD_WRITE_MAX_BYTES];
        let too_large = vec![b'b'; CLIPBOARD_WRITE_MAX_BYTES + 1];
        let input = [&too_large, &largest]
            .map(|text| {
                let encoded = base64::engine::general_purpose::STANDARD.encode(text);
                format!("\x1b]52;c;{encoded}\x07")
            })
            .concat();

        let result = pane.process_pty_bytes(PaneId::from_raw(1), 0, input.as_bytes(), &tx);

        assert_eq!(result.clipboard_writes, vec![largest]);
        let result = pane.process_pty_bytes(PaneId::from_raw(1), 0, b"next", &tx);
        assert!(result.clipboard_writes.is_empty());
    }

    #[test]
    fn input_state_reports_modify_other_keys_only_when_enabled() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let modify_other_keys_after = |bytes: &[u8]| {
            pane.process_pty_bytes(PaneId::from_raw(1), 0, bytes, &tx);
            pane.input_state().unwrap().modify_other_keys
        };

        assert!(!modify_other_keys_after(b"text on screen"));
        assert!(modify_other_keys_after(b"\x1b[>4;2m"));
        assert!(!modify_other_keys_after(b"\x1b[>4;0m"));
    }

    #[test]
    fn process_pty_bytes_orders_palette_reply_before_following_terminal_replies() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        let color = current_palette_color(&pane, 0);
        pane.apply_host_terminal_theme(crate::terminal_theme::TerminalTheme {
            foreground: None,
            background: Some(crate::terminal_theme::RgbColor {
                r: 0x00,
                g: 0x2b,
                b: 0x36,
            }),
            ..Default::default()
        });

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1b]4;0;?\x07\x1b]11;?\x07\x1b[c", &tx);

        assert_eq!(result.terminal_responses.len(), 3);
        assert_eq!(
            result.terminal_responses[0],
            expected_osc_rgb_response("4;0", color, "\x07")
        );
        assert_eq!(
            result.terminal_responses[1],
            Bytes::from_static(b"\x1b]11;rgb:0000/2b2b/3636\x07")
        );
        assert!(String::from_utf8_lossy(&result.terminal_responses[2]).contains('c'));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_returns_default_color_query_responses_without_queuing_input() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        pane.apply_host_terminal_theme(crate::terminal_theme::TerminalTheme {
            foreground: None,
            background: Some(crate::terminal_theme::RgbColor {
                r: 0x00,
                g: 0x2b,
                b: 0x36,
            }),
            ..Default::default()
        });

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1b]11;?\x07", &tx);

        assert_eq!(
            result.terminal_responses,
            vec![Bytes::from_static(b"\x1b]11;rgb:0000/2b2b/3636\x07")]
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_returns_default_color_query_responses_in_order() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        pane.apply_host_terminal_theme(crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 0x65,
                g: 0x7b,
                b: 0x83,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 0xfd,
                g: 0xf6,
                b: 0xe3,
            }),
            ..Default::default()
        });

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1b]10;?\x07\x1b]11;?\x07", &tx);

        assert_eq!(
            result.terminal_responses,
            vec![
                Bytes::from_static(b"\x1b]10;rgb:6565/7b7b/8383\x07"),
                Bytes::from_static(b"\x1b]11;rgb:fdfd/f6f6/e3e3\x07"),
            ]
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_returns_split_default_color_query_response() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        pane.apply_host_terminal_theme(crate::terminal_theme::TerminalTheme {
            foreground: None,
            background: Some(crate::terminal_theme::RgbColor {
                r: 0xfd,
                g: 0xf6,
                b: 0xe3,
            }),
            ..Default::default()
        });

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1b]11", &tx);
        assert!(result.terminal_responses.is_empty());
        assert!(rx.try_recv().is_err());
        let result = pane.process_pty_bytes(pane_id, 0, b";?\x1b", &tx);
        assert_eq!(
            result.terminal_responses,
            vec![Bytes::from_static(b"\x1b]11;rgb:fdfd/f6f6/e3e3\x1b\\")]
        );
        assert!(rx.try_recv().is_err());
        let result = pane.process_pty_bytes(pane_id, 0, b"\\", &tx);

        assert!(result.terminal_responses.is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn process_pty_bytes_tracks_default_color_set_and_reset_before_replying() {
        let (tx, mut rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let pane_id = PaneId::from_raw(1);
        pane.apply_host_terminal_theme(crate::terminal_theme::TerminalTheme {
            foreground: None,
            background: Some(crate::terminal_theme::RgbColor {
                r: 0xfd,
                g: 0xf6,
                b: 0xe3,
            }),
            ..Default::default()
        });

        let result =
            pane.process_pty_bytes(pane_id, 0, b"\x1b]11;rgb:11/22/33\x07\x1b]11;?\x07", &tx);
        assert_eq!(
            result.terminal_responses,
            vec![Bytes::from_static(b"\x1b]11;rgb:1111/2222/3333\x07")]
        );
        assert!(rx.try_recv().is_err());

        let result = pane.process_pty_bytes(pane_id, 0, b"\x1b]111\x07\x1b]11;?\x07", &tx);
        assert_eq!(
            result.terminal_responses,
            vec![Bytes::from_static(b"\x1b]11;rgb:fdfd/f6f6/e3e3\x07")]
        );
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn render_leaves_host_default_background_transparent() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        let host_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 0xaa,
                g: 0xbb,
                b: 0xcc,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 0x11,
                g: 0x22,
                b: 0x33,
            }),
            ..Default::default()
        };
        pane.apply_host_terminal_theme(host_theme);
        {
            let mut core = pane.core.lock().unwrap();
            core.terminal.write(b"hi");
        }

        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();

        let buffer = terminal.backend().buffer();
        assert_eq!(buffer[(0, 0)].symbol(), "h");
        assert_eq!(buffer[(0, 0)].style().fg, Some(Color::Reset));
        assert_eq!(buffer[(0, 0)].style().bg, Some(Color::Reset));
        assert_eq!(buffer[(2, 0)].symbol(), " ");
        assert_eq!(buffer[(2, 0)].style().fg, Some(Color::Reset));
        assert_eq!(buffer[(2, 0)].style().bg, Some(Color::Reset));
    }

    #[test]
    fn render_keeps_explicit_default_foreground_when_it_differs_from_host() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        let host_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 0xaa,
                g: 0xbb,
                b: 0xcc,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 0x11,
                g: 0x22,
                b: 0x33,
            }),
            ..Default::default()
        };
        pane.apply_host_terminal_theme(host_theme);
        {
            let mut core = pane.core.lock().unwrap();
            core.terminal.write(b"\x1b]10;rgb:44/55/66\x1b\\hi");
        }

        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let expected_fg = Some(Color::Rgb(0x44, 0x55, 0x66));
        assert_eq!(buffer[(0, 0)].symbol(), "h");
        assert_eq!(buffer[(0, 0)].style().fg, expected_fg);
        assert_eq!(buffer[(2, 0)].symbol(), " ");
        assert_eq!(buffer[(2, 0)].style().fg, expected_fg);
    }

    #[test]
    fn render_keeps_explicit_default_background_when_it_differs_from_host() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        let host_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 0xaa,
                g: 0xbb,
                b: 0xcc,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 0x11,
                g: 0x22,
                b: 0x33,
            }),
            ..Default::default()
        };
        pane.apply_host_terminal_theme(host_theme);
        {
            let mut core = pane.core.lock().unwrap();
            core.terminal.write(b"\x1b]11;rgb:44/55/66\x1b\\hi");
        }

        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let expected_bg = Some(Color::Rgb(0x44, 0x55, 0x66));
        assert_eq!(buffer[(0, 0)].symbol(), "h");
        assert_eq!(buffer[(0, 0)].style().bg, expected_bg);
        assert_eq!(buffer[(2, 0)].symbol(), " ");
        assert_eq!(buffer[(2, 0)].style().bg, expected_bg);
    }

    #[test]
    fn render_inverse_text_swaps_fg_and_resolved_bg_when_bg_is_transparent() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(20, 5, 0).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        let host_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 0xaa,
                g: 0xbb,
                b: 0xcc,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 0x11,
                g: 0x22,
                b: 0x33,
            }),
            ..Default::default()
        };
        pane.apply_host_terminal_theme(host_theme);
        {
            let mut core = pane.core.lock().unwrap();
            // SGR 7 enables inverse/reverse video
            core.terminal.write(b"\x1b[7mhi\x1b[27m");
        }

        let backend = ratatui::backend::TestBackend::new(20, 5);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| pane.render(frame, Rect::new(0, 0, 20, 5), false))
            .unwrap();

        let buffer = terminal.backend().buffer();
        let cell = &buffer[(0, 0)];
        assert_eq!(cell.symbol(), "h");
        // After inverse: fg should be the resolved bg, bg should be the original fg.
        // fg must NOT be Color::Reset (which would be the same hue as bg).
        assert_eq!(cell.style().fg, Some(Color::Rgb(0x11, 0x22, 0x33)));
        assert_eq!(cell.style().bg, Some(Color::Rgb(0xaa, 0xbb, 0xcc)));
    }

    #[test]
    fn trim_trailing_blank_rows_drops_empty_viewport_tail() {
        let mut rows = vec!["hello".to_string(), "".to_string(), "   ".to_string()];
        trim_trailing_blank_rows(&mut rows);
        assert_eq!(rows, vec!["hello".to_string()]);
    }

    async fn wait_for_idle_compression(
        pane: &PaneTerminal,
        reached: impl Fn(&crate::ghostty::MemoryUsage) -> bool,
    ) -> crate::ghostty::MemoryUsage {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            let usage = {
                let core = pane.ghostty.core.lock().unwrap();
                core.terminal.memory_usage().unwrap()
            };
            if reached(&usage) {
                return usage;
            }
            assert!(Instant::now() < deadline, "not compressed: {usage:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    #[tokio::test]
    async fn quiet_pane_compresses_scrollback_again_after_new_output() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 4_000_000).unwrap();
        let pane = Arc::new(PaneTerminal::new(
            GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap(),
        ));
        pane.start_idle_compression();
        let output = format!("{}\r\n", "text ".repeat(12)).repeat(4_000);

        pane.process_pty_bytes(PaneId::from_raw(1), 0, output.as_bytes(), &tx);
        let filled = {
            let core = pane.ghostty.core.lock().unwrap();
            core.terminal.memory_usage().unwrap()
        };
        assert_eq!(filled.compressed_pages, 0);
        let first = wait_for_idle_compression(&pane, |usage| {
            usage.compressed_pages > 0
                && usage.resident_bytes + usage.compressed_bytes < filled.resident_bytes / 2
        })
        .await;

        pane.process_pty_bytes(PaneId::from_raw(1), 0, output.as_bytes(), &tx);
        wait_for_idle_compression(&pane, |usage| {
            usage.compressed_pages > first.compressed_pages
        })
        .await;
    }

    #[tokio::test]
    async fn idle_compression_does_not_keep_a_closed_pane_alive() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 4_000_000).unwrap();
        let pane = Arc::new(PaneTerminal::new(
            GhosttyPaneTerminal::new(terminal, tx).unwrap(),
        ));
        pane.start_idle_compression();
        let weak = Arc::downgrade(&pane);
        drop(pane);
        assert!(weak.upgrade().is_none());
    }

    #[test]
    fn compression_waits_while_the_terminal_is_in_use_or_changing() {
        let (tx, _rx) = mpsc::channel(4);
        let terminal = crate::ghostty::Terminal::new(80, 24, 4_000_000).unwrap();
        let pane = GhosttyPaneTerminal::new(terminal, tx.clone()).unwrap();
        let output = "text\r\n".repeat(4_000);
        let mut activity = None;

        pane.process_pty_bytes(PaneId::from_raw(1), 0, output.as_bytes(), &tx);
        assert_eq!(pane.compress_slice(&mut activity), CompressionSlice::Busy);
        {
            let _core = pane.core.lock().unwrap();
            assert_eq!(pane.compress_slice(&mut activity), CompressionSlice::Busy);
        }
        assert_ne!(pane.compress_slice(&mut activity), CompressionSlice::Busy);
        pane.process_pty_bytes(PaneId::from_raw(1), 0, output.as_bytes(), &tx);
        assert_eq!(pane.compress_slice(&mut activity), CompressionSlice::Busy);
    }

    #[test]
    fn plain_text_reads_skip_wide_character_spacer_cells() {
        let (tx, _rx) = mpsc::channel(1);
        let mut terminal = crate::ghostty::Terminal::new(40, 3, 0).unwrap();
        terminal.write("日本語テスト ABC 123\r\n".as_bytes());
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        assert_eq!(pane.visible_text(), "日本語テスト ABC 123\n");
        assert_eq!(pane.recent_text(3), "日本語テスト ABC 123\n");
    }

    #[test]
    fn recent_text_keeps_blank_rows_and_combining_marks() {
        let (tx, _rx) = mpsc::channel(1);
        let mut terminal = crate::ghostty::Terminal::new(20, 8, 0).unwrap();
        terminal.write("\r\n  e\u{301}x  \r\n\r\na\u{10eeee}\u{0305}\u{030d}b\r\n".as_bytes());
        let pane = GhosttyPaneTerminal::new(terminal, tx).unwrap();
        assert_eq!(pane.recent_text(8), "\n  e\u{301}x\n\na b\n");
        assert_eq!(pane.recent_text(7), "  e\u{301}x\n\na b\n");
        assert_eq!(pane.recent_text(1), "");
    }
}
