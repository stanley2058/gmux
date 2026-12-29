//! Rendered frames and the row updates that carry them to semantic clients.

use std::ops::Deref;
use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::{CellData, CursorState, FrameDebugTiming};

/// One frame row. Rows are shared between frames, so cloning a frame costs one
/// reference count per row and an unchanged row is recognized by its pointer.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FrameRow(Arc<Vec<CellData>>);

impl FrameRow {
    pub fn new(cells: Vec<CellData>) -> Self {
        Self(Arc::new(cells))
    }

    /// Mutable access that copies the row first when another frame shares it.
    pub fn cells_mut(&mut self) -> &mut [CellData] {
        Arc::make_mut(&mut self.0).as_mut_slice()
    }
}

impl Deref for FrameRow {
    type Target = [CellData];

    fn deref(&self) -> &[CellData] {
        &self.0
    }
}

impl Serialize for FrameRow {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.as_slice().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for FrameRow {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::deserialize(deserializer).map(Self::new)
    }
}

/// A complete rendered frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameData {
    /// `height` rows of `width` cells each.
    pub rows: Vec<FrameRow>,
    /// Frame width in columns.
    pub width: u16,
    /// Frame height in rows.
    pub height: u16,
    /// Cursor state for this frame, if applicable.
    pub cursor: Option<CursorState>,
    /// OSC 8 hyperlink URIs referenced by cells.
    pub hyperlinks: Vec<String>,
}

impl FrameData {
    #[cfg(test)]
    pub fn cell(&self, x: u16, y: u16) -> &CellData {
        &self.rows[usize::from(y)][usize::from(x)]
    }

    #[cfg(test)]
    pub fn cells(&self) -> impl Iterator<Item = &CellData> {
        self.rows.iter().flat_map(|row| row.iter())
    }

    /// Builds a frame from cells in row-major order.
    #[cfg(test)]
    pub fn from_cells(cells: Vec<CellData>, width: u16, height: u16) -> Self {
        assert_eq!(cells.len(), usize::from(width) * usize::from(height));
        Self {
            rows: cells
                .chunks(usize::from(width).max(1))
                .map(|row| FrameRow::new(row.to_vec()))
                .collect(),
            width,
            height,
            cursor: None,
            hyperlinks: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn with_cursor(mut self, cursor: CursorState) -> Self {
        self.cursor = Some(cursor);
        self
    }

    #[cfg(test)]
    pub fn cell_mut(&mut self, x: u16, y: u16) -> &mut CellData {
        &mut self.rows[usize::from(y)].cells_mut()[usize::from(x)]
    }
}

/// Rows that changed since the frame a semantic client already has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameUpdate {
    /// Per-connection sequence number of the frame this update produces.
    pub seq: u64,
    /// Frame this update applies to. `None` carries every row.
    pub base_seq: Option<u64>,
    /// Frame width in columns.
    pub width: u16,
    /// Frame height in rows.
    pub height: u16,
    /// Replaced rows.
    pub rows: Vec<FrameRowUpdate>,
    /// Cursor state for this frame, if applicable.
    pub cursor: Option<CursorState>,
    /// OSC 8 hyperlink URIs referenced by every row of the frame.
    pub hyperlinks: Vec<String>,
    /// Kitty graphics protocol bytes to apply after the text frame.
    pub graphics: Vec<u8>,
    /// Whether the client shows Kitty images once `graphics` is applied.
    pub images_shown: bool,
    /// Optional timing metadata for client debug overlays.
    pub debug_timing: Option<FrameDebugTiming>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrameRowUpdate {
    pub y: u16,
    pub cells: FrameRow,
}

/// The client no longer has the frame an update was based on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameOutOfSync;

impl FrameUpdate {
    /// Describes `frame` relative to `base`, or in full when `base` cannot be
    /// updated in place.
    pub fn new(seq: u64, base: Option<(u64, &FrameData)>, frame: &FrameData) -> Self {
        let base =
            base.filter(|(_, base)| (base.width, base.height) == (frame.width, frame.height));
        let rows = (0..frame.height)
            .zip(&frame.rows)
            .filter(|(y, row)| {
                base.and_then(|(_, base)| base.rows.get(usize::from(*y))) != Some(*row)
            })
            .map(|(y, row)| FrameRowUpdate {
                y,
                cells: row.clone(),
            })
            .collect();
        Self {
            seq,
            base_seq: base.map(|(seq, _)| seq),
            width: frame.width,
            height: frame.height,
            rows,
            cursor: frame.cursor.clone(),
            hyperlinks: frame.hyperlinks.clone(),
            graphics: Vec::new(),
            images_shown: false,
            debug_timing: None,
        }
    }

    /// Produces the frame this update describes.
    pub fn apply(&self, base: Option<(u64, &FrameData)>) -> Result<FrameData, FrameOutOfSync> {
        let height = usize::from(self.height);
        let mut rows = match self.base_seq {
            Some(base_seq) => {
                let (_, base) = base
                    .filter(|(seq, base)| {
                        *seq == base_seq && (base.width, base.height) == (self.width, self.height)
                    })
                    .ok_or(FrameOutOfSync)?;
                base.rows.clone()
            }
            None if self.rows.len() == height => vec![FrameRow::default(); height],
            None => return Err(FrameOutOfSync),
        };
        for update in &self.rows {
            let row = rows
                .get_mut(usize::from(update.y))
                .filter(|_| update.cells.len() == usize::from(self.width))
                .ok_or(FrameOutOfSync)?;
            *row = update.cells.clone();
        }
        if rows.iter().any(|row| row.len() != usize::from(self.width)) {
            return Err(FrameOutOfSync);
        }
        Ok(FrameData {
            rows,
            width: self.width,
            height: self.height,
            cursor: self.cursor.clone(),
            hyperlinks: self.hyperlinks.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(rows: &[&str]) -> FrameData {
        let cells = rows
            .iter()
            .flat_map(|row| row.chars())
            .map(|ch| CellData::plain(&ch.to_string()))
            .collect();
        FrameData::from_cells(cells, rows[0].len() as u16, rows.len() as u16)
    }

    #[test]
    fn update_carries_only_changed_rows() {
        let first = frame(&["abc", "def", "ghi"]);
        let full = FrameUpdate::new(1, None, &first);
        assert_eq!((full.base_seq, full.rows.len()), (None, 3));
        assert_eq!(full.apply(None), Ok(first.clone()));

        let mut second = first.clone();
        second.cell_mut(1, 1).symbol = "X".into();
        let update = FrameUpdate::new(2, Some((1, &first)), &second);
        assert_eq!(update.base_seq, Some(1));
        assert_eq!(update.rows.iter().map(|row| row.y).collect::<Vec<_>>(), [1]);
        assert_eq!(update.apply(Some((1, &first))), Ok(second));
    }

    #[test]
    fn resized_frame_is_sent_in_full() {
        let update = FrameUpdate::new(2, Some((1, &frame(&["abc"]))), &frame(&["ab", "cd"]));
        assert_eq!((update.base_seq, update.rows.len()), (None, 2));
    }

    #[test]
    fn update_is_rejected_without_its_base() {
        let first = frame(&["abc", "def"]);
        let mut second = first.clone();
        second.cell_mut(0, 0).symbol = "X".into();
        let update = FrameUpdate::new(3, Some((2, &first)), &second);

        assert_eq!(update.apply(None), Err(FrameOutOfSync));
        assert_eq!(update.apply(Some((1, &first))), Err(FrameOutOfSync));
        assert_eq!(
            update.apply(Some((2, &frame(&["ab", "cd"])))),
            Err(FrameOutOfSync)
        );
    }

    #[test]
    fn malformed_updates_are_rejected() {
        let first = frame(&["abc", "def"]);
        let mut missing_row = FrameUpdate::new(1, None, &first);
        missing_row.rows.pop();
        assert_eq!(missing_row.apply(None), Err(FrameOutOfSync));

        let mut duplicate_row = FrameUpdate::new(1, None, &first);
        duplicate_row.rows[1].y = 0;
        assert_eq!(duplicate_row.apply(None), Err(FrameOutOfSync));

        let mut short_row = FrameUpdate::new(1, None, &first);
        short_row.rows[0].cells = FrameRow::new(vec![CellData::plain("a")]);
        assert_eq!(short_row.apply(None), Err(FrameOutOfSync));
    }
}
