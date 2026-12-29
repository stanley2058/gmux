//! Which panes have output that is not on screen yet.
//!
//! PTY threads report the pane they read from, so the server can ignore output
//! nobody looks at instead of spending a render on it.

use std::collections::HashSet;
use std::sync::{Mutex, MutexGuard, PoisonError};

use crate::layout::PaneId;

/// Render requests collected since the last [`RenderSignal::take`].
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct RenderRequest {
    /// Something changed that is not one pane's output.
    pub(crate) everything: bool,
    pub(crate) panes: HashSet<PaneId>,
}

impl RenderRequest {
    /// Whether a view that shows the panes matching `visible` is outdated.
    fn affects(&self, visible: impl FnMut(&PaneId) -> bool) -> bool {
        self.everything || self.panes.iter().any(visible)
    }
}

#[derive(Debug, Default)]
pub struct RenderSignal {
    request: Mutex<RenderRequest>,
}

impl RenderSignal {
    fn lock(&self) -> MutexGuard<'_, RenderRequest> {
        self.request.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn request_everything(&self) {
        self.lock().everything = true;
    }

    /// Reports output of `pane`. Returns whether the main loop has to be woken:
    /// a pane that is already waiting was announced before.
    pub(crate) fn request_pane(&self, pane: PaneId) -> bool {
        self.lock().panes.insert(pane)
    }

    pub(crate) fn is_pending(&self) -> bool {
        self.affects(|_| true)
    }

    pub(crate) fn affects(&self, visible: impl FnMut(&PaneId) -> bool) -> bool {
        self.lock().affects(visible)
    }

    pub(crate) fn take(&self) -> RenderRequest {
        std::mem::take(&mut *self.lock())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pane_is_announced_once_until_its_request_is_taken() {
        let signal = RenderSignal::default();
        let (first, second) = (PaneId::from_raw(1), PaneId::from_raw(2));

        assert!(signal.request_pane(first));
        assert!(!signal.request_pane(first));
        assert!(signal.request_pane(second));
        assert!(signal.affects(|pane| *pane == second));
        assert!(!signal.affects(|_| false));

        assert_eq!(signal.take().panes, HashSet::from([first, second]));
        assert!(!signal.is_pending());
        assert!(signal.request_pane(first));
    }

    #[test]
    fn a_general_request_affects_every_view() {
        let signal = RenderSignal::default();
        signal.request_everything();
        assert!(signal.affects(|_| false));
        assert!(signal.take().everything);
        assert!(!signal.is_pending());
    }
}
