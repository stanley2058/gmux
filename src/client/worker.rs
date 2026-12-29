//! Runs slow desktop helpers away from the input and output threads.

use std::sync::mpsc;
use std::time::Duration;

use tracing::warn;

/// Jobs that may wait before further ones are refused.
const MAX_WAITING_JOBS: usize = 32;
/// How long leaving the client may wait for accepted jobs.
const FINISH_TIMEOUT: Duration = Duration::from_secs(1);

type Job = Box<dyn FnOnce() + Send>;

/// A thread that runs jobs in order.
#[derive(Clone)]
pub(super) struct Worker {
    name: &'static str,
    jobs: mpsc::SyncSender<Job>,
}

impl Worker {
    pub(super) fn spawn(name: &'static str) -> Self {
        let (jobs, queue) = mpsc::sync_channel::<Job>(MAX_WAITING_JOBS);
        std::thread::spawn(move || {
            for job in queue {
                job();
            }
        });
        Self { name, jobs }
    }

    pub(super) fn run(&self, job: impl FnOnce() + Send + 'static) {
        if self.jobs.try_send(Box::new(job)).is_err() {
            warn!(
                worker = self.name,
                "too many desktop helpers are waiting; dropped one"
            );
        }
    }

    /// Waits a limited time for the jobs accepted so far.
    pub(super) fn finish(&self) {
        let (done, wait) = mpsc::channel();
        self.run(move || {
            let _ = done.send(());
        });
        let _ = wait.recv_timeout(FINISH_TIMEOUT);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn finishing_waits_for_accepted_jobs() {
        let done = Arc::new(AtomicUsize::new(0));
        let worker = Worker::spawn("test");
        for _ in 0..10 {
            let done = done.clone();
            worker.run(move || {
                done.fetch_add(1, Ordering::SeqCst);
            });
        }
        worker.finish();
        assert_eq!(done.load(Ordering::SeqCst), 10);
    }

    #[test]
    fn a_stuck_job_blocks_neither_new_jobs_nor_finishing() {
        let (release, wait) = mpsc::channel::<()>();
        let worker = Worker::spawn("test");
        worker.run(move || {
            let _ = wait.recv();
        });
        for _ in 0..MAX_WAITING_JOBS * 2 {
            worker.run(|| {});
        }
        worker.finish();
        drop(release);
    }
}
