//! SGR sequences for cell styles.

use std::io::Write;

use crate::protocol::{
    CellData, UNDERLINE_CURLY, UNDERLINE_DASHED, UNDERLINE_DOTTED, UNDERLINE_DOUBLE,
    UNDERLINE_NONE, UNDERLINE_SINGLE,
};

// ratatui::Modifier bits as carried by `CellData::modifier`.
const BOLD: u16 = 1 << 0;
const DIM: u16 = 1 << 1;
const ITALIC: u16 = 1 << 2;
const UNDERLINED: u16 = 1 << 3;
const SLOW_BLINK: u16 = 1 << 4;
const RAPID_BLINK: u16 = 1 << 5;
const REVERSED: u16 = 1 << 6;
const HIDDEN: u16 = 1 << 7;
const CROSSED_OUT: u16 = 1 << 8;

const DEFAULT_COLOR: u32 = 0;

/// Attributes that one SGR code turns off together.
const RESET_GROUPS: [(u16, &str); 6] = [
    (BOLD | DIM, "22"),
    (ITALIC, "23"),
    (SLOW_BLINK | RAPID_BLINK, "25"),
    (REVERSED, "27"),
    (HIDDEN, "28"),
    (CROSSED_OUT, "29"),
];

const SET_CODES: [(u16, &str); 8] = [
    (BOLD, "1"),
    (DIM, "2"),
    (ITALIC, "3"),
    (SLOW_BLINK, "5"),
    (RAPID_BLINK, "6"),
    (REVERSED, "7"),
    (HIDDEN, "8"),
    (CROSSED_OUT, "9"),
];

/// The SGR state a cell needs, with equivalent encodings normalized.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) struct Style {
    fg: u32,
    bg: u32,
    attributes: u16,
    underline: u8,
    underline_color: u32,
    overline: bool,
}

impl Style {
    pub(super) fn of(cell: &CellData) -> Self {
        let underline = match crate::protocol::normalize_underline_style(cell.underline_style) {
            UNDERLINE_NONE if cell.modifier & UNDERLINED != 0 => UNDERLINE_SINGLE,
            style => style,
        };
        Self {
            fg: normalize_color(cell.fg),
            bg: normalize_color(cell.bg),
            attributes: cell.modifier & !UNDERLINED,
            underline,
            // Underlines have no named colors.
            underline_color: match cell.underline_color >> 24 {
                0x01 | 0x02 => cell.underline_color,
                _ => DEFAULT_COLOR,
            },
            overline: cell.overline,
        }
    }

    /// Whether a space in this style looks like an erased default cell.
    pub(super) fn leaves_blanks_plain(&self) -> bool {
        self.bg == DEFAULT_COLOR
            && self.attributes & (REVERSED | CROSSED_OUT) == 0
            && self.underline == UNDERLINE_NONE
            && !self.overline
    }

    pub(super) fn write_transition(self, next: Self, out: &mut Vec<u8>) {
        if self == next {
            return;
        }
        if next == Self::default() {
            out.extend_from_slice(b"\x1b[m");
            return;
        }
        let start = out.len();
        next.write_parameters(self, out);
        let delta_len = out.len() - start;
        // The parameters below are appended behind the delta so the shorter of
        // the two can be kept without a second buffer.
        out.extend_from_slice(b"\x1b[0");
        for_each_change(Self::default(), next, |code| {
            out.push(b';');
            out.extend_from_slice(code);
        });
        out.push(b'm');
        if out.len() - start - delta_len < delta_len {
            out.drain(start..start + delta_len);
        } else {
            out.truncate(start + delta_len);
        }
    }

    fn write_parameters(self, previous: Self, out: &mut Vec<u8>) {
        out.extend_from_slice(b"\x1b[");
        let mut first = true;
        for_each_change(previous, self, |code| {
            if !std::mem::take(&mut first) {
                out.push(b';');
            }
            out.extend_from_slice(code);
        });
        out.push(b'm');
    }
}

fn for_each_change(previous: Style, next: Style, mut emit: impl FnMut(&[u8])) {
    let mut attributes = previous.attributes;
    for (group, reset) in RESET_GROUPS {
        if attributes & group & !next.attributes != 0 {
            emit(reset.as_bytes());
            attributes &= !group;
        }
    }
    for (attribute, set) in SET_CODES {
        if next.attributes & attribute != 0 && attributes & attribute == 0 {
            emit(set.as_bytes());
        }
    }
    if previous.underline != next.underline {
        emit(match next.underline {
            UNDERLINE_SINGLE => b"4",
            UNDERLINE_DOUBLE => b"4:2",
            UNDERLINE_CURLY => b"4:3",
            UNDERLINE_DOTTED => b"4:4",
            UNDERLINE_DASHED => b"4:5",
            _ => b"24",
        });
    }
    if previous.overline != next.overline {
        emit(if next.overline { b"53" } else { b"55" });
    }
    let mut color = |previous: u32, next: u32, bases: ColorCodes| {
        if previous != next {
            let mut buffer = [0; 20];
            let len = bases.write(next, &mut buffer);
            emit(&buffer[..len]);
        }
    };
    color(previous.fg, next.fg, FOREGROUND);
    color(previous.bg, next.bg, BACKGROUND);
    color(previous.underline_color, next.underline_color, UNDERLINE);
}

struct ColorCodes {
    extended: u8,
    default: u8,
    normal: u8,
    bright: u8,
}

const FOREGROUND: ColorCodes = ColorCodes {
    extended: 38,
    default: 39,
    normal: 30,
    bright: 90,
};
const BACKGROUND: ColorCodes = ColorCodes {
    extended: 48,
    default: 49,
    normal: 40,
    bright: 100,
};
const UNDERLINE: ColorCodes = ColorCodes {
    extended: 58,
    default: 59,
    normal: 59,
    bright: 59,
};

impl ColorCodes {
    fn write(&self, color: u32, buffer: &mut [u8; 20]) -> usize {
        let capacity = buffer.len();
        let mut rest = buffer.as_mut_slice();
        let extended = self.extended;
        // The longest form, `38;2;255;255;255`, fits the buffer.
        let _ = match (color >> 24, color & 0xFF) {
            (0x01, index) => write!(rest, "{extended};5;{index}"),
            (0x02, blue) => write!(
                rest,
                "{extended};2;{};{};{blue}",
                (color >> 16) & 0xFF,
                (color >> 8) & 0xFF
            ),
            (_, DEFAULT_COLOR) => write!(rest, "{}", self.default),
            (_, named @ 1..=8) => write!(rest, "{}", u32::from(self.normal) + named - 1),
            (_, named) => write!(rest, "{}", u32::from(self.bright) + named - 9),
        };
        capacity - rest.len()
    }
}

fn normalize_color(color: u32) -> u32 {
    match color >> 24 {
        0x00 if color & 0xFF <= 0x10 => color & 0xFF,
        0x01 => color & 0xFF00_00FF,
        0x02 => color,
        _ => DEFAULT_COLOR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cell(fg: u32, bg: u32, modifier: u16) -> CellData {
        CellData {
            fg,
            bg,
            modifier,
            ..CellData::plain("x")
        }
    }

    fn transition(from: &CellData, to: &CellData) -> String {
        let mut out = Vec::new();
        Style::of(from).write_transition(Style::of(to), &mut out);
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn colors_use_the_matching_sgr_form() {
        let plain = cell(0, 0, 0);
        for (color, foreground, background) in [
            (0x01, "30", "40"),
            (0x02, "31", "41"),
            (0x08, "37", "47"),
            (0x09, "90", "100"),
            (0x10, "97", "107"),
            (0x01_00_00_AB, "38;5;171", "48;5;171"),
            (0x02_FF_80_40, "38;2;255;128;64", "48;2;255;128;64"),
        ] {
            assert_eq!(
                transition(&plain, &cell(color, 0, 0)),
                format!("\x1b[{foreground}m")
            );
            assert_eq!(
                transition(&plain, &cell(0, color, 0)),
                format!("\x1b[{background}m")
            );
        }
        assert_eq!(transition(&cell(2, 3, 0), &cell(0, 3, BOLD)), "\x1b[1;39m");
    }

    #[test]
    fn unchanged_style_writes_nothing_and_default_style_resets() {
        assert_eq!(transition(&cell(2, 3, BOLD), &cell(2, 3, BOLD)), "");
        assert_eq!(transition(&cell(2, 3, BOLD), &cell(0, 0, 0)), "\x1b[m");
    }

    #[test]
    fn dropping_bold_keeps_dim() {
        assert_eq!(
            transition(&cell(2, 3, BOLD | DIM), &cell(2, 3, DIM)),
            "\x1b[22;2m"
        );
    }

    #[test]
    fn full_reset_is_used_when_it_is_shorter() {
        assert_eq!(
            transition(
                &cell(0x02_FF_80_40, 0x02_FF_80_40, BOLD | ITALIC | REVERSED),
                &cell(2, 0, 0)
            ),
            "\x1b[0;31m"
        );
    }

    #[test]
    fn decorations_include_shape_color_and_overline() {
        let mut decorated = cell(0, 0, 0);
        decorated.underline_style = UNDERLINE_CURLY;
        decorated.underline_color = 0x02_11_22_33;
        decorated.overline = true;
        assert_eq!(
            transition(&cell(0, 0, 0), &decorated),
            "\x1b[4:3;53;58;2;17;34;51m"
        );
        assert_eq!(
            transition(&decorated, &cell(2, 0, UNDERLINED)),
            "\x1b[0;4;31m"
        );
    }
}
