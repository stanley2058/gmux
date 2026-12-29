//! Transfers complete screens and scrollback between servers.
//!
//! The manifest is one JSON line with a size limit, so it only carries a short
//! tail of each pane. The complete contents travel in an anonymous file whose
//! descriptor is passed to servers that say they can read it.

use std::fs::File;
use std::io::{self, Write};
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

/// Bounds the memory one handoff may use on top of the live terminals.
const MAX_TOTAL_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PrimaryScreenLayout {
    /// Rows including scrollback. Trailing blank rows are missing from the
    /// replay, and without them the screen would start too far up.
    pub total_rows: usize,
    /// Puts the cursor back after the rows are in place.
    #[serde(alias = "cursor", deserialize_with = "cursor_ansi_or_position")]
    pub cursor_ansi: String,
}

/// Development builds before 0.1.6 sent the zero-based column and row.
fn cursor_ansi_or_position<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<String, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Cursor {
        Ansi(String),
        Position(u32, u32),
    }
    Ok(match Cursor::deserialize(deserializer)? {
        Cursor::Ansi(ansi) => ansi,
        Cursor::Position(column, row) => format!("\x1b[{};{}H", row + 1, column + 1),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PrimaryScreen {
    pub ansi: String,
    /// `None` when the oldest lines were dropped, which leaves the row count
    /// unknown.
    pub layout: Option<PrimaryScreenLayout>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PaneScreens {
    pub primary: Option<PrimaryScreen>,
    pub alternate: Option<String>,
}

/// Position of one pane's contents in the transferred file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct ScreensEntry {
    pub pane_id: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    primary: Option<Range<u64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    primary_layout: Option<PrimaryScreenLayout>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alternate: Option<Range<u64>>,
}

pub(crate) struct ScreensWriter {
    file: File,
    written: u64,
    remaining_bytes: usize,
    remaining_panes: usize,
    entries: Vec<ScreensEntry>,
}

impl ScreensWriter {
    pub fn new(panes: usize) -> io::Result<Self> {
        Ok(Self::with_limit(
            crate::platform::anonymous_file("gmux-handoff")?,
            panes,
            MAX_TOTAL_BYTES,
        ))
    }

    fn with_limit(file: File, panes: usize, max_bytes: usize) -> Self {
        Self {
            file,
            written: 0,
            remaining_bytes: max_bytes,
            remaining_panes: panes,
            entries: Vec::with_capacity(panes),
        }
    }

    pub fn push(&mut self, pane_id: u32, screens: &PaneScreens) -> io::Result<()> {
        // Panes that need less than an equal share leave the rest to later ones.
        let share = self.remaining_bytes / self.remaining_panes.max(1);
        self.remaining_panes = self.remaining_panes.saturating_sub(1);

        let alternate = screens.alternate.as_deref().filter(|ansi| {
            let fits = ansi.len() <= share;
            if !fits {
                tracing::warn!(
                    pane = pane_id,
                    bytes = ansi.len(),
                    "alternate screen is too large to hand off"
                );
            }
            fits
        });
        let share = share - alternate.map_or(0, str::len);
        let mut entry = ScreensEntry {
            pane_id,
            primary: None,
            primary_layout: None,
            alternate: None,
        };
        if let Some(primary) = &screens.primary {
            let tail = recent_lines(&primary.ansi, share);
            if tail.len() == primary.ansi.len() {
                entry.primary_layout = primary.layout.clone();
            } else {
                tracing::warn!(
                    pane = pane_id,
                    bytes = primary.ansi.len(),
                    kept = tail.len(),
                    "dropped the oldest scrollback during handoff"
                );
            }
            entry.primary = Some(self.write(tail)?);
        }
        if let Some(alternate) = alternate {
            entry.alternate = Some(self.write(alternate)?);
        }
        self.entries.push(entry);
        Ok(())
    }

    fn write(&mut self, text: &str) -> io::Result<Range<u64>> {
        self.file.write_all(text.as_bytes())?;
        let start = self.written;
        self.written += text.len() as u64;
        self.remaining_bytes -= text.len();
        Ok(start..self.written)
    }

    pub fn finish(self) -> (File, Vec<ScreensEntry>) {
        (self.file, self.entries)
    }
}

/// The last complete lines of `text` that fit in `max_bytes`.
pub(crate) fn recent_lines(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut start = text.len() - max_bytes;
    while !text.is_char_boundary(start) {
        start += 1;
    }
    match text[start..].find('\n') {
        Some(newline) => &text[start + newline + 1..],
        None => "",
    }
}

/// One pane's contents, read only when its terminal is rebuilt.
#[derive(Debug)]
pub(crate) struct ImportedScreens {
    file: Arc<File>,
    entry: ScreensEntry,
}

impl ImportedScreens {
    pub fn read(&self) -> io::Result<PaneScreens> {
        Ok(PaneScreens {
            primary: self
                .entry
                .primary
                .as_ref()
                .map(|range| {
                    Ok::<_, io::Error>(PrimaryScreen {
                        ansi: self.read_range(range)?,
                        layout: self.entry.primary_layout.clone(),
                    })
                })
                .transpose()?,
            alternate: self
                .entry
                .alternate
                .as_ref()
                .map(|range| self.read_range(range))
                .transpose()?,
        })
    }

    fn read_range(&self, range: &Range<u64>) -> io::Result<String> {
        let mut bytes = vec![0; (range.end - range.start) as usize];
        self.file.read_exact_at(&mut bytes, range.start)?;
        String::from_utf8(bytes).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }
}

pub(crate) fn imported_screens(
    file: File,
    entries: Vec<ScreensEntry>,
) -> io::Result<Vec<ImportedScreens>> {
    let len = file.metadata()?.len();
    let in_file = |range: &Option<Range<u64>>| {
        range
            .as_ref()
            .is_none_or(|range| range.start <= range.end && range.end <= len)
    };
    if !entries
        .iter()
        .all(|entry| in_file(&entry.primary) && in_file(&entry.alternate))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "handoff screen contents are incomplete",
        ));
    }
    let file = Arc::new(file);
    Ok(entries
        .into_iter()
        .map(|entry| ImportedScreens {
            file: file.clone(),
            entry,
        })
        .collect())
}

impl ImportedScreens {
    pub fn pane_id(&self) -> u32 {
        self.entry.pane_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screens(primary: &str, alternate: Option<&str>) -> PaneScreens {
        PaneScreens {
            primary: Some(PrimaryScreen {
                ansi: primary.into(),
                layout: Some(PrimaryScreenLayout {
                    total_rows: 40,
                    cursor_ansi: "\u{1b}[5;4H".into(),
                }),
            }),
            alternate: alternate.map(Into::into),
        }
    }

    fn writer(panes: usize, max_bytes: usize) -> ScreensWriter {
        let file = crate::platform::anonymous_file("gmux-test").unwrap();
        ScreensWriter::with_limit(file, panes, max_bytes)
    }

    #[test]
    fn a_cursor_position_from_a_development_build_is_understood() {
        for (cursor, ansi) in [
            (r#""cursor":[3,4]"#, "\u{1b}[5;4H"),
            (r#""cursor_ansi":"x""#, "x"),
        ] {
            let layout: PrimaryScreenLayout =
                serde_json::from_str(&format!(r#"{{"total_rows":40,{cursor}}}"#)).unwrap();
            assert_eq!(layout.cursor_ansi, ansi);
        }
    }

    #[test]
    fn screens_survive_the_transfer() {
        let first = screens("one\r\n\u{1b}[1mé", None);
        let second = screens("two", Some("editor"));
        let mut writer = writer(2, 1024);
        writer.push(7, &first).unwrap();
        writer.push(9, &second).unwrap();
        let (file, entries) = writer.finish();
        let entries = serde_json::from_str(&serde_json::to_string(&entries).unwrap()).unwrap();

        let imported = imported_screens(file, entries).unwrap();

        assert_eq!(imported[0].pane_id(), 7);
        assert_eq!(imported[0].read().unwrap(), first);
        assert_eq!(imported[1].pane_id(), 9);
        assert_eq!(imported[1].read().unwrap(), second);
    }

    #[test]
    fn oversized_scrollback_keeps_its_recent_lines() {
        let mut writer = writer(2, 24);
        writer.push(1, &screens("a\n", None)).unwrap();
        writer
            .push(2, &screens(&format!("{}\nrecent\n", "x".repeat(40)), None))
            .unwrap();
        let (file, entries) = writer.finish();

        let imported = imported_screens(file, entries).unwrap();

        let primary = imported[1].read().unwrap().primary.unwrap();
        assert_eq!(primary.ansi, "recent\n");
        assert_eq!(primary.layout, None);
        assert_eq!(imported[0].read().unwrap(), screens("a\n", None));
    }

    #[test]
    fn a_shortened_file_is_rejected() {
        let mut writer = writer(1, 1024);
        writer.push(1, &screens("contents", None)).unwrap();
        let (file, entries) = writer.finish();
        file.set_len(3).unwrap();

        assert!(imported_screens(file, entries).is_err());
    }

    #[test]
    fn recent_lines_keeps_whole_lines_and_characters() {
        let text = format!("old\n{}\nrecent\n", "é".repeat(8));
        assert_eq!(recent_lines(&text, 20), "recent\n");
        assert_eq!(recent_lines(&text, 1024), text);
        assert_eq!(recent_lines(&format!("old\n{}", "x".repeat(64)), 12), "");
    }
}
