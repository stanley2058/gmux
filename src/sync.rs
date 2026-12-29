//! Locking that survives a panic in another holder.

use std::sync::{LockResult, Mutex, MutexGuard, PoisonError, TryLockError, TryLockResult};

/// A mutex that never reports poison.
///
/// The server recovers from panics, so a panic while a pane is locked must not
/// make that pane unusable for good. Use this only where every value a panic
/// can leave behind is still safe to use.
///
/// The signatures match [`Mutex`], so callers written for either type stay the
/// same.
#[derive(Debug, Default)]
pub(crate) struct RecoveringMutex<T>(Mutex<T>);

impl<T> RecoveringMutex<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }

    pub(crate) fn lock(&self) -> LockResult<MutexGuard<'_, T>> {
        Ok(self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    pub(crate) fn try_lock(&self) -> TryLockResult<MutexGuard<'_, T>> {
        match self.0.try_lock() {
            Err(TryLockError::Poisoned(poisoned)) => Ok(poisoned.into_inner()),
            result => result,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lock_succeeds_after_a_holder_panicked() {
        let value = RecoveringMutex::new(1);

        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut guard = value.lock().unwrap();
            *guard = 2;
            panic!("holder panics");
        }));

        assert_eq!(value.lock().map(|guard| *guard).ok(), Some(2));
        assert_eq!(value.try_lock().map(|guard| *guard).ok(), Some(2));
    }
}
