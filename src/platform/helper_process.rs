//! Runs desktop helper programs without ever waiting for them indefinitely.

use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Long enough for a desktop service to start, short enough not to look hung.
pub(super) const TIMEOUT: Duration = Duration::from_secs(5);

struct Helper {
    child: Child,
    completed: bool,
}

impl Drop for Helper {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        // A wrapper script's children may outlive it and hold the pipes.
        unsafe {
            libc::kill(-(self.child.id() as i32), libc::SIGKILL);
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Runs `command` with `input` on stdin and returns its output.
///
/// Fails if the helper fails, prints more than `max_output` bytes, or is not
/// done by `deadline`. Output is discarded when `max_output` is 0.
pub(super) fn run(
    mut command: Command,
    input: &[u8],
    max_output: usize,
    deadline: Instant,
) -> io::Result<Vec<u8>> {
    let pipe_if = |wanted: bool| {
        if wanted {
            Stdio::piped()
        } else {
            Stdio::null()
        }
    };
    let mut helper = Helper {
        child: command
            .process_group(0)
            .stdin(pipe_if(!input.is_empty()))
            .stdout(pipe_if(max_output > 0))
            .stderr(Stdio::null())
            .spawn()?,
        completed: false,
    };
    let mut stdin = helper.child.stdin.take();
    let mut stdout = helper.child.stdout.take();
    for fd in [
        stdin.as_ref().map(AsRawFd::as_raw_fd),
        stdout.as_ref().map(AsRawFd::as_raw_fd),
    ]
    .into_iter()
    .flatten()
    {
        set_nonblocking(fd)?;
    }

    let mut unwritten = input;
    let mut output = Vec::new();
    while stdin.is_some() || stdout.is_some() {
        wait_for_pipes(
            stdin.as_ref().map(AsRawFd::as_raw_fd),
            stdout.as_ref().map(AsRawFd::as_raw_fd),
            remaining(deadline)?,
        )?;
        if let Some(pipe) = &mut stdin {
            let written = ignore_not_ready(pipe.write(unwritten))?.unwrap_or(0);
            unwritten = &unwritten[written..];
            if unwritten.is_empty() {
                stdin = None;
            }
        }
        if let Some(pipe) = &mut stdout {
            let mut buffer = [0; 64 * 1024];
            match ignore_not_ready(pipe.read(&mut buffer))? {
                Some(0) => stdout = None,
                Some(read) if output.len() + read > max_output => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "helper printed too much",
                    ));
                }
                Some(read) => output.extend_from_slice(&buffer[..read]),
                None => {}
            }
        }
    }

    let mut pause = Duration::from_millis(1);
    loop {
        if let Some(status) = helper.child.try_wait()? {
            helper.completed = true;
            return if status.success() {
                Ok(output)
            } else {
                Err(io::Error::other(format!("helper failed: {status}")))
            };
        }
        std::thread::sleep(pause.min(remaining(deadline)?));
        pause = (pause * 2).min(Duration::from_millis(20));
    }
}

fn remaining(deadline: Instant) -> io::Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(remaining)
}

fn ignore_not_ready(result: io::Result<usize>) -> io::Result<Option<usize>> {
    match result {
        Ok(count) => Ok(Some(count)),
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
            ) =>
        {
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

fn set_nonblocking(fd: RawFd) -> io::Result<()> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn wait_for_pipes(stdin: Option<RawFd>, stdout: Option<RawFd>, limit: Duration) -> io::Result<()> {
    // poll ignores negative descriptors.
    let mut fds = [
        libc::pollfd {
            fd: stdin.unwrap_or(-1),
            events: libc::POLLOUT,
            revents: 0,
        },
        libc::pollfd {
            fd: stdout.unwrap_or(-1),
            events: libc::POLLIN,
            revents: 0,
        },
    ];
    let timeout_ms = limit.as_millis().clamp(1, i32::MAX as u128) as i32;
    let result = unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout_ms) };
    if result < 0 {
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        command
    }

    fn soon() -> Instant {
        Instant::now() + TIMEOUT
    }

    #[test]
    fn input_and_output_larger_than_a_pipe_pass_through() {
        let input = vec![b'x'; 1024 * 1024];
        let output = run(Command::new("cat"), &input, input.len(), soon()).unwrap();
        assert_eq!(output, input);
    }

    #[test]
    fn a_hung_helper_and_its_children_are_killed_at_the_deadline() {
        for script in ["sleep 60", "sleep 60 & exit 0", "cat > /dev/null; sleep 60"] {
            let started = Instant::now();
            let deadline = started + Duration::from_millis(100);
            let err = run(shell(script), &[b'x'; 1024], 16, deadline).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{script}");
            assert!(started.elapsed() < Duration::from_secs(10), "{script}");
        }
    }

    #[test]
    fn a_helper_that_ignores_its_input_does_not_hang() {
        let input = vec![b'x'; 1024 * 1024];
        assert!(run(shell("exit 1"), &input, 0, soon()).is_err());
    }

    #[test]
    fn a_background_child_does_not_delay_a_helper_without_output() {
        let started = Instant::now();
        run(shell("cat >/dev/null; sleep 3 &"), b"text", 0, soon()).unwrap();
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn too_much_output_is_an_error() {
        assert_eq!(
            run(shell("printf ok"), b"", 2, soon()).unwrap(),
            b"ok".to_vec()
        );
        assert!(run(shell("printf oversized"), b"", 4, soon()).is_err());
    }
}
