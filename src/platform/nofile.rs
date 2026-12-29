//! Open file limit of the server process.
//!
//! The server needs several descriptors per pane, but its children should keep
//! the user's limit: programs that use `select`, or that close every possible
//! descriptor, misbehave under a large one.

use std::io;
use std::os::unix::process::CommandExt;
use std::process::Command;
use std::sync::OnceLock;

/// Soft limit the server started with, set once it has been raised.
static ORIGINAL_SOFT_LIMIT: OnceLock<libc::rlim_t> = OnceLock::new();

pub(super) fn raise_server_limit(target: libc::rlim_t) {
    match raise_soft_limit(target) {
        Ok(None) => {}
        Ok(Some((previous, target))) => {
            let _ = ORIGINAL_SOFT_LIMIT.set(previous);
            tracing::info!(previous, target, "raised server file descriptor soft limit")
        }
        Err(err) => tracing::warn!(err = %err, "failed to raise server file descriptor limit"),
    }
}

/// The limit children should get back, if the server raised its own.
pub(super) fn original_soft_limit() -> Option<libc::rlim_t> {
    ORIGINAL_SOFT_LIMIT.get().copied()
}

/// Makes `command` start with the limit the server itself was started with.
pub fn restore_nofile_limit_on_exec(command: &mut Command) {
    if let Some(soft) = original_soft_limit() {
        set_soft_limit_on_exec(command, soft);
    }
}

fn set_soft_limit_on_exec(command: &mut Command, soft: libc::rlim_t) {
    // SAFETY: the hook only makes async-signal-safe system calls.
    unsafe {
        command.pre_exec(move || {
            let mut limit = current_limit()?;
            limit.rlim_cur = soft.min(limit.rlim_max);
            set_limit(&limit)
        });
    }
}

fn raise_soft_limit(target: libc::rlim_t) -> io::Result<Option<(libc::rlim_t, libc::rlim_t)>> {
    let mut limit = current_limit()?;
    let Some(target) = target_soft_limit(limit.rlim_cur, limit.rlim_max, target) else {
        return Ok(None);
    };

    let previous = limit.rlim_cur;
    limit.rlim_cur = target;
    set_limit(&limit)?;
    Ok(Some((previous, target)))
}

fn current_limit() -> io::Result<libc::rlimit> {
    let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, limit.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { limit.assume_init() })
}

fn set_limit(limit: &libc::rlimit) -> io::Result<()> {
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn target_soft_limit(
    current: libc::rlim_t,
    hard: libc::rlim_t,
    target: libc::rlim_t,
) -> Option<libc::rlim_t> {
    let target = if hard == libc::RLIM_INFINITY {
        target
    } else {
        target.min(hard)
    };

    (current < target).then_some(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_raises_low_soft_limit_to_cap_when_hard_is_unlimited() {
        assert_eq!(
            target_soft_limit(256, libc::RLIM_INFINITY, 8192),
            Some(8192)
        );
    }

    #[test]
    fn target_respects_finite_hard_limit() {
        assert_eq!(target_soft_limit(256, 4096, 8192), Some(4096));
    }

    #[test]
    fn target_does_not_lower_existing_soft_limit() {
        assert_eq!(target_soft_limit(16_384, libc::RLIM_INFINITY, 8192), None);
    }

    #[test]
    fn command_starts_with_the_requested_soft_limit() {
        let mut command = Command::new("sh");
        command.args(["-c", "ulimit -Sn"]);
        set_soft_limit_on_exec(&mut command, 123);

        let output = command.output().unwrap();

        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "123");
    }
}
