//! User input waiting to be written to a PTY.
//!
//! Programs may not read their input for a long time, while neither losing
//! input nor blocking the server is acceptable. The queue therefore takes any
//! number of writes up to a generous byte limit, and refuses whole writes
//! beyond it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use tokio::sync::mpsc::error::{SendError, TrySendError};
use tokio::sync::Notify;

const MAX_QUEUED_BYTES: usize = 64 * 1024 * 1024;
/// Small writes are joined up to this size, so typing or an unbracketed paste
/// does not take one allocation per key.
const MAX_JOINED_BYTES: usize = 64 * 1024;

struct Queue {
    writes: VecDeque<Vec<u8>>,
    queued_bytes: usize,
    accepting: bool,
}

#[derive(Clone)]
pub(super) struct WriteQueue {
    queue: Arc<Mutex<Queue>>,
    max_bytes: usize,
    /// Signalled when space was freed or acceptance changed.
    changed: Arc<Notify>,
}

impl WriteQueue {
    pub(super) fn new(accepting: bool) -> Self {
        Self::with_limit(accepting, MAX_QUEUED_BYTES)
    }

    fn with_limit(accepting: bool, max_bytes: usize) -> Self {
        Self {
            queue: Arc::new(Mutex::new(Queue {
                writes: VecDeque::new(),
                queued_bytes: 0,
                accepting,
            })),
            max_bytes,
            changed: Arc::default(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues all of `bytes`, or returns them. Never waits.
    pub(super) fn try_push(&self, bytes: Bytes) -> Result<(), TrySendError<Bytes>> {
        let mut queue = self.lock();
        if !queue.accepting {
            return Err(TrySendError::Closed(bytes));
        }
        // An empty queue takes a write of any size, since splitting it would
        // not make it any smaller for the caller.
        if queue.queued_bytes > 0 && queue.queued_bytes + bytes.len() > self.max_bytes {
            return Err(TrySendError::Full(bytes));
        }
        queue.queued_bytes += bytes.len();
        match queue.writes.back_mut() {
            Some(last) if last.len() + bytes.len() <= MAX_JOINED_BYTES => {
                last.extend_from_slice(&bytes);
            }
            _ => queue.writes.push_back(bytes.into()),
        }
        Ok(())
    }

    /// Queues all of `bytes`, waiting for space.
    pub(super) async fn push(&self, mut bytes: Bytes) -> Result<(), SendError<Bytes>> {
        loop {
            let changed = self.changed.notified();
            tokio::pin!(changed);
            changed.as_mut().enable();
            match self.try_push(bytes) {
                Ok(()) => return Ok(()),
                Err(TrySendError::Closed(bytes)) => return Err(SendError(bytes)),
                Err(TrySendError::Full(refused)) => bytes = refused,
            }
            changed.await;
        }
    }

    pub(super) fn pop(&self) -> Option<Bytes> {
        let mut queue = self.lock();
        let bytes = queue.writes.pop_front()?;
        queue.queued_bytes -= bytes.len();
        drop(queue);
        self.changed.notify_waiters();
        Some(bytes.into())
    }

    pub(super) fn is_empty(&self) -> bool {
        self.lock().writes.is_empty()
    }

    /// Refuses further writes and discards the queued ones.
    pub(super) fn close(&self) {
        let mut queue = self.lock();
        queue.accepting = false;
        queue.queued_bytes = 0;
        queue.writes = VecDeque::new();
        drop(queue);
        self.changed.notify_waiters();
    }

    pub(super) fn set_accepting(&self, accepting: bool) {
        self.lock().accepting = accepting;
        self.changed.notify_waiters();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn small_writes_are_joined_and_large_writes_stay_whole() {
        let queue = WriteQueue::new(true);
        for _ in 0..5000 {
            queue.try_push(Bytes::from_static(b"key")).unwrap();
        }
        let paste = Bytes::from(vec![b'p'; MAX_JOINED_BYTES * 3]);
        queue.try_push(paste.clone()).unwrap();
        queue.try_push(Bytes::from_static(b"after")).unwrap();

        assert_eq!(queue.pop().unwrap(), "key".repeat(5000));
        assert_eq!(queue.pop().unwrap(), paste);
        assert_eq!(queue.pop().unwrap(), "after");
        assert!(queue.pop().is_none());
    }

    #[test]
    fn a_write_beyond_the_limit_is_refused_whole() {
        let queue = WriteQueue::with_limit(true, 10);
        queue.try_push(Bytes::from_static(b"12345678")).unwrap();
        let refused = queue.try_push(Bytes::from_static(b"abc"));
        assert!(matches!(refused, Err(TrySendError::Full(bytes)) if bytes == "abc"));
        queue.try_push(Bytes::from_static(b"90")).unwrap();
        assert_eq!(queue.pop().unwrap(), "1234567890");

        // A single write may exceed the limit.
        queue.try_push(Bytes::from(vec![b'x'; 50])).unwrap();
        assert_eq!(queue.pop().unwrap().len(), 50);
    }

    #[tokio::test]
    async fn waiting_writes_continue_after_space_is_freed_and_fail_after_closing() {
        let queue = WriteQueue::with_limit(true, 4);
        queue.try_push(Bytes::from_static(b"fill")).unwrap();
        let push = |bytes: &'static [u8]| {
            let queue = queue.clone();
            async move { queue.push(Bytes::from_static(bytes)).await }
        };

        let mut waiting = tokio_test_task(push(b"next"));
        assert!(waiting.poll().is_pending());
        assert_eq!(queue.pop().unwrap(), "fill");
        assert!(waiting.poll().is_ready());

        let mut waiting = tokio_test_task(push(b"late"));
        assert!(waiting.poll().is_pending());
        queue.set_accepting(false);
        assert!(matches!(
            waiting.poll(),
            std::task::Poll::Ready(Err(SendError(bytes))) if bytes == "late"
        ));
        assert_eq!(queue.pop().unwrap(), "next");
        assert!(queue.pop().is_none());
    }

    struct TestTask<F>(std::pin::Pin<Box<F>>);

    impl<F: std::future::Future> TestTask<F> {
        fn poll(&mut self) -> std::task::Poll<F::Output> {
            let mut context = std::task::Context::from_waker(std::task::Waker::noop());
            self.0.as_mut().poll(&mut context)
        }
    }

    fn tokio_test_task<F: std::future::Future>(future: F) -> TestTask<F> {
        TestTask(Box::pin(future))
    }
}
