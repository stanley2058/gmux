use std::os::unix::process::CommandExt;
use std::process::Command;

/// Makes the program the leader of a new session without a terminal.
pub fn start_new_session(command: &mut Command) {
    // SAFETY: setsid is async-signal-safe, and a forked child is never the
    // process group leader that it refuses.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

const REAPER_STACK_BYTES: usize = 128 * 1024;

/// Starts a program nobody waits for, without leaving a zombie when it exits.
pub fn spawn_and_reap(command: &mut Command) -> std::io::Result<()> {
    super::restore_nofile_limit_on_exec(command);
    let mut child = command.spawn()?;
    let pid = child.id();
    if let Err(err) = std::thread::Builder::new()
        .name("gmux-reap".to_string())
        .stack_size(REAPER_STACK_BYTES)
        .spawn(move || {
            let _ = child.wait();
        })
    {
        tracing::warn!(pid, err = %err, "failed to spawn reaper thread");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finished_program_leaves_no_zombie() {
        let pid_file = std::env::temp_dir().join(format!("gmux-reap-{}", std::process::id()));
        spawn_and_reap(
            Command::new("/bin/sh")
                .arg("-c")
                .arg(format!("echo $$ > '{}'", pid_file.display())),
        )
        .unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let gone = || {
            let pid = std::fs::read_to_string(&pid_file).ok()?;
            let pid: i32 = pid.strip_suffix('\n')?.parse().ok()?;
            // Signal 0 still reaches a zombie.
            (unsafe { libc::kill(pid, 0) } != 0).then_some(())
        };
        while gone().is_none() {
            assert!(std::time::Instant::now() < deadline, "child was not reaped");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        std::fs::remove_file(&pid_file).unwrap();
    }
}
