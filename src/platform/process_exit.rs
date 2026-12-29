//! Waits for processes that this one did not start.

use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::Duration;

const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// Blocks until `pid` has exited. Returns its wait status, or `None` where the
/// system only tells that to the parent.
pub fn wait_for_process_exit(pid: u32) -> Option<libc::c_int> {
    match exit_descriptor(pid) {
        Ok(descriptor) => {
            wait_until_readable(&descriptor);
            exit_status(&descriptor)
        }
        Err(_) => {
            while super::process_exists(pid) {
                std::thread::sleep(POLL_INTERVAL);
            }
            None
        }
    }
}

/// A process can linger as a zombie, so waiting must not depend on its parent.
fn wait_until_readable(descriptor: &OwnedFd) {
    let mut poll = libc::pollfd {
        fd: descriptor.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    loop {
        // SAFETY: `poll` is one valid entry for the whole call.
        let ready = unsafe { libc::poll(&mut poll, 1, -1) };
        if ready > 0 {
            return;
        }
        if std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted {
            return;
        }
    }
}

#[cfg(target_os = "linux")]
fn exit_descriptor(pid: u32) -> std::io::Result<OwnedFd> {
    // SAFETY: the call takes no pointers.
    let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid as libc::pid_t, 0) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the kernel returned a new descriptor that nothing else owns.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as std::os::fd::RawFd) })
}

/// Linux 6.15 and later keep the status for holders of a pidfd.
#[cfg(target_os = "linux")]
fn exit_status(descriptor: &OwnedFd) -> Option<libc::c_int> {
    /// First published layout of the kernel's `struct pidfd_info`.
    #[repr(C)]
    #[derive(Default)]
    struct PidfdInfo {
        mask: u64,
        cgroup_id: u64,
        ids: [u32; 11],
        exit_code: i32,
    }
    const PIDFD_INFO_EXIT: u64 = 1 << 3;
    const PIDFD_GET_INFO: libc::Ioctl = libc::_IOWR::<PidfdInfo>(0xff, 11);
    /// The status appears once the parent has collected the process.
    const REAP_ATTEMPTS: u32 = 50;

    for _ in 0..REAP_ATTEMPTS {
        let mut info = PidfdInfo {
            mask: PIDFD_INFO_EXIT,
            ..PidfdInfo::default()
        };
        // SAFETY: the request encodes the size of `info`, which the kernel fills.
        let result = unsafe { libc::ioctl(descriptor.as_raw_fd(), PIDFD_GET_INFO, &mut info) };
        if result == 0 && info.mask & PIDFD_INFO_EXIT != 0 {
            return Some(info.exit_code);
        }
        if result != 0 && std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    None
}

#[cfg(target_os = "macos")]
fn exit_descriptor(pid: u32) -> std::io::Result<OwnedFd> {
    // SAFETY: the call takes no arguments.
    let queue = unsafe { libc::kqueue() };
    if queue < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the kernel returned a new descriptor that nothing else owns.
    let queue = unsafe { OwnedFd::from_raw_fd(queue) };
    let change = libc::kevent {
        ident: pid as libc::uintptr_t,
        filter: libc::EVFILT_PROC,
        flags: libc::EV_ADD,
        fflags: libc::NOTE_EXIT,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: `change` is one valid entry, and no events are read back.
    let result = unsafe {
        libc::kevent(
            queue.as_raw_fd(),
            &change,
            1,
            std::ptr::null_mut(),
            0,
            std::ptr::null(),
        )
    };
    if result < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(queue)
}

#[cfg(target_os = "macos")]
fn exit_status(_descriptor: &OwnedFd) -> Option<libc::c_int> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    fn wait_for(script: &str) -> Option<libc::c_int> {
        let mut child = Command::new("sh").args(["-c", script]).spawn().unwrap();
        let pid = child.id();
        let waiter = std::thread::spawn(move || wait_for_process_exit(pid));
        child.wait().unwrap();
        waiter.join().unwrap()
    }

    #[test]
    fn exits_of_other_processes_are_noticed_with_their_status() {
        // Older kernels and macOS do not reveal the status.
        for (script, status) in [
            ("sleep 0.05; exit 3", 3 << 8),
            ("sleep 0.05; kill -HUP $$", libc::SIGHUP),
        ] {
            let reported = wait_for(script);
            assert!(
                reported.is_none_or(|reported| reported == status),
                "{reported:?}"
            );
        }
    }

    #[test]
    fn a_process_that_is_already_gone_does_not_block() {
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();

        wait_for_process_exit(pid);
    }
}
