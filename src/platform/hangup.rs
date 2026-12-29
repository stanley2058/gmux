//! Notes when this process was sent SIGHUP.
//!
//! The server keeps running when its login session ends. The signal still
//! matters: shells that die right after it were hung up too, not closed.

use std::sync::atomic::{AtomicI64, Ordering};
use std::time::Duration;

/// Milliseconds on the monotonic clock, or 0 when no hangup arrived.
static LAST_HANGUP_MS: AtomicI64 = AtomicI64::new(0);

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

/// Survive SIGHUP. A handler is used instead of ignoring the signal because an
/// ignored signal stays ignored in every program started later.
pub fn survive_hangup() {
    // SAFETY: the action is fully initialized and the handler only performs
    // async-signal-safe operations.
    let result = unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        let handler: extern "C" fn(libc::c_int) = record_hangup;
        action.sa_sigaction = handler as usize;
        action.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(libc::SIGHUP, &action, std::ptr::null_mut())
    };
    if result != 0 {
        tracing::warn!(err = %std::io::Error::last_os_error(), "failed to handle SIGHUP");
    }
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
        survive_hangup();
        assert!(!hangup_received_within(Duration::from_secs(60)));

        // SAFETY: raising a handled signal in the current thread.
        unsafe { libc::raise(libc::SIGHUP) };

        assert!(hangup_received_within(Duration::from_secs(60)));
    }
}
