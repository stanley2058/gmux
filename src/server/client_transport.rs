//! Blocking client socket transport for the headless server.
//!
//! This module owns the thin-client handshake, read loop, and writer loop.
//! It converts socket I/O into [`ServerEvent`] values consumed by
//! `HeadlessServer`.

use std::io::{self, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::protocol::{
    self, AttachOptions, AttachScrollDirection, AttachScrollSource, ClientKeybindings,
    ClientLaunchMode, ClientMessage, RenderEncoding, ServerMessage, MAX_CLIPBOARD_IMAGE_PAYLOAD,
    MAX_FRAME_SIZE, MAX_GRAPHICS_FRAME_SIZE, PROTOCOL_VERSION,
};

/// Minimum accepted attached client size.
///
/// Narrow observers must be allowed to drive narrow renders, otherwise the
/// server wraps pane content against a wider width and the client sees the
/// right edge clipped.
const MIN_CLIENT_COLS: u16 = 1;
const MIN_CLIENT_ROWS: u16 = 1;

/// Largest accepted client size. Render buffers are sized from it, and a failed
/// allocation aborts the server. Covers an 8K display with a 4 px wide font.
const MAX_CLIENT_COLS: u16 = 2000;
const MAX_CLIENT_ROWS: u16 = 1000;
const MAX_CELL_SIZE_PX: u32 = 1024;

/// How long to wait for a client handshake before closing the connection.
/// Set to 4 seconds (rather than 5) to guarantee the connection is closed
/// within the 5-second deadline, even with OS timer slack, thread scheduling,
/// and cleanup overhead.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(4);

/// Maximum input payload size (bytes) for a single `ClientMessage::Input`.
const MAX_INPUT_PAYLOAD: usize = 1024 * 1024; // 1 MB

/// How long a client may accept no bytes before the server drops it.
///
/// Suspended laptops and stopped terminals legitimately stall for a while, and
/// a stalled client costs one blocked thread and a bounded queue.
const CLIENT_WRITE_STALL_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Control bytes a client may leave unread before it counts as gone. Must hold
/// at least one maximum-size graphics message.
const MAX_QUEUED_CONTROL_BYTES: usize = 2 * MAX_GRAPHICS_FRAME_SIZE;
const MAX_QUEUED_CONTROL_MESSAGES: usize = 4096;

/// Bounded queue of reliable control messages for one client writer thread.
#[derive(Clone, Debug)]
pub(crate) struct ControlSender {
    messages: std::sync::mpsc::SyncSender<Vec<u8>>,
    queued_bytes: Arc<AtomicUsize>,
}

#[derive(Debug)]
pub(crate) struct ControlReceiver {
    messages: std::sync::mpsc::Receiver<Vec<u8>>,
    queued_bytes: Arc<AtomicUsize>,
}

/// The client is disconnected, or too far behind to be worth keeping.
#[derive(Debug)]
pub(crate) struct ControlSendError;

pub(crate) fn control_channel() -> (ControlSender, ControlReceiver) {
    let (sender, receiver) = std::sync::mpsc::sync_channel(MAX_QUEUED_CONTROL_MESSAGES);
    let queued_bytes = Arc::new(AtomicUsize::new(0));
    (
        ControlSender {
            messages: sender,
            queued_bytes: queued_bytes.clone(),
        },
        ControlReceiver {
            messages: receiver,
            queued_bytes,
        },
    )
}

impl ControlSender {
    /// Queues a message without ever blocking the caller.
    pub(crate) fn send(&self, message: Vec<u8>) -> Result<(), ControlSendError> {
        let len = message.len();
        let queued = self.queued_bytes.fetch_add(len, Ordering::AcqRel);
        if queued.saturating_add(len) > MAX_QUEUED_CONTROL_BYTES
            || self.messages.try_send(message).is_err()
        {
            self.queued_bytes.fetch_sub(len, Ordering::AcqRel);
            return Err(ControlSendError);
        }
        Ok(())
    }
}

impl ControlReceiver {
    pub(crate) fn try_recv(&self) -> Result<Vec<u8>, std::sync::mpsc::TryRecvError> {
        self.messages
            .try_recv()
            .inspect(|message| self.note_dequeued(message))
    }

    pub(crate) fn recv_timeout(
        &self,
        timeout: Duration,
    ) -> Result<Vec<u8>, std::sync::mpsc::RecvTimeoutError> {
        self.messages
            .recv_timeout(timeout)
            .inspect(|message| self.note_dequeued(message))
    }

    #[cfg(test)]
    pub(crate) fn recv(&self) -> Result<Vec<u8>, std::sync::mpsc::RecvError> {
        self.messages
            .recv()
            .inspect(|message| self.note_dequeued(message))
    }

    fn note_dequeued(&self, message: &[u8]) {
        self.queued_bytes.fetch_sub(message.len(), Ordering::AcqRel);
    }
}

/// Channels owned by the server side of a client writer thread.
#[derive(Clone, Debug)]
pub(crate) struct ClientWriter {
    /// Reliable control messages such as shutdown, notifications, and clipboard writes.
    pub(crate) control: ControlSender,
    /// Latest-only render messages. Slow clients observe the newest frame
    /// available to the writer without feeding drain events back to the server.
    pub(crate) render: LatestRenderSender,
}

#[derive(Debug)]
pub(crate) struct LatestRenderSender {
    shared: Arc<LatestRenderShared>,
}

#[derive(Debug)]
pub(crate) struct LatestRenderReceiver {
    shared: Arc<LatestRenderShared>,
}

#[derive(Debug)]
struct LatestRenderShared {
    state: Mutex<LatestRenderState>,
    available: Condvar,
    sender_count: AtomicUsize,
}

impl LatestRenderShared {
    /// The slot holds one replaceable frame, so a panicked holder cannot leave
    /// it in a state worth refusing.
    fn lock_state(&self) -> MutexGuard<'_, LatestRenderState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug, Default)]
struct LatestRenderState {
    frame: Option<Vec<u8>>,
}

#[derive(Debug)]
pub(crate) struct LatestRenderDisconnected;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LatestRenderRecvError {
    Timeout,
    Disconnected,
}

impl LatestRenderSender {
    pub(crate) fn channel() -> (Self, LatestRenderReceiver) {
        let shared = Arc::new(LatestRenderShared {
            state: Mutex::new(LatestRenderState::default()),
            available: Condvar::new(),
            sender_count: AtomicUsize::new(1),
        });
        (
            Self {
                shared: shared.clone(),
            },
            LatestRenderReceiver { shared },
        )
    }

    pub(crate) fn send(&self, frame: Vec<u8>) -> Result<(), LatestRenderDisconnected> {
        if self.shared.sender_count.load(Ordering::Acquire) == 0 {
            return Err(LatestRenderDisconnected);
        }
        let mut state = self.shared.lock_state();
        state.frame = Some(frame);
        self.shared.available.notify_one();
        Ok(())
    }
}

impl Clone for LatestRenderSender {
    fn clone(&self) -> Self {
        self.shared.sender_count.fetch_add(1, Ordering::AcqRel);
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl Drop for LatestRenderSender {
    fn drop(&mut self) {
        if self.shared.sender_count.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.shared.available.notify_one();
        }
    }
}

impl LatestRenderReceiver {
    pub(crate) fn try_recv(&self) -> Result<Vec<u8>, LatestRenderRecvError> {
        let mut state = self.shared.lock_state();
        if let Some(frame) = state.frame.take() {
            return Ok(frame);
        }
        if self.shared.sender_count.load(Ordering::Acquire) == 0 {
            return Err(LatestRenderRecvError::Disconnected);
        }
        Err(LatestRenderRecvError::Timeout)
    }

    #[cfg(test)]
    pub(crate) fn recv(&self) -> Result<Vec<u8>, LatestRenderRecvError> {
        let mut state = self.shared.lock_state();
        loop {
            if let Some(frame) = state.frame.take() {
                return Ok(frame);
            }
            if self.shared.sender_count.load(Ordering::Acquire) == 0 {
                return Err(LatestRenderRecvError::Disconnected);
            }
            state = self
                .shared
                .available
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub(crate) fn recv_timeout(&self, timeout: Duration) -> Result<Vec<u8>, LatestRenderRecvError> {
        let mut state = self.shared.lock_state();
        loop {
            if let Some(frame) = state.frame.take() {
                return Ok(frame);
            }
            if self.shared.sender_count.load(Ordering::Acquire) == 0 {
                return Err(LatestRenderRecvError::Disconnected);
            }
            let (next_state, wait) = self
                .shared
                .available
                .wait_timeout(state, timeout)
                .unwrap_or_else(PoisonError::into_inner);
            state = next_state;
            if wait.timed_out() {
                return Err(LatestRenderRecvError::Timeout);
            }
        }
    }
}

/// Internal event sent from client transport threads to the main event loop.
#[derive(Debug)]
pub(crate) enum ServerEvent {
    /// A new client completed the handshake.
    ClientConnected {
        client_id: u64,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
        render_encoding: RenderEncoding,
        keybindings: Option<Box<crate::config::LiveKeybindConfig>>,
        direct_attach_requested: bool,
        options: AttachOptions,
        writer: ClientWriter,
    },
    /// A client sent an input message.
    ClientInput {
        client_id: u64,
        data: Vec<u8>,
        received_at: Instant,
    },
    /// A client sent local clipboard image bytes to paste into a remote pane.
    ClientClipboardImage {
        client_id: u64,
        extension: String,
        data: Vec<u8>,
    },
    /// A client requested direct attach to one terminal.
    ClientAttachTerminal {
        client_id: u64,
        terminal_id: String,
        takeover: bool,
    },
    /// A direct terminal attach client requested scrollback movement.
    ClientAttachScroll {
        client_id: u64,
        source: AttachScrollSource,
        direction: AttachScrollDirection,
        lines: u16,
        column: Option<u16>,
        row: Option<u16>,
        modifiers: u8,
    },
    /// A client sent a resize message.
    ClientResize {
        client_id: u64,
        cols: u16,
        rows: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    },
    /// A client detached gracefully.
    ClientDetach { client_id: u64 },
    /// A client connection was lost.
    ClientDisconnected { client_id: u64 },
    /// Ctrl+C or external shutdown signal received.
    QuitSignal,
}

/// Clamp client-reported terminal dimensions to a viable size.
pub(crate) fn clamp_terminal_size(cols: u16, rows: u16) -> (u16, u16) {
    let clamped_cols = cols.clamp(MIN_CLIENT_COLS, MAX_CLIENT_COLS);
    let clamped_rows = rows.clamp(MIN_CLIENT_ROWS, MAX_CLIENT_ROWS);
    (clamped_cols, clamped_rows)
}

fn parse_client_keybindings(
    keybindings: ClientKeybindings,
) -> Result<Option<Box<crate::config::LiveKeybindConfig>>, String> {
    match keybindings {
        ClientKeybindings::Server => Ok(None),
        ClientKeybindings::Local { keys_toml } => {
            let mut config = toml::from_str::<crate::config::Config>(&keys_toml)
                .map_err(|err| format!("invalid client keybindings: {err}"))?;
            config.keys.command.clear();
            Ok(Some(Box::new(crate::config::LiveKeybindConfig {
                prefix: config.prefix_key(),
                keybinds: config.keybinds(),
            })))
        }
    }
}

/// Handles the client handshake on a blocking thread.
///
/// Reads the `Hello` message, validates the version, sends `Welcome`,
/// and then enters a read loop forwarding messages to the server event channel.
pub(crate) fn handle_client_handshake(
    mut stream: UnixStream,
    client_id: u64,
    server_event_tx: &mpsc::Sender<ServerEvent>,
    server_input_tx: &mpsc::UnboundedSender<ServerEvent>,
    should_quit: &Arc<AtomicBool>,
) -> io::Result<()> {
    // Reset to blocking mode — the accept loop sets nonblocking but
    // the handshake thread needs blocking I/O for read_message/write_message.
    stream.set_nonblocking(false)?;

    // Set a read timeout for the handshake.
    stream.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;

    // Read the Hello message.
    let hello: ClientMessage = match protocol::read_message(&mut stream, MAX_FRAME_SIZE) {
        Ok(msg) => msg,
        Err(protocol::FramingError::UnexpectedEof) => {
            debug!(client_id, "client disconnected before handshake");
            return Ok(());
        }
        Err(protocol::FramingError::Oversized { claimed, max }) => {
            warn!(client_id, claimed, max, "oversized handshake from client");
            return Ok(());
        }
        Err(err) => {
            debug!(client_id, err = %err, "failed to read client hello");
            return Ok(());
        }
    };

    let (
        client_cols,
        client_rows,
        cell_width_px,
        cell_height_px,
        render_encoding,
        keybindings,
        launch_mode,
    ) = match hello {
        ClientMessage::Hello {
            version,
            cols,
            rows,
            cell_width_px,
            cell_height_px,
            requested_encoding,
            keybindings,
            launch_mode,
        } => {
            // Version check.
            match protocol::check_client_version(version) {
                protocol::VersionCheck::Compatible => {}
                protocol::VersionCheck::Incompatible(reason) => {
                    // Send rejection Welcome.
                    let welcome = ServerMessage::Welcome {
                        version: PROTOCOL_VERSION,
                        encoding: RenderEncoding::SemanticFrame,
                        error: Some(reason),
                    };
                    let _ = protocol::write_message(&mut stream, &welcome);
                    return Ok(());
                }
            }

            let keybindings = match parse_client_keybindings(keybindings) {
                Ok(keybindings) => keybindings,
                Err(error) => {
                    let welcome = ServerMessage::Welcome {
                        version: PROTOCOL_VERSION,
                        encoding: RenderEncoding::SemanticFrame,
                        error: Some(error),
                    };
                    let _ = protocol::write_message(&mut stream, &welcome);
                    return Ok(());
                }
            };

            // Clamp size.
            let (clamped_cols, clamped_rows) = clamp_terminal_size(cols, rows);
            (
                clamped_cols,
                clamped_rows,
                cell_width_px.min(MAX_CELL_SIZE_PX),
                cell_height_px.min(MAX_CELL_SIZE_PX),
                requested_encoding,
                keybindings,
                launch_mode,
            )
        }
        _ => {
            // First message must be Hello.
            debug!(client_id, "first message was not Hello, closing");
            let welcome = ServerMessage::Welcome {
                version: PROTOCOL_VERSION,
                encoding: RenderEncoding::SemanticFrame,
                error: Some("expected Hello as first message".to_owned()),
            };
            let _ = protocol::write_message(&mut stream, &welcome);
            return Ok(());
        }
    };

    // Send Welcome.
    let welcome = ServerMessage::Welcome {
        version: PROTOCOL_VERSION,
        encoding: render_encoding,
        error: None,
    };
    protocol::write_message(&mut stream, &welcome).map_err(|e| io::Error::other(e.to_string()))?;

    // Clear read timeout for normal operation.
    stream.set_read_timeout(None)?;

    // Create separate channels for reliable control messages and droppable renders.
    let (control_tx, control_rx) = control_channel();
    let (render_tx, render_rx) = LatestRenderSender::channel();
    let writer = ClientWriter {
        control: control_tx,
        render: render_tx,
    };

    // Start the writer before announcing the client, so that running out of
    // descriptors or threads rejects this connection instead of registering a
    // client that never receives anything.
    let write_stream = stream.try_clone()?;
    write_stream.set_write_timeout(Some(CLIENT_WRITE_STALL_TIMEOUT))?;
    std::thread::Builder::new()
        .name(format!("gmux-client-{client_id}-writer"))
        .spawn(move || client_writer_loop(write_stream, client_id, control_rx, render_rx))?;

    // Notify the main loop about the new client.
    let _ = server_event_tx.blocking_send(ServerEvent::ClientConnected {
        client_id,
        cols: client_cols,
        rows: client_rows,
        cell_width_px,
        cell_height_px,
        render_encoding,
        keybindings,
        direct_attach_requested: launch_mode == ClientLaunchMode::TerminalAttach,
        options: match launch_mode {
            ClientLaunchMode::AppWith(options) => options,
            ClientLaunchMode::App | ClientLaunchMode::TerminalAttach => AttachOptions::default(),
        },
        writer,
    });

    // Enter read loop — read client messages and forward to main loop.
    client_read_loop(
        stream,
        client_id,
        server_event_tx,
        server_input_tx,
        should_quit,
    )
}

/// The client writer loop — prioritizes control messages over render frames.
fn client_writer_loop(
    mut stream: UnixStream,
    client_id: u64,
    control_rx: ControlReceiver,
    render_rx: LatestRenderReceiver,
) {
    let mut control_closed = false;
    let mut render_closed = false;

    loop {
        match control_rx.try_recv() {
            Ok(data) => {
                if !write_framed_bytes(&mut stream, &data) {
                    break;
                }
                continue;
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => {}
            Err(std::sync::mpsc::TryRecvError::Disconnected) => control_closed = true,
        }

        match render_rx.try_recv() {
            Ok(data) => {
                if !write_framed_bytes(&mut stream, &data) {
                    break;
                }
                continue;
            }
            Err(LatestRenderRecvError::Timeout) => {}
            Err(LatestRenderRecvError::Disconnected) => render_closed = true,
        }

        if control_closed && render_closed {
            break;
        }

        if render_closed {
            match control_rx.recv_timeout(Duration::from_millis(5)) {
                Ok(data) => {
                    if !write_framed_bytes(&mut stream, &data) {
                        break;
                    }
                }
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => control_closed = true,
            }
        } else {
            match render_rx.recv_timeout(Duration::from_millis(1)) {
                Ok(data) => {
                    if !write_framed_bytes(&mut stream, &data) {
                        break;
                    }
                }
                Err(LatestRenderRecvError::Timeout) => continue,
                Err(LatestRenderRecvError::Disconnected) => render_closed = true,
            }
        }
    }
    // End the stream once the server has dropped this client, so the peer sees
    // EOF after the last queued message.
    let _ = stream.shutdown(Shutdown::Write);
    debug!(client_id, "client writer thread exiting");
}

fn write_framed_bytes(stream: &mut UnixStream, data: &[u8]) -> bool {
    if let Err(err) = stream.write_all(data) {
        if err.kind() == io::ErrorKind::WouldBlock {
            warn!("client stopped reading, dropping connection");
        } else {
            debug!(err = %err, "client write failed, closing writer");
        }
        // Unblocks the read loop, which reports the disconnect to the main loop.
        let _ = stream.shutdown(Shutdown::Both);
        return false;
    }
    if let Err(err) = stream.flush() {
        debug!(err = %err, "client flush failed, closing writer");
        return false;
    }
    true
}

/// The client read loop — reads messages from the client and forwards to the server event channel.
fn client_read_loop(
    mut stream: UnixStream,
    client_id: u64,
    server_event_tx: &mpsc::Sender<ServerEvent>,
    server_input_tx: &mpsc::UnboundedSender<ServerEvent>,
    should_quit: &Arc<AtomicBool>,
) -> io::Result<()> {
    while !should_quit.load(Ordering::Acquire) {
        let msg: ClientMessage = match protocol::read_message(&mut stream, MAX_GRAPHICS_FRAME_SIZE)
        {
            Ok(msg) => msg,
            Err(protocol::FramingError::UnexpectedEof) => {
                // Client disconnected.
                let _ =
                    server_event_tx.blocking_send(ServerEvent::ClientDisconnected { client_id });
                break;
            }
            Err(protocol::FramingError::Oversized { claimed, max }) => {
                warn!(
                    client_id,
                    claimed, max, "oversized message from client, closing"
                );
                let _ =
                    server_event_tx.blocking_send(ServerEvent::ClientDisconnected { client_id });
                break;
            }
            Err(err) => {
                debug!(client_id, err = %err, "client read error, closing");
                let _ =
                    server_event_tx.blocking_send(ServerEvent::ClientDisconnected { client_id });
                break;
            }
        };

        let event = match msg {
            ClientMessage::Input { data } => {
                // Validate input size.
                if data.len() > MAX_INPUT_PAYLOAD {
                    warn!(
                        client_id,
                        size = data.len(),
                        "oversized input from client, closing"
                    );
                    let _ = server_event_tx
                        .blocking_send(ServerEvent::ClientDisconnected { client_id });
                    break;
                } else {
                    ServerEvent::ClientInput {
                        client_id,
                        data,
                        received_at: Instant::now(),
                    }
                }
            }
            ClientMessage::ClipboardImage { extension, data } => {
                if data.len() > MAX_CLIPBOARD_IMAGE_PAYLOAD {
                    warn!(
                        client_id,
                        size = data.len(),
                        "oversized clipboard image from client, closing"
                    );
                    let _ = server_event_tx
                        .blocking_send(ServerEvent::ClientDisconnected { client_id });
                    break;
                } else {
                    ServerEvent::ClientClipboardImage {
                        client_id,
                        extension,
                        data,
                    }
                }
            }
            ClientMessage::Resize {
                cols,
                rows,
                cell_width_px,
                cell_height_px,
            } => {
                let (clamped_cols, clamped_rows) = clamp_terminal_size(cols, rows);
                ServerEvent::ClientResize {
                    client_id,
                    cols: clamped_cols,
                    rows: clamped_rows,
                    cell_width_px: cell_width_px.min(MAX_CELL_SIZE_PX),
                    cell_height_px: cell_height_px.min(MAX_CELL_SIZE_PX),
                }
            }
            ClientMessage::Detach => ServerEvent::ClientDetach { client_id },
            ClientMessage::AttachTerminal {
                terminal_id,
                takeover,
            } => ServerEvent::ClientAttachTerminal {
                client_id,
                terminal_id,
                takeover,
            },
            ClientMessage::AttachScroll {
                source,
                direction,
                lines,
                column,
                row,
                modifiers,
            } => ServerEvent::ClientAttachScroll {
                client_id,
                source,
                direction,
                lines,
                column,
                row,
                modifiers,
            },
            ClientMessage::Hello { .. } => {
                // Duplicate Hello — ignore.
                continue;
            }
        };

        if is_priority_input_event(&event) {
            if server_input_tx.send(event).is_err() {
                break; // Main loop gone.
            }
        } else if server_event_tx.blocking_send(event).is_err() {
            break; // Main loop gone.
        }
    }

    debug!(client_id, "client read thread exiting");
    Ok(())
}

fn is_priority_input_event(event: &ServerEvent) -> bool {
    matches!(
        event,
        ServerEvent::ClientInput { .. } | ServerEvent::ClientAttachScroll { .. }
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_terminal_size_zero_zero() {
        assert_eq!(
            clamp_terminal_size(0, 0),
            (MIN_CLIENT_COLS, MIN_CLIENT_ROWS)
        );
    }

    #[test]
    fn clamp_terminal_size_one_one() {
        assert_eq!(clamp_terminal_size(1, 1), (1, 1));
    }

    #[test]
    fn clamp_terminal_size_caps_huge_clients() {
        assert_eq!(
            clamp_terminal_size(u16::MAX, u16::MAX),
            (MAX_CLIENT_COLS, MAX_CLIENT_ROWS)
        );
    }

    #[test]
    fn stalled_client_is_dropped_and_its_reader_unblocked() {
        let (client_stream, server_stream) = UnixStream::pair().expect("socket pair");
        let mut read_side = server_stream.try_clone().expect("clone");
        server_stream
            .set_write_timeout(Some(Duration::from_millis(50)))
            .expect("write timeout");
        let (control_tx, control_rx) = control_channel();
        let (_render_tx, render_rx) = LatestRenderSender::channel();
        control_tx
            .send(vec![0; 8 * 1024 * 1024])
            .expect("queue message");

        client_writer_loop(server_stream, 7, control_rx, render_rx);

        assert_eq!(io::Read::read(&mut read_side, &mut [0u8; 1]).unwrap(), 0);
        assert!(control_tx.send(vec![0]).is_err());
        drop(client_stream);
    }

    #[test]
    fn dropping_a_client_flushes_control_messages_then_ends_the_stream() {
        let (mut client_stream, server_stream) = UnixStream::pair().expect("socket pair");
        let _read_side = server_stream.try_clone().expect("clone");
        let (control_tx, control_rx) = control_channel();
        let (render_tx, render_rx) = LatestRenderSender::channel();
        control_tx.send(b"bye".to_vec()).expect("queue message");
        drop((control_tx, render_tx));

        client_writer_loop(server_stream, 7, control_rx, render_rx);

        let mut received = Vec::new();
        io::Read::read_to_end(&mut client_stream, &mut received).unwrap();
        assert_eq!(received, b"bye");
    }

    #[test]
    fn control_queue_rejects_messages_past_its_limits() {
        let (control_tx, control_rx) = control_channel();
        for _ in 0..MAX_QUEUED_CONTROL_MESSAGES {
            control_tx.send(vec![0]).expect("within message limit");
        }
        assert!(control_tx.send(vec![0]).is_err());
        control_rx.recv().expect("queued message");
        assert!(control_tx.send(vec![0]).is_ok());

        let (control_tx, control_rx) = control_channel();
        control_tx
            .send(vec![0; MAX_QUEUED_CONTROL_BYTES])
            .expect("within byte limit");
        assert!(control_tx.send(vec![0]).is_err());
        control_rx.recv().expect("queued message");
        assert!(control_tx.send(vec![0]).is_ok());
    }

    #[test]
    fn clamp_terminal_size_preserves_narrow_client_size() {
        assert_eq!(clamp_terminal_size(40, 12), (40, 12));
    }

    #[test]
    fn clamp_terminal_size_valid() {
        assert_eq!(clamp_terminal_size(120, 40), (120, 40));
    }

    #[test]
    fn clamp_terminal_size_exact_minimum() {
        assert_eq!(
            clamp_terminal_size(MIN_CLIENT_COLS, MIN_CLIENT_ROWS),
            (MIN_CLIENT_COLS, MIN_CLIENT_ROWS)
        );
    }

    #[test]
    fn parse_client_keybindings_accepts_local_profile() {
        let keybindings = parse_client_keybindings(ClientKeybindings::Local {
            keys_toml: r#"
[keys]
prefix = "ctrl+a"
new_tab = "prefix+t"

[[keys.command]]
key = "prefix+g"
command = "lazygit"
"#
            .to_owned(),
        })
        .expect("valid client keybindings")
        .expect("local profile");

        assert_eq!(keybindings.prefix.0, crossterm::event::KeyCode::Char('a'));
        assert!(keybindings
            .keybinds
            .new_tab
            .bindings
            .iter()
            .any(|binding| binding.label == "prefix+t"));
        assert!(keybindings.keybinds.custom_commands.is_empty());
    }

    #[test]
    fn parse_client_keybindings_tolerates_disabled_bindings() {
        let keybindings = parse_client_keybindings(ClientKeybindings::Local {
            keys_toml: r#"
[keys]
new_tab = "ctrl+notakey"
"#
            .to_owned(),
        })
        .expect("diagnostic-only client keybindings should be accepted")
        .expect("local profile");

        assert!(keybindings.keybinds.new_tab.bindings.is_empty());
        assert!(keybindings
            .keybinds
            .next_tab
            .bindings
            .iter()
            .any(|binding| binding.label == "prefix+n"));
    }

    #[test]
    fn handshake_negotiates_terminal_ansi_encoding() {
        let (mut client_stream, server_stream) = UnixStream::pair().expect("socket pair");
        let (server_event_tx, mut server_event_rx) = mpsc::channel(4);
        let (server_input_tx, _server_input_rx) = mpsc::unbounded_channel();
        let should_quit = Arc::new(AtomicBool::new(false));
        let handshake_quit = should_quit.clone();
        let handle = std::thread::spawn(move || {
            handle_client_handshake(
                server_stream,
                42,
                &server_event_tx,
                &server_input_tx,
                &handshake_quit,
            )
        });

        protocol::write_message(
            &mut client_stream,
            &ClientMessage::Hello {
                version: PROTOCOL_VERSION,
                cols: 100,
                rows: 30,
                cell_width_px: 8,
                cell_height_px: 16,
                requested_encoding: RenderEncoding::TerminalAnsi,
                keybindings: ClientKeybindings::Server,
                launch_mode: ClientLaunchMode::App,
            },
        )
        .expect("write hello");

        let welcome: ServerMessage =
            protocol::read_message(&mut client_stream, MAX_FRAME_SIZE).expect("read welcome");
        match welcome {
            ServerMessage::Welcome {
                version,
                encoding,
                error,
            } => {
                assert_eq!(version, PROTOCOL_VERSION);
                assert_eq!(encoding, RenderEncoding::TerminalAnsi);
                assert_eq!(error, None);
            }
            other => panic!("expected Welcome, got {other:?}"),
        }

        match server_event_rx
            .blocking_recv()
            .expect("client connected event")
        {
            ServerEvent::ClientConnected {
                client_id,
                cols,
                rows,
                cell_width_px,
                cell_height_px,
                render_encoding,
                keybindings,
                direct_attach_requested,
                options,
                writer,
            } => {
                assert_eq!(client_id, 42);
                assert_eq!((cols, rows), (100, 30));
                assert_eq!((cell_width_px, cell_height_px), (8, 16));
                assert_eq!(render_encoding, RenderEncoding::TerminalAnsi);
                assert!(keybindings.is_none());
                assert!(!direct_attach_requested);
                assert_eq!(options, AttachOptions::default());
                drop(writer);
            }
            other => panic!("expected ClientConnected, got {other:?}"),
        }

        drop(client_stream);
        should_quit.store(true, Ordering::Release);
        handle
            .join()
            .expect("handshake thread join")
            .expect("handshake thread result");
    }

    #[test]
    fn handshake_marks_terminal_attach_launch_mode() {
        let (mut client_stream, server_stream) = UnixStream::pair().expect("socket pair");
        let (server_event_tx, mut server_event_rx) = mpsc::channel(4);
        let (server_input_tx, _server_input_rx) = mpsc::unbounded_channel();
        let should_quit = Arc::new(AtomicBool::new(false));
        let handshake_quit = should_quit.clone();
        let handle = std::thread::spawn(move || {
            handle_client_handshake(
                server_stream,
                42,
                &server_event_tx,
                &server_input_tx,
                &handshake_quit,
            )
        });

        protocol::write_message(
            &mut client_stream,
            &ClientMessage::Hello {
                version: PROTOCOL_VERSION,
                cols: 100,
                rows: 30,
                cell_width_px: 8,
                cell_height_px: 16,
                requested_encoding: RenderEncoding::TerminalAnsi,
                keybindings: ClientKeybindings::Server,
                launch_mode: ClientLaunchMode::TerminalAttach,
            },
        )
        .expect("write hello");

        let welcome: ServerMessage =
            protocol::read_message(&mut client_stream, MAX_FRAME_SIZE).expect("read welcome");
        match welcome {
            ServerMessage::Welcome {
                version,
                encoding,
                error,
            } => {
                assert_eq!(version, PROTOCOL_VERSION);
                assert_eq!(encoding, RenderEncoding::TerminalAnsi);
                assert_eq!(error, None);
            }
            other => panic!("expected Welcome, got {other:?}"),
        }

        match server_event_rx
            .blocking_recv()
            .expect("client connected event")
        {
            ServerEvent::ClientConnected {
                direct_attach_requested,
                writer,
                ..
            } => {
                assert!(direct_attach_requested);
                drop(writer);
            }
            other => panic!("expected ClientConnected, got {other:?}"),
        }

        drop(client_stream);
        should_quit.store(true, Ordering::Release);
        handle
            .join()
            .expect("handshake thread join")
            .expect("handshake thread result");
    }

    #[test]
    fn client_read_loop_rejects_oversized_input() {
        let (mut client_stream, server_stream) = UnixStream::pair().expect("socket pair");
        let (server_event_tx, mut server_event_rx) = mpsc::channel(4);
        let (server_input_tx, _server_input_rx) = mpsc::unbounded_channel();
        let should_quit = Arc::new(AtomicBool::new(false));
        let read_quit = should_quit.clone();
        let handle = std::thread::spawn(move || {
            client_read_loop(
                server_stream,
                7,
                &server_event_tx,
                &server_input_tx,
                &read_quit,
            )
        });

        protocol::write_message(
            &mut client_stream,
            &ClientMessage::Input {
                data: vec![b'x'; MAX_INPUT_PAYLOAD + 1],
            },
        )
        .expect("write oversized input");

        match server_event_rx
            .blocking_recv()
            .expect("client disconnected event")
        {
            ServerEvent::ClientDisconnected { client_id } => assert_eq!(client_id, 7),
            other => panic!("expected ClientDisconnected, got {other:?}"),
        }

        drop(client_stream);
        should_quit.store(true, Ordering::Release);
        handle
            .join()
            .expect("read thread join")
            .expect("read thread result");
    }

    #[test]
    fn handshake_timeout_is_within_five_second_deadline() {
        // The handshake timeout must be short enough that
        // the connection is guaranteed to close within 5 seconds even with
        // OS overhead (thread scheduling, timer slack, cleanup).
        assert!(
            HANDSHAKE_TIMEOUT < Duration::from_secs(5),
            "HANDSHAKE_TIMEOUT ({:?}) must be less than 5 seconds to guarantee \
             connection close within the 5-second deadline",
            HANDSHAKE_TIMEOUT
        );
    }
}
