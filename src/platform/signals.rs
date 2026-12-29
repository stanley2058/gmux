//! Signals that are only noted when they arrive and acted on later.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

/// Milliseconds on the monotonic clock, or 0 when no hangup arrived.
static LAST_HANGUP_MS: AtomicI64 = AtomicI64::new(0);
static WINDOW_CHANGED: AtomicBool = AtomicBool::new(false);

fn monotonic_ms() -> i64 {
    let mut now = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `now` is valid for writes, and the call is async-signal-safe.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut now) };
    now.tv_sec * 1000 + now.tv_nsec / 1_000_000
}

extern "C" fn record_hangup(_signal: libc::c_int) {
    LAST_HANGUP_MS.store(monotonic_ms().max(1), Ordering::Relaxed);
}

extern "C" fn record_window_change(_signal: libc::c_int) {
    WINDOW_CHANGED.store(true, Ordering::Relaxed);
}

/// The handler may only perform async-signal-safe operations.
fn install(signal: libc::c_int, handler: extern "C" fn(libc::c_int)) {
    // SAFETY: the action is fully initialized before it is installed.
    let result = unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = handler as usize;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(signal, &action, std::ptr::null_mut())
    };
    if result != 0 {
        tracing::warn!(signal, err = %std::io::Error::last_os_error(), "failed to handle signal");
    }
}

/// Keeps this process running when its login session ends. The signal still
/// matters: shells that die right after it were hung up too, not closed.
///
/// A handler is used instead of ignoring the signal because an ignored signal
/// stays ignored in every program started later.
pub fn survive_hangup() {
    install(libc::SIGHUP, record_hangup);
}

pub fn record_window_changes() {
    install(libc::SIGWINCH, record_window_change);
}

/// Whether the terminal window changed since the last call.
pub fn take_window_change() -> bool {
    WINDOW_CHANGED.swap(false, Ordering::Relaxed)
}

pub fn hangup_received_within(age: Duration) -> bool {
    let last = LAST_HANGUP_MS.load(Ordering::Relaxed);
    last != 0 && u128::from(monotonic_ms().abs_diff(last)) <= age.as_millis()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hangup_is_survived_and_remembered() {
        // Tests about saved sessions hold this lock and read the same state.
        let _guard = crate::test_support::env_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        survive_hangup();
        assert!(!hangup_received_within(Duration::from_secs(60)));

        // SAFETY: raising a handled signal in the current thread.
        unsafe { libc::raise(libc::SIGHUP) };

        let remembered = hangup_received_within(Duration::from_secs(60));
        LAST_HANGUP_MS.store(0, Ordering::Relaxed);
        assert!(remembered);
    }
}
