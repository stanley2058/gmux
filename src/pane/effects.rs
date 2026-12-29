//! What programs ask the outer terminal for, besides drawing on their screen.

use std::time::{Duration, Instant};

use crate::ghostty::{ProgressReport, ProgressState, TerminalEffect};
use crate::host_state::Progress;

/// A program that rings on every line must not turn into a continuous tone.
const BELL_INTERVAL: Duration = Duration::from_millis(200);
/// Notifications a program can show at once after being quiet.
const NOTIFICATION_BURST: u32 = 3;
const NOTIFICATION_INTERVAL: Duration = Duration::from_secs(2);
const MAX_TITLE_CHARS: usize = 100;
const MAX_BODY_CHARS: usize = 300;
/// Ghostty drops a progress bar after 15 seconds without a report.
const PROGRESS_RENEWAL: Duration = Duration::from_secs(5);

/// Something the user should notice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PaneAlert {
    Bell,
    /// The title is empty if the program sent only one text.
    Notification {
        title: String,
        body: String,
    },
}

#[derive(Debug, Default)]
pub(super) struct PaneEffects {
    alerts: Vec<PaneAlert>,
    last_bell: Option<Instant>,
    /// When the notifications sent so far are paid off.
    notifications_until: Option<Instant>,
    progress: Option<Progress>,
    progress_sent: Option<Instant>,
    /// The cursor color the program chose, if any.
    pub(super) cursor_color: Option<[u8; 3]>,
}

impl PaneEffects {
    pub(super) fn record(&mut self, effect: TerminalEffect, now: Instant) {
        match effect {
            TerminalEffect::Bell => {
                let recent = self
                    .last_bell
                    .is_some_and(|last| now.saturating_duration_since(last) < BELL_INTERVAL);
                if !recent {
                    self.last_bell = Some(now);
                    self.alerts.push(PaneAlert::Bell);
                }
            }
            TerminalEffect::DesktopNotification { title, body } => self.notify(&title, &body, now),
            TerminalEffect::Progress(report) => self.report_progress(report, now),
            TerminalEffect::RenderHold(_) => {}
        }
    }

    pub(super) fn notify(&mut self, title: &str, body: &str, now: Instant) {
        let (title, body) = (
            displayable(title, MAX_TITLE_CHARS),
            displayable(body, MAX_BODY_CHARS),
        );
        let (title, body) = if body.is_empty() {
            (body, title)
        } else {
            (title, body)
        };
        if body.is_empty() {
            return;
        }
        let paid_until = self.notifications_until.map_or(now, |until| until.max(now));
        if paid_until - now > NOTIFICATION_INTERVAL * (NOTIFICATION_BURST - 1) {
            return;
        }
        self.notifications_until = Some(paid_until + NOTIFICATION_INTERVAL);
        self.alerts.push(PaneAlert::Notification { title, body });
    }

    fn report_progress(&mut self, report: ProgressReport, now: Instant) {
        let state = match report.state {
            ProgressState::Remove => {
                self.progress = None;
                return;
            }
            ProgressState::Set => 1,
            ProgressState::Error => 2,
            ProgressState::Indeterminate => 3,
            ProgressState::Pause => 4,
        };
        let percent = report.percent.map(|percent| percent.min(100));
        let renewal = match &self.progress {
            Some(shown) if (shown.state, shown.percent) == (state, percent) => {
                let due = self
                    .progress_sent
                    .is_none_or(|sent| now.saturating_duration_since(sent) >= PROGRESS_RENEWAL);
                if !due {
                    return;
                }
                shown.renewal.wrapping_add(1)
            }
            shown => shown.map_or(0, |shown| shown.renewal),
        };
        self.progress_sent = Some(now);
        self.progress = Some(Progress {
            state,
            percent,
            renewal,
        });
    }

    pub(super) fn progress(&self) -> Option<Progress> {
        self.progress
    }

    pub(super) fn take_alerts(&mut self) -> Vec<PaneAlert> {
        std::mem::take(&mut self.alerts)
    }
}

/// Text from a program made safe to show outside its pane: on one line, without
/// control characters or characters that reorder what surrounds them.
fn displayable(text: &str, max_chars: usize) -> String {
    let mut shown = String::new();
    let mut chars = 0;
    for ch in text.chars() {
        let ch = match ch {
            '\n' | '\r' | '\t' => ' ',
            '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}' => continue,
            ch if ch.is_control() => continue,
            ch => ch,
        };
        if ch == ' ' && (shown.is_empty() || shown.ends_with(' ')) {
            continue;
        }
        if chars == max_chars {
            shown.pop();
            shown.push('…');
            break;
        }
        shown.push(ch);
        chars += 1;
    }
    shown.truncate(shown.trim_end().len());
    shown
}

#[cfg(test)]
mod tests {
    use super::*;

    fn notification(title: &str, body: &str) -> PaneAlert {
        PaneAlert::Notification {
            title: title.into(),
            body: body.into(),
        }
    }

    #[test]
    fn bells_are_limited() {
        let start = Instant::now();
        let mut effects = PaneEffects::default();
        for _ in 0..100 {
            effects.record(TerminalEffect::Bell, start);
        }
        assert_eq!(effects.take_alerts(), [PaneAlert::Bell]);
        effects.record(TerminalEffect::Bell, start + BELL_INTERVAL / 2);
        assert_eq!(effects.take_alerts(), []);
        effects.record(TerminalEffect::Bell, start + BELL_INTERVAL);
        assert_eq!(effects.take_alerts(), [PaneAlert::Bell]);
    }

    #[test]
    fn notifications_are_limited_after_a_burst() {
        let start = Instant::now();
        let mut effects = PaneEffects::default();
        for _ in 0..100 {
            effects.notify("", "spam", start);
        }
        assert_eq!(effects.take_alerts().len(), 3);
        effects.notify("", "early", start + NOTIFICATION_INTERVAL / 2);
        assert_eq!(effects.take_alerts(), []);
        effects.notify("", "next", start + NOTIFICATION_INTERVAL);
        assert_eq!(effects.take_alerts(), [notification("", "next")]);
        effects.notify("", "again", start + NOTIFICATION_INTERVAL);
        assert_eq!(effects.take_alerts(), []);
    }

    #[test]
    fn notification_text_is_sanitized() {
        let now = Instant::now();
        let mut effects = PaneEffects::default();
        effects.notify(
            "ti\u{1b}t\u{9b}le\u{202e}",
            " first\r\nsecond\tthird \u{7}",
            now,
        );
        effects.notify("only a title", "\u{1b}\n", now);
        effects.notify("", "\n", now);
        effects.notify("", &"x".repeat(10_000), now);
        let long = format!("{}…", "x".repeat(MAX_BODY_CHARS - 1));
        assert_eq!(
            effects.take_alerts(),
            [
                notification("title", "first second third"),
                notification("", "only a title"),
                notification("", &long),
            ]
        );
    }

    #[test]
    fn repeated_progress_is_renewed_now_and_then() {
        let start = Instant::now();
        let mut effects = PaneEffects::default();
        let mut report = |state, percent, now| {
            effects.record(
                TerminalEffect::Progress(ProgressReport { state, percent }),
                now,
            );
            effects.progress()
        };
        let first = report(ProgressState::Set, Some(10), start);
        assert_eq!(
            first.map(|shown| (shown.state, shown.percent)),
            Some((1, Some(10)))
        );
        let soon = start + PROGRESS_RENEWAL / 2;
        assert_eq!(report(ProgressState::Set, Some(10), soon), first);
        let later = start + PROGRESS_RENEWAL;
        assert_ne!(report(ProgressState::Set, Some(10), later), first);
        assert_eq!(report(ProgressState::Remove, None, later), None);
    }
}
