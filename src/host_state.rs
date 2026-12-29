//! State of the outer terminal that follows the focused pane.
//!
//! The server works it out, and whoever writes to the outer terminal applies the
//! difference to what it applied before.

use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostState {
    /// Report every key as an escape sequence, with the text it types.
    pub all_keys: bool,
    pub progress: Option<Progress>,
    pub cursor_color: Option<[u8; 3]>,
}

/// A progress bar as OSC 9;4 describes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub state: u8,
    pub percent: Option<u8>,
    /// Changes when unchanged progress has to be sent again, because terminals
    /// drop a progress bar that stopped reporting.
    pub renewal: u32,
}

/// Whether the outer terminal has something that [`write_reset`] must undo.
/// Terminals that don't know a sequence may show it, so none is sent in vain.
static PROGRESS_SHOWN: AtomicBool = AtomicBool::new(false);
static CURSOR_COLORED: AtomicBool = AtomicBool::new(false);

const REMOVE_PROGRESS: &[u8] = b"\x1b]9;4;0\x1b\\";
const RESET_CURSOR_COLOR: &[u8] = b"\x1b]112\x1b\\";

impl HostState {
    pub fn write_change(&self, previous: &Self, out: &mut Vec<u8>) {
        if self.all_keys != previous.all_keys {
            let base = crate::input::ime_compatible_keyboard_enhancement_flags().bits();
            let flags = if self.all_keys {
                base | crate::ghostty::KITTY_REPORT_ALL_KEYS | crate::ghostty::KITTY_REPORT_TEXT
            } else {
                base
            };
            out.extend_from_slice(format!("\x1b[={flags};1u").as_bytes());
        }
        if self.progress != previous.progress {
            PROGRESS_SHOWN.store(self.progress.is_some(), Ordering::Release);
            match self.progress {
                Some(Progress { state, percent, .. }) => {
                    let percent = percent.map(|percent| format!(";{percent}"));
                    let percent = percent.unwrap_or_default();
                    out.extend_from_slice(format!("\x1b]9;4;{state}{percent}\x1b\\").as_bytes());
                }
                None => out.extend_from_slice(REMOVE_PROGRESS),
            }
        }
        if self.cursor_color != previous.cursor_color {
            CURSOR_COLORED.store(self.cursor_color.is_some(), Ordering::Release);
            match self.cursor_color {
                Some([r, g, b]) => out.extend_from_slice(
                    format!("\x1b]12;rgb:{r:02x}/{g:02x}/{b:02x}\x1b\\").as_bytes(),
                ),
                None => out.extend_from_slice(RESET_CURSOR_COLOR),
            }
        }
    }
}

/// Undoes everything but the keyboard flags, which popping them restores.
///
/// Safe to call from a panic hook.
pub fn write_reset(writer: &mut impl std::io::Write) -> std::io::Result<()> {
    if PROGRESS_SHOWN.swap(false, Ordering::AcqRel) {
        writer.write_all(REMOVE_PROGRESS)?;
    }
    if CURSOR_COLORED.swap(false, Ordering::AcqRel) {
        writer.write_all(RESET_CURSOR_COLOR)?;
    }
    writer.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_differences_are_written_and_a_reset_undoes_what_is_shown() {
        let change = |from: &HostState, to: &HostState| {
            let mut out = Vec::new();
            to.write_change(from, &mut out);
            String::from_utf8(out).unwrap()
        };
        let reset = || {
            let mut out = Vec::new();
            write_reset(&mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        let idle = HostState::default();
        let busy = HostState {
            all_keys: true,
            progress: Some(Progress {
                state: 1,
                percent: Some(40),
                renewal: 0,
            }),
            cursor_color: Some([1, 2, 255]),
        };

        assert_eq!(change(&idle, &idle), "");
        assert_eq!(reset(), "");
        assert_eq!(
            change(&idle, &busy),
            "\x1b[=31;1u\x1b]9;4;1;40\x1b\\\x1b]12;rgb:01/02/ff\x1b\\"
        );
        assert_eq!(change(&busy, &busy), "");
        assert_eq!(reset(), "\x1b]9;4;0\x1b\\\x1b]112\x1b\\");
        assert_eq!(reset(), "");

        let mut renewed = busy;
        renewed.progress.as_mut().unwrap().renewal = 1;
        assert_eq!(change(&busy, &renewed), "\x1b]9;4;1;40\x1b\\");
        assert_eq!(
            change(&renewed, &idle),
            "\x1b[=7;1u\x1b]9;4;0\x1b\\\x1b]112\x1b\\"
        );
        assert_eq!(reset(), "");
    }
}
