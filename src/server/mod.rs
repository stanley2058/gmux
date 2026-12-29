pub mod autodetect;
pub(crate) const LIVE_HANDOFF_RELAUNCH_REASON: &str =
    "live handoff in progress; relaunch after handoff completes";
pub(crate) mod client_accept;
pub(crate) mod client_outbox;
pub(crate) mod client_transport;
pub(crate) mod clients;
pub(crate) mod clipboard_image;
pub(crate) mod crash_report;
#[cfg(unix)]
pub(crate) mod handoff;
#[cfg(unix)]
pub(crate) mod handoff_popups;
#[cfg(unix)]
pub(crate) mod handoff_screens;
pub mod headless;
pub(crate) mod input_queue;
pub(crate) mod keybindings;
pub(crate) mod notifications;
pub(crate) mod render_snapshot;
pub(crate) mod render_stream;
pub mod socket_paths;
