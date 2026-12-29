//! Per-client queue between the server loop and one client writer thread.
//!
//! Control messages are delivered in order. Render jobs are latest-only: a slow
//! client skips intermediate frames. Jobs stay unencoded until the writer thread
//! takes them, so every diff is based on the frame that was written before it.

use std::collections::VecDeque;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::kitty_graphics::HostGraphicsCache;
use crate::protocol::{
    self, FrameData, FrameDebugTiming, RenderEncoding, ServerMessage, MAX_FRAME_SIZE,
};
use crate::server::render_stream::ClientRenderState;

/// Senders owned by the server side of a client writer thread.
#[derive(Clone, Debug)]
pub(crate) struct ClientWriter {
    /// Reliable control messages such as shutdown, notifications, and clipboard writes.
    pub(crate) control: ControlSender,
    /// Latest-only render jobs.
    pub(crate) render: RenderSender,
}

#[derive(Clone, Debug)]
pub(crate) struct ControlSender(Arc<SendHalf>);

#[derive(Clone, Debug)]
pub(crate) struct RenderSender(Arc<SendHalf>);

/// The client writer thread is gone.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct OutboxDisconnected;

/// One frame for one client.
#[derive(Debug)]
pub(crate) struct RenderJob {
    pub(crate) frame: Arc<FrameData>,
    /// Kitty graphics protocol bytes to apply with the frame.
    pub(crate) graphics: Vec<u8>,
    /// Whether the client shows Kitty images once `graphics` is applied.
    pub(crate) images_shown: bool,
    /// Set when `graphics` assumes the client has received everything before it.
    pub(crate) graphics_base: Option<GraphicsBase>,
    pub(crate) target_size: (u16, u16),
    pub(crate) debug_timing: Option<FrameDebugTiming>,
}

/// Host graphics state from before a render job was encoded.
#[derive(Debug)]
pub(crate) struct GraphicsBase {
    pub(crate) cache: HostGraphicsCache,
    pub(crate) surface_reset_pending: bool,
}

#[derive(Debug)]
struct SendHalf {
    outbox: Arc<Outbox>,
}

#[derive(Debug, Default)]
struct Outbox {
    state: Mutex<OutboxState>,
    available: Condvar,
}

#[derive(Debug, Default)]
struct OutboxState {
    control: VecDeque<Vec<u8>>,
    render: Option<RenderJob>,
    reset_baseline: bool,
    senders_gone: bool,
    receiver_gone: bool,
    #[cfg(test)]
    control_gone: bool,
    #[cfg(test)]
    encoding: Option<RenderEncoding>,
    #[cfg(test)]
    terminal_seq: Option<u64>,
}

impl Outbox {
    fn lock(&self) -> MutexGuard<'_, OutboxState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Drop for SendHalf {
    fn drop(&mut self) {
        self.outbox.lock().senders_gone = true;
        self.outbox.available.notify_all();
    }
}

impl ClientWriter {
    pub(crate) fn channel(encoding: RenderEncoding) -> (Self, OutboxReceiver) {
        let outbox = Arc::new(Outbox::default());
        let send_half = Arc::new(SendHalf {
            outbox: outbox.clone(),
        });
        (
            Self {
                control: ControlSender(send_half.clone()),
                render: RenderSender(send_half),
            },
            OutboxReceiver {
                outbox,
                render_state: ClientRenderState::new(encoding),
            },
        )
    }
}

impl ControlSender {
    pub(crate) fn send(&self, message: Vec<u8>) -> Result<(), OutboxDisconnected> {
        let mut state = self.0.outbox.lock();
        #[cfg(test)]
        if state.control_gone {
            return Err(OutboxDisconnected);
        }
        if state.receiver_gone {
            return Err(OutboxDisconnected);
        }
        state.control.push_back(message);
        drop(state);
        self.0.outbox.available.notify_all();
        Ok(())
    }
}

impl RenderSender {
    /// Queues `job`, replacing a job the writer has not started.
    ///
    /// Call [`Self::revoke_unsent_graphics`] before computing `job.graphics`,
    /// otherwise a replaced job would lose its graphics commands.
    pub(crate) fn publish(&self, mut job: RenderJob) -> Result<(), OutboxDisconnected> {
        let mut state = self.0.outbox.lock();
        if state.receiver_gone {
            return Err(OutboxDisconnected);
        }
        if let Some(replaced) = state.render.take() {
            debug_assert!(replaced.graphics_base.is_none());
            job.debug_timing = job.debug_timing.or(replaced.debug_timing);
        }
        state.render = Some(job);
        drop(state);
        self.0.outbox.available.notify_all();
        Ok(())
    }

    /// Withdraws graphics commands the writer has not started, returning the
    /// host graphics state the next commands must be computed from.
    pub(crate) fn revoke_unsent_graphics(&self) -> Option<GraphicsBase> {
        let mut state = self.0.outbox.lock();
        let job = state.render.as_mut()?;
        let base = job.graphics_base.take()?;
        job.graphics.clear();
        Some(base)
    }

    /// Makes the next frame a full redraw even when nothing changed.
    pub(crate) fn reset_baseline(&self) {
        self.0.outbox.lock().reset_baseline = true;
    }

    #[cfg(test)]
    pub(crate) fn set_test_encoding(&self, encoding: RenderEncoding) {
        self.0.outbox.lock().encoding = Some(encoding);
    }

    #[cfg(test)]
    pub(crate) fn terminal_seq(&self) -> Option<u64> {
        self.0.outbox.lock().terminal_seq
    }
}

/// Receiving half, owned by the client writer thread.
pub(crate) struct OutboxReceiver {
    outbox: Arc<Outbox>,
    render_state: ClientRenderState,
}

impl Drop for OutboxReceiver {
    fn drop(&mut self) {
        let mut state = self.outbox.lock();
        state.receiver_gone = true;
        state.control.clear();
        state.render = None;
    }
}

impl OutboxReceiver {
    /// Blocks until there are bytes to write. Returns `None` once every sender
    /// is gone and the queue is empty.
    ///
    /// The caller must write the returned bytes before calling this again.
    pub(crate) fn recv(&mut self) -> Option<Vec<u8>> {
        let outbox = self.outbox.clone();
        let mut state = outbox.lock();
        loop {
            if let Some(message) = state.control.pop_front() {
                return Some(message);
            }
            if std::mem::take(&mut state.reset_baseline) {
                self.render_state.reset_baseline();
            }
            if let Some(job) = state.render.take() {
                drop(state);
                if let Some(bytes) = self.render_state.encode(job) {
                    return Some(bytes);
                }
                state = outbox.lock();
                continue;
            }
            if state.senders_gone {
                return None;
            }
            state = outbox
                .available
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

pub(crate) fn frame_server_message(msg: &ServerMessage) -> Result<Vec<u8>, protocol::FramingError> {
    frame_server_message_with_max(msg, MAX_FRAME_SIZE)
}

pub(crate) fn frame_server_message_with_max(
    msg: &ServerMessage,
    max_frame_size: usize,
) -> Result<Vec<u8>, protocol::FramingError> {
    let framed = protocol::encode_message(msg)?;
    let payload_len = framed.len().saturating_sub(4);
    if payload_len > max_frame_size {
        return Err(protocol::FramingError::Oversized {
            claimed: payload_len,
            max: max_frame_size,
        });
    }
    Ok(framed)
}

/// Receivers for server tests that read control messages and frames separately.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use crate::protocol::FrameUpdate;
    use std::time::{Duration, Instant};

    #[derive(Debug, PartialEq, Eq)]
    pub(crate) enum RecvError {
        Timeout,
        Disconnected,
    }

    /// Dropping this makes control sends fail like a closed client does.
    pub(crate) struct ControlReceiver(Arc<Outbox>);

    impl Drop for ControlReceiver {
        fn drop(&mut self) {
            self.0.lock().control_gone = true;
        }
    }

    pub(crate) struct RenderReceiver {
        outbox: Arc<Outbox>,
        client: Mutex<TestClient>,
    }

    #[derive(Default)]
    struct TestClient {
        encoder: Option<ClientRenderState>,
        frame: Option<(u64, FrameData)>,
    }

    pub(crate) fn split_channel() -> (ClientWriter, ControlReceiver, RenderReceiver) {
        let outbox = Arc::new(Outbox::default());
        let send_half = Arc::new(SendHalf {
            outbox: outbox.clone(),
        });
        (
            ClientWriter {
                control: ControlSender(send_half.clone()),
                render: RenderSender(send_half),
            },
            ControlReceiver(outbox.clone()),
            RenderReceiver {
                outbox,
                client: Mutex::default(),
            },
        )
    }

    fn recv_with<T>(
        outbox: &Outbox,
        timeout: Duration,
        mut take: impl FnMut(&mut OutboxState) -> Option<T>,
    ) -> Result<T, RecvError> {
        let deadline = Instant::now() + timeout;
        let mut state = outbox.lock();
        loop {
            if let Some(value) = take(&mut state) {
                return Ok(value);
            }
            if state.senders_gone {
                return Err(RecvError::Disconnected);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(RecvError::Timeout);
            }
            state = outbox.available.wait_timeout(state, remaining).unwrap().0;
        }
    }

    impl ControlReceiver {
        pub(crate) fn recv(&self) -> Result<Vec<u8>, RecvError> {
            self.recv_timeout(Duration::from_secs(5))
        }

        pub(crate) fn recv_timeout(&self, timeout: Duration) -> Result<Vec<u8>, RecvError> {
            recv_with(&self.0, timeout, |state| state.control.pop_front())
        }
    }

    impl RenderReceiver {
        pub(crate) fn try_recv(&self) -> Result<Vec<u8>, RecvError> {
            self.recv_timeout(Duration::ZERO)
        }

        pub(crate) fn recv(&self) -> Result<Vec<u8>, RecvError> {
            self.recv_timeout(Duration::from_secs(5))
        }

        /// Encodes and applies the next frame like a real writer and client do.
        /// Semantic updates come back as the full frame the client now shows.
        pub(crate) fn recv_timeout(&self, timeout: Duration) -> Result<Vec<u8>, RecvError> {
            let mut client = self.client.lock().unwrap();
            let TestClient { encoder, frame } = &mut *client;
            let encoding = self.outbox.lock().encoding;
            let encoder = encoder.get_or_insert_with(|| {
                ClientRenderState::new(encoding.unwrap_or(RenderEncoding::SemanticFrame))
            });
            let deadline = Instant::now() + timeout;
            loop {
                let (job, reset) = recv_with(
                    &self.outbox,
                    deadline.saturating_duration_since(Instant::now()),
                    |state| {
                        let job = state.render.take()?;
                        Some((job, std::mem::take(&mut state.reset_baseline)))
                    },
                )?;
                if reset {
                    encoder.reset_baseline();
                }
                let Some(bytes) = encoder.encode(job) else {
                    continue;
                };
                self.outbox.lock().terminal_seq = encoder.terminal_seq();
                let message: ServerMessage = protocol::read_message(
                    &mut bytes.as_slice(),
                    protocol::MAX_GRAPHICS_FRAME_SIZE,
                )
                .unwrap();
                let ServerMessage::Frame(update) = message else {
                    return Ok(bytes);
                };
                let next = update
                    .apply(frame.as_ref().map(|(seq, frame)| (*seq, frame)))
                    .expect("client should have the update's base frame");
                let mut full = FrameUpdate::new(update.seq, None, &next);
                full.graphics = update.graphics;
                full.images_shown = update.images_shown;
                full.debug_timing = update.debug_timing;
                *frame = Some((update.seq, next));
                return Ok(protocol::encode_message(&ServerMessage::Frame(full)).unwrap());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{CellData, MAX_GRAPHICS_FRAME_SIZE};

    fn frame(rows: &[&str]) -> Arc<FrameData> {
        let cells = rows
            .iter()
            .flat_map(|row| row.chars())
            .map(|ch| CellData::plain(&ch.to_string()))
            .collect();
        Arc::new(FrameData::from_cells(
            cells,
            rows[0].len() as u16,
            rows.len() as u16,
        ))
    }

    fn job(frame: &Arc<FrameData>) -> RenderJob {
        RenderJob {
            frame: frame.clone(),
            graphics: Vec::new(),
            images_shown: false,
            graphics_base: None,
            target_size: (frame.width, frame.height),
            debug_timing: None,
        }
    }

    fn decode(bytes: Vec<u8>) -> ServerMessage {
        protocol::read_message(&mut bytes.as_slice(), MAX_GRAPHICS_FRAME_SIZE).unwrap()
    }

    #[test]
    fn unchanged_frames_are_not_sent() {
        let (writer, mut receiver) = ClientWriter::channel(RenderEncoding::SemanticFrame);
        writer.render.publish(job(&frame(&["a"]))).unwrap();
        assert!(matches!(
            decode(receiver.recv().unwrap()),
            ServerMessage::Frame(_)
        ));
        writer.render.publish(job(&frame(&["a"]))).unwrap();
        drop(writer);
        assert_eq!(receiver.recv(), None);
    }

    #[test]
    fn control_messages_are_sent_in_order_before_frames() {
        let (writer, mut receiver) = ClientWriter::channel(RenderEncoding::SemanticFrame);
        writer.render.publish(job(&frame(&["a"]))).unwrap();
        writer.control.send(vec![1]).unwrap();
        writer.control.send(vec![2]).unwrap();
        drop(writer);
        assert_eq!(receiver.recv(), Some(vec![1]));
        assert_eq!(receiver.recv(), Some(vec![2]));
        assert!(receiver.recv().is_some());
        assert_eq!(receiver.recv(), None);
    }

    #[test]
    fn senders_notice_a_finished_writer() {
        let (writer, receiver) = ClientWriter::channel(RenderEncoding::SemanticFrame);
        drop(receiver);
        assert_eq!(writer.control.send(vec![1]), Err(OutboxDisconnected));
        assert_eq!(
            writer.render.publish(job(&frame(&["a"]))),
            Err(OutboxDisconnected)
        );
    }

    #[test]
    fn frame_is_fitted_to_the_client_size() {
        let (writer, mut receiver) = ClientWriter::channel(RenderEncoding::SemanticFrame);
        let mut job = job(&frame(&["ab", "cd"]));
        job.target_size = (1, 1);
        writer.render.publish(job).unwrap();
        let ServerMessage::Frame(update) = decode(receiver.recv().unwrap()) else {
            panic!("expected frame");
        };
        let fitted = update.apply(None).unwrap();
        assert_eq!((fitted.width, fitted.height), (1, 1));
        assert_eq!(fitted.cell(0, 0).symbol, "a");
    }

    #[test]
    fn stalled_ansi_client_ends_up_with_the_newest_screen() {
        let (writer, mut receiver) = ClientWriter::channel(RenderEncoding::TerminalAnsi);
        let mut terminal = crate::ghostty::Terminal::new(4, 2, 0).unwrap();
        let mut show = |bytes: Vec<u8>| {
            let ServerMessage::Terminal(frame) = decode(bytes) else {
                panic!("expected terminal frame");
            };
            terminal.write(&frame.bytes);
        };

        writer
            .render
            .publish(job(&frame(&["aaaa", "bbbb"])))
            .unwrap();
        show(receiver.recv().unwrap());
        // The reader is stalled here: the first change is never written.
        writer
            .render
            .publish(job(&frame(&["aXaa", "bbbb"])))
            .unwrap();
        writer
            .render
            .publish(job(&frame(&["aXaa", "bbYb"])))
            .unwrap();
        show(receiver.recv().unwrap());

        assert_eq!(
            terminal.read_text_viewport((0, 0), (3, 1), false).unwrap(),
            "aXaa\nbbYb"
        );
    }

    #[test]
    fn unsent_graphics_are_withdrawn_with_their_base_state() {
        let (writer, mut receiver) = ClientWriter::channel(RenderEncoding::SemanticFrame);
        let screen = frame(&["a"]);
        let mut first = job(&screen);
        first.graphics = b"upload".to_vec();
        first.graphics_base = Some(GraphicsBase {
            cache: HostGraphicsCache::default(),
            surface_reset_pending: true,
        });
        writer.render.publish(first).unwrap();

        let base = writer.render.revoke_unsent_graphics().unwrap();
        assert!(base.surface_reset_pending);
        let mut second = job(&screen);
        second.graphics = b"upload and place".to_vec();
        second.graphics_base = Some(base);
        writer.render.publish(second).unwrap();

        let ServerMessage::Frame(update) = decode(receiver.recv().unwrap()) else {
            panic!("expected frame");
        };
        assert_eq!(update.graphics, b"upload and place");
        assert!(writer.render.revoke_unsent_graphics().is_none());
    }

    #[test]
    fn graphics_are_sent_even_when_the_text_is_unchanged() {
        for encoding in [RenderEncoding::SemanticFrame, RenderEncoding::TerminalAnsi] {
            let (writer, mut receiver) = ClientWriter::channel(encoding);
            let screen = frame(&["a"]);
            writer.render.publish(job(&screen)).unwrap();
            receiver.recv().unwrap();
            let mut graphics = job(&screen);
            graphics.graphics = b"graphics".to_vec();
            writer.render.publish(graphics).unwrap();
            let sent = match decode(receiver.recv().unwrap()) {
                ServerMessage::Frame(update) => update.graphics,
                ServerMessage::Terminal(frame) => frame.bytes,
                other => panic!("expected frame, got {other:?}"),
            };
            assert!(sent.windows(8).any(|window| window == b"graphics"));
        }
    }
}
