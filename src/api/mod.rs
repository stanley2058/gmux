pub mod client;
mod event_hub;
pub mod schema;
mod server;
mod status;
mod subscriptions;
mod wait;

pub use event_hub::EventHub;
pub use server::{start_server, start_server_with_capabilities, ServerHandle};
pub use status::{read_runtime_status_at, RuntimeStatus};

use std::path::PathBuf;

use tokio::sync::mpsc;

use crate::api::schema::{Method, Request};

pub const SOCKET_PATH_ENV_VAR: &str = "GMUX_SOCKET_PATH";

pub(crate) fn request_changes_ui(request: &Request) -> bool {
    matches!(
        &request.method,
        Method::ServerReloadConfig(_)
            | Method::TabCreate(_)
            | Method::TabFocus(_)
            | Method::TabRename(_)
            | Method::TabClose(_)
            | Method::PaneSplit(_)
            | Method::PanePopup(_)
            | Method::PaneFocus(_)
            | Method::PaneResize(_)
            | Method::PaneRename(_)
            | Method::PaneClose(_)
            | Method::TabFocusLast(_)
            | Method::TabMove(_)
            | Method::TabLayout(_)
            | Method::TabSynchronize(_)
            | Method::PaneFocusLast(_)
            | Method::PaneZoom(_)
            | Method::PaneSwap(_)
            | Method::PaneJoin(_)
            | Method::PaneBreak(_)
            | Method::BufferSet(_)
            | Method::BufferDelete(_)
    )
}

pub struct ApiRequestMessage {
    pub request: Request,
    pub respond_to: std::sync::mpsc::Sender<String>,
    /// Signals or disconnects once the response reached the client's socket.
    pub response_written: Option<std::sync::mpsc::Receiver<()>>,
}

pub type ApiRequestSender = mpsc::UnboundedSender<ApiRequestMessage>;

pub fn socket_path() -> PathBuf {
    crate::session::active_api_socket_path()
}
