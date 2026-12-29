//! Session persistence — save/restore tabs, layouts, and working directories.
//!
//! Stored at `~/.config/gmux/session.json`.
//! Optional pane screen history is stored separately at `session-history.json`.

mod io;
mod restore;
mod snapshot;
mod writer;

pub(crate) use self::io::keep_session_before_panic_recovery;
pub(crate) use self::io::BACKUP_DIR_NAME;
pub use self::io::{keep_partially_restored_session, load, load_history};
pub use self::restore::restore;
pub use self::restore::RestoreOptions;
#[cfg(unix)]
pub use self::restore::{handoff_pane_aliases, restore_handoff};
pub use self::snapshot::{
    capture, capture_history, capture_unresolved, DirectionSnapshot, LayoutSnapshot,
    SessionHistorySnapshot, SessionSnapshot, TabSnapshot,
};
pub use self::writer::{HistoryUpdate, SessionUpdate, SessionWriter};
