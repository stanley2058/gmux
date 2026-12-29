//! Synchronized output (mode 2026): while a program draws a frame, the pane
//! keeps showing the last complete one.

use std::time::{Duration, Instant};

/// How long a program may hold its pane. One that dies in the middle of a frame
/// must not freeze it.
const TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Debug, Default)]
pub(crate) struct RenderHold {
    began: Option<Instant>,
    watched: bool,
}

/// What a [`RenderHold`] watcher does next.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum HoldWatch {
    Wait(Duration),
    /// The hold timed out, so the unfinished frame has to be shown.
    Expired,
    Ended,
}

impl RenderHold {
    pub(super) fn begin(&mut self, now: Instant) {
        self.began = Some(now);
    }

    pub(super) fn end(&mut self) {
        self.began = None;
    }

    pub(super) fn is_active(&self, now: Instant) -> bool {
        self.remaining(now).is_some_and(|left| !left.is_zero())
    }

    fn remaining(&self, now: Instant) -> Option<Duration> {
        let began = self.began?;
        Some(TIMEOUT.saturating_sub(now.saturating_duration_since(began)))
    }

    /// Returns true if the caller has to start a watcher for this hold.
    pub(super) fn needs_watcher(&mut self) -> bool {
        self.began.is_some() && !std::mem::replace(&mut self.watched, true)
    }

    pub(super) fn watch(&mut self, now: Instant) -> HoldWatch {
        let next = match self.remaining(now) {
            None => HoldWatch::Ended,
            Some(Duration::ZERO) => HoldWatch::Expired,
            Some(left) => HoldWatch::Wait(left),
        };
        self.watched = matches!(next, HoldWatch::Wait(_));
        next
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_hold_expires_and_one_watcher_follows_the_latest() {
        let start = Instant::now();
        let mut hold = RenderHold::default();
        assert!(!hold.needs_watcher());
        hold.begin(start);
        assert!(hold.needs_watcher());

        let later = start + TIMEOUT / 2;
        hold.end();
        hold.begin(later);
        assert!(!hold.needs_watcher());
        assert!(hold.is_active(start + TIMEOUT));
        assert_eq!(hold.watch(start + TIMEOUT), HoldWatch::Wait(TIMEOUT / 2));

        assert!(!hold.is_active(later + TIMEOUT));
        assert_eq!(hold.watch(later + TIMEOUT), HoldWatch::Expired);
        hold.end();
        assert_eq!(hold.watch(later + TIMEOUT), HoldWatch::Ended);
        hold.begin(later + TIMEOUT);
        assert!(hold.needs_watcher());
    }
}
