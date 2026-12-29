#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TerminalTheme {
    pub foreground: Option<RgbColor>,
    pub background: Option<RgbColor>,
    pub cursor: Option<RgbColor>,
    pub palette: [Option<RgbColor>; NAMED_COLORS],
    /// What the terminal said, for when it does not tell its background.
    pub reported_appearance: Option<Appearance>,
}

/// The palette colors that themes change.
pub const NAMED_COLORS: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Appearance {
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DefaultColorKind {
    Foreground,
    Background,
    Cursor,
    /// Less than [`NAMED_COLORS`].
    Palette(u8),
}

const COLOR_QUERY: &str = "\x1b]10;?\x1b\\\x1b]11;?\x1b\\\
    \x1b]4;0;?;1;?;2;?;3;?;4;?;5;?;6;?;7;?;8;?;9;?;10;?;11;?;12;?;13;?;14;?;15;?\x1b\\";
const CURSOR_COLOR_QUERY: &str = "\x1b]12;?\x1b\\";

/// Asks the terminal to say when it switches between light and dark.
pub const ENABLE_APPEARANCE_REPORTS: &[u8] = b"\x1b[?2031h";
pub const DISABLE_APPEARANCE_REPORTS: &[u8] = b"\x1b[?2031l";

/// Asks the terminal for its colors. While gmux shows a program's cursor color,
/// that is what the terminal would answer, so it is not asked for.
pub fn color_query(cursor_color_changed: bool) -> String {
    let cursor = if cursor_color_changed {
        ""
    } else {
        CURSOR_COLOR_QUERY
    };
    format!("{COLOR_QUERY}{cursor}")
}

impl TerminalTheme {
    pub fn with_color(mut self, kind: DefaultColorKind, color: RgbColor) -> Self {
        match kind {
            DefaultColorKind::Foreground => self.foreground = Some(color),
            DefaultColorKind::Background => self.background = Some(color),
            DefaultColorKind::Cursor => self.cursor = Some(color),
            DefaultColorKind::Palette(index) => {
                if let Some(entry) = self.palette.get_mut(usize::from(index)) {
                    *entry = Some(color);
                }
            }
        }
        self
    }

    pub fn is_empty(self) -> bool {
        self == Self::default()
    }

    /// Whether programs should use colors for a light or a dark background.
    pub fn appearance(self) -> Option<Appearance> {
        let Some(RgbColor { r, g, b }) = self.background else {
            return self.reported_appearance;
        };
        let luma = 299 * u32::from(r) + 587 * u32::from(g) + 114 * u32::from(b);
        Some(if luma > 127_500 {
            Appearance::Light
        } else {
            Appearance::Dark
        })
    }
}

pub fn parse_default_color_response(sequence: &str) -> Option<(DefaultColorKind, RgbColor)> {
    let body = sequence.strip_prefix("\x1b]")?;
    let body = body
        .strip_suffix("\x1b\\")
        .or_else(|| body.strip_suffix('\u{7}'))?;
    let (command, value) = body.split_once(';')?;
    if command == "4" {
        let (index, value) = value.split_once(';')?;
        let index = index
            .parse()
            .ok()
            .filter(|index| usize::from(*index) < NAMED_COLORS)?;
        return Some((DefaultColorKind::Palette(index), parse_rgb_color(value)?));
    }
    let kind = match command {
        "10" => DefaultColorKind::Foreground,
        "11" => DefaultColorKind::Background,
        "12" => DefaultColorKind::Cursor,
        _ => return None,
    };
    Some((kind, parse_rgb_color(value)?))
}

/// Parses the report that [`ENABLE_APPEARANCE_REPORTS`] asks for.
pub fn parse_appearance_report(sequence: &str) -> Option<Appearance> {
    match sequence {
        "\x1b[?997;1n" => Some(Appearance::Dark),
        "\x1b[?997;2n" => Some(Appearance::Light),
        _ => None,
    }
}

fn parse_rgb_color(value: &str) -> Option<RgbColor> {
    if let Some(rgb) = value.strip_prefix("rgb:") {
        let mut parts = rgb.split('/');
        let color = RgbColor {
            r: parse_hex_component(parts.next()?)?,
            g: parse_hex_component(parts.next()?)?,
            b: parse_hex_component(parts.next()?)?,
        };
        return parts.next().is_none().then_some(color);
    }

    if let Some(hex) = value.strip_prefix('#') {
        let digits = hex.len() / 3;
        if !hex.is_ascii() || !matches!(digits, 1..=4) || hex.len() != digits * 3 {
            return None;
        }
        return Some(RgbColor {
            r: parse_hex_component(&hex[..digits])?,
            g: parse_hex_component(&hex[digits..digits * 2])?,
            b: parse_hex_component(&hex[digits * 2..])?,
        });
    }

    None
}

fn parse_hex_component(component: &str) -> Option<u8> {
    if component.is_empty()
        || component.len() > 4
        || !component.chars().all(|ch| ch.is_ascii_hexdigit())
    {
        return None;
    }
    let value = u32::from_str_radix(component, 16).ok()?;
    let max = (1u32 << (component.len() * 4)) - 1;
    Some(((value * 255 + (max / 2)) / max) as u8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_st_terminated_rgb_response() {
        let parsed = parse_default_color_response("\x1b]10;rgb:cccc/dddd/eeee\x1b\\");
        assert_eq!(
            parsed,
            Some((
                DefaultColorKind::Foreground,
                RgbColor {
                    r: 0xcc,
                    g: 0xdd,
                    b: 0xee,
                },
            ))
        );
    }

    #[test]
    fn rejects_hash_response_with_multibyte_characters() {
        assert_eq!(
            parse_default_color_response("\x1b]11;#1\u{597d}23\u{7}"),
            None
        );
    }

    #[test]
    fn parses_bel_terminated_hash_response() {
        let parsed = parse_default_color_response("\x1b]11;#123456\u{7}");
        assert_eq!(
            parsed,
            Some((
                DefaultColorKind::Background,
                RgbColor {
                    r: 0x12,
                    g: 0x34,
                    b: 0x56,
                },
            ))
        );
    }

    #[test]
    fn parses_cursor_and_named_palette_responses() {
        let color = RgbColor { r: 1, g: 2, b: 3 };
        let parsed = |sequence| parse_default_color_response(sequence);
        assert_eq!(
            parsed("\x1b]12;rgb:01/02/03\x07"),
            Some((DefaultColorKind::Cursor, color))
        );
        assert_eq!(
            parsed("\x1b]4;15;rgb:01/02/03\x07"),
            Some((DefaultColorKind::Palette(15), color))
        );
        assert_eq!(parsed("\x1b]4;16;rgb:01/02/03\x07"), None);
        assert_eq!(parsed("\x1b]4;1\x07"), None);
    }

    #[test]
    fn appearance_follows_the_background_over_the_report() {
        let mut theme = TerminalTheme::default();
        assert_eq!(theme.appearance(), None);
        theme.reported_appearance = parse_appearance_report("\x1b[?997;2n");
        assert_eq!(theme.appearance(), Some(Appearance::Light));
        let color = |value| RgbColor {
            r: value,
            g: value,
            b: value,
        };
        theme = theme.with_color(DefaultColorKind::Background, color(0x1e));
        assert_eq!(theme.appearance(), Some(Appearance::Dark));
        theme = theme.with_color(DefaultColorKind::Background, color(0xfa));
        assert_eq!(theme.appearance(), Some(Appearance::Light));
    }

    #[test]
    fn scales_short_hex_components() {
        assert_eq!(parse_hex_component("f"), Some(255));
        assert_eq!(parse_hex_component("80"), Some(128));
        assert_eq!(parse_hex_component("800"), Some(128));
        assert_eq!(parse_hex_component("8000"), Some(128));
    }
}
