//! Integration tests for a server that is short on resources.

mod support;

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use support::{
    cleanup_test_base, client_handshake, register_runtime_dir, register_spawned_gmux_pid,
    unregister_spawned_gmux_pid, wait_for_socket, wait_until, TEST_PROTOCOL_VERSION,
};

struct TestServer {
    child: Child,
    base: PathBuf,
}

impl TestServer {
    /// Starts a server from a shell that first runs `ulimit`.
    fn start(ulimit: &str) -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let base = PathBuf::from(format!(
            "/tmp/gsr-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let config_home = base.join("config");
        let runtime_dir = base.join("runtime");
        fs::create_dir_all(config_home.join("gmux-dev")).unwrap();
        fs::create_dir_all(&runtime_dir).unwrap();
        register_runtime_dir(&runtime_dir);
        fs::write(
            config_home.join("gmux-dev/config.toml"),
            "onboarding = false\n",
        )
        .unwrap();

        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", &format!("{ulimit} && exec \"$0\" server")])
            .arg(env!("CARGO_BIN_EXE_gmux"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (name, _) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("GMUX_") {
                command.env_remove(name);
            }
        }
        let child = command
            .env("HOME", &base)
            .env("XDG_CONFIG_HOME", &config_home)
            .env("XDG_STATE_HOME", base.join("state"))
            .env("XDG_RUNTIME_DIR", &runtime_dir)
            .env("GMUX_SOCKET_PATH", runtime_dir.join("gmux.sock"))
            .env("SHELL", "/bin/sh")
            .spawn()
            .unwrap();
        register_spawned_gmux_pid(Some(child.id()));
        let server = Self { child, base };
        wait_for_socket(&server.api_socket(), Duration::from_secs(10));
        wait_for_socket(&server.client_socket(), Duration::from_secs(10));
        server
    }

    fn api_socket(&self) -> PathBuf {
        self.base.join("runtime/gmux.sock")
    }

    fn client_socket(&self) -> PathBuf {
        self.base.join("runtime/gmux-client.sock")
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        let pid = self.child.id();
        let _ = self.child.kill();
        let _ = self.child.wait();
        unregister_spawned_gmux_pid(Some(pid));
        cleanup_test_base(&self.base);
    }
}

fn request(socket: &Path, request: serde_json::Value) -> std::io::Result<serde_json::Value> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    writeln!(stream, "{request}")?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line)?;
    serde_json::from_str(&line).map_err(std::io::Error::other)
}

fn api_answers(socket: &Path) -> bool {
    request(
        socket,
        serde_json::json!({"id": "ping", "method": "ping", "params": {}}),
    )
    .is_ok_and(|response| response["result"]["type"] == "pong")
}

fn attach_works(socket: &Path) -> bool {
    UnixStream::connect(socket).is_ok_and(|mut stream| {
        matches!(
            client_handshake(&mut stream, TEST_PROTOCOL_VERSION, 80, 24),
            Ok((TEST_PROTOCOL_VERSION, None))
        )
    })
}

#[test]
fn sockets_keep_accepting_after_file_descriptors_run_out() {
    let server = TestServer::start("ulimit -n 48");
    assert!(api_answers(&server.api_socket()));

    // More idle connections than the server has descriptors for.
    let mut idle = Vec::new();
    for _ in 0..40 {
        for socket in [server.api_socket(), server.client_socket()] {
            idle.push(UnixStream::connect(socket).unwrap());
        }
    }
    let exhausted = wait_until(Duration::from_secs(5), Duration::from_millis(20), || {
        fs::read_dir(format!("/proc/{}/fd", server.child.id()))
            .is_ok_and(|entries| entries.count() >= 47)
    });
    if cfg!(target_os = "linux") {
        assert!(exhausted, "server never ran out of descriptors");
    }
    drop(idle);

    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            api_answers(&server.api_socket())
        }),
        "api socket stopped accepting"
    );
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            attach_works(&server.client_socket())
        }),
        "client socket stopped accepting"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn server_raises_its_descriptor_limit_but_panes_keep_the_original() {
    use std::io::Read;

    let server = TestServer::start("ulimit -Sn 256 && ulimit -Hn 4096");

    let mut limits = String::new();
    fs::File::open(format!("/proc/{}/limits", server.child.id()))
        .unwrap()
        .read_to_string(&mut limits)
        .unwrap();
    let soft_limit = limits
        .lines()
        .find_map(|line| line.strip_prefix("Max open files"))
        .and_then(|values| values.split_whitespace().next())
        .unwrap();
    assert_eq!(soft_limit, "4096");

    let created = request(
        &server.api_socket(),
        serde_json::json!({
            "id": "create",
            "method": "tab.create",
            "params": {"cwd": "/tmp", "focus": true}
        }),
    )
    .unwrap();
    let pane_id = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
    let marker = server.base.join("pane-limit");
    request(
        &server.api_socket(),
        serde_json::json!({
            "id": "run",
            "method": "pane.send_input",
            "params": {
                "pane_id": pane_id,
                "text": format!("ulimit -Sn > {}", marker.display()),
                "keys": ["Enter"]
            }
        }),
    )
    .unwrap();

    let mut pane_limit = String::new();
    wait_until(Duration::from_secs(10), Duration::from_millis(20), || {
        pane_limit = fs::read_to_string(&marker).unwrap_or_default();
        !pane_limit.is_empty()
    });
    assert_eq!(pane_limit.trim(), "256");
}

#[test]
fn idle_server_accepts_a_client_without_a_poll_delay() {
    let server = TestServer::start("true");
    // Attach once so that later attaches measure an idle, warmed-up server.
    assert!(attach_works(&server.client_socket()));

    let fastest = (0..5)
        .map(|_| {
            let started = Instant::now();
            assert!(attach_works(&server.client_socket()));
            started.elapsed()
        })
        .min()
        .unwrap();

    assert!(fastest < Duration::from_millis(100), "took {fastest:?}");
}
