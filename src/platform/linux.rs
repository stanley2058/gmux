use std::{
    os::fd::RawFd,
    path::PathBuf,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use super::{
    helper_process, ClipboardCommand, ClipboardImage, ForegroundJob, ForegroundLeaderIdentity,
    ForegroundProcess, Signal,
};

/// Covers thousands of panes, while anything that sizes a table from the limit
/// stays cheap.
const SERVER_NOFILE_LIMIT_TARGET: libc::rlim_t = 65_536;

pub fn raise_server_nofile_limit() {
    super::nofile::raise_server_limit(SERVER_NOFILE_LIMIT_TARGET);
}

/// Gives a pane child the soft limit the server was started with. The PTY
/// library has no pre-exec hook, so this runs right after the spawn.
pub fn restore_child_nofile_limit(pid: u32) {
    let Some(soft) = super::nofile::original_soft_limit() else {
        return;
    };
    if let Err(err) = set_process_soft_nofile_limit(pid, soft) {
        tracing::warn!(pid, err = %err, "failed to restore child file descriptor limit");
    }
}

fn set_process_soft_nofile_limit(pid: u32, soft: libc::rlim_t) -> std::io::Result<()> {
    let pid = libc::pid_t::try_from(pid).map_err(std::io::Error::other)?;
    let mut limit = std::mem::MaybeUninit::<libc::rlimit>::uninit();
    // SAFETY: `limit` is a valid out pointer, and is only read after success.
    let mut limit = unsafe {
        if libc::prlimit(
            pid,
            libc::RLIMIT_NOFILE,
            std::ptr::null(),
            limit.as_mut_ptr(),
        ) != 0
        {
            return Err(std::io::Error::last_os_error());
        }
        limit.assume_init()
    };
    limit.rlim_cur = soft.min(limit.rlim_max);
    // SAFETY: `limit` is initialized and the old limit is not requested.
    if unsafe { libc::prlimit(pid, libc::RLIMIT_NOFILE, &limit, std::ptr::null_mut()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// Upper bound on processes visited while walking a pane's process tree.
const MAX_TREE_PROCESSES: usize = 512;
/// Upper bound on threads inspected per process while walking a pane's tree.
const MAX_TREE_THREADS: usize = 64;

struct ProcStat {
    comm: String,
    state: char,
    pgrp: i32,
    session: i32,
    tpgid: i32,
    start_time: u64,
}

fn read_proc_stat(pid: u32) -> Option<ProcStat> {
    let bytes = std::fs::read(format!("/proc/{pid}/stat")).ok()?;
    parse_proc_stat(&String::from_utf8_lossy(&bytes))
}

fn parse_proc_stat(stat: &str) -> Option<ProcStat> {
    // "pid (comm) state ppid pgrp session tty_nr tpgid ..." where comm can
    // itself contain spaces and parens, so split on the last ')'.
    let close = stat.rfind(')')?;
    let comm = stat.get(1 + stat.find('(')?..close)?.to_string();
    let mut fields = stat.get(close + 1..)?.split_whitespace();
    let state = fields.next()?.chars().next()?;
    let pgrp = fields.nth(1)?.parse().ok()?;
    let session = fields.next()?.parse().ok()?;
    let tpgid = fields.nth(1)?.parse().ok()?;
    let start_time = fields.nth(13)?.parse().ok()?;
    Some(ProcStat {
        comm,
        state,
        pgrp,
        session,
        tpgid,
        start_time,
    })
}

pub(super) fn process_start_time(pid: u32) -> Option<u64> {
    read_proc_stat(pid).map(|stat| stat.start_time)
}

impl ProcStat {
    fn foreground_group(&self) -> Option<u32> {
        (self.tpgid > 0).then_some(self.tpgid as u32)
    }

    fn is_live_member_of(&self, process_group_id: u32) -> bool {
        self.pgrp as u32 == process_group_id && !matches!(self.state, 'Z' | 'X')
    }
}

fn foreground_process(pid: u32, comm: String) -> ForegroundProcess {
    let argv = process_argv(pid);
    ForegroundProcess {
        pid,
        name: comm,
        argv0: None,
        cmdline: argv.as_ref().map(|parts| parts.join(" ")),
        argv,
    }
}

/// The foreground job of the terminal controlled by `child_pid`.
///
/// Contains only the process group leader while that leader is alive, which
/// takes two or three small procfs reads. Use [`foreground_job_members`] when
/// the other members of the group matter.
pub fn foreground_job(child_pid: u32) -> Option<ForegroundJob> {
    let shell = read_proc_stat(child_pid)?;
    let process_group_id = shell.foreground_group()?;
    if let Some(leader) =
        read_proc_stat(process_group_id).filter(|stat| stat.is_live_member_of(process_group_id))
    {
        return Some(ForegroundJob {
            process_group_id,
            processes: vec![foreground_process(process_group_id, leader.comm)],
        });
    }
    collect_foreground_members(child_pid, &shell, process_group_id)
}

/// Like [`foreground_job`], but collects every member of the foreground group.
pub fn foreground_job_members(child_pid: u32) -> Option<ForegroundJob> {
    let shell = read_proc_stat(child_pid)?;
    let process_group_id = shell.foreground_group()?;
    collect_foreground_members(child_pid, &shell, process_group_id)
}

fn collect_foreground_members(
    child_pid: u32,
    shell: &ProcStat,
    process_group_id: u32,
) -> Option<ForegroundJob> {
    let members = |pids: Vec<u32>| -> Vec<ForegroundProcess> {
        pids.into_iter()
            .filter_map(|pid| {
                let stat = read_proc_stat(pid)?;
                (stat.is_live_member_of(process_group_id) && stat.session == shell.session)
                    .then(|| foreground_process(pid, stat.comm))
            })
            .collect()
    };
    let mut processes = members(process_tree(child_pid));
    if processes.is_empty() {
        // Members can be reparented away from the shell once the leader exits.
        processes = members(all_pids());
    }
    (!processes.is_empty()).then_some(ForegroundJob {
        process_group_id,
        processes,
    })
}

/// Cheap fingerprint of the foreground group leader. It changes when another
/// job takes the terminal or the leader execs, and never touches
/// `/proc/<pid>/cmdline`, which can block on the target's address space lock.
pub fn foreground_leader_identity(child_pid: u32) -> Option<ForegroundLeaderIdentity> {
    let shell = read_proc_stat(child_pid)?;
    let process_group_id = shell.foreground_group()?;
    let leader = if process_group_id == child_pid {
        Some(shell)
    } else {
        read_proc_stat(process_group_id).filter(|stat| stat.is_live_member_of(process_group_id))
    };
    Some(ForegroundLeaderIdentity {
        process_group_id,
        start_time: leader.as_ref().map(|stat| stat.start_time),
        name: leader.map(|stat| stat.comm),
    })
}

/// `root` followed by its descendants, bounded so that a runaway process tree
/// cannot turn this into an expensive scan.
pub(super) fn process_tree(root: u32) -> Vec<u32> {
    let mut pids = vec![root];
    let mut next = 0;
    while next < pids.len() && pids.len() < MAX_TREE_PROCESSES {
        let pid = pids[next];
        next += 1;
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{pid}/task")) else {
            continue;
        };
        for task in tasks.flatten().take(MAX_TREE_THREADS) {
            let Ok(children) = std::fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            pids.extend(
                children
                    .split_whitespace()
                    .filter_map(|child| child.parse::<u32>().ok()),
            );
        }
    }
    pids.truncate(MAX_TREE_PROCESSES);
    pids
}

fn all_pids() -> Vec<u32> {
    std::fs::read_dir("/proc")
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.parse().ok())
        .collect()
}

pub fn foreground_process_group_id(child_pid: u32) -> Option<u32> {
    read_proc_stat(child_pid)?.foreground_group()
}

pub fn foreground_process_group_id_for_tty_fd(fd: RawFd) -> Option<u32> {
    let pgid = unsafe { libc::tcgetpgrp(fd) };
    (pgid > 0).then_some(pgid as u32)
}

fn process_argv(pid: u32) -> Option<Vec<String>> {
    let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    if bytes.is_empty() {
        return None;
    }
    let parts: Vec<String> = bytes
        .split(|&b| b == 0)
        .filter(|part| !part.is_empty())
        .map(|part| String::from_utf8_lossy(part).into_owned())
        .collect();
    (!parts.is_empty()).then_some(parts)
}

/// Get the current working directory of a process.
/// Uses /proc/<pid>/cwd symlink.
pub fn process_cwd(pid: u32) -> Option<PathBuf> {
    if pid == 0 {
        return None;
    }
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// Processes in the session led by a pane's shell. The shell may already be
/// gone, but its PID cannot be reused while its session has members.
pub fn session_processes(shell_pid: u32) -> Vec<u32> {
    if shell_pid == 0 {
        return Vec::new();
    }
    all_pids()
        .into_iter()
        .filter(|pid| read_proc_stat(*pid).is_some_and(|stat| stat.session == shell_pid as i32))
        .collect()
}

pub fn signal_processes(pids: &[u32], signal: Signal) {
    let sig = match signal {
        Signal::Hangup => libc::SIGHUP,
        Signal::Terminate => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };

    for &pid in pids {
        if pid == 0 {
            continue;
        }
        unsafe {
            libc::kill(pid as i32, sig);
        }
    }
}

pub fn process_exists(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let result = unsafe { libc::kill(pid as i32, 0) };
    let present =
        result == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM);
    // A zombie runs no code and only waits for its parent.
    present && !read_proc_stat(pid).is_some_and(|stat| matches!(stat.state, 'Z' | 'X'))
}

pub fn write_clipboard(bytes: &[u8]) -> bool {
    for command in clipboard_commands() {
        if run_clipboard_command(&command, bytes) {
            return true;
        }
    }
    false
}

pub fn open_url(url: &str) -> std::io::Result<()> {
    super::spawn_and_reap(
        Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null()),
    )
}

/// Clipboard image types gmux can bridge, most faithful first.
const IMAGE_TYPES: [(&str, &str); 6] = [
    ("image/png", "png"),
    ("image/jpeg", "jpg"),
    ("image/jpg", "jpg"),
    ("image/gif", "gif"),
    ("image/webp", "webp"),
    ("image/bmp", "bmp"),
];

pub fn read_clipboard_image() -> Option<ClipboardImage> {
    let deadline = Instant::now() + helper_process::TIMEOUT;
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some().then(|| {
        read_clipboard_image_with(
            "wl-paste",
            &["--list-types"],
            |mime| vec!["--type", mime],
            deadline,
            |program| Command::new(program),
        )
    });
    wayland.flatten().or_else(|| {
        std::env::var_os("DISPLAY")?;
        read_clipboard_image_with(
            "xclip",
            &["-selection", "clipboard", "-t", "TARGETS", "-o"],
            |mime| vec!["-selection", "clipboard", "-t", mime, "-o"],
            deadline,
            |program| Command::new(program),
        )
    })
}

fn read_clipboard_image_with(
    program: &str,
    list_args: &[&str],
    read_args: impl Fn(&'static str) -> Vec<&'static str>,
    deadline: Instant,
    mut command: impl FnMut(&str) -> Command,
) -> Option<ClipboardImage> {
    const MAX_TYPE_LIST: usize = 64 * 1024;
    // Input typed after the paste waits for this answer.
    const LIST_TIMEOUT: Duration = Duration::from_secs(1);

    let mut list = command(program);
    list.args(list_args);
    let types = helper_process::run(
        list,
        &[],
        MAX_TYPE_LIST,
        deadline.min(Instant::now() + LIST_TIMEOUT),
    )
    .ok()?;
    let types = String::from_utf8_lossy(&types);
    let (mime, extension) = IMAGE_TYPES
        .into_iter()
        .find(|(mime, _)| types.lines().any(|line| line.trim() == *mime))?;

    let mut read = command(program);
    read.args(read_args(mime));
    let bytes = helper_process::run(
        read,
        &[],
        crate::protocol::MAX_CLIPBOARD_IMAGE_PAYLOAD,
        deadline,
    )
    .ok()?;
    (!bytes.is_empty()).then_some(ClipboardImage { bytes, extension })
}

/// Show a native desktop notification through libnotify's command-line helper.
pub fn show_desktop_notification(title: &str, body: Option<&str>) -> std::io::Result<bool> {
    show_desktop_notification_with_command(title, body, |program| Command::new(program))
}

fn show_desktop_notification_with_command(
    title: &str,
    body: Option<&str>,
    mut command: impl FnMut(&str) -> Command,
) -> std::io::Result<bool> {
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return Ok(false);
    }

    let mut cmd = command("notify-send");
    cmd.arg("--").arg(title);
    if let Some(body) = body.filter(|body| !body.is_empty()) {
        cmd.arg(body);
    }
    run_notification_command(cmd)
}

fn run_notification_command(command: Command) -> std::io::Result<bool> {
    let deadline = Instant::now() + helper_process::TIMEOUT;
    match helper_process::run(command, &[], 0, deadline) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn clipboard_commands() -> Vec<ClipboardCommand> {
    let mut commands = Vec::new();

    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        commands.push(ClipboardCommand {
            program: "wl-copy",
            args: &["--type", "text/plain;charset=utf-8"],
        });
    }

    if std::env::var_os("DISPLAY").is_some() {
        commands.push(ClipboardCommand {
            program: "xclip",
            args: &["-selection", "clipboard", "-in"],
        });
        commands.push(ClipboardCommand {
            program: "xsel",
            args: &["--clipboard", "--input"],
        });
    }

    commands
}

fn run_clipboard_command(command: &ClipboardCommand, bytes: &[u8]) -> bool {
    let mut helper = Command::new(command.program);
    helper.args(command.args);
    let deadline = Instant::now() + helper_process::TIMEOUT;
    helper_process::run(helper, bytes, 0, deadline).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;
    use std::sync::Mutex;

    fn env_lock() -> &'static Mutex<()> {
        crate::test_support::env_lock()
    }

    #[test]
    fn running_child_gets_the_requested_soft_nofile_limit() {
        let mut child = Command::new("sh")
            .args(["-c", "read _; ulimit -Sn"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();

        set_process_soft_nofile_limit(child.id(), 123).unwrap();
        child.stdin.take().unwrap().write_all(b"\n").unwrap();

        let output = child.wait_with_output().unwrap();
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "123");
    }

    #[test]
    fn proc_stat_parses_comm_with_spaces_and_parens() {
        let stat = parse_proc_stat(
            "42 (a) b (c)) S 1 40 39 34816 41 4194560 1 0 0 0 0 0 0 0 20 0 1 0 987654 1 2",
        )
        .expect("stat line should parse");
        assert_eq!(stat.comm, "a) b (c)");
        assert_eq!(stat.state, 'S');
        assert_eq!(stat.pgrp, 40);
        assert_eq!(stat.session, 39);
        assert_eq!(stat.tpgid, 41);
        assert_eq!(stat.start_time, 987654);
    }

    #[test]
    fn process_tree_reaches_children_of_other_threads() {
        let (pid_tx, pid_rx) = std::sync::mpsc::channel();
        let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
        let owner = std::thread::spawn(move || {
            let mut child = Command::new("sleep").arg("30").spawn().unwrap();
            pid_tx.send(child.id()).unwrap();
            let _ = stop_rx.recv();
            let _ = child.kill();
            let _ = child.wait();
        });
        let child = pid_rx.recv().unwrap();
        // Unrelated tests share this process, so only a miss of our own child
        // on a small tree is meaningful.
        let task_dir = format!("/proc/{}/task", std::process::id());
        if std::fs::read_dir(task_dir).unwrap().count() < MAX_TREE_THREADS {
            assert!(process_tree(std::process::id()).contains(&child));
        }
        drop(stop_tx);
        owner.join().unwrap();
    }

    #[test]
    fn clipboard_commands_prefer_wayland_when_available() {
        let _guard = env_lock().lock().unwrap();
        unsafe {
            std::env::set_var("WAYLAND_DISPLAY", "wayland-0");
            std::env::remove_var("DISPLAY");
        }
        let commands = clipboard_commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].program, "wl-copy");
    }

    #[test]
    fn clipboard_commands_include_x11_fallbacks() {
        let _guard = env_lock().lock().unwrap();
        unsafe {
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::set_var("DISPLAY", ":0");
        }
        let commands = clipboard_commands();
        assert_eq!(commands.len(), 2);
        assert_eq!(commands[0].program, "xclip");
        assert_eq!(commands[1].program, "xsel");
    }

    /// Reads an image through a shell script that stands in for `wl-paste`.
    fn read_image_with_script(script: &str) -> (Option<ClipboardImage>, usize) {
        let mut runs = 0;
        let image = read_clipboard_image_with(
            "wl-paste",
            &["--list-types"],
            |mime| vec!["--type", mime],
            Instant::now() + helper_process::TIMEOUT,
            |program| {
                runs += 1;
                let mut command = Command::new("sh");
                command.arg("-c").arg(script).arg(program);
                command
            },
        );
        (image, runs)
    }

    #[test]
    fn clipboard_image_reads_only_the_best_listed_type() {
        let (image, runs) = read_image_with_script(
            r#"case "$1" in
                --list-types) printf 'text/plain\nimage/webp\nimage/jpeg\n' ;;
                *) printf 'read %s' "$2" ;;
            esac"#,
        );
        assert_eq!(
            image,
            Some(ClipboardImage {
                bytes: b"read image/jpeg".to_vec(),
                extension: "jpg",
            })
        );
        assert_eq!(runs, 2);
    }

    #[test]
    fn clipboard_without_an_image_starts_one_helper() {
        let (image, runs) = read_image_with_script("printf 'text/plain\nUTF8_STRING\n'");
        assert_eq!(image, None);
        assert_eq!(runs, 1);
    }

    #[test]
    fn desktop_notification_separates_option_like_titles() {
        let _guard = env_lock().lock().unwrap();
        unsafe {
            std::env::remove_var("WAYLAND_DISPLAY");
            std::env::set_var("DISPLAY", ":0");
        }

        let path =
            std::env::temp_dir().join(format!("gmux-notify-send-args-{}", std::process::id()));
        let script = "printf '%s\\n' \"$@\" > \"$GMUX_NOTIFY_ARGS\"";
        let shown = show_desktop_notification_with_command("-danger", Some("body"), |_| {
            let mut cmd = Command::new("sh");
            cmd.arg("-c")
                .arg(script)
                .arg("notify-send")
                .env("GMUX_NOTIFY_ARGS", &path);
            cmd
        })
        .expect("notification command should run");

        assert!(shown);
        let args = std::fs::read_to_string(&path).expect("args file");
        let _ = std::fs::remove_file(&path);
        assert_eq!(args, "--\n-danger\nbody\n");
    }
}
