#[cfg(unix)]
use serde::{Deserialize, Serialize};

#[cfg(unix)]
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct HandoffRuntimeState {
    pub pane_id: u32,
    pub child_pid: u32,
    pub rows: u16,
    pub cols: u16,
    pub cell_width_px: u32,
    pub cell_height_px: u32,
    #[serde(default)]
    pub keyboard_protocol_flags: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_protocol_ansi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_state: Option<crate::pane::InputState>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_history_ansi: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_alternate_screen_ansi: Option<String>,
}

#[cfg(unix)]
impl HandoffRuntimeState {
    pub fn with_pane_id(mut self, pane_id: crate::layout::PaneId) -> Self {
        self.pane_id = pane_id.raw();
        self
    }

    /// Adds the shortened screens that fit in the manifest.
    pub fn with_recent_screens(
        mut self,
        screens: &crate::server::handoff_screens::PaneScreens,
    ) -> Self {
        let recent = |ansi: &str, max_bytes| {
            let recent = crate::server::handoff_screens::recent_lines(ansi, max_bytes);
            (!recent.trim().is_empty()).then(|| recent.to_owned())
        };
        self.initial_alternate_screen_ansi = screens.alternate.as_deref().and_then(|ansi| {
            recent(
                ansi,
                crate::server::handoff::MAX_ALT_SCREEN_REPLAY_BYTES_PER_PANE,
            )
        });
        // The receiver replays this on the active screen.
        if screens.alternate.is_none() {
            self.initial_history_ansi = screens.primary.as_ref().and_then(|primary| {
                recent(
                    &primary.ansi,
                    crate::server::handoff::MAX_HISTORY_REPLAY_BYTES_PER_PANE,
                )
            });
        }
        self
    }
}

#[cfg(unix)]
#[derive(Debug)]
pub(crate) struct ImportedHandoffRuntime {
    pub master_fd: std::os::fd::OwnedFd,
    pub state: HandoffRuntimeState,
    /// Complete screen contents. When set, they replace the shortened copies in
    /// `state`.
    pub screens: Option<crate::server::handoff_screens::ImportedScreens>,
}
