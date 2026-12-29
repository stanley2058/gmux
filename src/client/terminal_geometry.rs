//! Size of the terminal the client draws on.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crossterm::terminal::WindowSize;

use super::ClientLoopEvent;

const POLL_INTERVAL: Duration = Duration::from_millis(100);
const DEFAULT_GRID: (u16, u16) = (80, 24);
const DEFAULT_CELL: (u32, u32) = (8, 16);

/// Columns, rows, cell width and cell height in pixels.
pub(super) type Geometry = (u16, u16, u32, u32);

#[derive(Debug, PartialEq, Eq)]
enum Sample {
    Size(Geometry),
    /// No usable size right now, as in the middle of a window resize.
    Unknown,
    /// The terminal no longer exists.
    Gone,
}

fn sample(size: io::Result<WindowSize>, with_cell_size: bool) -> Sample {
    let size = match size {
        Ok(size) => size,
        Err(err) if err.kind() == io::ErrorKind::Interrupted => return Sample::Unknown,
        Err(_) => return Sample::Gone,
    };
    if size.columns == 0 || size.rows == 0 {
        return Sample::Unknown;
    }
    let (cell_width, cell_height) = if !with_cell_size {
        (0, 0)
    } else if size.width == 0 || size.height == 0 {
        DEFAULT_CELL
    } else {
        (
            u32::from(size.width / size.columns).max(1),
            u32::from(size.height / size.rows).max(1),
        )
    };
    Sample::Size((size.columns, size.rows, cell_width, cell_height))
}

/// `crossterm::terminal::size` is avoided because it falls back to `tput`,
/// which answers 80x24 for a terminal that is gone.
fn current_sample(with_cell_size: bool) -> Sample {
    sample(crossterm::terminal::window_size(), with_cell_size)
}

/// Some terminals never report a size, so only a missing one is an error.
pub(super) fn initial(with_cell_size: bool) -> io::Result<Geometry> {
    match current_sample(with_cell_size) {
        Sample::Size(geometry) => Ok(geometry),
        Sample::Unknown => {
            let (cell_width, cell_height) = if with_cell_size { DEFAULT_CELL } else { (0, 0) };
            Ok((DEFAULT_GRID.0, DEFAULT_GRID.1, cell_width, cell_height))
        }
        Sample::Gone => Err(io::Error::new(
            io::ErrorKind::NotConnected,
            "no terminal to attach",
        )),
    }
}

/// Reports size changes until the terminal disappears.
pub(super) fn watch(
    events: tokio::sync::mpsc::Sender<ClientLoopEvent>,
    initial: Geometry,
    with_cell_size: bool,
    should_quit: &Arc<AtomicBool>,
) {
    crate::platform::record_window_changes();
    let mut watcher = Watcher {
        last: initial,
        signaled: false,
    };
    while !should_quit.load(Ordering::Acquire) {
        std::thread::sleep(POLL_INTERVAL);
        watcher.signaled |= crate::platform::take_window_change();
        if let Some(event) = watcher.observe(current_sample(with_cell_size)) {
            let gone = matches!(event, ClientLoopEvent::TerminalGone);
            if events.blocking_send(event).is_err() || gone {
                break;
            }
        }
    }
}

struct Watcher {
    last: Geometry,
    signaled: bool,
}

impl Watcher {
    fn observe(&mut self, sample: Sample) -> Option<ClientLoopEvent> {
        match sample {
            Sample::Gone => Some(ClientLoopEvent::TerminalGone),
            Sample::Unknown => None,
            // A window that shrank and grew back between two polls has the same
            // size but lost part of its content.
            Sample::Size(size) if size != self.last || self.signaled => {
                self.last = size;
                self.signaled = false;
                Some(ClientLoopEvent::Resize(size.0, size.1, size.2, size.3))
            }
            Sample::Size(_) => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(columns: u16, rows: u16, width: u16, height: u16) -> io::Result<WindowSize> {
        Ok(WindowSize {
            columns,
            rows,
            width,
            height,
        })
    }

    #[test]
    fn missing_terminal_is_not_reported_as_a_default_size() {
        let hung_up = Err(io::Error::from_raw_os_error(libc::EIO));
        assert_eq!(sample(hung_up, false), Sample::Gone);
        let interrupted = Err(io::Error::from_raw_os_error(libc::EINTR));
        assert_eq!(sample(interrupted, false), Sample::Unknown);
        assert_eq!(sample(window(0, 40, 0, 0), true), Sample::Unknown);
    }

    #[test]
    fn cell_size_is_only_reported_when_asked_for() {
        let size = || window(100, 50, 1000, 1000);
        assert_eq!(sample(size(), false), Sample::Size((100, 50, 0, 0)));
        assert_eq!(sample(size(), true), Sample::Size((100, 50, 10, 20)));
        assert_eq!(
            sample(window(100, 50, 0, 0), true),
            Sample::Size((100, 50, 8, 16))
        );
    }

    #[test]
    fn same_size_is_reported_again_only_after_a_window_change() {
        let size = || Sample::Size((100, 50, 0, 0));
        let mut watcher = Watcher {
            last: (100, 50, 0, 0),
            signaled: false,
        };
        assert!(watcher.observe(size()).is_none());

        watcher.signaled = true;
        assert!(watcher.observe(Sample::Unknown).is_none());
        assert!(matches!(
            watcher.observe(size()),
            Some(ClientLoopEvent::Resize(100, 50, 0, 0))
        ));
        assert!(watcher.observe(size()).is_none());
        assert!(matches!(
            watcher.observe(Sample::Gone),
            Some(ClientLoopEvent::TerminalGone)
        ));
    }
}
