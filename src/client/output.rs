//! The client's only writer to the host terminal once it is set up.
//!
//! A slow terminal must not delay input, so everything the terminal shows is
//! queued here and written by one thread. A semantic frame that was not drawn
//! yet is replaced by the next one; everything else is written in order.

use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use super::color_depth::ColorDepth;
use super::debug_overlay::{ClientDebugOverlay, ClientFrameKind, ClientFrameMetrics};
use super::{
    contains_kitty_graphics_bytes, record_received_kitty_graphics,
    write_encoded_frame_with_graphics,
};
use crate::protocol::render_ansi::BlitEncoder;
use crate::protocol::{FrameData, FrameDebugTiming, TerminalFrame};

/// Unwritten bytes at which [`ClientOutput`] stops taking more. Reaching it
/// pauses reading from the server, which then skips frames by itself.
const MAX_QUEUED_BYTES: usize = 256 * 1024;
/// How long leaving the client may wait for a terminal that stopped reading.
const FINISH_TIMEOUT: Duration = Duration::from_millis(500);

/// A semantic frame and what has to be drawn with it.
pub(super) struct SemanticFrame {
    pub(super) frame: Arc<FrameData>,
    pub(super) graphics: Vec<u8>,
    /// Whether images are visible once `graphics` is applied.
    pub(super) images_shown: bool,
    pub(super) changed_cells: usize,
    pub(super) debug_timing: Option<FrameDebugTiming>,
}

enum Item {
    Control(Vec<u8>),
    Graphics(Vec<u8>),
    Terminal(TerminalFrame),
}

impl Item {
    fn len(&self) -> usize {
        match self {
            Self::Control(bytes) | Self::Graphics(bytes) => bytes.len(),
            Self::Terminal(frame) => frame.bytes.len(),
        }
    }
}

enum Work {
    Item(Item),
    Frame { frame: SemanticFrame, redraw: bool },
}

#[derive(Default)]
struct Queue {
    items: VecDeque<Item>,
    /// Drawn after `items`.
    frame: Option<SemanticFrame>,
    redraw: bool,
    queued_bytes: usize,
    closed: bool,
    finished: bool,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    /// Signalled when the writer has something to do.
    work: Condvar,
    /// Signalled when the writer took something or finished.
    progress: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn next(&self) -> Option<Work> {
        let mut queue = self.lock();
        loop {
            if let Some(item) = queue.items.pop_front() {
                queue.queued_bytes -= item.len();
                self.progress.notify_all();
                return Some(Work::Item(item));
            }
            if queue.closed {
                return None;
            }
            if let Some(frame) = queue.frame.take() {
                queue.queued_bytes -= frame.graphics.len();
                self.progress.notify_all();
                let redraw = std::mem::take(&mut queue.redraw);
                return Some(Work::Frame { frame, redraw });
            }
            queue = self
                .work
                .wait(queue)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }
}

/// Queues output for the host terminal.
#[derive(Clone, Default)]
pub(super) struct ClientOutput {
    shared: Arc<Shared>,
}

impl ClientOutput {
    /// Queues escape sequences that draw nothing, such as mode changes.
    pub(super) fn control(&self, bytes: Vec<u8>) {
        self.push(Item::Control(bytes));
    }

    pub(super) fn graphics(&self, bytes: Vec<u8>) {
        let mut queue = self.wait_for_space();
        // Graphics that arrive after a frame must not be drawn before it.
        if let Some(frame) = &mut queue.frame {
            frame.graphics.extend_from_slice(&bytes);
            queue.queued_bytes += bytes.len();
            return;
        }
        drop(queue);
        self.push(Item::Graphics(bytes));
    }

    pub(super) fn terminal_frame(&self, frame: TerminalFrame) {
        self.push(Item::Terminal(frame));
    }

    pub(super) fn semantic_frame(&self, mut frame: SemanticFrame) {
        let mut queue = self.wait_for_space();
        queue.queued_bytes += frame.graphics.len();
        if let Some(replaced) = queue.frame.take() {
            let mut graphics = replaced.graphics;
            graphics.append(&mut frame.graphics);
            frame.graphics = graphics;
            frame.changed_cells += replaced.changed_cells;
        }
        queue.frame = Some(frame);
        self.shared.work.notify_one();
    }

    /// Makes the next semantic frame redraw every cell.
    pub(super) fn request_full_redraw(&self) {
        self.shared.lock().redraw = true;
    }

    fn push(&self, item: Item) {
        let mut queue = self.wait_for_space();
        queue.queued_bytes += item.len();
        queue.items.push_back(item);
        self.shared.work.notify_one();
    }

    fn wait_for_space(&self) -> MutexGuard<'_, Queue> {
        self.shared
            .progress
            .wait_while(self.shared.lock(), |queue| {
                queue.queued_bytes >= MAX_QUEUED_BYTES && !queue.closed
            })
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Writes what is queued, except frames, and stops the writer.
    pub(super) fn finish(&self) {
        self.shared.lock().closed = true;
        self.shared.work.notify_one();
        self.shared.progress.notify_all();
        let _ =
            self.shared
                .progress
                .wait_timeout_while(self.shared.lock(), FINISH_TIMEOUT, |queue| !queue.finished);
    }
}

/// Draws queued output on `writer` until [`ClientOutput::finish`].
pub(super) struct TerminalWriter<W> {
    pub(super) output: ClientOutput,
    pub(super) writer: W,
    pub(super) kitty_graphics_enabled: bool,
    pub(super) color_depth: ColorDepth,
    pub(super) debug_overlay: Arc<Mutex<ClientDebugOverlay>>,
}

/// Lets `finish` return even if drawing panics.
struct Finished(ClientOutput);

impl Drop for Finished {
    fn drop(&mut self) {
        let mut queue = self.0.shared.lock();
        queue.finished = true;
        queue.closed = true;
        drop(queue);
        self.0.shared.progress.notify_all();
    }
}

impl<W: io::Write> TerminalWriter<W> {
    pub(super) fn run(mut self) {
        let _finished = Finished(self.output.clone());
        let mut encoder = BlitEncoder::new();
        let mut images_shown = false;
        while let Some(work) = self.output.shared.next() {
            match work {
                Work::Item(Item::Control(bytes)) => {
                    let _ = self.writer.write_all(&bytes);
                }
                Work::Item(Item::Graphics(bytes)) => {
                    if self.kitty_graphics_enabled {
                        let _ = write_encoded_frame_with_graphics(&mut self.writer, b"", &bytes);
                        images_shown = true;
                    }
                }
                Work::Item(Item::Terminal(frame)) => self.draw_terminal_frame(frame),
                Work::Frame { frame, redraw } => {
                    if redraw {
                        encoder = BlitEncoder::new();
                    }
                    self.draw_semantic_frame(frame, &mut encoder, &mut images_shown);
                }
            }
            let _ = self.writer.flush();
        }
    }

    fn draw_semantic_frame(
        &mut self,
        frame: SemanticFrame,
        encoder: &mut BlitEncoder,
        images_shown: &mut bool,
    ) {
        let overlay_enabled = self.debug_overlay().enabled();
        let encode_started = Instant::now();
        let mut encoded = encoder.encode(
            frame.frame,
            !(*images_shown || frame.images_shown || overlay_enabled),
        );
        encoded.bytes = self.color_depth.adapt(encoded.bytes);
        let encode_duration = encode_started.elapsed();
        *images_shown = frame.images_shown;
        let graphics = if self.kitty_graphics_enabled {
            frame.graphics.as_slice()
        } else {
            &[]
        };
        let write_started = Instant::now();
        let _ = write_encoded_frame_with_graphics(&mut self.writer, &encoded.bytes, graphics);
        let _ = self.writer.flush();
        self.finish_frame(ClientFrameMetrics {
            kind: ClientFrameKind::Semantic,
            frame_bytes: frame.changed_cells,
            encoded_bytes: encoded.bytes.len(),
            full: encoded.full,
            encode_duration: Some(encode_duration),
            write_duration: write_started.elapsed(),
            server_timing: frame.debug_timing,
            now: Instant::now(),
        });
    }

    fn draw_terminal_frame(&mut self, mut frame: TerminalFrame) {
        if self.kitty_graphics_enabled && contains_kitty_graphics_bytes(&frame.bytes) {
            record_received_kitty_graphics(&frame.bytes);
        }
        frame.bytes = self.color_depth.adapt(frame.bytes);
        let write_started = Instant::now();
        let _ = self.writer.write_all(&frame.bytes);
        let _ = self.writer.flush();
        self.finish_frame(ClientFrameMetrics {
            kind: ClientFrameKind::TerminalAnsi { seq: frame.seq },
            frame_bytes: usize::from(frame.width) * usize::from(frame.height),
            encoded_bytes: frame.bytes.len(),
            full: frame.full,
            encode_duration: None,
            write_duration: write_started.elapsed(),
            server_timing: frame.debug_timing,
            now: Instant::now(),
        });
    }

    fn finish_frame(&mut self, metrics: ClientFrameMetrics) {
        let mut overlay_bytes = Vec::new();
        {
            let mut overlay = self.debug_overlay();
            overlay.record_frame(metrics);
            let _ = overlay.write(&mut overlay_bytes);
        }
        let _ = self.writer.write_all(&overlay_bytes);
    }

    fn debug_overlay(&self) -> MutexGuard<'_, ClientDebugOverlay> {
        self.debug_overlay
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{CellData, RenderEncoding};
    use std::sync::mpsc;

    /// A terminal that reads one write at a time, when told to.
    struct SlowTerminal {
        started: mpsc::Sender<()>,
        allowed: mpsc::Receiver<()>,
        shown: Arc<Mutex<Vec<u8>>>,
    }

    impl io::Write for SlowTerminal {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let _ = self.started.send(());
            let _ = self.allowed.recv();
            self.shown.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Harness {
        output: ClientOutput,
        started: mpsc::Receiver<()>,
        allow: mpsc::Sender<()>,
        shown: Arc<Mutex<Vec<u8>>>,
        writer: std::thread::JoinHandle<()>,
    }

    impl Harness {
        fn new() -> Self {
            let (started_tx, started) = mpsc::channel();
            let (allow, allowed) = mpsc::channel();
            let shown = Arc::new(Mutex::new(Vec::new()));
            let output = ClientOutput::default();
            let terminal = TerminalWriter {
                output: output.clone(),
                writer: SlowTerminal {
                    started: started_tx,
                    allowed,
                    shown: shown.clone(),
                },
                kitty_graphics_enabled: true,
                color_depth: ColorDepth::TrueColor,
                debug_overlay: Arc::new(Mutex::new(ClientDebugOverlay::from_env(
                    RenderEncoding::SemanticFrame,
                ))),
            };
            let writer = std::thread::spawn(move || terminal.run());
            Self {
                output,
                started,
                allow,
                shown,
                writer,
            }
        }

        /// Lets the terminal read everything and returns what it was sent.
        fn finish(self) -> String {
            drop(self.allow);
            self.output.finish();
            self.writer.join().unwrap();
            let shown = self.shown.lock().unwrap().clone();
            String::from_utf8(shown).unwrap()
        }
    }

    fn frame(text: &str, graphics: &str) -> SemanticFrame {
        let cells = text
            .chars()
            .map(|character| CellData::plain(&character.to_string()))
            .collect::<Vec<_>>();
        let width = cells.len() as u16;
        SemanticFrame {
            frame: Arc::new(FrameData::from_cells(cells, width, 1)),
            graphics: graphics.as_bytes().to_vec(),
            images_shown: false,
            changed_cells: usize::from(width),
            debug_timing: None,
        }
    }

    #[test]
    fn a_stalled_terminal_gets_only_the_newest_frame_but_all_graphics_and_controls() {
        let harness = Harness::new();
        harness.output.control(b"first ".to_vec());
        harness.started.recv().unwrap();

        // Queued while the terminal is not reading, without waiting for it.
        for step in 0..50 {
            let letter = char::from(b'A' + step % 26);
            harness
                .output
                .semantic_frame(frame(&letter.to_string().repeat(6), &format!("<{step}>")));
            harness.output.control(format!("({step})").into_bytes());
        }
        harness.output.graphics(b"<last>".to_vec());
        while harness.output.shared.lock().frame.is_some() {
            harness.allow.send(()).unwrap();
            harness.started.recv().unwrap();
        }

        let shown = harness.finish();
        let controls: String = (0..50).map(|step| format!("({step})")).collect();
        let graphics: String = (0..50).map(|step| format!("<{step}>")).collect();
        assert!(shown.starts_with(&format!("first {controls}")), "{shown:?}");
        assert!(shown.contains(&format!("{graphics}<last>")), "{shown:?}");
        assert!(shown.contains("XXXXXX"), "{shown:?}");
        assert_eq!(shown.matches("\x1b[?2026h").count(), 1, "{shown:?}");
    }

    #[test]
    fn graphics_without_a_frame_leave_the_cursor_alone() {
        let harness = Harness::new();
        harness.output.graphics(b"\x1b[5;5H<image>".to_vec());
        assert_eq!(harness.finish(), "\x1b7\x1b[5;5H<image>\x1b8");
    }

    #[test]
    fn a_full_queue_makes_the_producer_wait_without_losing_anything() {
        let harness = Harness::new();
        let output = harness.output.clone();
        let (done_tx, done) = mpsc::channel();
        std::thread::spawn(move || {
            for step in 0..4u8 {
                output.control(vec![b'0' + step; MAX_QUEUED_BYTES]);
            }
            done_tx.send(()).unwrap();
        });
        harness.started.recv().unwrap();
        // The writer holds one and the queue holds one.
        while harness.output.shared.lock().queued_bytes < MAX_QUEUED_BYTES {
            std::thread::yield_now();
        }
        assert!(done.try_recv().is_err());
        for _ in 0..4 {
            harness.allow.send(()).unwrap();
        }
        done.recv().unwrap();
        let shown = harness.finish();
        for step in 0..4 {
            assert_eq!(shown.matches(&step.to_string()).count(), MAX_QUEUED_BYTES);
        }
    }

    #[test]
    fn finishing_does_not_wait_forever_for_a_terminal_that_stopped_reading() {
        let harness = Harness::new();
        harness.output.control(b"stuck".to_vec());
        harness.started.recv().unwrap();
        let started = Instant::now();
        harness.output.finish();
        assert!(started.elapsed() < FINISH_TIMEOUT * 4);
        // Nothing blocks on a closed queue.
        for _ in 0..4 {
            harness.output.control(vec![b'x'; MAX_QUEUED_BYTES]);
        }
        harness.finish();
    }

    #[test]
    fn a_requested_redraw_applies_to_the_next_frame() {
        let harness = Harness::new();
        for _ in 0..64 {
            harness.allow.send(()).unwrap();
        }
        harness.output.semantic_frame(frame("same", ""));
        harness.started.recv().unwrap();
        harness.output.request_full_redraw();
        harness.output.semantic_frame(frame("same", ""));
        while harness.output.shared.lock().frame.is_some() {
            std::thread::yield_now();
        }
        let shown = harness.finish();
        assert_eq!(shown.matches("same").count(), 2, "{shown:?}");
    }
}
