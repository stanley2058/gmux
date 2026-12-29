use std::io;
use std::os::unix::net::{UnixListener, UnixStream};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::accept::AcceptLoop;
use crate::server::client_transport::{self, ServerEvent};
use crate::server::input_queue::InputSender;

/// What a newly accepted client connection needs to talk to the main loop.
#[derive(Clone)]
pub(crate) struct ClientAcceptContext {
    pub(crate) next_client_id: Arc<AtomicU64>,
    pub(crate) should_quit: Arc<AtomicBool>,
    pub(crate) server_event_tx: mpsc::Sender<ServerEvent>,
    pub(crate) server_input_tx: InputSender,
}

/// Accepts thin clients on its own thread, so a finished handshake wakes the
/// main loop through its event channel instead of waiting for a poll.
pub(crate) struct ClientAcceptor {
    _accept_loop: AcceptLoop,
    rejecting: Arc<AtomicBool>,
}

impl ClientAcceptor {
    pub(crate) fn start(listener: UnixListener, context: ClientAcceptContext) -> io::Result<Self> {
        let rejecting = Arc::new(AtomicBool::new(false));
        let thread_rejecting = rejecting.clone();
        let accept_loop = AcceptLoop::spawn("client", listener, move |stream| {
            if thread_rejecting.load(Ordering::Acquire) {
                return;
            }
            start_client_connection(stream, &context);
        })?;
        Ok(Self {
            _accept_loop: accept_loop,
            rejecting,
        })
    }

    /// Closes new connections without a handshake while `rejecting` is set.
    ///
    /// During live handoff the old server must not let clients sit in the Unix
    /// listener backlog waiting for a welcome frame that will never be sent.
    pub(crate) fn set_rejecting(&self, rejecting: bool) {
        self.rejecting.store(rejecting, Ordering::Release);
    }
}

fn start_client_connection(stream: UnixStream, context: &ClientAcceptContext) {
    let client_id = context.next_client_id.fetch_add(1, Ordering::Relaxed);
    let context = context.clone();
    // Dropping the stream on failure closes this connection only.
    let spawned = std::thread::Builder::new()
        .name(format!("gmux-client-{client_id}"))
        .spawn(move || run_client_connection(stream, client_id, &context));
    if let Err(err) = spawned {
        warn!(client_id, err = %err, "rejected client: failed to start connection thread");
    }
}

fn run_client_connection(stream: UnixStream, client_id: u64, context: &ClientAcceptContext) {
    let result = catch_unwind(AssertUnwindSafe(|| {
        client_transport::handle_client_handshake(
            stream,
            client_id,
            &context.server_event_tx,
            &context.server_input_tx.for_client(),
            &context.should_quit,
        )
    }));
    match result {
        Ok(Ok(())) => {}
        Ok(Err(err)) => debug!(client_id, err = %err, "client handshake failed"),
        // Without this the main loop would keep a client nobody reads from.
        Err(_) => {
            let _ = context
                .server_event_tx
                .blocking_send(ServerEvent::ClientDisconnected { client_id });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{
        self, ClientKeybindings, ClientLaunchMode, ClientMessage, RenderEncoding, PROTOCOL_VERSION,
    };
    use std::io::Read;
    use std::path::PathBuf;
    use std::time::Duration;

    fn test_acceptor(name: &str) -> (ClientAcceptor, PathBuf, mpsc::Receiver<ServerEvent>) {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = PathBuf::from(format!("/tmp/gc-{name}-{}-{nanos}", std::process::id()));
        let listener = UnixListener::bind(&path).unwrap();
        let (server_event_tx, server_event_rx) = mpsc::channel(4);
        let (server_input_tx, _) = crate::server::input_queue::channel();
        let acceptor = ClientAcceptor::start(
            listener,
            ClientAcceptContext {
                next_client_id: Arc::new(AtomicU64::new(1)),
                should_quit: Arc::new(AtomicBool::new(false)),
                server_event_tx,
                server_input_tx,
            },
        )
        .unwrap();
        (acceptor, path, server_event_rx)
    }

    fn connect_client(path: &std::path::Path) -> UnixStream {
        let mut stream = UnixStream::connect(path).unwrap();
        protocol::write_message(
            &mut stream,
            &ClientMessage::Hello {
                version: PROTOCOL_VERSION,
                cols: 80,
                rows: 24,
                cell_width_px: 0,
                cell_height_px: 0,
                requested_encoding: RenderEncoding::SemanticFrame,
                keybindings: ClientKeybindings::Server,
                launch_mode: ClientLaunchMode::App,
            },
        )
        .unwrap();
        stream
    }

    #[test]
    fn connected_client_reaches_the_event_channel_without_polling() {
        let (_acceptor, path, mut events) = test_acceptor("wake");

        let _client = connect_client(&path);

        assert!(matches!(
            events.blocking_recv(),
            Some(ServerEvent::ClientConnected { client_id: 1, .. })
        ));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn rejecting_closes_connections_until_cleared() {
        let (acceptor, path, mut events) = test_acceptor("reject");

        acceptor.set_rejecting(true);
        let mut rejected = UnixStream::connect(&path).unwrap();
        rejected
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        assert_eq!(rejected.read(&mut [0u8; 1]).unwrap(), 0);

        acceptor.set_rejecting(false);
        let _client = connect_client(&path);
        assert!(matches!(
            events.blocking_recv(),
            Some(ServerEvent::ClientConnected { client_id: 1, .. })
        ));
        let _ = std::fs::remove_file(path);
    }
}
