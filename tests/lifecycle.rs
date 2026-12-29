//! Signals, shutdown and what is left on disk afterwards.

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use portable_pty::{native_pty_system, CommandBuilder, MasterPty, PtySize};
use serde_json::{json, Value};
use support::{
    cleanup_test_base, register_runtime_dir, register_spawned_gmux_pid,
    unregister_spawned_gmux_pid, wait_for_socket, wait_until,
};

const APP_DIR: &str = if cfg!(debug_assertions) {
    "gmux-dev"
} else {
    "gmux"
};
const TIMEOUT: Duration = Duration::from_secs(10);
const POLL: Duration = Duration::from_millis(10);

struct Server {
    base: PathBuf,
    child: Child,
}

impl Server {
    fn start(config: &str) -> Self {
        let base = Self::prepare(config);
        let child = Self::spawn(&base);
        Self { base, child }
    }

    fn prepare(config: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let base = PathBuf::from(format!(
            "/tmp/glc-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let config_dir = base.join("config").join(APP_DIR);
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(
            config_dir.join("config.toml"),
            format!("onboarding = false\n{config}"),
        )
        .unwrap();
        register_runtime_dir(&base.join("runtime"));
        base
    }

    fn command(base: &Path, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_gmux"));
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GMUX_") {
                command.env_remove(name);
            }
        }
        command
            .args(args)
            .env("HOME", base)
            .env("XDG_CONFIG_HOME", base.join("config"))
            .env("XDG_STATE_HOME", base.join("state"))
            .env("XDG_RUNTIME_DIR", base.join("runtime"))
            .env("GMUX_SOCKET_PATH", base.join("runtime/gmux.sock"))
            .env("SHELL", "/bin/sh")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        command
    }

    fn spawn(base: &Path) -> Child {
        let child = Self::command(base, &["server"]).spawn().unwrap();
        register_spawned_gmux_pid(Some(child.id()));
        wait_for_socket(&base.join("runtime/gmux.sock"), TIMEOUT);
        child
    }

    fn restart(&mut self) {
        unregister_spawned_gmux_pid(Some(self.child.id()));
        self.child = Self::spawn(&self.base);
    }

    fn request(&self, method: &str, params: Value) -> Value {
        let mut stream = UnixStream::connect(self.base.join("runtime/gmux.sock")).unwrap();
        writeln!(
            stream,
            "{}",
            json!({"id": "test", "method": method, "params": params})
        )
        .unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        let mut response: Value = serde_json::from_str(&line).unwrap();
        assert!(response["error"].is_null(), "{method} failed: {response}");
        response["result"].take()
    }

    fn create_panes(&self, count: usize) -> Vec<String> {
        let created = self.request("tab.create", json!({"cwd": "/tmp", "focus": true}));
        let first = created["root_pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut panes = vec![first.clone()];
        for _ in 1..count {
            let split = self.request(
                "pane.split",
                json!({"target_pane_id": first, "direction": "right", "focus": false}),
            );
            panes.push(split["pane"]["pane_id"].as_str().unwrap().to_string());
        }
        panes
    }

    fn pane_count(&self) -> usize {
        self.request("pane.list", json!({}))["panes"]
            .as_array()
            .unwrap()
            .len()
    }

    /// Runs `command` in the pane and returns the PID it writes.
    fn run_and_read_pid(&self, pane: &str, command: &str) -> i32 {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let file = self
            .base
            .join(format!("pid-{}", COUNTER.fetch_add(1, Ordering::Relaxed)));
        self.request(
            "pane.send_input",
            json!({
                "pane_id": pane,
                "text": command.replace("PIDFILE", file.to_str().unwrap()),
                "keys": ["Enter"],
            }),
        );
        let mut pid = None;
        assert!(wait_until(TIMEOUT, POLL, || {
            pid = fs::read_to_string(&file)
                .ok()
                .filter(|text| text.ends_with('\n'))
                .and_then(|text| text.trim().parse().ok());
            pid.is_some()
        }));
        pid.unwrap()
    }

    fn shell_pid(&self, pane: &str) -> i32 {
        self.run_and_read_pid(pane, "echo $$ > PIDFILE")
    }

    fn signal(&self, signal: i32) {
        kill(self.child.id() as i32, signal);
    }

    fn assert_exits(&mut self) {
        let child = &mut self.child;
        assert!(
            wait_until(TIMEOUT, POLL, || !running(child)),
            "server did not exit"
        );
    }

    fn assert_running(&mut self) {
        assert!(running(&mut self.child), "server exited");
        self.request("ping", json!({}));
    }

    fn session_file(&self) -> PathBuf {
        self.base.join("config").join(APP_DIR).join("session.json")
    }

    fn saved_panes(&self) -> Option<usize> {
        let content = fs::read_to_string(self.session_file()).ok()?;
        let session: Value = serde_json::from_str(&content).unwrap();
        Some(
            session["tabs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tab| tab["panes"].as_object().unwrap().len())
                .sum(),
        )
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        unregister_spawned_gmux_pid(Some(self.child.id()));
        cleanup_test_base(&self.base);
    }
}

/// A client attached through its own terminal of 100x30 cells.
struct Client {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    terminal: Box<dyn MasterPty + Send>,
}

impl Client {
    fn attach(base: &Path) -> Self {
        let pty = native_pty_system()
            .openpty(PtySize {
                rows: 30,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let template = Server::command(base, &[]);
        let mut command = CommandBuilder::new(env!("CARGO_BIN_EXE_gmux"));
        for (name, value) in template.get_envs() {
            match value {
                Some(value) => command.env(name, value),
                None => command.env_remove(name),
            }
        }
        command.env("TERM", "xterm-256color");
        let child = pty.slave.spawn_command(command).unwrap();
        register_spawned_gmux_pid(child.process_id());
        Self {
            child,
            terminal: pty.master,
        }
    }

    fn pid(&self) -> i32 {
        self.child.process_id().unwrap() as i32
    }

    /// Collects output until it contains `text`.
    fn read_until(&self, text: &[u8]) -> Vec<u8> {
        let mut reader = self.terminal.try_clone_reader().unwrap();
        let text = text.to_vec();
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut output = Vec::new();
            let mut buffer = [0; 4096];
            while let Ok(read @ 1..) = reader.read(&mut buffer) {
                output.extend_from_slice(&buffer[..read]);
                if output.windows(text.len()).any(|window| window == text) {
                    let _ = sender.send(output);
                    return;
                }
            }
        });
        receiver.recv_timeout(TIMEOUT).expect("missing output")
    }

    fn exit_status(&mut self) -> portable_pty::ExitStatus {
        let mut status = None;
        assert!(
            wait_until(TIMEOUT, POLL, || {
                status = self.child.try_wait().unwrap();
                status.is_some()
            }),
            "client did not exit"
        );
        unregister_spawned_gmux_pid(self.child.process_id());
        status.unwrap()
    }
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        unregister_spawned_gmux_pid(self.child.process_id());
    }
}

const ENTER_ALTERNATE_SCREEN: &[u8] = b"\x1b[?1049h";
const LEAVE_ALTERNATE_SCREEN: &[u8] = b"\x1b[?1049l";

fn kill(pid: i32, signal: i32) {
    assert!(pid > 1);
    assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
}

/// The test support code may already have reaped the server.
fn running(child: &mut Child) -> bool {
    matches!(child.try_wait(), Ok(None))
}

fn exists(pid: i32) -> bool {
    let zombie = fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|stat| stat.rsplit(')').next().unwrap().trim().starts_with('Z'));
    !zombie && unsafe { libc::kill(pid, 0) == 0 }
}

#[test]
fn sigterm_saves_the_session_and_removes_the_sockets() {
    let mut server = Server::start("");
    server.create_panes(3);

    server.signal(libc::SIGTERM);
    server.assert_exits();

    assert_eq!(server.saved_panes(), Some(3));
    let mode = fs::metadata(server.session_file())
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o600);
    assert!(!server.base.join("runtime/gmux.sock").exists());
    assert!(!server.base.join("runtime/gmux-client.sock").exists());
}

#[test]
fn hangup_keeps_the_server_and_the_layout_of_panes_that_died_from_it() {
    let mut server = Server::start("");
    let panes = server.create_panes(3);
    let shells: Vec<i32> = panes.iter().map(|pane| server.shell_pid(pane)).collect();

    server.signal(libc::SIGHUP);
    server.assert_running();
    for shell in &shells[1..] {
        kill(*shell, libc::SIGKILL);
    }
    assert!(wait_until(TIMEOUT, POLL, || server.pane_count() == 1));
    // The last pane takes the server down with it, as closing it always did.
    kill(shells[0], libc::SIGKILL);
    server.assert_exits();
    assert_eq!(server.saved_panes(), Some(3));

    server.restart();
    assert_eq!(server.pane_count(), 3);
}

#[test]
fn exiting_the_last_shell_forgets_the_session() {
    let mut server = Server::start("");
    let panes = server.create_panes(1);
    server.request(
        "pane.send_input",
        json!({"pane_id": panes[0], "text": "exit", "keys": ["Enter"]}),
    );
    server.assert_exits();
    assert_eq!(server.saved_panes(), None);
}

#[test]
fn detached_job_outlives_its_pane_but_not_a_closed_one() {
    let server = Server::start("");
    let panes = server.create_panes(3);
    let command = "nohup sleep 300 >/dev/null 2>&1 & echo $! > PIDFILE";
    let detached = server.run_and_read_pid(&panes[1], command);
    let closed = server.run_and_read_pid(
        &panes[2],
        "sh -c 'trap \"\" HUP TERM; echo $$ > PIDFILE; while :; do sleep 0.05; done'",
    );

    server.request(
        "pane.send_input",
        json!({"pane_id": panes[1], "text": "exit", "keys": ["Enter"]}),
    );
    assert!(wait_until(TIMEOUT, POLL, || server.pane_count() == 2));

    let started = std::time::Instant::now();
    server.request("pane.close", json!({"pane_id": panes[2]}));
    server.request("ping", json!({}));
    let blocked = started.elapsed();
    assert!(wait_until(TIMEOUT, POLL, || !exists(closed)));

    // The stubborn job needed the full escalation, so the detached one had at
    // least as long to be signaled by mistake.
    let survived = exists(detached);
    if survived {
        kill(detached, libc::SIGKILL);
    }
    assert!(survived);
    assert!(blocked < Duration::from_millis(400), "blocked {blocked:?}");
}

#[test]
fn server_stop_returns_after_the_sockets_are_gone() {
    let mut server = Server::start("");
    let panes = server.create_panes(2);
    let stubborn = server.run_and_read_pid(
        &panes[1],
        "sh -c 'trap \"\" HUP TERM; echo $$ > PIDFILE; while :; do sleep 0.05; done'",
    );

    let status = Server::command(&server.base, &["server", "stop"])
        .status()
        .unwrap();
    assert!(status.success());
    for socket in ["gmux.sock", "gmux-client.sock"] {
        assert!(UnixStream::connect(server.base.join("runtime").join(socket)).is_err());
    }

    server.assert_exits();
    assert!(!exists(stubborn));
    assert_eq!(server.saved_panes(), Some(2));
}

#[test]
fn client_restores_its_terminal_after_termination_signals() {
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        let mut server = Server::start("");
        server.create_panes(1);
        let mut client = Client::attach(&server.base);
        client.read_until(ENTER_ALTERNATE_SCREEN);

        kill(client.pid(), signal);

        client.read_until(LEAVE_ALTERNATE_SCREEN);
        assert!(client.exit_status().success());
        server.assert_running();
    }
}

#[test]
fn client_detaches_when_its_terminal_disappears_and_panes_keep_their_size() {
    let server = Server::start("");
    let panes = server.create_panes(1);
    let mut client = Client::attach(&server.base);
    client.read_until(ENTER_ALTERNATE_SCREEN);
    let columns = || server.run_and_read_pid(&panes[0], "stty size | cut -d' ' -f2 > PIDFILE");
    assert!(wait_until(TIMEOUT, POLL, || columns() > 80));

    // Without the hangup signal, only the terminal itself tells the client.
    let (_, unused) = {
        let pty = native_pty_system().openpty(PtySize::default()).unwrap();
        (pty.slave, pty.master)
    };
    drop(std::mem::replace(&mut client.terminal, unused));

    let status = client.exit_status();
    assert!(status.signal().is_none(), "client crashed: {status:?}");
    assert!(columns() > 80);
}

#[test]
fn client_exits_on_a_signal_while_its_terminal_reads_nothing() {
    let server = Server::start("");
    let panes = server.create_panes(1);
    let mut client = Client::attach(&server.base);
    client.read_until(ENTER_ALTERNATE_SCREEN);
    server.request(
        "pane.send_input",
        json!({"pane_id": panes[0], "text": "while :; do seq 1 1000; done", "keys": ["Enter"]}),
    );
    // Nobody reads the terminal from here on, so the client blocks in a write.
    let terminal = client.terminal.as_raw_fd().unwrap();
    let mut unread = 0;
    let mut unchanged = 0;
    assert!(wait_until(TIMEOUT, POLL, || {
        let mut now: libc::c_int = 0;
        assert_eq!(
            unsafe { libc::ioctl(terminal, libc::FIONREAD, &mut now) },
            0
        );
        unchanged = if now > 0 && now == unread {
            unchanged + 1
        } else {
            0
        };
        unread = now;
        unchanged == 20
    }));

    kill(client.pid(), libc::SIGTERM);

    client.exit_status();
}

#[cfg(target_os = "linux")]
#[test]
fn server_started_by_a_client_leads_its_own_session() {
    let base = Server::prepare("");
    let client = Client::attach(&base);
    client.read_until(ENTER_ALTERNATE_SCREEN);

    let servers = support::gmux_server_pids_for_runtime_dir(&base.join("runtime")).unwrap();
    assert_eq!(servers.len(), 1);
    let server = servers[0] as i32;
    let session = unsafe { libc::getsid(server) };

    drop(client);
    cleanup_test_base(&base);
    assert_eq!(session, server);
}
