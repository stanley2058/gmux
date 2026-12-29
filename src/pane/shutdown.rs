//! Ends the processes of a closed pane without blocking the event loop.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tracing::{debug, info, warn};

use crate::layout::PaneId;
use crate::platform::Signal;

const ESCALATION: [(Signal, Duration); 3] = [
    (Signal::Hangup, Duration::from_millis(250)),
    (Signal::Terminate, Duration::from_millis(250)),
    (Signal::Kill, Duration::from_millis(250)),
];

static RUNNING: (Mutex<usize>, Condvar) = (Mutex::new(0), Condvar::new());

fn change_running(change: impl FnOnce(&mut usize)) {
    let mut running = RUNNING
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    change(&mut running);
    RUNNING.1.notify_all();
}

struct RunningShutdown;

impl RunningShutdown {
    fn start() -> Self {
        change_running(|running| *running += 1);
        Self
    }
}

impl Drop for RunningShutdown {
    fn drop(&mut self) {
        change_running(|running| *running = running.saturating_sub(1));
    }
}

/// Ends every process in the session of a pane that was closed while its shell
/// was running. When the shell exited by itself this does nothing: the kernel
/// already hung up the terminal, and jobs the user detached must survive.
pub(super) fn terminate_pane_processes(
    pane_id: PaneId,
    child_pid: u32,
    child_wait_completed: Option<Arc<AtomicBool>>,
) {
    if child_pid == 0 {
        return;
    }
    let shell_exited = match &child_wait_completed {
        Some(completed) => completed.load(Ordering::Acquire),
        // The shell of a pane taken over from another server is not our child.
        None => !crate::platform::process_exists(child_pid),
    };
    if shell_exited {
        debug!(pane = pane_id.raw(), pid = child_pid, "pane shell exited");
        return;
    }

    let running = RunningShutdown::start();
    let escalation = move || {
        let _running = running;
        escalate(pane_id, child_pid, child_wait_completed.as_deref());
    };
    if let Err(err) = std::thread::Builder::new()
        .name("gmux-pane-close".to_string())
        .spawn(escalation)
    {
        // The hangup from closing the terminal is all these processes get.
        warn!(pane = pane_id.raw(), err = %err, "failed to spawn pane shutdown thread");
        crate::platform::signal_processes(&[child_pid], Signal::Hangup);
    }
}

/// Waits for shutdowns started by `terminate_pane_processes`. The process must
/// not exit before them, or stubborn programs would outlive it.
pub(crate) fn wait_for_pane_shutdowns(timeout: Duration) {
    let running = RUNNING
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _ = RUNNING
        .1
        .wait_timeout_while(running, timeout, |running| *running > 0);
}

fn escalate(pane_id: PaneId, child_pid: u32, child_wait_completed: Option<&AtomicBool>) {
    let mut pids = Vec::new();
    for (signal, grace) in ESCALATION {
        pids = session_pids(child_pid, child_wait_completed);
        crate::platform::signal_processes(&pids, signal);
        if wait_for_processes_to_exit(&pids, child_pid, child_wait_completed, grace) {
            info!(
                pane = pane_id.raw(),
                pid = child_pid,
                ?signal,
                "pane session terminated"
            );
            return;
        }
    }

    warn!(
        pane = pane_id.raw(),
        pid = child_pid,
        pids = ?pids,
        "pane session still alive after forced shutdown"
    );
}

/// Read again for every signal, so that a PID freed in the meantime is not hit.
fn session_pids(child_pid: u32, child_wait_completed: Option<&AtomicBool>) -> Vec<u32> {
    let mut pids = crate::platform::session_processes(child_pid);
    let child_reaped = child_wait_completed.is_some_and(|flag| flag.load(Ordering::Acquire));
    if child_reaped {
        pids.retain(|pid| *pid != child_pid);
    } else if !pids.contains(&child_pid) {
        pids.push(child_pid);
    }
    pids
}

fn process_alive_for_shutdown(
    pid: u32,
    child_pid: u32,
    child_wait_completed: bool,
    process_exists: impl FnOnce(u32) -> bool,
) -> bool {
    if pid == child_pid && child_wait_completed {
        return false;
    }
    process_exists(pid)
}

fn wait_for_processes_to_exit(
    pids: &[u32],
    child_pid: u32,
    child_wait_completed: Option<&AtomicBool>,
    timeout: Duration,
) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        let child_wait_completed =
            child_wait_completed.is_some_and(|flag| flag.load(Ordering::Acquire));
        if pids.iter().all(|pid| {
            !process_alive_for_shutdown(
                *pid,
                child_pid,
                child_wait_completed,
                crate::platform::process_exists,
            )
        }) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_liveness_treats_reaped_direct_child_as_gone() {
        assert!(!process_alive_for_shutdown(42, 42, true, |_| true));
    }

    #[test]
    fn shutdown_liveness_keeps_unreaped_direct_child_alive() {
        assert!(process_alive_for_shutdown(42, 42, false, |_| true));
    }

    #[test]
    fn shutdown_liveness_keeps_other_session_processes_alive() {
        assert!(process_alive_for_shutdown(43, 42, true, |_| true));
    }

    #[test]
    fn shutdown_liveness_treats_missing_process_as_gone() {
        assert!(!process_alive_for_shutdown(43, 42, false, |_| false));
    }
}
