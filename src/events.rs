//! Internal app events delivered via channel.
//!
//! Background tasks (PTY child watchers, future hook listeners, etc.) send
//! events to the main loop through this channel. No polling needed.

use crate::layout::PaneId;
/// An event from a background task to the main loop.
#[derive(Debug)]
pub enum AppEvent {
    /// A pane's child process exited.
    PaneDied {
        pane_id: PaneId,
        /// A signal ended it, so the user may not have meant to close the pane.
        interrupted: bool,
    },
    /// The visible pane's foreground program has a new display name.
    ForegroundProgramChanged,
    /// A pane child emitted a valid OSC 52 clipboard write. The main loop
    /// re-emits it through gmux's own clipboard writer.
    ClipboardWrite { content: Vec<u8> },
    /// A program in the pane wants the user's attention.
    PaneAlert {
        pane_id: PaneId,
        alert: crate::pane::PaneAlert,
    },
    /// A copy mode search that was too long for the main loop is done.
    CopySearchFinished(Box<crate::app::copy_search::CopySearchScan>),
    /// Background GitHub release check completed.
    UpdateCheckFinished(crate::update::UpdateCheckResult),
    /// Background self-update installer completed.
    UpdateInstallFinished(crate::update::UpdateInstallResult),
    /// Background navigator directory candidate refresh completed.
    NavigatorDirectoryCandidates {
        request_id: u64,
        candidates: Vec<std::path::PathBuf>,
    },
    /// Background navigator session candidate refresh completed.
    NavigatorSessionCandidates {
        request_id: u64,
        candidates: Vec<crate::app::state::NavigatorSessionCandidate>,
    },
}
