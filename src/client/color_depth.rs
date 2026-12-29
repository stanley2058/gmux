//! Colors for terminals that cannot show 24-bit ones.
//!
//! Frames carry the colors programs asked for. Only the client knows its
//! terminal, so it replaces what that terminal cannot show just before writing.

use std::io::Write;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ColorDepth {
    TrueColor,
    Ansi256,
    Ansi16,
}

impl ColorDepth {
    pub(super) fn detect() -> Self {
        Self::from_env(|name| std::env::var(name).ok())
    }

    /// Colors stay as they are unless the terminal is known to lack them: many
    /// that have them don't say so, for example over SSH.
    fn from_env(env: impl Fn(&str) -> Option<String>) -> Self {
        let declared = env("COLORTERM").unwrap_or_default();
        if declared.eq_ignore_ascii_case("truecolor") || declared.eq_ignore_ascii_case("24bit") {
            return Self::TrueColor;
        }
        let term = env("TERM").unwrap_or_default();
        if env("TMUX").is_some() || term.starts_with("tmux") || term.ends_with("-direct") {
            // Tmux adapts colors to its own terminal.
            return Self::TrueColor;
        }
        let few_colors = ["linux", "ansi", "dumb", "cygwin", "screen", "xterm-color"]
            .contains(&term.as_str())
            || [
                "vt1", "vt2", "vt3", "vt4", "vt5", "eterm", "con80", "wsvt25",
            ]
            .iter()
            .any(|prefix| term.starts_with(prefix))
            || ["-8color", "-16color", "-88color", "-mono"]
                .iter()
                .any(|suffix| term.ends_with(suffix));
        if few_colors {
            return Self::Ansi16;
        }
        let palette_only = env("TERM_PROGRAM").as_deref() == Some("Apple_Terminal")
            || term.starts_with("screen")
            || term.starts_with("rxvt");
        if palette_only {
            Self::Ansi256
        } else {
            Self::TrueColor
        }
    }

    /// Rewrites the colors in `bytes`, which hold only whole escape sequences.
    pub(super) fn adapt(self, bytes: Vec<u8>) -> Vec<u8> {
        if self == Self::TrueColor {
            return bytes;
        }
        let mut out = Vec::with_capacity(bytes.len());
        let mut rest = bytes.as_slice();
        while let Some(start) = rest.windows(2).position(|pair| pair == b"\x1b[") {
            let (before, sequence) = rest.split_at(start);
            out.extend_from_slice(before);
            let parameters = &sequence[2..];
            let len = parameters
                .iter()
                .take_while(|byte| matches!(byte, b'0'..=b';'))
                .count();
            if parameters.get(len) == Some(&b'm') {
                self.write_sgr(&parameters[..len], &mut out);
                rest = &parameters[len + 1..];
            } else {
                out.extend_from_slice(b"\x1b[");
                rest = parameters;
            }
        }
        out.extend_from_slice(rest);
        out
    }

    fn write_sgr(self, parameters: &[u8], out: &mut Vec<u8>) {
        let start = out.len();
        out.extend_from_slice(b"\x1b[");
        let first = out.len();
        let mut fields = parameters.split(|byte| *byte == b';');
        while let Some(field) = fields.next() {
            let mut parts = field.split(|byte| *byte == b':');
            let target = match parts.next() {
                Some(b"38") => 38,
                Some(b"48") => 48,
                Some(b"58") => 58,
                _ => {
                    separate(out, first);
                    out.extend_from_slice(field);
                    continue;
                }
            };
            let color = if field.contains(&b':') {
                let values: Vec<_> = parts.map(number).collect();
                match values[..] {
                    [5, index] => Color::Indexed(index as u8),
                    // The colon form has room for a color space.
                    [2, r, g, b] | [2, _, r, g, b, ..] => Color::Rgb([r, g, b]),
                    _ => continue,
                }
            } else {
                let mut value = || fields.next().map_or(0, number);
                match value() {
                    5 => Color::Indexed(value() as u8),
                    2 => Color::Rgb([value(), value(), value()]),
                    _ => continue,
                }
            };
            self.write_color(target, color, first, out);
        }
        // Without parameters left this would reset everything instead.
        if out.len() == first && !parameters.is_empty() {
            out.truncate(start);
        } else {
            out.push(b'm');
        }
    }

    fn write_color(self, target: u8, color: Color, first: usize, out: &mut Vec<u8>) {
        if self == Self::Ansi16 {
            // Underline colors came long after terminals like these.
            if target == 58 {
                return;
            }
            let index = match color {
                Color::Indexed(index) if index < 16 => index,
                Color::Indexed(index) => nearest(palette_color(index), 0..16),
                Color::Rgb(color) => nearest(color, 0..16),
            };
            let base = match (target, index < 8) {
                (38, true) => 30,
                (38, false) => 90 - 8,
                (_, true) => 40,
                (_, false) => 100 - 8,
            };
            separate(out, first);
            let _ = write!(out, "{}", base + index);
            return;
        }
        let index = match color {
            Color::Indexed(index) => index,
            // The first 16 differ between themes.
            Color::Rgb(color) => nearest(color, 16..256),
        };
        separate(out, first);
        let _ = write!(out, "{target};5;{index}");
    }
}

#[derive(Clone, Copy)]
enum Color {
    Indexed(u8),
    Rgb([u32; 3]),
}

fn separate(out: &mut Vec<u8>, first: usize) {
    if out.len() > first {
        out.push(b';');
    }
}

fn number(digits: &[u8]) -> u32 {
    std::str::from_utf8(digits)
        .ok()
        .and_then(|digits| digits.parse().ok())
        .unwrap_or(0)
        .min(255)
}

fn palette_color(index: u8) -> [u32; 3] {
    const NAMED: [[u32; 3]; 16] = [
        [0, 0, 0],
        [205, 0, 0],
        [0, 205, 0],
        [205, 205, 0],
        [0, 0, 238],
        [205, 0, 205],
        [0, 205, 205],
        [229, 229, 229],
        [127, 127, 127],
        [255, 0, 0],
        [0, 255, 0],
        [255, 255, 0],
        [92, 92, 255],
        [255, 0, 255],
        [0, 255, 255],
        [255, 255, 255],
    ];
    match index {
        0..16 => NAMED[usize::from(index)],
        16..232 => {
            let index = u32::from(index - 16);
            [index / 36, index / 6 % 6, index % 6].map(|level| match level {
                0 => 0,
                level => 55 + 40 * level,
            })
        }
        232.. => [8 + 10 * u32::from(index - 232); 3],
    }
}

fn nearest(color: [u32; 3], candidates: std::ops::Range<u16>) -> u8 {
    // The eye is most sensitive to green and least to blue.
    let distance = |index: u8| -> u32 {
        palette_color(index)
            .into_iter()
            .zip(color)
            .zip([3, 6, 1])
            .map(|((candidate, wanted), weight)| weight * candidate.abs_diff(wanted).pow(2))
            .sum()
    };
    candidates
        .map(|index| index as u8)
        .min_by_key(|index| distance(*index))
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn depth(env: &[(&str, &str)]) -> ColorDepth {
        ColorDepth::from_env(|name| {
            env.iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value.to_string())
        })
    }

    #[test]
    fn terminals_keep_true_color_unless_known_to_lack_it() {
        for term in [
            "xterm-kitty",
            "xterm-ghostty",
            "wezterm",
            "foot",
            "foot-direct",
            "alacritty",
            "contour",
            "xterm-256color",
            "xterm",
            "st-256color",
            "tmux-256color",
            "konsole-256color",
            "something-new",
            "",
        ] {
            assert_eq!(depth(&[("TERM", term)]), ColorDepth::TrueColor, "{term}");
        }
        for (term, expected) in [
            ("linux", ColorDepth::Ansi16),
            ("vt220", ColorDepth::Ansi16),
            ("screen", ColorDepth::Ansi16),
            ("xterm-16color", ColorDepth::Ansi16),
            ("screen-256color", ColorDepth::Ansi256),
            ("rxvt-unicode-256color", ColorDepth::Ansi256),
        ] {
            assert_eq!(depth(&[("TERM", term)]), expected, "{term}");
            let declared = [("TERM", term), ("COLORTERM", "truecolor")];
            assert_eq!(depth(&declared), ColorDepth::TrueColor, "{term}");
        }
        let apple = [
            ("TERM", "xterm-256color"),
            ("TERM_PROGRAM", "Apple_Terminal"),
        ];
        assert_eq!(depth(&apple), ColorDepth::Ansi256);
        let screen_in_tmux = [("TERM", "screen-256color"), ("TMUX", "/tmp/tmux")];
        assert_eq!(depth(&screen_in_tmux), ColorDepth::TrueColor);
    }

    #[test]
    fn colors_are_replaced_and_everything_else_is_kept() {
        let adapt = |depth: ColorDepth, text: &str| {
            String::from_utf8(depth.adapt(text.as_bytes().to_vec())).unwrap()
        };
        let styled = "\x1b[1;38;2;255;0;0;48;5;21;4:3;58:2::0:255:0mhi\x1b[m\x1b[2;3H\
                      \x1b]8;;http://x/[38;2;1;2;3m\x1b\\漢\x1b[58:5:9m!\x1b[?25l\x1b[0;7m";
        assert_eq!(adapt(ColorDepth::TrueColor, styled), styled);
        assert_eq!(
            adapt(ColorDepth::Ansi256, styled),
            "\x1b[1;38;5;196;48;5;21;4:3;58;5;46mhi\x1b[m\x1b[2;3H\
             \x1b]8;;http://x/[38;2;1;2;3m\x1b\\漢\x1b[58;5;9m!\x1b[?25l\x1b[0;7m"
        );
        assert_eq!(
            adapt(ColorDepth::Ansi16, styled),
            "\x1b[1;91;44;4:3mhi\x1b[m\x1b[2;3H\
             \x1b]8;;http://x/[38;2;1;2;3m\x1b\\漢!\x1b[?25l\x1b[0;7m"
        );
        assert_eq!(
            adapt(ColorDepth::Ansi16, "\x1b[38;5;2;48;5;12m"),
            "\x1b[32;104m"
        );
        assert_eq!(adapt(ColorDepth::Ansi16, "\x1b[38;2"), "\x1b[38;2");
    }

    #[test]
    fn palette_colors_map_to_themselves() {
        for index in 16..=255u8 {
            let found = nearest(palette_color(index), 16..256);
            assert_eq!(palette_color(found), palette_color(index));
        }
        assert_eq!(nearest([30, 30, 46], 16..256), 234);
        assert_eq!(nearest([30, 30, 46], 0..16), 0);
    }
}
