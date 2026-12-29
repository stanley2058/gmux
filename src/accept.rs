//! Socket accept loop shared by the JSON API and client protocol listeners.

use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tracing::{debug, info, warn};

const INITIAL_ERROR_BACKOFF: Duration = Duration::from_millis(10);
const MAX_ERROR_BACKOFF: Duration = Duration::from_secs(1);

/// Accepts connections on a dedicated thread until dropped.
///
/// No accept error ends the loop. Running out of descriptors or memory passes,
/// and a loop that stopped would leave a socket nobody can connect to again
/// while the server keeps running.
#[derive(Debug)]
pub(crate) struct AcceptLoop {
    running: Arc<AtomicBool>,
    /// Closing this end wakes the thread out of `poll`.
    _wake: UnixStream,
}

impl AcceptLoop {
    pub(crate) fn spawn(
        name: &'static str,
        listener: UnixListener,
        handle: impl FnMut(UnixStream) + Send + 'static,
    ) -> io::Result<Self> {
        listener.set_nonblocking(true)?;
        let (wake, wake_rx) = UnixStream::pair()?;
        let running = Arc::new(AtomicBool::new(true));
        let thread_running = running.clone();
        std::thread::Builder::new()
            .name(format!("gmux-{name}-accept"))
            .spawn(move || {
                run_accept_loop(
                    name,
                    &thread_running,
                    || listener.accept().map(|(stream, _)| stream),
                    |wait| match wait {
                        Wait::Readable => {
                            poll_readable(&[listener.as_raw_fd(), wake_rx.as_raw_fd()], None)
                        }
                        Wait::Backoff(delay) => poll_readable(&[wake_rx.as_raw_fd()], Some(delay)),
                    },
                    handle,
                );
                debug!(listener = name, "accept thread exiting");
            })?;
        Ok(Self {
            running,
            _wake: wake,
        })
    }
}

impl Drop for AcceptLoop {
    fn drop(&mut self) {
        self.running.store(false, Ordering::Release);
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Wait {
    Readable,
    Backoff(Duration),
}

fn run_accept_loop(
    name: &'static str,
    running: &AtomicBool,
    mut accept: impl FnMut() -> io::Result<UnixStream>,
    mut wait: impl FnMut(Wait),
    mut handle: impl FnMut(UnixStream),
) {
    let mut consecutive_errors = 0u32;
    while running.load(Ordering::Acquire) {
        match accept() {
            Ok(stream) => {
                if consecutive_errors > 0 {
                    info!(
                        listener = name,
                        consecutive_errors, "listener accept recovered"
                    );
                    consecutive_errors = 0;
                }
                // Some platforms let accepted sockets inherit nonblocking mode.
                match stream.set_nonblocking(false) {
                    Ok(()) => handle(stream),
                    Err(err) => warn!(listener = name, err = %err, "rejected connection"),
                }
            }
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => wait(Wait::Readable),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => {
                if consecutive_errors == 0 {
                    warn!(listener = name, err = %err, "listener accept failed; retrying");
                }
                wait(Wait::Backoff(error_backoff(consecutive_errors)));
                consecutive_errors = consecutive_errors.saturating_add(1);
            }
        }
    }
}

fn error_backoff(previous_errors: u32) -> Duration {
    INITIAL_ERROR_BACKOFF
        .saturating_mul(1 << previous_errors.min(16))
        .min(MAX_ERROR_BACKOFF)
}

fn poll_readable(fds: &[RawFd], timeout: Option<Duration>) {
    let mut poll_fds = fds
        .iter()
        .map(|&fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        })
        .collect::<Vec<_>>();
    let timeout_ms = timeout.map_or(-1, |timeout| {
        timeout.as_millis().min(i32::MAX as u128) as libc::c_int
    });
    // SAFETY: `poll_fds` is a valid array of its own length.
    let result = unsafe {
        libc::poll(
            poll_fds.as_mut_ptr(),
            poll_fds.len() as libc::nfds_t,
            timeout_ms,
        )
    };
    if result < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
        // Keeps a persistent poll failure from turning into a busy loop.
        std::thread::sleep(INITIAL_ERROR_BACKOFF);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::io::Read;
    use std::path::PathBuf;

    fn temp_socket(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        PathBuf::from(format!("/tmp/ga-{name}-{}-{nanos}", std::process::id()))
    }

    #[test]
    fn keeps_serving_after_resource_errors() {
        let running = AtomicBool::new(true);
        let mut results = VecDeque::from([
            Ok(UnixStream::pair().unwrap().0),
            Err(io::Error::from_raw_os_error(libc::EMFILE)),
            Err(io::Error::from_raw_os_error(libc::ENFILE)),
            Err(io::Error::from_raw_os_error(libc::ENOMEM)),
            Err(io::Error::from_raw_os_error(libc::EINTR)),
            Err(io::Error::from_raw_os_error(libc::ECONNABORTED)),
            Ok(UnixStream::pair().unwrap().0),
            Err(io::Error::from_raw_os_error(libc::EMFILE)),
        ]);
        let mut waits = Vec::new();
        let mut handled = 0;

        run_accept_loop(
            "test",
            &running,
            || {
                let result = results.pop_front().unwrap();
                running.store(!results.is_empty(), Ordering::Release);
                result
            },
            |wait| waits.push(wait),
            |_| handled += 1,
        );

        assert_eq!(handled, 2);
        let backoff = |ms| Wait::Backoff(Duration::from_millis(ms));
        assert_eq!(
            waits,
            [
                backoff(10),
                backoff(20),
                backoff(40),
                backoff(80),
                backoff(10)
            ]
        );
    }

    #[test]
    fn error_backoff_is_capped() {
        assert_eq!(error_backoff(u32::MAX), MAX_ERROR_BACKOFF);
    }

    #[test]
    fn serves_connections_until_dropped() {
        let path = temp_socket("serve");
        let listener = UnixListener::bind(&path).unwrap();
        let (accepted_tx, accepted_rx) = std::sync::mpsc::channel();
        let accept_loop = AcceptLoop::spawn("test", listener, move |stream| {
            let _ = accepted_tx.send(stream);
        })
        .unwrap();

        for _ in 0..3 {
            let mut client = UnixStream::connect(&path).unwrap();
            let accepted = accepted_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            drop(accepted);
            assert_eq!(client.read(&mut [0u8; 1]).unwrap(), 0);
        }

        drop(accept_loop);
        // The handler, and with it the sender, is dropped when the thread exits.
        assert_eq!(
            accepted_rx
                .recv_timeout(Duration::from_secs(5))
                .unwrap_err(),
            std::sync::mpsc::RecvTimeoutError::Disconnected
        );
        let _ = std::fs::remove_file(&path);
    }
}
