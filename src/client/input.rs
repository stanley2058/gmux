//! Stdin input reading for the thin client.
//!
//! Reads stdin bytes and forwards framed input to the main event loop.
//! Unlike the monolithic gmux, the thin client does NOT parse input into
//! key/mouse/paste events. It keeps enough byte-framing state to avoid splitting
//! terminal control strings, then sends bytes to the server as `ClientMessage::Input`.
//! The server handles semantic parsing.
//!
//! This is simpler and more reliable because:
//! - The server has the same input parsing code
//! - We avoid duplicating parsing logic in the client
//! - Host terminal control replies can be buffered or discarded before they leak

use std::io::{self, Read};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;

#[cfg(unix)]
use std::os::fd::AsRawFd;
use tokio::sync::mpsc;

use super::ClientLoopEvent;

// ---------------------------------------------------------------------------
// Stdin reader thread
// ---------------------------------------------------------------------------

/// Reads raw bytes from stdin and sends them to the main event loop.
///
/// This runs on a dedicated thread because stdin reading is blocking.
/// The main loop receives the raw bytes and forwards them as
/// `ClientMessage::Input` to the server.
pub fn stdin_reader_loop(event_tx: mpsc::Sender<ClientLoopEvent>, should_quit: &Arc<AtomicBool>) {
    let stdin = io::stdin();
    let mut reader = stdin.lock();
    let mut scratch = [0u8; 4096];
    let mut framer = crate::raw_input::RawInputByteFramer::for_host_input();

    while !should_quit.load(Ordering::Acquire) {
        match reader.read(&mut scratch) {
            Ok(0) => break,
            Ok(n) => {
                for data in join_plain_text(framer.push(&scratch[..n])) {
                    if event_tx
                        .blocking_send(ClientLoopEvent::StdinInput {
                            data,
                            received_at: Instant::now(),
                        })
                        .is_err()
                    {
                        return;
                    }
                }

                if stdin_read_ready(&reader, 10) == Some(false) {
                    for data in framer.flush_timeout() {
                        if event_tx
                            .blocking_send(ClientLoopEvent::StdinInput {
                                data,
                                received_at: Instant::now(),
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                }
            }
            Err(err) => {
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break;
            }
        }
    }
}

/// Joins neighbouring text chunks, so an unbracketed paste does not become one
/// message per character. Keys and control sequences stay separate because the
/// main loop looks for some of them.
fn join_plain_text(chunks: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let is_text = |chunk: &[u8]| {
        chunk
            .iter()
            .all(|byte| matches!(byte, b'\t' | b'\r' | b'\n' | 0x20..=0x7e | 0x80..))
    };
    let mut joined: Vec<Vec<u8>> = Vec::new();
    let mut last_is_text = false;
    for chunk in chunks {
        let text = is_text(&chunk);
        match joined.last_mut() {
            Some(last) if text && last_is_text => last.extend_from_slice(&chunk),
            _ => joined.push(chunk),
        }
        last_is_text = text;
    }
    joined
}

#[cfg(unix)]
fn stdin_read_ready<R: AsRawFd>(reader: &R, timeout_ms: i32) -> Option<bool> {
    poll_read_ready(reader.as_raw_fd(), timeout_ms)
}

#[cfg(not(unix))]
fn stdin_read_ready<R>(_reader: &R, _timeout_ms: i32) -> Option<bool> {
    None
}

#[cfg(unix)]
fn poll_read_ready(fd: i32, timeout_ms: i32) -> Option<bool> {
    #[repr(C)]
    struct PollFd {
        fd: i32,
        events: i16,
        revents: i16,
    }

    unsafe extern "C" {
        fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    }

    const POLLIN: i16 = 0x0001;

    let mut pfd = PollFd {
        fd,
        events: POLLIN,
        revents: 0,
    };

    let result = unsafe { poll(&mut pfd as *mut PollFd, 1, timeout_ms) };
    if result < 0 {
        None
    } else {
        Some(result > 0)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    // The stdin reader thread is hard to unit test since it reads from actual stdin.
    // Integration tests will verify the full client→server input flow.
    // Here we test the event type construction.

    use super::*;

    #[test]
    fn only_neighbouring_text_is_joined() {
        let mut framer = crate::raw_input::RawInputByteFramer::default();
        let chunks = framer.push("añ\r\x16bc\x1b[A\x1b[Ad\x02e\x1b[200~x\x1b[201~".as_bytes());
        let joined = join_plain_text(chunks);
        let joined: Vec<_> = joined
            .iter()
            .map(|chunk| chunk.escape_ascii().to_string())
            .collect();
        assert_eq!(
            joined,
            [
                "a\\xc3\\xb1\\r",
                "\\x16",
                "bc",
                "\\x1b[A",
                "\\x1b[A",
                "d",
                "\\x02",
                "e",
                "\\x1b[200~x\\x1b[201~",
            ]
        );
    }

    #[test]
    fn stdin_input_event_carries_raw_bytes() {
        let data = vec![0x1b, b'[', b'A']; // Up arrow escape sequence
        let event = ClientLoopEvent::StdinInput {
            data: data.clone(),
            received_at: Instant::now(),
        };
        match event {
            ClientLoopEvent::StdinInput { data: d, .. } => assert_eq!(d, data),
            _ => panic!("expected StdinInput event"),
        }
    }
}
