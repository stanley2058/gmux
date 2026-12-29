//! Regex search over a pane's whole scrollback.
//!
//! A scan reads the pane in slices, so nobody waits long for the terminal lock.
//! Short scans finish on the main loop. Longer ones continue on a thread and
//! come back as an [`AppEvent::CopySearchFinished`](crate::events::AppEvent).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use regex::{Regex, RegexBuilder};
use unicode_width::UnicodeWidthChar;

use crate::layout::PaneId;
use crate::pane::{PaneHistorySource, PinnedRows};

/// How long a scan may hold up the main loop before it moves to a thread.
const INLINE_BUDGET: Duration = Duration::from_millis(2);
const ROWS_PER_SLICE: usize = 256;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum SearchDirection {
    #[default]
    Forward,
    Backward,
}

impl SearchDirection {
    pub(crate) fn reversed(self) -> Self {
        match self {
            Self::Forward => Self::Backward,
            Self::Backward => Self::Forward,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CopySearchMatch {
    pub row: u32,
    pub start_col: u16,
    pub end_col: u16,
}

/// Everything the matches of a scan depend on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CopySearchKey {
    pub pane_id: PaneId,
    pub query: String,
    pub ignore_case: bool,
    pub width: u16,
    pub revision: u64,
}

pub(crate) struct CopySearchScan {
    pub key: CopySearchKey,
    pub matches: Vec<CopySearchMatch>,
    regex: Regex,
    source: PaneHistorySource,
    /// Missing until the first slice, and after the rows were replaced.
    rows: Option<PinnedRows>,
    next_row: usize,
    cancelled: Arc<AtomicBool>,
}

impl std::fmt::Debug for CopySearchScan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CopySearchScan")
            .field("key", &self.key)
            .field("matches", &self.matches.len())
            .field("next_row", &self.next_row)
            .finish_non_exhaustive()
    }
}

/// A scan that moved to a thread, with the jumps to make once it is done.
/// Dropping this stops the scan.
#[derive(Debug)]
pub(crate) struct PendingCopySearch {
    cancelled: Arc<AtomicBool>,
    query: String,
    pub jumps: Vec<SearchDirection>,
}

impl PendingCopySearch {
    pub(crate) fn new(scan: &CopySearchScan, jump: SearchDirection) -> Self {
        Self {
            cancelled: scan.cancelled.clone(),
            query: scan.key.query.clone(),
            jumps: vec![jump],
        }
    }

    pub(crate) fn is_for_query(&self, query: &str) -> bool {
        self.query == query
    }

    /// Repeats the scan from its start and delivers the result this is waiting
    /// for. Building the regex can take a while, so that is left to the caller of
    /// the returned function, which is `None` when the search was given up.
    pub(crate) fn repeat(
        &self,
        key: CopySearchKey,
        source: PaneHistorySource,
    ) -> impl FnOnce() -> Option<CopySearchScan> + Send + 'static {
        let cancelled = self.cancelled.clone();
        move || {
            let mut scan = CopySearchScan::new(key, source).ok()?;
            scan.cancelled = cancelled;
            scan.run_to_end().then_some(scan)
        }
    }

    pub(crate) fn is_for_scan(&self, scan: &CopySearchScan) -> bool {
        Arc::ptr_eq(&self.cancelled, &scan.cancelled)
    }
}

impl Drop for PendingCopySearch {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }
}

impl CopySearchScan {
    pub(crate) fn new(key: CopySearchKey, source: PaneHistorySource) -> Result<Self, regex::Error> {
        let regex = RegexBuilder::new(&key.query)
            .case_insensitive(key.ignore_case)
            .build()?;
        Ok(Self {
            key,
            matches: Vec::new(),
            regex,
            source,
            rows: None,
            next_row: 0,
            cancelled: Arc::default(),
        })
    }

    /// Scan until the end or until the inline budget runs out. Returns whether
    /// the scan is complete.
    pub(crate) fn run_inline(&mut self) -> bool {
        let started = Instant::now();
        while self.scan_slice() {
            if started.elapsed() >= INLINE_BUDGET {
                return false;
            }
        }
        true
    }

    /// Scan the rest. Returns whether the result is still wanted.
    pub(crate) fn run_to_end(&mut self) -> bool {
        loop {
            if self.cancelled.load(Ordering::Relaxed) {
                return false;
            }
            if !self.scan_slice() {
                return true;
            }
            std::thread::yield_now();
        }
    }

    /// Returns whether there is more to scan.
    fn scan_slice(&mut self) -> bool {
        if self.rows.is_none() {
            self.rows = self.source.pin_rows();
        }
        let Some(pinned) = &mut self.rows else {
            return false;
        };
        let Ok(slice) = pinned.read(self.next_row, ROWS_PER_SLICE) else {
            self.rows = None;
            self.matches.clear();
            self.next_row = 0;
            return true;
        };
        self.forget_rows(slice.dropped);
        for (offset, line) in slice.text.split('\n').enumerate() {
            if !line.is_empty() {
                self.scan_row(self.next_row + offset, line);
            }
        }
        self.next_row += ROWS_PER_SLICE;
        !slice.is_last
    }

    fn forget_rows(&mut self, dropped: usize) {
        if dropped == 0 {
            return;
        }
        self.next_row = self.next_row.saturating_sub(dropped);
        let dropped = u32::try_from(dropped).unwrap_or(u32::MAX);
        self.matches.retain_mut(|found| {
            let row = found.row.checked_sub(dropped);
            found.row = row.unwrap_or_default();
            row.is_some()
        });
    }

    /// Moves the matches to where their rows are now. Returns `false` when they
    /// are gone and only another scan can find them.
    pub(crate) fn catch_up(&mut self) -> bool {
        match self.rows.as_mut().map(PinnedRows::dropped) {
            Some(Ok(dropped)) => {
                self.forget_rows(dropped);
                true
            }
            Some(Err(_)) => false,
            None => self.matches.is_empty(),
        }
    }

    fn scan_row(&mut self, row: usize, text: &str) {
        // The pane may have another width than when the search began.
        let width_now = self
            .rows
            .as_ref()
            .map_or(self.key.width, PinnedRows::columns);
        for found in self.regex.find_iter(text) {
            let width = display_width(found.as_str());
            if width == 0 {
                continue;
            }
            let start_col = display_width(&text[..found.start()]);
            self.matches.push(CopySearchMatch {
                row: row.try_into().unwrap_or(u32::MAX),
                start_col,
                end_col: start_col
                    .saturating_add(width - 1)
                    .min(width_now.saturating_sub(1)),
            });
        }
    }
}

/// The match to jump to from a cell, wrapping around at the ends.
pub(crate) fn next_match(
    matches: &[CopySearchMatch],
    direction: SearchDirection,
    row: u32,
    col: u16,
) -> Option<usize> {
    let last = matches.len().checked_sub(1)?;
    let cursor = (row, col);
    Some(match direction {
        SearchDirection::Forward => {
            let next = matches.partition_point(|found| (found.row, found.start_col) <= cursor);
            if next > last {
                0
            } else {
                next
            }
        }
        SearchDirection::Backward => matches
            .partition_point(|found| (found.row, found.start_col) < cursor)
            .checked_sub(1)
            .unwrap_or(last),
    })
}

/// Indexes of the matches on the rows from `top` up to `top + height`.
pub(crate) fn matches_on_rows(
    matches: &[CopySearchMatch],
    top: u32,
    height: u16,
) -> std::ops::Range<usize> {
    let bottom = top.saturating_add(u32::from(height));
    matches.partition_point(|found| found.row < top)
        ..matches.partition_point(|found| found.row < bottom)
}

/// Whether smart case ignores case for this pattern: it has no uppercase
/// letter, not counting escapes such as `\S`.
pub(crate) fn query_ignores_case(query: &str) -> bool {
    let mut chars = query.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            let class = chars.next();
            if matches!(class, Some('p' | 'P')) && chars.peek() == Some(&'{') {
                chars.by_ref().find(|ch| *ch == '}');
            }
        } else if ch.is_uppercase() {
            return false;
        }
    }
    true
}

pub(crate) fn char_cell_width(ch: char) -> u16 {
    UnicodeWidthChar::width(ch).unwrap_or(1).max(1) as u16
}

pub(crate) fn display_width(text: &str) -> u16 {
    text.chars()
        .fold(0u16, |width, ch| width.saturating_add(char_cell_width(ch)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(row: u32, start_col: u16) -> CopySearchMatch {
        CopySearchMatch {
            row,
            start_col,
            end_col: start_col,
        }
    }

    #[test]
    fn next_match_skips_the_match_under_the_cursor_and_wraps() {
        let matches = [found(1, 0), found(1, 5), found(4, 2)];
        let forward = |row, col| next_match(&matches, SearchDirection::Forward, row, col);
        let backward = |row, col| next_match(&matches, SearchDirection::Backward, row, col);

        assert_eq!(forward(0, 9), Some(0));
        assert_eq!(forward(1, 0), Some(1));
        assert_eq!(forward(1, 5), Some(2));
        assert_eq!(forward(4, 2), Some(0));
        assert_eq!(backward(4, 2), Some(1));
        assert_eq!(backward(1, 5), Some(0));
        assert_eq!(backward(1, 0), Some(2));
        assert_eq!(next_match(&[], SearchDirection::Forward, 0, 0), None);
    }

    #[test]
    fn matches_on_rows_covers_exactly_the_visible_rows() {
        let matches = [found(1, 0), found(3, 0), found(3, 4), found(5, 0)];
        assert_eq!(matches_on_rows(&matches, 2, 3), 1..3);
        assert_eq!(matches_on_rows(&matches, 3, 3), 1..4);
        assert_eq!(matches_on_rows(&matches, 6, 3), 4..4);
    }

    fn slow_scan(runtime: &crate::terminal::TerminalRuntime) -> CopySearchScan {
        let key = CopySearchKey {
            pane_id: PaneId::from_raw(1),
            query: "needle".into(),
            ignore_case: false,
            width: 40,
            revision: 0,
        };
        CopySearchScan::new(key, runtime.history_source()).unwrap()
    }

    /// The text of each row that has a match.
    fn matched_rows(
        runtime: &crate::terminal::TerminalRuntime,
        scan: &CopySearchScan,
    ) -> Vec<String> {
        let mut rows = runtime.history_source().pin_rows().unwrap();
        let mut text = |row: u32| rows.read(row as usize, 1).unwrap().text;
        scan.matches.iter().map(|found| text(found.row)).collect()
    }

    #[tokio::test]
    async fn matches_follow_their_rows_when_old_ones_are_dropped() {
        let lines = |range: std::ops::Range<u32>| {
            range
                .map(|line| match line % 100 {
                    0 => format!("needle {line}\r\n"),
                    _ => format!("line {line}\r\n"),
                })
                .collect::<String>()
        };
        // Fills the scrollback, so that more output drops rows.
        let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
            40,
            5,
            10_000_000,
            lines(0..40_000).as_bytes(),
        );
        let total = runtime.history_source().total_rows();
        assert!((5_000..40_000).contains(&total), "{total}");

        let mut scan = slow_scan(&runtime);
        let mut next_line = 40_000;
        let mut print = |count: u32| {
            runtime.test_process_pty_bytes(lines(next_line..next_line + count).as_bytes());
            next_line += count;
        };
        for _ in 0..10 {
            assert!(scan.scan_slice());
            print(150);
        }
        assert!(scan.run_to_end());
        print(1000);
        assert!(scan.catch_up());

        let found = matched_rows(&runtime, &scan);
        assert!(found.len() > 50);
        let numbers: Vec<u32> = found
            .iter()
            .map(|row| row.strip_prefix("needle ").unwrap().parse().unwrap())
            .collect();
        assert!(numbers.windows(2).all(|pair| pair[1] == pair[0] + 100));
        assert!(*numbers.last().unwrap() >= 41_400);
    }

    #[tokio::test]
    async fn blank_rows_do_not_end_a_scan() {
        let blank = "\r\n".repeat(ROWS_PER_SLICE - 1);
        let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
            40,
            5,
            1_000_000,
            format!("needle\r\n{blank}needle\r\n{blank}{blank}needle").as_bytes(),
        );
        let mut scan = slow_scan(&runtime);
        assert!(scan.run_to_end());
        assert_eq!(matched_rows(&runtime, &scan), ["needle"; 3]);
    }

    #[tokio::test]
    async fn a_scan_starts_again_when_the_width_changes() {
        let runtime = crate::terminal::TerminalRuntime::test_with_scrollback_bytes(
            20,
            5,
            1_000_000,
            "a line of more than twenty columns has a needle\r\n"
                .repeat(1000)
                .as_bytes(),
        );
        let mut scan = slow_scan(&runtime);
        assert!(scan.scan_slice());
        runtime.resize(5, 60, 0, 0);
        assert!(scan.run_to_end());
        assert_eq!(scan.matches.len(), 1000);
        assert!(scan
            .matches
            .iter()
            .all(|found| (found.start_col, found.end_col) == (41, 46)));
        assert!(matched_rows(&runtime, &scan)
            .iter()
            .all(|row| row.contains("needle")));

        runtime.resize(5, 40, 0, 0);
        assert!(!scan.catch_up());
    }

    #[test]
    fn smart_case_ignores_escapes() {
        assert!(query_ignores_case("error"));
        assert!(query_ignores_case(r"\S+\p{Lu}x"));
        assert!(!query_ignores_case("Error"));
        assert!(!query_ignores_case(r"\\S"));
    }
}
