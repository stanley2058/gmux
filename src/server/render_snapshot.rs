use std::sync::Arc;
use std::time::Instant;

use crate::protocol::{CellData, CursorState, FrameData, FrameRow};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ServerRenderDebug {
    pub(crate) render_us: Option<u64>,
    pub(crate) frame_build_us: Option<u64>,
}

#[derive(Clone, Debug)]
pub(crate) struct AppFrameSnapshot {
    pub(crate) generation: u64,
    pub(crate) active_client_id: u64,
    pub(crate) active_size: (u16, u16),
    pub(crate) frame: Arc<FrameData>,
    pub(crate) created_at: Instant,
    pub(crate) debug: ServerRenderDebug,
}

impl AppFrameSnapshot {
    pub(crate) fn new(
        generation: u64,
        active_client_id: u64,
        frame: FrameData,
        debug: ServerRenderDebug,
    ) -> Self {
        let active_size = (frame.width, frame.height);
        Self {
            generation,
            active_client_id,
            active_size,
            frame: Arc::new(frame),
            created_at: Instant::now(),
            debug,
        }
    }
}

pub(crate) fn fit_frame_to_client_size(
    frame: &Arc<FrameData>,
    cols: u16,
    rows: u16,
) -> Arc<FrameData> {
    if frame.width == cols && frame.height == rows {
        return frame.clone();
    }

    let blank = CellData::plain(" ");
    let blank_row = FrameRow::new(vec![blank.clone(); usize::from(cols)]);

    let mut hyperlinks = Vec::<String>::new();
    let mut hyperlink_remap = vec![None; frame.hyperlinks.len()];
    let mut fitted_rows = Vec::with_capacity(usize::from(rows));
    for row in frame.rows.iter().take(usize::from(rows)) {
        let mut cells = Vec::with_capacity(usize::from(cols));
        for cell in row.iter().take(usize::from(cols)) {
            let mut cell = cell.clone();
            cell.hyperlink = cell.hyperlink.and_then(|index| {
                let index = usize::try_from(index).ok()?;
                let uri = frame.hyperlinks.get(index)?;
                Some(*hyperlink_remap[index].get_or_insert_with(|| {
                    let next = hyperlinks.len() as u32;
                    hyperlinks.push(uri.clone());
                    next
                }))
            });
            cells.push(cell);
        }
        cells.resize(usize::from(cols), blank.clone());
        fitted_rows.push(FrameRow::new(cells));
    }
    fitted_rows.resize(usize::from(rows), blank_row);

    Arc::new(FrameData {
        rows: fitted_rows,
        width: cols,
        height: rows,
        cursor: fit_cursor(frame.cursor.as_ref(), cols, rows),
        hyperlinks,
    })
}

fn fit_cursor(cursor: Option<&CursorState>, cols: u16, rows: u16) -> Option<CursorState> {
    cursor
        .filter(|cursor| cursor.x < cols && cursor.y < rows)
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{CellData, CursorState, FrameData};

    fn frame(width: u16, height: u16, symbols: &[&str]) -> FrameData {
        FrameData::from_cells(
            symbols
                .iter()
                .map(|symbol| CellData::plain(symbol))
                .collect(),
            width,
            height,
        )
    }

    #[test]
    fn fit_frame_clips_smaller_clients() {
        let mut frame = frame(3, 2, &["a", "b", "c", "d", "e", "f"]);
        frame.cursor = Some(CursorState {
            x: 2,
            y: 1,
            visible: true,
            shape: 0,
        });

        let fitted = fit_frame_to_client_size(&Arc::new(frame), 2, 1);

        assert_eq!(fitted.width, 2);
        assert_eq!(fitted.height, 1);
        assert_eq!(
            fitted
                .cells()
                .map(|cell| cell.symbol.as_str())
                .collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(fitted.cursor, None);
    }

    #[test]
    fn fit_frame_pads_larger_clients() {
        let frame = frame(2, 1, &["a", "b"]);

        let fitted = fit_frame_to_client_size(&Arc::new(frame), 3, 2);

        assert_eq!(fitted.width, 3);
        assert_eq!(fitted.height, 2);
        assert_eq!(
            fitted
                .cells()
                .map(|cell| cell.symbol.as_str())
                .collect::<Vec<_>>(),
            ["a", "b", " ", " ", " ", " "]
        );
    }

    #[test]
    fn fit_frame_remaps_visible_hyperlinks() {
        let mut frame = frame(3, 1, &["a", "b", "c"]);
        frame.hyperlinks = vec!["hidden".to_owned(), "visible".to_owned()];
        frame.cell_mut(0, 0).hyperlink = Some(0);
        frame.cell_mut(1, 0).hyperlink = Some(1);
        let frame = Arc::new(frame);

        let fitted = fit_frame_to_client_size(&frame, 2, 1);

        assert_eq!(fitted.hyperlinks, vec!["hidden", "visible"]);
        assert_eq!(fitted.cell(0, 0).hyperlink, Some(0));
        assert_eq!(fitted.cell(1, 0).hyperlink, Some(1));

        let fitted = fit_frame_to_client_size(&frame, 1, 1);

        assert_eq!(fitted.hyperlinks, vec!["hidden"]);
        assert_eq!(fitted.cell(0, 0).hyperlink, Some(0));
    }
}
