use std::{
    collections::VecDeque,
    io::{Read, Write},
    os::fd::{AsRawFd, OwnedFd, RawFd},
    panic::{catch_unwind, AssertUnwindSafe},
    sync::{mpsc as std_mpsc, Arc, Mutex},
    time::{Duration, Instant},
};

use bytes::Bytes;
use tokio::sync::mpsc;
use tracing::{debug, error, warn};

use crate::pty::{fd, write_queue::WriteQueue};

// Everything that gives the actor work also wakes it, and dropping the last
// handle closes the wake pipe.
const POLL_FOREVER: i32 = -1;
const ACTOR_WRITE_CHUNK_BUDGET_PER_TURN: usize = 8;
const ACTOR_WRITE_BYTE_BUDGET_PER_TURN: usize = 64 * 1024;
/// Replies to terminal queries kept for a program that is not reading them.
const MAX_PENDING_RESPONSE_BYTES: usize = 1024 * 1024;
const HANDOFF_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActorState {
    Running,
    Quiesced,
    Released,
}

pub(crate) struct PtyReadResult {
    pub terminal_responses: Vec<Bytes>,
}

impl PtyReadResult {
    pub(crate) fn empty() -> Self {
        Self {
            terminal_responses: Vec::new(),
        }
    }
}

type ReadCallback = Box<dyn FnMut(&[u8]) -> PtyReadResult + Send + 'static>;
type ReaderExitCallback = Box<dyn FnOnce() + Send + 'static>;

#[derive(Debug, Clone, Copy)]
pub(crate) struct PtyAppResponseTiming {
    pub(crate) read_at: Instant,
    pub(crate) duration: Duration,
}

#[derive(Debug, Default)]
pub(crate) struct PtyDebugTimings {
    last_app_response: Option<PtyAppResponseTiming>,
}

impl PtyDebugTimings {
    fn record_app_response(&mut self, read_at: Instant, duration: Duration) {
        self.last_app_response = Some(PtyAppResponseTiming { read_at, duration });
    }

    pub(crate) fn take_app_response_timing(&mut self) -> Option<PtyAppResponseTiming> {
        self.last_app_response.take()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PtyResize {
    rows: u16,
    cols: u16,
    cell_width_px: u32,
    cell_height_px: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PtyResizeRequest {
    resize: PtyResize,
    terminal_responses: Vec<Bytes>,
}

#[derive(Default)]
struct SharedPtyControls {
    resize: Option<PtyResizeRequest>,
    nudge: Option<PtyResize>,
}

pub(crate) struct PtyIoActorConfig {
    pub pane_id: u32,
    pub master_fd: OwnedFd,
    pub initially_quiesced: bool,
    pub debug_timings: Arc<Mutex<PtyDebugTimings>>,
    pub on_read: ReadCallback,
    pub on_reader_exit: Option<ReaderExitCallback>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingWriteSource {
    UserInput,
    TerminalResponse,
}

#[derive(Debug)]
struct PendingWrite {
    bytes: Bytes,
    source: PendingWriteSource,
}

enum PtyIoControlCommand {
    BeginHandoff(std_mpsc::Sender<std::io::Result<()>>),
    DuplicateForHandoff(std_mpsc::Sender<std::io::Result<RawFd>>),
    ForegroundProcessGroup(std_mpsc::Sender<Option<u32>>),
    RollbackHandoff(std_mpsc::Sender<std::io::Result<()>>),
    ReleaseAfterCommit(std_mpsc::Sender<std::io::Result<()>>),
    Shutdown,
}

#[derive(Clone)]
pub(crate) struct PtyIoActorHandle {
    user_writes: WriteQueue,
    control_tx: std_mpsc::Sender<PtyIoControlCommand>,
    // Dropped after `control_tx`, so the actor sees that no handle is left.
    wake: fd::WakeWriter,
    controls: Arc<Mutex<SharedPtyControls>>,
}

/// An actor that is writing its last input before a handoff.
pub(crate) struct HandoffStart(std_mpsc::Receiver<std::io::Result<()>>);

impl HandoffStart {
    #[cfg(test)]
    pub(crate) fn finished() -> Self {
        let (reply_tx, reply_rx) = std_mpsc::channel();
        let _ = reply_tx.send(Ok(()));
        Self(reply_rx)
    }

    pub(crate) fn wait(self, deadline: Instant) -> std::io::Result<()> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        self.0.recv_timeout(remaining).unwrap_or_else(|_| {
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for PTY actor to quiesce",
            ))
        })
    }
}

impl PtyIoActorHandle {
    /// Queues all of `bytes`, waiting while the program is far behind.
    pub(crate) async fn write_user_input(
        &self,
        bytes: Bytes,
    ) -> Result<(), mpsc::error::SendError<Bytes>> {
        self.user_writes.push(bytes).await?;
        self.wake_actor();
        Ok(())
    }

    /// Queues all of `bytes`, or none if the program is far behind.
    pub(crate) fn try_write_user_input(
        &self,
        bytes: Bytes,
    ) -> Result<(), mpsc::error::TrySendError<Bytes>> {
        self.user_writes.try_push(bytes)?;
        self.wake_actor();
        Ok(())
    }

    pub(crate) fn resize(
        &self,
        rows: u16,
        cols: u16,
        cell_width_px: u32,
        cell_height_px: u32,
        terminal_responses: Vec<Bytes>,
    ) {
        {
            let mut controls = self
                .controls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            controls.resize = Some(PtyResizeRequest {
                resize: PtyResize {
                    rows,
                    cols,
                    cell_width_px,
                    cell_height_px,
                },
                terminal_responses,
            });
        }
        self.wake_actor();
    }

    pub(crate) fn nudge_child_redraw_after_handoff(
        &self,
        rows: u16,
        cols: u16,
        cell_width_px: u32,
        cell_height_px: u32,
    ) {
        {
            let mut controls = self
                .controls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            controls.nudge = Some(PtyResize {
                rows,
                cols,
                cell_width_px,
                cell_height_px,
            });
        }
        self.wake_actor();
    }

    /// Writes what was accepted, then stops. Roll back if this or the wait fails.
    pub(crate) fn start_handoff(&self) -> std::io::Result<HandoffStart> {
        let (reply_tx, reply_rx) = std_mpsc::channel();
        // Closed first, so the actor writes everything that was accepted.
        self.user_writes.set_accepting(false);
        self.control_tx
            .send(PtyIoControlCommand::BeginHandoff(reply_tx))
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pty actor closed"))?;
        self.wake_actor();
        Ok(HandoffStart(reply_rx))
    }

    pub(crate) fn begin_handoff(&self, timeout: Duration) -> std::io::Result<()> {
        let result = self
            .start_handoff()
            .and_then(|start| start.wait(Instant::now() + timeout));
        if result.is_err() {
            let _ = self.rollback_handoff();
        }
        result
    }

    pub(crate) fn duplicate_for_handoff(&self) -> std::io::Result<RawFd> {
        let (reply_tx, reply_rx) = std_mpsc::channel();
        self.control_tx
            .send(PtyIoControlCommand::DuplicateForHandoff(reply_tx))
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pty actor closed"))?;
        self.wake_actor();
        reply_rx.recv_timeout(Duration::from_secs(1)).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for PTY handoff duplicate",
            )
        })?
    }

    pub(crate) fn foreground_process_group_id(&self) -> Option<u32> {
        let (reply_tx, reply_rx) = std_mpsc::channel();
        self.control_tx
            .send(PtyIoControlCommand::ForegroundProcessGroup(reply_tx))
            .ok()?;
        self.wake_actor();
        reply_rx.recv_timeout(Duration::from_secs(1)).ok()?
    }

    pub(crate) fn rollback_handoff(&self) -> std::io::Result<()> {
        let (reply_tx, reply_rx) = std_mpsc::channel();
        self.control_tx
            .send(PtyIoControlCommand::RollbackHandoff(reply_tx))
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pty actor closed"))?;
        self.wake_actor();
        let result = reply_rx.recv_timeout(Duration::from_secs(1)).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for PTY handoff rollback",
            )
        })?;
        if result.is_ok() {
            self.user_writes.set_accepting(true);
        }
        result
    }

    pub(crate) fn release_after_commit(&self) -> std::io::Result<()> {
        self.user_writes.set_accepting(false);
        let (reply_tx, reply_rx) = std_mpsc::channel();
        self.control_tx
            .send(PtyIoControlCommand::ReleaseAfterCommit(reply_tx))
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pty actor closed"))?;
        self.wake_actor();
        reply_rx.recv_timeout(Duration::from_secs(1)).map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "timed out waiting for PTY actor release",
            )
        })?
    }

    pub(crate) fn shutdown(&self) {
        self.user_writes.set_accepting(false);
        if self.control_tx.send(PtyIoControlCommand::Shutdown).is_ok() {
            self.wake_actor();
        }
    }

    fn wake_actor(&self) {
        if let Err(err) = self.wake.wake() {
            debug!(err = %err, "failed to wake PTY actor");
        }
    }
}

pub(crate) struct PtyIoActor;

impl PtyIoActor {
    pub(crate) fn spawn(config: PtyIoActorConfig) -> std::io::Result<PtyIoActorHandle> {
        Self::spawn_inner(config, None)
    }

    fn spawn_inner(
        config: PtyIoActorConfig,
        poll_observer: Option<std_mpsc::Sender<()>>,
    ) -> std::io::Result<PtyIoActorHandle> {
        fd::set_cloexec(config.master_fd.as_raw_fd())?;
        fd::set_nonblocking(config.master_fd.as_raw_fd())?;

        let (control_tx, control_rx) = std_mpsc::channel();
        let wake_pipe = fd::create_wake_pipe()?;
        let user_writes = WriteQueue::new(!config.initially_quiesced);
        let controls = Arc::new(Mutex::new(SharedPtyControls::default()));
        let handle = PtyIoActorHandle {
            user_writes: user_writes.clone(),
            control_tx,
            wake: wake_pipe.writer,
            controls: Arc::clone(&controls),
        };

        let mut runner = PtyIoActorRunner {
            pane_id: config.pane_id,
            file: std::fs::File::from(config.master_fd),
            user_writes,
            control_rx,
            state: if config.initially_quiesced {
                ActorState::Quiesced
            } else {
                ActorState::Running
            },
            pending_writes: VecDeque::new(),
            pending_response_bytes: 0,
            current_write_offset: 0,
            write_blocked: false,
            wake_read_fd: wake_pipe.read_fd,
            controls,
            debug_timings: config.debug_timings,
            pending_user_input_written_at: None,
            on_read: config.on_read,
            on_reader_exit: config.on_reader_exit,
            poll_observer,
        };
        std::thread::Builder::new()
            .name(format!("gmux-pty-{}", config.pane_id))
            .spawn(move || runner.run())
            .map_err(|err| std::io::Error::other(err.to_string()))?;

        Ok(handle)
    }

    #[cfg(test)]
    fn spawn_with_poll_observer(
        config: PtyIoActorConfig,
        poll_observer: std_mpsc::Sender<()>,
    ) -> std::io::Result<PtyIoActorHandle> {
        Self::spawn_inner(config, Some(poll_observer))
    }
}

struct PtyIoActorRunner {
    pane_id: u32,
    file: std::fs::File,
    user_writes: WriteQueue,
    control_rx: std_mpsc::Receiver<PtyIoControlCommand>,
    state: ActorState,
    pending_writes: VecDeque<PendingWrite>,
    pending_response_bytes: usize,
    current_write_offset: usize,
    /// The PTY took no more input, and has not become writable since.
    write_blocked: bool,
    wake_read_fd: OwnedFd,
    controls: Arc<Mutex<SharedPtyControls>>,
    debug_timings: Arc<Mutex<PtyDebugTimings>>,
    pending_user_input_written_at: Option<Instant>,
    on_read: ReadCallback,
    on_reader_exit: Option<ReaderExitCallback>,
    poll_observer: Option<std_mpsc::Sender<()>>,
}

impl PtyIoActorRunner {
    fn run(&mut self) {
        while !self.drain_control_commands() && self.state != ActorState::Released {
            self.apply_pending_controls();
            if !self.write_blocked {
                self.flush_pending_writes_once();
            }

            if let Some(poll_observer) = &self.poll_observer {
                let _ = poll_observer.send(());
            }

            if let Err(err) = self.wait_and_read(self.state == ActorState::Running, POLL_FOREVER) {
                debug!(pane = self.pane_id, err = %err, "PTY actor stopping");
                break;
            }
        }

        self.user_writes.close();
        if let Some(on_reader_exit) = self.on_reader_exit.take() {
            on_reader_exit();
        }
        debug!(pane = self.pane_id, "PTY actor exiting");
    }

    /// Waits until there is something to do and reads output. Programs may stop
    /// reading input until their output is read, so blocked writes never keep
    /// this from reading.
    fn wait_and_read(&mut self, read: bool, timeout_ms: i32) -> std::io::Result<()> {
        let readiness = fd::poll_pty_and_wake(
            self.file.as_raw_fd(),
            self.wake_read_fd.as_raw_fd(),
            read,
            !self.pending_writes.is_empty() || !self.user_writes.is_empty(),
            timeout_ms,
        )?;
        if readiness.wake_ready {
            fd::drain_wake_fd(self.wake_read_fd.as_raw_fd())?;
        }
        if readiness.pty_write_ready {
            self.write_blocked = false;
        }
        if readiness.pty_read_ready && !self.read_once() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "PTY closed",
            ));
        }
        Ok(())
    }

    fn drain_control_commands(&mut self) -> bool {
        let mut should_exit = false;
        loop {
            match self.control_rx.try_recv() {
                Ok(command) => {
                    if self.handle_control_command(command) {
                        should_exit = true;
                        break;
                    }
                }
                Err(std_mpsc::TryRecvError::Empty) => break,
                Err(std_mpsc::TryRecvError::Disconnected) => {
                    should_exit = true;
                    break;
                }
            }
        }
        should_exit
    }

    fn handle_control_command(&mut self, command: PtyIoControlCommand) -> bool {
        match command {
            PtyIoControlCommand::BeginHandoff(reply) => {
                let result = self.begin_handoff();
                let _ = reply.send(result);
            }
            PtyIoControlCommand::DuplicateForHandoff(reply) => {
                let result = if self.state == ActorState::Quiesced {
                    fd::duplicate_cloexec_fd(self.file.as_raw_fd())
                } else {
                    Err(std::io::Error::other(
                        "PTY actor must be quiesced before handoff duplication",
                    ))
                };
                let _ = reply.send(result);
            }
            PtyIoControlCommand::ForegroundProcessGroup(reply) => {
                let result =
                    crate::platform::foreground_process_group_id_for_tty_fd(self.file.as_raw_fd());
                let _ = reply.send(result);
            }
            PtyIoControlCommand::RollbackHandoff(reply) => {
                let result = if self.state == ActorState::Released {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "PTY actor was released before handoff rollback",
                    ))
                } else {
                    self.state = ActorState::Running;
                    Ok(())
                };
                let _ = reply.send(result);
            }
            PtyIoControlCommand::ReleaseAfterCommit(reply) => {
                self.state = ActorState::Released;
                self.clear_pending_writes();
                let _ = reply.send(Ok(()));
                return true;
            }
            PtyIoControlCommand::Shutdown => return true,
        }
        false
    }

    fn begin_handoff(&mut self) -> std::io::Result<()> {
        self.apply_pending_controls();
        if self.state == ActorState::Released {
            return Err(std::io::Error::new(
                std::io::ErrorKind::BrokenPipe,
                "PTY actor was released before handoff quiesce",
            ));
        }
        let deadline = Instant::now() + HANDOFF_DRAIN_TIMEOUT;
        loop {
            if !self.write_blocked {
                self.flush_pending_writes_once();
            }
            if self.pending_writes.is_empty() && self.user_writes.is_empty() {
                break;
            }
            if !self.write_blocked {
                continue;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                if self.drop_unread_replies() {
                    break;
                }
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "timed out draining PTY writes before handoff",
                ));
            }
            let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
            self.wait_and_read(true, timeout_ms)?;
        }
        self.state = ActorState::Quiesced;
        Ok(())
    }

    /// A program that never reads its input must not block an upgrade of all
    /// panes, but only replies it did not wait for may be lost. Returns whether
    /// nothing else is left.
    fn drop_unread_replies(&mut self) -> bool {
        let only_replies = self.user_writes.is_empty()
            && self
                .pending_writes
                .iter()
                .all(|write| write.source == PendingWriteSource::TerminalResponse);
        if only_replies {
            debug!(
                pane = self.pane_id,
                bytes = self.pending_response_bytes,
                "dropped terminal replies nobody reads before a handoff"
            );
            self.clear_pending_writes();
        }
        only_replies
    }

    fn apply_pending_controls(&mut self) {
        let (resize, nudge) = {
            let mut controls = self
                .controls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (controls.resize.take(), controls.nudge.take())
        };
        if self.state == ActorState::Released {
            return;
        }
        if let Some(request) = resize {
            self.resize(request.resize);
            self.enqueue_terminal_responses(request.terminal_responses);
        }
        if let Some(nudge) = nudge {
            self.nudge(nudge);
        }
    }

    fn read_once(&mut self) -> bool {
        let mut buf = [0u8; 8192];
        match self.file.read(&mut buf) {
            Ok(0) => false,
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => true,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => true,
            Err(err) => {
                debug!(pane = self.pane_id, err = %err, "PTY actor read failed");
                false
            }
            Ok(n) => {
                if let Some(written_at) = self.pending_user_input_written_at.take() {
                    let read_at = Instant::now();
                    let duration = read_at.saturating_duration_since(written_at);
                    if let Ok(mut debug_timings) = self.debug_timings.lock() {
                        debug_timings.record_app_response(read_at, duration);
                        crate::render_prof::duration("pty.app_response", duration);
                    }
                }
                let on_read = &mut self.on_read;
                // Losing one chunk is better than losing the shell behind it.
                let result =
                    catch_unwind(AssertUnwindSafe(|| on_read(&buf[..n]))).unwrap_or_else(|_| {
                        error!(pane = self.pane_id, "dropped PTY output after a panic");
                        PtyReadResult::empty()
                    });
                self.enqueue_terminal_responses(result.terminal_responses);
                true
            }
        }
    }

    fn enqueue_terminal_responses(&mut self, terminal_responses: Vec<Bytes>) {
        if self.state == ActorState::Released {
            return;
        }
        for bytes in terminal_responses {
            if bytes.is_empty() {
                continue;
            }
            if self.pending_response_bytes + bytes.len() > MAX_PENDING_RESPONSE_BYTES {
                debug!(pane = self.pane_id, "dropped a terminal reply nobody reads");
                continue;
            }
            self.pending_response_bytes += bytes.len();
            self.pending_writes.push_back(PendingWrite {
                bytes,
                source: PendingWriteSource::TerminalResponse,
            });
        }
    }

    fn finish_current_write(&mut self) {
        if let Some(write) = self.pending_writes.pop_front() {
            if write.source == PendingWriteSource::TerminalResponse {
                self.pending_response_bytes -= write.bytes.len();
            }
        }
        self.current_write_offset = 0;
    }

    fn clear_pending_writes(&mut self) {
        self.pending_writes.clear();
        self.pending_response_bytes = 0;
        self.current_write_offset = 0;
    }

    /// Writes a bounded amount. User input is taken from the shared queue only
    /// when needed, so its limit covers everything that is not being written.
    fn flush_pending_writes_once(&mut self) {
        let mut completed_chunks = 0usize;
        let mut written_bytes = 0usize;
        loop {
            if self.pending_writes.is_empty() {
                self.pending_writes
                    .extend(self.user_writes.pop().map(|bytes| PendingWrite {
                        bytes,
                        source: PendingWriteSource::UserInput,
                    }));
            }
            let Some(write) = self.pending_writes.front() else {
                break;
            };
            if self.current_write_offset >= write.bytes.len() {
                self.finish_current_write();
                continue;
            }

            if completed_chunks >= ACTOR_WRITE_CHUNK_BUDGET_PER_TURN
                || written_bytes >= ACTOR_WRITE_BYTE_BUDGET_PER_TURN
            {
                return;
            }

            let chunk = &write.bytes[self.current_write_offset..];
            let record_user_input_write =
                self.current_write_offset == 0 && write.source == PendingWriteSource::UserInput;
            match self.file.write(chunk) {
                Ok(0) => {
                    warn!(pane = self.pane_id, "PTY actor write returned zero bytes");
                    self.write_blocked = true;
                    return;
                }
                Ok(written) => {
                    if record_user_input_write {
                        self.pending_user_input_written_at = Some(Instant::now());
                    }
                    written_bytes = written_bytes.saturating_add(written);
                    self.current_write_offset += written;
                    if self.current_write_offset >= write.bytes.len() {
                        self.finish_current_write();
                        completed_chunks += 1;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    self.write_blocked = true;
                    return;
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => return,
                Err(err) => {
                    warn!(pane = self.pane_id, err = %err, "PTY actor write failed");
                    self.clear_pending_writes();
                    return;
                }
            }
        }
        let _ = self.file.flush();
    }

    fn resize(&self, resize: PtyResize) {
        self.log_resize_result(fd::resize_pty_fd(
            self.file.as_raw_fd(),
            resize.rows,
            resize.cols,
            resize.cell_width_px,
            resize.cell_height_px,
        ));
    }

    fn nudge(&mut self, resize: PtyResize) {
        if self.state == ActorState::Released {
            return;
        }
        let nudge = if resize.rows > 2 {
            (
                resize.rows - 1,
                resize.cols,
                resize.cell_width_px,
                resize.cell_height_px,
            )
        } else {
            (
                resize.rows,
                resize.cols.saturating_sub(1).max(4),
                resize.cell_width_px,
                resize.cell_height_px,
            )
        };
        if nudge
            == (
                resize.rows,
                resize.cols,
                resize.cell_width_px,
                resize.cell_height_px,
            )
        {
            return;
        }
        self.log_resize_result(fd::resize_pty_fd(
            self.file.as_raw_fd(),
            nudge.0,
            nudge.1,
            nudge.2,
            nudge.3,
        ));
        std::thread::sleep(Duration::from_millis(30));
        self.log_resize_result(fd::resize_pty_fd(
            self.file.as_raw_fd(),
            resize.rows,
            resize.cols,
            resize.cell_width_px,
            resize.cell_height_px,
        ));
    }

    fn log_resize_result(&self, result: std::io::Result<()>) {
        if let Err(err) = result {
            debug!(pane = self.pane_id, err = %err, "PTY resize failed");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        os::fd::{AsRawFd, FromRawFd, IntoRawFd},
        os::unix::net::UnixStream,
    };

    fn test_wake_pair() -> (fd::WakeWriter, OwnedFd) {
        let pipe = fd::create_wake_pipe().expect("wake pipe");
        (pipe.writer, pipe.read_fd)
    }

    fn test_debug_timings() -> Arc<Mutex<PtyDebugTimings>> {
        Arc::new(Mutex::new(PtyDebugTimings::default()))
    }

    fn actor_with_socket_pair(
        initially_quiesced: bool,
    ) -> (PtyIoActorHandle, UnixStream, std_mpsc::Receiver<Bytes>) {
        actor_with_socket_pair_and_poll_observer(initially_quiesced, None)
    }

    fn actor_with_socket_pair_and_poll_observer(
        initially_quiesced: bool,
        poll_observer: Option<std_mpsc::Sender<()>>,
    ) -> (PtyIoActorHandle, UnixStream, std_mpsc::Receiver<Bytes>) {
        let (handle, peer, read_rx, _) =
            actor_with_socket_pair_and_poll_observer_and_timings(initially_quiesced, poll_observer);
        (handle, peer, read_rx)
    }

    fn actor_with_socket_pair_and_poll_observer_and_timings(
        initially_quiesced: bool,
        poll_observer: Option<std_mpsc::Sender<()>>,
    ) -> (
        PtyIoActorHandle,
        UnixStream,
        std_mpsc::Receiver<Bytes>,
        Arc<Mutex<PtyDebugTimings>>,
    ) {
        let (actor_socket, peer) = UnixStream::pair().expect("socket pair");
        actor_socket
            .set_nonblocking(true)
            .expect("actor socket nonblocking");
        peer.set_read_timeout(Some(Duration::from_secs(1)))
            .expect("peer timeout");
        let owned = unsafe { OwnedFd::from_raw_fd(actor_socket.into_raw_fd()) };
        let (read_tx, read_rx) = std_mpsc::channel();
        let debug_timings = test_debug_timings();
        let config = PtyIoActorConfig {
            pane_id: 1,
            master_fd: owned,
            initially_quiesced,
            debug_timings: debug_timings.clone(),
            on_read: Box::new(move |bytes| {
                read_tx
                    .send(Bytes::copy_from_slice(bytes))
                    .expect("read callback receiver alive");
                PtyReadResult::empty()
            }),
            on_reader_exit: None,
        };
        let handle = if let Some(poll_observer) = poll_observer {
            PtyIoActor::spawn_with_poll_observer(config, poll_observer)
        } else {
            PtyIoActor::spawn(config)
        }
        .expect("actor spawn");
        (handle, peer, read_rx, debug_timings)
    }

    #[test]
    fn actor_keeps_reading_after_a_read_callback_panics() {
        let (actor_socket, mut peer) = UnixStream::pair().expect("socket pair");
        let (read_tx, read_rx) = std_mpsc::channel();
        let mut calls = 0;
        let handle = PtyIoActor::spawn(PtyIoActorConfig {
            pane_id: 1,
            master_fd: OwnedFd::from(actor_socket),
            initially_quiesced: false,
            debug_timings: test_debug_timings(),
            on_read: Box::new(move |bytes| {
                calls += 1;
                read_tx.send(bytes.to_vec()).expect("test is listening");
                assert_ne!(calls, 1, "first read panics");
                PtyReadResult::empty()
            }),
            on_reader_exit: None,
        })
        .expect("actor spawn");

        for chunk in [b"first", b"again"] {
            peer.write_all(chunk).expect("write to actor");
            assert_eq!(
                read_rx.recv_timeout(Duration::from_secs(5)).as_deref(),
                Ok(chunk.as_slice())
            );
        }
        handle.shutdown();
    }

    #[test]
    fn actor_writes_user_input_to_owned_fd() {
        let (handle, mut peer, _read_rx) = actor_with_socket_pair(false);

        handle
            .try_write_user_input(Bytes::from_static(b"hello"))
            .expect("write command accepted");

        let mut buf = [0u8; 5];
        peer.read_exact(&mut buf).expect("peer receives write");
        assert_eq!(&buf, b"hello");
        handle.shutdown();
    }

    #[test]
    fn actor_wakes_idle_poll_for_user_input() {
        let (poll_tx, poll_rx) = std_mpsc::channel();
        let (handle, mut peer, _read_rx) =
            actor_with_socket_pair_and_poll_observer(false, Some(poll_tx));
        peer.set_read_timeout(Some(Duration::from_millis(500)))
            .expect("peer timeout");
        poll_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("actor entered idle poll");

        let start = Instant::now();
        handle
            .try_write_user_input(Bytes::from_static(b"x"))
            .expect("write command accepted");

        let mut buf = [0u8; 1];
        peer.read_exact(&mut buf)
            .expect("peer receives write without waiting for actor poll timeout");
        assert_eq!(&buf, b"x");
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "actor write should be driven by wake fd, not the idle poll timeout"
        );
        handle.shutdown();
    }

    #[test]
    fn poll_ignores_pty_hup_without_pty_interest() {
        let (actor_socket, peer) = UnixStream::pair().expect("socket pair");
        actor_socket
            .set_nonblocking(true)
            .expect("actor socket nonblocking");
        drop(peer);
        let wake_pipe = fd::create_wake_pipe().expect("wake pipe");

        let readiness = fd::poll_pty_and_wake(
            actor_socket.as_raw_fd(),
            wake_pipe.read_fd.as_raw_fd(),
            false,
            false,
            10,
        )
        .expect("poll succeeds");

        assert!(!readiness.pty_read_ready);
        assert!(!readiness.pty_write_ready);
        assert!(!readiness.wake_ready);
    }

    #[test]
    fn actor_delivers_fd_reads_to_callback() {
        let (handle, mut peer, read_rx) = actor_with_socket_pair(false);

        peer.write_all(b"from-peer").expect("peer write");

        let read = read_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("actor read callback");
        assert_eq!(read, Bytes::from_static(b"from-peer"));
        handle.shutdown();
    }

    #[test]
    fn actor_records_app_response_after_user_input_write() {
        let (handle, mut peer, read_rx, debug_timings) =
            actor_with_socket_pair_and_poll_observer_and_timings(false, None);

        handle
            .try_write_user_input(Bytes::from_static(b"x"))
            .expect("write command accepted");
        let mut input = [0u8; 1];
        peer.read_exact(&mut input)
            .expect("peer receives user input");
        assert_eq!(&input, b"x");

        peer.write_all(b"echo").expect("peer writes app output");
        let read = read_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("actor read callback");
        assert_eq!(read, Bytes::from_static(b"echo"));

        let timing = debug_timings
            .lock()
            .expect("debug timings lock")
            .take_app_response_timing()
            .expect("app response timing");
        assert!(timing.duration < Duration::from_secs(1));
        handle.shutdown();
    }

    #[test]
    fn flush_pending_writes_uses_bounded_quantum() {
        let (actor_socket, mut peer) = UnixStream::pair().expect("socket pair");
        actor_socket
            .set_nonblocking(true)
            .expect("actor socket nonblocking");
        peer.set_read_timeout(Some(Duration::from_secs(1)))
            .expect("peer timeout");
        let (_control_tx, control_rx) = std_mpsc::channel();
        let mut runner = PtyIoActorRunner {
            pane_id: 1,
            file: std::fs::File::from(unsafe { OwnedFd::from_raw_fd(actor_socket.into_raw_fd()) }),
            user_writes: WriteQueue::new(true),
            control_rx,
            state: ActorState::Running,
            pending_writes: VecDeque::new(),
            pending_response_bytes: 0,
            current_write_offset: 0,
            write_blocked: false,
            wake_read_fd: fd::create_wake_pipe().expect("wake pipe").read_fd,
            controls: Arc::new(Mutex::new(SharedPtyControls::default())),
            debug_timings: test_debug_timings(),
            pending_user_input_written_at: None,
            on_read: Box::new(|_| PtyReadResult::empty()),
            on_reader_exit: None,
            poll_observer: None,
        };
        for _ in 0..=ACTOR_WRITE_CHUNK_BUDGET_PER_TURN {
            runner.pending_writes.push_back(PendingWrite {
                bytes: Bytes::from_static(b"x"),
                source: PendingWriteSource::UserInput,
            });
        }

        runner.flush_pending_writes_once();

        let mut buf = vec![0; ACTOR_WRITE_CHUNK_BUDGET_PER_TURN];
        peer.read_exact(&mut buf)
            .expect("peer receives write quantum");
        assert_eq!(buf, vec![b'x'; ACTOR_WRITE_CHUNK_BUDGET_PER_TURN]);
        assert_eq!(runner.pending_writes.len(), 1);
        assert_eq!(runner.current_write_offset, 0);
    }

    #[test]
    fn flush_pending_writes_drops_empty_chunks() {
        let (actor_socket, mut peer) = UnixStream::pair().expect("socket pair");
        actor_socket
            .set_nonblocking(true)
            .expect("actor socket nonblocking");
        peer.set_read_timeout(Some(Duration::from_secs(1)))
            .expect("peer timeout");
        let (_control_tx, control_rx) = std_mpsc::channel();
        let mut runner = PtyIoActorRunner {
            pane_id: 1,
            file: std::fs::File::from(unsafe { OwnedFd::from_raw_fd(actor_socket.into_raw_fd()) }),
            user_writes: WriteQueue::new(true),
            control_rx,
            state: ActorState::Running,
            pending_writes: VecDeque::new(),
            pending_response_bytes: 0,
            current_write_offset: 0,
            write_blocked: false,
            wake_read_fd: fd::create_wake_pipe().expect("wake pipe").read_fd,
            controls: Arc::new(Mutex::new(SharedPtyControls::default())),
            debug_timings: test_debug_timings(),
            pending_user_input_written_at: None,
            on_read: Box::new(|_| PtyReadResult::empty()),
            on_reader_exit: None,
            poll_observer: None,
        };
        runner.pending_writes.push_back(PendingWrite {
            bytes: Bytes::new(),
            source: PendingWriteSource::TerminalResponse,
        });
        runner.pending_writes.push_back(PendingWrite {
            bytes: Bytes::from_static(b"x"),
            source: PendingWriteSource::UserInput,
        });

        runner.flush_pending_writes_once();

        let mut buf = [0u8; 1];
        peer.read_exact(&mut buf)
            .expect("peer receives non-empty write after empty chunk");
        assert_eq!(&buf, b"x");
        assert!(runner.pending_writes.is_empty());
        assert_eq!(runner.current_write_offset, 0);
    }

    #[test]
    fn replies_to_a_program_that_never_reads_stay_bounded_and_input_survives() {
        let (actor_socket, mut peer) = UnixStream::pair().expect("socket pair");
        peer.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("peer timeout");
        actor_socket
            .set_nonblocking(true)
            .expect("actor socket nonblocking");
        let (read_tx, read_rx) = std_mpsc::channel();
        let reply = Bytes::from(vec![b'r'; 64 * 1024]);
        let handle = PtyIoActor::spawn(PtyIoActorConfig {
            pane_id: 1,
            master_fd: OwnedFd::from(actor_socket),
            initially_quiesced: false,
            debug_timings: test_debug_timings(),
            on_read: Box::new(move |_| {
                read_tx.send(()).expect("test is listening");
                PtyReadResult {
                    terminal_responses: vec![reply.clone(); 100],
                }
            }),
            on_reader_exit: None,
        })
        .expect("actor spawn");

        peer.write_all(b"queries").expect("write to actor");
        read_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("actor reads the queries");
        handle
            .try_write_user_input(Bytes::from_static(b"typed"))
            .expect("input is accepted");

        let mut received = Vec::new();
        let mut buf = vec![0; 64 * 1024];
        while !received.ends_with(b"typed") {
            let read = peer.read(&mut buf).expect("typed input arrives");
            received.extend_from_slice(&buf[..read]);
        }
        assert_eq!(received.len(), MAX_PENDING_RESPONSE_BYTES + b"typed".len());
        handle.shutdown();
    }

    #[test]
    fn begin_handoff_stops_reads_and_rejects_user_writes_until_rollback() {
        let (handle, mut peer, read_rx) = actor_with_socket_pair(false);

        handle
            .begin_handoff(Duration::from_secs(1))
            .expect("handoff quiesced");
        assert!(handle
            .try_write_user_input(Bytes::from_static(b"blocked"))
            .is_err());

        peer.write_all(b"held").expect("peer write during quiesce");
        assert!(
            read_rx.recv_timeout(Duration::from_millis(150)).is_err(),
            "actor must not read while quiesced"
        );

        handle.rollback_handoff().expect("rollback resumes actor");
        let read = read_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("actor reads held bytes after rollback");
        assert_eq!(read, Bytes::from_static(b"held"));

        handle
            .try_write_user_input(Bytes::from_static(b"after"))
            .expect("write accepted after rollback");
        let mut buf = [0u8; 5];
        peer.read_exact(&mut buf).expect("peer receives after");
        assert_eq!(&buf, b"after");
        handle.shutdown();
    }

    #[test]
    fn duplicate_for_handoff_requires_quiesced_actor() {
        let (handle, mut peer, read_rx) = actor_with_socket_pair(false);

        assert!(handle.duplicate_for_handoff().is_err());
        handle
            .begin_handoff(Duration::from_secs(1))
            .expect("handoff quiesced");
        let duplicate = handle
            .duplicate_for_handoff()
            .expect("handoff duplicate created");
        assert!(duplicate >= 0);
        unsafe {
            libc::close(duplicate);
        }
        handle.rollback_handoff().expect("rollback resumes actor");

        peer.write_all(b"still-live").expect("peer write");
        let read = read_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("actor still reads after duplicate closes");
        assert_eq!(read, Bytes::from_static(b"still-live"));
        handle.shutdown();
    }

    #[test]
    fn resize_and_nudge_keep_latest_request() {
        let (control_tx, _control_rx) = std_mpsc::channel();
        let controls = Arc::new(Mutex::new(SharedPtyControls::default()));
        let (wake, _wake_read_fd) = test_wake_pair();
        let handle = PtyIoActorHandle {
            user_writes: WriteQueue::new(true),
            control_tx,
            wake,
            controls: Arc::clone(&controls),
        };

        handle.resize(20, 80, 8, 16, vec![Bytes::from_static(b"old")]);
        handle.resize(40, 120, 9, 18, vec![Bytes::from_static(b"new")]);
        handle.nudge_child_redraw_after_handoff(41, 121, 10, 20);

        let controls = controls.lock().expect("controls lock");
        assert_eq!(
            controls.resize,
            Some(PtyResizeRequest {
                resize: PtyResize {
                    rows: 40,
                    cols: 120,
                    cell_width_px: 9,
                    cell_height_px: 18,
                },
                terminal_responses: vec![Bytes::from_static(b"new")],
            })
        );
        assert_eq!(
            controls.nudge,
            Some(PtyResize {
                rows: 41,
                cols: 121,
                cell_width_px: 10,
                cell_height_px: 20,
            })
        );
    }

    #[test]
    fn resize_writes_terminal_responses_after_applying_resize() {
        let (handle, mut peer, _read_rx) = actor_with_socket_pair(false);
        let response = Bytes::from_static(b"\x1B[48;40;100;720;900t");

        handle.resize(40, 100, 9, 18, vec![response.clone()]);

        let mut buf = vec![0; response.len()];
        peer.read_exact(&mut buf)
            .expect("peer receives resize response");
        assert_eq!(Bytes::from(buf), response);
        handle.shutdown();
    }

    /// A pair whose actor side is a real PTY in raw mode.
    fn raw_pty() -> (OwnedFd, std::fs::File) {
        let (mut master, mut slave) = (-1, -1);
        unsafe {
            assert_eq!(
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                ),
                0
            );
            let mut attributes = std::mem::zeroed();
            assert_eq!(libc::tcgetattr(slave, &mut attributes), 0);
            libc::cfmakeraw(&mut attributes);
            assert_eq!(libc::tcsetattr(slave, libc::TCSANOW, &attributes), 0);
            (
                OwnedFd::from_raw_fd(master),
                std::fs::File::from_raw_fd(slave),
            )
        }
    }

    #[test]
    fn a_program_that_starts_reading_late_gets_all_input_and_its_output_is_read_meanwhile() {
        const OUTPUT: usize = 1024 * 1024;
        let (master_fd, mut slave) = raw_pty();
        let (read_tx, read_rx) = std_mpsc::channel();
        let handle = PtyIoActor::spawn(PtyIoActorConfig {
            pane_id: 1,
            master_fd,
            initially_quiesced: false,
            debug_timings: test_debug_timings(),
            on_read: Box::new(move |bytes| {
                let _ = read_tx.send(bytes.len());
                PtyReadResult::empty()
            }),
            on_reader_exit: None,
        })
        .expect("actor spawn");

        // An unbracketed paste arrives key by key, a bracketed one at once.
        let keys: Vec<u8> = (0..2_500_000u32).map(|n| b'a' + (n % 26) as u8).collect();
        let paste = vec![b'P'; 5 * 1024 * 1024];
        for key in keys.chunks(1) {
            handle
                .try_write_user_input(Bytes::copy_from_slice(key))
                .expect("key accepted");
        }
        handle
            .try_write_user_input(Bytes::from(paste.clone()))
            .expect("paste accepted");

        // The program prints without reading its input.
        slave.write_all(&vec![b'o'; OUTPUT]).expect("output");
        let mut shown = 0;
        while shown < OUTPUT {
            shown += read_rx
                .recv_timeout(Duration::from_secs(10))
                .expect("output is read while input is blocked");
        }

        let mut received = vec![0; keys.len() + paste.len()];
        slave.read_exact(&mut received).expect("input");
        assert!(received[..keys.len()] == keys, "keys changed");
        assert!(received[keys.len()..] == paste, "paste changed");
        handle.shutdown();
    }

    #[test]
    fn dropping_the_last_handle_ends_an_idle_actor() {
        let (master_fd, _slave) = raw_pty();
        let (exit_tx, exit_rx) = std_mpsc::channel();
        let (poll_tx, poll_rx) = std_mpsc::channel();
        let handle = PtyIoActor::spawn_with_poll_observer(
            PtyIoActorConfig {
                pane_id: 1,
                master_fd,
                initially_quiesced: false,
                debug_timings: test_debug_timings(),
                on_read: Box::new(|_| PtyReadResult::empty()),
                on_reader_exit: Some(Box::new(move || {
                    let _ = exit_tx.send(());
                })),
            },
            poll_tx,
        )
        .expect("actor spawn");
        poll_rx.recv().expect("actor is idle");
        drop(handle);
        exit_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("actor exits");
    }

    #[test]
    fn an_idle_actor_does_not_wake_up() {
        let (poll_tx, poll_rx) = std_mpsc::channel();
        let (_handle, _peer, _read_rx) =
            actor_with_socket_pair_and_poll_observer(false, Some(poll_tx));
        poll_rx.recv().expect("actor is idle");
        assert!(poll_rx.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn handoff_waits_for_a_program_that_must_print_before_it_reads() {
        let (master_fd, mut slave) = raw_pty();
        let (read_tx, _read_rx) = std_mpsc::channel();
        let handle = PtyIoActor::spawn(PtyIoActorConfig {
            pane_id: 1,
            master_fd,
            initially_quiesced: false,
            debug_timings: test_debug_timings(),
            on_read: Box::new(move |bytes| {
                let _ = read_tx.send(bytes.len());
                PtyReadResult::empty()
            }),
            on_reader_exit: None,
        })
        .expect("actor spawn");
        let input = vec![b'i'; 512 * 1024];
        handle
            .try_write_user_input(Bytes::from(input.clone()))
            .expect("input accepted");
        let program = std::thread::spawn(move || {
            slave.write_all(&vec![b'o'; 512 * 1024]).expect("output");
            let mut received = vec![0; input.len()];
            slave.read_exact(&mut received).expect("input");
            assert!(received == input);
            slave
        });
        handle
            .begin_handoff(Duration::from_secs(10))
            .expect("handoff drains the input");
        drop(program.join().expect("program"));
        handle.shutdown();
    }

    /// A PTY with a program that never reads, and more replies than it can hold.
    fn actor_with_unread_replies() -> (PtyIoActorHandle, std::fs::File) {
        let (master_fd, mut slave) = raw_pty();
        let (read_tx, read_rx) = std_mpsc::channel();
        let handle = PtyIoActor::spawn(PtyIoActorConfig {
            pane_id: 1,
            master_fd,
            initially_quiesced: false,
            debug_timings: test_debug_timings(),
            on_read: Box::new(move |_| {
                let _ = read_tx.send(());
                PtyReadResult {
                    terminal_responses: vec![Bytes::from(vec![b'r'; 512 * 1024])],
                }
            }),
            on_reader_exit: None,
        })
        .expect("actor spawn");
        slave.write_all(b"query").expect("query");
        read_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("query is read");
        (handle, slave)
    }

    #[test]
    fn replies_nobody_reads_do_not_block_a_handoff() {
        let (handle, _slave) = actor_with_unread_replies();

        handle
            .begin_handoff(Duration::from_secs(10))
            .expect("replies are dropped");

        handle.shutdown();
    }

    #[test]
    fn stuck_panes_do_not_add_up_in_a_handoff() {
        let actors: Vec<_> = (0..4).map(|_| actor_with_unread_replies()).collect();
        let deadline = Instant::now() + 2 * HANDOFF_DRAIN_TIMEOUT;
        let starts: Vec<_> = actors
            .iter()
            .map(|(handle, _)| handle.start_handoff().expect("handoff starts"))
            .collect();

        for start in starts {
            start.wait(deadline).expect("replies are dropped");
        }

        for (handle, _slave) in actors {
            handle.shutdown();
        }
    }

    #[test]
    fn a_handoff_does_not_drop_unread_user_input() {
        let (handle, _slave) = actor_with_unread_replies();
        handle
            .try_write_user_input(Bytes::from_static(b"typed"))
            .expect("input accepted");

        let err = handle.begin_handoff(Duration::from_secs(10)).unwrap_err();

        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        handle.shutdown();
    }

    #[test]
    fn begin_handoff_drains_user_writes_already_in_command_queue() {
        let (actor_socket, mut peer) = UnixStream::pair().expect("socket pair");
        actor_socket
            .set_nonblocking(true)
            .expect("actor socket nonblocking");
        peer.set_read_timeout(Some(Duration::from_secs(1)))
            .expect("peer timeout");
        let (_control_tx, control_rx) = std_mpsc::channel();
        let user_writes = WriteQueue::new(true);
        user_writes
            .try_push(Bytes::from_static(b"queued-before-ack"))
            .expect("queued write");
        let mut runner = PtyIoActorRunner {
            pane_id: 1,
            file: std::fs::File::from(unsafe { OwnedFd::from_raw_fd(actor_socket.into_raw_fd()) }),
            user_writes,
            control_rx,
            state: ActorState::Running,
            pending_writes: VecDeque::new(),
            pending_response_bytes: 0,
            current_write_offset: 0,
            write_blocked: false,
            wake_read_fd: fd::create_wake_pipe().expect("wake pipe").read_fd,
            controls: Arc::new(Mutex::new(SharedPtyControls::default())),
            debug_timings: test_debug_timings(),
            pending_user_input_written_at: None,
            on_read: Box::new(|_| PtyReadResult::empty()),
            on_reader_exit: None,
            poll_observer: None,
        };

        runner.begin_handoff().expect("handoff drains queued write");

        let mut buf = [0u8; 17];
        peer.read_exact(&mut buf)
            .expect("queued write reaches peer before quiesce ack");
        assert_eq!(&buf, b"queued-before-ack");
        assert_eq!(runner.state, ActorState::Quiesced);
    }

    #[test]
    fn release_after_commit_prevents_further_io() {
        let (handle, mut peer, read_rx) = actor_with_socket_pair(false);

        handle.release_after_commit().expect("actor released");
        assert!(handle
            .try_write_user_input(Bytes::from_static(b"blocked"))
            .is_err());

        let _ = peer.write_all(b"ignored");
        assert!(read_rx.recv_timeout(Duration::from_millis(150)).is_err());
    }
}
