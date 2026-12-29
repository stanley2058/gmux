//! Thin client mode — connects to the server's client socket.
//!
//! The client:
//! - Connects to `gmux-client.sock`, sends Hello with terminal size and protocol version
//! - Sets up the real terminal (raw mode, mouse capture, keyboard enhancements)
//! - Receives Frame messages and blits them to the terminal (diff against last frame)
//! - Reads stdin events (keystrokes, mouse, paste) and sends them as ClientMessage::Input
//! - Detects terminal resize and sends ClientMessage::Resize
//! - Restores terminal on exit (normal or error)
//! - Handles ServerShutdown gracefully (clean exit, informative message to stderr)
//! - Handles server unreachable (clear error screen, not blank/hang)
//! - Forwards OSC 52 clipboard writes from server to its own stdout
//! - Displays toast notifications forwarded from server

mod color_depth;
mod debug_overlay;
mod input;
mod output;
mod presenter;
mod terminal_geometry;
mod worker;

use std::collections::HashSet;
use std::io::{self, Write as _};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use tracing::{debug, info, warn};

use crate::protocol::{
    self, AttachOptions, AttachScrollDirection, AttachScrollSource, ClientKeybindings,
    ClientLaunchMode, ClientMessage, RenderEncoding, ServerMessage, MAX_CLIPBOARD_IMAGE_PAYLOAD,
    MAX_FRAME_SIZE, MAX_GRAPHICS_FRAME_SIZE, PROTOCOL_VERSION,
};
use crate::server::socket_paths::client_socket_path;

use self::debug_overlay::ClientDebugOverlay;
use self::output::{ClientOutput, TerminalWriter};
use self::presenter::Presenter;
use self::worker::Worker;

/// Larger input is split, so the server can handle other input in between.
const MAX_INPUT_MESSAGE: usize = 64 * 1024;

static RECEIVED_KITTY_GRAPHICS_IDS: OnceLock<Mutex<HashSet<u32>>> = OnceLock::new();

// ---------------------------------------------------------------------------
// Client state
// ---------------------------------------------------------------------------

/// State tracking for the thin client.
struct ClientState {
    /// The terminal size we reported to the server in our last Hello/Resize.
    reported_size: (u16, u16),
    /// Direct attach prefix escape state. None for full-app clients.
    attach_escape: Option<AttachEscapeState>,
    /// Rows scrolled for one direct-attach wheel notch.
    mouse_scroll_lines: usize,
    /// Whether outer focus gain should force a full host-terminal redraw.
    redraw_on_focus_gained: bool,
    /// Whether the server runs on another machine, so programs in panes cannot
    /// read this machine's clipboard themselves.
    remote: bool,
}

#[derive(Debug, Default)]
struct AttachEscapeState {
    pending_prefix: bool,
}

#[derive(Debug)]
enum AttachInputAction {
    Forward(Vec<u8>),
    Scroll {
        source: AttachScrollSource,
        direction: AttachScrollDirection,
        lines: u16,
        column: Option<u16>,
        row: Option<u16>,
        modifiers: u8,
    },
    Detach,
    None,
}

impl AttachEscapeState {
    fn filter_input(
        &mut self,
        data: Vec<u8>,
        viewport_rows: u16,
        mouse_scroll_lines: usize,
    ) -> AttachInputAction {
        const PREFIX: u8 = 0x02; // Ctrl+B

        let mut output = Vec::with_capacity(data.len());
        for byte in data {
            if self.pending_prefix {
                self.pending_prefix = false;
                match byte {
                    b'd' | b'q' => return AttachInputAction::Detach,
                    PREFIX => output.push(PREFIX),
                    other => {
                        output.push(PREFIX);
                        output.push(other);
                    }
                }
                continue;
            }

            if byte == PREFIX {
                self.pending_prefix = true;
            } else {
                output.push(byte);
            }
        }

        if output.is_empty() {
            AttachInputAction::None
        } else if let Some(action) =
            attach_scroll_action(&output, viewport_rows, mouse_scroll_lines)
        {
            action
        } else {
            AttachInputAction::Forward(output)
        }
    }
}

fn attach_scroll_action(
    data: &[u8],
    viewport_rows: u16,
    mouse_scroll_lines: usize,
) -> Option<AttachInputAction> {
    let mut events = crate::raw_input::parse_raw_input_bytes_sync(data);
    if events.len() != 1 {
        return None;
    }

    match events.pop()? {
        crate::raw_input::RawInputEvent::Mouse(mouse) => {
            let direction = match mouse.kind {
                MouseEventKind::ScrollUp => AttachScrollDirection::Up,
                MouseEventKind::ScrollDown => AttachScrollDirection::Down,
                _ => return Some(AttachInputAction::None),
            };
            Some(AttachInputAction::Scroll {
                source: AttachScrollSource::Wheel,
                direction,
                lines: mouse_scroll_lines.max(1).min(u16::MAX as usize) as u16,
                column: Some(mouse.column),
                row: Some(mouse.row),
                modifiers: mouse.modifiers.bits(),
            })
        }
        crate::raw_input::RawInputEvent::Key(key)
            if key.modifiers.is_empty()
                && matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
        {
            let direction = match key.code {
                KeyCode::PageUp => AttachScrollDirection::Up,
                KeyCode::PageDown => AttachScrollDirection::Down,
                _ => return None,
            };
            Some(AttachInputAction::Scroll {
                source: AttachScrollSource::PageKey {
                    input: data.to_vec(),
                },
                direction,
                lines: viewport_rows.saturating_sub(1).max(1),
                column: None,
                row: None,
                modifiers: KeyModifiers::empty().bits(),
            })
        }
        crate::raw_input::RawInputEvent::Key(key)
            if key.modifiers.is_empty()
                && key.kind == KeyEventKind::Release
                && matches!(key.code, KeyCode::PageUp | KeyCode::PageDown) =>
        {
            Some(AttachInputAction::None)
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Error types
// ---------------------------------------------------------------------------

/// Errors that can occur during client operation.
#[derive(Debug)]
pub enum ClientError {
    /// Could not connect to the server's client socket.
    ConnectionFailed(io::Error),
    /// Server rejected our handshake.
    HandshakeRejected { version: u32, error: String },
    /// Server shut down.
    ServerShutdown { reason: Option<String> },
    /// Server handed off to a replacement process; relaunch this client.
    RelaunchAfterHandoff,
    /// Server requested that this app client switch to another local session.
    SwitchSession { name: String },
    /// Lost connection to the server.
    ConnectionLost(io::Error),
    /// Protocol error (framing, deserialization).
    Protocol(protocol::FramingError),
}

fn is_graceful_server_shutdown(err: &ClientError) -> bool {
    matches!(
        err,
        ClientError::ServerShutdown {
            reason: Some(reason)
        } if matches!(reason.as_str(), "detached" | "server is shutting down")
    )
}

fn should_relaunch_after_handoff(reason: Option<&str>, direct_attach: bool) -> bool {
    !direct_attach && reason == Some(crate::server::LIVE_HANDOFF_RELAUNCH_REASON)
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ClientError::ConnectionFailed(err) => {
                write!(f, "failed to connect to server: {err}")?;
                let path = client_socket_path();
                write!(f, "\nIs gmux server running? Start it with `gmux server`.")?;
                write!(f, "\nSocket path: {}", path.display())
            }
            ClientError::HandshakeRejected { version, error } => {
                write!(f, "server rejected handshake (version {version}): {error}")
            }
            ClientError::ServerShutdown { reason } => {
                match reason.as_deref() {
                    Some("detached") => {
                        if let Ok(reattach_command) =
                            std::env::var(crate::remote::REATTACH_COMMAND_ENV_VAR)
                        {
                            write!(f, "detached from remote server")?;
                            write!(f, "\nRun `{reattach_command}` to reattach")?;
                        } else {
                            write!(f, "detached from server")?;
                            write!(
                                f,
                                "\nRun `{}` to reattach",
                                crate::session::local_attach_command()
                            )?;
                        }
                    }
                    _ => {
                        write!(f, "server shut down")?;
                        if let Some(reason) = reason {
                            write!(f, ": {reason}")?;
                        }
                    }
                }
                Ok(())
            }
            ClientError::RelaunchAfterHandoff => write!(f, "relaunching after live handoff"),
            ClientError::SwitchSession { name } => write!(f, "switching to session {name}"),
            ClientError::ConnectionLost(err) => {
                write!(f, "lost connection to server: {err}")
            }
            ClientError::Protocol(err) => {
                write!(f, "protocol error: {err}")
            }
        }
    }
}

impl std::error::Error for ClientError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            ClientError::ConnectionFailed(err) => Some(err),
            ClientError::ConnectionLost(err) => Some(err),
            ClientError::Protocol(err) => Some(err),
            _ => None,
        }
    }
}

impl From<protocol::FramingError> for ClientError {
    fn from(err: protocol::FramingError) -> Self {
        ClientError::Protocol(err)
    }
}

// ---------------------------------------------------------------------------
// Terminal setup / restore
// ---------------------------------------------------------------------------

/// Sets up the terminal for client mode (raw mode, optional mouse, keyboard enhancements).
///
/// Returns a guard that restores the terminal when dropped.
fn setup_terminal(mouse_capture: bool) -> io::Result<TerminalGuard> {
    setup_terminal_with_capabilities(true, mouse_capture)
}

/// Sets up a direct attach terminal.
///
/// Direct attach forwards stdin to the attached PTY. It enables mouse capture
/// so wheel events can drive the attached viewport or be forwarded to child
/// programs that requested mouse input.
fn setup_direct_attach_terminal() -> io::Result<TerminalGuard> {
    setup_terminal_with_capabilities(false, true)
}

fn setup_terminal_with_capabilities(
    enable_client_protocols: bool,
    mouse_capture: bool,
) -> io::Result<TerminalGuard> {
    ratatui::init();

    if enable_client_protocols {
        if mouse_capture {
            execute!(io::stdout(), EnableMouseCapture)?;
        } else {
            execute!(io::stdout(), DisableMouseCapture)?;
        }
        execute!(
            io::stdout(),
            EnableBracketedPaste,
            EnableFocusChange,
            PushKeyboardEnhancementFlags(crate::input::ime_compatible_keyboard_enhancement_flags())
        )?;
        io::stdout().write_all(crate::terminal_theme::ENABLE_APPEARANCE_REPORTS)?;
    } else if mouse_capture {
        execute!(io::stdout(), EnableMouseCapture)?;
    } else {
        execute!(io::stdout(), DisableMouseCapture)?;
    }

    let modify_other_keys_mode = enable_client_protocols
        .then(|| {
            crate::input::host_modify_other_keys_mode(
                std::env::var("TMUX").is_ok(),
                std::env::var("TERM_PROGRAM").ok().as_deref(),
                std::env::var_os("WEZTERM_PANE").is_some(),
            )
        })
        .flatten();
    if let Some(mode) = modify_other_keys_mode {
        io::stdout().write_all(mode.set_sequence())?;
        io::stdout().flush()?;
    }

    Ok(TerminalGuard {
        reset_modify_other_keys: modify_other_keys_mode.is_some(),
    })
}

/// `eprintln!` panics when the terminal is gone.
fn report(message: impl std::fmt::Display) {
    let _ = writeln!(io::stderr(), "gmux: {message}");
}

/// Guard that restores the terminal when dropped.
struct TerminalGuard {
    reset_modify_other_keys: bool,
}

fn write_terminal_restore_postlude(writer: &mut impl io::Write) -> io::Result<()> {
    // Restore a visible cursor and reset DECSCUSR back to the terminal default.
    writer.write_all(b"\x1b[?25h\x1b[0 q")?;
    writer.flush()
}

fn restore_terminal_state(reset_modify_other_keys: bool) {
    let _ = clear_received_kitty_graphics(&mut io::stdout());
    let _ = crate::host_state::write_reset(&mut io::stdout());
    let _ = io::stdout().write_all(crate::terminal_theme::DISABLE_APPEARANCE_REPORTS);

    // Reset modifyOtherKeys if we enabled it.
    if reset_modify_other_keys {
        let _ = io::stdout().write_all(b"\x1b[>4;0m");
        let _ = io::stdout().flush();
    }

    let _ = execute!(
        io::stdout(),
        PopKeyboardEnhancementFlags,
        DisableFocusChange,
        DisableBracketedPaste,
        DisableMouseCapture
    );
    // The non-`try` variant prints failures, and printing to a terminal that is
    // gone panics.
    let _ = ratatui::try_restore();
    let _ = write_terminal_restore_postlude(&mut io::stdout());
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        restore_terminal_state(self.reset_modify_other_keys);
    }
}

// ---------------------------------------------------------------------------
// Handshake
// ---------------------------------------------------------------------------

fn requested_render_encoding() -> RenderEncoding {
    match std::env::var("GMUX_RENDER_ENCODING").ok().as_deref() {
        Some("terminal-ansi" | "terminal_ansi" | "ansi") => RenderEncoding::TerminalAnsi,
        _ => RenderEncoding::SemanticFrame,
    }
}

fn requested_keybindings() -> ClientKeybindings {
    match std::env::var(crate::remote::REMOTE_KEYBINDINGS_ENV_VAR)
        .ok()
        .as_deref()
    {
        Some("local") => crate::config::Config::load()
            .config
            .local_keybindings_profile_toml()
            .map(|keys_toml| ClientKeybindings::Local { keys_toml })
            .unwrap_or(ClientKeybindings::Server),
        _ => ClientKeybindings::Server,
    }
}

static ATTACH_OPTIONS: std::sync::OnceLock<AttachOptions> = std::sync::OnceLock::new();

/// Set how the app client of this process attaches.
pub(crate) fn set_attach_options(options: AttachOptions) {
    let _ = ATTACH_OPTIONS.set(options);
}

fn attach_options() -> AttachOptions {
    ATTACH_OPTIONS.get().copied().unwrap_or_default()
}

/// Performs the client→server handshake.
///
/// Sends Hello with the terminal size and protocol version, reads the Welcome
/// response. Returns Ok(()) on success, or an error if the server rejects us.
fn do_handshake(
    stream: &mut UnixStream,
    cols: u16,
    rows: u16,
    cell_width_px: u32,
    cell_height_px: u32,
    requested_encoding: RenderEncoding,
    direct_attach_requested: bool,
    options: AttachOptions,
) -> Result<RenderEncoding, ClientError> {
    stream
        .set_nonblocking(false)
        .map_err(ClientError::ConnectionFailed)?;

    // Send Hello.
    let hello = ClientMessage::Hello {
        version: PROTOCOL_VERSION,
        cols,
        rows,
        cell_width_px,
        cell_height_px,
        requested_encoding,
        keybindings: requested_keybindings(),
        launch_mode: if direct_attach_requested {
            ClientLaunchMode::TerminalAttach
        } else if options == AttachOptions::default() {
            // Older servers with this protocol version know only this mode.
            ClientLaunchMode::App
        } else {
            ClientLaunchMode::AppWith(options)
        },
    };
    protocol::write_message(stream, &hello)
        .map_err(|e| ClientError::ConnectionFailed(io::Error::other(e.to_string())))?;

    // Read Welcome.
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .map_err(ClientError::ConnectionFailed)?;
    let welcome: ServerMessage = protocol::read_message(stream, MAX_FRAME_SIZE)?;
    stream
        .set_read_timeout(None)
        .map_err(ClientError::ConnectionFailed)?;

    match welcome {
        ServerMessage::Welcome {
            version,
            encoding,
            error,
        } => {
            if let Some(error) = error {
                return Err(ClientError::HandshakeRejected { version, error });
            }
            info!(version, ?encoding, "handshake succeeded");
            Ok(encoding)
        }
        _ => Err(ClientError::Protocol(protocol::FramingError::Io(
            io::Error::new(io::ErrorKind::InvalidData, "expected Welcome message"),
        ))),
    }
}

// ---------------------------------------------------------------------------
// Client event loop
// ---------------------------------------------------------------------------

/// Internal events for the client event loop.
enum ClientLoopEvent {
    /// Raw input bytes from stdin.
    StdinInput { data: Vec<u8>, received_at: Instant },
    /// The terminal was closed. There is nothing left to draw on.
    TerminalGone,
    /// Terminal resize detected.
    Resize(u16, u16, u32, u32),
    /// Server message that the presenter does not handle.
    ServerMessage(ServerMessage),
    /// A frame update did not apply; the server has to send a full frame.
    FrameOutOfSync,
    /// Server reader thread exited (connection lost).
    ServerDisconnected,
    /// Timer tick.
    Timer,
}

/// Runs the thin client: connects to the server, performs the handshake,
/// and enters the main event loop.
///
/// This is the entry point called from `main.rs` when running in client mode.
pub fn run_client() -> io::Result<()> {
    run_client_with_mode(
        requested_render_encoding(),
        None,
        None,
        "connecting to server",
    )
}

/// Runs a direct terminal attach client.
pub fn run_terminal_attach(terminal_id: String, takeover: bool) -> io::Result<()> {
    run_client_with_mode(
        RenderEncoding::TerminalAnsi,
        Some((terminal_id, takeover)),
        Some(AttachEscapeState::default()),
        "attaching to terminal",
    )
}

fn run_client_with_mode(
    requested_encoding: RenderEncoding,
    attach_request: Option<(String, bool)>,
    attach_escape: Option<AttachEscapeState>,
    log_message: &'static str,
) -> io::Result<()> {
    init_logging();

    let loaded_config = crate::config::Config::load();
    let mouse_scroll_lines = loaded_config.config.ui.mouse_scroll_lines();
    let redraw_on_focus_gained = loaded_config.config.ui.redraw_on_focus_gained;
    let direct_attach_requested = attach_request.is_some();
    let kitty_graphics_enabled =
        loaded_config.config.experimental.kitty_graphics && !direct_attach_requested;

    let socket_path = client_socket_path();
    crate::logging::startup("client");
    info!(path = %socket_path.display(), "{log_message}");
    let relaunch_after_handoff = crate::server::autodetect::take_handoff_relaunch_request();

    // Get the terminal geometry before handshake (before raw mode).
    let geometry = match terminal_geometry::initial(kitty_graphics_enabled) {
        Ok(geometry) => geometry,
        Err(err) => {
            // An unreachable server is the more useful message.
            match UnixStream::connect(&socket_path) {
                Ok(_) => report(&err),
                Err(err) => report(ClientError::ConnectionFailed(err)),
            }
            std::process::exit(1);
        }
    };
    let (cols, rows, cell_width_px, cell_height_px) = geometry;

    // Connect and handshake before raw mode, so failed relaunch retries never
    // leave the terminal in application mode.
    let (mut stream, negotiated_encoding) = match connect_and_handshake(
        &socket_path,
        cols,
        rows,
        cell_width_px,
        cell_height_px,
        requested_encoding,
        direct_attach_requested,
        relaunch_after_handoff,
    ) {
        Ok(result) => result,
        Err(err) => {
            report(&err);
            std::process::exit(1);
        }
    };

    if let Some((terminal_id, takeover)) = attach_request {
        let attach = ClientMessage::AttachTerminal {
            terminal_id,
            takeover,
        };
        if let Err(err) = write_to_server(&mut stream, &attach) {
            report(format_args!("failed to request terminal attach: {err}"));
            std::process::exit(1);
        }
    }

    // Before the terminal changes, or a signal in between would leave it raw.
    let should_quit = Arc::new(AtomicBool::new(false));
    let finished = Arc::new(AtomicBool::new(false));
    quit_on_termination_signals(should_quit.clone(), finished.clone());

    // Now set up the terminal. This must happen AFTER the handshake succeeds,
    // so we don't leave the terminal in raw mode if the server rejects us.
    let direct_attach = attach_escape.is_some();
    let _guard = if direct_attach {
        setup_direct_attach_terminal()
    } else {
        setup_terminal(false)
    }
    .map_err(|err| {
        report(format_args!("failed to set up terminal: {err}"));
        err
    })?;

    // Install a panic hook to restore the terminal on panic (same as monolithic).
    let in_tmux = std::env::var("TMUX").is_ok();
    let original_hook = std::panic::take_hook();
    let panicked = Arc::new(AtomicBool::new(false));
    let (hook_quit, hook_panicked) = (should_quit.clone(), panicked.clone());
    std::panic::set_hook(Box::new(move |info| {
        restore_terminal_state(in_tmux);
        original_hook(info);
        // A client that lost one of its threads would stay on screen, frozen.
        hook_panicked.store(true, Ordering::Release);
        hook_quit.store(true, Ordering::Release);
    }));

    // Create the tokio runtime.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(io::Error::other)?;

    let result = rt.block_on(async {
        run_client_loop(
            stream,
            geometry,
            should_quit,
            mouse_scroll_lines,
            redraw_on_focus_gained,
            kitty_graphics_enabled,
            false,
            negotiated_encoding,
            attach_escape,
        )
        .await
    });

    // Restore the terminal before printing any final status message.
    drop(_guard);
    finished.store(true, Ordering::Release);

    if panicked.load(Ordering::Acquire) {
        crate::logging::shutdown("client");
        std::process::exit(1);
    }

    if let Err(ClientError::RelaunchAfterHandoff) = result {
        report(format_args!("relaunching after live handoff..."));
        rt.shutdown_timeout(Duration::from_millis(100));
        crate::logging::shutdown("client");
        let err = relaunch_current_process();
        report(format_args!("failed to relaunch after live handoff: {err}"));
        std::process::exit(1);
    }

    if let Err(ClientError::SwitchSession { name }) = result {
        report(format_args!("switching to session {name}..."));
        rt.shutdown_timeout(Duration::from_millis(100));
        crate::logging::shutdown("client");
        let err = relaunch_session(&name);
        report(format_args!("failed to switch to session {name}: {err}"));
        std::process::exit(1);
    }

    if let Err(err) = result {
        report(&err);
        rt.shutdown_timeout(Duration::from_millis(100));
        crate::logging::shutdown("client");

        if is_graceful_server_shutdown(&err) {
            return Ok(());
        }

        std::process::exit(1);
    }

    rt.shutdown_timeout(Duration::from_millis(100));
    crate::logging::shutdown("client");
    Ok(())
}

/// Time to leave the main loop and restore the terminal after a signal.
const SIGNALED_EXIT_TIMEOUT: Duration = Duration::from_secs(2);

fn quit_on_termination_signals(should_quit: Arc<AtomicBool>, finished: Arc<AtomicBool>) {
    // The handler runs on its own thread, so it may block.
    let result = ctrlc::set_handler(move || {
        should_quit.store(true, Ordering::Release);
        std::thread::sleep(SIGNALED_EXIT_TIMEOUT);
        if finished.load(Ordering::Acquire) {
            return;
        }
        // The main loop is stuck writing to a terminal that reads nothing.
        warn!("client did not exit after a signal, forcing it");
        let _ = crossterm::terminal::disable_raw_mode();
        // SAFETY: a normal exit would flush stdout and block as well.
        unsafe { libc::_exit(1) };
    });
    if let Err(err) = result {
        warn!(err = %err, "failed to handle termination signals");
    }
}

fn connect_and_handshake(
    socket_path: &std::path::Path,
    cols: u16,
    rows: u16,
    cell_width_px: u32,
    cell_height_px: u32,
    requested_encoding: RenderEncoding,
    direct_attach_requested: bool,
    relaunch_after_handoff: bool,
) -> Result<(UnixStream, RenderEncoding), ClientError> {
    let mut options = attach_options();
    // Every client comes back after a handoff. This one must not detach the
    // others a second time.
    options.detach_others &= !relaunch_after_handoff;
    let deadline = Instant::now() + crate::server::autodetect::HANDOFF_RELAUNCH_WAIT_TIMEOUT;
    loop {
        let mut stream = match UnixStream::connect(socket_path) {
            Ok(stream) => stream,
            Err(err) => {
                let err = ClientError::ConnectionFailed(err);
                if should_retry_handoff_attach(&err, relaunch_after_handoff, deadline) {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                return Err(err);
            }
        };

        match do_handshake(
            &mut stream,
            cols,
            rows,
            cell_width_px,
            cell_height_px,
            requested_encoding,
            direct_attach_requested,
            options,
        ) {
            Ok(encoding) => return Ok((stream, encoding)),
            Err(err) => {
                if should_retry_handoff_attach(&err, relaunch_after_handoff, deadline) {
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
                return Err(err);
            }
        }
    }
}

fn should_retry_handoff_attach(
    err: &ClientError,
    relaunch_after_handoff: bool,
    deadline: Instant,
) -> bool {
    if !relaunch_after_handoff || Instant::now() >= deadline {
        return false;
    }

    matches!(
        err,
        ClientError::ConnectionFailed(_)
            | ClientError::Protocol(_)
            | ClientError::ConnectionLost(_)
    )
}

fn relaunch_current_process() -> io::Error {
    let mut args = std::env::args_os();
    let program = args
        .next()
        .unwrap_or_else(|| std::ffi::OsString::from("gmux"));
    Command::new(program)
        .args(args)
        .env(crate::server::autodetect::HANDOFF_RELAUNCH_ENV_VAR, "1")
        .exec()
}

fn relaunch_session(name: &str) -> io::Error {
    let program = std::env::current_exe().unwrap_or_else(|_| std::path::PathBuf::from("gmux"));
    let mut command = Command::new(program);
    command
        .env_remove(crate::api::SOCKET_PATH_ENV_VAR)
        .env_remove("GMUX_CLIENT_SOCKET_PATH");
    if name == crate::session::DEFAULT_SESSION_NAME {
        command.env_remove(crate::session::SESSION_ENV_VAR);
    } else {
        command.env(crate::session::SESSION_ENV_VAR, name);
    }
    command.exec()
}

/// The main client event loop.
///
/// Uses a threaded architecture:
/// - stdin reader thread → sends raw input bytes to main loop
/// - resize poller thread → sends resize events to main loop
/// - server reader thread → reads ServerMessages and queues what they show
/// - output thread → writes to the terminal
/// - clipboard and notification threads → run desktop helpers
/// - main loop: sends input and terminal changes to the server
async fn run_client_loop(
    stream: UnixStream,
    geometry: terminal_geometry::Geometry,
    should_quit: Arc<AtomicBool>,
    mouse_scroll_lines: usize,
    redraw_on_focus_gained: bool,
    kitty_graphics_enabled: bool,
    mouse_capture_active: bool,
    negotiated_encoding: RenderEncoding,
    attach_escape: Option<AttachEscapeState>,
) -> Result<(), ClientError> {
    let state = ClientState {
        reported_size: (geometry.0, geometry.1),
        attach_escape,
        mouse_scroll_lines,
        redraw_on_focus_gained,
        remote: std::env::var_os(crate::remote::REATTACH_COMMAND_ENV_VAR).is_some(),
    };
    debug!(?negotiated_encoding, "client render encoding active");

    // Separate stdin from frame/control events so queued server frames cannot
    // sit ahead of keyboard/mouse bytes waiting to be forwarded.
    let (event_tx, event_rx) = tokio::sync::mpsc::channel::<ClientLoopEvent>(256);
    let (input_tx, input_rx) = tokio::sync::mpsc::channel::<ClientLoopEvent>(256);

    // Spawn the stdin reader thread.
    let stdin_quit = should_quit.clone();
    std::thread::spawn(move || {
        input::stdin_reader_loop(input_tx, &stdin_quit);
    });

    if state.attach_escape.is_none() {
        query_host_terminal_theme();
    }

    // Spawn the resize poller thread.
    let resize_quit = should_quit.clone();
    let resize_tx = event_tx.clone();
    std::thread::spawn(move || {
        terminal_geometry::watch(resize_tx, geometry, kitty_graphics_enabled, &resize_quit);
    });

    // From here on, only this thread writes to the terminal.
    let output = ClientOutput::default();
    let debug_overlay = Arc::new(Mutex::new(ClientDebugOverlay::from_env(
        negotiated_encoding,
    )));
    let terminal = TerminalWriter {
        output: output.clone(),
        writer: io::stdout(),
        kitty_graphics_enabled,
        color_depth: color_depth::ColorDepth::detect(),
        debug_overlay: debug_overlay.clone(),
    };
    std::thread::spawn(move || terminal.run());

    // Spawn the server reader thread (blocking reads from the socket).
    // Clone the stream's file descriptor so we can read from a blocking stream.
    let clipboard = Worker::spawn("clipboard");
    let presenter = Presenter::new(output.clone(), clipboard.clone(), mouse_capture_active);
    let server_read_quit = should_quit.clone();
    let read_stream = stream.try_clone().map_err(ClientError::ConnectionFailed)?;
    std::thread::spawn(move || {
        server_reader_thread(read_stream, presenter, event_tx, &server_read_quit);
    });

    // Use the original stream for writing (blocking is fine since we write
    // from the async loop).
    stream
        .set_nonblocking(false)
        .map_err(ClientError::ConnectionFailed)?;

    let result = ClientLoop {
        state,
        server: stream,
        output: output.clone(),
        debug_overlay,
        should_quit,
    }
    .run(input_rx, event_rx)
    .await;
    clipboard.finish();
    output.finish();
    result
}

/// A paste trigger that waits for this machine's clipboard. Later input waits
/// behind it.
struct PendingImagePaste {
    image: tokio::sync::oneshot::Receiver<Option<crate::platform::ClipboardImage>>,
    trigger: Vec<u8>,
    received_at: Instant,
}

/// Forwards input and terminal changes to the server.
struct ClientLoop {
    state: ClientState,
    server: UnixStream,
    output: ClientOutput,
    debug_overlay: Arc<Mutex<ClientDebugOverlay>>,
    should_quit: Arc<AtomicBool>,
}

impl ClientLoop {
    async fn run(
        mut self,
        mut input_rx: tokio::sync::mpsc::Receiver<ClientLoopEvent>,
        mut event_rx: tokio::sync::mpsc::Receiver<ClientLoopEvent>,
    ) -> Result<(), ClientError> {
        let mut pending_image: Option<PendingImagePaste> = None;
        while !self.should_quit.load(Ordering::Acquire) {
            let event = tokio::select! {
                biased;
                image = wait_for_image(&mut pending_image) => {
                    if let Some(paste) = pending_image.take() {
                        self.finish_image_paste(paste, image)?;
                    }
                    continue;
                }
                ev = input_rx.recv(), if pending_image.is_none() => ev.unwrap_or(ClientLoopEvent::Timer),
                ev = event_rx.recv() => ev.unwrap_or(ClientLoopEvent::Timer),
                _ = tokio::time::sleep(Duration::from_millis(100)) => ClientLoopEvent::Timer,
            };
            self.debug_overlay()
                .record_event_queue_len(event_rx.len() + input_rx.len());

            match event {
                ClientLoopEvent::StdinInput { data, received_at } => {
                    let data = if self.state.attach_escape.is_some() {
                        match self.filter_attach_input(data, received_at)? {
                            AttachInput::Forward(data) => data,
                            AttachInput::Handled => continue,
                            AttachInput::Detach => return Ok(()),
                        }
                    } else {
                        let events = crate::raw_input::parse_raw_input_bytes_sync(&data);
                        if crate::raw_input::events_require_host_surface_redraw(
                            &events,
                            self.state.redraw_on_focus_gained,
                        ) {
                            self.output.request_full_redraw();
                        }
                        data
                    };
                    if should_bridge_clipboard_image_paste(&data, self.state.remote) {
                        pending_image = Some(read_image_for_paste(data, received_at));
                        continue;
                    }
                    self.forward_input(data, received_at)?;
                }
                ClientLoopEvent::Resize(cols, rows, cell_width_px, cell_height_px) => {
                    self.state.reported_size = (cols, rows);
                    self.output.request_full_redraw();
                    self.send(&ClientMessage::Resize {
                        cols,
                        rows,
                        cell_width_px,
                        cell_height_px,
                    })?;
                }
                ClientLoopEvent::FrameOutOfSync => self.send(&ClientMessage::RequestFullFrame)?,
                ClientLoopEvent::ServerMessage(message) => self.handle_server_message(message)?,
                ClientLoopEvent::TerminalGone => {
                    info!("terminal is gone, detaching");
                    break;
                }
                ClientLoopEvent::ServerDisconnected => {
                    return Err(ClientError::ConnectionLost(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "server closed connection",
                    )));
                }
                ClientLoopEvent::Timer => {
                    // Check if we should quit.
                }
            }
        }

        // Clean exit (signal or lost terminal). Send Detach before closing.
        let _ = write_to_server(&mut self.server, &ClientMessage::Detach);
        Ok(())
    }

    fn send(&mut self, message: &ClientMessage) -> Result<(), ClientError> {
        write_to_server(&mut self.server, message).map_err(ClientError::ConnectionLost)
    }

    fn debug_overlay(&self) -> std::sync::MutexGuard<'_, ClientDebugOverlay> {
        self.debug_overlay
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn forward_input(&mut self, data: Vec<u8>, received_at: Instant) -> Result<(), ClientError> {
        let bytes = data.len();
        let write_started = Instant::now();
        for data in data.chunks(MAX_INPUT_MESSAGE) {
            self.send(&ClientMessage::Input {
                data: data.to_vec(),
            })?;
        }
        self.debug_overlay()
            .record_input(received_at, bytes, write_started.elapsed());
        Ok(())
    }

    fn filter_attach_input(
        &mut self,
        data: Vec<u8>,
        received_at: Instant,
    ) -> Result<AttachInput, ClientError> {
        let Some(attach_escape) = &mut self.state.attach_escape else {
            return Ok(AttachInput::Forward(data));
        };
        match attach_escape.filter_input(
            data,
            self.state.reported_size.1,
            self.state.mouse_scroll_lines,
        ) {
            AttachInputAction::Forward(data) => Ok(AttachInput::Forward(data)),
            AttachInputAction::Scroll {
                source,
                direction,
                lines,
                column,
                row,
                modifiers,
            } => {
                let write_started = Instant::now();
                self.send(&ClientMessage::AttachScroll {
                    source,
                    direction,
                    lines,
                    column,
                    row,
                    modifiers,
                })?;
                self.debug_overlay()
                    .record_input(received_at, 0, write_started.elapsed());
                Ok(AttachInput::Handled)
            }
            AttachInputAction::Detach => {
                let _ = write_to_server(&mut self.server, &ClientMessage::Detach);
                Ok(AttachInput::Detach)
            }
            AttachInputAction::None => Ok(AttachInput::Handled),
        }
    }

    /// Sends the image, or the input that asked for it if there is none.
    fn finish_image_paste(
        &mut self,
        paste: PendingImagePaste,
        image: Option<crate::platform::ClipboardImage>,
    ) -> Result<(), ClientError> {
        let Some(image) = image else {
            info!("clipboard image paste trigger received, but local clipboard has no image");
            return self.forward_input(paste.trigger, paste.received_at);
        };
        if image.bytes.len() > MAX_CLIPBOARD_IMAGE_PAYLOAD {
            warn!(
                bytes = image.bytes.len(),
                max = MAX_CLIPBOARD_IMAGE_PAYLOAD,
                "local clipboard image is too large to bridge"
            );
            return Ok(());
        }
        info!(
            bytes = image.bytes.len(),
            extension = image.extension,
            "bridging local clipboard image paste to server"
        );
        self.send(&ClientMessage::ClipboardImage {
            extension: image.extension.to_owned(),
            data: image.bytes,
        })
    }

    fn handle_server_message(&mut self, message: ServerMessage) -> Result<(), ClientError> {
        match message {
            ServerMessage::ServerShutdown { reason } => {
                if should_relaunch_after_handoff(
                    reason.as_deref(),
                    self.state.attach_escape.is_some(),
                ) {
                    self.should_quit.store(true, Ordering::Release);
                    return Err(ClientError::RelaunchAfterHandoff);
                }
                Err(ClientError::ServerShutdown { reason })
            }
            ServerMessage::SwitchSession { name } => {
                self.should_quit.store(true, Ordering::Release);
                Err(ClientError::SwitchSession { name })
            }
            ServerMessage::ReloadClientConfig => {
                reload_local_client_config(&mut self.state.redraw_on_focus_gained);
                Ok(())
            }
            message => {
                debug!(?message, "received unexpected message in main loop");
                Ok(())
            }
        }
    }
}

enum AttachInput {
    Forward(Vec<u8>),
    Handled,
    Detach,
}

fn read_image_for_paste(trigger: Vec<u8>, received_at: Instant) -> PendingImagePaste {
    let (image_tx, image) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let _ = image_tx.send(crate::platform::read_clipboard_image());
    });
    PendingImagePaste {
        image,
        trigger,
        received_at,
    }
}

async fn wait_for_image(
    pending: &mut Option<PendingImagePaste>,
) -> Option<crate::platform::ClipboardImage> {
    match pending {
        Some(paste) => (&mut paste.image).await.ok().flatten(),
        None => std::future::pending().await,
    }
}

// ---------------------------------------------------------------------------
// Server reader thread
// ---------------------------------------------------------------------------

/// Blocking thread that reads ServerMessages from the server, presents them, and
/// sends the others to the main event loop.
fn server_reader_thread(
    mut stream: UnixStream,
    mut presenter: Presenter,
    event_tx: tokio::sync::mpsc::Sender<ClientLoopEvent>,
    should_quit: &Arc<AtomicBool>,
) {
    // Ensure the read stream is in blocking mode to avoid WouldBlock errors
    // from read_exact inside read_message. The stream should already be
    // blocking after handshake, but we enforce it here as a safety measure.
    if stream.set_nonblocking(false).is_err() {
        // If we can't set blocking mode, the stream is likely broken.
        let _ = event_tx.blocking_send(ClientLoopEvent::ServerDisconnected);
        return;
    }

    loop {
        if should_quit.load(Ordering::Acquire) {
            break;
        }

        match protocol::read_message(&mut stream, MAX_GRAPHICS_FRAME_SIZE) {
            Ok(msg) => {
                let event = presenter.handle(msg);
                if event.is_some_and(|event| event_tx.blocking_send(event).is_err()) {
                    break; // Main loop gone.
                }
            }
            Err(protocol::FramingError::UnexpectedEof) => {
                // Server closed connection.
                let _ = event_tx.blocking_send(ClientLoopEvent::ServerDisconnected);
                break;
            }
            Err(protocol::FramingError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {
                // Should not happen with blocking mode, but handle gracefully
                // in case the stream was set nonblocking by another clone.
                std::thread::sleep(Duration::from_millis(1));
                continue;
            }
            Err(err) => {
                warn!(err = %err, "server read error");
                let _ = event_tx.blocking_send(ClientLoopEvent::ServerDisconnected);
                break;
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Write helper
// ---------------------------------------------------------------------------

/// Writes a message to the server stream (blocking).
fn write_to_server(stream: &mut UnixStream, msg: &ClientMessage) -> io::Result<()> {
    protocol::write_message(stream, msg).map_err(|e| io::Error::other(e.to_string()))
}

// ---------------------------------------------------------------------------
// Notifications
// ---------------------------------------------------------------------------

fn reload_local_client_config(redraw_on_focus_gained: &mut bool) {
    match crate::config::load_live_config() {
        Ok(loaded) => {
            *redraw_on_focus_gained = loaded.config.ui.redraw_on_focus_gained;
            debug!("reloaded local client config");
        }
        Err(diagnostics) => {
            warn!(diagnostics = ?diagnostics, "failed to reload local client config; keeping current client config");
        }
    }
}

/// Whether `data` may be an attempt to paste an image from this machine.
///
/// Terminals send an empty paste when the clipboard holds an image. Ctrl+V only
/// needs help on a remote server: a local program reads the clipboard itself.
fn should_bridge_clipboard_image_paste(data: &[u8], remote: bool) -> bool {
    if data == b"\x1b[200~\x1b[201~" {
        return true;
    }
    if !remote {
        return false;
    }

    let events = crate::raw_input::parse_raw_input_bytes_sync(data);
    matches!(
        events.as_slice(),
        [crate::raw_input::RawInputEvent::Key(key)]
            if key.kind == crossterm::event::KeyEventKind::Press
                && key.modifiers == crossterm::event::KeyModifiers::CONTROL
                && matches!(key.code, crossterm::event::KeyCode::Char('v' | 'V'))
    )
}

// ---------------------------------------------------------------------------
// Frame output
// ---------------------------------------------------------------------------

fn write_encoded_frame_with_graphics(
    mut writer: impl io::Write,
    encoded: &[u8],
    graphics: &[u8],
) -> io::Result<()> {
    writer.write_all(encoded)?;
    if graphics.is_empty() {
        return Ok(());
    }

    record_received_kitty_graphics(graphics);
    writer.write_all(b"\x1b7")?;
    writer.write_all(graphics)?;
    writer.write_all(b"\x1b8")
}

fn contains_kitty_graphics_bytes(bytes: &[u8]) -> bool {
    bytes.windows(3).any(|window| window == b"\x1b_G")
}

fn record_received_kitty_graphics(bytes: &[u8]) {
    let ids = kitty_graphics_image_ids(bytes);
    if ids.is_empty() {
        return;
    }
    let set = RECEIVED_KITTY_GRAPHICS_IDS.get_or_init(|| Mutex::new(HashSet::new()));
    if let Ok(mut set) = set.lock() {
        set.extend(ids);
    }
}

fn clear_received_kitty_graphics(mut writer: impl io::Write) -> io::Result<()> {
    let Some(set) = RECEIVED_KITTY_GRAPHICS_IDS.get() else {
        return Ok(());
    };
    let Ok(mut set) = set.lock() else {
        return Ok(());
    };
    for id in set.drain() {
        write!(writer, "\x1b_Ga=d,d=I,i={id},q=2;\x1b\\")?;
    }
    writer.flush()
}

fn kitty_graphics_image_ids(bytes: &[u8]) -> Vec<u32> {
    let mut ids = Vec::new();
    let mut index = 0usize;
    while let Some(start) = find_subslice(&bytes[index..], b"\x1b_G") {
        let command_start = index + start + 3;
        let Some(end) = find_subslice(&bytes[command_start..], b"\x1b\\") else {
            break;
        };
        let command = &bytes[command_start..command_start + end];
        if let Some(id) = kitty_graphics_command_image_id(command) {
            ids.push(id);
        }
        index = command_start + end + 2;
    }
    ids
}

fn kitty_graphics_command_image_id(command: &[u8]) -> Option<u32> {
    let header_end = command
        .iter()
        .position(|byte| *byte == b';')
        .unwrap_or(command.len());
    for part in command[..header_end].split(|byte| *byte == b',') {
        let Some(value) = part.strip_prefix(b"i=") else {
            continue;
        };
        let text = std::str::from_utf8(value).ok()?;
        if let Ok(id) = text.parse::<u32>() {
            return Some(id);
        }
    }
    None
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

// ---------------------------------------------------------------------------
// Logging
// ---------------------------------------------------------------------------

/// Initialize logging for the client process.
fn query_host_terminal_theme() {
    let _ = write_host_terminal_theme_query(io::stdout());
}

fn write_host_terminal_theme_query(mut writer: impl io::Write) -> io::Result<()> {
    writer.write_all(crate::terminal_theme::color_query(false).as_bytes())?;
    writer.flush()
}

fn init_logging() {
    crate::logging::init_file_logging("gmux-client.log");
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;

    fn restore_env_var(key: &str, value: Option<OsString>) {
        if let Some(value) = value {
            std::env::set_var(key, value);
        } else {
            std::env::remove_var(key);
        }
    }

    struct EnvVarGuard {
        key: &'static str,
        previous: Option<OsString>,
    }

    impl EnvVarGuard {
        fn set(key: &'static str, value: &str) -> Self {
            let previous = std::env::var_os(key);
            std::env::set_var(key, value);
            Self { key, previous }
        }
    }

    impl Drop for EnvVarGuard {
        fn drop(&mut self) {
            restore_env_var(self.key, self.previous.clone());
        }
    }

    struct EnvVarsRemovedGuard {
        previous: Vec<(&'static str, Option<OsString>)>,
    }

    impl EnvVarsRemovedGuard {
        fn new(keys: &[&'static str]) -> Self {
            let previous: Vec<_> = keys
                .iter()
                .map(|key| (*key, std::env::var_os(key)))
                .collect();
            for key in keys {
                std::env::remove_var(key);
            }
            Self { previous }
        }
    }

    impl Drop for EnvVarsRemovedGuard {
        fn drop(&mut self) {
            for (key, value) in self.previous.clone() {
                restore_env_var(key, value);
            }
        }
    }

    #[test]
    fn clipboard_image_paste_bridge_triggers_on_empty_paste_and_remote_ctrl_v() {
        for remote in [false, true] {
            assert!(should_bridge_clipboard_image_paste(
                b"\x1b[200~\x1b[201~",
                remote
            ));
            assert!(!should_bridge_clipboard_image_paste(
                b"\x1b[200~text\x1b[201~",
                remote
            ));
            assert!(!should_bridge_clipboard_image_paste(b"v", remote));
            for ctrl_v in [&b"\x16"[..], b"\x1b[118;5u"] {
                assert_eq!(should_bridge_clipboard_image_paste(ctrl_v, remote), remote);
            }
        }
    }

    #[test]
    fn graphics_bytes_are_written_after_blit_with_saved_cursor() {
        let mut output = Vec::new();
        write_encoded_frame_with_graphics(
            &mut output,
            b"\x1b[?2026htext\x1b[?2026lcursor",
            b"graphics",
        )
        .unwrap();

        assert_eq!(
            output,
            b"\x1b[?2026htext\x1b[?2026lcursor\x1b7graphics\x1b8"
        );
    }

    #[test]
    fn empty_graphics_writes_only_blit_frame() {
        let mut output = Vec::new();
        write_encoded_frame_with_graphics(&mut output, b"text", b"").unwrap();

        assert_eq!(output, b"text");
    }

    #[test]
    fn terminal_frame_kitty_detection_matches_apc_prefix() {
        assert!(contains_kitty_graphics_bytes(b"text\x1b_Ga=p;\x1b\\"));
        assert!(!contains_kitty_graphics_bytes(b"text\x1b[?2026h"));
    }

    #[test]
    fn kitty_graphics_image_id_parser_tracks_gmux_ids_only() {
        let ids = kitty_graphics_image_ids(
            b"text\x1b_Ga=t,t=d,f=32,s=1,v=1,i=10023,q=2;AAAA\x1b\\\x1b_Ga=p,i=10023,p=7;\x1b\\",
        );
        assert_eq!(ids, vec![10023, 10023]);
    }

    #[test]
    fn kitty_graphics_cleanup_deletes_tracked_images_not_all_images() {
        record_received_kitty_graphics(b"\x1b_Ga=t,i=123,q=2;AAAA\x1b\\");
        let mut output = Vec::new();
        clear_received_kitty_graphics(&mut output).unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.contains("a=d,d=I,i=123"));
        assert!(!text.contains("d=A"));
    }

    #[test]
    fn write_host_terminal_theme_query_emits_osc_queries() {
        let mut output = Vec::new();
        write_host_terminal_theme_query(&mut output).unwrap();
        assert_eq!(output, crate::terminal_theme::color_query(false).as_bytes());
    }

    #[test]
    fn terminal_restore_postlude_restores_visible_default_cursor() {
        let mut output = Vec::new();
        write_terminal_restore_postlude(&mut output).unwrap();
        assert_eq!(output, b"\x1b[?25h\x1b[0 q");
    }

    #[test]
    fn attach_escape_detaches_on_prefix_d() {
        let mut escape = AttachEscapeState::default();
        assert!(matches!(
            escape.filter_input(vec![0x02], 24, 3),
            AttachInputAction::None
        ));
        assert!(matches!(
            escape.filter_input(vec![b'd'], 24, 3),
            AttachInputAction::Detach
        ));
    }

    #[test]
    fn attach_escape_detaches_on_legacy_prefix_q() {
        let mut escape = AttachEscapeState::default();
        assert!(matches!(
            escape.filter_input(vec![0x02], 24, 3),
            AttachInputAction::None
        ));
        assert!(matches!(
            escape.filter_input(vec![b'q'], 24, 3),
            AttachInputAction::Detach
        ));
    }

    #[test]
    fn attach_escape_sends_literal_prefix_on_double_prefix() {
        let mut escape = AttachEscapeState::default();
        assert!(matches!(
            escape.filter_input(vec![0x02], 24, 3),
            AttachInputAction::None
        ));
        match escape.filter_input(vec![0x02], 24, 3) {
            AttachInputAction::Forward(bytes) => assert_eq!(bytes, vec![0x02]),
            other => panic!("expected forwarded prefix, got {other:?}"),
        }
    }

    #[test]
    fn attach_escape_forwards_prefix_before_non_escape_key() {
        let mut escape = AttachEscapeState::default();
        assert!(matches!(
            escape.filter_input(vec![b'a', 0x02], 24, 3),
            AttachInputAction::Forward(bytes) if bytes == b"a"
        ));
        match escape.filter_input(vec![b'x'], 24, 3) {
            AttachInputAction::Forward(bytes) => assert_eq!(bytes, vec![0x02, b'x']),
            other => panic!("expected forwarded bytes, got {other:?}"),
        }
    }

    #[test]
    fn attach_escape_turns_wheel_into_scroll_action() {
        let mut escape = AttachEscapeState::default();
        match escape.filter_input(b"\x1b[<64;11;6M".to_vec(), 24, 7) {
            AttachInputAction::Scroll {
                source,
                direction,
                lines,
                column,
                row,
                ..
            } => {
                assert_eq!(source, AttachScrollSource::Wheel);
                assert_eq!(direction, AttachScrollDirection::Up);
                assert_eq!(lines, 7);
                assert_eq!(column, Some(10));
                assert_eq!(row, Some(5));
            }
            other => panic!("expected scroll action, got {other:?}"),
        }
    }

    #[test]
    fn attach_escape_swallows_non_wheel_mouse_reports() {
        let mut escape = AttachEscapeState::default();
        assert!(matches!(
            escape.filter_input(b"\x1b[<0;11;6M".to_vec(), 24, 7),
            AttachInputAction::None
        ));
    }

    #[test]
    fn attach_escape_turns_plain_page_keys_into_scroll_actions() {
        let mut escape = AttachEscapeState::default();
        match escape.filter_input(b"\x1b[5~".to_vec(), 12, 3) {
            AttachInputAction::Scroll {
                source,
                direction,
                lines,
                ..
            } => {
                assert_eq!(
                    source,
                    AttachScrollSource::PageKey {
                        input: b"\x1b[5~".to_vec()
                    }
                );
                assert_eq!(direction, AttachScrollDirection::Up);
                assert_eq!(lines, 11);
            }
            other => panic!("expected page-up scroll action, got {other:?}"),
        }

        match escape.filter_input(b"\x1b[6~".to_vec(), 12, 3) {
            AttachInputAction::Scroll {
                source,
                direction,
                lines,
                ..
            } => {
                assert_eq!(
                    source,
                    AttachScrollSource::PageKey {
                        input: b"\x1b[6~".to_vec()
                    }
                );
                assert_eq!(direction, AttachScrollDirection::Down);
                assert_eq!(lines, 11);
            }
            other => panic!("expected page-down scroll action, got {other:?}"),
        }
    }

    #[test]
    fn attach_escape_forwards_modified_page_key() {
        let mut escape = AttachEscapeState::default();
        match escape.filter_input(b"\x1b[5;5~".to_vec(), 12, 3) {
            AttachInputAction::Forward(bytes) => assert_eq!(bytes, b"\x1b[5;5~"),
            other => panic!("expected modified page key to forward, got {other:?}"),
        }
    }

    #[test]
    fn client_error_display_connection_failed() {
        let err = ClientError::ConnectionFailed(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "connection refused",
        ));
        let msg = err.to_string();
        assert!(
            msg.contains("failed to connect to server"),
            "should mention connection failure: {msg}"
        );
        assert!(
            msg.contains("gmux server"),
            "should suggest starting server: {msg}"
        );
    }

    #[test]
    fn client_error_display_handshake_rejected() {
        let err = ClientError::HandshakeRejected {
            version: 1,
            error: "incompatible".into(),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("rejected handshake"),
            "should mention rejection: {msg}"
        );
        assert!(msg.contains("incompatible"), "should include error: {msg}");
    }

    #[test]
    fn client_error_display_server_shutdown() {
        let err = ClientError::ServerShutdown {
            reason: Some("maintenance".into()),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("server shut down"),
            "should mention shutdown: {msg}"
        );
        assert!(msg.contains("maintenance"), "should include reason: {msg}");
    }

    #[test]
    fn client_error_display_server_shutdown_no_reason() {
        let err = ClientError::ServerShutdown { reason: None };
        let msg = err.to_string();
        assert!(
            msg.contains("server shut down"),
            "should mention shutdown: {msg}"
        );
    }

    #[test]
    fn server_shutdown_for_normal_server_exit_is_graceful() {
        let err = ClientError::ServerShutdown {
            reason: Some("server is shutting down".into()),
        };

        assert!(is_graceful_server_shutdown(&err));
    }

    #[test]
    fn live_handoff_shutdown_relaunches_app_clients() {
        assert!(should_relaunch_after_handoff(
            Some(crate::server::LIVE_HANDOFF_RELAUNCH_REASON),
            false,
        ));
    }

    #[test]
    fn live_handoff_shutdown_does_not_relaunch_direct_attach_clients() {
        assert!(!should_relaunch_after_handoff(
            Some(crate::server::LIVE_HANDOFF_RELAUNCH_REASON),
            true,
        ));
    }

    #[test]
    fn non_handoff_shutdown_does_not_relaunch() {
        assert!(!should_relaunch_after_handoff(
            Some("server is shutting down"),
            false,
        ));
    }

    #[test]
    fn handoff_relaunch_retries_transient_protocol_errors() {
        let err = ClientError::Protocol(protocol::FramingError::Io(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "reset",
        )));

        assert!(should_retry_handoff_attach(
            &err,
            true,
            Instant::now() + Duration::from_secs(1),
        ));
    }

    #[test]
    fn handoff_relaunch_retry_stops_after_deadline() {
        let err = ClientError::Protocol(protocol::FramingError::Io(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "reset",
        )));

        assert!(!should_retry_handoff_attach(
            &err,
            true,
            Instant::now() - Duration::from_secs(1),
        ));
    }

    #[test]
    fn normal_launch_does_not_retry_protocol_errors() {
        let err = ClientError::Protocol(protocol::FramingError::Io(io::Error::new(
            io::ErrorKind::ConnectionReset,
            "reset",
        )));

        assert!(!should_retry_handoff_attach(
            &err,
            false,
            Instant::now() + Duration::from_secs(1),
        ));
    }

    #[test]
    fn client_error_display_detached_default_session_reattach_hint() {
        let _guard = crate::test_support::env_lock();
        let _env = EnvVarsRemovedGuard::new(&[
            crate::remote::REATTACH_COMMAND_ENV_VAR,
            crate::session::SESSION_ENV_VAR,
        ]);
        let err = ClientError::ServerShutdown {
            reason: Some("detached".into()),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("Run `gmux` to reattach"),
            "should suggest default reattach command: {msg}"
        );
    }

    #[test]
    fn client_error_display_detached_named_session_reattach_hint() {
        let _guard = crate::test_support::env_lock();
        let _remote_env = EnvVarsRemovedGuard::new(&[crate::remote::REATTACH_COMMAND_ENV_VAR]);
        let _session_env = EnvVarGuard::set(crate::session::SESSION_ENV_VAR, "work");
        let err = ClientError::ServerShutdown {
            reason: Some("detached".into()),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("Run `gmux session attach work` to reattach"),
            "should suggest named session reattach command: {msg}"
        );
    }

    #[test]
    fn client_error_display_detached_remote_reattach_hint_takes_precedence() {
        let _guard = crate::test_support::env_lock();
        let _remote_env = EnvVarGuard::set(
            crate::remote::REATTACH_COMMAND_ENV_VAR,
            "gmux --remote host --session work",
        );
        let _session_env = EnvVarGuard::set(crate::session::SESSION_ENV_VAR, "work");
        let err = ClientError::ServerShutdown {
            reason: Some("detached".into()),
        };
        let msg = err.to_string();
        assert!(
            msg.contains("Run `gmux --remote host --session work` to reattach"),
            "should prefer remote reattach command: {msg}"
        );
    }

    #[test]
    fn client_error_display_connection_lost() {
        let err =
            ClientError::ConnectionLost(io::Error::new(io::ErrorKind::BrokenPipe, "broken pipe"));
        let msg = err.to_string();
        assert!(
            msg.contains("lost connection to server"),
            "should mention lost connection: {msg}"
        );
    }

    #[test]
    fn reload_local_client_config_refreshes_redraw_on_focus_gained() {
        let _guard = crate::test_support::env_lock();
        let path = std::env::temp_dir().join(format!(
            "gmux-client-config-reload-{}-{}.toml",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, "[ui]\nredraw_on_focus_gained = false\n").unwrap();
        let path_string = path.to_string_lossy().to_string();
        let _env = EnvVarGuard::set(crate::config::CONFIG_PATH_ENV_VAR, &path_string);
        let mut redraw_on_focus_gained = true;

        reload_local_client_config(&mut redraw_on_focus_gained);

        assert!(!redraw_on_focus_gained);
        let _ = std::fs::remove_file(path);
    }
}
