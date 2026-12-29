//! Ready-made arrangements of a tab's panes, as in tmux's `select-layout`.

use ratatui::layout::Direction;
use serde::{Deserialize, Serialize};

use super::{Node, PaneId, TileLayout};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PresetLayout {
    EvenHorizontal,
    EvenVertical,
    MainVertical,
    Tiled,
}

impl PresetLayout {
    pub const NAMES: [(&'static str, Self); 4] = [
        ("even-horizontal", Self::EvenHorizontal),
        ("even-vertical", Self::EvenVertical),
        ("main-vertical", Self::MainVertical),
        ("tiled", Self::Tiled),
    ];

    pub fn from_name(name: &str) -> Option<Self> {
        Self::NAMES
            .iter()
            .find_map(|(known, preset)| (*known == name).then_some(*preset))
    }
}

impl TileLayout {
    /// Rearrange the panes, keeping their order and the focus.
    pub fn apply_preset(&mut self, preset: PresetLayout) {
        let panes = self.pane_ids().into_iter().map(Node::Pane).collect();
        let root = match preset {
            PresetLayout::EvenHorizontal => evenly(Direction::Horizontal, panes),
            PresetLayout::EvenVertical => evenly(Direction::Vertical, panes),
            PresetLayout::MainVertical => main_vertical(panes),
            PresetLayout::Tiled => tiled(panes),
        };
        if let Some(root) = root {
            self.root = root;
        }
    }

    /// Put an existing pane next to `target` and focus it.
    pub fn insert_pane(&mut self, target: PaneId, direction: Direction, pane: PaneId) -> bool {
        let ids = self.pane_ids();
        if !ids.contains(&target) || ids.contains(&pane) {
            return false;
        }
        let root = std::mem::replace(&mut self.root, Node::Pane(target));
        self.root = super::split_at(root, target, direction, pane);
        self.focus = pane;
        true
    }
}

fn evenly(direction: Direction, nodes: Vec<Node>) -> Option<Node> {
    let mut placed = 0.0;
    nodes.into_iter().rev().reduce(|rest, node| {
        placed += 1.0;
        Node::Split {
            direction,
            ratio: 1.0 / (placed + 1.0),
            first: Box::new(node),
            second: Box::new(rest),
        }
    })
}

fn main_vertical(mut panes: Vec<Node>) -> Option<Node> {
    if panes.is_empty() {
        return None;
    }
    let main = panes.remove(0);
    Some(match evenly(Direction::Vertical, panes) {
        Some(rest) => Node::Split {
            direction: Direction::Horizontal,
            ratio: 0.5,
            first: Box::new(main),
            second: Box::new(rest),
        },
        None => main,
    })
}

fn tiled(panes: Vec<Node>) -> Option<Node> {
    let (mut rows, mut columns) = (1, 1);
    while rows * columns < panes.len() {
        rows += 1;
        if rows * columns < panes.len() {
            columns += 1;
        }
    }
    let mut panes = panes.into_iter();
    let rows = std::iter::from_fn(|| {
        evenly(
            Direction::Horizontal,
            panes.by_ref().take(columns).collect(),
        )
    })
    .collect();
    evenly(Direction::Vertical, rows)
}

#[cfg(test)]
mod tests {
    use ratatui::layout::Rect;

    use super::*;

    fn arranged(count: usize, preset: PresetLayout) -> Vec<Rect> {
        let (mut layout, _) = TileLayout::new();
        for _ in 1..count {
            layout.split_focused(Direction::Horizontal);
        }
        let ids = layout.pane_ids();
        layout.apply_preset(preset);
        assert_eq!(layout.pane_ids(), ids);
        layout
            .panes(Rect::new(0, 0, 120, 60))
            .into_iter()
            .map(|pane| pane.rect)
            .collect()
    }

    #[test]
    fn even_presets_give_every_pane_the_same_share() {
        for (index, rect) in arranged(4, PresetLayout::EvenHorizontal)
            .into_iter()
            .enumerate()
        {
            assert_eq!(rect, Rect::new(index as u16 * 30, 0, 30, 60));
        }
        for (index, rect) in arranged(3, PresetLayout::EvenVertical)
            .into_iter()
            .enumerate()
        {
            assert_eq!(rect, Rect::new(0, index as u16 * 20, 120, 20));
        }
    }

    #[test]
    fn main_vertical_gives_the_first_pane_the_left_half() {
        assert_eq!(
            arranged(3, PresetLayout::MainVertical),
            [
                Rect::new(0, 0, 60, 60),
                Rect::new(60, 0, 60, 30),
                Rect::new(60, 30, 60, 30),
            ]
        );
    }

    #[test]
    fn tiled_fills_rows_and_widens_the_last_one() {
        assert_eq!(
            arranged(5, PresetLayout::Tiled),
            [
                Rect::new(0, 0, 60, 20),
                Rect::new(60, 0, 60, 20),
                Rect::new(0, 20, 60, 20),
                Rect::new(60, 20, 60, 20),
                Rect::new(0, 40, 120, 20),
            ]
        );
    }

    #[test]
    fn presets_leave_a_single_pane_alone() {
        for (_, preset) in PresetLayout::NAMES {
            assert_eq!(arranged(1, preset), [Rect::new(0, 0, 120, 60)]);
        }
    }

    #[test]
    fn insert_pane_splits_the_target() {
        let (mut layout, first) = TileLayout::new();
        let second = layout.split_focused(Direction::Horizontal);
        let moved = PaneId::alloc();
        assert!(layout.insert_pane(first, Direction::Vertical, moved));
        assert_eq!(layout.pane_ids(), [first, moved, second]);
        assert_eq!(layout.focused(), moved);
        assert!(!layout.insert_pane(first, Direction::Vertical, second));
        assert!(!layout.insert_pane(PaneId::alloc(), Direction::Vertical, PaneId::alloc()));
    }
}
