//! Compresses a pane's scrollback once the pane goes quiet.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::AbortHandle;

use super::terminal::PaneTerminal;

const IDLE_DELAY: Duration = Duration::from_millis(if cfg!(test) { 20 } else { 1000 });
/// Gives PTY reads and rendering a turn at the terminal lock between slices.
const SLICE_DELAY: Duration = Duration::from_millis(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompressionSlice {
    /// The terminal is locked or changed since the last slice.
    Busy,
    Pending,
    Done,
}

#[derive(Default)]
pub(super) struct IdleCompression {
    wake: Arc<Wake>,
    task: OnceLock<AbortHandle>,
}

#[derive(Default)]
struct Wake {
    armed: AtomicBool,
    notify: Notify,
}

impl IdleCompression {
    /// Note that the scrollback may have changed. Costs one atomic swap, so
    /// it is fine to call for every PTY read.
    pub(super) fn touch(&self) {
        if !self.wake.armed.swap(true, Ordering::AcqRel) {
            self.wake.notify.notify_one();
        }
    }

    pub(super) fn start(&self, terminal: &Arc<PaneTerminal>) {
        self.task.get_or_init(|| {
            let wake = self.wake.clone();
            // Weak, so the task does not keep a closed pane's terminal alive.
            let terminal = Arc::downgrade(terminal);
            tokio::spawn(async move {
                loop {
                    wake.notify.notified().await;
                    let mut activity = None;
                    'idle: loop {
                        tokio::time::sleep(IDLE_DELAY).await;
                        // Disarm before looking, so a change during the pass re-arms it.
                        wake.armed.store(false, Ordering::Release);
                        loop {
                            let Some(terminal) = terminal.upgrade() else {
                                return;
                            };
                            match terminal.compress_slice(&mut activity) {
                                CompressionSlice::Busy => continue 'idle,
                                CompressionSlice::Pending => {}
                                CompressionSlice::Done => break 'idle,
                            }
                            drop(terminal);
                            tokio::time::sleep(SLICE_DELAY).await;
                        }
                    }
                }
            })
            .abort_handle()
        });
        self.touch();
    }
}

impl Drop for IdleCompression {
    fn drop(&mut self) {
        if let Some(task) = self.task.get() {
            task.abort();
        }
    }
}
