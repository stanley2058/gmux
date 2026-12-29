//! Moves the server and every pane into their own systemd user scopes.
//!
//! All of them would otherwise share the control group of the terminal window
//! the server was first started from. When one program in it runs out of
//! memory, systemd stops everything in that group.
//!
//! This is best effort and runs on its own thread. Without a usable user
//! manager, processes stay where they are.

use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::{mpsc, OnceLock};
use std::time::{Duration, Instant};

const MOVE_TIMEOUT: Duration = Duration::from_secs(2);
const MOVE_POLL: Duration = Duration::from_millis(5);
/// Shorter than the 90 s default, which one stubborn program would add to
/// every logout.
const PANE_STOP_TIMEOUT_US: &str = "10000000";

static WORKER: OnceLock<mpsc::Sender<u32>> = OnceLock::new();

/// Starts moving this server into a scope of its own, followed by each PID
/// passed to `isolate_pane`. `server_key` identifies the server across live
/// handoffs, and its replacement stays in the same scope.
pub fn start_scope_isolation(server_key: &str) {
    if !user_manager_can_hold_server() {
        tracing::debug!("systemd scopes are not available");
        return;
    }
    let server_scope = server_scope_name(server_key);
    let (tx, rx) = mpsc::channel();
    let worker = std::thread::Builder::new()
        .name("gmux-scopes".to_string())
        .spawn(move || run(&server_scope, rx));
    match worker {
        Ok(_) => {
            let _ = WORKER.set(tx);
        }
        Err(err) => tracing::warn!(err = %err, "failed to spawn scope thread"),
    }
}

/// Gives the pane led by this shell its own scope, if isolation was started.
pub fn isolate_pane(shell_pid: u32) {
    if let Some(worker) = WORKER.get() {
        let _ = worker.send(shell_pid);
    }
}

fn run(server_scope: &str, panes: mpsc::Receiver<u32>) {
    let mut manager = UserManager { basic_only: false };
    if let Err(err) = isolate_server(&mut manager, server_scope) {
        tracing::info!(err = %err, "server keeps its control group");
        return;
    }
    for shell_pid in panes {
        if let Err(err) = isolate_pane_tree(&mut manager, server_scope, shell_pid) {
            tracing::debug!(shell_pid, err = %err, "pane keeps its control group");
        }
    }
}

fn isolate_server(manager: &mut UserManager, scope: &str) -> Result<(), String> {
    let pid = std::process::id();
    if scope_of(pid).as_deref() == Some(scope) {
        return Ok(());
    }
    let created = manager.start_scope(
        scope,
        "gmux server",
        &[pid],
        &[
            // Programs started from keybindings and links live here too.
            &["OOMPolicy", "s", "continue"],
            &["ManagedOOMPreference", "s", "avoid"],
        ],
    );
    match created {
        Ok(()) if wait_for_scope(pid, scope).is_some() => Ok(()),
        Ok(()) => Err("systemd did not move the server".to_string()),
        // A program started by the previous server can keep the scope alive.
        Err(err) => join_scope(pid, scope).map_err(|_| err),
    }
}

fn isolate_pane_tree(
    manager: &mut UserManager,
    server_scope: &str,
    shell_pid: u32,
) -> Result<(), String> {
    if scope_of(shell_pid).is_some_and(|scope| scope.starts_with(PANE_SCOPE_PREFIX)) {
        return Ok(());
    }
    let started = super::linux::process_start_time(shell_pid).ok_or("shell already exited")?;
    let scope = format!("{PANE_SCOPE_PREFIX}{shell_pid}-{started}.scope");
    // Units stop in reverse order. The server has to save the session before
    // shutdown reaches its panes.
    let properties: [&[&str]; 4] = [
        &["Before", "as", "1", server_scope],
        &["OOMPolicy", "s", "continue"],
        &["SendSIGHUP", "b", "true"],
        &["TimeoutStopUSec", "t", PANE_STOP_TIMEOUT_US],
    ];
    let tree = super::linux::process_tree(shell_pid);
    manager
        .start_scope(&scope, "gmux pane", &tree, &properties)
        // One of the children may have exited since.
        .or_else(|_| manager.start_scope(&scope, "gmux pane", &[shell_pid], &properties))?;
    let control_group =
        wait_for_scope(shell_pid, &scope).ok_or("systemd did not move the shell")?;
    // Children started before the shell was moved.
    for pid in super::linux::process_tree(shell_pid) {
        if scope_of(pid).as_deref() != Some(&scope) {
            let _ = move_into(pid, &control_group);
        }
    }
    Ok(())
}

const PANE_SCOPE_PREFIX: &str = "gmux-pane-";

/// Sockets are unique per server and stay the same across a live handoff.
fn server_scope_name(server_key: &str) -> String {
    // FNV-1a. The standard hasher may change between two builds of gmux.
    let hash = server_key
        .bytes()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
        });
    format!("gmux-server-{hash:016x}.scope")
}

fn user_manager_can_hold_server() -> bool {
    let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") else {
        return false;
    };
    if !Path::new(&runtime_dir).join("systemd/private").exists() {
        return false;
    }
    let Some(control_group) = control_group_of(std::process::id()) else {
        return false;
    };
    let lingers = std::env::var_os("USER").is_some_and(|user| {
        Path::new("/var/lib/systemd/linger")
            .join(user)
            .symlink_metadata()
            .is_ok()
    });
    survives_as_long(&control_group, lingers)
}

/// The user manager ends with the last login session unless the user lingers. A
/// server started over SSH is outside of it and may outlive the login, which
/// matters more than isolation.
fn survives_as_long(control_group: &str, lingers: bool) -> bool {
    lingers
        || control_group
            .split('/')
            .any(|part| part.starts_with("user@") && part.ends_with(".service"))
}

fn control_group_of(pid: u32) -> Option<String> {
    let groups = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    parse_control_group(&groups)
}

/// Only the unified hierarchy is supported.
fn parse_control_group(groups: &str) -> Option<String> {
    groups
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .map(str::to_string)
}

fn scope_of(pid: u32) -> Option<String> {
    let control_group = control_group_of(pid)?;
    let (_, unit) = control_group.rsplit_once('/')?;
    unit.ends_with(".scope").then(|| unit.to_string())
}

/// Returns the control group of `pid` once it is in `scope`.
fn wait_for_scope(pid: u32, scope: &str) -> Option<String> {
    let deadline = Instant::now() + MOVE_TIMEOUT;
    loop {
        if scope_of(pid).as_deref() == Some(scope) {
            return control_group_of(pid);
        }
        if Instant::now() >= deadline || !super::process_exists(pid) {
            return None;
        }
        std::thread::sleep(MOVE_POLL);
    }
}

fn join_scope(pid: u32, scope: &str) -> std::io::Result<()> {
    let own = control_group_of(pid).unwrap_or_default();
    let root = own
        .find("/user@")
        .and_then(|start| Some(start + 1 + own[start + 1..].find('/')?))
        .ok_or(std::io::ErrorKind::NotFound)?;
    move_into(pid, &format!("{}/app.slice/{scope}", &own[..root]))
}

fn move_into(pid: u32, control_group: &str) -> std::io::Result<()> {
    std::fs::write(
        format!("/sys/fs/cgroup{control_group}/cgroup.procs"),
        pid.to_string(),
    )
}

struct UserManager {
    /// The manager is too old for some of the properties.
    basic_only: bool,
}

impl UserManager {
    fn start_scope(
        &mut self,
        name: &str,
        description: &str,
        pids: &[u32],
        properties: &[&[&str]],
    ) -> Result<(), String> {
        if !self.basic_only {
            match call(&start_scope_arguments(name, description, pids, properties)) {
                Ok(()) => return Ok(()),
                Err(CallError::Rejected(err)) if err.contains("property") => {
                    tracing::info!(err = %err, "systemd lacks some scope properties");
                    self.basic_only = true;
                }
                Err(err) => return Err(err.into_message()),
            }
        }
        call(&start_scope_arguments(name, description, pids, &[])).map_err(CallError::into_message)
    }
}

fn start_scope_arguments(
    name: &str,
    description: &str,
    pids: &[u32],
    properties: &[&[&str]],
) -> Vec<String> {
    // The unit disappears by itself once it is empty, even after a failure.
    let mut arguments: Vec<String> = ["ssa(sv)a(sa(sv))", name, "fail"]
        .map(str::to_string)
        .to_vec();
    arguments.push((properties.len() + 3).to_string());
    arguments.extend(["Description", "s", description].map(str::to_string));
    arguments.extend(["CollectMode", "s", "inactive-or-failed"].map(str::to_string));
    arguments.extend(["PIDs", "au"].map(str::to_string));
    arguments.push(pids.len().to_string());
    arguments.extend(pids.iter().map(u32::to_string));
    arguments.extend(
        properties
            .iter()
            .copied()
            .flatten()
            .map(ToString::to_string),
    );
    // No auxiliary units.
    arguments.push("0".to_string());
    arguments
}

enum CallError {
    Failed(String),
    Rejected(String),
}

impl CallError {
    fn into_message(self) -> String {
        match self {
            Self::Failed(message) | Self::Rejected(message) => message,
        }
    }
}

/// `busctl` ships with systemd and saves a D-Bus dependency.
fn call(arguments: &[String]) -> Result<(), CallError> {
    let output = Command::new("busctl")
        .args(["--user", "--quiet", "--timeout=5", "call"])
        .args(["org.freedesktop.systemd1", "/org/freedesktop/systemd1"])
        .args(["org.freedesktop.systemd1.Manager", "StartTransientUnit"])
        .args(arguments)
        .stdin(Stdio::null())
        .output()
        .map_err(|err| CallError::Failed(format!("busctl: {err}")))?;
    if output.status.success() {
        return Ok(());
    }
    Err(CallError::Rejected(
        String::from_utf8_lossy(&output.stderr).trim().to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_scope_is_stable_and_differs_between_servers() {
        let name = server_scope_name("/home/user/.config/gmux/gmux.sock");
        // A replacement server built from other sources must compute the same.
        assert_eq!(name, "gmux-server-a909589ab6614510.scope");
        assert_ne!(name, server_scope_name("/tmp/gmux.sock"));
    }

    #[test]
    fn server_outside_the_user_manager_moves_only_when_the_user_lingers() {
        let desktop = "/user.slice/user-1000.slice/user@1000.service/app.slice/app-term.scope";
        let login = "/user.slice/user-1000.slice/session-3.scope";
        assert!(survives_as_long(desktop, false));
        assert!(!survives_as_long(login, false));
        assert!(survives_as_long(login, true));
    }

    #[test]
    fn control_group_is_read_from_the_unified_hierarchy() {
        let hybrid = "12:memory:/a\n1:name=systemd:/b\n0::/user.slice/x.scope\n";
        assert_eq!(
            parse_control_group(hybrid).as_deref(),
            Some("/user.slice/x.scope")
        );
        assert_eq!(parse_control_group("1:name=systemd:/b\n"), None);
    }

    #[test]
    fn start_scope_arguments_count_properties_and_pids() {
        let arguments = start_scope_arguments(
            "a.scope",
            "a pane",
            &[7, 9],
            &[&["Before", "as", "1", "b.scope"]],
        );
        assert_eq!(
            arguments.join("|"),
            "ssa(sv)a(sa(sv))|a.scope|fail|4|Description|s|a pane|CollectMode|s|\
             inactive-or-failed|PIDs|au|2|7|9|Before|as|1|b.scope|0"
        );
    }

    #[test]
    fn panes_are_ignored_until_isolation_starts() {
        assert!(WORKER.get().is_none());
        isolate_pane(std::process::id());
        assert!(WORKER.get().is_none());
    }
}
