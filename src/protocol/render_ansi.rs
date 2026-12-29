//! Frame blitting: turns frames into terminal escape sequences.
//!
//! - The first frame, and any frame with another size, clears the screen and
//!   draws every visible cell. Later frames draw only what changed.
//! - Rows that moved vertically are moved by the terminal instead of redrawn.
//! - Each frame is wrapped in synchronized output, and the cursor is hidden
//!   while cells are painted, so terminals do not show intermediate states.
//! - After ending synchronized output, the final cursor anchor is repeated so
//!   external IMEs can place candidate windows at the real input position.
//!
//! The encoder relies on the terminal only where terminals agree. It assumes
//! the cursor column after printable ASCII, and addresses the column again after
//! anything whose width terminals may disagree about. It erases only with the
//! default background, because not every terminal erases with the current one.

mod style;

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::sync::Arc;

use unicode_width::UnicodeWidthStr;

use self::style::Style;
use crate::protocol::{CellData, FrameData, FrameRow};

/// Bytes produced by a [`BlitEncoder`] for one terminal frame.
pub(crate) struct EncodedBlit {
    /// Terminal escape bytes ready to write to the host terminal.
    pub(crate) bytes: Vec<u8>,
    /// Whether this frame was encoded as a full redraw.
    pub(crate) full: bool,
}

/// Stateful encoder that diffs semantic frames into terminal ANSI bytes.
#[derive(Default)]
pub(crate) struct BlitEncoder {
    last_frame: Option<Arc<FrameData>>,
    last_visible_cursor: Option<(u16, u16)>,
    last_cursor_shape: u8,
}

impl BlitEncoder {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Encodes the transition from the previously encoded frame to `frame`.
    ///
    /// `allow_scroll` must be false while the terminal shows anything the frames
    /// do not describe, such as images, because scrolling would move it.
    pub(crate) fn encode(&mut self, frame: Arc<FrameData>, allow_scroll: bool) -> EncodedBlit {
        let started = crate::render_prof::timer();
        let previous = self
            .last_frame
            .take()
            .filter(|last| (last.width, last.height) == (frame.width, frame.height));
        let full = previous.is_none();
        let links = sanitized_hyperlinks(&frame);
        let previous_links = previous.as_deref().map(sanitized_hyperlinks);
        let mut painter = Painter {
            out: Vec::new(),
            frame: &frame,
            links: &links,
            previous_links: previous_links.as_deref().unwrap_or_default(),
            same_links: previous_links.as_ref() == Some(&links),
            column: None,
            row: None,
            style: Style::default(),
            link: None,
            widths: Vec::new(),
            shown_widths: Vec::new(),
            dirty: Vec::new(),
        };
        painter
            .out
            .extend_from_slice(b"\x1b[?2026h\x1b[?25l\x1b]8;;\x1b\\");
        if full {
            painter.out.extend_from_slice(b"\x1b[r\x1b[m\x1b[2J");
        }
        painter.paint(previous.as_deref(), allow_scroll);
        let mut bytes = painter.out;

        // Position the cursor while it is still hidden, then restore visibility.
        // Showing before moving makes slow terminals and IMEs briefly observe the
        // cursor at the last painted cell, which can be an animated sidebar/status
        // cell rather than the focused pane's input position. When the focused pane
        // hides its cursor, still park the host cursor intentionally so IMEs do not
        // anchor to whichever cell happened to be painted last.
        let host_cursor = resolve_host_cursor_state(&frame, &mut self.last_visible_cursor);
        write_host_cursor_state(&mut bytes, host_cursor, &mut self.last_cursor_shape);
        bytes.extend_from_slice(b"\x1b[?2026l");

        // Some native IMEs track candidate-window placement from normal terminal
        // cursor updates and may not observe cursor moves emitted inside synchronized
        // output. Re-emit only the resolved final cursor anchor after the sync block;
        // intermediate paint cursor positions remain hidden and the focused pane's
        // requested cursor visibility is preserved.
        write_ime_anchor_cursor_state(&mut bytes, host_cursor);

        self.last_frame = Some(frame);
        crate::render_prof::duration_since("ansi_encode.total", started);
        crate::render_prof::counter("ansi_encode.bytes", bytes.len() as u64);
        crate::render_prof::event(if full {
            "ansi_encode.full"
        } else {
            "ansi_encode.partial"
        });
        EncodedBlit { bytes, full }
    }

    pub(crate) fn is_current(&self, frame: &Arc<FrameData>) -> bool {
        self.last_frame.as_ref() == Some(frame)
    }
}

// ---------------------------------------------------------------------------
// Cells
// ---------------------------------------------------------------------------

/// Column occupied by the glyph to its left.
const COVERED: u8 = 0;

/// What one cell puts on the screen.
#[derive(Clone, Copy)]
struct Glyph<'a> {
    text: &'a str,
    width: u8,
}

impl<'a> Glyph<'a> {
    const BLANK: Glyph<'static> = Glyph {
        text: " ",
        width: 1,
    };

    /// The glyph in the first of `cells`, which end at the edge of the row.
    fn of(cells: &'a [CellData]) -> Self {
        let Some(cell) = cells.first() else {
            return Self::BLANK;
        };
        let text = cell.symbol.as_str();
        if let [byte] = text.as_bytes() {
            return if (0x20..0x7F).contains(byte) {
                Self { text, width: 1 }
            } else {
                Self::BLANK
            };
        }
        let mut width = crate::ghostty::grapheme_width(text);
        let is_cluster = text.chars().nth(1).is_some();
        if width == 2 && is_cluster {
            // Whether a cluster is wide depends on the modes of the program that
            // wrote it. A wide one never has anything in its second column.
            let covers_next = cells
                .get(1)
                .is_none_or(|next| matches!(next.symbol.as_str(), "" | " "));
            width = if covers_next { 2 } else { 1 };
        }
        // A wide glyph clipped by the edge shows nothing. Writing it would make
        // the terminal wrap or shift it.
        if width == 0 || usize::from(width) > cells.len() || text.chars().any(char::is_control) {
            return Self::BLANK;
        }
        Self { text, width }
    }

    /// Whether every terminal advances the cursor by exactly one column.
    fn is_ascii(&self) -> bool {
        self.text.len() == 1
    }

    /// Columns the glyph may take on a terminal that measures it another way.
    fn reach(&self) -> usize {
        if self.is_ascii() {
            return 1;
        }
        self.text.width().max(usize::from(self.width))
    }

    /// Whether terminals are known to disagree about the width.
    fn is_ambiguous(&self) -> bool {
        !self.is_ascii()
            && (self.text.width() != usize::from(self.width)
                || self.width == 2 && self.text.chars().nth(1).is_some())
    }

    fn is_blank(&self) -> bool {
        self.text == " "
    }
}

/// Fills `widths` with each column's glyph width, or [`COVERED`].
fn layout_row(row: Option<&FrameRow>, columns: usize, widths: &mut Vec<u8>) {
    widths.clear();
    let Some(row) = row else {
        widths.resize(columns, 1);
        return;
    };
    while widths.len() < columns {
        let column = widths.len();
        let width = Glyph::of(&row[column..]).width;
        widths.push(width);
        widths.resize(column + usize::from(width), COVERED);
    }
}

/// The parameters and URI of the escape sequence that starts a link.
///
/// The id makes terminals treat separately drawn pieces of a link as one, for
/// example when it wraps inside a pane. Ghostty does not report the program's own
/// id, so pieces belong together when they lead to the same place.
fn hyperlink_fields(uri: &str) -> Option<String> {
    let sanitized: String = uri.chars().filter(|ch| !ch.is_control()).collect();
    if sanitized.is_empty() {
        return None;
    }
    let mut hasher = DefaultHasher::new();
    sanitized.hash(&mut hasher);
    Some(format!("id={:x};{sanitized}", hasher.finish() as u32))
}

fn sanitized_hyperlinks(frame: &FrameData) -> Vec<Option<String>> {
    frame
        .hyperlinks
        .iter()
        .map(|uri| hyperlink_fields(uri))
        .collect()
}

fn cell_link<'a>(links: &'a [Option<String>], cell: &CellData) -> Option<&'a str> {
    links.get(cell.hyperlink? as usize)?.as_deref()
}

// ---------------------------------------------------------------------------
// Painting
// ---------------------------------------------------------------------------

/// Unchanged cells up to this many columns are rewritten instead of skipped,
/// because a cursor move is at least as long.
const MAX_REWRITTEN_GAP: usize = 4;
/// Shortest blank run worth an erase and a cursor move.
const MIN_ERASED_RUN: usize = 12;
/// Rough cost in bytes of moving rows with the terminal.
const SCROLL_COST: isize = 40;

/// Paints one frame over the previous one, tracking the terminal's state.
struct Painter<'a> {
    out: Vec<u8>,
    frame: &'a FrameData,
    links: &'a [Option<String>],
    previous_links: &'a [Option<String>],
    /// Whether hyperlink indices mean the same in both frames.
    same_links: bool,
    /// Cursor position, where known. The column is unknown after a glyph whose
    /// width terminals may disagree about.
    column: Option<usize>,
    row: Option<usize>,
    style: Style,
    link: Option<&'a str>,
    // Per-column scratch space reused between rows.
    widths: Vec<u8>,
    shown_widths: Vec<u8>,
    dirty: Vec<bool>,
}

impl<'a> Painter<'a> {
    fn paint(&mut self, previous: Option<&FrameData>, allow_scroll: bool) {
        // Rows currently on the terminal. `None` is an erased row.
        let mut shown: Vec<Option<&FrameRow>> = match previous {
            Some(previous) => previous.rows.iter().map(Some).collect(),
            None => vec![None; self.frame.rows.len()],
        };
        if allow_scroll {
            if let Some(scroll) = self.find_scroll(&shown) {
                self.write_scroll(scroll);
                scroll.apply(&mut shown);
            }
        }
        for (y, (row, shown)) in self.frame.rows.iter().zip(shown).enumerate() {
            if !self.shows_row(shown, row) {
                self.paint_row(y, row, shown);
            }
        }
        self.set_link(None);
        self.set_style(Style::default());
    }

    fn paint_row(&mut self, y: usize, row: &'a FrameRow, shown: Option<&FrameRow>) {
        let columns = row.len();
        layout_row(Some(row), columns, &mut self.widths);
        layout_row(shown, columns, &mut self.shown_widths);
        self.dirty.clear();
        for x in 0..columns {
            let cell = &row[x];
            // Writing over part of a wide glyph erases the rest of it, and the
            // layouts differ in every column that can be affected.
            let dirty = self.widths[x] != COVERED
                && !cell.skip
                && !(self.widths[x] == self.shown_widths[x]
                    && self.shows_cell(shown.map(|shown| &shown[x..]), &row[x..]));
            self.dirty.push(dirty);
        }
        self.redraw_clobbered(row, shown);
        let Some(last_dirty) = self.dirty.iter().rposition(|dirty| *dirty) else {
            return;
        };
        let blank_from = (0..columns)
            .rev()
            .take_while(|x| self.is_erased(&row[*x..]))
            .last()
            .unwrap_or(columns);

        let mut x = 0;
        while x <= last_dirty {
            if !self.dirty[x] {
                x += 1;
                continue;
            }
            // An erase is three bytes, like three spaces.
            if x >= blank_from && last_dirty - x >= 3 {
                self.prepare_erase(x, y, row);
                self.out.extend_from_slice(b"\x1b[K");
                return;
            }
            let run = (x..=last_dirty)
                .take_while(|x| self.is_erased(&row[*x..]))
                .count();
            if run >= MIN_ERASED_RUN {
                self.prepare_erase(x, y, row);
                let _ = write!(self.out, "\x1b[{run}X");
                x += run;
                continue;
            }
            self.move_to(x, y, row);
            self.draw_cell(x, y, row);
            x += 1;
        }
    }

    /// Marks what is right of a changed glyph if a terminal that takes the glyph
    /// for wider than it is overwrites it.
    fn redraw_clobbered(&mut self, row: &FrameRow, shown: Option<&FrameRow>) {
        for x in 0..row.len() {
            if !self.dirty[x] {
                continue;
            }
            let mut reach = Glyph::of(&row[x..]).reach();
            if let Some(shown) = shown.filter(|_| self.shown_widths[x] != COVERED) {
                reach = reach.max(Glyph::of(&shown[x..]).reach());
            }
            let first = x + usize::from(self.widths[x]);
            for next in first..(x + reach).min(row.len()) {
                self.dirty[next] |= self.widths[next] != COVERED && !row[next].skip;
            }
        }
    }

    fn draw_cell(&mut self, x: usize, y: usize, row: &'a FrameRow) {
        let (cell, columns) = (&row[x], row.len());
        let glyph = Glyph::of(&row[x..]);
        let link = cell_link(self.links, cell);
        self.set_link(link);
        let style = Style::of(cell);
        if !(glyph.is_blank() && self.style.leaves_blanks_plain() && style.leaves_blanks_plain()) {
            self.set_style(style);
        }
        let ambiguous = glyph.is_ambiguous();
        if ambiguous && glyph.width == 2 {
            // The second column would keep its old content where the glyph is
            // narrower.
            let _ = write!(self.out, "  \x1b[{};{}H", y + 1, x + 1);
        }
        let may_wrap = ambiguous && x + glyph.reach() > columns;
        if may_wrap {
            self.out.extend_from_slice(b"\x1b[?7l");
        }
        self.out.extend_from_slice(glyph.text.as_bytes());
        if may_wrap {
            self.out.extend_from_slice(b"\x1b[?7h");
        }

        let end = x + usize::from(glyph.width);
        self.column = (glyph.is_ascii() && end < columns).then_some(end);
        // A misjudged width this close to the edge could even change the row.
        self.row = (end + 1 < columns || self.column.is_some()).then_some(y);
    }

    fn prepare_erase(&mut self, x: usize, y: usize, row: &'a FrameRow) {
        self.move_to(x, y, row);
        self.set_link(None);
        self.set_style(Style::default());
    }

    fn move_to(&mut self, x: usize, y: usize, row: &'a FrameRow) {
        if self.row != Some(y) {
            if x == 0 {
                let _ = write!(self.out, "\x1b[{}H", y + 1);
            } else {
                let _ = write!(self.out, "\x1b[{};{}H", y + 1, x + 1);
            }
        } else if let Some(column) = self.column.filter(|column| *column <= x) {
            let gap = column..x;
            if gap.len() <= MAX_REWRITTEN_GAP && gap.clone().all(|x| self.can_rewrite(x, row)) {
                for cell in &row[gap] {
                    self.out.extend_from_slice(cell.symbol.as_bytes());
                }
            } else if gap.len() == 1 {
                self.out.extend_from_slice(b"\x1b[C");
            } else if gap.len() < x + 1 {
                let _ = write!(self.out, "\x1b[{}C", gap.len());
            } else {
                let _ = write!(self.out, "\x1b[{}G", x + 1);
            }
        } else {
            let _ = write!(self.out, "\x1b[{}G", x + 1);
        }
        self.column = Some(x);
        self.row = Some(y);
    }

    /// Whether writing the unchanged cell at `x` needs nothing but its text.
    fn can_rewrite(&self, x: usize, row: &FrameRow) -> bool {
        let cell = &row[x];
        let glyph = Glyph::of(&row[x..]);
        let style = Style::of(cell);
        self.widths[x] == 1
            && !cell.skip
            && glyph.is_ascii()
            && glyph.text.len() == cell.symbol.as_bytes().len()
            && glyph.text == cell.symbol.as_str()
            && cell_link(self.links, cell) == self.link
            && (style == self.style
                || glyph.is_blank()
                    && style.leaves_blanks_plain()
                    && self.style.leaves_blanks_plain())
    }

    fn set_style(&mut self, style: Style) {
        self.style.write_transition(style, &mut self.out);
        self.style = style;
    }

    fn set_link(&mut self, link: Option<&'a str>) {
        if self.link == link {
            return;
        }
        let _ = write!(self.out, "\x1b]8;{}\x1b\\", link.unwrap_or(";"));
        self.link = link;
    }

    /// Whether an erased default cell looks like the first of `cells`.
    fn is_erased(&self, cells: &[CellData]) -> bool {
        let cell = &cells[0];
        Glyph::of(cells).is_blank()
            && cell_link(self.links, cell).is_none()
            && Style::of(cell).leaves_blanks_plain()
    }

    fn shows_row(&self, shown: Option<&FrameRow>, row: &FrameRow) -> bool {
        shown == Some(row) && (self.same_links || row.iter().all(|cell| cell.hyperlink.is_none()))
    }

    /// Compares the first cell of both rests of a row.
    fn shows_cell(&self, shown: Option<&[CellData]>, cells: &[CellData]) -> bool {
        let Some(shown_cells) = shown else {
            return self.is_erased(cells);
        };
        let (shown, cell) = (&shown_cells[0], &cells[0]);
        if self.same_links && shown == cell {
            return true;
        }
        let glyph = Glyph::of(cells);
        if glyph.text != Glyph::of(shown_cells).text
            || cell_link(self.links, cell) != cell_link(self.previous_links, shown)
        {
            return false;
        }
        let (style, shown_style) = (Style::of(cell), Style::of(shown));
        style == shown_style
            || glyph.is_blank()
                && cell_link(self.links, cell).is_none()
                && style.leaves_blanks_plain()
                && shown_style.leaves_blanks_plain()
    }
}

// ---------------------------------------------------------------------------
// Scrolling
// ---------------------------------------------------------------------------

/// Full-width rows `top..=bottom` moved up by `lines`, or down when negative.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Scroll {
    top: usize,
    bottom: usize,
    lines: isize,
}

impl Scroll {
    fn apply(self, rows: &mut [Option<&FrameRow>]) {
        let region = &mut rows[self.top..=self.bottom];
        let lines = self.lines.unsigned_abs();
        if self.lines > 0 {
            region.rotate_left(lines);
            let kept = region.len() - lines;
            region[kept..].fill(None);
        } else {
            region.rotate_right(lines);
            region[..lines].fill(None);
        }
    }
}

impl Painter<'_> {
    fn write_scroll(&mut self, scroll: Scroll) {
        let Scroll { top, bottom, lines } = scroll;
        // Deleting or inserting lines moves everything down to the bottom margin.
        let needs_margin = bottom + 1 < self.frame.rows.len();
        if needs_margin {
            let _ = write!(self.out, "\x1b[{};{}r", top + 1, bottom + 1);
        }
        let _ = write!(self.out, "\x1b[{}H", top + 1);
        let command = if lines > 0 { 'M' } else { 'L' };
        let _ = write!(self.out, "\x1b[{}{command}", lines.unsigned_abs());
        if needs_margin {
            self.out.extend_from_slice(b"\x1b[r");
        }
        self.column = None;
        self.row = None;
    }

    /// Finds the vertical move that saves the most redrawing, if any does.
    fn find_scroll(&self, shown: &[Option<&FrameRow>]) -> Option<Scroll> {
        let rows = &self.frame.rows;
        let changed: Vec<usize> = (0..rows.len())
            .filter(|y| !self.shows_row(shown[*y], &rows[*y]))
            .collect();
        let (first, last) = match changed.as_slice() {
            [first, _, .., last] => (*first, *last),
            _ => return None,
        };

        let mut shown_at = std::collections::HashMap::new();
        for (y, row) in shown.iter().enumerate().take(last + 1).skip(first) {
            if let Some(hash) = row.and_then(content_hash) {
                shown_at.insert(hash, y);
            }
        }
        let mut votes = std::collections::HashMap::new();
        for y in &changed {
            let moved_from = content_hash(&rows[*y]).and_then(|hash| shown_at.get(&hash));
            if let Some(from) = moved_from {
                *votes.entry(*from as isize - *y as isize).or_insert(0usize) += 1;
            }
        }
        votes.remove(&0);
        let (lines, _) = votes.into_iter().max_by_key(|(lines, votes)| {
            (*votes, std::cmp::Reverse(lines.unsigned_abs()), *lines)
        })?;

        let redrawn_cells = |shown: Option<&FrameRow>, y: usize| -> isize {
            if self.shows_row(shown, &rows[y]) {
                return 0;
            }
            let row = &rows[y];
            let redrawn = (0..row.len())
                .filter(|x| !self.shows_cell(shown.map(|shown| &shown[*x..]), &row[*x..]));
            redrawn.count() as isize
        };
        // The run of rows that gains most from the move. Rows may still need
        // some redrawing after it, for example next to a scrollbar.
        let (mut run_start, mut run_gain) = (first, 0);
        let mut best = (first..first, 0);
        for y in first..=last {
            let from = y
                .checked_add_signed(lines)
                .filter(|from| (first..=last).contains(from));
            let Some(from) = from else {
                run_gain = 0;
                continue;
            };
            if run_gain <= 0 {
                (run_start, run_gain) = (y, 0);
            }
            run_gain += redrawn_cells(shown[y], y) - redrawn_cells(shown[from], y);
            if run_gain > best.1 {
                best = (run_start..y + 1, run_gain);
            }
        }
        let (moved, gain) = best;
        if moved.is_empty() {
            return None;
        }
        let distance = lines.unsigned_abs();
        let (scroll, revealed) = if lines > 0 {
            let bottom = moved.end - 1 + distance;
            let scroll = Scroll {
                top: moved.start,
                bottom,
                lines,
            };
            (scroll, moved.end..bottom + 1)
        } else {
            let top = moved.start - distance;
            let scroll = Scroll {
                top,
                bottom: moved.end - 1,
                lines,
            };
            (scroll, top..moved.start)
        };
        let loss: isize = revealed
            .map(|y| redrawn_cells(None, y) - redrawn_cells(shown[y], y))
            .sum();
        (gain - loss > SCROLL_COST).then_some(scroll)
    }
}

/// Hash of a row's text and colors. `None` for blank rows, which match anywhere.
fn content_hash(row: &FrameRow) -> Option<u64> {
    let mut hash = 0u64;
    let mut blank = true;
    let mut mix = |value: u64| {
        hash = (hash.rotate_left(5) ^ value).wrapping_mul(0x517c_c1b7_2722_0a95);
    };
    for cell in row.iter() {
        let symbol = cell.symbol.as_bytes();
        blank &= symbol == b" " && cell.bg == 0;
        for byte in symbol {
            mix(u64::from(*byte));
        }
        mix(u64::from(cell.fg) << 32 | u64::from(cell.bg));
    }
    (!blank).then_some(hash)
}

// ---------------------------------------------------------------------------
// Cursor
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct HostCursorState {
    position: (u16, u16),
    visible: bool,
    /// DECSCUSR parameter (0–6). 0 means terminal default.
    shape: u8,
}

fn resolve_host_cursor_state(
    frame: &FrameData,
    last_visible_cursor: &mut Option<(u16, u16)>,
) -> HostCursorState {
    if let Some(cursor) = &frame.cursor {
        if cursor.visible {
            let position = clamp_cursor_position(frame, cursor.x, cursor.y);
            *last_visible_cursor = Some(position);
            return HostCursorState {
                position,
                visible: true,
                shape: normalize_cursor_shape(cursor.shape),
            };
        }

        let position = clamp_cursor_position(frame, cursor.x, cursor.y);
        return HostCursorState {
            position,
            visible: false,
            shape: normalize_cursor_shape(cursor.shape),
        };
    }

    let position = (*last_visible_cursor)
        .map(|(x, y)| clamp_cursor_position(frame, x, y))
        .unwrap_or_else(|| default_hidden_cursor_position(frame));
    HostCursorState {
        position,
        visible: false,
        shape: 0,
    }
}

fn normalize_cursor_shape(shape: u8) -> u8 {
    if shape <= 6 {
        shape
    } else {
        0
    }
}

fn default_hidden_cursor_position(frame: &FrameData) -> (u16, u16) {
    (
        frame.width.saturating_sub(1),
        frame.height.saturating_sub(1),
    )
}

fn clamp_cursor_position(frame: &FrameData, x: u16, y: u16) -> (u16, u16) {
    (
        x.min(frame.width.saturating_sub(1)),
        y.min(frame.height.saturating_sub(1)),
    )
}

fn write_cursor_position(writer: &mut impl Write, (x, y): (u16, u16)) {
    // CUP: move cursor to (row+1, col+1) — 1-based.
    let _ = write!(writer, "\x1b[{};{}H", y + 1, x + 1);
}

fn write_host_cursor_state(writer: &mut impl Write, cursor: HostCursorState, last_shape: &mut u8) {
    write_cursor_position(writer, cursor.position);
    if cursor.shape != *last_shape {
        let _ = write!(writer, "\x1b[{} q", cursor.shape);
        *last_shape = cursor.shape;
    }
    if cursor.visible {
        // Show cursor only after it is already at the final position.
        let _ = writer.write_all(b"\x1b[?25h");
    } else {
        let _ = writer.write_all(b"\x1b[?25l");
    }
}

fn write_ime_anchor_cursor_state(writer: &mut impl Write, cursor: HostCursorState) {
    write_cursor_position(writer, cursor.position);
    if cursor.visible {
        let _ = writer.write_all(b"\x1b[?25h");
    } else {
        let _ = writer.write_all(b"\x1b[?25l");
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{CellData, CursorState};

    const WIDE_GRAPHEME: &str = "💡";

    fn make_cell(symbol: &str, fg: u32, bg: u32, modifier: u16) -> CellData {
        CellData {
            symbol: symbol.into(),
            fg,
            bg,
            modifier,
            underline_color: 0,
            underline_style: crate::protocol::UNDERLINE_NONE,
            overline: false,
            skip: false,
            hyperlink: None,
        }
    }

    fn make_frame(width: u16, height: u16, cells: Vec<CellData>) -> FrameData {
        FrameData::from_cells(cells, width, height)
    }

    fn linked_cell(symbol: &str, index: u32) -> CellData {
        let mut cell = make_cell(symbol, 0, 0, 0);
        cell.hyperlink = Some(index);
        cell
    }

    /// Encodes `frame` for a terminal that shows `prev`.
    fn blit_frame_to(output: &mut Vec<u8>, frame: &FrameData, prev: Option<&FrameData>) {
        let mut encoder = BlitEncoder::new();
        if let Some(prev) = prev {
            encoder.encode(Arc::new(prev.clone()), true);
        }
        output.extend(encoder.encode(Arc::new(frame.clone()), true).bytes);
    }

    #[test]
    fn blit_frame_hides_cursor_before_full_redraw_writes() {
        let frame = make_frame(
            2,
            2,
            vec![
                make_cell("H", 0, 0, 0),
                make_cell("i", 0, 0, 0),
                make_cell("!", 0, 0, 0),
                make_cell(" ", 0, 0, 0),
            ],
        );

        let mut output = Vec::new();
        blit_frame_to(&mut output, &frame, None);

        let output_str = String::from_utf8(output).unwrap();
        assert!(
            output_str.starts_with("\x1b[?2026h\x1b[?25l"),
            "should begin synchronized output and hide cursor before any cell writes during full redraw"
        );
    }

    #[test]
    fn blit_frame_hides_cursor_before_diff_writes() {
        let prev = make_frame(
            2,
            2,
            vec![
                make_cell("H", 0, 0, 0),
                make_cell("i", 0, 0, 0),
                make_cell("!", 0, 0, 0),
                make_cell(" ", 0, 0, 0),
            ],
        );

        let curr = make_frame(
            2,
            2,
            vec![
                make_cell("X", 0, 0, 0), // Changed
                make_cell("i", 0, 0, 0), // Same
                make_cell("!", 0, 0, 0), // Same
                make_cell(" ", 0, 0, 0), // Same
            ],
        );

        let mut output = Vec::new();
        blit_frame_to(&mut output, &curr, Some(&prev));

        let output_str = String::from_utf8(output).unwrap();
        assert!(
            output_str.starts_with("\x1b[?2026h\x1b[?25l"),
            "should begin synchronized output and hide cursor before any cell writes during diff"
        );
    }

    #[test]
    fn blit_frame_wraps_frame_in_synchronized_output() {
        let frame = make_frame(1, 1, vec![make_cell("A", 0, 0, 0)]);

        let mut output = Vec::new();
        blit_frame_to(&mut output, &frame, None);

        let output_str = String::from_utf8(output).unwrap();
        assert!(
            output_str.starts_with("\x1b[?2026h"),
            "should begin synchronized output before frame writes"
        );
        let sync_end = output_str
            .find("\x1b[?2026l")
            .expect("should end synchronized output after frame writes");
        assert!(
            sync_end + "\x1b[?2026l".len() < output_str.len(),
            "should end synchronized output before trailing IME cursor update"
        );
    }

    #[test]
    fn blit_frame_repeats_final_cursor_state_after_synchronized_output() {
        let frame = FrameData::from_cells(vec![make_cell("A", 0, 0, 0); 9], 3, 3).with_cursor(
            CursorState {
                x: 2,
                y: 1,
                visible: true,
                shape: 0,
            },
        );

        let mut output = Vec::new();
        blit_frame_to(&mut output, &frame, None);

        let output_str = String::from_utf8(output).unwrap();
        let sync_end = output_str
            .find("\x1b[?2026l")
            .expect("should end synchronized output");
        let trailing_cursor = &output_str[sync_end + "\x1b[?2026l".len()..];
        assert_eq!(
            trailing_cursor, "\x1b[2;3H\x1b[?25h",
            "should expose only the final cursor state after synchronized output"
        );
    }

    #[test]
    fn blit_frame_emits_cursor_shape_before_visibility_without_touching_ime_anchor() {
        let frame =
            FrameData::from_cells(vec![make_cell("A", 0, 0, 0)], 1, 1).with_cursor(CursorState {
                x: 0,
                y: 0,
                visible: true,
                shape: 6,
            });

        let mut output = Vec::new();
        blit_frame_to(&mut output, &frame, None);

        let output_str = String::from_utf8(output).unwrap();
        let final_cursor = output_str
            .find("\x1b[1;1H\x1b[6 q\x1b[?25h")
            .expect("should set cursor shape before showing cursor");
        let sync_end = output_str
            .find("\x1b[?2026l")
            .expect("should end synchronized output");
        assert!(
            final_cursor < sync_end,
            "shape should be part of the synchronized final cursor state"
        );
        let trailing_cursor = &output_str[sync_end + "\x1b[?2026l".len()..];
        assert_eq!(
            trailing_cursor, "\x1b[1;1H\x1b[?25h",
            "IME anchor update should preserve the existing position/visibility-only contract"
        );
    }

    #[test]
    fn blit_frame_repeats_explicit_hidden_cursor_anchor_after_synchronized_output() {
        let visible = FrameData::from_cells(vec![make_cell("A", 0, 0, 0); 9], 3, 3).with_cursor(
            CursorState {
                x: 0,
                y: 0,
                visible: true,
                shape: 0,
            },
        );
        let hidden = FrameData::from_cells(vec![make_cell("B", 0, 0, 0); 9], 3, 3).with_cursor(
            CursorState {
                x: 2,
                y: 1,
                visible: false,
                shape: 0,
            },
        );
        let mut output = Vec::new();

        blit_frame_to(&mut output, &hidden, Some(&visible));

        let output_str = String::from_utf8(output).unwrap();
        let sync_end = output_str
            .find("\x1b[?2026l")
            .expect("should end synchronized output");
        let trailing_cursor = &output_str[sync_end + "\x1b[?2026l".len()..];
        assert_eq!(
            trailing_cursor, "\x1b[2;3H\x1b[?25l",
            "should repeat the explicit hidden cursor position while preserving visibility"
        );
    }

    #[test]
    fn blit_frame_emits_osc8_for_linked_cells() {
        let mut frame = make_frame(
            3,
            1,
            vec![
                linked_cell("L", 0),
                linked_cell("i", 0),
                make_cell("!", 0, 0, 0),
            ],
        );
        frame.hyperlinks.push("https://example.com".to_owned());

        let mut output = Vec::new();
        blit_frame_to(&mut output, &frame, None);

        let output_str = String::from_utf8(output).unwrap();
        assert!(output_str.contains(";https://example.com\x1b\\L"));
        assert!(output_str.contains('i'));
        assert!(output_str.contains("\x1b]8;;\x1b\\"));
    }

    #[test]
    fn pieces_of_a_link_share_an_id() {
        let mut frame = make_frame(
            3,
            1,
            vec![
                linked_cell("a", 0),
                linked_cell("b", 1),
                linked_cell("a", 0),
            ],
        );
        frame.hyperlinks = vec!["https://a".to_owned(), "https://b".to_owned()];
        let mut output = Vec::new();
        blit_frame_to(&mut output, &frame, None);

        let output = String::from_utf8(output).unwrap();
        let ids: Vec<_> = output
            .split("\x1b]8;id=")
            .skip(1)
            .map(|link| link.split(';').next().unwrap())
            .collect();
        assert_eq!(ids.len(), 3);
        assert_eq!(ids[0], ids[2]);
        assert_ne!(ids[0], ids[1]);
    }

    #[test]
    fn blit_frame_sanitizes_hyperlink_uris() {
        let mut frame = make_frame(1, 1, vec![linked_cell("L", 0)]);
        frame
            .hyperlinks
            .push("https://exa\x1b\x07mple.com".to_owned());

        let mut output = Vec::new();
        blit_frame_to(&mut output, &frame, None);

        let output_str = String::from_utf8(output).unwrap();
        assert!(output_str.contains(";https://example.com\x1b\\L"));
    }

    #[test]
    fn blit_frame_first_frame_produces_output() {
        let frame = make_frame(
            2,
            2,
            vec![
                make_cell("H", 0, 0, 0),
                make_cell("i", 0, 0, 0),
                make_cell("!", 0, 0, 0),
                make_cell(" ", 0, 0, 0),
            ],
        );

        let mut output = Vec::new();
        blit_frame_to(&mut output, &frame, None);

        let output_str = String::from_utf8(output).unwrap();
        // Full redraw should start with clear screen.
        assert!(
            output_str.contains("\x1b[2J"),
            "full redraw should clear screen"
        );
        assert!(
            output_str.contains('H') || output_str.contains('i'),
            "should contain cell content"
        );
    }

    #[test]
    fn blit_frame_diff_only_writes_changed_cells() {
        let prev = make_frame(
            2,
            2,
            vec![
                make_cell("H", 0, 0, 0),
                make_cell("i", 0, 0, 0),
                make_cell("!", 0, 0, 0),
                make_cell(" ", 0, 0, 0),
            ],
        );

        // Only the first cell changed.
        let curr = make_frame(
            2,
            2,
            vec![
                make_cell("X", 0, 0, 0), // Changed
                make_cell("i", 0, 0, 0), // Same
                make_cell("!", 0, 0, 0), // Same
                make_cell(" ", 0, 0, 0), // Same
            ],
        );

        let mut output = Vec::new();
        blit_frame_to(&mut output, &curr, Some(&prev));

        let output_str = String::from_utf8(output).unwrap();
        // Diff should NOT clear the screen.
        assert!(
            !output_str.contains("\x1b[2J"),
            "diff should not clear screen"
        );
        // Should contain the changed cell content.
        assert!(output_str.contains('X'), "should contain changed cell 'X'");
    }

    #[test]
    fn blit_frame_size_change_triggers_full_redraw() {
        let prev = make_frame(2, 2, vec![make_cell("A", 0, 0, 0); 4]);

        let curr = make_frame(3, 2, vec![make_cell("B", 0, 0, 0); 6]);

        let mut output = Vec::new();
        blit_frame_to(&mut output, &curr, Some(&prev));

        let output_str = String::from_utf8(output).unwrap();
        assert!(
            output_str.contains("\x1b[2J"),
            "size change should trigger full redraw"
        );
    }

    #[test]
    fn blit_frame_positions_cursor() {
        let frame =
            FrameData::from_cells(vec![make_cell("A", 0, 0, 0)], 1, 1).with_cursor(CursorState {
                x: 0,
                y: 0,
                visible: true,
                shape: 0,
            });

        let mut output = Vec::new();
        blit_frame_to(&mut output, &frame, None);

        let output_str = String::from_utf8(output).unwrap();
        assert!(
            output_str.contains("\x1b[1;1H"),
            "should position cursor at (1,1)"
        );
    }

    #[test]
    fn blit_frame_hides_cursor_when_invisible() {
        let frame =
            FrameData::from_cells(vec![make_cell("A", 0, 0, 0)], 1, 1).with_cursor(CursorState {
                x: 0,
                y: 0,
                visible: false,
                shape: 0,
            });

        let mut output = Vec::new();
        blit_frame_to(&mut output, &frame, None);

        let output_str = String::from_utf8(output).unwrap();
        assert!(
            output_str.contains("\x1b[?25l"),
            "should hide cursor when invisible"
        );
    }

    #[test]
    fn blit_frame_no_cursor_hides_cursor() {
        let frame = FrameData::from_cells(vec![make_cell("A", 0, 0, 0)], 1, 1);

        let mut output = Vec::new();
        blit_frame_to(&mut output, &frame, None);

        let output_str = String::from_utf8(output).unwrap();
        assert!(
            output_str.contains("\x1b[?25l"),
            "should hide cursor when no cursor state"
        );
    }

    #[test]
    fn blit_frame_restores_cursor_visibility() {
        // First frame: cursor hidden.
        let prev =
            FrameData::from_cells(vec![make_cell("A", 0, 0, 0)], 1, 1).with_cursor(CursorState {
                x: 0,
                y: 0,
                visible: false,
                shape: 0,
            });

        let mut output = Vec::new();
        blit_frame_to(&mut output, &prev, None);
        assert!(
            String::from_utf8(output).unwrap().contains("\x1b[?25l"),
            "first frame should hide cursor"
        );

        // Second frame: cursor visible — should restore visibility.
        let curr =
            FrameData::from_cells(vec![make_cell("B", 0, 0, 0)], 1, 1).with_cursor(CursorState {
                x: 0,
                y: 0,
                visible: true,
                shape: 0,
            });

        let mut output = Vec::new();
        blit_frame_to(&mut output, &curr, Some(&prev));
        let output_str = String::from_utf8(output).unwrap();
        assert!(
            output_str.contains("\x1b[?25h"),
            "second frame should restore cursor visibility with ?25h"
        );
        assert!(
            output_str.contains("\x1b[1;1H"),
            "should position cursor before showing it"
        );
    }

    #[test]
    fn blit_frame_positions_cursor_before_showing_it() {
        let prev = FrameData::from_cells(vec![make_cell("A", 0, 0, 0); 9], 3, 3).with_cursor(
            CursorState {
                x: 0,
                y: 0,
                visible: true,
                shape: 0,
            },
        );
        let mut curr = prev.clone();
        *curr.cell_mut(0, 0) = make_cell("B", 0, 0, 0);
        curr.cursor = Some(CursorState {
            x: 2,
            y: 2,
            visible: true,
            shape: 0,
        });

        let mut output = Vec::new();
        blit_frame_to(&mut output, &curr, Some(&prev));
        let output_str = String::from_utf8(output).unwrap();
        let final_move = output_str
            .rfind("\x1b[3;3H")
            .expect("should move cursor to final position");
        let show = output_str
            .rfind("\x1b[?25h")
            .expect("should show cursor after positioning it");

        assert!(
            final_move < show,
            "should move cursor to final position before showing it"
        );
    }

    #[test]
    fn blit_frame_parks_hidden_cursor_at_last_visible_position() {
        let visible = FrameData::from_cells(vec![make_cell("A", 0, 0, 0); 9], 3, 3).with_cursor(
            CursorState {
                x: 1,
                y: 1,
                visible: true,
                shape: 0,
            },
        );
        let hidden = FrameData::from_cells(vec![make_cell("B", 0, 0, 0); 9], 3, 3);
        let mut output = Vec::new();

        blit_frame_to(&mut output, &hidden, Some(&visible));

        let output_str = String::from_utf8(output).unwrap();
        let park = output_str
            .rfind("\x1b[2;2H")
            .expect("should park hidden cursor at last visible position");
        let hide = output_str
            .rfind("\x1b[?25l")
            .expect("should keep hidden cursor hidden");
        assert!(park < hide, "should park cursor before hiding it");
    }

    #[test]
    fn blit_frame_parks_hidden_cursor_at_bottom_right_without_history() {
        let frame = FrameData::from_cells(vec![make_cell("A", 0, 0, 0); 6], 3, 2);
        let mut output = Vec::new();

        blit_frame_to(&mut output, &frame, None);

        let output_str = String::from_utf8(output).unwrap();
        assert!(
            output_str.contains("\x1b[2;3H\x1b[?25l"),
            "should park hidden cursor at bottom-right before ending the frame"
        );
    }

    #[test]
    fn blit_frame_hides_previous_visible_cursor_when_next_frame_has_none() {
        let prev =
            FrameData::from_cells(vec![make_cell("A", 0, 0, 0)], 1, 1).with_cursor(CursorState {
                x: 0,
                y: 0,
                visible: true,
                shape: 0,
            });
        let curr = FrameData::from_cells(vec![make_cell("B", 0, 0, 0)], 1, 1);

        let mut output = Vec::new();
        blit_frame_to(&mut output, &curr, Some(&prev));

        assert!(
            String::from_utf8(output).unwrap().contains("\x1b[?25l"),
            "diff redraw should hide a previously visible cursor when the next frame has none"
        );
    }

    #[test]
    fn full_redraw_skips_trailing_cells_covered_by_wide_graphemes() {
        let frame = FrameData::from_cells(
            vec![
                make_cell(WIDE_GRAPHEME, 0, 0, 0),
                make_cell(" ", 0, 0, 0),
                make_cell("Z", 0, 0, 0),
            ],
            3,
            1,
        );

        let mut output = Vec::new();
        blit_frame_to(&mut output, &frame, None);
        let output_str = String::from_utf8(output).unwrap();

        assert!(
            output_str.contains("\x1b[1H\u{1f4a1}\x1b[1;3HZ"),
            "{output_str:?}"
        );
    }

    #[test]
    fn diff_redraw_reveals_cells_hidden_by_previous_wide_graphemes() {
        let prev = FrameData::from_cells(
            vec![
                make_cell(WIDE_GRAPHEME, 0, 0, 0),
                make_cell(" ", 0, 0, 0),
                make_cell("Z", 0, 0, 0),
            ],
            3,
            1,
        );
        let curr = FrameData::from_cells(
            vec![
                make_cell("A", 0, 0, 0),
                make_cell(" ", 0, 0, 0),
                make_cell("Z", 0, 0, 0),
            ],
            3,
            1,
        );

        let mut output = Vec::new();
        blit_frame_to(&mut output, &curr, Some(&prev));
        let output_str = String::from_utf8(output).unwrap();

        assert!(
            output_str.contains("\x1b[1HA \x1b["),
            "cells hidden by a previous wide grapheme must be redrawn when they become visible"
        );
    }

    #[test]
    fn diff_redraw_skips_new_trailing_cells_covered_by_wide_graphemes() {
        let prev = FrameData::from_cells(
            vec![
                make_cell("A", 0, 0, 0),
                make_cell("B", 0, 0, 0),
                make_cell("Z", 0, 0, 0),
            ],
            3,
            1,
        );
        let curr = FrameData::from_cells(
            vec![
                make_cell(WIDE_GRAPHEME, 0, 0, 0),
                make_cell(" ", 0, 0, 0),
                make_cell("Z", 0, 0, 0),
            ],
            3,
            1,
        );

        let mut output = Vec::new();
        blit_frame_to(&mut output, &curr, Some(&prev));
        let output_str = String::from_utf8(output).unwrap();

        assert!(
            output_str.contains("\x1b[1H\u{1f4a1}\x1b["),
            "{output_str:?}"
        );
    }

    #[test]
    fn contiguous_text_is_written_without_moves_or_repeated_styles() {
        let text = |symbols: &str, color| -> Vec<CellData> {
            symbols
                .chars()
                .map(|ch| make_cell(&ch.to_string(), color, 0, 0))
                .collect()
        };
        let prev = make_frame(12, 1, vec![make_cell(" ", 0, 0, 0); 12]);
        let mut cells = text("red", 2);
        cells.extend(text(" words", 2));
        cells.extend(text("   ", 0));
        let curr = make_frame(12, 1, cells);

        let mut output = Vec::new();
        blit_frame_to(&mut output, &curr, Some(&prev));

        assert!(String::from_utf8(output)
            .unwrap()
            .contains("\x1b[1H\x1b[31mred words\x1b[m"));
    }

    #[test]
    fn blank_tail_is_erased() {
        let prev = make_frame(40, 1, vec![make_cell("x", 2, 3, 0); 40]);
        let mut curr = make_frame(40, 1, vec![make_cell(" ", 0, 0, 0); 40]);
        *curr.cell_mut(0, 0) = make_cell("x", 2, 3, 0);

        let mut output = Vec::new();
        blit_frame_to(&mut output, &curr, Some(&prev));

        assert!(String::from_utf8(output)
            .unwrap()
            .contains("\x1b[1;2H\x1b[K"));
    }

    /// Rows of dissimilar text, so moving them is cheaper than redrawing them.
    fn log_frame(first_line: usize, width: u16, height: u16) -> FrameData {
        let mut random = Random(1);
        let lines: Vec<Vec<CellData>> = (0..first_line + usize::from(height))
            .map(|_| {
                (0..width)
                    .map(|_| {
                        let letter = b'a' + random.below(26) as u8;
                        make_cell(&char::from(letter).to_string(), 0, 0, 0)
                    })
                    .collect()
            })
            .collect();
        make_frame(width, height, lines[first_line..].concat())
    }

    #[test]
    fn scrolled_rows_are_moved_by_the_terminal() {
        let prev = log_frame(0, 80, 20);
        let next = log_frame(1, 80, 20);

        let mut output = Vec::new();
        blit_frame_to(&mut output, &next, Some(&prev));
        assert!(output.len() < 200, "{} bytes", output.len());
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("\x1b[1H\x1b[1M"));

        let mut output = Vec::new();
        blit_frame_to(&mut output, &prev, Some(&next));
        assert!(output.len() < 200, "{} bytes", output.len());
        assert!(String::from_utf8(output)
            .unwrap()
            .contains("\x1b[1H\x1b[1L"));
    }

    #[test]
    fn a_scrollbar_beside_moved_rows_does_not_prevent_the_move() {
        let with_scrollbar = |first_line| {
            let mut frame = log_frame(first_line, 60, 20);
            for row in &mut frame.rows[9..14] {
                row.cells_mut()[59] = make_cell("▐", 0, 0, 0);
            }
            frame
        };
        let mut encoder = BlitEncoder::new();
        encoder.encode(Arc::new(with_scrollbar(0)), true);
        let encoded = encoder.encode(Arc::new(with_scrollbar(1)), true);
        let text = String::from_utf8(encoded.bytes).expect("utf8");
        assert!(text.contains("\x1b[1H\x1b[1M"), "{text:?}");
        assert!(text.len() < 200, "{text:?}");
    }

    #[test]
    fn rows_are_not_moved_while_scrolling_is_disallowed() {
        let mut encoder = BlitEncoder::new();
        encoder.encode(Arc::new(log_frame(0, 80, 20)), false);
        let output = encoder.encode(Arc::new(log_frame(1, 80, 20)), false).bytes;
        assert!(output.len() > 80 * 19);
    }

    struct Random(u64);

    impl Random {
        fn below(&mut self, limit: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) as usize % limit
        }

        fn pick<T: Clone>(&mut self, options: &[T]) -> T {
            options[self.below(options.len())].clone()
        }

        fn cell(&mut self) -> CellData {
            const SYMBOLS: [&str; 14] = [
                " ",
                " ",
                " ",
                "a",
                "b",
                "Z",
                "~",
                "é",
                "─",
                "漢",
                "💡",
                "👨‍👩‍👧",
                "e\u{301}",
                "ｱ",
            ];
            const COLORS: [u32; 6] = [0, 0, 0, 2, 0x01_00_00_AB, 0x02_10_20_30];
            let modifier = if self.below(4) == 0 {
                1 << self.below(9)
            } else {
                0
            };
            let mut cell = make_cell(self.pick(&SYMBOLS), 0, self.pick(&COLORS), modifier);
            cell.fg = self.pick(&COLORS);
            if self.below(8) == 0 {
                cell.underline_style = self.below(6) as u8;
                cell.underline_color = self.pick(&[0, 0x01_00_00_03, 0x02_01_02_03]);
                cell.overline = self.below(2) == 0;
            }
            if self.below(10) == 0 {
                cell.hyperlink = Some(self.below(2) as u32);
            }
            cell
        }

        /// Changes `frame` the way panes do: edits, cleared areas, and scrolls.
        fn mutate(&mut self, frame: &mut FrameData) {
            let (width, height) = (usize::from(frame.width), usize::from(frame.height));
            let style = self.cell();
            for _ in 0..self.below(4) {
                let y = self.below(height);
                let start = self.below(width);
                let end = start + 1 + self.below(width - start);
                let same_style = self.below(2) == 0;
                let blank = self.below(3) == 0;
                for cell in &mut frame.rows[y].cells_mut()[start..end] {
                    *cell = self.cell();
                    if same_style {
                        let symbol = cell.symbol.clone();
                        *cell = style.clone();
                        cell.symbol = symbol;
                    }
                    if blank {
                        *cell = make_cell(" ", 0, 0, 0);
                    }
                }
            }
            if self.below(3) == 0 {
                let top = self.below(height - 1);
                let bottom = top + 1 + self.below(height - top - 1);
                let distance = 1 + self.below(bottom - top);
                let region = &mut frame.rows[top..=bottom];
                if self.below(2) == 0 {
                    region.rotate_left(distance);
                } else {
                    region.rotate_right(distance);
                }
                let y = self.below(height);
                for cell in frame.rows[y].cells_mut() {
                    *cell = self.cell();
                }
            }
            // Panes leave the second column of a wide cluster empty.
            for row in &mut frame.rows {
                for x in 1..width {
                    if row[x - 1].symbol.as_str() == "👨‍👩‍👧" {
                        row.cells_mut()[x].symbol = "".into();
                    }
                }
            }
            frame.hyperlinks = self.pick(&[
                vec![
                    "https://a.example".to_owned(),
                    "https://b.example".to_owned(),
                ],
                vec![
                    "https://b.example".to_owned(),
                    "https://a.example".to_owned(),
                ],
            ]);
            frame.cursor = (self.below(4) != 0).then(|| CursorState {
                x: self.below(width) as u16,
                y: self.below(height) as u16,
                visible: self.below(2) == 0,
                shape: self.below(7) as u8,
            });
        }
    }

    /// Draws `frame` the slow, obvious way: every glyph is positioned and styled
    /// on its own.
    fn draw_naively(frame: &FrameData) -> Vec<u8> {
        let links = sanitized_hyperlinks(frame);
        let mut widths = Vec::new();
        let mut out = b"\x1b[2J".to_vec();
        for (y, row) in frame.rows.iter().enumerate() {
            layout_row(Some(row), row.len(), &mut widths);
            for (x, cell) in row
                .iter()
                .enumerate()
                .filter(|(x, _)| widths[*x] != COVERED)
            {
                let _ = write!(out, "\x1b[{};{}H\x1b[m", y + 1, x + 1);
                Style::default().write_transition(Style::of(cell), &mut out);
                let link = cell_link(&links, cell).unwrap_or_default();
                let text = Glyph::of(&row[x..]).text;
                let _ = write!(out, "\x1b]8;{link}\x1b\\{text}\x1b]8;;\x1b\\");
            }
        }
        out
    }

    /// What a person sees in each column.
    fn visible_columns(frame: &FrameData) -> Vec<Vec<String>> {
        let links = sanitized_hyperlinks(frame);
        let mut widths = Vec::new();
        frame
            .rows
            .iter()
            .map(|row| {
                layout_row(Some(row), row.len(), &mut widths);
                row.iter()
                    .enumerate()
                    .map(|(x, cell)| {
                        if widths[x] == COVERED {
                            return String::new();
                        }
                        let text = Glyph::of(&row[x..]).text;
                        describe(text, Style::of(cell), cell_link(&links, cell))
                    })
                    .collect()
            })
            .collect()
    }

    fn describe(text: &str, style: Style, link: Option<&str>) -> String {
        if text == " " && style.leaves_blanks_plain() {
            return format!("blank {link:?}");
        }
        format!("{text} {style:?} {link:?}")
    }

    fn terminal_screen(
        terminal: &crate::terminal::TerminalRuntime,
        width: u16,
        height: u16,
    ) -> (Vec<Vec<String>>, Option<CursorState>) {
        let area = ratatui::layout::Rect::new(0, 0, width, height);
        let (buffer, cursor) =
            crate::server::render_stream::render_terminal_virtual(terminal, area);
        let details = terminal.take_drawn_details();
        let shown = FrameData::from_ratatui_buffer_with_hyperlinks_and_decorations(
            &buffer,
            cursor,
            &details.hyperlinks,
            &details.decorations,
        );
        (visible_columns(&shown), shown.cursor)
    }

    /// Clusters whose width terminals and libraries disagree about.
    const CORPUS: [&str; 26] = [
        "स्त्र",
        "क्षि",
        "क्ष",
        "नमस्ते",
        "हिन्दी",
        "தமிழ்",
        "ภาษาไทย",
        "⸻",
        "🇧",
        "🇧🇷",
        "🇧🇷🇹🇼",
        "👨‍👩‍👧",
        "👩🏽‍💻",
        "🏴‍☠️",
        "❤️",
        "⌨️",
        "☁︎",
        "1️⃣",
        "漢字かなカナ",
        "한국어",
        "한",
        "e\u{301}\u{302}",
        "ﷺ",
        "\u{17a4}",
        "\u{17d8}",
        "ｱｲ",
    ];

    fn screen(width: u16, bytes: &[u8]) -> (FrameData, String) {
        let pane = crate::terminal::TerminalRuntime::test_with_screen_bytes(width, 1, bytes);
        let area = ratatui::layout::Rect::new(0, 0, width, 1);
        let (buffer, _) = crate::server::render_stream::render_terminal_virtual(&pane, area);
        (
            FrameData::from_ratatui_buffer(&buffer, None),
            pane.visible_text(),
        )
    }

    fn pane_frame(width: u16, text: &str) -> FrameData {
        screen(width, text.as_bytes()).0
    }

    #[tokio::test]
    async fn text_of_every_script_reaches_the_terminal_with_what_follows_it() {
        for mode in ["", "\x1b[?2027l"] {
            for text in CORPUS {
                let (frame, shown) = screen(30, format!("{mode}{text}|end").as_bytes());
                let mut encoded = mode.as_bytes().to_vec();
                blit_frame_to(&mut encoded, &frame, None);
                let (_, on_host) = screen(30, &encoded);
                assert_eq!(on_host, shown);
                // Readers of the screen see the second column of a glyph as a space.
                let plain = |text: &str| text.replace([' ', '\n'], "");
                if mode.is_empty() {
                    assert_eq!(plain(&on_host), plain(&format!("{text}|end")));
                }
            }
        }
    }

    #[tokio::test]
    async fn text_after_an_ambiguous_glyph_is_placed_on_its_own() {
        for text in ["स्त्र", "⸻", "🇧", "❤️", "\u{17a4}"] {
            let frame = pane_frame(10, &format!("{text}|"));
            let column = frame.rows[0]
                .iter()
                .position(|cell| cell.symbol.as_str() == "|")
                .unwrap();
            let mut encoded = Vec::new();
            blit_frame_to(&mut encoded, &frame, None);
            let encoded = String::from_utf8(encoded).unwrap();
            assert!(
                encoded.contains(&format!("\x1b[{}G|", column + 1)),
                "{text}: {encoded:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_ambiguous_glyph_cannot_wrap_or_leave_its_neighbour_behind() {
        let mut encoder = BlitEncoder::new();
        encoder.encode(Arc::new(pane_frame(4, "ab❤️")), false);
        let redrawn = encoder.encode(Arc::new(pane_frame(4, "ab🇧")), false);
        let redrawn = String::from_utf8(redrawn.bytes).unwrap();
        assert!(redrawn.contains("  \x1b[1;3H🇧"), "{redrawn:?}");

        // Unicode gives this two columns and Ghostty one.
        let narrow = CellData::plain("\u{17a4}");
        assert_eq!(
            (
                narrow.symbol.width(),
                Glyph::of(std::slice::from_ref(&narrow)).width
            ),
            (2, 1)
        );
        let cells = |glyph: CellData| vec![glyph, CellData::plain("x"), CellData::plain(" ")];
        let mut encoder = BlitEncoder::new();
        encoder.encode(
            Arc::new(make_frame(3, 1, cells(CellData::plain("a")))),
            false,
        );
        let next = encoder.encode(Arc::new(make_frame(3, 1, cells(narrow.clone()))), false);
        let next = String::from_utf8(next.bytes).unwrap();
        assert!(next.contains("\u{17a4}\x1b[2Gx"), "{next:?}");

        let last = make_frame(2, 1, vec![CellData::plain("a"), narrow]);
        let mut encoded = Vec::new();
        blit_frame_to(&mut encoded, &last, None);
        let encoded = String::from_utf8(encoded).unwrap();
        assert!(encoded.contains("\x1b[?7l\u{17a4}\x1b[?7h"), "{encoded:?}");
    }

    #[tokio::test]
    async fn random_frame_sequences_reproduce_every_frame_in_a_real_terminal() {
        for seed in 1..=60u64 {
            let mut random = Random(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15));
            let (width, height) = (2 + random.below(40) as u16, 2 + random.below(12) as u16);
            let terminal =
                crate::terminal::TerminalRuntime::test_with_screen_bytes(width, height, b"old");
            let mut encoder = BlitEncoder::new();
            let cells = usize::from(width) * usize::from(height);
            let mut frame = make_frame(width, height, vec![make_cell(" ", 0, 0, 0); cells]);
            for step in 0..60 {
                random.mutate(&mut frame);
                let encoded = encoder.encode(Arc::new(frame.clone()), random.below(4) != 0);
                terminal.test_process_pty_bytes(&encoded.bytes);

                let reference = crate::terminal::TerminalRuntime::test_with_screen_bytes(
                    width,
                    height,
                    &draw_naively(&frame),
                );
                let (screen, cursor) = terminal_screen(&terminal, width, height);
                let (expected_screen, _) = terminal_screen(&reference, width, height);
                for (y, (shown, expected)) in screen.iter().zip(&expected_screen).enumerate() {
                    assert_eq!(
                        shown,
                        expected,
                        "seed {seed} step {step} row {y}: {:?}",
                        String::from_utf8_lossy(&encoded.bytes)
                    );
                }
                if let Some(expected) = &frame.cursor {
                    let cursor = cursor.expect("cursor");
                    assert_eq!((cursor.x, cursor.y), (expected.x, expected.y));
                    assert_eq!(cursor.visible, expected.visible);
                }
            }
        }
    }
}
