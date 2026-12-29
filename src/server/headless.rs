//! Headless server mode — runs the gmux event loop without a real terminal.
//!
//! The server:
//! - Does not enter raw mode or read stdin
//! - Creates and listens on both `gmux.sock` (existing JSON API) and
//!   `gmux-client.sock` (new binary protocol)
//! - Initializes AppState and all PTYs from session restore or fresh state
//! - Runs the main event loop (drain events, drain API requests, scheduled tasks)
//! - Renders to a virtual ratatui Buffer in memory
//! - Accepts client connections on the client socket
//! - Streams frames to connected clients after each render
//! - Routes client input events through the existing input pipeline
//! - Continues running after client disconnect
//! - Handles stale socket cleanup, explicit server stop, minimum terminal size,
//!   and pane spawn failure during restore

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{KeyModifiers, MouseEventKind};
use ratatui::layout::Rect;
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use base64::Engine;
use bytes::Bytes;

use crate::api;
use crate::app;
use crate::config;
use crate::events::AppEvent;
use crate::ipc::{remove_socket_file_if_owned, SocketFileIdentity};
use crate::layout::PaneId;
use crate::pane::PaneAlert;
use crate::protocol::{
    self, AttachScrollDirection, AttachScrollSource, FrameData, FrameDebugTiming, ServerMessage,
};
use crate::server::client_accept::{ClientAcceptContext, ClientAcceptor};
use crate::server::client_outbox::{GraphicsBase, OutboxDisconnected, RenderJob};
use crate::server::client_transport::ServerEvent;
use crate::server::clients::{
    events_include_interaction, latest_app_client, render_targets, shared_size,
    terminal_attach_client_ids, ClientConnection, ClientConnectionMode,
};
use crate::server::input_queue::{self, InputReceiver, InputSender};
use crate::server::keybindings::{app_keybindings, apply_keybindings};
use crate::server::notifications::{should_forward_toast_to_clients, toast_notify_kind};
use crate::server::render_snapshot::{AppFrameSnapshot, ServerRenderDebug};
use crate::server::socket_paths::{bind_client_socket, client_socket_path};

mod panic_recovery;
use panic_recovery::{catch, PanicHistory, PanicPhase};
mod render_request;
use render_request::FocusedRender;

#[cfg(test)]
use crate::ipc::socket_file_identity;
#[cfg(test)]
use crate::protocol::RenderEncoding;
#[cfg(test)]
use crate::server::client_outbox::{
    testing::{split_channel, ControlReceiver, RenderReceiver},
    ClientWriter,
};
#[cfg(test)]
use std::fs;
#[cfg(test)]
use std::os::unix::net::UnixListener;

// ---------------------------------------------------------------------------
// Loop event enum for the headless server event loop
// ---------------------------------------------------------------------------

/// Events that the headless server event loop can process.
enum LoopEvent {
    Timer,
    Internal(AppEvent),
    Api(api::ApiRequestMessage),
    ServerEvent(ServerEvent),
    RenderRequested,
}

fn rect_fits_frame(rect: Rect, frame: &FrameData) -> bool {
    rect.x.saturating_add(rect.width) <= frame.width
        && rect.y.saturating_add(rect.height) <= frame.height
}

fn apply_terminal_dirty_patch(
    frame: &mut FrameData,
    area: Rect,
    patch: crate::pane::TerminalDirtyPatch,
) -> bool {
    if !rect_fits_frame(area, frame) {
        return false;
    }
    let columns = usize::from(area.x)..usize::from(area.x) + usize::from(area.width);
    for (local_y, row_cells) in patch.rows {
        if local_y >= area.height || row_cells.len() != usize::from(area.width) {
            return false;
        }
        let Some(row) = frame.rows.get_mut(usize::from(area.y + local_y)) else {
            return false;
        };
        for (cell, patched) in row.cells_mut()[columns.clone()].iter_mut().zip(row_cells) {
            *cell = patched;
        }
    }
    true
}

fn dirty_patch_intersects_hyperlinks(
    frame: &FrameData,
    area: Rect,
    patch: &crate::pane::TerminalDirtyPatch,
) -> bool {
    if frame.hyperlinks.is_empty() || !rect_fits_frame(area, frame) {
        return false;
    }
    let columns = usize::from(area.x)..usize::from(area.x) + usize::from(area.width);
    patch.rows.iter().any(|(local_y, _)| {
        *local_y >= area.height
            || frame.rows[usize::from(area.y + *local_y)][columns.clone()]
                .iter()
                .any(|cell| cell.hyperlink.is_some())
    })
}

fn debug_duration_us(duration: Duration) -> u64 {
    duration.as_micros().min(u128::from(u64::MAX)) as u64
}

#[derive(Clone, Copy, Default)]
struct ServerFrameDebugContext {
    render: ServerRenderDebug,
    target_count: u16,
}

impl ServerFrameDebugContext {
    fn apply_to(self, timing: &mut FrameDebugTiming) {
        timing.server_render_us = self.render.render_us;
        timing.server_frame_build_us = self.render.frame_build_us;
        timing.server_target_count = self.target_count;
    }
}

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// Longer than a pane may take to write out its queued input.
const HANDOFF_PAUSE_TIMEOUT: Duration = Duration::from_secs(4);
/// Default shared runtime size (columns, rows) when no clients are attached.
const MIN_COLS: u16 = 80;
const MIN_ROWS: u16 = 24;

/// Longer than the API server's own write timeout.
const HANDOFF_RESPONSE_TIMEOUT: Duration = Duration::from_secs(6);
/// Timeout for in-flight API requests during shutdown.
#[allow(dead_code)]
const SHUTDOWN_API_TIMEOUT: Duration = Duration::from_secs(5);

/// Longest the idle loop sleeps. Every event source wakes it directly; this
/// only bounds the delay if a wakeup is ever missed.
const IDLE_WAKE_INTERVAL: Duration = Duration::from_secs(1);
const FOCUSED_INPUT_LATENCY_WINDOW: Duration = Duration::from_millis(50);
const LATENCY_BACKGROUND_RENDER_INTERVAL: Duration = Duration::from_millis(100);
const LATENCY_OPPORTUNISTIC_PATCH_BUDGET: Duration = Duration::from_millis(2);
/// Keep continuous input bursts from monopolizing the loop and starving render.
const PRIORITY_INPUT_DRAIN_LIMIT: usize = 64;
const PRIORITY_INPUT_DRAIN_BYTES: usize = 16 * 1024;
/// API and client producers can refill their queues while they are drained, so
/// yield to input and rendering between batches. Leftovers wake the loop again.
const EXTERNAL_EVENT_DRAIN_LIMIT: usize = 64;
const EXTERNAL_EVENT_DRAIN_BUDGET: Duration = Duration::from_millis(4);

// ---------------------------------------------------------------------------
// Headless server
// ---------------------------------------------------------------------------

/// The headless server — runs the gmux event loop without a real terminal.
pub struct HeadlessServer {
    app: app::App,
    api_tx: Option<api::ApiRequestSender>,
    api_server: Option<api::ServerHandle>,
    client_acceptor: ClientAcceptor,
    client_socket_path: PathBuf,
    client_socket_identity: SocketFileIdentity,
    clients: HashMap<u64, ClientConnection>,
    next_client_id: Arc<AtomicU64>,
    /// The client currently driving the shared pane runtime size, theme, and input keybindings.
    foreground_client_id: Option<u64>,
    /// Server-owned keybindings, restored when foreground clients use server mode.
    server_keybindings: crate::config::LiveKeybindConfig,
    /// Full server config warning shown to clients that use server keybindings.
    server_config_diagnostic: Option<String>,
    /// Server config warning with keybinding diagnostics removed for local-keybinding clients.
    server_config_diagnostic_without_keybindings: Option<String>,
    /// Writable direct attach owner per terminal id string.
    terminal_attach_owners: HashMap<String, u64>,
    /// Monotonic activity counter used to pick the most recently active client.
    next_activity_stamp: u64,
    /// Shared pane runtime size derived from the foreground client,
    /// or MIN_COLS × MIN_ROWS when no clients are connected.
    effective_size: (u16, u16),
    /// Shared size while a client that can set it was last attached.
    last_foreground_size: Option<(u16, u16)>,
    /// App client that should receive the next frame before mirrors.
    latency_critical_client_id: Option<u64>,
    /// Monotonic generation for active-sized app render snapshots.
    next_app_snapshot_generation: u64,
    /// Last active-sized app frame. Retained PTY updates patch this canonical
    /// geometry; actor-local fitted mirror baselines must not drive server decisions.
    last_app_frame: Option<Arc<AppFrameSnapshot>>,
    /// Flag set when shutdown is initiated.
    shutting_down: bool,
    /// Flag set while exporting live PTYs to a replacement server.
    handoff_in_progress: bool,
    /// Set once the new server owns the panes of a live handoff.
    handoff_committed: bool,
    recovering_until: Option<Instant>,
    #[cfg(test)]
    injected_panics: panic_recovery::InjectedPanics,
    /// True for a replacement server that imported live PTYs from handoff.
    handoff_restored: bool,
    /// Imported panes get one app-safe resize nudge after the first client attaches.
    pending_handoff_repaint_nudge: bool,
    /// Flag set by Ctrl+C or `server stop` signal.
    should_quit: Arc<AtomicBool>,
    /// Channel for receiving server events from client connection threads.
    server_event_rx: mpsc::Receiver<ServerEvent>,
    /// Sender for server events (cloned for each client thread).
    server_event_tx: mpsc::Sender<ServerEvent>,
    /// High-priority input events from client reader threads.
    server_input_rx: InputReceiver,
    /// Sender for high-priority input events.
    server_input_tx: InputSender,
    /// Pane whose recent input owns the short focused-render latency window.
    focused_input_pane_id: Option<crate::layout::PaneId>,
    /// Deadline after which background panes return to normal render cadence.
    focused_input_deadline: Option<Instant>,
    /// Next capped background catch-up while the focused pane is still active.
    latency_background_render_at: Option<Instant>,
    /// True when background pane updates were skipped during focused rendering.
    latency_background_dirty: bool,
    /// Set while another server holds the public sockets after a failed handoff.
    public_sockets_retry_at: Option<Instant>,
}

fn apply_terminal_attach_scroll(
    runtime: &crate::terminal::TerminalRuntime,
    source: AttachScrollSource,
    direction: AttachScrollDirection,
    lines: u16,
    column: Option<u16>,
    row: Option<u16>,
    modifiers: u8,
) -> Result<(), String> {
    let wheel_kind = match direction {
        AttachScrollDirection::Up => MouseEventKind::ScrollUp,
        AttachScrollDirection::Down => MouseEventKind::ScrollDown,
    };
    if let AttachScrollSource::PageKey { input } = source {
        let host_scroll = runtime.input_state().is_some_and(|input_state| {
            !input_state.alternate_screen && !input_state.mouse_reporting_enabled()
        });
        if host_scroll {
            match direction {
                AttachScrollDirection::Up => runtime.scroll_up(lines.max(1) as usize),
                AttachScrollDirection::Down => runtime.scroll_down(lines.max(1) as usize),
            }
            return Ok(());
        }
        return apply_terminal_attach_input(runtime, input);
    }

    match runtime.wheel_routing() {
        Some(crate::pane::WheelRouting::MouseReport) => {
            runtime.scroll_reset();
            let column = column.unwrap_or(0);
            let row = row.unwrap_or(0);
            let Some(bytes) = runtime.encode_mouse_wheel(
                wheel_kind,
                column,
                row,
                KeyModifiers::from_bits_truncate(modifiers),
            ) else {
                return Err(format!(
                    "failed to encode terminal attach mouse wheel event: {wheel_kind:?}"
                ));
            };
            runtime
                .try_send_bytes(Bytes::from(bytes))
                .map_err(|err| format!("terminal attach mouse wheel input failed: {err}"))?;
        }
        Some(crate::pane::WheelRouting::AlternateScroll) => {
            runtime.scroll_reset();
            let Some(bytes) = runtime.encode_alternate_scroll(wheel_kind) else {
                return Ok(());
            };
            runtime
                .try_send_bytes(Bytes::from(bytes))
                .map_err(|err| format!("terminal attach alternate scroll input failed: {err}"))?;
        }
        Some(crate::pane::WheelRouting::HostScroll) | None => match direction {
            AttachScrollDirection::Up => runtime.scroll_up(lines.max(1) as usize),
            AttachScrollDirection::Down => runtime.scroll_down(lines.max(1) as usize),
        },
    }
    Ok(())
}

fn apply_terminal_attach_input(
    runtime: &crate::terminal::TerminalRuntime,
    data: Vec<u8>,
) -> Result<(), String> {
    runtime.scroll_reset();
    runtime
        .try_send_bytes(Bytes::from(data))
        .map_err(|err| format!("terminal attach input failed: {err}"))
}

/// Input taken from the queue in one drain.
#[derive(Default)]
struct DrainedInput {
    events: usize,
    bytes: usize,
}

impl HeadlessServer {
    /// Creates and starts the headless server.
    ///
    /// This:
    /// 1. Prepares the client socket path (cleans up stale sockets)
    /// 2. Binds the client socket listener
    /// 3. Returns the server ready to run
    pub fn new(
        app: app::App,
        config_diagnostics: &[String],
        api_tx: Option<api::ApiRequestSender>,
        api_server: Option<api::ServerHandle>,
    ) -> io::Result<Self> {
        let client_path = client_socket_path();
        let (listener, client_socket_identity) = bind_client_socket(&client_path)?;
        info!(path = %client_path.display(), "client protocol socket listening");

        let should_quit = Arc::new(AtomicBool::new(false));

        // Channel for server events from client threads.
        let (server_event_tx, server_event_rx) = mpsc::channel(64);
        let (server_input_tx, server_input_rx) = input_queue::channel();
        let next_client_id = Arc::new(AtomicU64::new(1));
        let client_acceptor = ClientAcceptor::start(
            listener,
            ClientAcceptContext {
                next_client_id: next_client_id.clone(),
                should_quit: should_quit.clone(),
                server_event_tx: server_event_tx.clone(),
                server_input_tx: server_input_tx.clone(),
            },
        )?;
        let server_keybindings = app_keybindings(&app);
        let (server_config_diagnostic, server_config_diagnostic_without_keybindings) =
            server_config_diagnostic_summaries(config_diagnostics);

        Ok(Self {
            app,
            api_tx,
            api_server,
            client_acceptor,
            client_socket_path: client_path,
            client_socket_identity,
            clients: HashMap::new(),
            next_client_id,
            foreground_client_id: None,
            server_keybindings,
            server_config_diagnostic,
            server_config_diagnostic_without_keybindings,
            terminal_attach_owners: HashMap::new(),
            next_activity_stamp: 1,
            effective_size: (MIN_COLS, MIN_ROWS),
            last_foreground_size: None,
            latency_critical_client_id: None,
            next_app_snapshot_generation: 1,
            last_app_frame: None,
            shutting_down: false,
            handoff_in_progress: false,
            handoff_committed: false,
            recovering_until: None,
            #[cfg(test)]
            injected_panics: Default::default(),
            handoff_restored: false,
            pending_handoff_repaint_nudge: false,
            should_quit,
            server_event_rx,
            server_event_tx,
            server_input_rx,
            server_input_tx,
            focused_input_pane_id: None,
            focused_input_deadline: None,
            latency_background_render_at: None,
            latency_background_dirty: false,
            public_sockets_retry_at: None,
        })
    }

    /// Runs the headless server event loop until shutdown.
    ///
    /// This is the server's main loop — analogous to `App::run()` but without
    /// a real terminal. It:
    /// - Drains internal events (pane death, state changes)
    /// - Drains API requests (from the JSON socket)
    /// - Accepts new client connections
    /// - Reads client messages and routes input
    /// - Handles scheduled tasks (resize poll, animation, session save, etc.)
    /// - Renders virtually and streams frames to clients
    pub async fn run(&mut self) -> io::Result<()> {
        crate::logging::startup("server");

        // Register signal handlers for graceful shutdown.
        let should_quit = self.should_quit.clone();
        let quit_notify = self.server_event_tx.clone();
        ctrlc_handler(should_quit, quit_notify);

        self.run_loop().await
    }

    async fn run_loop(&mut self) -> io::Result<()> {
        // No input_rx needed — server doesn't read stdin.
        // We use None for input_rx so the event loop doesn't try to read from stdin.
        self.app.input_rx = None;

        let mut needs_render = true;
        let mut needs_full_render = true;
        let mut panics = PanicHistory::default();

        loop {
            crate::render_prof::event("loop.tick");
            crate::render_prof::flush_if_due();

            // If shutdown has been initiated, complete it and exit.
            if self.shutting_down {
                catch(|| self.complete_shutdown()).unwrap_or(Ok(()))?;
                break;
            }

            // Check if we should start shutting down.
            if self.app.state.should_quit || self.should_quit.load(Ordering::Acquire) {
                catch(|| self.initiate_shutdown());
                self.shutting_down = true;
                continue;
            }

            let handled = catch(|| {
                #[cfg(test)]
                self.injected_panics.on_events();

                // 1. Check for pane output a client can see. The rest stays pending.
                if self.render_request_is_visible() {
                    needs_render = true;
                    self.record_debug_pty_dirty_for_pending_inputs(Instant::now());
                    crate::render_prof::event("render.request.pty_dirty");
                }

                // 2. Drain client input before slower internal/API/normal server work.
                if self.drain_priority_input_events() {
                    needs_render = true;
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.priority_input");
                }

                // 3. Drain a bounded internal-event batch. API handlers perform an
                // exhaustive forwarding-aware drain before reading pane/runtime state.
                if self.drain_internal_events_with_forwarding() {
                    needs_render = true;
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.internal_events");
                }

                // 4. Drain API requests.
                if self.drain_api_requests_with_shutdown_check() {
                    needs_render = true;
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.api_requests");
                }
                self.app.drain_navigator_session_candidate_request();
                self.app.drain_navigator_directory_candidate_request();

                self.app.sync_focus_events();
                self.app.sync_session_save_schedule();

                // 5. Drain server events from client threads.
                if self.drain_server_events() {
                    needs_render = true;
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.server_events");
                }

                // 6. Handle scheduled tasks.
                let now = Instant::now();
                if self.handle_scheduled_tasks_headless(now, needs_render) {
                    needs_render = true;
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.scheduled_tasks");
                }
                if self.handle_focused_latency_timers(now) {
                    needs_render = true;
                    crate::render_prof::event("render.request.focused_latency_timer");
                }

                // Handle deferred requests.
                if self.app.state.request_complete_onboarding {
                    self.app.state.request_complete_onboarding = false;
                    self.app.open_settings_from_onboarding();
                    needs_render = true;
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.deferred_onboarding");
                }

                if self.app.state.request_new_tab {
                    self.app.state.request_new_tab = false;
                    self.app.create_tab();
                    needs_render = true;
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.deferred_new_tab");
                }

                if let Some(cwd) = self.app.state.request_new_session_cwd.take() {
                    if let Err(err) = self.app.create_additional_session(cwd) {
                        tracing::error!(err = %err, "failed to create session from navigator");
                    }
                    needs_render = true;
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.deferred_new_session");
                }

                if let Some(name) = self.app.state.request_switch_session_name.take() {
                    self.send_to_foreground_client(ServerMessage::SwitchSession { name });
                    needs_render = true;
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.session_switch");
                }

                if self.app.state.request_reload_config {
                    self.app.state.request_reload_config = false;
                    self.reload_server_config(true);
                    needs_render = true;
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.config_reload");
                }

                if self.app.state.request_start_self_update {
                    self.app.state.request_start_self_update = false;
                    self.app.start_self_update();
                    needs_render = true;
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.self_update");
                }

                // Losing every tab to a panic must not save an empty session
                // over the real one.
                if latest_app_client(&self.clients).is_some()
                    && !self.is_recovering_from_panic()
                    && self.app.ensure_default_session()
                {
                    needs_render = true;
                    needs_full_render = true;
                    crate::render_prof::event("full_render_cause.default_session");
                }

                self.drain_client_config_reload_request();
                self.stream_host_mouse_capture_mode();
                self.stream_host_state();

                self.app.sync_headless_animation_timer(now);
                self.retry_public_sockets_if_due(now);
                now
            });
            let Some(now) = handled else {
                self.recover_from_panic(&mut panics, PanicPhase::Events)?;
                needs_render = true;
                needs_full_render = true;
                continue;
            };

            // 7. Render virtually and stream frames.
            let render_blocked_until = panics.render_blocked_until(now);
            if needs_render
                && render_blocked_until.is_none()
                && (self.app.can_render_now(now) || self.app.input_render_bypass_due())
            {
                let rendered = catch(|| {
                    #[cfg(test)]
                    self.injected_panics.on_render();

                    crate::render_prof::event("render.attempt");
                    self.render_pending(now, needs_full_render);
                });
                self.app.last_render_at = Some(now);
                if rendered.is_none() {
                    self.recover_from_panic(&mut panics, PanicPhase::Render)?;
                    needs_full_render = true;
                    continue;
                }
                panics.render_succeeded();
                needs_render = false;
                needs_full_render = false;
                continue;
            }

            // 8. Wait for next event.
            let next_deadline = self
                .app
                .next_headless_loop_deadline(now, needs_render && render_blocked_until.is_none())
                .into_iter()
                .chain(render_blocked_until)
                .chain(self.public_sockets_retry_at)
                .chain(self.next_focused_latency_deadline(now))
                .min()
                .map(|deadline| deadline.min(now + IDLE_WAKE_INTERVAL))
                .or(Some(now + IDLE_WAKE_INTERVAL));
            let event = {
                tokio::select! {
                    biased;
                    maybe_input_ev = self.server_input_rx.recv() => match maybe_input_ev {
                        Some(ev) => LoopEvent::ServerEvent(ev),
                        None => LoopEvent::Timer,
                    },
                    maybe_api = self.app.api_rx.recv() => match maybe_api {
                        Some(msg) => LoopEvent::Api(msg),
                        None => LoopEvent::Timer,
                    },
                    maybe_ev = self.app.event_rx.recv() => match maybe_ev {
                        Some(ev) => LoopEvent::Internal(ev),
                        None => LoopEvent::Timer,
                    },
                    maybe_server_ev = self.server_event_rx.recv() => match maybe_server_ev {
                        Some(ev) => LoopEvent::ServerEvent(ev),
                        None => LoopEvent::Timer,
                    },
                    _ = sleep_until_or_pending(next_deadline) => LoopEvent::Timer,
                    _ = self.app.render_notify.notified() => LoopEvent::RenderRequested,
                }
            };

            let handled = catch(|| match event {
                LoopEvent::Timer => {}
                LoopEvent::Internal(ev) => {
                    if self.handle_internal_event_with_forwarding(ev) {
                        needs_render = true;
                        needs_full_render = true;
                    }
                }
                LoopEvent::Api(msg) => {
                    if self.handle_api_request_with_shutdown_check(msg) {
                        needs_render = true;
                        needs_full_render = true;
                    }
                }
                LoopEvent::ServerEvent(ev) => {
                    if self.handle_server_event(ev) {
                        needs_render = true;
                        needs_full_render = true;
                    }
                }
                // The next iteration decides whether a client can see the output.
                LoopEvent::RenderRequested => {}
            });
            if handled.is_none() {
                self.recover_from_panic(&mut panics, PanicPhase::Events)?;
                needs_render = true;
                needs_full_render = true;
            }
        }

        catch(|| self.app.finish_session_persistence());

        info!("headless server exiting");
        Ok(())
    }

    fn allocate_activity_stamp(&mut self) -> u64 {
        let stamp = self.next_activity_stamp;
        self.next_activity_stamp = self.next_activity_stamp.saturating_add(1);
        stamp
    }

    fn focused_latency_active(&self, now: Instant) -> bool {
        self.focused_input_pane_id.is_some()
            && self
                .focused_input_deadline
                .is_some_and(|deadline| now < deadline)
    }

    fn next_focused_latency_deadline(&self, now: Instant) -> Option<Instant> {
        [
            self.focused_input_deadline,
            self.latency_background_render_at
                .filter(|_| self.latency_background_dirty),
        ]
        .into_iter()
        .flatten()
        .filter(|deadline| *deadline > now)
        .min()
    }

    fn handle_focused_latency_timers(&mut self, now: Instant) -> bool {
        if self
            .focused_input_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.focused_input_deadline = None;
            self.focused_input_pane_id = None;
            self.latency_background_render_at = None;
            if self.latency_background_dirty {
                self.latency_background_dirty = false;
                return true;
            }
            return false;
        }

        if self.latency_background_dirty
            && self
                .latency_background_render_at
                .is_some_and(|deadline| now >= deadline)
        {
            self.latency_background_render_at = None;
            if self.focused_latency_active(now) {
                return false;
            }
            return true;
        }

        false
    }

    fn arm_focused_input_latency(&mut self, now: Instant) {
        let Some(focused_pane_id) = self.app.state.session().and_then(|ws| ws.focused_pane_id())
        else {
            return;
        };
        self.focused_input_pane_id = Some(focused_pane_id);
        self.focused_input_deadline = Some(now + FOCUSED_INPUT_LATENCY_WINDOW);
    }

    fn note_latency_background_skipped(&mut self, now: Instant) {
        self.latency_background_dirty = true;
        if self.focused_latency_active(now) && self.latency_background_render_at.is_none() {
            self.latency_background_render_at = Some(now + LATENCY_BACKGROUND_RENDER_INTERVAL);
        }
    }

    fn clear_latency_background_dirty(&mut self) {
        self.latency_background_dirty = false;
        self.latency_background_render_at = None;
    }

    fn latency_background_render_due(&self, now: Instant) -> bool {
        self.latency_background_dirty
            && self
                .latency_background_render_at
                .is_some_and(|deadline| now >= deadline)
    }

    fn resize_shared_runtime_to_effective_size(&mut self) {
        self.resize_shared_runtime_to_effective_size_inner();
    }

    fn resize_shared_runtime_to_effective_size_before_input(&mut self) {
        self.resize_shared_runtime_to_effective_size_inner();
    }

    fn resize_shared_runtime_to_effective_size_inner(&mut self) {
        if self.foreground_client_id.is_none() {
            return;
        }
        self.compute_foreground_view_geometry();

        // Shared runtime size changes affect pane wrapping and foreground-driven
        // rendering semantics. Force one fresh frame to every remaining client
        // even if the next rendered buffer compares equal to its cached frame.
        for client in self.clients.values_mut() {
            client.request_full_redraw();
        }
    }

    fn compute_foreground_view_geometry(&mut self) {
        let Some(client_id) = self.foreground_client_id else {
            return;
        };
        let Some(client) = self.clients.get(&client_id) else {
            return;
        };
        let (cols, rows) = self.effective_size;
        let area = Rect::new(0, 0, cols, rows);
        if self.app.state.kitty_graphics_enabled && client.cell_size.is_known() {
            crate::ui::compute_view_with_cell_size(
                &mut self.app.state,
                &self.app.terminal_runtimes,
                area,
                client.cell_size,
            );
        } else {
            crate::ui::compute_view_with_runtime_registry(
                &mut self.app.state,
                &self.app.terminal_runtimes,
                area,
            );
        }
    }

    fn compute_foreground_pane_geometry(&mut self) {
        let Some(client_id) = self.foreground_client_id else {
            return;
        };
        let Some(client) = self.clients.get(&client_id) else {
            return;
        };
        let (cols, rows) = self.effective_size;
        let area = Rect::new(0, 0, cols, rows);
        let cell_size = if self.app.state.kitty_graphics_enabled && client.cell_size.is_known() {
            client.cell_size
        } else {
            crate::kitty_graphics::HostCellSize::default()
        };
        crate::ui::compute_pane_geometry_with_runtime_registry(
            &mut self.app.state,
            &self.app.terminal_runtimes,
            area,
            cell_size,
        );
    }

    fn sync_foreground_client_state(&mut self) {
        let foreground = self
            .foreground_client_id
            .and_then(|client_id| self.clients.get(&client_id));
        let Some(client) = foreground else {
            self.foreground_client_id = None;
            // Panes keep the size of the last client that could set one, which
            // is what a read-only client should see.
            let watched = self.clients.values().any(|client| client.read_only);
            self.effective_size = self
                .last_foreground_size
                .filter(|_| watched)
                .unwrap_or((MIN_COLS, MIN_ROWS));
            self.app.state.outer_terminal_focus = None;
            let server_keybindings = self.server_keybindings.clone();
            apply_keybindings(&mut self.app, &server_keybindings);
            self.sync_visible_server_config_diagnostic(false);
            return;
        };

        let effective_size = shared_size(
            &self.clients,
            client.terminal_size,
            self.app.state.window_size,
        );
        let outer_terminal_focus = client.outer_terminal_focus;
        let host_terminal_theme = client.host_terminal_theme;
        let uses_local_keybindings = client.keybindings.is_some();
        let keybindings = client
            .keybindings
            .as_deref()
            .unwrap_or(&self.server_keybindings)
            .clone();

        self.effective_size = effective_size;
        self.last_foreground_size = Some(effective_size);
        self.app.state.outer_terminal_focus = outer_terminal_focus;
        apply_keybindings(&mut self.app, &keybindings);
        self.sync_visible_server_config_diagnostic(uses_local_keybindings);
        if outer_terminal_focus == Some(true) {
            self.app.state.mark_active_tab_seen();
        }
        if !host_terminal_theme.is_empty() {
            self.app.set_host_terminal_theme(host_terminal_theme);
        }
    }

    #[cfg(unix)]
    fn perform_live_handoff(
        &mut self,
        params: crate::api::schema::ServerLiveHandoffParams,
    ) -> io::Result<()> {
        info!("starting live handoff");
        let import_exe = params.import_exe.as_deref().map(std::path::PathBuf::from);
        let socket_path = crate::server::handoff::handoff_socket_path();
        let token = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let listener = match crate::server::handoff::bind_listener(&socket_path) {
            Ok(listener) => listener,
            Err(err) => {
                self.handoff_in_progress = false;
                return Err(err);
            }
        };

        let mut pane_by_terminal = HashMap::new();
        for entry in self.app.state.session_tab_entries() {
            for (pane_id, pane) in &entry.tab.panes {
                pane_by_terminal.insert(pane.attached_terminal_id.clone(), pane_id.raw());
            }
        }

        self.handoff_in_progress = true;
        self.app.release_session_files();
        self.disconnect_all_clients_for_handoff();
        self.client_acceptor.set_rejecting(true);

        let paused_terminal_ids: Vec<_> = pane_by_terminal
            .keys()
            .filter(|terminal_id| self.app.terminal_runtimes.get(terminal_id).is_some())
            .cloned()
            .collect();
        let paused = self
            .app
            .terminal_runtimes
            .pause_for_handoff(&paused_terminal_ids, HANDOFF_PAUSE_TIMEOUT);
        if let Err(err) = paused {
            self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
            return Err(err);
        }

        self.app.state.collapse_to_single_session();
        let snapshot = crate::persist::capture(
            self.app.state.session(),
            &self.app.state.terminals,
            &self.app.terminal_runtimes,
            self.app.state.restore_processes,
        );

        let mut screens_writer =
            crate::server::handoff_screens::ScreensWriter::new(pane_by_terminal.len());
        let mut handoff_entries = Vec::new();
        let mut unreadable = None;
        for (terminal_id, runtime) in self.app.terminal_runtimes.iter() {
            let Some(pane_id) = pane_by_terminal.get(terminal_id).copied() else {
                continue;
            };
            let screens = match runtime.handoff_screens() {
                Ok(screens) => screens,
                Err(err) => {
                    unreadable = Some((pane_id, err));
                    break;
                }
            };
            let handoff_runtime = runtime
                .handoff_runtime_state(pane_id)
                .with_recent_screens(&screens);
            handoff_entries.push((terminal_id.clone(), handoff_runtime));
            screens_writer = screens_writer.and_then(|mut writer| {
                writer.push(pane_id, &screens)?;
                Ok(writer)
            });
        }
        if let Some((pane_id, err)) = unreadable {
            self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
            let pane = self.app.state.session().and_then(|session| {
                session.public_pane_number(crate::layout::PaneId::from_raw(pane_id))
            });
            return Err(io::Error::other(format!(
                "cannot read pane p_{} right now: {err}",
                pane.unwrap_or_default()
            )));
        }
        let (screens_file, screens_entries) = match screens_writer {
            Ok(writer) => {
                let (file, entries) = writer.finish();
                (Some(file), Some(entries))
            }
            Err(err) => {
                warn!(err = %err, "handing off only the most recent lines of each pane");
                (None, None)
            }
        };

        let panes = handoff_entries
            .iter()
            .map(|(_, runtime)| runtime.clone())
            .collect();
        let manifest = crate::server::handoff::manifest_for(
            snapshot,
            panes,
            crate::server::handoff_popups::capture(&self.app),
            screens_entries,
            params.expected_protocol,
            params.expected_version,
        );
        let mut import_child = match crate::server::handoff::spawn_handoff_import(
            import_exe.as_deref(),
            &socket_path,
            &token,
        ) {
            Ok(child) => child,
            Err(err) => {
                self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                return Err(err);
            }
        };
        let child_pid = import_child.id();
        info!(pid = child_pid, socket = %socket_path.display(), "spawned handoff import server");

        let mut fds = Vec::new();
        let duplicate_result = (|| {
            for (terminal_id, _) in &handoff_entries {
                let Some(runtime) = self.app.terminal_runtimes.get(terminal_id) else {
                    continue;
                };
                fds.push(runtime.duplicate_handoff_fd()?);
            }
            Ok::<(), io::Error>(())
        })();
        if let Err(err) = duplicate_result {
            for fd in fds {
                let _ = unsafe { libc::close(fd) };
            }
            crate::server::handoff::cleanup_failed_import_child(&mut import_child);
            self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
            return Err(err);
        }

        let mut stream = match crate::server::handoff::accept_and_validate_on(
            listener,
            &socket_path,
            &token,
            &mut import_child,
            manifest,
            screens_file.as_ref(),
        ) {
            Ok(stream) => stream,
            Err(err) => {
                for fd in fds {
                    let _ = unsafe { libc::close(fd) };
                }
                crate::server::handoff::cleanup_failed_import_child(&mut import_child);
                self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                return Err(err);
            }
        };

        let send_result = crate::server::handoff::send_fds_and_wait_restored(&mut stream, &fds);
        for fd in fds {
            let _ = unsafe { libc::close(fd) };
        }
        if let Err(err) = send_result {
            crate::server::handoff::cleanup_failed_import_child(&mut import_child);
            self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
            return Err(err);
        }

        if let Some(api_server) = &self.api_server {
            let _ = api_server.remove_live_socket_file();
        } else {
            let _ = std::fs::remove_file(crate::api::socket_path());
        }
        let _ = crate::ipc::remove_live_socket_file(
            &self.client_socket_path,
            self.client_socket_identity,
        );
        if let Err(err) = crate::server::handoff::wait_ready(&mut stream) {
            crate::server::handoff::cleanup_failed_import_child(&mut import_child);
            match self.wait_then_restore_public_sockets_after_failed_handoff() {
                Ok(()) => {
                    self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                }
                Err(restore_err) => {
                    self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                    return Err(io::Error::other(format!(
                        "handoff replacement server did not become ready: {err}; old server could not restore public sockets: {restore_err}"
                    )));
                }
            }
            return Err(io::Error::other(format!(
                "handoff replacement server did not become ready: {err}"
            )));
        }
        if let Err(err) = crate::server::handoff::report_committed(&mut stream) {
            crate::server::handoff::cleanup_failed_import_child(&mut import_child);
            match self.wait_then_restore_public_sockets_after_failed_handoff() {
                Ok(()) => {
                    self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                }
                Err(restore_err) => {
                    self.rollback_handoff_before_commit(&socket_path, &paused_terminal_ids);
                    return Err(io::Error::other(format!(
                        "handoff replacement server was ready, but commit failed: {err}; old server could not restore public sockets: {restore_err}"
                    )));
                }
            }
            return Err(err);
        }

        self.handoff_committed = true;
        for (terminal_id, runtime) in self.app.terminal_runtimes.drain_for_handoff() {
            if !pane_by_terminal.contains_key(&terminal_id) {
                continue;
            }
            debug!(terminal = %terminal_id, "preserving pane runtime for handoff");
            runtime.preserve_for_handoff();
        }
        crate::server::handoff::wait_owned_ack(&mut stream);
        Ok(())
    }

    fn finish_live_handoff(&mut self) {
        self.shutting_down = true;
        self.app.state.should_quit = true;
        self.app.no_session = true;
        info!("live handoff completed; old server exiting");
    }

    #[cfg(not(unix))]
    fn perform_live_handoff(
        &mut self,
        _params: crate::api::schema::ServerLiveHandoffParams,
    ) -> io::Result<()> {
        Err(io::Error::other("live handoff is only supported on Unix"))
    }

    fn sync_visible_server_config_diagnostic(&mut self, uses_local_keybindings: bool) {
        let visible = if uses_local_keybindings {
            &self.server_config_diagnostic_without_keybindings
        } else {
            &self.server_config_diagnostic
        };
        if self.app.state.config_diagnostic == self.server_config_diagnostic
            || self.app.state.config_diagnostic == self.server_config_diagnostic_without_keybindings
        {
            self.app.state.config_diagnostic = visible.clone();
        }
    }

    #[cfg(unix)]
    fn restore_public_sockets_after_failed_handoff(&mut self) -> io::Result<()> {
        let api_tx = self
            .api_tx
            .clone()
            .ok_or_else(|| io::Error::other("cannot restore api socket without api sender"))?;
        let api_server = api::start_server(api_tx, self.app.event_hub.clone())?;

        let client_path = client_socket_path();
        let (listener, client_socket_identity) = bind_client_socket(&client_path)?;
        let client_acceptor = ClientAcceptor::start(listener, self.client_accept_context())?;

        self.api_server = Some(api_server);
        self.client_acceptor = client_acceptor;
        self.client_socket_path = client_path;
        self.client_socket_identity = client_socket_identity;
        Ok(())
    }

    #[cfg(unix)]
    fn wait_then_restore_public_sockets_after_failed_handoff(&mut self) -> io::Result<()> {
        // The replacement is gone by now, so its sockets close at once. What
        // still listens is another server, which only the user can stop.
        let restored = wait_for_old_public_sockets_to_close(Duration::from_secs(2))
            .and_then(|()| self.restore_public_sockets_after_failed_handoff());
        self.public_sockets_retry_at = restored
            .is_err()
            .then(|| Instant::now() + PUBLIC_SOCKETS_RETRY_INTERVAL);
        restored
    }

    /// Without its sockets this server cannot be reached, but it still owns the
    /// panes, so it takes the sockets back as soon as they are free.
    #[cfg(unix)]
    fn retry_public_sockets_if_due(&mut self, now: Instant) {
        if self.public_sockets_retry_at.is_none_or(|at| now < at) {
            return;
        }
        match self.restore_public_sockets_after_failed_handoff() {
            Ok(()) => {
                self.public_sockets_retry_at = None;
                info!("restored the public sockets after a failed handoff");
            }
            Err(err) => {
                debug!(err = %err, "public sockets are still taken");
                self.public_sockets_retry_at = Some(now + PUBLIC_SOCKETS_RETRY_INTERVAL);
            }
        }
    }

    #[cfg(not(unix))]
    fn retry_public_sockets_if_due(&mut self, _now: Instant) {}

    #[cfg(unix)]
    fn rollback_handoff_before_commit(
        &mut self,
        socket_path: &Path,
        paused_terminal_ids: &[crate::terminal::TerminalId],
    ) {
        for terminal_id in paused_terminal_ids {
            if let Some(runtime) = self.app.terminal_runtimes.get(terminal_id) {
                runtime.set_handoff_reader_paused(false);
            }
        }
        self.handoff_in_progress = false;
        self.client_acceptor.set_rejecting(false);
        self.app.state.session_dirty = true;
        let _ = std::fs::remove_file(socket_path);
    }

    #[cfg(unix)]
    fn nudge_handoff_panes_on_first_client_attach(&mut self) {
        if !self.pending_handoff_repaint_nudge {
            return;
        }
        self.pending_handoff_repaint_nudge = false;
        self.app
            .terminal_runtimes
            .nudge_child_redraw_after_handoff();
    }

    #[cfg(not(unix))]
    fn nudge_handoff_panes_on_first_client_attach(&mut self) {}

    fn reload_server_config(&mut self, notify_success: bool) -> crate::config::ConfigReloadReport {
        let server_keybindings = self.server_keybindings.clone();
        apply_keybindings(&mut self.app, &server_keybindings);
        let report = self.app.apply_config_from_disk(notify_success);
        self.app.take_config_reloaded_from_disk();
        self.server_keybindings = app_keybindings(&self.app);
        let (server_config_diagnostic, server_config_diagnostic_without_keybindings) =
            server_config_diagnostic_summaries(&report.diagnostics);
        self.server_config_diagnostic = server_config_diagnostic;
        self.server_config_diagnostic_without_keybindings =
            server_config_diagnostic_without_keybindings;
        self.sync_shared_size();
        report
    }

    /// Pick up client and setting changes. Returns whether panes were resized.
    fn sync_shared_size(&mut self) -> bool {
        let previous = self.effective_size;
        self.sync_foreground_client_state();
        let changed = self.effective_size != previous;
        if changed {
            self.resize_shared_runtime_to_effective_size();
        }
        changed
    }

    fn promote_client_to_foreground(&mut self, client_id: u64) -> bool {
        let stamp = self.allocate_activity_stamp();
        let Some(client) = self.clients.get_mut(&client_id) else {
            return false;
        };
        client.last_activity = stamp;

        let changed = self.foreground_client_id != Some(client_id);
        self.foreground_client_id = Some(client_id);
        self.sync_foreground_client_state();
        changed
    }

    fn promote_latest_remaining_client(&mut self) -> bool {
        let next_foreground = latest_app_client(&self.clients);
        let changed = next_foreground != self.foreground_client_id;
        self.foreground_client_id = next_foreground;
        self.sync_foreground_client_state();
        changed
    }

    fn app_client_count(&self) -> usize {
        self.clients
            .values()
            .filter(|client| client.is_full_app_client() && client.writer.is_some())
            .count()
    }

    fn has_app_client(&self) -> bool {
        self.app_client_count() > 0
    }

    fn remove_client(&mut self, client_id: u64) -> bool {
        let was_foreground = self.foreground_client_id == Some(client_id);
        self.send_client_graphics_cleanup(client_id);
        let removed = self.clients.remove(&client_id);
        if let Some(removed) = removed {
            crate::server::clipboard_image::remove_files(removed.staged_clipboard_files);
            if let ClientConnectionMode::TerminalAttach { terminal_id } = removed.mode {
                self.terminal_attach_owners.remove(&terminal_id);
                if let Some(terminal_id) = self.terminal_id_by_string(&terminal_id) {
                    self.app
                        .state
                        .direct_attach_resize_locks
                        .remove(&terminal_id);
                }
            }
        }
        if was_foreground {
            self.promote_latest_remaining_client()
        } else {
            false
        }
    }

    fn client_removal_needs_shared_resize(&self, client_id: u64) -> bool {
        if self.foreground_client_id == Some(client_id) {
            return true;
        }
        matches!(
            self.clients.get(&client_id).map(|client| &client.mode),
            Some(ClientConnectionMode::TerminalAttach { .. })
        ) && self.foreground_client_id.is_some()
    }

    fn remove_client_and_resize_if_needed(&mut self, client_id: u64) {
        let needs_shared_resize = self.client_removal_needs_shared_resize(client_id);
        let foreground_changed = self.remove_client(client_id);
        if needs_shared_resize || foreground_changed {
            self.resize_shared_runtime_to_effective_size();
        } else {
            self.sync_shared_size();
        }
    }

    fn send_client_graphics_cleanup(&mut self, client_id: u64) {
        let (writer, bytes) = match self.clients.get_mut(&client_id) {
            Some(client) => {
                // The cleanup overtakes a queued frame, so take its graphics back first.
                client.revoke_unsent_graphics();
                let bytes = client.graphics_cache.clear_bytes();
                (client.writer.as_ref().cloned(), bytes)
            }
            None => return,
        };
        if bytes.is_empty() {
            return;
        }
        let Some(writer) = writer else {
            return;
        };
        let Ok(serialized) = Self::frame_server_message(&ServerMessage::Graphics { bytes }) else {
            return;
        };
        let _ = writer.control.send(serialized);
    }

    fn send_all_clients_graphics_cleanup(&mut self) {
        let client_ids = self.clients.keys().copied().collect::<Vec<_>>();
        for client_id in client_ids {
            self.send_client_graphics_cleanup(client_id);
        }
    }

    fn update_client_host_theme_from_events(
        &mut self,
        client_id: u64,
        events: &[crate::raw_input::RawInputEvent],
    ) -> bool {
        let appearance_changed = events.iter().any(|event| {
            matches!(
                event,
                crate::raw_input::RawInputEvent::HostAppearanceChanged(_)
            )
        });
        if appearance_changed {
            self.send_to_client(client_id, ServerMessage::QueryHostColors);
        }
        let Some(client) = self.clients.get_mut(&client_id) else {
            return false;
        };

        if !client.update_host_theme_from_events(events) {
            return false;
        }

        if self.foreground_client_id == Some(client_id) {
            let changed = self.app.set_host_terminal_theme(client.host_terminal_theme);
            if changed {
                self.resize_shared_runtime_to_effective_size_before_input();
            }
            changed
        } else {
            false
        }
    }

    fn update_client_outer_focus_from_events(
        &mut self,
        client_id: u64,
        events: &[crate::raw_input::RawInputEvent],
    ) {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return;
        };
        let Some(next_focus) = client.update_outer_focus_from_events(events) else {
            return;
        };
        if self.foreground_client_id == Some(client_id) {
            self.app.state.outer_terminal_focus = Some(next_focus);
        }
    }

    fn client_accept_context(&self) -> ClientAcceptContext {
        ClientAcceptContext {
            next_client_id: self.next_client_id.clone(),
            should_quit: self.should_quit.clone(),
            server_event_tx: self.server_event_tx.clone(),
            server_input_tx: self.server_input_tx.clone(),
        }
    }

    /// Takes the next input event unless this drain already took enough.
    fn next_priority_input_event(&mut self, drained: &mut DrainedInput) -> Option<ServerEvent> {
        if drained.events >= PRIORITY_INPUT_DRAIN_LIMIT
            || drained.bytes >= PRIORITY_INPUT_DRAIN_BYTES
        {
            return None;
        }
        let event = self.server_input_rx.try_recv().ok()?;
        drained.events += 1;
        if let ServerEvent::ClientInput { data, .. } = &event {
            drained.bytes += data.len();
        }
        Some(event)
    }

    /// Drains high-priority client input before normal server work.
    fn drain_priority_input_events(&mut self) -> bool {
        let mut changed = false;
        let mut pending = None;
        let mut drained = DrainedInput::default();
        while let Some(ev) = pending
            .take()
            .or_else(|| self.next_priority_input_event(&mut drained))
        {
            let ev = self.coalesce_priority_input_event(ev, &mut pending, &mut drained);
            changed |= self.handle_server_event(ev);
        }
        changed
    }

    fn coalesce_priority_input_event(
        &mut self,
        event: ServerEvent,
        pending: &mut Option<ServerEvent>,
        drained: &mut DrainedInput,
    ) -> ServerEvent {
        match event {
            ServerEvent::ClientInput {
                client_id,
                mut data,
                received_at,
            } => {
                while let Some(next) = self.next_priority_input_event(drained) {
                    match next {
                        ServerEvent::ClientInput {
                            client_id: next_client_id,
                            data: next_data,
                            ..
                        } if next_client_id == client_id
                            && !crate::raw_input::is_key_and_prefix(&data)
                            && !crate::raw_input::is_key_and_prefix(&next_data) =>
                        {
                            data.extend(next_data)
                        }
                        other => {
                            *pending = Some(other);
                            break;
                        }
                    }
                }
                ServerEvent::ClientInput {
                    client_id,
                    data,
                    received_at,
                }
            }
            ServerEvent::ClientAttachScroll {
                client_id,
                source: AttachScrollSource::Wheel,
                direction,
                lines,
                column,
                row,
                modifiers,
            } if self.terminal_attach_scroll_uses_host_scroll(client_id) => {
                let mut total_lines = lines.max(1);
                while let Some(next) = self.next_priority_input_event(drained) {
                    match next {
                        ServerEvent::ClientAttachScroll {
                            client_id: next_client_id,
                            source: AttachScrollSource::Wheel,
                            direction: next_direction,
                            lines: next_lines,
                            ..
                        } if next_client_id == client_id && next_direction == direction => {
                            total_lines = total_lines.saturating_add(next_lines.max(1));
                        }
                        other => {
                            *pending = Some(other);
                            break;
                        }
                    }
                }
                ServerEvent::ClientAttachScroll {
                    client_id,
                    source: AttachScrollSource::Wheel,
                    direction,
                    lines: total_lines,
                    column,
                    row,
                    modifiers,
                }
            }
            other => other,
        }
    }

    fn terminal_attach_scroll_uses_host_scroll(&self, client_id: u64) -> bool {
        let Some(ClientConnection {
            mode: ClientConnectionMode::TerminalAttach { terminal_id },
            ..
        }) = self.clients.get(&client_id)
        else {
            return false;
        };
        let Some(runtime) = self.runtime_for_terminal_id_string(terminal_id) else {
            return false;
        };
        matches!(
            runtime.wheel_routing(),
            Some(crate::pane::WheelRouting::HostScroll) | None
        )
    }

    /// Drains a bounded batch of server events from the dedicated channel.
    ///
    /// Returns true if any input was processed (requiring a re-render).
    fn drain_server_events(&mut self) -> bool {
        let started = Instant::now();
        let mut changed = false;
        for _ in 0..EXTERNAL_EVENT_DRAIN_LIMIT {
            let Ok(ev) = self.server_event_rx.try_recv() else {
                break;
            };
            changed |= self.handle_server_event(ev);
            if self.should_yield_external_drain(started) {
                break;
            }
        }
        changed
    }

    fn should_yield_external_drain(&self, started: Instant) -> bool {
        !self.server_input_rx.is_empty() || started.elapsed() >= EXTERNAL_EVENT_DRAIN_BUDGET
    }

    fn terminal_id_by_string(&self, terminal_id: &str) -> Option<crate::terminal::TerminalId> {
        self.app
            .state
            .terminals
            .keys()
            .find(|id| id.to_string() == terminal_id)
            .cloned()
    }

    fn runtime_for_terminal_id_string(
        &self,
        terminal_id: &str,
    ) -> Option<&crate::terminal::TerminalRuntime> {
        let terminal_id = self.terminal_id_by_string(terminal_id)?;
        self.app.terminal_runtimes.get(&terminal_id)
    }

    fn write_client_clipboard_image(
        &mut self,
        client_id: u64,
        extension: &str,
        data: &[u8],
    ) -> std::io::Result<String> {
        let staged = crate::server::clipboard_image::stage(client_id, extension, data)?;
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.staged_clipboard_files.push(staged.path);
        }
        info!(client_id, bytes = data.len(), path = %staged.paste_text, "staged client clipboard image");
        Ok(staged.paste_text)
    }

    fn paste_client_clipboard_image_path(&mut self, client_id: u64, path: String) -> bool {
        if let Some(ClientConnection {
            mode: ClientConnectionMode::TerminalAttach { terminal_id },
            ..
        }) = self.clients.get(&client_id)
        {
            if let Some(runtime) = self.runtime_for_terminal_id_string(terminal_id) {
                if let Err(err) = runtime.try_send_bytes(Bytes::from(runtime.paste_payload(&path)))
                {
                    warn!(client_id, terminal_id = %terminal_id, err = %err, "terminal attach clipboard image paste failed");
                } else {
                    let terminal_id = terminal_id.clone();
                    self.app.arm_input_render_bypass_for_terminal(&terminal_id);
                }
            }
            return true;
        }

        let foreground_changed = self.promote_client_to_foreground(client_id);
        if foreground_changed {
            self.resize_shared_runtime_to_effective_size_before_input();
        }
        self.app.route_client_events(
            vec![crate::raw_input::RawInputEvent::Paste(path)],
            self.foreground_client_id == Some(client_id),
        );
        true
    }

    fn handle_terminal_attach_scroll(
        &mut self,
        client_id: u64,
        source: AttachScrollSource,
        direction: AttachScrollDirection,
        lines: u16,
        column: Option<u16>,
        row: Option<u16>,
        modifiers: u8,
    ) -> bool {
        let Some(ClientConnection {
            mode: ClientConnectionMode::TerminalAttach { terminal_id },
            ..
        }) = self.clients.get(&client_id)
        else {
            return false;
        };
        let Some(runtime) = self.runtime_for_terminal_id_string(terminal_id) else {
            return false;
        };

        match apply_terminal_attach_scroll(
            runtime, source, direction, lines, column, row, modifiers,
        ) {
            Ok(()) => {
                let terminal_id = terminal_id.clone();
                self.app.arm_input_render_bypass_for_terminal(&terminal_id);
            }
            Err(err) => {
                warn!(client_id, terminal_id = %terminal_id, err = %err, "terminal attach scroll failed");
            }
        }
        true
    }

    /// Handles a single internal event with forwarding logic for clipboard
    /// and toast notifications to connected clients.
    ///
    /// ALL internal events MUST be routed through this method to ensure
    /// clipboard/notify forwarding is never bypassed. Do not call
    /// `self.app.handle_internal_event()` directly for any internal event
    /// in the headless server — use this method instead.
    ///
    /// Returns true if the event changed visual state (requiring a re-render).
    fn handle_internal_event_with_forwarding(&mut self, ev: AppEvent) -> bool {
        match ev {
            AppEvent::ClipboardWrite { content } => {
                self.app.state.paste_buffers.record_copy(&content);
                // Clipboard writes are client-local side effects. Forward them only to
                // the foreground client instead of broadcasting to every attached client.
                let data = base64::engine::general_purpose::STANDARD.encode(content.as_slice());
                if self.send_to_foreground_client(ServerMessage::Clipboard { data }) {
                    self.app.show_clipboard_feedback();
                }
                true
            }
            AppEvent::PaneDied {
                pane_id,
                interrupted,
            } => {
                let pane_id_val = pane_id;
                let terminal_id = self.app.state.session_tab_entries().find_map(|entry| {
                    entry
                        .tab
                        .panes
                        .get(&pane_id)
                        .map(|pane| pane.attached_terminal_id.to_string())
                });

                self.app.handle_internal_event(AppEvent::PaneDied {
                    pane_id,
                    interrupted,
                });

                if self.app.find_pane(pane_id_val).is_none() {
                    if let Some(terminal_id) = terminal_id {
                        self.shutdown_terminal_attach_clients(
                            &terminal_id,
                            format!("terminal {terminal_id} exited"),
                        );
                    }
                }

                true
            }
            AppEvent::UpdateInstallFinished(crate::update::UpdateInstallResult::Success(
                success,
            )) => {
                let params = crate::api::schema::ServerLiveHandoffParams {
                    import_exe: Some(success.binary_path.display().to_string()),
                    expected_protocol: None,
                    expected_version: Some(success.version.clone()),
                };
                match self.perform_guarded_live_handoff(params) {
                    Ok(()) => self.finish_live_handoff(),
                    Err(err) => {
                        self.app
                            .handle_internal_event(AppEvent::UpdateInstallFinished(
                                crate::update::UpdateInstallResult::Failed {
                                    message: format!("updated binary but relaunch failed: {err}"),
                                },
                            ));
                    }
                }
                true
            }
            AppEvent::PaneAlert { pane_id, alert } => {
                self.forward_pane_alert(pane_id, &alert);
                self.app
                    .handle_internal_event(AppEvent::PaneAlert { pane_id, alert });
                true
            }
            // The name lives in the pane runtime; only a redraw is needed.
            AppEvent::ForegroundProgramChanged => true,
            AppEvent::CopySearchFinished(_)
            | AppEvent::UpdateCheckFinished(_)
            | AppEvent::UpdateInstallFinished(_)
            | AppEvent::NavigatorDirectoryCandidates { .. }
            | AppEvent::NavigatorSessionCandidates { .. } => {
                self.app.handle_internal_event(ev);
                true
            }
        }
    }

    /// Drains internal events, forwarding clipboard and toast
    /// notifications to connected clients instead of processing them locally.
    ///
    /// In the monolithic mode:
    /// - `ClipboardWrite` events are written to stdout via `write_osc52_bytes`.
    /// - Toast notifications are set on AppState and rendered into the frame.
    ///
    /// In the headless server, there is no stdout terminal,
    /// so we:
    /// - Forward `ClipboardWrite` as `ServerMessage::Clipboard` to the
    ///   foreground client only.
    /// - Detect when a toast is set on AppState and forward as
    ///   `ServerMessage::Notify` to the foreground client for terminal/system delivery.
    fn drain_internal_events_with_forwarding(&mut self) -> bool {
        self.drain_internal_events_with_forwarding_up_to(crate::app::APP_EVENT_DRAIN_LIMIT)
            .1
    }

    /// Handles every event queued so far. Events that arrive meanwhile wait for
    /// the next batch, so a busy producer cannot hold the loop here.
    fn drain_all_internal_events_with_forwarding(&mut self) -> bool {
        self.drain_internal_events_with_forwarding_up_to(self.app.event_rx.len())
            .1
    }

    fn drain_internal_events_with_forwarding_up_to(&mut self, limit: usize) -> (bool, bool) {
        let mut had_event = false;
        let mut changed = false;
        for _ in 0..limit {
            let Ok(ev) = self.app.event_rx.try_recv() else {
                break;
            };
            had_event = true;
            changed |= self.handle_internal_event_with_forwarding(ev);
        }
        (had_event, changed)
    }

    fn drain_client_config_reload_request(&mut self) {
        if !self.app.state.request_client_config_reload {
            return;
        }
        self.app.state.request_client_config_reload = false;
        self.send_to_all_clients(ServerMessage::ReloadClientConfig);
    }

    /// Encodes a server message into a length-prefixed frame.
    fn frame_server_message(msg: &ServerMessage) -> Result<Vec<u8>, protocol::FramingError> {
        crate::server::client_outbox::frame_server_message(msg)
    }

    /// Sends a message to all connected clients.
    /// Broken connections are tracked and cleaned up.
    fn send_to_all_clients(&mut self, msg: ServerMessage) {
        let serialized = match Self::frame_server_message(&msg) {
            Ok(framed) => framed,
            Err(err) => {
                warn!(err = %err, "failed to serialize message for clients");
                return;
            }
        };

        let mut broken_clients: Vec<u64> = Vec::new();
        for (&client_id, client) in &mut self.clients {
            if let Some(writer) = &client.writer {
                if writer.control.send(serialized.clone()).is_err() {
                    debug!(client_id, "client writer channel closed during broadcast");
                    broken_clients.push(client_id);
                }
            }
        }

        // Remove broken clients.
        for client_id in broken_clients {
            self.remove_client_and_resize_if_needed(client_id);
        }
    }

    /// Sends a client-local side effect to the foreground client only.
    fn send_to_foreground_client(&mut self, msg: ServerMessage) -> bool {
        let Some(client_id) = self.foreground_client_id else {
            return false;
        };
        self.send_to_client(client_id, msg)
    }

    /// Sends a message to a specific client. Returns false if the client
    /// was not found or the send failed (client removed).
    fn send_to_client(&mut self, client_id: u64, msg: ServerMessage) -> bool {
        let serialized = match Self::frame_server_message(&msg) {
            Ok(framed) => framed,
            Err(err) => {
                warn!(client_id, err = %err, "failed to serialize message for client");
                return false;
            }
        };

        if let Some(client) = self.clients.get(&client_id) {
            if let Some(writer) = &client.writer {
                if writer.control.send(serialized).is_err() {
                    debug!(
                        client_id,
                        "client writer channel closed during targeted send"
                    );
                    self.remove_client_and_resize_if_needed(client_id);
                    return false;
                }
            }
            true
        } else {
            false
        }
    }

    fn shutdown_terminal_attach_clients(&mut self, terminal_id: &str, reason: String) {
        let client_ids = terminal_attach_client_ids(&self.clients, terminal_id);

        for client_id in client_ids {
            self.send_to_client(
                client_id,
                ServerMessage::ServerShutdown {
                    reason: Some(reason.clone()),
                },
            );
            self.remove_client_and_resize_if_needed(client_id);
        }
    }

    /// Tell a client to exit. It stays registered until its connection closes,
    /// but gets no more frames.
    fn detach_client(&mut self, client_id: u64) {
        // Without this the outer terminal would keep stale images.
        self.send_client_graphics_cleanup(client_id);
        self.send_to_client(
            client_id,
            ServerMessage::ServerShutdown {
                reason: Some("detached".to_owned()),
            },
        );
        if let Some(client) = self.clients.get_mut(&client_id) {
            client.writer = None;
            client.detached = true;
        }
    }

    fn detach_other_clients(&mut self, client_id: u64) {
        let others = self
            .clients
            .keys()
            .copied()
            .filter(|other| *other != client_id)
            .collect::<Vec<_>>();
        for other in others {
            info!(client_id = other, by = client_id, "detaching client");
            self.detach_client(other);
            self.remove_client_and_resize_if_needed(other);
        }
    }

    fn is_read_only(&self, client_id: u64) -> bool {
        self.clients
            .get(&client_id)
            .is_some_and(|client| client.read_only)
    }

    fn handle_read_only_input(&mut self, client_id: u64, data: &[u8]) -> bool {
        let Some(client) = self.clients.get_mut(&client_id) else {
            return false;
        };
        let events = client.raw_input.push_client_chunk(data);
        if client.read_only_detach_requested(&events, &self.server_keybindings) {
            info!(client_id, "read-only client detach requested via keybind");
            self.detach_client(client_id);
            return false;
        }
        let redraw = crate::raw_input::events_require_host_surface_redraw(
            &events,
            self.app.state.redraw_on_focus_gained,
        );
        if redraw {
            client.request_full_redraw();
        }
        redraw
    }

    fn disconnect_all_clients_for_handoff(&mut self) {
        let client_ids = self.clients.keys().copied().collect::<Vec<_>>();
        for client_id in client_ids {
            self.send_client_graphics_cleanup(client_id);
            self.send_to_client(
                client_id,
                ServerMessage::ServerShutdown {
                    reason: Some(crate::server::LIVE_HANDOFF_RELAUNCH_REASON.to_owned()),
                },
            );
            if let Some(client) = self.clients.get_mut(&client_id) {
                client.writer = None;
            }
            let _ = self.remove_client(client_id);
        }
        self.foreground_client_id = None;
        self.sync_foreground_client_state();
        self.resize_shared_runtime_to_effective_size();
    }

    fn attach_terminal_client(
        &mut self,
        client_id: u64,
        terminal_id: String,
        takeover: bool,
    ) -> bool {
        if !self.clients.contains_key(&client_id) {
            return false;
        }
        if self.is_read_only(client_id) {
            warn!(client_id, "ignored terminal attach from a read-only client");
            return false;
        }
        let Some(real_terminal_id) = self.terminal_id_by_string(&terminal_id) else {
            self.send_to_client(
                client_id,
                ServerMessage::ServerShutdown {
                    reason: Some(format!(
                        "terminal attach failed: terminal {terminal_id} not found"
                    )),
                },
            );
            self.remove_client_and_resize_if_needed(client_id);
            return false;
        };

        if let Some(existing_owner) = self.terminal_attach_owners.get(&terminal_id).copied() {
            if existing_owner != client_id && !takeover {
                self.send_to_client(
                    client_id,
                    ServerMessage::ServerShutdown {
                        reason: Some(format!(
                            "terminal attach failed: terminal {terminal_id} already has an attached client; retry with --takeover"
                        )),
                    },
                );
                self.remove_client_and_resize_if_needed(client_id);
                return false;
            }
            if existing_owner != client_id {
                self.send_to_client(
                    existing_owner,
                    ServerMessage::ServerShutdown {
                        reason: Some("terminal attach taken over".to_owned()),
                    },
                );
                self.remove_client_and_resize_if_needed(existing_owner);
            }
        }

        let stamp = self.allocate_activity_stamp();
        let Some(client) = self.clients.get_mut(&client_id) else {
            return false;
        };
        let (cols, rows) = client.terminal_size;
        let cell_size = client.cell_size;
        client.mode = ClientConnectionMode::TerminalAttach {
            terminal_id: terminal_id.clone(),
        };
        client.pending_terminal_attach = false;
        client.reset_render_baseline();
        client.last_activity = stamp;
        let was_foreground = self.foreground_client_id == Some(client_id);
        if was_foreground {
            self.promote_latest_remaining_client();
        }

        info!(client_id, cols, rows, terminal_id = %terminal_id, "terminal attach client connected");
        self.terminal_attach_owners
            .insert(terminal_id.clone(), client_id);
        self.app
            .state
            .direct_attach_resize_locks
            .insert(real_terminal_id.clone());
        if let Some(runtime) = self.app.terminal_runtimes.get(&real_terminal_id) {
            runtime.resize(rows, cols, cell_size.width_px, cell_size.height_px);
        }
        true
    }

    /// Handles a server event. Returns true if the event requires a re-render.
    fn handle_server_event(&mut self, ev: ServerEvent) -> bool {
        let admitted = match &ev {
            ServerEvent::ClientInput { client_id, .. }
            | ServerEvent::ClientAttachScroll { client_id, .. }
            | ServerEvent::ClientClipboardImage { client_id, .. } => {
                let admitted = self.admit_input_sender(*client_id);
                // What a client sent before it learned that it was detached
                // arrives after that.
                if self
                    .clients
                    .get(client_id)
                    .is_some_and(|client| client.detached)
                {
                    return admitted;
                }
                admitted
            }
            _ => false,
        };
        self.apply_server_event(ev) || admitted
    }

    /// Input has its own channel and can overtake the event that registers its
    /// sender, or that attaches it to a terminal. Handle those events first so
    /// that a new client's first keystrokes are not dropped.
    fn admit_input_sender(&mut self, client_id: u64) -> bool {
        let mut changed = false;
        for _ in 0..self.server_event_rx.len() {
            if self
                .clients
                .get(&client_id)
                .is_some_and(|client| !client.pending_terminal_attach)
            {
                break;
            }
            let Ok(event) = self.server_event_rx.try_recv() else {
                break;
            };
            changed |= self.apply_server_event(event);
        }
        changed
    }

    fn apply_server_event(&mut self, ev: ServerEvent) -> bool {
        if self.handoff_in_progress && Self::ignore_client_event_during_handoff(&ev) {
            return false;
        }

        match ev {
            ServerEvent::ClientConnected {
                client_id,
                cols,
                rows,
                cell_width_px,
                cell_height_px,
                keybindings,
                writer,
                render_encoding,
                direct_attach_requested,
                options,
            } => {
                if self.handoff_in_progress {
                    if let Ok(message) =
                        Self::frame_server_message(&ServerMessage::ServerShutdown {
                            reason: Some(crate::server::LIVE_HANDOFF_RELAUNCH_REASON.to_owned()),
                        })
                    {
                        let _ = writer.control.send(message);
                    }
                    return false;
                }
                info!(
                    client_id,
                    cols,
                    rows,
                    cell_width_px,
                    cell_height_px,
                    ?render_encoding,
                    "client connected"
                );
                let last_activity = self.allocate_activity_stamp();
                let mut connection = ClientConnection::new_with_mode(
                    ClientConnectionMode::App,
                    keybindings,
                    (cols, rows),
                    crate::kitty_graphics::HostCellSize {
                        width_px: cell_width_px,
                        height_px: cell_height_px,
                    },
                    crate::terminal_theme::TerminalTheme::default(),
                    None,
                    last_activity,
                    direct_attach_requested,
                    Some(writer),
                );
                connection.read_only = options.read_only;
                let takes_part = connection.takes_part();
                self.clients.insert(client_id, connection);
                if options.detach_others {
                    self.detach_other_clients(client_id);
                }
                if takes_part && self.foreground_client_id.is_none() {
                    self.foreground_client_id = Some(client_id);
                    self.sync_foreground_client_state();
                    self.resize_shared_runtime_to_effective_size();
                } else {
                    self.sync_shared_size();
                }
                self.nudge_handoff_panes_on_first_client_attach();
                true
            }
            ServerEvent::ClientAttachTerminal {
                client_id,
                terminal_id,
                takeover,
            } => self.attach_terminal_client(client_id, terminal_id, takeover),
            ServerEvent::ClientAttachScroll {
                client_id,
                source,
                direction,
                lines,
                column,
                row,
                modifiers,
            } => self.handle_terminal_attach_scroll(
                client_id, source, direction, lines, column, row, modifiers,
            ),
            ServerEvent::ClientInput {
                client_id,
                data,
                received_at,
            } => {
                if self.handoff_in_progress {
                    debug!(
                        client_id,
                        len = data.len(),
                        "ignored client input during handoff"
                    );
                    return false;
                }
                debug!(client_id, len = data.len(), "client input received");
                if self.is_read_only(client_id) {
                    return self.handle_read_only_input(client_id, &data);
                }
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.record_debug_input_received(received_at, Instant::now());
                }
                let terminal_attach_id = self.clients.get(&client_id).and_then(|client| {
                    if let ClientConnectionMode::TerminalAttach { terminal_id } = &client.mode {
                        Some(terminal_id.clone())
                    } else {
                        None
                    }
                });
                if let Some(terminal_id) = terminal_attach_id {
                    if let Some(runtime) = self.runtime_for_terminal_id_string(&terminal_id) {
                        if let Err(err) = apply_terminal_attach_input(runtime, data) {
                            warn!(client_id, terminal_id = %terminal_id, err = %err);
                        } else {
                            if let Some(client) = self.clients.get_mut(&client_id) {
                                client
                                    .record_debug_forwarded_terminal_ids(vec![terminal_id.clone()]);
                            }
                            self.app.arm_input_render_bypass_for_terminal(&terminal_id);
                        }
                    }
                    return false;
                }
                let events = if let Some(client) = self.clients.get_mut(&client_id) {
                    client.raw_input.push_client_chunk(&data)
                } else {
                    Vec::new()
                };
                let host_surface_redraw = crate::raw_input::events_require_host_surface_redraw(
                    &events,
                    self.app.state.redraw_on_focus_gained,
                );
                if host_surface_redraw {
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        client.request_full_redraw();
                    }
                }
                self.update_client_outer_focus_from_events(client_id, &events);
                let interaction = events_include_interaction(&events);
                let foreground_changed = if interaction {
                    self.promote_client_to_foreground(client_id)
                } else {
                    false
                };
                if interaction
                    && self
                        .clients
                        .get(&client_id)
                        .is_some_and(|client| client.is_full_app_client())
                {
                    self.latency_critical_client_id = Some(client_id);
                }
                if foreground_changed {
                    self.resize_shared_runtime_to_effective_size_before_input();
                }
                let theme_changed = self.update_client_host_theme_from_events(client_id, &events);
                let route_result = if self.handoff_restored
                    && data.starts_with(b"\x1b[<")
                    && matches!(data.last(), Some(b'M' | b'm'))
                    && self
                        .app
                        .state
                        .focused_pane_requests_mouse_capture_from(&self.app.terminal_runtimes)
                {
                    if let Some(terminal_id) = self.app.forward_raw_sgr_mouse_to_focused_pane(&data)
                    {
                        let mut route_result = crate::app::ClientInputRouteResult::default();
                        route_result.record_forwarded_terminal(terminal_id);
                        route_result
                    } else {
                        self.app.route_client_events(
                            events,
                            self.foreground_client_id == Some(client_id),
                        )
                    }
                } else {
                    self.app
                        .route_client_events(events, self.foreground_client_id == Some(client_id))
                };
                if route_result.forwarded_to_pty {
                    if let Some(client) = self.clients.get_mut(&client_id) {
                        client.record_debug_forwarded_terminal_ids(
                            route_result.forwarded_terminal_ids.clone(),
                        );
                    }
                }
                if route_result.forwarded_to_pty
                    && self
                        .clients
                        .get(&client_id)
                        .is_some_and(|client| client.is_full_app_client())
                {
                    self.arm_focused_input_latency(Instant::now());
                }
                if self.app.take_config_reloaded_from_disk() {
                    self.reload_server_config(false);
                } else {
                    self.sync_foreground_client_state();
                }

                // Check if the detach keybind was triggered during input processing.
                if self.app.state.detach_requested {
                    self.app.state.detach_requested = false;
                    info!(client_id, "client detach requested via keybind");

                    self.detach_client(client_id);

                    // No re-render needed for remaining clients.
                    false
                } else {
                    host_surface_redraw
                        || foreground_changed
                        || theme_changed
                        || route_result.visual_change
                }
            }
            ServerEvent::ClientClipboardImage {
                client_id,
                extension,
                data,
            } => {
                debug!(
                    client_id,
                    len = data.len(),
                    extension = %extension,
                    "client clipboard image received"
                );
                let accepts_input = self
                    .clients
                    .get(&client_id)
                    .is_some_and(|client| !client.read_only && !client.pending_terminal_attach);
                if !accepts_input {
                    return false;
                }
                match self.write_client_clipboard_image(client_id, &extension, &data) {
                    Ok(path) => self.paste_client_clipboard_image_path(client_id, path),
                    Err(err) => {
                        warn!(client_id, err = %err, "failed to stage client clipboard image");
                        true
                    }
                }
            }
            ServerEvent::ClientResize {
                client_id,
                cols,
                rows,
                cell_width_px,
                cell_height_px,
            } => {
                info!(
                    client_id,
                    cols, rows, cell_width_px, cell_height_px, "client resize"
                );
                let direct_terminal_id = self.clients.get_mut(&client_id).and_then(|client| {
                    let ClientConnectionMode::TerminalAttach { terminal_id } = &client.mode else {
                        return None;
                    };
                    let terminal_id = terminal_id.clone();
                    client.terminal_size = (cols, rows);
                    client.cell_size = crate::kitty_graphics::HostCellSize {
                        width_px: cell_width_px,
                        height_px: cell_height_px,
                    };
                    client.reset_render_baseline();
                    Some(terminal_id)
                });
                if let Some(terminal_id) = direct_terminal_id {
                    if let Some(runtime) = self.runtime_for_terminal_id_string(&terminal_id) {
                        runtime.resize(rows, cols, cell_width_px, cell_height_px);
                    }
                    return true;
                }
                let should_resize_shared = self.foreground_client_id == Some(client_id)
                    || self.foreground_client_id.is_none() && !self.is_read_only(client_id);
                let own_size_changed;
                if let Some(client) = self.clients.get_mut(&client_id) {
                    own_size_changed = client.terminal_size != (cols, rows);
                    client.terminal_size = (cols, rows);
                    client.cell_size = crate::kitty_graphics::HostCellSize {
                        width_px: cell_width_px,
                        height_px: cell_height_px,
                    };
                    client.request_full_redraw();
                } else {
                    return false;
                }
                if should_resize_shared {
                    self.promote_client_to_foreground(client_id);
                    self.resize_shared_runtime_to_effective_size();
                    return true;
                }
                self.sync_shared_size() || own_size_changed
            }
            ServerEvent::ClientRequestedFullFrame { client_id } => {
                let Some(client) = self.clients.get_mut(&client_id) else {
                    return false;
                };
                warn!(client_id, "client lost frame sync, sending a full frame");
                client.request_full_redraw();
                true
            }
            ServerEvent::ClientDetach { client_id } => {
                info!(client_id, "client detached");
                self.remove_client_and_resize_if_needed(client_id);
                true
            }
            ServerEvent::ClientDisconnected { client_id } => {
                info!(client_id, "client disconnected");
                self.remove_client_and_resize_if_needed(client_id);
                true
            }
            ServerEvent::QuitSignal => {
                // The quit check at the top of the loop handles this.
                // No render needed — the next iteration will initiate shutdown.
                false
            }
        }
    }

    fn ignore_client_event_during_handoff(ev: &ServerEvent) -> bool {
        !matches!(
            ev,
            ServerEvent::ClientConnected { .. }
                | ServerEvent::ClientDisconnected { .. }
                | ServerEvent::QuitSignal
        )
    }

    fn record_debug_pty_dirty_for_pending_inputs(&mut self, dirty_at: Instant) {
        let client_ids = self.clients.keys().copied().collect::<Vec<_>>();
        for client_id in client_ids {
            let terminal_ids = self
                .clients
                .get(&client_id)
                .map(|client| client.pending_debug_terminal_ids().to_vec())
                .unwrap_or_default();
            let app_response = self.take_latest_pty_app_response_duration(&terminal_ids);
            if let Some(client) = self.clients.get_mut(&client_id) {
                client.record_debug_pty_dirty(dirty_at, app_response);
            }
        }
    }

    fn take_latest_pty_app_response_duration(&self, terminal_ids: &[String]) -> Option<Duration> {
        if terminal_ids.is_empty() {
            return None;
        }
        #[cfg(unix)]
        {
            self.app
                .terminal_runtimes
                .iter()
                .filter(|(terminal_id, _)| {
                    terminal_ids.iter().any(|id| id == &terminal_id.to_string())
                })
                .map(|(_, runtime)| runtime)
                .filter_map(|runtime| runtime.take_pty_app_response_timing())
                .max_by_key(|timing| timing.read_at)
                .map(|timing| timing.duration)
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    /// Drains API requests with shutdown awareness.
    ///
    /// During shutdown, remaining requests get a `server_unavailable` error.
    /// Otherwise this handles one bounded batch.
    fn drain_api_requests_with_shutdown_check(&mut self) -> bool {
        if self.shutting_down {
            while let Ok(msg) = self.app.api_rx.try_recv() {
                self.handle_api_request_with_shutdown_check(msg);
            }
            return false;
        }

        let started = Instant::now();
        let mut changed = false;
        for _ in 0..EXTERNAL_EVENT_DRAIN_LIMIT {
            let Ok(msg) = self.app.api_rx.try_recv() else {
                break;
            };
            changed |= self.handle_api_request_with_shutdown_check(msg);
            if self.shutting_down
                || self.app.state.should_quit
                || self.should_yield_external_drain(started)
            {
                break;
            }
        }
        changed
    }

    /// Handles a single API request with shutdown awareness.
    ///
    /// Also forwards any toast notifications that result from the API request
    /// to connected clients.
    fn handle_api_request_with_shutdown_check(&mut self, msg: api::ApiRequestMessage) -> bool {
        if self.shutting_down {
            // During shutdown, respond with server_unavailable.
            let response = serde_json::to_string(&api::schema::ErrorResponse {
                id: msg.request.id,
                error: api::schema::ErrorBody {
                    code: "server_unavailable".into(),
                    message: "server is shutting down".into(),
                },
            })
            .unwrap_or_else(|_| {
                r#"{"id":"","error":{"code":"server_unavailable","message":"server is shutting down"}}"#
                    .to_string()
            });
            let _ = msg.respond_to.send(response);
            return false;
        }

        if let api::schema::Method::ServerLiveHandoff(params) = &msg.request.method {
            let result = self.perform_guarded_live_handoff(params.clone());
            let handed_off = result.is_ok();
            let response = match result {
                Ok(()) => serde_json::to_string(&api::schema::SuccessResponse {
                    id: msg.request.id,
                    result: api::schema::ResponseResult::Ok {},
                }),
                Err(err) => serde_json::to_string(&api::schema::ErrorResponse {
                    id: msg.request.id,
                    error: api::schema::ErrorBody {
                        code: "handoff_failed".into(),
                        message: err.to_string(),
                    },
                }),
            }
            .unwrap_or_else(|_| "{}".to_string());
            let _ = msg.respond_to.send(response);
            if handed_off {
                // Exiting right away would cut the connection before the
                // caller learns that the handoff worked.
                if let Some(written) = msg.response_written {
                    if written.recv_timeout(HANDOFF_RESPONSE_TIMEOUT)
                        == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
                    {
                        warn!("timed out sending the live handoff response");
                    }
                }
                self.finish_live_handoff();
            }
            return true;
        }

        let Some(msg) = self.app.offload_large_pane_read(msg) else {
            return false;
        };

        let mut changed = api::request_changes_ui(&msg.request);
        let skip_default_session = matches!(
            &msg.request.method,
            api::schema::Method::ServerStop(_) | api::schema::Method::ServerLiveHandoff(_)
        );
        changed |= self.drain_all_internal_events_with_forwarding();

        let toast_before = self.app.state.toast.clone();

        self.sync_foreground_client_state();
        let response = if matches!(
            &msg.request.method,
            api::schema::Method::ServerReloadConfig(_)
        ) {
            let report = self.reload_server_config(true);
            serde_json::to_string(&api::schema::SuccessResponse {
                id: msg.request.id.clone(),
                result: api::schema::ResponseResult::ConfigReload {
                    status: report.status,
                    diagnostics: report.diagnostics,
                },
            })
            .unwrap_or_else(|err| {
                serde_json::to_string(&api::schema::ErrorResponse {
                    id: String::new(),
                    error: api::schema::ErrorBody {
                        code: "serialization_error".into(),
                        message: err.to_string(),
                    },
                })
                .unwrap_or_else(|_| "{}".to_string())
            })
        } else {
            self.app
                .handle_api_request_after_internal_events_drained(msg.request)
        };
        let _ = msg.respond_to.send(response);

        // Forward new toast state only when a client-local delivery mode is selected.
        // Gmux delivery renders the toast in-frame and must not ask clients to
        // show a terminal or system notification.
        let toast_after = self.app.state.toast.clone();
        if should_forward_toast_to_clients(self.app.state.toast_config.delivery)
            && toast_after.is_some()
            && toast_after != toast_before
        {
            if let Some(toast) = &toast_after {
                let msg_text = format!("{}: {}", toast.title, toast.context);
                debug!(msg = %msg_text, "forwarding toast notification from API request");
                self.send_to_foreground_client(ServerMessage::Notify {
                    kind: toast_notify_kind(self.app.state.toast_config.delivery)
                        .expect("toast forwarding requires a client notification kind"),
                    message: msg_text,
                });
            }
        }

        if !skip_default_session
            && !self.is_recovering_from_panic()
            && latest_app_client(&self.clients).is_some()
        {
            changed |= self.app.ensure_default_session();
        }

        changed
    }

    /// Sends an alert to whoever is attached to the pane's terminal, or else to
    /// the app client used last.
    fn send_pane_alert(&mut self, pane_id: PaneId, message: ServerMessage) {
        let attached = self
            .app
            .state
            .session_tab_entries()
            .find_map(|entry| entry.tab.terminal_id(pane_id))
            .map(|terminal_id| terminal_attach_client_ids(&self.clients, &terminal_id.to_string()))
            .unwrap_or_default();
        if attached.is_empty() {
            self.send_to_foreground_client(message);
            return;
        }
        for client_id in attached {
            self.send_to_client(client_id, message.clone());
        }
    }

    fn forward_pane_alert(&mut self, pane_id: PaneId, alert: &PaneAlert) {
        match alert {
            PaneAlert::Bell => {
                if self.app.state.bell_config.host {
                    self.send_pane_alert(pane_id, ServerMessage::Bell);
                }
            }
            PaneAlert::Notification { .. } => {
                let Some(kind) = toast_notify_kind(self.app.state.toast_delivery()) else {
                    return;
                };
                if let Some((title, text)) = self.app.state.toast_text_for_alert(pane_id, alert) {
                    let message = format!("{title}: {text}");
                    self.send_pane_alert(pane_id, ServerMessage::Notify { kind, message });
                }
            }
        }
    }

    /// Tells every client what the focused pane wants from the outer terminal.
    fn stream_host_state(&mut self) {
        let focused = self.app.focused_host_state();
        let changed = self.clients.iter().filter_map(|(&client_id, client)| {
            let state = match &client.mode {
                // Its keys only reach the detach binding.
                ClientConnectionMode::App if client.read_only => crate::host_state::HostState {
                    all_keys: false,
                    ..focused
                },
                ClientConnectionMode::App if client.is_full_app_client() => focused,
                ClientConnectionMode::App => return None,
                ClientConnectionMode::TerminalAttach { terminal_id } => {
                    self.app.attached_host_state(terminal_id)
                }
            };
            (client.host_state != state).then_some((client_id, state))
        });
        for (client_id, state) in changed.collect::<Vec<_>>() {
            if self.send_to_client(client_id, ServerMessage::HostState(state)) {
                if let Some(client) = self.clients.get_mut(&client_id) {
                    client.host_state = state;
                }
            }
        }
    }

    fn stream_host_mouse_capture_mode(&mut self) {
        let enabled = self
            .app
            .state
            .should_capture_host_mouse_from(&self.app.terminal_runtimes);
        let serialized = match Self::frame_server_message(&ServerMessage::MouseCapture { enabled })
        {
            Ok(framed) => framed,
            Err(err) => {
                warn!(err = %err, "failed to serialize mouse capture mode for clients");
                return;
            }
        };

        let mut broken_clients: Vec<u64> = Vec::new();
        for (&client_id, client) in &mut self.clients {
            // A read-only client's terminal keeps the mouse, so that text can be
            // selected there.
            if !client.takes_part() {
                continue;
            }
            if client.host_mouse_capture_active == Some(enabled) {
                continue;
            }
            let Some(writer) = &client.writer else {
                continue;
            };
            if writer.control.send(serialized.clone()).is_err() {
                debug!(
                    client_id,
                    "client writer channel closed during mouse capture update"
                );
                broken_clients.push(client_id);
                continue;
            }
            client.host_mouse_capture_active = Some(enabled);
        }

        for client_id in broken_clients {
            self.remove_client_and_resize_if_needed(client_id);
        }
    }

    /// Renders the current state to client-sized virtual buffers and streams
    /// frames to all connected clients.
    fn render_focused_latency_update_and_stream(&mut self, now: Instant) -> FocusedRender {
        crate::render_prof::event("focused_latency.attempt");
        let focused_started = crate::render_prof::timer();
        macro_rules! focused_fallback {
            ($reason:literal) => {{
                crate::render_prof::event(concat!("focused_latency_fallback.", $reason));
                crate::render_prof::duration_since("focused_latency.total", focused_started);
                return FocusedRender::TryRetained;
            }};
        }
        // Collected patches are gone from the panes, so the retained path would
        // find nothing left to draw.
        macro_rules! focused_needs_full {
            ($reason:literal) => {{
                crate::render_prof::event(concat!("focused_latency_fallback.", $reason));
                crate::render_prof::duration_since("focused_latency.total", focused_started);
                return FocusedRender::NeedsFull;
            }};
        }
        macro_rules! focused_success {
            ($reason:literal) => {{
                crate::render_prof::event("focused_latency.success");
                crate::render_prof::event(concat!("focused_latency_success.", $reason));
                crate::render_prof::duration_since("focused_latency.total", focused_started);
                return FocusedRender::Done;
            }};
        }

        if !self.retained_pty_update_allowed_by_app_state() {
            focused_fallback!("unsafe_app_state");
        }
        self.compute_foreground_pane_geometry();

        let render_targets = render_targets(&self.clients, self.foreground_client_id);
        let app_target_count = render_targets
            .iter()
            .filter(|(_, _, _, _, mode)| matches!(mode, ClientConnectionMode::App))
            .count();
        if app_target_count == 0 {
            focused_fallback!("no_app_target");
        }

        let Some(canonical_snapshot) = self.last_app_frame.clone() else {
            focused_fallback!("no_last_frame");
        };
        if canonical_snapshot.active_size != self.effective_size {
            focused_fallback!("frame_size_mismatch");
        }
        if self.foreground_client_id != Some(canonical_snapshot.active_client_id) {
            focused_fallback!("active_client_mismatch");
        }

        let active_client_id = canonical_snapshot.active_client_id;
        let Some(active_client) = self.clients.get(&active_client_id) else {
            focused_fallback!("client_missing");
        };
        let active_cell_size = active_client.cell_size;
        if self.app.state.kitty_graphics_enabled && !active_client.graphics_cache.is_empty() {
            focused_fallback!("graphics_cache_active");
        }
        if active_client.graphics_surface_reset_pending {
            focused_fallback!("graphics_surface_reset");
        }
        if self.app.state.kitty_graphics_enabled
            && active_cell_size.is_known()
            && crate::kitty_graphics::has_visible_pane_graphics(
                &self.app.state,
                &self.app.terminal_runtimes,
                active_cell_size,
            )
        {
            focused_fallback!("visible_kitty_graphics");
        }

        let Some(ws_idx) = self.app.state.session_index() else {
            focused_fallback!("no_session");
        };
        let focused_pane_id = self
            .focused_input_pane_id
            .or_else(|| self.app.state.session().and_then(|ws| ws.focused_pane_id()));
        let Some(focused_pane_id) = focused_pane_id else {
            focused_fallback!("no_focused_pane");
        };
        let pane_infos = self.app.state.view.pane_infos.clone();
        let Some(focused_info) = pane_infos
            .iter()
            .find(|info| info.id == focused_pane_id)
            .cloned()
        else {
            focused_fallback!("focused_pane_not_visible");
        };

        let canonical_frame = canonical_snapshot.frame.as_ref();
        if !rect_fits_frame(focused_info.inner_rect, canonical_frame) {
            focused_fallback!("focused_rect_outside_frame");
        }

        let Some(focused_runtime) = self.app.state.runtime_for_pane_in_session_at(
            &self.app.terminal_runtimes,
            ws_idx,
            focused_pane_id,
        ) else {
            focused_fallback!("missing_focused_runtime");
        };
        let focused_patch = match focused_runtime.collect_dirty_patch(
            focused_info.inner_rect.width,
            focused_info.inner_rect.height,
        ) {
            crate::pane::TerminalDirtyPatchOutcome::Clean => None,
            crate::pane::TerminalDirtyPatchOutcome::Fallback => {
                focused_fallback!("focused_dirty_patch_fallback");
            }
            crate::pane::TerminalDirtyPatchOutcome::Patch(patch) => Some(patch),
        };

        let next_cursor = crate::server::render_stream::focused_terminal_cursor(
            &self.app.state,
            &self.app.terminal_runtimes,
        );

        let mut frame = canonical_snapshot.frame.as_ref().clone();
        let mut changed = false;
        if let Some(patch) = focused_patch {
            if dirty_patch_intersects_hyperlinks(canonical_frame, focused_info.inner_rect, &patch) {
                focused_needs_full!("focused_hyperlink_intersection");
            }
            if !apply_terminal_dirty_patch(&mut frame, focused_info.inner_rect, patch) {
                focused_needs_full!("focused_patch_apply_failed");
            }
            changed = true;
        }
        if frame.cursor != next_cursor {
            frame.cursor = next_cursor;
            changed = true;
        }

        if !changed {
            if self.latency_background_render_due(now) {
                self.clear_latency_background_dirty();
                focused_fallback!("background_due");
            }
            self.note_latency_background_skipped(now);
            focused_success!("focused_clean_background_deferred");
        }

        let patch_budget_started = Instant::now();
        let mut background_skipped = false;
        for info in pane_infos.iter().filter(|info| info.id != focused_pane_id) {
            if patch_budget_started.elapsed() >= LATENCY_OPPORTUNISTIC_PATCH_BUDGET {
                background_skipped = true;
                crate::render_prof::event("focused_latency.background_budget_exhausted");
                break;
            }
            if !rect_fits_frame(info.inner_rect, canonical_frame) {
                background_skipped = true;
                continue;
            }
            let Some(runtime) = self.app.state.runtime_for_pane_in_session_at(
                &self.app.terminal_runtimes,
                ws_idx,
                info.id,
            ) else {
                background_skipped = true;
                continue;
            };
            match runtime.try_collect_dirty_patch(info.inner_rect.width, info.inner_rect.height) {
                Some(crate::pane::TerminalDirtyPatchOutcome::Clean) => {
                    crate::render_prof::event("focused_latency.background_clean");
                }
                Some(crate::pane::TerminalDirtyPatchOutcome::Patch(patch)) => {
                    if dirty_patch_intersects_hyperlinks(canonical_frame, info.inner_rect, &patch) {
                        focused_needs_full!("background_hyperlink_intersection");
                    }
                    if !apply_terminal_dirty_patch(&mut frame, info.inner_rect, patch) {
                        focused_needs_full!("background_patch_apply_failed");
                    }
                    changed = true;
                    crate::render_prof::event("focused_latency.background_patch");
                }
                Some(crate::pane::TerminalDirtyPatchOutcome::Fallback) => {
                    background_skipped = true;
                    crate::render_prof::event("focused_latency.background_fallback_deferred");
                }
                None => {
                    background_skipped = true;
                    crate::render_prof::event("focused_latency.background_lock_busy");
                }
            }
        }

        if background_skipped {
            self.note_latency_background_skipped(now);
        } else {
            self.clear_latency_background_dirty();
        }

        if !changed {
            focused_success!("clean_no_cursor_change");
        }

        let snapshot = self.store_app_frame_snapshot(frame, ServerRenderDebug::default());
        let mut focused_targets = render_targets
            .into_iter()
            .filter(|(_, _, _, _, mode)| matches!(mode, ClientConnectionMode::App))
            .collect::<Vec<_>>();
        if let Some(latency_client_id) = self.latency_critical_client_id {
            focused_targets.sort_by_key(|(client_id, _, _, is_foreground, _)| {
                if *client_id == latency_client_id {
                    0
                } else if *is_foreground {
                    1
                } else {
                    2
                }
            });
        }
        let target_count = focused_targets.len().min(usize::from(u16::MAX)) as u16;
        let mut broken_clients = Vec::new();
        let mut attempted_send = false;
        let mut sent_any = false;
        for (client_id, size, cell_size, is_foreground, _mode) in focused_targets {
            attempted_send = true;
            if self.stream_frame_to_client(
                client_id,
                snapshot.frame.clone(),
                size,
                cell_size,
                is_foreground,
                ServerFrameDebugContext {
                    target_count,
                    ..Default::default()
                },
                &mut broken_clients,
            ) {
                sent_any = true;
            }
        }
        for broken_client in broken_clients {
            self.remove_client_and_resize_if_needed(broken_client);
        }
        if !attempted_send {
            focused_success!("no_target");
        }
        if sent_any {
            self.latency_critical_client_id = None;
            focused_success!("sent");
        }
        focused_needs_full!("send_failed");
    }

    fn render_retained_pty_update_and_stream(&mut self) -> bool {
        crate::render_prof::event("retained.attempt");
        let retained_started = crate::render_prof::timer();
        macro_rules! retained_fallback {
            ($reason:literal) => {{
                crate::render_prof::event(concat!("retained_fallback.", $reason));
                crate::render_prof::duration_since("retained.total", retained_started);
                return false;
            }};
        }
        macro_rules! retained_success {
            ($reason:literal) => {{
                crate::render_prof::event("retained.success");
                crate::render_prof::event(concat!("retained_success.", $reason));
                crate::render_prof::duration_since("retained.total", retained_started);
                return true;
            }};
        }

        if !self.retained_pty_update_allowed_by_app_state() {
            retained_fallback!("unsafe_app_state");
        }
        self.compute_foreground_pane_geometry();

        let render_targets = render_targets(&self.clients, self.foreground_client_id);
        if render_targets.is_empty() {
            retained_fallback!("no_target");
        }
        let app_target_count = render_targets
            .iter()
            .filter(|(_, _, _, _, mode)| matches!(mode, ClientConnectionMode::App))
            .count();
        if app_target_count == 0 {
            retained_fallback!("no_app_target");
        }
        let latency_critical_retained_client_id =
            self.latency_critical_client_id.filter(|client_id| {
                app_target_count > 1
                    && self
                        .clients
                        .get(client_id)
                        .is_some_and(|client| client.is_full_app_client())
                    && render_targets
                        .iter()
                        .any(|(target_client_id, _, _, _, mode)| {
                            target_client_id == client_id
                                && matches!(mode, ClientConnectionMode::App)
                        })
            });
        let Some(canonical_snapshot) = self.last_app_frame.clone() else {
            retained_fallback!("no_last_frame");
        };
        if canonical_snapshot.active_size != self.effective_size {
            retained_fallback!("frame_size_mismatch");
        }
        if self.foreground_client_id != Some(canonical_snapshot.active_client_id) {
            retained_fallback!("active_client_mismatch");
        }

        let active_client_id = canonical_snapshot.active_client_id;
        let Some(active_client) = self.clients.get(&active_client_id) else {
            retained_fallback!("client_missing");
        };
        let active_cell_size = active_client.cell_size;
        if self.app.state.kitty_graphics_enabled && !active_client.graphics_cache.is_empty() {
            retained_fallback!("graphics_cache_active");
        }
        if active_client.graphics_surface_reset_pending {
            retained_fallback!("graphics_surface_reset");
        }
        if self.app.state.kitty_graphics_enabled
            && active_cell_size.is_known()
            && crate::kitty_graphics::has_visible_pane_graphics(
                &self.app.state,
                &self.app.terminal_runtimes,
                active_cell_size,
            )
        {
            retained_fallback!("visible_kitty_graphics");
        }

        let Some(ws_idx) = self.app.state.session_index() else {
            retained_fallback!("no_session");
        };
        let pane_infos = self.app.state.view.pane_infos.clone();
        if pane_infos.is_empty() {
            retained_fallback!("no_pane_info");
        }

        let canonical_frame = canonical_snapshot.frame.as_ref();
        for info in &pane_infos {
            if !rect_fits_frame(info.inner_rect, canonical_frame) {
                retained_fallback!("pane_rect_outside_frame");
            }
        }

        let mut patches = Vec::new();
        for info in pane_infos {
            let Some(runtime) = self.app.state.runtime_for_pane_in_session_at(
                &self.app.terminal_runtimes,
                ws_idx,
                info.id,
            ) else {
                retained_fallback!("missing_runtime");
            };
            match runtime.collect_dirty_patch(info.inner_rect.width, info.inner_rect.height) {
                crate::pane::TerminalDirtyPatchOutcome::Clean => {
                    crate::render_prof::event("retained.pane_clean");
                }
                crate::pane::TerminalDirtyPatchOutcome::Fallback => {
                    retained_fallback!("dirty_patch_fallback");
                }
                crate::pane::TerminalDirtyPatchOutcome::Patch(patch) => {
                    crate::render_prof::event("retained.pane_patch");
                    crate::render_prof::counter("retained.patch_rows", patch.rows.len() as u64);
                    if dirty_patch_intersects_hyperlinks(canonical_frame, info.inner_rect, &patch) {
                        retained_fallback!("hyperlink_intersection");
                    }
                    patches.push((info.inner_rect, patch));
                }
            }
        }

        let next_cursor = crate::server::render_stream::focused_terminal_cursor(
            &self.app.state,
            &self.app.terminal_runtimes,
        );

        let mut broken_clients = Vec::new();
        let mut attempted_send = false;
        let mut sent_any = false;
        let mut frame = canonical_snapshot.frame.as_ref().clone();
        let patched = !patches.is_empty();
        for (inner_rect, patch) in patches {
            if !apply_terminal_dirty_patch(&mut frame, inner_rect, patch) {
                retained_fallback!("patch_apply_failed");
            }
        }
        let cursor_changed = frame.cursor != next_cursor;
        frame.cursor = next_cursor;

        if !patched && !cursor_changed {
            retained_success!("clean_no_cursor_change");
        }

        let snapshot = self.store_app_frame_snapshot(frame, ServerRenderDebug::default());
        let mut retained_targets = render_targets
            .into_iter()
            .filter(|(_, _, _, _, mode)| matches!(mode, ClientConnectionMode::App))
            .collect::<Vec<_>>();
        if let Some(latency_client_id) = latency_critical_retained_client_id {
            retained_targets.sort_by_key(|(client_id, _, _, is_foreground, _)| {
                if *client_id == latency_client_id {
                    0
                } else if *is_foreground {
                    1
                } else {
                    2
                }
            });
        }
        let target_count = retained_targets.len().min(usize::from(u16::MAX)) as u16;
        for (client_id, size, cell_size, is_foreground, _mode) in retained_targets {
            attempted_send = true;
            if self.stream_frame_to_client(
                client_id,
                snapshot.frame.clone(),
                size,
                cell_size,
                is_foreground,
                ServerFrameDebugContext {
                    target_count,
                    ..Default::default()
                },
                &mut broken_clients,
            ) {
                sent_any = true;
            }
        }
        for broken_client in broken_clients {
            self.remove_client_and_resize_if_needed(broken_client);
        }
        if !attempted_send {
            retained_success!("clean_no_cursor_change");
        }
        if sent_any {
            self.latency_critical_client_id = None;
            retained_success!("sent");
        }
        retained_fallback!("send_failed");
    }

    fn retained_pty_update_allowed_by_app_state(&self) -> bool {
        self.app.state.mode == app::Mode::Terminal
            && self.app.state.selection.is_none()
            && self.app.state.copy_mode.is_none()
            && self.app.state.context_menu.is_none()
            && self.app.state.toast.is_none()
            // A patch would paint over popups that cover its pane.
            && self
                .app
                .state
                .session()
                .and_then(|session| session.active_tab())
                .is_none_or(|tab| tab.popup_panes.is_empty())
            && !self.app.full_redraw_pending
    }

    fn store_app_frame_snapshot(
        &mut self,
        frame: FrameData,
        debug: ServerRenderDebug,
    ) -> Arc<AppFrameSnapshot> {
        let generation = self.next_app_snapshot_generation;
        self.next_app_snapshot_generation = self.next_app_snapshot_generation.saturating_add(1);
        let snapshot = Arc::new(AppFrameSnapshot::new(
            generation,
            self.foreground_client_id.unwrap_or_default(),
            frame,
            debug,
        ));
        self.last_app_frame = Some(snapshot.clone());
        snapshot
    }

    fn render_shared_app_snapshot(&mut self) -> Arc<AppFrameSnapshot> {
        let (cols, rows) = self.effective_size;
        let area = Rect::new(0, 0, cols, rows);
        let active_client_id = self.foreground_client_id.unwrap_or_default();
        let cell_size = self
            .clients
            .get(&active_client_id)
            .map(|client| client.cell_size)
            .unwrap_or_default();
        let render_cell_size = if self.app.state.kitty_graphics_enabled && cell_size.is_known() {
            cell_size
        } else {
            crate::kitty_graphics::HostCellSize::default()
        };
        let debug_render_started = Instant::now();
        let render_started = crate::render_prof::timer();
        let (buffer, cursor) = crate::server::render_stream::render_virtual_with_runtime_registry(
            &mut self.app.state,
            &self.app.terminal_runtimes,
            area,
            true,
            render_cell_size,
        );
        let render_duration = debug_render_started.elapsed();
        crate::render_prof::duration_since("full_render.render_virtual", render_started);
        let debug_frame_build_started = Instant::now();
        let details = crate::server::render_stream::take_drawn_details(
            &self.app.state,
            &self.app.terminal_runtimes,
        );
        let frame_started = crate::render_prof::timer();
        let frame = FrameData::from_ratatui_buffer_with_hyperlinks_and_decorations(
            &buffer,
            cursor,
            &details.hyperlinks,
            &details.decorations,
        );
        crate::render_prof::duration_since("full_render.frame_build", frame_started);
        let frame_build_duration = debug_frame_build_started.elapsed();
        self.store_app_frame_snapshot(
            frame,
            ServerRenderDebug {
                render_us: Some(debug_duration_us(render_duration)),
                frame_build_us: Some(debug_duration_us(frame_build_duration)),
            },
        )
    }

    /// Queues `frame` for one client together with its host graphics changes.
    fn stream_frame_to_client(
        &mut self,
        client_id: u64,
        frame: Arc<FrameData>,
        target_size: (u16, u16),
        cell_size: crate::kitty_graphics::HostCellSize,
        allow_graphics: bool,
        debug_context: ServerFrameDebugContext,
        broken_clients: &mut Vec<u64>,
    ) -> bool {
        let Some(client) = self.clients.get_mut(&client_id) else {
            crate::render_prof::event("client_frame.client_missing");
            return false;
        };
        client.revoke_unsent_graphics();

        let encode_graphics =
            allow_graphics && self.app.state.kitty_graphics_enabled && cell_size.is_known();
        let mut graphics = crate::kitty_graphics::GraphicsCommands::default();
        let mut graphics_base = None;
        let mut graphics_us = None;
        if encode_graphics
            || client.graphics_surface_reset_pending
            || !client.graphics_cache.is_empty()
        {
            let graphics_started = Instant::now();
            let mut next_cache = client.graphics_cache.clone();
            if client.graphics_surface_reset_pending || !encode_graphics {
                graphics = next_cache.clear_bytes().into();
            }
            if encode_graphics {
                crate::kitty_graphics::local_pane_graphics(
                    &self.app.state,
                    &self.app.terminal_runtimes,
                    cell_size,
                    &mut next_cache,
                    &mut graphics,
                );
                graphics_us = Some(debug_duration_us(graphics_started.elapsed()));
                crate::render_prof::duration(
                    "client_frame.graphics_encode",
                    graphics_started.elapsed(),
                );
            }
            graphics_base = Some(GraphicsBase {
                cache: std::mem::replace(&mut client.graphics_cache, next_cache),
                surface_reset_pending: std::mem::take(&mut client.graphics_surface_reset_pending),
            });
        }

        let mut debug_timing = client.take_frame_debug_timing(Instant::now());
        if let Some(timing) = &mut debug_timing {
            debug_context.apply_to(timing);
            timing.server_graphics_us = graphics_us;
        }
        let Some(writer) = &client.writer else {
            crate::render_prof::event("client_frame.writer_missing");
            return false;
        };
        match writer.render.publish(RenderJob {
            frame,
            graphics,
            images_shown: !client.graphics_cache.is_empty(),
            graphics_base,
            target_size,
            debug_timing,
        }) {
            Ok(()) => {
                crate::render_prof::event("client_frame.queued");
                true
            }
            Err(OutboxDisconnected) => {
                debug!(client_id, "client writer channel closed, marking as broken");
                crate::render_prof::event("client_frame.writer_disconnected");
                broken_clients.push(client_id);
                false
            }
        }
    }

    fn render_and_stream(&mut self) {
        let full_started = crate::render_prof::timer();
        let _ = self.latency_critical_client_id.take();
        let render_targets = render_targets(&self.clients, self.foreground_client_id);
        let target_count = render_targets.len().min(usize::from(u16::MAX)) as u16;

        if render_targets.is_empty() {
            let (cols, rows) = self.effective_size;
            let area = Rect::new(0, 0, cols, rows);
            let resize_panes = self.app.state.view.pane_infos.is_empty();
            if resize_panes {
                crate::ui::compute_view_with_runtime_registry(
                    &mut self.app.state,
                    &self.app.terminal_runtimes,
                    area,
                );
            } else {
                crate::ui::compute_view_without_resizing_panes(
                    &mut self.app.state,
                    &self.app.terminal_runtimes,
                    area,
                );
            }
            self.app.full_redraw_pending = false;
            crate::render_prof::duration_since("full_render.total", full_started);
            debug!(
                cols,
                rows, resize_panes, "updated the layout with no attached clients"
            );
            return;
        }

        let has_app_targets = render_targets
            .iter()
            .any(|(_, _, _, _, mode)| matches!(mode, ClientConnectionMode::App));
        let shared_app_render = if has_app_targets {
            Some(self.render_shared_app_snapshot())
        } else {
            None
        };

        let mut broken_clients: Vec<u64> = Vec::new();
        for (client_id, (cols, rows), cell_size, _is_foreground, mode) in render_targets {
            let mut debug_context = ServerFrameDebugContext {
                target_count,
                ..Default::default()
            };
            let frame = match mode {
                ClientConnectionMode::App => {
                    let snapshot = match shared_app_render.as_ref() {
                        Some(snapshot) => snapshot,
                        None => continue,
                    };
                    debug_assert_eq!(
                        snapshot.active_size,
                        (snapshot.frame.width, snapshot.frame.height)
                    );
                    debug_assert_eq!(
                        Some(snapshot.active_client_id),
                        self.foreground_client_id.or(Some(0))
                    );
                    let _snapshot_age = snapshot.created_at.elapsed();
                    crate::render_prof::counter("app_snapshot.generation", snapshot.generation);
                    debug_context.render = snapshot.debug;
                    self.stream_frame_to_client(
                        client_id,
                        snapshot.frame.clone(),
                        (cols, rows),
                        cell_size,
                        Some(client_id) == self.foreground_client_id,
                        debug_context,
                        &mut broken_clients,
                    );
                    continue;
                }
                ClientConnectionMode::TerminalAttach { terminal_id } => {
                    let Some(runtime) = self.runtime_for_terminal_id_string(&terminal_id) else {
                        self.send_to_client(
                            client_id,
                            ServerMessage::ServerShutdown {
                                reason: Some(format!(
                                    "terminal attach ended: terminal {terminal_id} not found"
                                )),
                            },
                        );
                        broken_clients.push(client_id);
                        continue;
                    };
                    let area = Rect::new(0, 0, cols, rows);
                    let debug_render_started = Instant::now();
                    let render_started = crate::render_prof::timer();
                    let (buffer, cursor) =
                        crate::server::render_stream::render_terminal_virtual(runtime, area);
                    let render_duration = debug_render_started.elapsed();
                    crate::render_prof::duration_since(
                        "full_render.render_terminal_virtual",
                        render_started,
                    );
                    let debug_frame_build_started = Instant::now();
                    let details = runtime.take_drawn_details();
                    let frame_started = crate::render_prof::timer();
                    let frame = FrameData::from_ratatui_buffer_with_hyperlinks_and_decorations(
                        &buffer,
                        cursor,
                        &details.hyperlinks,
                        &details.decorations,
                    );
                    crate::render_prof::duration_since("full_render.frame_build", frame_started);
                    debug_context.render = ServerRenderDebug {
                        render_us: Some(debug_duration_us(render_duration)),
                        frame_build_us: Some(debug_duration_us(
                            debug_frame_build_started.elapsed(),
                        )),
                    };
                    frame
                }
            };
            self.stream_frame_to_client(
                client_id,
                Arc::new(frame),
                (cols, rows),
                cell_size,
                false,
                debug_context,
                &mut broken_clients,
            );
        }

        if !broken_clients.is_empty() {
            for client_id in broken_clients {
                self.remove_client_and_resize_if_needed(client_id);
            }
        }
        self.compute_foreground_view_geometry();

        let (cols, rows) = self.effective_size;
        self.app.full_redraw_pending = false;
        crate::render_prof::duration_since("full_render.total", full_started);
        debug!(cols, rows, foreground_client_id = ?self.foreground_client_id, "rendered virtual frame(s)");
    }

    /// Handle scheduled tasks for the headless server.
    ///
    /// Similar to `App::handle_scheduled_tasks` but without resize polling
    /// (the server doesn't have a terminal to resize).
    fn handle_scheduled_tasks_headless(&mut self, now: Instant, _geometry_dirty: bool) -> bool {
        let mut changed = false;

        self.app.sync_headless_animation_timer(now);

        // No resize polling needed — server has no terminal.
        // Client resize messages drive size changes instead.

        if self
            .app
            .config_diagnostic_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.app.config_diagnostic_deadline = None;
            self.app.state.config_diagnostic = None;
            changed = true;
        }

        if self
            .app
            .toast_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.app.toast_deadline = None;
            self.app.state.toast = None;
            changed = true;
        }

        if self
            .app
            .copy_feedback_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.app.copy_feedback_deadline = None;
            self.app.state.copy_feedback = None;
            changed = true;
        }

        if self
            .app
            .next_animation_tick
            .is_some_and(|deadline| now >= deadline)
        {
            self.app.state.spinner_tick = self
                .app
                .state
                .spinner_tick
                .wrapping_add(app::HEADLESS_ANIMATION_TICK_STEP);
            self.app.next_animation_tick = Some(now + app::HEADLESS_ANIMATION_INTERVAL);
            changed = true;
        }

        if self
            .app
            .selection_autoscroll_deadline
            .is_some_and(|deadline| now >= deadline)
        {
            self.app.tick_selection_autoscroll(now);
            changed = true;
        }

        changed |= self.app.clear_due_selection_highlight(now);

        self.app.save_session_if_due(now);

        changed |= self
            .app
            .refresh_shown_foreground_name(now, self.has_app_client());

        self.app.sync_headless_animation_timer(now);
        changed
    }

    /// Initiates graceful shutdown.
    fn initiate_shutdown(&mut self) {
        if self.shutting_down {
            return;
        }
        info!("server shutdown initiated");
        self.shutting_down = true;
        self.app.finish_session_persistence();

        // Clear client-local host graphics, then send ServerShutdown to all connected clients.
        self.send_all_clients_graphics_cleanup();
        let shutdown_msg = ServerMessage::ServerShutdown {
            reason: Some("server is shutting down".to_owned()),
        };
        self.send_to_all_clients(shutdown_msg);

        // Give client writer threads a moment to flush the shutdown message.
        // A short sleep ensures the message is written to the socket before
        // we close the connections.
        std::thread::sleep(Duration::from_millis(50));

        // Signal the main loop to exit.
        self.should_quit.store(true, Ordering::Release);
        self.app.state.should_quit = true;
    }

    /// Completes the shutdown sequence: send ServerShutdown to clients,
    /// close client connections, remove socket files, and clean up.
    fn complete_shutdown(&mut self) -> io::Result<()> {
        info!("completing server shutdown");

        // Send ServerShutdown to all remaining clients.
        if !self.clients.is_empty() {
            self.send_all_clients_graphics_cleanup();
            let shutdown_msg = ServerMessage::ServerShutdown {
                reason: Some("server is shutting down".to_owned()),
            };
            self.send_to_all_clients(shutdown_msg);

            // Give writer threads a moment to flush before closing.
            std::thread::sleep(Duration::from_millis(50));
        }

        // Drain remaining API requests with server_unavailable.
        self.drain_api_requests_with_shutdown_check();

        // Close all client connections.
        let staged_files = self
            .clients
            .drain()
            .flat_map(|(_, client)| client.staged_clipboard_files)
            .collect::<Vec<_>>();
        crate::server::clipboard_image::remove_files(staged_files);

        // Remove socket files.
        self.cleanup_sockets()?;

        Ok(())
    }

    /// Removes socket files created by the server.
    fn cleanup_sockets(&self) -> io::Result<()> {
        if let Err(err) =
            remove_socket_file_if_owned(&self.client_socket_path, self.client_socket_identity)
        {
            if err.kind() != io::ErrorKind::NotFound {
                warn!(
                    path = %self.client_socket_path.display(),
                    err = %err,
                    "failed to remove client socket on shutdown"
                );
            }
        }
        Ok(())
    }
}

impl Drop for HeadlessServer {
    fn drop(&mut self) {
        let staged_files = self
            .clients
            .drain()
            .flat_map(|(_, client)| client.staged_clipboard_files)
            .collect::<Vec<_>>();
        crate::server::clipboard_image::remove_files(staged_files);
        let _ = self.cleanup_sockets();
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Installs a SIGINT and SIGTERM handler that sets the should_quit flag and wakes up
/// the event loop by sending a QuitSignal on the server event channel.
fn ctrlc_handler(should_quit: Arc<AtomicBool>, server_event_tx: mpsc::Sender<ServerEvent>) {
    if let Err(err) = ctrlc::set_handler(move || {
        should_quit.store(true, Ordering::Release);
        // Wake up the event loop so the quit flag is checked promptly.
        let _ = server_event_tx.try_send(ServerEvent::QuitSignal);
    }) {
        warn!(err = %err, "failed to handle termination signals");
    }
    // ctrlc also claims SIGHUP, but the server outlives its login session.
    crate::platform::survive_hangup();
}

/// Sleep until a deadline, or return pending if none.
async fn sleep_until_or_pending(deadline: Option<Instant>) {
    match deadline {
        Some(deadline) => tokio::time::sleep_until(tokio::time::Instant::from_std(deadline)).await,
        None => std::future::pending().await,
    }
}

fn server_config_diagnostic_summaries(diagnostics: &[String]) -> (Option<String>, Option<String>) {
    let without_keybindings = diagnostics
        .iter()
        .filter(|diagnostic| !is_keybinding_config_diagnostic(diagnostic))
        .cloned()
        .collect::<Vec<_>>();
    (
        config::config_diagnostic_summary(diagnostics),
        config::config_diagnostic_summary(&without_keybindings),
    )
}

fn is_keybinding_config_diagnostic(diagnostic: &str) -> bool {
    diagnostic.contains("keybinding") || diagnostic.contains("keys.")
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Longer than one pane takes to go from hangup to kill.
const PANE_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(1500);

const PUBLIC_SOCKETS_RETRY_INTERVAL: Duration = Duration::from_secs(1);

/// Run the headless server. This is the entry point called from main.rs.
pub fn run_server() -> io::Result<()> {
    crate::platform::survive_hangup();
    init_logging();
    crate::server::crash_report::install_panic_hook();
    crate::platform::raise_server_nofile_limit();

    let args: Vec<String> = std::env::args().collect();
    if args.get(2).map(String::as_str) == Some("--handoff-import") {
        let socket_path = args
            .get(3)
            .map(PathBuf::from)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing handoff socket"))?;
        let token = args
            .get(4)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing handoff token"))?;
        return run_handoff_import_server(&socket_path, token);
    }

    let loaded_config = config::Config::load();
    let (api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
    let event_hub = api::EventHub::default();

    // Start the JSON API socket server.
    let _api_server = match api::start_server(api_tx.clone(), event_hub.clone()) {
        Ok(server) => server,
        Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
            eprintln!("error: gmux server is already running");
            eprintln!("api socket: {}", api::socket_path().display());
            std::process::exit(1);
        }
        Err(err) => return Err(err),
    };

    let no_session = false; // Server always does session persistence.

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(io::Error::other)?;

    let result = rt.block_on(async {
        // Before the panes are restored, so that they are included.
        start_scope_isolation(&loaded_config.config);

        // Create the App (with AppState, event channels, etc.).
        let mut app = app::App::new(
            &loaded_config.config,
            no_session,
            config::config_diagnostic_summary(&loaded_config.diagnostics),
            api_rx,
            event_hub,
        );

        // The server runs headless — disable local terminal notification side effects.
        // Terminal notifications are forwarded to connected clients as
        // ServerMessage::Notify instead of emitted by the server process.
        app.local_terminal_notifications = false;
        app.start_update_check();

        // Create the headless server.
        let mut server = match HeadlessServer::new(
            app,
            &loaded_config.diagnostics,
            Some(api_tx.clone()),
            Some(_api_server),
        ) {
            Ok(server) => server,
            Err(err) if err.kind() == io::ErrorKind::AddrInUse => {
                eprintln!("error: gmux server is already running");
                eprintln!("client socket: {}", client_socket_path().display());
                std::process::exit(1);
            }
            Err(err) => return Err(err),
        };

        info!(
            api_socket = %api::socket_path().display(),
            client_socket = %client_socket_path().display(),
            "gmux server started"
        );
        print_ready_message(&api::socket_path(), &client_socket_path());

        server.run().await
    });

    rt.shutdown_timeout(Duration::from_millis(100));
    crate::pane::wait_for_pane_shutdowns(PANE_SHUTDOWN_TIMEOUT);
    crate::logging::shutdown("server");
    result
}

fn start_scope_isolation(config: &config::Config) {
    if config.advanced.systemd_scopes {
        crate::platform::start_scope_isolation(&api::socket_path().to_string_lossy());
    }
}

#[cfg(unix)]
fn run_handoff_import_server(socket_path: &Path, token: &str) -> io::Result<()> {
    let loaded_config = config::Config::load();
    let mut received = crate::server::handoff::receive(socket_path, token)?;
    crate::server::handoff::log_import_result(received.manifest.panes.len());

    let (api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
    let event_hub = api::EventHub::default();

    let mut screens: HashMap<_, _> = received
        .screens
        .into_iter()
        .map(|screens| (screens.pane_id(), screens))
        .collect();
    let mut imports = HashMap::new();
    for (pane, fd) in received.manifest.panes.into_iter().zip(received.fds) {
        let pane_id = pane.pane_id;
        imports.insert(
            pane_id,
            crate::handoff_runtime::ImportedHandoffRuntime {
                master_fd: fd,
                state: pane,
                screens: screens.remove(&pane_id),
            },
        );
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(io::Error::other)?;

    let result = rt.block_on(async {
        let mut app = app::App::new_from_handoff(
            &loaded_config.config,
            config::config_diagnostic_summary(&loaded_config.diagnostics),
            api_rx,
            event_hub.clone(),
            &received.manifest.snapshot,
            received.manifest.popups,
            &mut imports,
        )?;
        app.local_terminal_notifications = false;
        // The old server removes its sockets once it hears that the panes are
        // restored. A client starting then would otherwise start a second server.
        let reservation =
            crate::ipc::SocketReservation::acquire(&[api::socket_path(), client_socket_path()])?;
        crate::server::handoff::report_restored(&mut received.stream)?;
        if std::env::var("GMUX_TEST_HANDOFF_IMPORT_FAIL").as_deref() == Ok("after_restored") {
            return Err(io::Error::other(
                "test handoff import failure after restored",
            ));
        }
        wait_for_old_public_sockets_to_close(Duration::from_secs(5))?;

        let api_server = api::start_server(api_tx.clone(), event_hub.clone())?;
        let mut server = HeadlessServer::new(
            app,
            &loaded_config.diagnostics,
            Some(api_tx.clone()),
            Some(api_server),
        )?;
        drop(reservation);
        crate::server::handoff::report_ready(&mut received.stream)?;
        crate::server::handoff::wait_committed(&mut received.stream)?;
        start_scope_isolation(&loaded_config.config);
        server.app.assume_handoff_ownership();
        server.app.unpause_handoff_readers();
        server.handoff_restored = true;
        server.pending_handoff_repaint_nudge = true;
        if let Err(err) = crate::server::handoff::report_owned(&mut received.stream) {
            warn!(err = %err, "failed to report handoff ownership; continuing as owner");
        }
        info!("handoff import server started");
        print_ready_message(&api::socket_path(), &client_socket_path());
        server.run().await
    });

    rt.shutdown_timeout(Duration::from_millis(100));
    crate::pane::wait_for_pane_shutdowns(PANE_SHUTDOWN_TIMEOUT);
    crate::logging::shutdown("server");
    result
}

#[cfg(unix)]
fn wait_for_old_public_sockets_to_close(timeout: Duration) -> io::Result<()> {
    use std::os::unix::net::UnixStream;

    let deadline = Instant::now() + timeout;
    let api_socket = api::socket_path();
    let client_socket = client_socket_path();
    while Instant::now() < deadline {
        let api_open = api_socket.exists() && UnixStream::connect(&api_socket).is_ok();
        let client_open = client_socket.exists() && UnixStream::connect(&client_socket).is_ok();
        if !api_open && !client_open {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "old server sockets did not close before handoff import bind",
    ))
}

#[cfg(not(unix))]
fn run_handoff_import_server(_socket_path: &Path, _token: &str) -> io::Result<()> {
    Err(io::Error::other("live handoff is only supported on Unix"))
}

fn print_ready_message(api_socket: &Path, client_socket: &Path) {
    eprintln!("gmux server running; you can use any gmux CLI command in another terminal.");
    eprintln!("api socket: {}", api_socket.display());
    eprintln!("client socket: {}", client_socket.display());
    eprintln!(
        "logs: {}",
        crate::session::data_dir().join("gmux-server.log").display()
    );
    eprintln!("did you mean to open the Gmux TUI? run `gmux`; you do not need `gmux server`.");
}

/// Initialize logging for the server process.
fn init_logging() {
    crate::logging::init_file_logging("gmux-server.log");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests;
