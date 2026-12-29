#![cfg(not(target_os = "macos"))]

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};
use support::{
    cleanup_test_base, register_runtime_dir, register_spawned_gmux_pid,
    unregister_spawned_gmux_pid, TEST_PROTOCOL_VERSION,
};

fn unique_test_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    PathBuf::from(format!("/tmp/hcli-{}-{nanos}", std::process::id()))
}

struct SpawnedGmux {
    _master: Box<dyn MasterPty + Send>,
    child: Box<dyn Child + Send + Sync>,
}

struct SpawnedServerProcess {
    child: std::process::Child,
}

impl Drop for SpawnedServerProcess {
    fn drop(&mut self) {
        let pid = self.child.id();
        let _ = self.child.kill();
        let _ = self.child.wait();
        unregister_spawned_gmux_pid(Some(pid));
    }
}

impl Drop for SpawnedGmux {
    fn drop(&mut self) {
        let pid = self.child.process_id();
        let _ = self.child.kill();

        if let Some(pid) = pid {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                let mut status = 0;
                let result =
                    unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
                if result == pid as libc::pid_t || result == -1 {
                    break;
                }
                thread::sleep(Duration::from_millis(20));
            }

            unregister_spawned_gmux_pid(Some(pid));
        }
    }
}

fn cleanup_spawned_gmux(spawned: SpawnedGmux, base: PathBuf) {
    drop(spawned);
    cleanup_test_base(&base);
}

fn wait_for_socket(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if path.exists() && std::os::unix::net::UnixStream::connect(path).is_ok() {
            return;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("socket did not appear at {}", path.display());
}

fn spawn_gmux(config_home: &Path, runtime_dir: &Path, socket_path: &Path) -> SpawnedGmux {
    spawn_gmux_with_config(
        config_home,
        runtime_dir,
        socket_path,
        None,
        "onboarding = false\n",
    )
}

fn spawn_gmux_with_pane_history(
    config_home: &Path,
    runtime_dir: &Path,
    socket_path: &Path,
) -> SpawnedGmux {
    spawn_gmux_with_config(
        config_home,
        runtime_dir,
        socket_path,
        None,
        "onboarding = false\n[experimental]\npane_history = true\n",
    )
}

fn app_dir_name() -> &'static str {
    if cfg!(debug_assertions) {
        "gmux-dev"
    } else {
        "gmux"
    }
}

fn named_session_socket(config_home: &Path, session: &str) -> PathBuf {
    config_home
        .join(app_dir_name())
        .join("sessions")
        .join(session)
        .join("gmux.sock")
}

fn spawn_named_server(
    config_home: &Path,
    runtime_dir: &Path,
    session: &str,
) -> SpawnedServerProcess {
    fs::create_dir_all(config_home.join(app_dir_name())).unwrap();
    fs::create_dir_all(runtime_dir).unwrap();
    register_runtime_dir(runtime_dir);
    fs::write(
        config_home.join(app_dir_name()).join("config.toml"),
        "onboarding = false\n",
    )
    .unwrap();

    let mut command = Command::new(env!("CARGO_BIN_EXE_gmux"));
    command
        .args(["--session", session, "server"])
        .env("XDG_CONFIG_HOME", config_home)
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env_remove("GMUX_SOCKET_PATH")
        .env_remove("GMUX_CLIENT_SOCKET_PATH")
        .env_remove("GMUX_ENV")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());

    let child = command.spawn().unwrap();
    register_spawned_gmux_pid(Some(child.id()));
    SpawnedServerProcess { child }
}

fn run_named_cli(config_home: &Path, runtime_dir: &Path, args: &[&str]) -> std::process::Output {
    run_named_cli_with_socket_override(config_home, runtime_dir, args, None)
}

fn run_named_cli_with_socket_override(
    config_home: &Path,
    runtime_dir: &Path,
    args: &[&str],
    socket_override: Option<&Path>,
) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gmux"));
    command
        .args(args)
        .env("XDG_CONFIG_HOME", config_home)
        .env("XDG_RUNTIME_DIR", runtime_dir)
        .env_remove("GMUX_CLIENT_SOCKET_PATH")
        .env_remove("GMUX_ENV");
    if let Some(socket_override) = socket_override {
        command.env("GMUX_SOCKET_PATH", socket_override);
    } else {
        command.env_remove("GMUX_SOCKET_PATH");
    }
    command.output().unwrap()
}

fn run_named_cli_json(config_home: &Path, runtime_dir: &Path, args: &[&str]) -> serde_json::Value {
    let output = run_named_cli(config_home, runtime_dir, args);
    assert!(
        output.status.success(),
        "command failed: gmux {}\nstatus: {:?}\nstderr: {}\nstdout: {}",
        args.join(" "),
        output.status.code(),
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn spawn_gmux_with_config(
    config_home: &Path,
    runtime_dir: &Path,
    socket_path: &Path,
    path_override: Option<&Path>,
    config_toml: &str,
) -> SpawnedGmux {
    fs::create_dir_all(config_home.join(app_dir_name())).unwrap();
    fs::create_dir_all(runtime_dir).unwrap();
    register_runtime_dir(runtime_dir);
    fs::write(
        config_home.join(app_dir_name()).join("config.toml"),
        config_toml,
    )
    .unwrap();

    let pair = native_pty_system()
        .openpty(PtySize {
            rows: 24,
            cols: 80,
            pixel_width: 0,
            pixel_height: 0,
        })
        .unwrap();

    let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_gmux"));
    cmd.arg("server");
    cmd.env("XDG_CONFIG_HOME", config_home);
    cmd.env("XDG_RUNTIME_DIR", runtime_dir);
    cmd.env("GMUX_SOCKET_PATH", socket_path);
    cmd.env_remove("GMUX_CLIENT_SOCKET_PATH");
    cmd.env("SHELL", "/bin/sh");
    cmd.env_remove("GMUX_ENV");
    if let Some(path) = path_override {
        cmd.env("PATH", path);
    }

    let child = pair.slave.spawn_command(cmd).unwrap();
    register_spawned_gmux_pid(child.process_id());
    SpawnedGmux {
        _master: pair.master,
        child,
    }
}

fn run_cli(socket_path: &Path, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_gmux"));
    command.args(args);
    command.env("GMUX_SOCKET_PATH", socket_path);
    command.output().unwrap()
}

fn run_cli_json(socket_path: &Path, args: &[&str]) -> serde_json::Value {
    let output = run_cli(socket_path, args);
    parse_cli_json_output(args, output)
}

fn parse_cli_json_output(args: &[&str], output: std::process::Output) -> serde_json::Value {
    assert!(
        output.status.success(),
        "command failed: gmux {}\nstatus: {:?}\nstderr: {}\nstdout: {}",
        args.join(" "),
        output.status.code(),
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );

    serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "failed to parse JSON response for `gmux {}`: {}\nstdout: {}\nstderr: {}",
            args.join(" "),
            err,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn wait_until(timeout: Duration, interval: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return true;
        }
        thread::sleep(interval);
    }
    false
}

fn pane_read_recent_contains(socket_path: &Path, pane_id: &str, expected: &str) -> bool {
    let output = run_cli(
        socket_path,
        &["pane", "read", pane_id, "--source", "recent"],
    );
    if !output.status.success() {
        return false;
    }
    String::from_utf8_lossy(&output.stdout).contains(expected)
}

fn process_exists(pid: u32) -> bool {
    let result = unsafe { libc::kill(pid as i32, 0) };
    if result == 0 {
        true
    } else {
        std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !process_exists(pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(25));
    }
    !process_exists(pid)
}

fn wait_for_pid_file(pid_file: &Path, timeout: Duration) -> Result<u32, String> {
    const STABLE_PID_CONTENT_WINDOW: Duration = Duration::from_millis(250);

    let deadline = Instant::now() + timeout;
    let mut last_contents = String::new();
    let mut stable_candidate: Option<(String, u32, Instant)> = None;

    while Instant::now() < deadline {
        if let Ok(contents) = fs::read_to_string(pid_file) {
            let trimmed = contents.trim().to_string();
            last_contents = contents;

            if let Ok(pid) = trimmed.parse::<u32>() {
                match &stable_candidate {
                    Some((candidate_text, candidate_pid, stable_since))
                        if candidate_text == &trimmed && *candidate_pid == pid =>
                    {
                        if stable_since.elapsed() >= STABLE_PID_CONTENT_WINDOW {
                            return Ok(pid);
                        }
                    }
                    _ => {
                        stable_candidate = Some((trimmed, pid, Instant::now()));
                    }
                }
            } else {
                stable_candidate = None;
            }
        }

        thread::sleep(Duration::from_millis(25));
    }

    Err(format!(
        "pid file {} did not contain stable parseable pid before timeout; last contents={:?}",
        pid_file.display(),
        last_contents
    ))
}

#[test]
fn wait_for_pid_file_retries_until_pid_is_written() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let pid_file = base.join("delayed.pid");
    fs::write(&pid_file, "").unwrap();

    let writer = thread::spawn({
        let pid_file = pid_file.clone();
        move || {
            thread::sleep(Duration::from_millis(100));
            fs::write(pid_file, "424242\n").unwrap();
        }
    });

    let pid = wait_for_pid_file(&pid_file, Duration::from_secs(2)).unwrap();
    assert_eq!(pid, 424242);

    writer.join().unwrap();
    cleanup_test_base(&base);
}

#[test]
fn wait_for_pid_file_errors_when_file_never_contains_pid() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let pid_file = base.join("empty.pid");
    fs::write(&pid_file, "").unwrap();

    let err = wait_for_pid_file(&pid_file, Duration::from_millis(150)).unwrap_err();
    assert!(
        err.contains("did not contain stable parseable pid"),
        "unexpected error: {err}"
    );

    cleanup_test_base(&base);
}

#[test]
fn wait_for_pid_file_rejects_unparseable_partial_write_until_stable_contents() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let pid_file = base.join("partial-race.pid");
    fs::write(&pid_file, "").unwrap();

    let writer = thread::spawn({
        let pid_file = pid_file.clone();
        move || {
            thread::sleep(Duration::from_millis(40));
            fs::write(&pid_file, "pid=").unwrap();
            thread::sleep(Duration::from_millis(40));
            fs::write(&pid_file, "pid=424242").unwrap();
            thread::sleep(Duration::from_millis(40));
            fs::write(&pid_file, "424242\n").unwrap();
        }
    });

    let start = Instant::now();
    let pid = wait_for_pid_file(&pid_file, Duration::from_secs(2)).unwrap();
    assert_eq!(pid, 424242);
    assert!(
        start.elapsed() >= Duration::from_millis(300),
        "helper should wait for stable complete contents, elapsed={:?}",
        start.elapsed()
    );

    writer.join().unwrap();
    cleanup_test_base(&base);
}

fn send_request(socket_path: &Path, json: &str) -> serde_json::Value {
    let mut stream = UnixStream::connect(socket_path).unwrap();
    stream.write_all(json.as_bytes()).unwrap();
    stream.write_all(b"\n").unwrap();
    stream.flush().unwrap();

    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

fn send_json_request(socket_path: &Path, request: serde_json::Value) -> serde_json::Value {
    send_request(socket_path, &request.to_string())
}

fn create_tab_api(
    socket_path: &Path,
    cwd: Option<&Path>,
    label: Option<&str>,
    focus: bool,
) -> serde_json::Value {
    let mut params = serde_json::Map::new();
    if let Some(cwd) = cwd {
        params.insert("cwd".to_string(), cwd.display().to_string().into());
    }
    if let Some(label) = label {
        params.insert("label".to_string(), label.to_string().into());
    }
    params.insert("focus".to_string(), focus.into());
    send_json_request(
        socket_path,
        serde_json::json!({
            "id": "test_tab_create",
            "method": "tab.create",
            "params": params,
        }),
    )
}

fn list_tabs_api(socket_path: &Path) -> serde_json::Value {
    send_json_request(
        socket_path,
        serde_json::json!({
            "id": "test_tab_list",
            "method": "tab.list",
            "params": {},
        }),
    )
}

fn focus_tab_api(socket_path: &Path, tab_id: &str) -> serde_json::Value {
    send_json_request(
        socket_path,
        serde_json::json!({
            "id": "test_tab_focus",
            "method": "tab.focus",
            "params": { "tab_id": tab_id },
        }),
    )
}

fn rename_tab_api(socket_path: &Path, tab_id: &str, label: &str) -> serde_json::Value {
    send_json_request(
        socket_path,
        serde_json::json!({
            "id": "test_tab_rename",
            "method": "tab.rename",
            "params": { "tab_id": tab_id, "label": label },
        }),
    )
}

fn close_session_api(socket_path: &Path) -> serde_json::Value {
    let panes = send_json_request(
        socket_path,
        serde_json::json!({
            "id": "test_session_panes",
            "method": "pane.list",
            "params": {},
        }),
    );
    if let Some(panes) = panes["result"]["panes"].as_array() {
        let mut pane_ids: Vec<_> = panes
            .iter()
            .filter_map(|pane| pane["pane_id"].as_str().map(str::to_string))
            .collect();
        pane_ids.reverse();
        for pane_id in pane_ids {
            let _ = send_json_request(
                socket_path,
                serde_json::json!({
                    "id": "test_session_close",
                    "method": "pane.close",
                    "params": { "pane_id": pane_id },
                }),
            );
        }
    }
    serde_json::json!({
        "id": "test_session_close",
        "result": { "type": "ok" },
    })
}

#[test]
fn pane_run_sends_one_send_input_request_with_enter_key() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let socket_path = base.join("gmux.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();

    let server = thread::spawn(move || {
        let (mut first_stream, _) = listener.accept().unwrap();
        let mut first_line = String::new();
        let mut first_reader = BufReader::new(first_stream.try_clone().unwrap());
        first_reader.read_line(&mut first_line).unwrap();
        first_stream
            .write_all(br#"{"id":"cli:request","result":{"type":"ok"}}"#)
            .unwrap();
        first_stream.write_all(b"\n").unwrap();
        first_stream.flush().unwrap();

        let mut second_line = None;
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + Duration::from_millis(250);
        while Instant::now() < deadline {
            match listener.accept() {
                Ok((mut second_stream, _)) => {
                    let mut line = String::new();
                    let mut reader = BufReader::new(second_stream.try_clone().unwrap());
                    reader.read_line(&mut line).unwrap();
                    second_stream
                        .write_all(br#"{"id":"cli:request","result":{"type":"ok"}}"#)
                        .unwrap();
                    second_stream.write_all(b"\n").unwrap();
                    second_stream.flush().unwrap();
                    second_line = Some(line);
                    break;
                }
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                }
                Err(err) => panic!("second accept failed: {err}"),
            }
        }

        (first_line, second_line)
    });

    let run = run_cli(&socket_path, &["pane", "run", "1-1", "echo hello"]);
    assert!(
        run.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );

    let (first_line, second_line) = server.join().unwrap();
    let first_request: serde_json::Value = serde_json::from_str(&first_line).unwrap();
    assert_eq!(first_request["method"], "pane.send_input");
    assert_eq!(first_request["params"]["pane_id"], "1-1");
    assert_eq!(first_request["params"]["text"], "echo hello");
    assert_eq!(
        first_request["params"]["keys"],
        serde_json::json!(["Enter"])
    );
    assert!(
        second_line.is_none(),
        "pane run sent an unexpected second request: {:?}",
        second_line
    );

    cleanup_test_base(&base);
}

#[test]
fn pane_report_metadata_is_not_public_cli() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let socket_path = base.join("missing.sock");

    let run = run_cli(
        &socket_path,
        &[
            "pane",
            "report-metadata",
            "1-1",
            "--source",
            "user:claude-title",
            "--agent",
            "claude",
            "--title",
            "Refactor auth",
            "--display-agent",
            "Claude auth",
            "--custom-status",
            "middleware",
            "--state-label",
            "working=deep in the mines",
            "--ttl-ms",
            "3600000",
        ],
    );
    assert_eq!(
        run.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );
    assert!(
        String::from_utf8_lossy(&run.stderr).contains("gmux pane commands:"),
        "stderr: {}",
        String::from_utf8_lossy(&run.stderr)
    );

    cleanup_test_base(&base);
}

#[test]
fn help_commands_exit_successfully() {
    let help_cases: &[&[&str]] = &[
        &["-h"],
        &["--help"],
        &["status", "-h"],
        &["server", "-h"],
        &["tab", "-h"],
        &["pane", "-h"],
        &["wait", "-h"],
        &["session", "-h"],
        &["session", "attach", "-h"],
        &["session", "rename", "-h"],
        &["new", "-h"],
        &["attach", "-h"],
        &["ls", "-h"],
        &["kill-session", "-h"],
        &["list-tabs", "-h"],
        &["new-tab", "-h"],
        &["select-tab", "-h"],
        &["rename-tab", "-h"],
        &["kill-tab", "-h"],
        &["capture-pane", "-h"],
        &["select-pane", "-h"],
        &["resize-pane", "-h"],
        &["send-text", "-h"],
        &["send-keys", "-h"],
        &["split-pane", "--help"],
        &["kill-pane", "-h"],
        &["detach", "-h"],
        &["pane", "read", "--help"],
        &["pane", "swap", "help"],
        &["join-pane", "--help"],
        &["wait", "output", "p_1", "--help"],
    ];

    for args in help_cases {
        let output = Command::new(env!("CARGO_BIN_EXE_gmux"))
            .args(*args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "gmux {} failed: status={:?} stdout={} stderr={}",
            args.join(" "),
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!output.stdout.is_empty(), "gmux {}", args.join(" "));
        assert!(output.stderr.is_empty(), "gmux {}", args.join(" "));
    }
}

#[test]
fn typing_mistakes_exit_with_two_and_report_on_stderr() {
    for args in [
        &["pane", "read", "p_1", "--nope"][..],
        &["pane", "read", "p_1", "--source", "nope"],
        &["capture-pane", "-t", "p_1", "-S", "many"],
        &["kill-pane", "--nope"],
        &["list-tabs", "extra"],
        &["select-layout", "nope"],
        &["swap-pane"],
        &["pane", "nope"],
        &["nope"],
        &["--nope"],
        &["--no-session", "ls"],
    ] {
        let output = run_cli(Path::new("/nonexistent/gmux.sock"), args);
        let line = args.join(" ");
        assert_eq!(output.status.code(), Some(2), "gmux {line}");
        assert!(output.stdout.is_empty(), "gmux {line}");
        assert!(!output.stderr.is_empty(), "gmux {line}");
    }
}

#[test]
fn arrange_commands_work() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");
    let gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let cli = |line: &str| run_cli_json(&socket_path, &line.split(' ').collect::<Vec<_>>());
    let tabs = || {
        cli("tab list")["result"]["tabs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tab| tab["label"].as_str().unwrap().to_string())
            .collect::<Vec<_>>()
    };

    create_tab_api(&socket_path, Some(&base), Some("work"), true);
    cli("split-pane -t p_1 -h");
    assert_eq!(cli("last-pane")["result"]["pane"]["pane_id"], "p_1");
    assert_eq!(cli("resize-pane -Z")["result"]["tab"]["zoomed"], true);
    assert_eq!(cli("pane zoom --off")["result"]["tab"]["zoomed"], false);
    cli("swap-pane -t p_2");
    cli("select-layout tiled");
    assert_eq!(
        cli("synchronize-panes on")["result"]["tab"]["synchronized"],
        true
    );

    let broken = cli("break-pane -s p_2 -n logs");
    assert_eq!(broken["result"]["tab"]["label"], "logs");
    assert_eq!(tabs(), ["work", "logs"]);
    assert_eq!(cli("last-tab")["result"]["tab"]["tab_id"], "t_1");
    cli("move-tab -s t_2 -t 1");
    assert_eq!(tabs(), ["logs", "work"]);
    let joined = cli("join-pane -s p_2 -t p_1 -h -d");
    assert_eq!(joined["result"]["tab"]["pane_count"], 2);
    assert_eq!(tabs(), ["work"]);

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn paste_buffer_commands_work() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");
    let gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let stdout = |args: &[&str]| {
        let output = run_cli(&socket_path, args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    };

    assert_eq!(
        run_cli(&socket_path, &["show-buffer"]).status.code(),
        Some(1)
    );
    stdout(&["set-buffer", "-b", "cmd", "echo", "$((40+2))-pasted"]);
    stdout(&["buffer", "set", "a\nb"]);
    assert_eq!(stdout(&["show-buffer"]), "a\nb");
    assert_eq!(
        stdout(&["buffer", "show", "--buffer=cmd"]),
        "echo $((40+2))-pasted"
    );
    stdout(&["delete-buffer"]);
    let listed: serde_json::Value = serde_json::from_str(&stdout(&["list-buffers"])).unwrap();
    let listed = listed["result"]["buffers"].as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["name"], "cmd");

    create_tab_api(&socket_path, Some(&base), None, true);
    stdout(&["paste-buffer", "-t", "p_1"]);
    stdout(&["send-keys", "Enter"]);
    stdout(&[
        "wait",
        "output",
        "p_1",
        "--match",
        "42-pasted",
        "--timeout",
        "5000",
    ]);

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn root_help_hides_explicit_client_command() {
    let output = Command::new(env!("CARGO_BIN_EXE_gmux"))
        .arg("--help")
        .output()
        .unwrap();

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        !stdout.contains("gmux client"),
        "root help should not advertise the internal client command: {stdout}"
    );
}

#[test]
fn session_rename_cli_moves_stopped_named_session() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let old_dir = config_home
        .join(app_dir_name())
        .join("sessions")
        .join("work");
    fs::create_dir_all(&old_dir).unwrap();
    fs::write(old_dir.join("state.json"), "{}").unwrap();

    let output = run_named_cli(
        &config_home,
        &runtime_dir,
        &["session", "rename", "work", "api", "--json"],
    );

    assert!(
        output.status.success(),
        "session rename failed: status={:?} stdout={} stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["renamed"], true);
    assert_eq!(json["from"], "work");
    assert_eq!(json["session"]["name"], "api");
    assert!(!old_dir.exists());
    assert!(config_home
        .join(app_dir_name())
        .join("sessions")
        .join("api")
        .join("state.json")
        .exists());

    cleanup_test_base(&base);
}

#[test]
fn session_delete_default_cli_removes_state_but_keeps_config() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let default_dir = config_home.join(app_dir_name());
    fs::create_dir_all(&default_dir).unwrap();
    fs::write(default_dir.join("session.json"), "{}").unwrap();
    fs::write(default_dir.join("session-history.json"), "{}").unwrap();
    fs::write(default_dir.join("config.toml"), "onboarding = false\n").unwrap();
    fs::write(default_dir.join("gmux.log"), "keep").unwrap();

    let output = run_named_cli(
        &config_home,
        &runtime_dir,
        &["session", "delete", "default", "--json"],
    );

    assert!(
        output.status.success(),
        "session delete default failed: status={:?} stdout={} stderr={}",
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["deleted"], true);
    assert_eq!(json["session"]["name"], "default");
    assert!(!default_dir.join("session.json").exists());
    assert!(!default_dir.join("session-history.json").exists());
    assert!(default_dir.join("config.toml").exists());
    assert!(default_dir.join("gmux.log").exists());

    cleanup_test_base(&base);
}

#[test]
fn config_reset_keys_removes_only_keybinding_sections() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let config_dir = config_home.join(app_dir_name());
    let config_path = config_dir.join("config.toml");
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(
        &config_path,
        "onboarding = false\n\n[keys]\nprefix = \"ctrl+a\"\n\n[theme]\nname = \"nord\"\n",
    )
    .unwrap();

    let output = run_named_cli(&config_home, &runtime_dir, &["config", "reset-keys"]);

    assert!(
        output.status.success(),
        "config reset-keys failed: stdout={} stderr={}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let updated = fs::read_to_string(&config_path).unwrap();
    assert!(!updated.contains("[keys]"), "{updated}");
    assert!(updated.contains("onboarding = false"), "{updated}");
    assert!(updated.contains("[theme]"), "{updated}");

    cleanup_test_base(&base);
}

#[test]
fn explicit_client_command_respects_nested_guard() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();

    let output = Command::new(env!("CARGO_BIN_EXE_gmux"))
        .arg("client")
        .env("GMUX_ENV", "1")
        .env("XDG_CONFIG_HOME", &base)
        .env_remove("GMUX_CONFIG_PATH")
        .output()
        .unwrap();

    cleanup_test_base(&base);

    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("nested gmux is disabled by default"),
        "client should fail at the nested guard before connecting: {stderr}"
    );
}

#[test]
fn removed_show_changelog_flag_fails_before_nested_guard() {
    let output = Command::new(env!("CARGO_BIN_EXE_gmux"))
        .arg("--show-changelog")
        .env("GMUX_ENV", "1")
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown option: --show-changelog"),
        "stderr: {stderr}"
    );
    assert!(
        !stderr.contains("nested gmux"),
        "unknown flag should be rejected before nested guard: {stderr}"
    );
}

#[test]
fn named_sessions_use_separate_servers_and_tab_state() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");

    let alpha = spawn_named_server(&config_home, &runtime_dir, "alpha");
    let beta = spawn_named_server(&config_home, &runtime_dir, "beta");

    wait_for_socket(
        &named_session_socket(&config_home, "alpha"),
        Duration::from_secs(5),
    );
    wait_for_socket(
        &named_session_socket(&config_home, "beta"),
        Duration::from_secs(5),
    );

    let alpha_tab = create_tab_api(
        &named_session_socket(&config_home, "alpha"),
        None,
        Some("alpha-tab"),
        true,
    );
    let beta_tab = create_tab_api(
        &named_session_socket(&config_home, "beta"),
        None,
        Some("beta-tab"),
        true,
    );
    let alpha_tab_id = alpha_tab["result"]["tab"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();
    let beta_tab_id = beta_tab["result"]["tab"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();

    let alpha_list = run_named_cli_json(
        &config_home,
        &runtime_dir,
        &["--session", "alpha", "tab", "list"],
    );
    let beta_list = run_named_cli_json(
        &config_home,
        &runtime_dir,
        &["--session", "beta", "tab", "list"],
    );

    let alpha_tab_ids: Vec<_> = alpha_list["result"]["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tab| tab["tab_id"].as_str().unwrap())
        .collect();
    let beta_tab_ids: Vec<_> = beta_list["result"]["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tab| tab["tab_id"].as_str().unwrap())
        .collect();

    assert_eq!(alpha_tab_ids, vec![alpha_tab_id.as_str()]);
    assert_eq!(beta_tab_ids, vec![beta_tab_id.as_str()]);

    let beta_via_explicit_session = run_named_cli_with_socket_override(
        &config_home,
        &runtime_dir,
        &["--session", "beta", "tab", "list"],
        Some(&named_session_socket(&config_home, "alpha")),
    );
    assert!(
        beta_via_explicit_session.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&beta_via_explicit_session.stderr)
    );
    let beta_via_explicit_session: serde_json::Value =
        serde_json::from_slice(&beta_via_explicit_session.stdout).unwrap();
    let tab_ids_via_explicit: Vec<_> = beta_via_explicit_session["result"]["tabs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tab| tab["tab_id"].as_str().unwrap())
        .collect();
    assert_eq!(tab_ids_via_explicit, vec![beta_tab_id.as_str()]);

    let human_sessions = run_named_cli(&config_home, &runtime_dir, &["session", "list"]);
    assert!(human_sessions.status.success());
    let human_sessions = String::from_utf8_lossy(&human_sessions.stdout);
    assert!(human_sessions.contains("name"), "stdout: {human_sessions}");
    assert!(
        human_sessions.contains("status"),
        "stdout: {human_sessions}"
    );
    assert!(human_sessions.contains("alpha"), "stdout: {human_sessions}");
    assert!(
        human_sessions.contains("running"),
        "stdout: {human_sessions}"
    );
    assert!(
        human_sessions.contains("/sessions/beta"),
        "stdout: {human_sessions}"
    );

    let sessions = run_named_cli_json(&config_home, &runtime_dir, &["session", "list", "--json"]);
    let sessions = sessions["sessions"].as_array().unwrap();
    let default_session = sessions
        .iter()
        .find(|session| session["name"] == "default")
        .unwrap();
    let alpha_session = sessions
        .iter()
        .find(|session| session["name"] == "alpha")
        .unwrap();
    let beta_session = sessions
        .iter()
        .find(|session| session["name"] == "beta")
        .unwrap();
    assert_eq!(default_session["default"], true);
    assert_eq!(default_session["running"], false);
    assert_eq!(alpha_session["running"], true);
    assert_eq!(beta_session["running"], true);
    assert!(alpha_session["socket_path"]
        .as_str()
        .unwrap()
        .ends_with("/sessions/alpha/gmux.sock"));
    assert!(beta_session["session_dir"]
        .as_str()
        .unwrap()
        .ends_with("/sessions/beta"));

    let delete_running = run_named_cli(&config_home, &runtime_dir, &["session", "delete", "alpha"]);
    assert_eq!(delete_running.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&delete_running.stderr).contains("stop it before deleting"),
        "stderr: {}",
        String::from_utf8_lossy(&delete_running.stderr)
    );

    let delete_default = run_named_cli(
        &config_home,
        &runtime_dir,
        &["session", "delete", "default", "--json"],
    );
    assert!(delete_default.status.success());
    let delete_default_json: serde_json::Value =
        serde_json::from_slice(&delete_default.stdout).unwrap();
    assert_eq!(delete_default_json["deleted"], true);
    assert_eq!(delete_default_json["session"]["name"], "default");

    let stopped_alpha = run_named_cli_json(
        &config_home,
        &runtime_dir,
        &["session", "stop", "alpha", "--json"],
    );
    assert_eq!(stopped_alpha["stopped"], true);
    assert_eq!(stopped_alpha["session"]["running"], false);

    let deleted_alpha = run_named_cli_json(
        &config_home,
        &runtime_dir,
        &["session", "delete", "alpha", "--json"],
    );
    assert_eq!(deleted_alpha["deleted"], true);
    assert!(!config_home
        .join(app_dir_name())
        .join("sessions")
        .join("alpha")
        .exists());

    let _ = run_named_cli(&config_home, &runtime_dir, &["session", "stop", "beta"]);
    drop(alpha);
    drop(beta);
    cleanup_test_base(&base);
}

#[test]
fn integration_command_is_not_public_cli() {
    let base = unique_test_dir();
    let home_dir = base.join("home");
    fs::create_dir_all(&home_dir).unwrap();
    let runtime_dir = base.join("runtime");
    fs::create_dir_all(&runtime_dir).unwrap();
    register_runtime_dir(&runtime_dir);
    let missing_socket = runtime_dir.join("missing.sock");

    let output = Command::new(env!("CARGO_BIN_EXE_gmux"))
        .args(["integration", "status"])
        .env("GMUX_SOCKET_PATH", &missing_socket)
        .env("HOME", &home_dir)
        .output()
        .unwrap();

    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown command: integration"),
        "stderr: {stderr}"
    );

    cleanup_test_base(&base);
}

#[test]
fn status_commands_report_client_and_server_versions() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");

    let gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let full = run_cli(&socket_path, &["status"]);
    assert!(
        full.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&full.stderr)
    );
    let full_stdout = String::from_utf8_lossy(&full.stdout);
    assert!(full_stdout.contains("client:\n"), "stdout: {full_stdout}");
    assert!(
        full_stdout.contains(&format!("  version: {}", env!("CARGO_PKG_VERSION"))),
        "stdout: {full_stdout}"
    );
    assert!(
        full_stdout.contains(&format!("  protocol: {TEST_PROTOCOL_VERSION}")),
        "stdout: {full_stdout}"
    );
    assert!(full_stdout.contains("server:\n"), "stdout: {full_stdout}");
    assert!(
        full_stdout.contains("  status: running"),
        "stdout: {full_stdout}"
    );
    assert!(
        full_stdout.contains("  compatible: yes"),
        "stdout: {full_stdout}"
    );
    assert!(
        full_stdout.contains("  restart_needed: no"),
        "stdout: {full_stdout}"
    );
    assert!(
        full_stdout.contains(&socket_path.display().to_string()),
        "stdout: {full_stdout}"
    );

    let server = run_cli(&socket_path, &["status", "server"]);
    assert!(server.status.success());
    let server_stdout = String::from_utf8_lossy(&server.stdout);
    assert!(
        server_stdout.contains("status: running"),
        "stdout: {server_stdout}"
    );
    assert!(
        server_stdout.contains(&format!("version: {}", env!("CARGO_PKG_VERSION"))),
        "stdout: {server_stdout}"
    );
    assert!(
        server_stdout.contains(&format!("protocol: {TEST_PROTOCOL_VERSION}")),
        "stdout: {server_stdout}"
    );

    let client = run_cli(&socket_path, &["status", "client"]);
    assert!(client.status.success());
    let client_stdout = String::from_utf8_lossy(&client.stdout);
    assert!(
        client_stdout.contains(&format!("version: {}", env!("CARGO_PKG_VERSION"))),
        "stdout: {client_stdout}"
    );
    assert!(
        client_stdout.contains(&format!("protocol: {TEST_PROTOCOL_VERSION}")),
        "stdout: {client_stdout}"
    );
    assert!(
        client_stdout.contains("binary: "),
        "stdout: {client_stdout}"
    );

    let full_json = run_cli_json(&socket_path, &["status", "--json"]);
    assert_eq!(full_json["client"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(full_json["client"]["protocol"], TEST_PROTOCOL_VERSION);
    assert_eq!(full_json["server"]["status"], "running");
    assert_eq!(full_json["server"]["running"], true);
    assert_eq!(full_json["server"]["compatible"], true);
    assert_eq!(
        full_json["server"]["socket"],
        socket_path.display().to_string()
    );
    assert_eq!(full_json["server"]["restart_needed"], false);

    let server_json = run_cli_json(&socket_path, &["status", "server", "--json"]);
    assert_eq!(server_json["status"], "running");
    assert_eq!(server_json["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(server_json["protocol"], TEST_PROTOCOL_VERSION);
    assert_eq!(server_json["compatible"], true);

    let client_json = run_cli_json(&socket_path, &["status", "client", "--json"]);
    assert_eq!(client_json["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(client_json["protocol"], TEST_PROTOCOL_VERSION);
    assert!(client_json["binary"]
        .as_str()
        .is_some_and(|path| !path.is_empty()));

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn status_reports_not_running_when_server_socket_is_missing() {
    let base = unique_test_dir();
    let runtime_dir = base.join("runtime");
    fs::create_dir_all(&runtime_dir).unwrap();
    register_runtime_dir(&runtime_dir);
    let socket_path = runtime_dir.join("missing.sock");

    let status = run_cli(&socket_path, &["status"]);
    assert!(status.status.success());
    let stdout = String::from_utf8_lossy(&status.stdout);
    assert!(stdout.contains("  status: not running"), "stdout: {stdout}");
    assert!(stdout.contains("  restart_needed: no"), "stdout: {stdout}");
    assert!(
        stdout.contains(&socket_path.display().to_string()),
        "stdout: {stdout}"
    );

    let status_json = run_cli_json(&socket_path, &["status", "--json"]);
    assert_eq!(status_json["server"]["status"], "not_running");
    assert_eq!(status_json["server"]["running"], false);
    assert_eq!(
        status_json["server"]["socket"],
        socket_path.display().to_string()
    );
    assert_eq!(status_json["server"]["restart_needed"], false);

    cleanup_test_base(&base);
}

#[test]
fn server_stop_command_shuts_down_running_server() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");
    let client_socket = runtime_dir.join("gmux-client.sock");

    let mut gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));
    wait_for_socket(&client_socket, Duration::from_secs(5));

    let stopped = run_cli(&socket_path, &["server", "stop"]);
    assert!(
        stopped.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    assert!(
        stopped.stdout.is_empty(),
        "server stop should not print stdout: {}",
        String::from_utf8_lossy(&stopped.stdout)
    );

    let pid = gmux.child.process_id();
    let exit_status = gmux.child.wait().unwrap();
    unregister_spawned_gmux_pid(pid);
    assert!(exit_status.success(), "server stop should exit cleanly");

    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && (socket_path.exists() || client_socket.exists()) {
        thread::sleep(Duration::from_millis(25));
    }

    assert!(
        !socket_path.exists() || UnixStream::connect(&socket_path).is_err(),
        "api socket should be removed or stale after server stop"
    );
    assert!(
        !client_socket.exists() || UnixStream::connect(&client_socket).is_err(),
        "client socket should be removed or stale after server stop"
    );

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn server_stop_then_restart_restores_pane_history() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");
    let client_socket = runtime_dir.join("gmux-client.sock");
    let marker = "PERSISTED_HISTORY_AFTER_STOP";

    let mut gmux = spawn_gmux_with_pane_history(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));
    wait_for_socket(&client_socket, Duration::from_secs(5));

    let created = create_tab_api(&socket_path, Some(&base), Some("history-restart"), true);
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .expect("tab.create should return root pane id")
        .to_string();
    let sent = run_cli(
        &socket_path,
        &["pane", "send-text", &pane_id, &format!("echo {marker}\n")],
    );
    assert!(
        sent.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sent.stderr)
    );
    assert!(
        wait_until(Duration::from_secs(3), Duration::from_millis(25), || {
            pane_read_recent_contains(&socket_path, &pane_id, marker)
        }),
        "pane should contain marker before server stop"
    );

    let stopped = run_cli(&socket_path, &["server", "stop"]);
    assert!(
        stopped.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&stopped.stderr)
    );

    let pid = gmux.child.process_id();
    let exit_status = gmux.child.wait().unwrap();
    unregister_spawned_gmux_pid(pid);
    assert!(exit_status.success(), "server stop should exit cleanly");
    drop(gmux);

    let restarted = spawn_gmux_with_pane_history(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));
    wait_for_socket(&client_socket, Duration::from_secs(5));

    let tabs = list_tabs_api(&socket_path);
    assert!(
        tabs["result"]["tabs"]
            .as_array()
            .expect("tab.list should return tabs")
            .iter()
            .any(|tab| tab["label"] == "history-restart"),
        "restored tab should exist"
    );
    let panes = run_cli_json(&socket_path, &["pane", "list"]);
    let restored_pane_id = panes["result"]["panes"]
        .as_array()
        .expect("pane.list should return panes")
        .first()
        .and_then(|pane| pane["pane_id"].as_str())
        .expect("restored pane should exist")
        .to_string();

    assert!(
        wait_until(Duration::from_secs(3), Duration::from_millis(25), || {
            pane_read_recent_contains(&socket_path, &restored_pane_id, marker)
        }),
        "restarted server should restore saved pane history"
    );

    cleanup_spawned_gmux(restarted, base);
}

#[test]
fn pane_management_commands_work() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");

    let gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let reloaded = run_cli(&socket_path, &["server", "reload-config"]);
    assert!(
        reloaded.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&reloaded.stderr)
    );
    let reload_json: serde_json::Value = serde_json::from_slice(&reloaded.stdout).unwrap();
    assert_eq!(reload_json["result"]["type"], "config_reload");
    assert_eq!(reload_json["result"]["status"], "applied");

    let listed_json = list_tabs_api(&socket_path);
    assert_eq!(listed_json["result"]["type"], "tab_list");
    assert_eq!(listed_json["result"]["tabs"].as_array().unwrap().len(), 0);

    let created_json = create_tab_api(&socket_path, Some(&base), None, true);
    let tab_id = created_json["result"]["tab"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();

    let panes = run_cli(&socket_path, &["pane", "list"]);
    assert!(panes.status.success());
    let panes_json: serde_json::Value = serde_json::from_slice(&panes.stdout).unwrap();
    assert_eq!(panes_json["result"]["panes"].as_array().unwrap().len(), 1);

    let split = run_cli(
        &socket_path,
        &["pane", "split", "1-1", "--direction", "right"],
    );
    assert!(
        split.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&split.stderr)
    );
    let split_json: serde_json::Value = serde_json::from_slice(&split.stdout).unwrap();
    let split_pane_id = split_json["result"]["pane"]["pane_id"].as_str().unwrap();

    let fetched = run_cli(&socket_path, &["pane", "get", split_pane_id]);
    assert!(fetched.status.success());
    let fetched_json: serde_json::Value = serde_json::from_slice(&fetched.stdout).unwrap();
    assert_eq!(fetched_json["result"]["pane"]["pane_id"], split_pane_id);

    let closed = run_cli(&socket_path, &["pane", "close", split_pane_id]);
    assert!(closed.status.success());
    let closed_json: serde_json::Value = serde_json::from_slice(&closed.stdout).unwrap();
    assert_eq!(closed_json["result"]["type"], "ok");

    let renamed_json = rename_tab_api(&socket_path, &tab_id, "demo");
    assert_eq!(renamed_json["result"]["tab"]["label"], "demo");

    let focused_json = focus_tab_api(&socket_path, &tab_id);
    assert_eq!(focused_json["result"]["tab"]["tab_id"], tab_id);

    let closed_session_json = close_session_api(&socket_path);
    assert_eq!(closed_session_json["result"]["type"], "ok");

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn worktree_command_is_not_public_cli() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let socket_path = base.join("missing.sock");

    let output = run_cli(&socket_path, &["worktree", "list"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown command: worktree"),
        "stderr: {stderr}"
    );

    cleanup_test_base(&base);
}

#[test]
fn workspace_command_is_not_public_cli() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let socket_path = base.join("missing.sock");

    let output = run_cli(&socket_path, &["workspace", "list"]);
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown command: workspace"),
        "stderr: {stderr}"
    );

    cleanup_test_base(&base);
}

#[test]
fn workspace_filter_flags_are_not_public_cli() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let socket_path = base.join("missing.sock");

    for args in [
        &["tab", "list", "--workspace", "1"][..],
        &["tab", "create", "--workspace", "1"][..],
        &["pane", "list", "--workspace", "1"][..],
    ] {
        let output = run_cli(&socket_path, args);
        assert_eq!(output.status.code(), Some(2));
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            stderr.contains("unknown option: --workspace"),
            "stderr: {stderr}"
        );
    }

    cleanup_test_base(&base);
}

#[test]
fn tab_management_commands_work() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");

    let gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created_json = create_tab_api(&socket_path, Some(&base), None, true);
    let first_tab_id = created_json["result"]["tab"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();

    let created_tab = run_cli(&socket_path, &["tab", "create"]);
    assert!(created_tab.status.success());
    let created_tab_json: serde_json::Value = serde_json::from_slice(&created_tab.stdout).unwrap();
    let second_tab_id = created_tab_json["result"]["tab"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(second_tab_id, "t_2");

    let listed_tabs = run_cli(&socket_path, &["tab", "list"]);
    assert!(listed_tabs.status.success());
    let listed_tabs_json: serde_json::Value = serde_json::from_slice(&listed_tabs.stdout).unwrap();
    assert_eq!(
        listed_tabs_json["result"]["tabs"].as_array().unwrap().len(),
        2
    );

    let renamed_tab = run_cli(&socket_path, &["tab", "rename", &second_tab_id, "logs"]);
    assert!(renamed_tab.status.success());
    let renamed_tab_json: serde_json::Value = serde_json::from_slice(&renamed_tab.stdout).unwrap();
    assert_eq!(renamed_tab_json["result"]["tab"]["label"], "logs");

    let focused_tab = run_cli(&socket_path, &["tab", "focus", &first_tab_id]);
    assert!(focused_tab.status.success());
    let focused_tab_json: serde_json::Value = serde_json::from_slice(&focused_tab.stdout).unwrap();
    assert_eq!(focused_tab_json["result"]["tab"]["tab_id"], first_tab_id);

    let tab_get = run_cli(&socket_path, &["tab", "get", &second_tab_id]);
    assert!(tab_get.status.success());
    let tab_get_json: serde_json::Value = serde_json::from_slice(&tab_get.stdout).unwrap();
    assert_eq!(tab_get_json["result"]["tab"]["tab_id"], second_tab_id);

    let closed_tab = run_cli(&socket_path, &["tab", "close", &second_tab_id]);
    assert!(closed_tab.status.success());
    let closed_tab_json: serde_json::Value = serde_json::from_slice(&closed_tab.stdout).unwrap();
    assert_eq!(closed_tab_json["result"]["type"], "ok");

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn top_level_tab_and_pane_aliases_work() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");

    let gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created_json = create_tab_api(&socket_path, Some(&base), None, true);
    let first_tab_id = created_json["result"]["tab"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();

    let listed_sessions = run_cli(&socket_path, &["ls", "--json"]);
    assert!(listed_sessions.status.success());
    let listed_sessions_json: serde_json::Value =
        serde_json::from_slice(&listed_sessions.stdout).unwrap();
    assert!(!listed_sessions_json["sessions"]
        .as_array()
        .unwrap()
        .is_empty());

    let created_tab = run_cli(
        &socket_path,
        &["new-tab", "-n", "logs", "-c", base.to_str().unwrap()],
    );
    assert!(
        created_tab.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&created_tab.stderr)
    );
    let created_tab_json: serde_json::Value = serde_json::from_slice(&created_tab.stdout).unwrap();
    let tab_id = created_tab_json["result"]["tab"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();
    let root_pane_id = created_tab_json["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(created_tab_json["result"]["tab"]["label"], "logs");

    let listed_tabs = run_cli(&socket_path, &["list-tabs"]);
    assert!(listed_tabs.status.success());
    let listed_tabs_json: serde_json::Value = serde_json::from_slice(&listed_tabs.stdout).unwrap();
    assert!(listed_tabs_json["result"]["tabs"].as_array().unwrap().len() >= 2);

    let selected = run_cli(&socket_path, &["select-tab", "-t", "1"]);
    assert!(selected.status.success());
    let selected_json: serde_json::Value = serde_json::from_slice(&selected.stdout).unwrap();
    assert_eq!(selected_json["result"]["tab"]["tab_id"], first_tab_id);

    let renamed = run_cli(&socket_path, &["rename-tab", "-t", &tab_id, "renamed"]);
    assert!(renamed.status.success());
    let renamed_json: serde_json::Value = serde_json::from_slice(&renamed.stdout).unwrap();
    assert_eq!(renamed_json["result"]["tab"]["label"], "renamed");

    let split = run_cli(
        &socket_path,
        &["split-pane", "-t", &root_pane_id, "-h", "--focus"],
    );
    assert!(
        split.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&split.stderr)
    );
    let split_json: serde_json::Value = serde_json::from_slice(&split.stdout).unwrap();
    let split_pane_id = split_json["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let selected_pane = run_cli(&socket_path, &["select-pane", "-t", &root_pane_id]);
    assert!(
        selected_pane.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&selected_pane.stderr)
    );
    let selected_pane_json: serde_json::Value =
        serde_json::from_slice(&selected_pane.stdout).unwrap();
    assert_eq!(
        selected_pane_json["result"]["pane"]["pane_id"].as_str(),
        Some(root_pane_id.as_str())
    );

    let moved_pane = run_cli(&socket_path, &["select-pane", "-R"]);
    assert!(
        moved_pane.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&moved_pane.stderr)
    );
    let moved_pane_json: serde_json::Value = serde_json::from_slice(&moved_pane.stdout).unwrap();
    assert_eq!(
        moved_pane_json["result"]["pane"]["pane_id"].as_str(),
        Some(split_pane_id.as_str())
    );

    let resized_pane = run_cli(&socket_path, &["resize-pane", "-L", "2"]);
    assert!(
        resized_pane.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&resized_pane.stderr)
    );
    let resized_pane_json: serde_json::Value =
        serde_json::from_slice(&resized_pane.stdout).unwrap();
    assert_eq!(
        resized_pane_json["result"]["pane"]["pane_id"].as_str(),
        Some(split_pane_id.as_str())
    );

    let closed = run_cli(&socket_path, &["kill-pane", "-t", &split_pane_id]);
    assert!(closed.status.success());
    let closed_json: serde_json::Value = serde_json::from_slice(&closed.stdout).unwrap();
    assert_eq!(closed_json["result"]["type"], "ok");

    let command_split = run_cli(
        &socket_path,
        &[
            "split-pane",
            "--no-focus",
            "printf split-command-ok; sleep 10",
        ],
    );
    assert!(
        command_split.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&command_split.stderr)
    );
    let command_split_json: serde_json::Value =
        serde_json::from_slice(&command_split.stdout).unwrap();
    let command_pane_id = command_split_json["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let waited_command = run_cli(
        &socket_path,
        &[
            "wait",
            "output",
            &command_pane_id,
            "--match",
            "split-command-ok",
            "--source",
            "recent",
            "--lines",
            "40",
            "--timeout",
            "5000",
        ],
    );
    assert!(
        waited_command.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&waited_command.stderr)
    );
    let closed_command_pane = run_cli(&socket_path, &["kill-pane", &command_pane_id]);
    assert!(closed_command_pane.status.success());

    let closed_tab = run_cli(&socket_path, &["kill-tab", "2"]);
    assert!(closed_tab.status.success());
    let closed_tab_json: serde_json::Value = serde_json::from_slice(&closed_tab.stdout).unwrap();
    assert_eq!(closed_tab_json["result"]["type"], "ok");

    let detach = run_cli(&socket_path, &["detach"]);
    assert!(detach.status.success());
    assert!(String::from_utf8_lossy(&detach.stderr).contains("prefix+d"));

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn agent_command_is_not_public_cli() {
    let base = unique_test_dir();
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");

    let listed = run_cli(&socket_path, &["agent", "list"]);
    assert!(!listed.status.success());
    let stderr = String::from_utf8_lossy(&listed.stderr);
    assert!(
        stderr.contains("unknown command: agent"),
        "stderr: {stderr}"
    );

    cleanup_test_base(&base);
}

#[test]
fn pane_close_only_removes_the_target_tab_when_other_tabs_exist() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");

    let gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created_json = create_tab_api(&socket_path, Some(&base), None, true);
    let first_tab_id = created_json["result"]["tab"]["tab_id"]
        .as_str()
        .unwrap()
        .to_string();

    let created_tab = run_cli(&socket_path, &["tab", "create"]);
    assert!(created_tab.status.success());
    let created_tab_json: serde_json::Value = serde_json::from_slice(&created_tab.stdout).unwrap();
    let second_root_pane_id = created_tab_json["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let closed = run_cli(&socket_path, &["pane", "close", &second_root_pane_id]);
    assert!(closed.status.success());
    let closed_json: serde_json::Value = serde_json::from_slice(&closed.stdout).unwrap();
    assert_eq!(closed_json["result"]["type"], "ok");

    let tabs_json = list_tabs_api(&socket_path);
    assert_eq!(tabs_json["result"]["tabs"].as_array().unwrap().len(), 1);
    assert_eq!(tabs_json["result"]["tabs"][0]["tab_id"], first_tab_id);

    let tabs = run_cli(&socket_path, &["tab", "list"]);
    assert!(tabs.status.success());
    let tabs_json: serde_json::Value = serde_json::from_slice(&tabs.stdout).unwrap();
    assert_eq!(tabs_json["result"]["tabs"].as_array().unwrap().len(), 1);

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn pane_close_removes_the_session_when_it_closes_the_last_pane() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");

    let gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created_json = create_tab_api(&socket_path, Some(&base), None, true);
    let root_pane_id = created_json["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let closed = run_cli(&socket_path, &["pane", "close", &root_pane_id]);
    assert!(closed.status.success());
    let closed_json: serde_json::Value = serde_json::from_slice(&closed.stdout).unwrap();
    assert_eq!(closed_json["result"]["type"], "ok");

    assert!(
        wait_until(Duration::from_secs(3), Duration::from_millis(25), || {
            !socket_path.exists() || UnixStream::connect(&socket_path).is_err()
        }),
        "server socket should close after closing the final pane"
    );

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn pane_run_read_and_wait_commands_work() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");

    let gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = create_tab_api(&socket_path, Some(&base), None, true);
    assert!(created["result"]["tab"]["tab_id"].is_string());

    let create = run_cli(
        &socket_path,
        &[
            "pane",
            "run",
            "1-1",
            "echo alpha && echo beta && printf 'ready\\n'",
        ],
    );
    assert!(create.status.success());

    let started = Instant::now();
    let waited = run_cli(
        &socket_path,
        &[
            "wait",
            "output",
            "1-1",
            "--match",
            "ready",
            "--source",
            "recent",
            "--lines",
            "40",
            "--timeout",
            "20000",
        ],
    );
    let elapsed = started.elapsed();
    assert!(
        waited.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&waited.stderr)
    );
    // Far below the 20 s timeout, but tolerant of a loaded machine.
    assert!(
        elapsed < Duration::from_secs(5),
        "already-matching wait took {elapsed:?}"
    );
    let waited_json: serde_json::Value = serde_json::from_slice(&waited.stdout).unwrap();
    assert_eq!(waited_json["result"]["type"], "output_matched");

    let read = run_cli(
        &socket_path,
        &["pane", "read", "1-1", "--source", "recent", "--lines", "40"],
    );
    assert!(read.status.success());
    let text = String::from_utf8(read.stdout).unwrap();
    assert!(text.contains("alpha"));
    assert!(text.contains("ready"));

    let sent_text = run_cli(&socket_path, &["send-text", "printf top-level-pane-ok"]);
    assert!(
        sent_text.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sent_text.stderr)
    );
    let sent_enter = run_cli(&socket_path, &["send-keys", "Enter"]);
    assert!(
        sent_enter.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&sent_enter.stderr)
    );
    let waited_alias = run_cli(
        &socket_path,
        &[
            "wait",
            "output",
            "1-1",
            "--match",
            "top-level-pane-ok",
            "--source",
            "recent",
            "--lines",
            "40",
            "--timeout",
            "5000",
        ],
    );
    assert!(
        waited_alias.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&waited_alias.stderr)
    );
    let captured = run_cli(&socket_path, &["capture-pane", "-S", "40"]);
    assert!(
        captured.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&captured.stderr)
    );
    let captured_text = String::from_utf8(captured.stdout).unwrap();
    assert!(captured_text.contains("top-level-pane-ok"));

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn wait_output_matches_recent_unwrapped_text() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");

    let gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = create_tab_api(&socket_path, Some(&base), None, true);
    assert!(created["result"]["tab"]["tab_id"].is_string());

    let token = "WRAP_WAIT_TEST_ABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789_ABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789";
    let script = base.join("emit-long-token.sh");
    std::fs::write(&script, format!("#!/bin/sh\nprintf '%s\\n' '{token}'\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }

    let run = run_cli(
        &socket_path,
        &["pane", "run", "1-1", &format!("sh {}", script.display())],
    );
    assert!(run.status.success());

    let waited = run_cli(
        &socket_path,
        &[
            "wait",
            "output",
            "1-1",
            "--match",
            token,
            "--source",
            "recent",
            "--lines",
            "80",
            "--timeout",
            "5000",
        ],
    );
    assert!(
        waited.status.success(),
        "stderr: {} stdout: {}",
        String::from_utf8_lossy(&waited.stderr),
        String::from_utf8_lossy(&waited.stdout)
    );

    let read = run_cli(
        &socket_path,
        &[
            "pane",
            "read",
            "1-1",
            "--source",
            "recent-unwrapped",
            "--lines",
            "80",
        ],
    );
    assert!(read.status.success());
    let text = String::from_utf8(read.stdout).unwrap();
    assert!(text.contains(token));

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn closing_pane_terminates_processes_inside_it() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");

    let gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = create_tab_api(&socket_path, Some(&base), None, true);
    assert!(created["result"]["tab"]["tab_id"].is_string());

    let split = run_cli(
        &socket_path,
        &["pane", "split", "1-1", "--direction", "right"],
    );
    assert!(split.status.success());
    let split_json: serde_json::Value = serde_json::from_slice(&split.stdout).unwrap();
    let pane_id = split_json["result"]["pane"]["pane_id"].as_str().unwrap();

    let pid_file = base.join("pane-close.pid");
    let command = format!(
        "python3 -c 'import os,time,pathlib; pathlib.Path(r\"{}\").write_text(str(os.getpid())); time.sleep(1000)'",
        pid_file.display()
    );
    let ran = run_cli(&socket_path, &["pane", "run", pane_id, &command]);
    assert!(
        ran.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ran.stderr)
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !pid_file.exists() {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(pid_file.exists(), "pid file was not created");

    let pid = wait_for_pid_file(&pid_file, Duration::from_secs(3)).unwrap_or_else(|err| {
        panic!("failed to read pane child pid: {err}");
    });
    assert!(process_exists(pid), "child process was not running");

    let closed = run_cli(&socket_path, &["pane", "close", pane_id]);
    assert!(
        closed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&closed.stderr)
    );
    assert!(
        wait_for_pid_exit(pid, Duration::from_secs(3)),
        "process {pid} survived pane close"
    );

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn closing_session_terminates_processes_inside_it() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");

    let gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = create_tab_api(&socket_path, Some(&base), None, true);
    assert!(created["result"]["tab"]["tab_id"].is_string());

    let pid_file = base.join("session-close.pid");
    let command = format!(
        "python3 -c 'import os,time,pathlib; pathlib.Path(r\"{}\").write_text(str(os.getpid())); time.sleep(1000)'",
        pid_file.display()
    );
    let ran = run_cli(&socket_path, &["pane", "run", "1-1", &command]);
    assert!(
        ran.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ran.stderr)
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !pid_file.exists() {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(pid_file.exists(), "pid file was not created");

    let pid = wait_for_pid_file(&pid_file, Duration::from_secs(3)).unwrap_or_else(|err| {
        panic!("failed to read pane child pid: {err}");
    });
    assert!(process_exists(pid), "child process was not running");

    let closed = close_session_api(&socket_path);
    assert_eq!(closed["result"]["type"], "ok");
    assert!(
        wait_for_pid_exit(pid, Duration::from_secs(3)),
        "process {pid} survived session close"
    );

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn closed_pane_ids_are_not_reused() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");

    let gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    create_tab_api(&socket_path, Some(&base), None, true);
    let split_12_json = run_cli_json(
        &socket_path,
        &["pane", "split", "1-1", "--direction", "right", "--no-focus"],
    );
    assert_eq!(split_12_json["result"]["pane"]["pane_id"], "p_2");

    let split_13_json = run_cli_json(
        &socket_path,
        &["pane", "split", "1-1", "--direction", "down", "--no-focus"],
    );
    assert_eq!(split_13_json["result"]["pane"]["pane_id"], "p_3");

    let close_middle = run_cli(&socket_path, &["pane", "close", "p_2"]);
    assert!(
        close_middle.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&close_middle.stderr)
    );

    let ws1_panes_json = run_cli_json(&socket_path, &["pane", "list"]);
    let pane_ids: Vec<String> = ws1_panes_json["result"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pane| pane["pane_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(pane_ids, vec!["p_1".to_string(), "p_3".to_string()]);

    let close_again = run_cli(&socket_path, &["kill-pane", "-t", "p_2"]);
    assert!(!close_again.status.success());

    let split = run_cli(&socket_path, &["split-pane", "-h"]);
    assert!(
        split.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&split.stderr)
    );
    let panes = run_cli_json(&socket_path, &["pane", "list"]);
    assert_eq!(panes["result"]["panes"].as_array().unwrap().len(), 3);

    create_tab_api(&socket_path, Some(&base), None, true);
    let killed = run_cli(&socket_path, &["kill-tab"]);
    assert!(
        killed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&killed.stderr)
    );
    let panes = run_cli_json(&socket_path, &["pane", "list"]);
    assert_eq!(panes["result"]["panes"].as_array().unwrap().len(), 3);

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn pane_shell_gets_gmux_socket_env() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");

    let gmux = spawn_gmux(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = create_tab_api(&socket_path, Some(&base), None, true);
    assert!(created["result"]["tab"]["tab_id"].is_string());

    let env_capture = base.join("pane-env.txt");
    let ran = run_cli(
        &socket_path,
        &[
            "pane",
            "run",
            "1-1",
            &format!(
                "printf '%s\\n' \"$GMUX_SOCKET_PATH\" > {}",
                env_capture.display()
            ),
        ],
    );
    assert!(ran.status.success());

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut text = String::new();
    while Instant::now() < deadline {
        if env_capture.exists() {
            text = fs::read_to_string(&env_capture).unwrap();
            if text.contains(&socket_path.display().to_string()) {
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(env_capture.exists(), "env capture file was not created");
    assert!(
        text.contains(&socket_path.display().to_string()),
        "env file was: {text:?}"
    );

    cleanup_spawned_gmux(gmux, base);
}

#[test]
fn wait_agent_status_is_not_public_cli() {
    let base = unique_test_dir();
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("gmux.sock");

    let waited = run_cli(
        &socket_path,
        &[
            "wait",
            "agent-status",
            "1-1",
            "--status",
            "done",
            "--timeout",
            "5000",
        ],
    );
    assert_eq!(
        waited.status.code(),
        Some(2),
        "stderr: {}",
        String::from_utf8_lossy(&waited.stderr)
    );
    let stderr = String::from_utf8_lossy(&waited.stderr);
    assert!(stderr.contains("gmux wait commands:"), "stderr: {stderr}");
    assert!(
        !stderr.contains("gmux wait agent-status"),
        "stderr: {stderr}"
    );
    cleanup_test_base(&base);
}
