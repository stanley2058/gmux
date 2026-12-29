use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::config::WindowSizeConfig;
use crate::protocol::FrameDebugTiming;
use crate::raw_input::RawInputEvent;

#[cfg(test)]
use crate::protocol::RenderEncoding;
use crate::server::client_outbox::ClientWriter;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClientConnectionMode {
    App,
    TerminalAttach { terminal_id: String },
}

pub(crate) type RenderTarget = (
    u64,
    (u16, u16),
    crate::kitty_graphics::HostCellSize,
    bool,
    ClientConnectionMode,
);

/// A connected client tracked by the server.
pub(crate) struct ClientConnection {
    /// Whether this connection is the full app client or a direct terminal attach.
    pub(crate) mode: ClientConnectionMode,
    /// True after the handshake for clients that will switch into direct terminal attach mode.
    pub(crate) pending_terminal_attach: bool,
    /// Set for clients that only watch. Their input, size and theme are ignored.
    pub(crate) read_only: bool,
    /// Whether a read-only client pressed the prefix key last.
    read_only_prefix: bool,
    /// Client-local app keybindings. None means use the server's keybindings.
    pub(crate) keybindings: Option<Box<crate::config::LiveKeybindConfig>>,
    /// The client's terminal size after clamping.
    pub(crate) terminal_size: (u16, u16),
    /// Pixel size of one client terminal cell.
    pub(crate) cell_size: crate::kitty_graphics::HostCellSize,
    /// Last known host terminal default colors for this client.
    pub(crate) host_terminal_theme: crate::terminal_theme::TerminalTheme,
    /// Last reported focus state for this client's outer terminal.
    pub(crate) outer_terminal_focus: Option<bool>,
    /// Stateful parser for app-client input split across transport reads.
    pub(crate) raw_input: crate::raw_input::RawInputFramer,
    /// Monotonic activity stamp used to choose the fallback foreground client.
    pub(crate) last_activity: u64,
    /// Client-local host Kitty graphics cache.
    pub(crate) graphics_cache: crate::kitty_graphics::HostGraphicsCache,
    /// Whether the next graphics frame must clear and rebuild host-side Kitty state.
    pub(crate) graphics_surface_reset_pending: bool,
    /// Pending server-side input timing to attach to the next frame.
    pub(crate) debug_timing: Option<ClientDebugTiming>,
    /// Last host mouse capture mode sent to this client.
    pub(crate) host_mouse_capture_active: Option<bool>,
    /// Last state of the outer terminal this client was told to apply.
    pub(crate) host_state: crate::host_state::HostState,
    /// Temporary files staged from this client's local clipboard image pastes.
    pub(crate) staged_clipboard_files: Vec<PathBuf>,
    /// Channels for sending framed ServerMessage data to the client writer thread.
    pub(crate) writer: Option<ClientWriter>,
}

impl ClientConnection {
    #[cfg(test)]
    pub(crate) fn new(
        terminal_size: (u16, u16),
        cell_size: crate::kitty_graphics::HostCellSize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        outer_terminal_focus: Option<bool>,
        last_activity: u64,
        render_encoding: RenderEncoding,
        writer: Option<ClientWriter>,
    ) -> Self {
        if let Some(writer) = &writer {
            writer.render.set_test_encoding(render_encoding);
        }
        Self::new_with_mode(
            ClientConnectionMode::App,
            None,
            terminal_size,
            cell_size,
            host_terminal_theme,
            outer_terminal_focus,
            last_activity,
            false,
            writer,
        )
    }

    pub(crate) fn new_with_mode(
        mode: ClientConnectionMode,
        keybindings: Option<Box<crate::config::LiveKeybindConfig>>,
        terminal_size: (u16, u16),
        cell_size: crate::kitty_graphics::HostCellSize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        outer_terminal_focus: Option<bool>,
        last_activity: u64,
        pending_terminal_attach: bool,
        writer: Option<ClientWriter>,
    ) -> Self {
        Self {
            mode,
            pending_terminal_attach,
            read_only: false,
            read_only_prefix: false,
            keybindings,
            terminal_size,
            cell_size,
            host_terminal_theme,
            outer_terminal_focus,
            raw_input: crate::raw_input::RawInputFramer::default(),
            last_activity,
            graphics_cache: crate::kitty_graphics::HostGraphicsCache::default(),
            graphics_surface_reset_pending: false,
            debug_timing: None,
            host_mouse_capture_active: None,
            host_state: crate::host_state::HostState::default(),
            staged_clipboard_files: Vec::new(),
            writer,
        }
    }

    pub(crate) fn record_debug_input_received(
        &mut self,
        received_at: Instant,
        handled_at: Instant,
    ) {
        self.debug_timing = Some(ClientDebugTiming {
            received_at,
            handled_at,
            pty_dirty_at: None,
            app_response: None,
            terminal_ids: Vec::new(),
        });
    }

    pub(crate) fn record_debug_forwarded_terminal_ids(&mut self, terminal_ids: Vec<String>) {
        if let Some(timing) = &mut self.debug_timing {
            timing.terminal_ids = terminal_ids;
        }
    }

    pub(crate) fn pending_debug_terminal_ids(&self) -> &[String] {
        self.debug_timing
            .as_ref()
            .map(|timing| timing.terminal_ids.as_slice())
            .unwrap_or(&[])
    }

    pub(crate) fn record_debug_pty_dirty(
        &mut self,
        dirty_at: Instant,
        app_response: Option<Duration>,
    ) {
        if let Some(timing) = &mut self.debug_timing {
            timing.pty_dirty_at.get_or_insert(dirty_at);
            if let Some(app_response) = app_response {
                timing.app_response.get_or_insert(app_response);
            }
        }
    }

    pub(crate) fn take_frame_debug_timing(
        &mut self,
        queued_at: Instant,
    ) -> Option<FrameDebugTiming> {
        let timing = self.debug_timing.take()?;
        Some(FrameDebugTiming {
            server_input_queue_us: duration_us(
                timing
                    .handled_at
                    .saturating_duration_since(timing.received_at),
            ),
            server_input_to_frame_us: duration_us(
                queued_at.saturating_duration_since(timing.handled_at),
            ),
            server_pty_dirty_to_frame_us: timing
                .pty_dirty_at
                .map(|dirty_at| duration_us(queued_at.saturating_duration_since(dirty_at))),
            server_app_response_us: timing.app_response.map(duration_us),
            server_render_us: None,
            server_frame_build_us: None,
            server_graphics_us: None,
            server_prepare_us: None,
            server_target_count: 0,
            server_active_only: false,
            server_mirror_flush: false,
            server_pending_mirror: false,
        })
    }

    pub(crate) fn request_full_redraw(&mut self) {
        self.reset_render_baseline();
        self.graphics_surface_reset_pending = true;
    }

    /// Makes the next frame a full one.
    pub(crate) fn reset_render_baseline(&self) {
        if let Some(writer) = &self.writer {
            writer.render.reset_baseline();
        }
    }

    /// Whether this client has a say in the shared size and focus.
    pub(crate) fn takes_part(&self) -> bool {
        self.is_full_app_client() && !self.read_only
    }

    /// Whether the detach keys were pressed. They are the only keys a read-only
    /// client has, and app state must not learn about them.
    pub(crate) fn read_only_detach_requested(
        &mut self,
        events: &[crate::raw_input::RawInputEvent],
        server_keybindings: &crate::config::LiveKeybindConfig,
    ) -> bool {
        let config = self.keybindings.as_deref().unwrap_or(server_keybindings);
        let detach = &config.keybinds.detach;
        for event in events {
            let crate::raw_input::RawInputEvent::Key(key) = event else {
                continue;
            };
            if key.kind == crossterm::event::KeyEventKind::Release {
                continue;
            }
            let after_prefix = std::mem::take(&mut self.read_only_prefix);
            if detach.matches_direct_key(*key) || after_prefix && detach.matches_prefix_key(*key) {
                return true;
            }
            self.read_only_prefix =
                !after_prefix && crate::config::terminal_key_matches_combo(*key, config.prefix);
        }
        false
    }

    /// Returns the host graphics state to what the client was really sent.
    pub(crate) fn revoke_unsent_graphics(&mut self) {
        let base = self
            .writer
            .as_ref()
            .and_then(|writer| writer.render.revoke_unsent_graphics());
        if let Some(base) = base {
            self.graphics_cache = base.cache;
            self.graphics_surface_reset_pending = base.surface_reset_pending;
        }
    }

    /// Whether this client shows the app or a single terminal.
    pub(crate) fn is_attached(&self) -> bool {
        !self.pending_terminal_attach
    }

    pub(crate) fn is_full_app_client(&self) -> bool {
        matches!(self.mode, ClientConnectionMode::App) && !self.pending_terminal_attach
    }

    pub(crate) fn update_host_theme_from_events(
        &mut self,
        events: &[crate::raw_input::RawInputEvent],
    ) -> bool {
        let mut next_theme = self.host_terminal_theme;
        for event in events {
            match event {
                RawInputEvent::HostDefaultColor { kind, color } => {
                    next_theme = next_theme.with_color(*kind, *color);
                }
                RawInputEvent::HostAppearanceChanged(appearance) => {
                    next_theme.reported_appearance = Some(*appearance);
                }
                _ => {}
            }
        }

        if next_theme == self.host_terminal_theme {
            return false;
        }

        self.host_terminal_theme = next_theme;
        true
    }

    pub(crate) fn update_outer_focus_from_events(
        &mut self,
        events: &[crate::raw_input::RawInputEvent],
    ) -> Option<bool> {
        let next_focus = events
            .iter()
            .filter_map(|event| match event {
                crate::raw_input::RawInputEvent::OuterFocusGained => Some(true),
                crate::raw_input::RawInputEvent::OuterFocusLost => Some(false),
                _ => None,
            })
            .next_back()?;

        self.outer_terminal_focus = Some(next_focus);
        Some(next_focus)
    }
}

pub(crate) struct ClientDebugTiming {
    received_at: Instant,
    handled_at: Instant,
    pty_dirty_at: Option<Instant>,
    app_response: Option<Duration>,
    terminal_ids: Vec<String>,
}

fn duration_us(duration: Duration) -> u64 {
    duration.as_micros().min(u128::from(u64::MAX)) as u64
}

pub(crate) fn events_include_interaction(events: &[crate::raw_input::RawInputEvent]) -> bool {
    events.iter().any(|event| {
        matches!(
            event,
            crate::raw_input::RawInputEvent::Key(_)
                | crate::raw_input::RawInputEvent::Mouse(_)
                | crate::raw_input::RawInputEvent::Paste(_)
                | crate::raw_input::RawInputEvent::OuterFocusGained
        )
    })
}

pub(crate) fn latest_app_client(clients: &HashMap<u64, ClientConnection>) -> Option<u64> {
    clients
        .iter()
        .filter(|(_, client)| client.takes_part())
        .max_by_key(|(_, client)| client.last_activity)
        .map(|(&client_id, _)| client_id)
}

/// Size to lay the session out for, given the size of the foreground client.
pub(crate) fn shared_size(
    clients: &HashMap<u64, ClientConnection>,
    foreground: (u16, u16),
    policy: WindowSizeConfig,
) -> (u16, u16) {
    let pick: fn(u16, u16) -> u16 = match policy {
        WindowSizeConfig::Latest => return foreground,
        WindowSizeConfig::Largest => u16::max,
        WindowSizeConfig::Smallest => u16::min,
    };
    clients.values().filter(|client| client.takes_part()).fold(
        foreground,
        |(cols, rows), client| {
            let size = client.terminal_size;
            (pick(cols, size.0), pick(rows, size.1))
        },
    )
}

pub(crate) fn terminal_attach_client_ids(
    clients: &HashMap<u64, ClientConnection>,
    terminal_id: &str,
) -> Vec<u64> {
    clients
        .iter()
        .filter_map(|(&client_id, client)| match &client.mode {
            ClientConnectionMode::TerminalAttach {
                terminal_id: attached,
            } if attached == terminal_id => Some(client_id),
            _ => None,
        })
        .collect()
}

pub(crate) fn render_targets(
    clients: &HashMap<u64, ClientConnection>,
    foreground_client_id: Option<u64>,
) -> Vec<RenderTarget> {
    let mut targets: Vec<RenderTarget> = clients
        .iter()
        .filter(|(_, client)| {
            client.writer.is_some()
                && (client.is_full_app_client()
                    || matches!(client.mode, ClientConnectionMode::TerminalAttach { .. }))
        })
        .map(|(&client_id, client)| {
            (
                client_id,
                client.terminal_size,
                client.cell_size,
                foreground_client_id == Some(client_id),
                client.mode.clone(),
            )
        })
        .collect();

    targets.sort_by_key(|(client_id, _, _, is_foreground, _)| (!*is_foreground, *client_id));
    targets
}
