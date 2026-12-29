//! Moving panes between the tabs of a session.

use std::collections::HashMap;

use ratatui::layout::Direction;

use super::{SessionUiState, Tab};
use crate::layout::{Node, PaneId, TileLayout};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrangeError {
    PaneNotFound,
    PopupPane,
    OnlyPane,
    SamePane,
    DifferentTabs,
    TabHasPopups,
}

impl std::fmt::Display for ArrangeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::PaneNotFound => "pane not found",
            Self::PopupPane => "a popup pane cannot be moved",
            Self::OnlyPane => "the pane is the only one in its tab",
            Self::SamePane => "source and target are the same pane",
            Self::DifferentTabs => "the panes are in different tabs",
            Self::TabHasPopups => "the pane is the last one under a popup",
        })
    }
}

impl SessionUiState {
    fn tab_of_tiled_pane(&self, pane_id: PaneId) -> Result<usize, ArrangeError> {
        let tab_idx = self
            .find_tab_index_for_pane(pane_id)
            .ok_or(ArrangeError::PaneNotFound)?;
        if self.tabs[tab_idx].popup_panes.contains_key(&pane_id) {
            return Err(ArrangeError::PopupPane);
        }
        Ok(tab_idx)
    }

    /// Swap the positions of two panes. Returns their tab.
    pub fn swap_panes(&mut self, first: PaneId, second: PaneId) -> Result<usize, ArrangeError> {
        let tab_idx = self.tab_of_tiled_pane(first)?;
        if first == second {
            return Err(ArrangeError::SamePane);
        }
        if self.tab_of_tiled_pane(second)? != tab_idx {
            return Err(ArrangeError::DifferentTabs);
        }
        let tab = &mut self.tabs[tab_idx];
        tab.layout.swap_panes(first, second);
        tab.zoomed = false;
        Ok(tab_idx)
    }

    /// Move a pane to a new tab at the end. Returns the tab. Leaves the active
    /// tab as it is.
    pub fn break_pane(
        &mut self,
        pane_id: PaneId,
        name: Option<String>,
    ) -> Result<usize, ArrangeError> {
        let source_idx = self.tab_of_tiled_pane(pane_id)?;
        let source = &mut self.tabs[source_idx];
        let Some(pane) = source.take_tiled_pane(pane_id) else {
            return Err(ArrangeError::OnlyPane);
        };
        let tab = Tab {
            custom_name: name,
            number: 0,
            root_pane: pane_id,
            layout: TileLayout::from_saved(Node::Pane(pane_id), pane_id),
            panes: HashMap::from([(pane_id, pane)]),
            popup_panes: HashMap::new(),
            focused_popup: None,
            #[cfg(test)]
            runtimes: source.runtimes.remove_entry(&pane_id).into_iter().collect(),
            zoomed: false,
            synchronized: false,
            last_focused: 0,
            events: source.events.clone(),
            render_notify: source.render_notify.clone(),
            render_dirty: source.render_dirty.clone(),
        };
        self.tabs.push(tab);
        self.renumber_tabs();
        Ok(self.tabs.len() - 1)
    }

    /// Split `target` and put an existing pane in the new half. A tab that
    /// loses its last pane this way is removed. Returns the tab of the target
    /// and the former index of a removed tab.
    pub fn join_pane(
        &mut self,
        pane_id: PaneId,
        target: PaneId,
        direction: Direction,
    ) -> Result<(usize, Option<usize>), ArrangeError> {
        let source_idx = self.tab_of_tiled_pane(pane_id)?;
        let mut target_idx = self.tab_of_tiled_pane(target)?;
        if pane_id == target {
            return Err(ArrangeError::SamePane);
        }

        let source = &mut self.tabs[source_idx];
        #[cfg(test)]
        let runtime = source.runtimes.remove_entry(&pane_id);
        let (pane, removed_tab) = if source.layout.pane_count() > 1 {
            (source.take_tiled_pane(pane_id), None)
        } else if source.popup_panes.is_empty() {
            let mut source = self.tabs.remove(source_idx);
            if source_idx < target_idx {
                target_idx -= 1;
            }
            if source_idx < self.active_tab {
                self.active_tab -= 1;
            } else if source_idx == self.active_tab {
                self.active_tab = target_idx;
            }
            self.renumber_tabs();
            (source.panes.remove(&pane_id), Some(source_idx))
        } else {
            return Err(ArrangeError::TabHasPopups);
        };
        let pane = pane.ok_or(ArrangeError::PaneNotFound)?;

        let tab = &mut self.tabs[target_idx];
        let focused = tab.layout.focused();
        tab.layout.insert_pane(target, direction, pane_id);
        tab.layout.focus_pane(focused);
        tab.panes.insert(pane_id, pane);
        tab.zoomed = false;
        #[cfg(test)]
        tab.runtimes.extend(runtime);
        Ok((target_idx, removed_tab))
    }

    /// The tab that was active before the current one.
    pub fn last_used_tab(&self) -> Option<usize> {
        self.tabs
            .iter()
            .enumerate()
            .filter(|(idx, tab)| *idx != self.active_tab && tab.last_focused > 0)
            .max_by_key(|(_, tab)| tab.last_focused)
            .map(|(idx, _)| idx)
    }

    /// Note that the active tab is in use, for `last_used_tab`.
    pub fn stamp_active_tab(&mut self) {
        let latest = self
            .tabs
            .iter()
            .map(|tab| tab.last_focused)
            .max()
            .unwrap_or(0);
        if let Some(tab) = self.tabs.get_mut(self.active_tab) {
            if tab.last_focused == 0 || tab.last_focused < latest {
                tab.last_focused = latest + 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::Workspace;

    #[test]
    fn break_pane_moves_it_to_a_new_tab_with_its_number() {
        let mut ws = Workspace::test_new("s");
        let first = ws.tabs[0].root_pane;
        let second = ws.test_split(Direction::Horizontal);
        let terminal = ws.terminal_id(first).cloned();

        assert_eq!(ws.break_pane(first, Some("logs".into())), Ok(1));
        assert_eq!(ws.tabs[0].layout.pane_ids(), [second]);
        assert_eq!(ws.tabs[0].root_pane, second);
        assert_eq!(ws.tabs[1].layout.pane_ids(), [first]);
        assert_eq!(ws.tabs[1].custom_name.as_deref(), Some("logs"));
        assert_eq!(ws.tabs[1].number, 2);
        assert_eq!(ws.active_tab, 0);
        assert_eq!(ws.public_pane_number(first), Some(1));
        assert_eq!(ws.terminal_id(first).cloned(), terminal);

        assert_eq!(ws.break_pane(first, None), Err(ArrangeError::OnlyPane));
        assert_eq!(
            ws.break_pane(PaneId::alloc(), None),
            Err(ArrangeError::PaneNotFound)
        );
    }

    #[test]
    fn join_pane_removes_an_emptied_tab() {
        let mut ws = Workspace::test_new("s");
        let first = ws.tabs[0].root_pane;
        ws.test_add_tab(None);
        let second = ws.tabs[1].root_pane;
        ws.test_add_tab(None);
        let third = ws.tabs[2].root_pane;
        ws.active_tab = 2;

        assert_eq!(
            ws.join_pane(first, second, Direction::Vertical),
            Ok((0, Some(0)))
        );
        assert_eq!(ws.tabs.len(), 2);
        assert_eq!(ws.tabs[0].layout.pane_ids(), [second, first]);
        assert_eq!(ws.tabs[0].layout.focused(), second);
        assert_eq!(ws.tabs[1].root_pane, third);
        assert_eq!(ws.active_tab, 1);
        assert_eq!([ws.tabs[0].number, ws.tabs[1].number], [1, 2]);

        // Within a tab it only moves the pane.
        assert_eq!(
            ws.join_pane(second, first, Direction::Horizontal),
            Ok((0, None))
        );
        assert_eq!(ws.tabs[0].layout.pane_ids(), [first, second]);
        assert_eq!(
            ws.join_pane(first, first, Direction::Horizontal),
            Err(ArrangeError::SamePane)
        );
    }

    #[test]
    fn join_pane_follows_the_active_tab_when_it_disappears() {
        let mut ws = Workspace::test_new("s");
        let first = ws.tabs[0].root_pane;
        ws.test_add_tab(None);
        let second = ws.tabs[1].root_pane;
        ws.active_tab = 1;
        assert_eq!(
            ws.join_pane(second, first, Direction::Vertical),
            Ok((0, Some(1)))
        );
        assert_eq!(ws.active_tab, 0);
    }

    #[test]
    fn swap_panes_stays_within_a_tab() {
        let mut ws = Workspace::test_new("s");
        let first = ws.tabs[0].root_pane;
        let second = ws.test_split(Direction::Horizontal);
        ws.test_add_tab(None);
        let other = ws.tabs[1].root_pane;
        assert_eq!(ws.swap_panes(first, second), Ok(0));
        assert_eq!(ws.tabs[0].layout.pane_ids(), [second, first]);
        assert_eq!(
            ws.swap_panes(first, other),
            Err(ArrangeError::DifferentTabs)
        );
        assert_eq!(ws.swap_panes(first, first), Err(ArrangeError::SamePane));
    }

    #[test]
    fn last_used_tab_survives_moved_and_closed_tabs() {
        let mut ws = Workspace::test_new("s");
        ws.test_add_tab(Some("b"));
        ws.test_add_tab(Some("c"));
        ws.stamp_active_tab();
        assert_eq!(ws.last_used_tab(), None);
        for idx in [2, 1] {
            ws.active_tab = idx;
            ws.stamp_active_tab();
            ws.stamp_active_tab();
        }
        assert_eq!(ws.last_used_tab(), Some(2));
        ws.move_tab(2, 0);
        assert_eq!(ws.last_used_tab(), Some(0));
        ws.close_tab(0);
        assert_eq!(ws.last_used_tab(), Some(0));
        assert_eq!(ws.tabs[ws.active_tab].custom_name.as_deref(), Some("b"));
    }
}
