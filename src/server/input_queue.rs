//! Queue for client input with a byte limit per client.
//!
//! A client that sends faster than the main loop handles its input makes only
//! its own reader thread wait, and through the socket the client itself.

use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use tokio::sync::mpsc::{self, error::TryRecvError};

use super::client_transport::ServerEvent;

/// Unhandled bytes at which a client has to wait.
const MAX_QUEUED_BYTES_PER_CLIENT: usize = 256 * 1024;

#[derive(Default)]
struct Budget {
    used: Mutex<usize>,
    released: Condvar,
}

impl Budget {
    fn lock(&self) -> MutexGuard<'_, usize> {
        self.used.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Bytes one queued event takes from its client's budget.
struct Permit {
    budget: Arc<Budget>,
    bytes: usize,
}

impl Drop for Permit {
    fn drop(&mut self) {
        *self.budget.lock() -= self.bytes;
        self.budget.released.notify_all();
    }
}

type Queued = (ServerEvent, Permit);

/// Sending half. Clones share the budget; see [`InputSender::for_client`].
#[derive(Clone)]
pub(crate) struct InputSender {
    queue: mpsc::UnboundedSender<Queued>,
    budget: Arc<Budget>,
}

pub(crate) struct InputReceiver {
    queue: mpsc::UnboundedReceiver<Queued>,
}

pub(crate) fn channel() -> (InputSender, InputReceiver) {
    let (sender, receiver) = mpsc::unbounded_channel();
    (
        InputSender {
            queue: sender,
            budget: Arc::default(),
        },
        InputReceiver { queue: receiver },
    )
}

/// The server's main loop is gone.
#[derive(Debug)]
pub(crate) struct Closed;

impl InputSender {
    /// A sender with a budget of its own.
    pub(crate) fn for_client(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            budget: Arc::default(),
        }
    }

    /// Queues `event`, waiting while too much of this client's input is queued.
    pub(crate) fn send(&self, event: ServerEvent) -> Result<(), Closed> {
        let bytes = match &event {
            ServerEvent::ClientInput { data, .. }
            | ServerEvent::ClientClipboardImage { data, .. } => data.len(),
            _ => 0,
        };
        // Receiving and dropping the queue both release permits.
        let mut used = self
            .budget
            .released
            .wait_while(self.budget.lock(), |used| {
                *used >= MAX_QUEUED_BYTES_PER_CLIENT
            })
            .unwrap_or_else(PoisonError::into_inner);
        *used += bytes;
        drop(used);
        let permit = Permit {
            budget: self.budget.clone(),
            bytes,
        };
        self.queue.send((event, permit)).map_err(|_| Closed)
    }
}

impl InputReceiver {
    pub(crate) async fn recv(&mut self) -> Option<ServerEvent> {
        self.queue.recv().await.map(|(event, _permit)| event)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.queue.is_empty()
    }

    pub(crate) fn try_recv(&mut self) -> Result<ServerEvent, TryRecvError> {
        self.queue.try_recv().map(|(event, _permit)| event)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    fn input(client_id: u64, len: usize) -> ServerEvent {
        ServerEvent::ClientInput {
            client_id,
            data: vec![b'x'; len],
            received_at: Instant::now(),
        }
    }

    #[test]
    fn a_flooding_client_waits_without_affecting_another() {
        let (sender, mut receiver) = channel();
        let sent = Arc::new(AtomicUsize::new(0));
        let flooding = {
            let (sender, sent) = (sender.for_client(), sent.clone());
            std::thread::spawn(move || {
                for _ in 0..32 {
                    sender.send(input(1, 64 * 1024)).unwrap();
                    sent.fetch_add(1, Ordering::SeqCst);
                }
            })
        };
        while sent.load(Ordering::SeqCst) < 4 {
            std::thread::yield_now();
        }
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(sent.load(Ordering::SeqCst), 4);

        sender.for_client().send(input(2, 1)).unwrap();
        let mut received = Vec::new();
        while received.len() < 33 {
            if let Ok(ServerEvent::ClientInput { client_id, .. }) = receiver.try_recv() {
                received.push(client_id);
            }
        }
        assert_eq!(received[4], 2);
        flooding.join().unwrap();
    }

    #[test]
    fn a_waiting_client_notices_that_the_server_is_gone() {
        let (sender, receiver) = channel();
        sender.send(input(1, MAX_QUEUED_BYTES_PER_CLIENT)).unwrap();
        let waiting = std::thread::spawn(move || sender.send(input(1, 1)).is_err());
        drop(receiver);
        assert!(waiting.join().unwrap());
    }
}
