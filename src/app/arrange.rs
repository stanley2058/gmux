//! State changes that rearrange the tabs and panes of the session.

use ratatui::layout::Direction;

use super::state::AppState;
use crate::layout::{PaneId, PresetLayout};
use crate::workspace::{ArrangeError, SessionUiState};

impl AppState {
    fn rearrange<T>(
        &mut self,
        change: impl FnOnce(&mut SessionUiState) -> Result<T, ArrangeError>,
    ) -> Result<T, ArrangeError> {
        let session = self.session_mut().ok_or(ArrangeError::PaneNotFound)?;
        let result = change(session)?;
        self.selection = None;
        self.selection_autoscroll = None;
        self.pane_navigation_bias = None;
        self.mark_session_dirty();
        self.refresh_tab_bar_view();
        Ok(result)
    }

    /// Focus a pane within its tab and set or toggle zoom.
    pub(crate) fn zoom_pane(
        &mut self,
        tab_idx: usize,
        pane_id: PaneId,
        zoomed: Option<bool>,
    ) -> Result<(), ArrangeError> {
        self.rearrange(|session| {
            let tab = session
                .tabs
                .get_mut(tab_idx)
                .ok_or(ArrangeError::PaneNotFound)?;
            if tab.popup_panes.contains_key(&pane_id) {
                return Err(ArrangeError::PopupPane);
            }
            if tab.layout.pane_count() <= 1 {
                return if zoomed == Some(false) {
                    Ok(())
                } else {
                    Err(ArrangeError::OnlyPane)
                };
            }
            let was_zoomed = tab.zoomed && tab.layout.focused() == pane_id;
            tab.focus_pane(pane_id);
            tab.zoomed = zoomed.unwrap_or(!was_zoomed);
            Ok(())
        })
    }

    /// The pane before or after one in layout order, wrapping around.
    pub(crate) fn neighbor_pane(
        &self,
        tab_idx: usize,
        pane_id: PaneId,
        previous: bool,
    ) -> Option<PaneId> {
        let ids = self.session()?.tabs.get(tab_idx)?.layout.pane_ids();
        if ids.len() <= 1 {
            return None;
        }
        let position = ids.iter().position(|id| *id == pane_id)?;
        let step = if previous { ids.len() - 1 } else { 1 };
        Some(ids[(position + step) % ids.len()])
    }

    pub(crate) fn swap_panes(
        &mut self,
        first: PaneId,
        second: PaneId,
    ) -> Result<usize, ArrangeError> {
        self.rearrange(|session| session.swap_panes(first, second))
    }

    pub(crate) fn break_pane(
        &mut self,
        pane_id: PaneId,
        name: Option<String>,
    ) -> Result<usize, ArrangeError> {
        self.rearrange(|session| session.break_pane(pane_id, name))
    }

    /// Move the focused pane to a new tab and go there.
    pub(crate) fn break_focused_pane(&mut self) {
        let Some(pane_id) = self.session().and_then(|session| session.focused_pane_id()) else {
            return;
        };
        if let Ok(tab_idx) = self.break_pane(pane_id, None) {
            self.switch_tab(tab_idx);
        }
    }

    pub(crate) fn join_pane(
        &mut self,
        pane_id: PaneId,
        target: PaneId,
        direction: Direction,
    ) -> Result<(usize, Option<usize>), ArrangeError> {
        self.rearrange(|session| session.join_pane(pane_id, target, direction))
    }

    pub(crate) fn apply_preset_layout(&mut self, tab_idx: usize, preset: PresetLayout) {
        let _ = self.rearrange(|session| {
            if let Some(tab) = session.tabs.get_mut(tab_idx) {
                tab.layout.apply_preset(preset);
                tab.zoomed = false;
            }
            Ok(())
        });
    }

    /// Set or toggle sending keyboard input to every visible pane of a tab.
    pub(crate) fn set_synchronized_input(&mut self, tab_idx: usize, enabled: Option<bool>) {
        if let Some(tab) = self
            .session_mut()
            .and_then(|session| session.tabs.get_mut(tab_idx))
        {
            tab.synchronized = enabled.unwrap_or(!tab.synchronized);
        }
        self.refresh_tab_bar_view();
    }

    pub(crate) fn toggle_synchronized_input(&mut self) {
        if let Some(tab_idx) = self.session().map(|session| session.active_tab) {
            self.set_synchronized_input(tab_idx, None);
        }
    }
}
