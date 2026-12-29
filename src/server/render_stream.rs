//! Virtual rendering helpers for headless client frame streaming.

use std::sync::Arc;
use std::time::Instant;

use ratatui::backend::{Backend, ClearType, TestBackend, WindowSize};
use ratatui::layout::{Position, Rect, Size};
use tracing::warn;

use crate::app::state::AppState;
use crate::app::Mode;
use crate::protocol::render_ansi::BlitEncoder;
use crate::protocol::{
    CursorState, FrameData, FrameUpdate, RenderEncoding, ServerMessage, TerminalFrame,
    MAX_FRAME_GRAPHICS_BYTES, MAX_GRAPHICS_FRAME_SIZE,
};
use crate::server::client_outbox::{frame_server_message_with_max, RenderJob};
use crate::server::render_snapshot::fit_frame_to_client_size;
use crate::terminal::TerminalRuntimeRegistry;

/// What one client currently shows, in the negotiated render encoding.
pub(crate) struct ClientRenderState {
    seq: u64,
    baseline: Baseline,
    /// Whether the client may still show Kitty images.
    images_shown: bool,
    #[cfg(test)]
    injected_panics: usize,
}

enum Baseline {
    /// Semantic clients receive the rows that changed since this frame.
    Semantic(Option<Arc<FrameData>>),
    /// Terminal-ANSI clients receive terminal diffs.
    TerminalAnsi(BlitEncoder),
}

impl ClientRenderState {
    pub(crate) fn new(render_encoding: RenderEncoding) -> Self {
        Self {
            seq: 0,
            images_shown: false,
            #[cfg(test)]
            injected_panics: 0,
            baseline: match render_encoding {
                RenderEncoding::SemanticFrame => Baseline::Semantic(None),
                RenderEncoding::TerminalAnsi => Baseline::TerminalAnsi(BlitEncoder::new()),
            },
        }
    }

    /// Forgets what the client shows, so the next frame is sent in full.
    pub(crate) fn reset_baseline(&mut self) {
        match &mut self.baseline {
            Baseline::Semantic(last_frame) => *last_frame = None,
            Baseline::TerminalAnsi(encoder) => *encoder = BlitEncoder::new(),
        }
    }

    /// Encodes the transition from the previously encoded frame to `job`.
    /// Returns `None` when the client already shows it.
    ///
    /// The caller must deliver the bytes: the next call builds on them.
    pub(crate) fn encode(&mut self, job: &RenderJob) -> Option<Vec<u8>> {
        let started = Instant::now();
        let RenderJob {
            ref frame,
            ref graphics,
            images_shown,
            graphics_base: _,
            target_size: (cols, rows),
            mut debug_timing,
        } = *job;
        let frame = fit_frame_to_client_size(frame, cols, rows);
        let seq = self.seq + 1;
        let allow_scroll =
            !std::mem::replace(&mut self.images_shown, images_shown) && !images_shown;
        let graphics = graphics.encode();
        crate::render_prof::counter("prepare_frame.graphics.bytes", graphics.len() as u64);
        let (graphics, mut more_graphics) = split_graphics(&graphics);

        let mut set_prepare_time = || {
            if let Some(timing) = &mut debug_timing {
                timing.server_prepare_us =
                    Some(started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64);
            }
            debug_timing
        };
        let message = match &mut self.baseline {
            Baseline::Semantic(last_frame) => {
                if graphics.is_empty() && last_frame.as_ref() == Some(&frame) {
                    crate::render_prof::event("prepare_frame.semantic.skip_current");
                    return None;
                }
                crate::render_prof::event("prepare_frame.semantic.changed");
                let base = last_frame.as_deref().map(|frame| (self.seq, frame));
                let mut update = FrameUpdate::new(seq, base, &frame);
                update.graphics = graphics.to_vec();
                update.images_shown = images_shown;
                update.debug_timing = set_prepare_time();
                *last_frame = Some(frame);
                ServerMessage::Frame(update)
            }
            Baseline::TerminalAnsi(encoder) => {
                if graphics.is_empty() && encoder.is_current(&frame) {
                    crate::render_prof::event("prepare_frame.ansi.skip_current");
                    return None;
                }
                let (width, height) = (frame.width, frame.height);
                let mut encoded = encoder.encode(frame, allow_scroll);
                crate::render_prof::event("prepare_frame.ansi.changed");
                crate::render_prof::counter("prepare_frame.ansi.bytes", encoded.bytes.len() as u64);
                if encoded.full {
                    crate::render_prof::event("prepare_frame.ansi.full");
                } else {
                    crate::render_prof::event("prepare_frame.ansi.partial");
                }
                insert_graphics_before_sync_end(&mut encoded.bytes, graphics);
                ServerMessage::Terminal(TerminalFrame {
                    seq,
                    width,
                    height,
                    full: encoded.full,
                    bytes: encoded.bytes,
                    debug_timing: set_prepare_time(),
                })
            }
        };
        #[cfg(test)]
        if self.injected_panics > 0 {
            self.injected_panics -= 1;
            panic!("injected encode panic");
        }
        self.seq = seq;
        let mut framed = self.frame_message(&message)?;
        while !more_graphics.is_empty() {
            let (part, rest) = split_graphics(more_graphics);
            let bytes = part.to_vec();
            framed.extend(self.frame_message(&ServerMessage::Graphics { bytes })?);
            more_graphics = rest;
        }
        Some(framed)
    }

    fn frame_message(&mut self, message: &ServerMessage) -> Option<Vec<u8>> {
        match frame_server_message_with_max(message, MAX_GRAPHICS_FRAME_SIZE) {
            Ok(framed) => Some(framed),
            Err(err) => {
                warn!(err = %err, "failed to serialize frame for client");
                self.reset_baseline();
                None
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn inject_panics(&mut self, count: usize) {
        self.injected_panics = count;
    }

    #[cfg(test)]
    pub(crate) fn terminal_seq(&self) -> Option<u64> {
        matches!(self.baseline, Baseline::TerminalAnsi(_)).then_some(self.seq)
    }
}

const SYNC_OUTPUT_END: &[u8] = b"\x1b[?2026l";
const GRAPHICS_COMMAND_END: &[u8] = b"\x1b\\";

/// Splits off as many whole commands as one message can carry.
fn split_graphics(graphics: &[u8]) -> (&[u8], &[u8]) {
    if graphics.len() <= MAX_FRAME_GRAPHICS_BYTES {
        return (graphics, &[]);
    }
    let end = rfind_subslice(&graphics[..MAX_FRAME_GRAPHICS_BYTES], GRAPHICS_COMMAND_END)
        .map_or(MAX_FRAME_GRAPHICS_BYTES, |start| {
            start + GRAPHICS_COMMAND_END.len()
        });
    graphics.split_at(end)
}

fn insert_graphics_before_sync_end(encoded: &mut Vec<u8>, graphics: &[u8]) {
    if graphics.is_empty() {
        return;
    }

    if let Some(sync_end) = rfind_subslice(encoded, SYNC_OUTPUT_END) {
        encoded.splice(sync_end..sync_end, graphics.iter().copied());
    } else {
        encoded.extend_from_slice(graphics);
    }
}

fn rfind_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }

    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}

struct CursorTrackingBackend {
    inner: TestBackend,
    rendered_cursor: Option<Position>,
}

impl CursorTrackingBackend {
    fn new(width: u16, height: u16) -> Self {
        Self {
            inner: TestBackend::new(width, height),
            rendered_cursor: None,
        }
    }

    fn rendered_cursor(&self) -> Option<CursorState> {
        self.rendered_cursor.map(|pos| CursorState {
            x: pos.x,
            y: pos.y,
            visible: true,
            shape: 0,
        })
    }
}

impl Backend for CursorTrackingBackend {
    type Error = std::convert::Infallible;

    fn draw<'a, I>(&mut self, content: I) -> Result<(), Self::Error>
    where
        I: Iterator<Item = (u16, u16, &'a ratatui::buffer::Cell)>,
    {
        self.inner.draw(content)
    }

    fn append_lines(&mut self, n: u16) -> Result<(), Self::Error> {
        self.inner.append_lines(n)
    }

    fn hide_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.hide_cursor()?;
        self.rendered_cursor = None;
        Ok(())
    }

    fn show_cursor(&mut self) -> Result<(), Self::Error> {
        self.inner.show_cursor()
    }

    fn get_cursor_position(&mut self) -> Result<Position, Self::Error> {
        self.inner.get_cursor_position()
    }

    fn set_cursor_position<P: Into<Position>>(&mut self, position: P) -> Result<(), Self::Error> {
        let position = position.into();
        self.inner.set_cursor_position(position)?;
        self.rendered_cursor = Some(position);
        Ok(())
    }

    fn clear(&mut self) -> Result<(), Self::Error> {
        self.inner.clear()
    }

    fn clear_region(&mut self, clear_type: ClearType) -> Result<(), Self::Error> {
        self.inner.clear_region(clear_type)
    }

    fn size(&self) -> Result<Size, Self::Error> {
        self.inner.size()
    }

    fn window_size(&mut self) -> Result<WindowSize, Self::Error> {
        self.inner.window_size()
    }

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.inner.flush()
    }
}

/// Renders the AppState to an in-memory ratatui Buffer.
///
/// This produces the same output as the monolithic binary's terminal draw,
/// but writes to a `Buffer` instead of stdout. Cursor visibility is captured
/// from explicit frame cursor intent rather than incidental backend state.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn render_virtual(
    app_state: &mut AppState,
    area: Rect,
    resize_panes: bool,
) -> (ratatui::buffer::Buffer, Option<CursorState>) {
    let terminal_runtimes = TerminalRuntimeRegistry::new();
    render_virtual_with_runtime_registry(
        app_state,
        &terminal_runtimes,
        area,
        resize_panes,
        crate::kitty_graphics::HostCellSize::default(),
    )
}

pub(crate) fn render_virtual_with_runtime_registry(
    app_state: &mut AppState,
    terminal_runtimes: &TerminalRuntimeRegistry,
    area: Rect,
    resize_panes: bool,
    cell_size: crate::kitty_graphics::HostCellSize,
) -> (ratatui::buffer::Buffer, Option<CursorState>) {
    let compute_view_started = crate::render_prof::timer();
    if resize_panes {
        crate::ui::compute_view_with_cell_size(app_state, terminal_runtimes, area, cell_size);
    } else {
        crate::ui::compute_view_without_resizing_panes(app_state, terminal_runtimes, area);
    }
    crate::render_prof::duration_since("render_virtual.compute_view", compute_view_started);

    let terminal_new_started = crate::render_prof::timer();
    let backend = CursorTrackingBackend::new(area.width, area.height);
    let mut terminal = ratatui::Terminal::new(backend).expect("TestBackend::new should never fail");
    crate::render_prof::duration_since("render_virtual.terminal_new", terminal_new_started);

    let draw_started = crate::render_prof::timer();
    let drawn = terminal
        .draw(|frame| {
            crate::ui::render_with_runtime_registry(app_state, terminal_runtimes, frame);
        })
        .expect("render to TestBackend should never fail");
    crate::render_prof::duration_since("render_virtual.draw", draw_started);

    let buffer_clone_started = crate::render_prof::timer();
    // Not the backend's buffer: Ratatui leaves out what follows a glyph that it
    // takes for wider than its pane does.
    let buffer = drawn.buffer.clone();
    crate::render_prof::duration_since("render_virtual.buffer_clone", buffer_clone_started);
    let cursor_started = crate::render_prof::timer();
    let cursor = focused_terminal_cursor(app_state, terminal_runtimes)
        .or_else(|| terminal.backend().rendered_cursor());
    crate::render_prof::duration_since("render_virtual.cursor", cursor_started);

    (buffer, cursor)
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct BenchRenderBreakdown {
    pub compute_view_us: u64,
    pub terminal_new_us: u64,
    pub draw_us: u64,
    pub buffer_clone_us: u64,
    pub cursor_us: u64,
}

#[cfg(test)]
fn bench_duration_us(duration: std::time::Duration) -> u64 {
    duration.as_micros().min(u128::from(u64::MAX)) as u64
}

#[cfg(test)]
pub(crate) fn render_virtual_with_runtime_registry_bench_breakdown(
    app_state: &mut AppState,
    terminal_runtimes: &TerminalRuntimeRegistry,
    area: Rect,
    resize_panes: bool,
    cell_size: crate::kitty_graphics::HostCellSize,
) -> (
    ratatui::buffer::Buffer,
    Option<CursorState>,
    BenchRenderBreakdown,
) {
    let compute_view_started = std::time::Instant::now();
    if resize_panes {
        crate::ui::compute_view_with_cell_size(app_state, terminal_runtimes, area, cell_size);
    } else {
        crate::ui::compute_view_without_resizing_panes(app_state, terminal_runtimes, area);
    }
    let compute_view_us = bench_duration_us(compute_view_started.elapsed());

    let terminal_new_started = std::time::Instant::now();
    let backend = CursorTrackingBackend::new(area.width, area.height);
    let mut terminal = ratatui::Terminal::new(backend).expect("TestBackend::new should never fail");
    let terminal_new_us = bench_duration_us(terminal_new_started.elapsed());

    let draw_started = std::time::Instant::now();
    let drawn = terminal
        .draw(|frame| {
            crate::ui::render_with_runtime_registry(app_state, terminal_runtimes, frame);
        })
        .expect("render to TestBackend should never fail");
    let draw_us = bench_duration_us(draw_started.elapsed());

    let buffer_clone_started = std::time::Instant::now();
    let buffer = drawn.buffer.clone();
    let buffer_clone_us = bench_duration_us(buffer_clone_started.elapsed());

    let cursor_started = std::time::Instant::now();
    let cursor = focused_terminal_cursor(app_state, terminal_runtimes)
        .or_else(|| terminal.backend().rendered_cursor());
    let cursor_us = bench_duration_us(cursor_started.elapsed());

    (
        buffer,
        cursor,
        BenchRenderBreakdown {
            compute_view_us,
            terminal_new_us,
            draw_us,
            buffer_clone_us,
            cursor_us,
        },
    )
}

/// Renders one server-owned terminal directly for `terminal attach` clients.
pub(crate) fn render_terminal_virtual(
    runtime: &crate::terminal::TerminalRuntime,
    area: Rect,
) -> (ratatui::buffer::Buffer, Option<CursorState>) {
    let backend = CursorTrackingBackend::new(area.width, area.height);
    let mut terminal = ratatui::Terminal::new(backend).expect("TestBackend::new should never fail");

    let buffer = terminal
        .draw(|frame| {
            runtime.render(frame, area, true);
        })
        .expect("render to TestBackend should never fail")
        .buffer
        .clone();
    let cursor = runtime
        .cursor_state(area, true)
        .map(|cursor| CursorState {
            x: cursor.x,
            y: cursor.y,
            visible: cursor.visible && !crate::ui::pane_is_scrolled_back(runtime),
            shape: cursor.shape,
        })
        .or_else(|| terminal.backend().rendered_cursor());

    (buffer, cursor)
}

/// Collects what the render of the visible panes left out of its buffer.
pub(crate) fn take_drawn_details(
    app_state: &AppState,
    terminal_runtimes: &TerminalRuntimeRegistry,
) -> crate::pane::DrawnDetails {
    let mut details = crate::pane::DrawnDetails::default();
    let Some(ws_idx) = app_state.session_index() else {
        return details;
    };
    for info in &app_state.view.pane_infos {
        if let Some(runtime) =
            app_state.runtime_for_pane_in_session_at(terminal_runtimes, ws_idx, info.id)
        {
            details.append(runtime.take_drawn_details());
        }
    }
    details
}

pub(crate) fn focused_terminal_cursor(
    app_state: &AppState,
    terminal_runtimes: &TerminalRuntimeRegistry,
) -> Option<CursorState> {
    if app_state.mode != Mode::Terminal {
        return None;
    }

    let ws_idx = app_state.session_index()?;
    let info = app_state
        .view
        .pane_infos
        .iter()
        .find(|info| info.is_focused)?;
    let rt = app_state.runtime_for_pane_in_session_at(terminal_runtimes, ws_idx, info.id)?;
    let scrolled_back = crate::ui::pane_is_scrolled_back(rt);

    let reveal = app_state.reveal_hidden_cursor_for_cjk_ime;

    if let Some(cursor) = rt.cursor_state(info.inner_rect, true) {
        // When the reveal applies, expose the cursor anchor regardless of the
        // pane's `?25l` request so macOS IMEs keep tracking the candidate
        // window when TUIs paint their own cursor. Scrollback suppression
        // still applies.
        let visible = if reveal {
            !scrolled_back
        } else {
            cursor.visible && !scrolled_back
        };
        Some(CursorState {
            x: cursor.x,
            y: cursor.y,
            visible,
            shape: if reveal && visible {
                app_state.cjk_ime_cursor_shape
            } else {
                cursor.shape
            },
        })
    } else if reveal && !scrolled_back {
        // cursor_state() returned None — the viewport has no cursor position
        // (can happen with complex TUIs). Fall back to the pane's top-left so
        // the outer terminal still exposes a cursor anchor for IME tracking.
        Some(CursorState {
            x: info.inner_rect.x,
            y: info.inner_rect.y,
            visible: true,
            shape: app_state.cjk_ime_cursor_shape,
        })
    } else {
        None
    }
}
