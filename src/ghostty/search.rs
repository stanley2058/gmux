//! Text search over the active screen and its scrollback.

use std::marker::PhantomData;
use std::ptr;

use super::{ffi, Error, GhosttyResultExt, Terminal};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchStatus {
    Running,
    FeedRequired,
    Complete,
}

/// First and last cell of a match, inclusive, in screen coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    pub start: (u16, u32),
    pub end: (u16, u32),
}

/// Borrows the terminal mutably: matches are references into its pages, so
/// nothing may write to it between a feed and reading the results.
pub struct Search<'a> {
    raw: ffi::GhosttySearch,
    terminal: ffi::GhosttyTerminal,
    _terminal: PhantomData<&'a mut Terminal>,
}

impl Terminal {
    /// Start a search. Matching ignores ASCII case and is otherwise exact.
    pub fn search(&mut self, needle: &str) -> Result<Search<'_>, Error> {
        let mut raw = ptr::null_mut();
        // SAFETY: valid out pointer and live terminal; null means default allocator.
        unsafe { ffi::ghostty_search_new(ptr::null(), &mut raw, self.raw).into_result()? };
        let search = Search {
            raw,
            terminal: self.raw,
            _terminal: PhantomData,
        };
        let needle = ffi::GhosttyString {
            ptr: needle.as_ptr(),
            len: needle.len(),
        };
        // SAFETY: the library copies the needle during the call.
        unsafe {
            ffi::ghostty_search_set(
                raw,
                ffi::GhosttySearchOption_GHOSTTY_SEARCH_OPT_NEEDLE,
                (&needle as *const ffi::GhosttyString).cast(),
            )
            .into_result()?;
        }
        Ok(search)
    }
}

impl Search<'_> {
    /// Search everything now. Blocks for the whole scrollback.
    pub fn run(&mut self) -> Result<(), Error> {
        // SAFETY: self.raw is live and the terminal is borrowed mutably.
        unsafe { ffi::ghostty_search_run(self.raw).into_result() }
    }

    /// Do a bounded amount of work, reading more of the terminal if needed.
    pub fn step(&mut self) -> Result<SearchStatus, Error> {
        if self.status()? == SearchStatus::FeedRequired {
            // SAFETY: as in `run`.
            unsafe { ffi::ghostty_search_feed(self.raw).into_result()? };
        }
        let mut status = ffi::GhosttySearchStatus_GHOSTTY_SEARCH_STATUS_COMPLETE;
        // SAFETY: status is a valid out pointer.
        unsafe { ffi::ghostty_search_tick(self.raw, &mut status).into_result()? };
        Ok(status_from_raw(status))
    }

    pub fn status(&self) -> Result<SearchStatus, Error> {
        let mut status = ffi::GhosttySearchStatus_GHOSTTY_SEARCH_STATUS_COMPLETE;
        // SAFETY: status matches the type STATUS writes.
        unsafe {
            ffi::ghostty_search_get(
                self.raw,
                ffi::GhosttySearchData_GHOSTTY_SEARCH_DATA_STATUS,
                (&mut status as *mut ffi::GhosttySearchStatus).cast(),
            )
            .into_result()?;
        }
        Ok(status_from_raw(status))
    }

    /// Select the next older match, wrapping to the newest, and scroll the
    /// viewport to it. Returns `None` if there are no matches.
    pub fn select_next(&mut self) -> Result<Option<SearchMatch>, Error> {
        // SAFETY: as in `run`.
        let result = unsafe { ffi::ghostty_search_select_next(self.raw) };
        self.selected_after(result)
    }

    /// Like `select_next`, towards newer matches.
    pub fn select_prev(&mut self) -> Result<Option<SearchMatch>, Error> {
        // SAFETY: as in `run`.
        let result = unsafe { ffi::ghostty_search_select_prev(self.raw) };
        self.selected_after(result)
    }

    fn selected_after(&self, result: ffi::GhosttyResult) -> Result<Option<SearchMatch>, Error> {
        if result == ffi::GhosttyResult_GHOSTTY_NO_VALUE {
            return Ok(None);
        }
        result.into_result()?;
        let mut selection = ffi::GhosttySelection::default();
        // SAFETY: selection matches the type SELECTED_MATCH writes.
        unsafe {
            ffi::ghostty_search_get(
                self.raw,
                ffi::GhosttySearchData_GHOSTTY_SEARCH_DATA_SELECTED_MATCH,
                (&mut selection as *mut ffi::GhosttySelection).cast(),
            )
            .into_result()?;
        }
        self.search_match(&selection).map(Some)
    }

    /// Matches found so far, newest first.
    pub fn matches(&self) -> Result<Vec<SearchMatch>, Error> {
        let mut buffer = ffi::GhosttySelectionBuffer::default();
        let result = self.read_matches(&mut buffer);
        if result != ffi::GhosttyResult_GHOSTTY_OUT_OF_SPACE {
            result.into_result()?;
        }
        let mut selections = vec![ffi::GhosttySelection::default(); buffer.len];
        if !selections.is_empty() {
            buffer.ptr = selections.as_mut_ptr();
            buffer.cap = selections.len();
            self.read_matches(&mut buffer).into_result()?;
            selections.truncate(buffer.len);
        }
        selections
            .iter()
            .map(|selection| self.search_match(selection))
            .collect()
    }

    fn read_matches(&self, buffer: &mut ffi::GhosttySelectionBuffer) -> ffi::GhosttyResult {
        // SAFETY: buffer matches the type MATCHES writes and describes live storage.
        unsafe {
            ffi::ghostty_search_get(
                self.raw,
                ffi::GhosttySearchData_GHOSTTY_SEARCH_DATA_MATCHES,
                (buffer as *mut ffi::GhosttySelectionBuffer).cast(),
            )
        }
    }

    fn search_match(&self, selection: &ffi::GhosttySelection) -> Result<SearchMatch, Error> {
        Ok(SearchMatch {
            start: self.screen_point(&selection.start)?,
            end: self.screen_point(&selection.end)?,
        })
    }

    fn screen_point(&self, grid_ref: &ffi::GhosttyGridRef) -> Result<(u16, u32), Error> {
        let mut out = ffi::GhosttyPointCoordinate::default();
        // SAFETY: the terminal hasn't changed since the search produced the reference.
        unsafe {
            ffi::ghostty_terminal_point_from_grid_ref(
                self.terminal,
                grid_ref,
                ffi::GhosttyPointTag_GHOSTTY_POINT_TAG_SCREEN,
                &mut out,
            )
            .into_result()?;
        }
        Ok((out.x, out.y))
    }
}

impl Drop for Search<'_> {
    fn drop(&mut self) {
        // SAFETY: self.raw is live and the terminal is still borrowed mutably.
        unsafe { ffi::ghostty_search_free(self.raw) }
    }
}

fn status_from_raw(status: ffi::GhosttySearchStatus) -> SearchStatus {
    match status {
        ffi::GhosttySearchStatus_GHOSTTY_SEARCH_STATUS_RUNNING => SearchStatus::Running,
        ffi::GhosttySearchStatus_GHOSTTY_SEARCH_STATUS_FEED_REQUIRED => SearchStatus::FeedRequired,
        _ => SearchStatus::Complete,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn terminal_with_needles() -> Terminal {
        let mut terminal = Terminal::new(20, 5, 1_000_000).unwrap();
        for line in 0..50 {
            let text = if line % 20 == 0 { "a Needle" } else { "hay" };
            terminal.write(format!("{text}\r\n").as_bytes());
        }
        terminal
    }

    const MATCHES: [SearchMatch; 3] = [
        SearchMatch {
            start: (2, 40),
            end: (7, 40),
        },
        SearchMatch {
            start: (2, 20),
            end: (7, 20),
        },
        SearchMatch {
            start: (2, 0),
            end: (7, 0),
        },
    ];

    #[test]
    fn finds_matches_in_scrollback_newest_first() {
        let mut terminal = terminal_with_needles();
        let mut search = terminal.search("needle").unwrap();
        search.run().unwrap();
        assert_eq!(search.matches().unwrap(), MATCHES);
    }

    #[test]
    fn stepping_reaches_the_same_result() {
        let mut terminal = terminal_with_needles();
        let mut search = terminal.search("needle").unwrap();
        let mut steps = 0;
        while search.step().unwrap() != SearchStatus::Complete {
            steps += 1;
            assert!(steps < 10_000);
        }
        assert_eq!(search.matches().unwrap(), MATCHES);
    }

    #[test]
    fn selection_wraps_and_scrolls_the_viewport() {
        let mut terminal = terminal_with_needles();
        let mut search = terminal.search("needle").unwrap();
        let mut selected = Vec::new();
        for _ in 0..4 {
            selected.push(search.select_next().unwrap().unwrap());
        }
        assert_eq!(selected[..3], MATCHES);
        assert_eq!(selected[3], MATCHES[0]);
        search.select_prev().unwrap();
        drop(search);
        assert_eq!(terminal.scrollbar().unwrap().offset, 0);
    }

    #[test]
    fn missing_needle_selects_nothing() {
        let mut terminal = terminal_with_needles();
        let mut search = terminal.search("absent").unwrap();
        assert_eq!(search.select_next().unwrap(), None);
        assert_eq!(search.matches().unwrap(), vec![]);
    }
}
