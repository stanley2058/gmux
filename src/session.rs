use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub const SESSION_ENV_VAR: &str = "GMUX_SESSION";
pub const DEFAULT_SESSION_NAME: &str = "default";

const MAX_SESSION_NAME_LEN: usize = 64;
/// A server can need seconds to write the screen history of many panes.
const STOP_WAIT_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_WAIT_POLL: Duration = Duration::from_millis(25);
const MIN_SOCKET_TIMEOUT: Duration = Duration::from_millis(1);
const SESSION_OWNED_FILES: &[&str] = &[
    "session.json",
    "session-history.json",
    "gmux.sock",
    "gmux-client.sock",
];

static EXPLICIT_SESSION_REQUESTED: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SessionInfo {
    pub name: String,
    pub default: bool,
    pub running: bool,
    pub socket_path: String,
    pub session_dir: String,
}

pub fn configure_from_args(args: &[String]) -> Result<Vec<String>, String> {
    let mut cleaned = Vec::with_capacity(args.len());
    if let Some(program) = args.first() {
        cleaned.push(program.clone());
    }

    if matches!(args.get(1).map(String::as_str), Some("new" | "attach")) {
        let command = args.get(1).map(String::as_str).unwrap_or("attach");
        if args[2..]
            .iter()
            .any(|arg| matches!(arg.as_str(), "help" | "--help" | "-h"))
        {
            return Ok(args.to_vec());
        }
        let session_flag = if command == "new" { "-s" } else { "-t" };
        let mut rest = args[2..].to_vec();
        if command == "attach" {
            crate::client::set_attach_options(take_attach_options(&mut rest));
        }
        let session = parse_launch_session_arg(&rest, session_flag, command)?;
        if let Some(name) = session {
            apply_explicit_name(&name)?;
        }
        return Ok(cleaned);
    }

    if args.get(1).map(String::as_str) == Some("session")
        && args.get(2).map(String::as_str) == Some("attach")
    {
        if args[3..]
            .iter()
            .any(|arg| matches!(arg.as_str(), "help" | "--help" | "-h"))
        {
            return Ok(args.to_vec());
        }
        let mut rest = args[3..].to_vec();
        crate::client::set_attach_options(take_attach_options(&mut rest));
        let [name] = rest.as_slice() else {
            return Err(
                "usage: gmux session attach <name> [-r|--read-only] [-d|--detach-others]"
                    .to_string(),
            );
        };
        apply_explicit_name(name)?;
        return Ok(cleaned);
    }

    let mut requested_session = None;
    let mut index = 1;
    while index < args.len() {
        let arg = &args[index];
        if arg == "--" {
            cleaned.extend_from_slice(&args[index..]);
            break;
        }
        if arg == "--session" {
            let Some(value) = args.get(index + 1) else {
                return Err("missing value for --session".to_string());
            };
            requested_session = Some(value.clone());
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--session=") {
            requested_session = Some(value.to_string());
            index += 1;
            continue;
        }

        cleaned.push(arg.clone());
        index += 1;
    }

    if let Some(session) = requested_session {
        apply_explicit_name(&session)?;
    } else if std::env::var_os(crate::api::SOCKET_PATH_ENV_VAR).is_some() {
        EXPLICIT_SESSION_REQUESTED.store(false, Ordering::Relaxed);
    } else if let Ok(session) = std::env::var(SESSION_ENV_VAR) {
        if normalize_name(&session)?.is_none() {
            std::env::remove_var(SESSION_ENV_VAR);
        }
        EXPLICIT_SESSION_REQUESTED.store(false, Ordering::Relaxed);
    } else {
        EXPLICIT_SESSION_REQUESTED.store(false, Ordering::Relaxed);
    }

    Ok(cleaned)
}

fn take_attach_options(args: &mut Vec<String>) -> crate::protocol::AttachOptions {
    let mut options = crate::protocol::AttachOptions::default();
    args.retain(|arg| match arg.as_str() {
        "-r" | "--read-only" => {
            options.read_only = true;
            false
        }
        "-d" | "--detach-others" => {
            options.detach_others = true;
            false
        }
        _ => true,
    });
    options
}

fn parse_launch_session_arg(
    args: &[String],
    short_flag: &str,
    command: &str,
) -> Result<Option<String>, String> {
    let usage = match command {
        "attach" => {
            "usage: gmux attach [-t name] [-r|--read-only] [-d|--detach-others]".to_string()
        }
        _ => format!("usage: gmux {command} [{short_flag} name]"),
    };
    let mut session = None;
    let mut index = 0;
    while index < args.len() {
        match args[index].as_str() {
            flag if flag == short_flag || flag == "--session" || flag == "--target" => {
                let Some(value) = args.get(index + 1) else {
                    return Err(format!("missing value for {flag}"));
                };
                if session.replace(value.clone()).is_some() {
                    return Err(usage);
                }
                index += 2;
            }
            value if value.starts_with(&format!("{short_flag}=")) => {
                let value = value
                    .split_once('=')
                    .map(|(_, value)| value.to_string())
                    .unwrap_or_default();
                if session.replace(value).is_some() {
                    return Err(usage);
                }
                index += 1;
            }
            value if value.starts_with("--session=") || value.starts_with("--target=") => {
                let value = value
                    .split_once('=')
                    .map(|(_, value)| value.to_string())
                    .unwrap_or_default();
                if session.replace(value).is_some() {
                    return Err(usage);
                }
                index += 1;
            }
            _ => return Err(usage),
        }
    }
    Ok(session)
}

pub fn active_name() -> Option<String> {
    std::env::var(SESSION_ENV_VAR)
        .ok()
        .filter(|name| name != DEFAULT_SESSION_NAME)
        .filter(|name| validate_name(name).is_ok())
}

pub fn active_display_name() -> String {
    active_name().unwrap_or_else(|| DEFAULT_SESSION_NAME.to_string())
}

pub fn local_attach_command() -> String {
    match active_name() {
        Some(name) => format!("gmux session attach {name}"),
        None => "gmux".to_string(),
    }
}

pub fn local_stop_command() -> String {
    stop_command_for(active_name().as_deref())
}

pub fn stop_command_for(name: Option<&str>) -> String {
    match name {
        Some(name) => format!("gmux session stop {name}"),
        None => "gmux server stop".to_string(),
    }
}

fn update_guidance(handoff_command: &str, stop_command: &str, restart: &str) -> String {
    format!(
        "Run `{handoff_command}` to move the running panes to the new version.\nIf that fails, run `{stop_command}`, which ends pane processes, then {restart}."
    )
}

pub fn active_restart_after_update_guidance() -> String {
    const HANDOFF: &str = "server live-handoff";
    if !explicit_session_requested() {
        if let Ok(socket_path) = std::env::var(crate::api::SOCKET_PATH_ENV_VAR) {
            let gmux = format!("{}={socket_path} gmux", crate::api::SOCKET_PATH_ENV_VAR);
            return update_guidance(
                &format!("{gmux} {HANDOFF}"),
                &format!("{gmux} server stop"),
                "restart Gmux with the same socket override",
            );
        }
    }

    let handoff = match active_name() {
        Some(name) => format!("gmux --session {name} {HANDOFF}"),
        None => format!("gmux {HANDOFF}"),
    };
    update_guidance(
        &handoff,
        &local_stop_command(),
        &format!("run `{}` again", local_attach_command()),
    )
}

pub fn explicit_session_requested() -> bool {
    EXPLICIT_SESSION_REQUESTED.load(Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn clear_explicit_session_for_test() {
    EXPLICIT_SESSION_REQUESTED.store(false, Ordering::Relaxed);
}

pub fn data_dir() -> PathBuf {
    data_dir_for(active_name().as_deref())
}

pub fn data_dir_for(name: Option<&str>) -> PathBuf {
    let config_dir = crate::config::config_dir();
    match name {
        Some(name) => config_dir.join("sessions").join(name),
        None => config_dir,
    }
}

pub fn api_socket_path_for(name: Option<&str>) -> PathBuf {
    data_dir_for(name).join("gmux.sock")
}

pub fn active_api_socket_path() -> PathBuf {
    if explicit_session_requested() {
        return api_socket_path_for(active_name().as_deref());
    }
    if let Ok(path) = std::env::var(crate::api::SOCKET_PATH_ENV_VAR) {
        return PathBuf::from(path);
    }
    api_socket_path_for(active_name().as_deref())
}

pub fn client_socket_path_for(name: Option<&str>) -> PathBuf {
    data_dir_for(name).join("gmux-client.sock")
}

pub fn list_sessions() -> std::io::Result<Vec<SessionInfo>> {
    let mut sessions = vec![session_info(None)];
    let sessions_dir = crate::config::config_dir().join("sessions");
    let entries = match std::fs::read_dir(&sessions_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(sessions),
        Err(err) => return Err(err),
    };

    let mut names = Vec::new();
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name != DEFAULT_SESSION_NAME && validate_name(&name).is_ok() {
            names.push(name);
        }
    }
    names.sort();
    sessions.extend(names.iter().map(|name| session_info(Some(name))));
    Ok(sessions)
}

pub fn session_info(name: Option<&str>) -> SessionInfo {
    let default = name.is_none();
    let display_name = name.unwrap_or(DEFAULT_SESSION_NAME).to_string();
    let socket_path = api_socket_path_for(name);
    let session_dir = data_dir_for(name);
    SessionInfo {
        name: display_name,
        default,
        running: is_running_at(&socket_path),
        socket_path: socket_path.display().to_string(),
        session_dir: session_dir.display().to_string(),
    }
}

pub fn parse_target_name(name: &str) -> Result<Option<String>, String> {
    normalize_name(name)
}

pub fn stop_session(name: Option<&str>) -> Result<SessionInfo, String> {
    stop_session_with_timeout(name, STOP_WAIT_TIMEOUT)
}

fn stop_session_with_timeout(name: Option<&str>, timeout: Duration) -> Result<SessionInfo, String> {
    let deadline = Instant::now() + timeout;
    let socket_path = api_socket_path_for(name);
    let request = serde_json::json!({
        "id": "cli:session:stop",
        "method": "server.stop",
        "params": {}
    });
    let stream = UnixStream::connect(&socket_path).map_err(|err| {
        format!(
            "session {} is not running or cannot be reached at {}: {err}",
            name.unwrap_or(DEFAULT_SESSION_NAME),
            socket_path.display()
        )
    })?;
    let stop_response = send_stop_request(stream, &request, deadline)?;
    if let Some(response) = stop_response {
        if let Some(error) = response.get("error") {
            return Err(error.to_string());
        }
    }
    if !wait_until_stopped_until(&socket_path, deadline) {
        return Err(format!(
            "session {} did not stop within {}ms; socket is still reachable at {}",
            name.unwrap_or(DEFAULT_SESSION_NAME),
            timeout.as_millis(),
            socket_path.display()
        ));
    }
    Ok(session_info(name))
}

pub fn delete_session(name: &str) -> Result<SessionInfo, String> {
    let target = parse_target_name(name)?;
    let socket_path = api_socket_path_for(target.as_deref());
    if is_running_at(&socket_path) {
        return Err(format!(
            "session {name} is running; stop it before deleting"
        ));
    }
    let info = session_info(target.as_deref());
    if target.is_none() {
        clear_session_owned_files(None)?;
        return Ok(info);
    }

    let dir = data_dir_for(target.as_deref());
    match std::fs::remove_dir_all(&dir) {
        Ok(()) => Ok(info),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(info),
        Err(err) => Err(err.to_string()),
    }
}

pub fn rename_session(old_name: &str, new_name: &str) -> Result<SessionInfo, String> {
    let old_target = parse_target_name(old_name)?;
    let new_target = parse_target_name(new_name)?;
    if old_name == new_name {
        return Err("session names must be different".to_string());
    }

    let old_socket_path = api_socket_path_for(old_target.as_deref());
    if is_running_at(&old_socket_path) {
        return Err(format!(
            "session {old_name} is running; stop it before renaming"
        ));
    }
    let new_socket_path = api_socket_path_for(new_target.as_deref());
    if is_running_at(&new_socket_path) {
        return Err(format!(
            "session {new_name} is running; stop it before renaming"
        ));
    }

    match (old_target.as_deref(), new_target.as_deref()) {
        (Some(old_name), Some(new_name)) => rename_named_session_dir(old_name, new_name)?,
        (None, Some(new_name)) => rename_default_session_to_named(new_name)?,
        (Some(old_name), None) => rename_named_session_to_default(old_name)?,
        (None, None) => return Err("session names must be different".to_string()),
    }

    Ok(session_info(new_target.as_deref()))
}

fn rename_named_session_dir(old_name: &str, new_name: &str) -> Result<(), String> {
    let old_dir = data_dir_for(Some(old_name));
    if !old_dir.is_dir() {
        return Err(format!("session {old_name} does not exist"));
    }
    let new_dir = data_dir_for(Some(new_name));
    if new_dir.exists() {
        return Err(format!("session {new_name} already exists"));
    }

    if let Some(parent) = new_dir.parent() {
        std::fs::create_dir_all(parent).map_err(|err| err.to_string())?;
    }
    std::fs::rename(&old_dir, &new_dir).map_err(|err| err.to_string())
}

fn rename_default_session_to_named(new_name: &str) -> Result<(), String> {
    let new_dir = data_dir_for(Some(new_name));
    if new_dir.exists() {
        return Err(format!("session {new_name} already exists"));
    }
    move_session_owned_files(None, Some(new_name))
}

fn rename_named_session_to_default(old_name: &str) -> Result<(), String> {
    let old_dir = data_dir_for(Some(old_name));
    if !old_dir.is_dir() {
        return Err(format!("session {old_name} does not exist"));
    }
    if session_owned_paths(None).iter().any(|path| path.exists()) {
        return Err(format!("session {DEFAULT_SESSION_NAME} already exists"));
    }
    move_session_owned_files(Some(old_name), None)?;
    match std::fs::remove_dir_all(&old_dir) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err.to_string()),
    }
}

fn move_session_owned_files(from: Option<&str>, to: Option<&str>) -> Result<(), String> {
    let to_dir = data_dir_for(to);
    std::fs::create_dir_all(&to_dir).map_err(|err| err.to_string())?;
    let from_paths = session_owned_paths(from);
    let to_paths = session_owned_paths(to);
    for (from_path, to_path) in from_paths.iter().zip(to_paths.iter()) {
        if from_path.exists() && to_path.exists() {
            return Err(format!(
                "session file already exists: {}",
                to_path.display()
            ));
        }
    }
    for (from_path, to_path) in from_paths.iter().zip(to_paths.iter()) {
        if from_path.exists() {
            std::fs::rename(from_path, to_path).map_err(|err| err.to_string())?;
        }
    }
    move_session_backups(from, to)
}

/// Recovery copies stay behind when a session is closed, so they do not count
/// as an existing session and are merged into those of the new name.
fn move_session_backups(from: Option<&str>, to: Option<&str>) -> Result<(), String> {
    let from_dir = session_backup_dir(from);
    let entries = match std::fs::read_dir(&from_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err.to_string()),
    };
    let to_dir = session_backup_dir(to);
    std::fs::create_dir_all(&to_dir).map_err(|err| err.to_string())?;
    for entry in entries {
        let entry = entry.map_err(|err| err.to_string())?;
        std::fs::rename(entry.path(), to_dir.join(entry.file_name()))
            .map_err(|err| err.to_string())?;
    }
    std::fs::remove_dir(&from_dir).map_err(|err| err.to_string())
}

fn session_backup_dir(name: Option<&str>) -> PathBuf {
    data_dir_for(name).join(crate::persist::BACKUP_DIR_NAME)
}

fn clear_session_owned_files(name: Option<&str>) -> Result<(), String> {
    match std::fs::remove_dir_all(session_backup_dir(name)) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.to_string()),
    }
    for path in session_owned_paths(name) {
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.to_string()),
        }
    }
    Ok(())
}

fn session_owned_paths(name: Option<&str>) -> Vec<PathBuf> {
    let dir = data_dir_for(name);
    SESSION_OWNED_FILES
        .iter()
        .map(|file_name| dir.join(file_name))
        .collect()
}

fn send_stop_request(
    mut stream: UnixStream,
    request: &serde_json::Value,
    deadline: Instant,
) -> Result<Option<serde_json::Value>, String> {
    let Some(write_timeout) = socket_timeout_until(deadline) else {
        return Ok(None);
    };
    if let Err(err) = stream.set_write_timeout(Some(write_timeout)) {
        if err.kind() != std::io::ErrorKind::InvalidInput {
            return Err(err.to_string());
        }
    }

    let response = send_stop_request_inner(&mut stream, request, deadline);
    match response {
        Ok(Some(line)) => serde_json::from_str(&line)
            .map(Some)
            .map_err(|err| err.to_string()),
        Ok(None) => Ok(None),
        Err(err) if stop_request_error_allows_wait(&err) => Ok(None),
        Err(err) => Err(err.to_string()),
    }
}

fn send_stop_request_inner(
    stream: &mut UnixStream,
    request: &serde_json::Value,
    deadline: Instant,
) -> std::io::Result<Option<String>> {
    stream.write_all(request.to_string().as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let Some(read_timeout) = socket_timeout_until(deadline) else {
        return Ok(None);
    };
    if let Err(err) = stream.set_read_timeout(Some(read_timeout)) {
        if err.kind() == std::io::ErrorKind::InvalidInput {
            return Ok(None);
        }
        return Err(err);
    }

    let mut line = String::new();
    let bytes_read = BufReader::new(stream).read_line(&mut line)?;
    if bytes_read == 0 {
        return Ok(None);
    }
    Ok(Some(line))
}

fn stop_request_error_allows_wait(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::BrokenPipe
            | std::io::ErrorKind::ConnectionReset
            | std::io::ErrorKind::UnexpectedEof
            | std::io::ErrorKind::NotConnected
            | std::io::ErrorKind::TimedOut
            | std::io::ErrorKind::WouldBlock
    )
}

fn is_running_at(socket_path: &Path) -> bool {
    socket_path.exists() && UnixStream::connect(socket_path).is_ok()
}

/// Waits until nothing accepts connections on these sockets.
pub(crate) fn wait_until_stopped(sockets: &[PathBuf]) -> bool {
    let deadline = Instant::now() + STOP_WAIT_TIMEOUT;
    sockets
        .iter()
        .all(|socket| wait_until_stopped_until(socket, deadline))
}

fn wait_until_stopped_until(socket_path: &Path, deadline: Instant) -> bool {
    while Instant::now() < deadline {
        if !is_running_at(socket_path) {
            return true;
        }
        std::thread::sleep(STOP_WAIT_POLL.min(time_until(deadline)));
    }
    !is_running_at(socket_path)
}

fn time_until(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

fn socket_timeout_until(deadline: Instant) -> Option<Duration> {
    socket_timeout_from_remaining(time_until(deadline))
}

fn socket_timeout_from_remaining(remaining: Duration) -> Option<Duration> {
    if remaining.is_zero() {
        return None;
    }
    Some(remaining.max(MIN_SOCKET_TIMEOUT))
}

pub fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("session name cannot be empty".to_string());
    }
    if name.len() > MAX_SESSION_NAME_LEN {
        return Err(format!(
            "session name cannot be longer than {MAX_SESSION_NAME_LEN} bytes"
        ));
    }
    if name == "." || name == ".." {
        return Err("session name cannot be . or ..".to_string());
    }
    if !name
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-'))
    {
        return Err(
            "session name may only contain ASCII letters, numbers, '.', '_' and '-'".to_string(),
        );
    }
    Ok(())
}

fn apply_explicit_name(name: &str) -> Result<(), String> {
    let session = normalize_name(name)?;
    if let Some(session) = session {
        std::env::set_var(SESSION_ENV_VAR, session);
    } else {
        std::env::remove_var(SESSION_ENV_VAR);
    }
    EXPLICIT_SESSION_REQUESTED.store(true, Ordering::Relaxed);
    Ok(())
}

fn normalize_name(name: &str) -> Result<Option<String>, String> {
    if name == DEFAULT_SESSION_NAME {
        return Ok(None);
    }
    validate_name(name)?;
    Ok(Some(name.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attach_options_are_separate_from_the_session_name() {
        for (line, read_only, detach_others, rest) in [
            ("-t work", false, false, "-t work"),
            ("-r -t work -d", true, true, "-t work"),
            ("--read-only work", true, false, "work"),
            ("work --detach-others", false, true, "work"),
        ] {
            let mut args = line.split(' ').map(str::to_string).collect();
            let options = take_attach_options(&mut args);
            assert_eq!(options.read_only, read_only, "{line}");
            assert_eq!(options.detach_others, detach_others, "{line}");
            assert_eq!(args.join(" "), rest);
        }
    }

    #[test]
    fn active_display_name_uses_default_when_session_env_is_absent() {
        let _guard = crate::test_support::env_lock();
        std::env::remove_var(SESSION_ENV_VAR);

        assert_eq!(active_display_name(), DEFAULT_SESSION_NAME);
    }

    #[test]
    fn active_display_name_uses_named_session() {
        let _guard = crate::test_support::env_lock();
        std::env::set_var(SESSION_ENV_VAR, "work");

        assert_eq!(active_display_name(), "work");

        std::env::remove_var(SESSION_ENV_VAR);
    }

    #[test]
    fn stop_request_errors_wait_for_socket_state() {
        for kind in [
            std::io::ErrorKind::BrokenPipe,
            std::io::ErrorKind::ConnectionReset,
            std::io::ErrorKind::UnexpectedEof,
            std::io::ErrorKind::NotConnected,
            std::io::ErrorKind::TimedOut,
            std::io::ErrorKind::WouldBlock,
        ] {
            let err = std::io::Error::from(kind);
            assert!(stop_request_error_allows_wait(&err), "{kind:?}");
        }
    }

    #[test]
    fn socket_timeouts_are_never_zero_duration() {
        assert_eq!(socket_timeout_from_remaining(Duration::ZERO), None);
        assert_eq!(
            socket_timeout_from_remaining(Duration::from_nanos(1)),
            Some(MIN_SOCKET_TIMEOUT)
        );
        assert_eq!(
            socket_timeout_from_remaining(Duration::from_millis(10)),
            Some(Duration::from_millis(10))
        );
    }

    #[test]
    fn stop_request_empty_response_waits_for_socket_state() {
        let (client, server) = UnixStream::pair().unwrap();
        let handle = std::thread::spawn(move || {
            let mut request = String::new();
            let _ = BufReader::new(server).read_line(&mut request);
            request
        });
        let request = serde_json::json!({
            "id": "cli:session:stop",
            "method": "server.stop",
            "params": {}
        });

        assert_eq!(
            send_stop_request(
                client,
                &request,
                Instant::now() + Duration::from_millis(100)
            )
            .unwrap(),
            None
        );
        assert!(handle.join().unwrap().contains("server.stop"));
    }

    #[test]
    fn stop_session_times_out_when_socket_stays_open_without_response() {
        let _guard = crate::test_support::env_lock();
        let config_home = PathBuf::from(format!("/tmp/hs-stop-open-{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", &config_home);
        let session_name = "silent";
        let socket_path = api_socket_path_for(Some(session_name));
        std::fs::create_dir_all(socket_path.parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(&socket_path);
        let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let keep_running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let keep_running_for_thread = keep_running.clone();
        let handle = std::thread::spawn(move || {
            let mut held_streams = Vec::new();
            while keep_running_for_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        if let Ok(reader_stream) = stream.try_clone() {
                            let mut request = String::new();
                            match BufReader::new(reader_stream).read_line(&mut request) {
                                Ok(0) => continue,
                                Ok(_) if request.contains("server.stop") => {
                                    held_streams.push(stream)
                                }
                                Ok(_) => {}
                                Err(_) => continue,
                            }
                        }
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let err = stop_session_with_timeout(Some(session_name), Duration::from_millis(75))
            .expect_err("silent session should fail after timeout");

        assert!(err.contains("did not stop"), "{err}");
        keep_running.store(false, Ordering::Relaxed);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&config_home);
        std::env::remove_var("XDG_CONFIG_HOME");
    }

    #[test]
    fn configure_from_args_removes_global_session_option() {
        let _guard = crate::test_support::env_lock();
        std::env::remove_var(SESSION_ENV_VAR);
        clear_explicit_session_for_test();
        let args = vec![
            "gmux".to_string(),
            "--session".to_string(),
            "work".to_string(),
            "workspace".to_string(),
            "list".to_string(),
        ];

        let cleaned = configure_from_args(&args).unwrap();

        assert_eq!(std::env::var(SESSION_ENV_VAR).as_deref(), Ok("work"));
        assert!(explicit_session_requested());
        assert_eq!(cleaned, vec!["gmux", "workspace", "list"]);
        std::env::remove_var(SESSION_ENV_VAR);
        clear_explicit_session_for_test();
    }

    #[test]
    fn configure_from_args_accepts_equals_form() {
        let _guard = crate::test_support::env_lock();
        std::env::remove_var(SESSION_ENV_VAR);
        clear_explicit_session_for_test();
        let args = vec![
            "gmux".to_string(),
            "server".to_string(),
            "stop".to_string(),
            "--session=api".to_string(),
        ];

        let cleaned = configure_from_args(&args).unwrap();

        assert_eq!(std::env::var(SESSION_ENV_VAR).as_deref(), Ok("api"));
        assert!(explicit_session_requested());
        assert_eq!(cleaned, vec!["gmux", "server", "stop"]);
        std::env::remove_var(SESSION_ENV_VAR);
        clear_explicit_session_for_test();
    }

    #[test]
    fn configure_from_args_preserves_child_session_option_after_separator() {
        let _guard = crate::test_support::env_lock();
        std::env::remove_var(SESSION_ENV_VAR);
        clear_explicit_session_for_test();
        let args = vec![
            "gmux".to_string(),
            "agent".to_string(),
            "start".to_string(),
            "repro".to_string(),
            "--".to_string(),
            "/bin/echo".to_string(),
            "--session".to_string(),
            "child-session".to_string(),
        ];

        let cleaned = configure_from_args(&args).unwrap();

        assert_eq!(cleaned, args);
        assert!(std::env::var(SESSION_ENV_VAR).is_err());
        assert!(!explicit_session_requested());
    }

    #[test]
    fn configure_from_args_preserves_child_session_equals_option_after_separator() {
        let _guard = crate::test_support::env_lock();
        std::env::remove_var(SESSION_ENV_VAR);
        clear_explicit_session_for_test();
        let args = vec![
            "gmux".to_string(),
            "agent".to_string(),
            "start".to_string(),
            "repro".to_string(),
            "--".to_string(),
            "/bin/echo".to_string(),
            "--session=child-session".to_string(),
        ];

        let cleaned = configure_from_args(&args).unwrap();

        assert_eq!(cleaned, args);
        assert!(std::env::var(SESSION_ENV_VAR).is_err());
        assert!(!explicit_session_requested());
    }

    #[test]
    fn configure_from_args_rewrites_session_attach_to_default_launch() {
        let _guard = crate::test_support::env_lock();
        std::env::set_var(SESSION_ENV_VAR, "bad/name");
        std::env::set_var(crate::api::SOCKET_PATH_ENV_VAR, "/tmp/inherited.sock");
        clear_explicit_session_for_test();
        let args = vec![
            "gmux".to_string(),
            "session".to_string(),
            "attach".to_string(),
            "work".to_string(),
        ];

        let cleaned = configure_from_args(&args).unwrap();

        assert_eq!(std::env::var(SESSION_ENV_VAR).as_deref(), Ok("work"));
        assert!(explicit_session_requested());
        assert_eq!(cleaned, vec!["gmux"]);
        std::env::remove_var(SESSION_ENV_VAR);
        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);
        clear_explicit_session_for_test();
    }

    #[test]
    fn configure_from_args_rewrites_new_alias_to_default_launch() {
        let _guard = crate::test_support::env_lock();
        std::env::remove_var(SESSION_ENV_VAR);
        std::env::set_var(crate::api::SOCKET_PATH_ENV_VAR, "/tmp/inherited.sock");
        clear_explicit_session_for_test();
        let args = vec![
            "gmux".to_string(),
            "new".to_string(),
            "-s".to_string(),
            "work".to_string(),
        ];

        let cleaned = configure_from_args(&args).unwrap();

        assert_eq!(std::env::var(SESSION_ENV_VAR).as_deref(), Ok("work"));
        assert!(explicit_session_requested());
        assert_eq!(cleaned, vec!["gmux"]);
        std::env::remove_var(SESSION_ENV_VAR);
        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);
        clear_explicit_session_for_test();
    }

    #[test]
    fn configure_from_args_rewrites_attach_alias_to_default_launch() {
        let _guard = crate::test_support::env_lock();
        std::env::remove_var(SESSION_ENV_VAR);
        std::env::set_var(crate::api::SOCKET_PATH_ENV_VAR, "/tmp/inherited.sock");
        clear_explicit_session_for_test();
        let args = vec![
            "gmux".to_string(),
            "attach".to_string(),
            "--target=work".to_string(),
        ];

        let cleaned = configure_from_args(&args).unwrap();

        assert_eq!(std::env::var(SESSION_ENV_VAR).as_deref(), Ok("work"));
        assert!(explicit_session_requested());
        assert_eq!(cleaned, vec!["gmux"]);
        std::env::remove_var(SESSION_ENV_VAR);
        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);
        clear_explicit_session_for_test();
    }

    #[test]
    fn configure_from_args_leaves_launch_alias_help_for_cli_dispatch() {
        let _guard = crate::test_support::env_lock();
        std::env::remove_var(SESSION_ENV_VAR);
        clear_explicit_session_for_test();
        let args = vec!["gmux".to_string(), "new".to_string(), "-h".to_string()];

        let cleaned = configure_from_args(&args).unwrap();

        assert_eq!(cleaned, args);
        assert!(!explicit_session_requested());
    }

    #[test]
    fn configure_from_args_leaves_session_attach_help_for_cli_dispatch() {
        let _guard = crate::test_support::env_lock();
        std::env::remove_var(SESSION_ENV_VAR);
        clear_explicit_session_for_test();
        let args = vec![
            "gmux".to_string(),
            "session".to_string(),
            "attach".to_string(),
            "-h".to_string(),
        ];

        let cleaned = configure_from_args(&args).unwrap();

        assert_eq!(cleaned, args);
        assert!(!explicit_session_requested());
    }

    #[test]
    fn configure_from_args_maps_default_session_name_to_default_path() {
        let _guard = crate::test_support::env_lock();
        let config_home =
            std::env::temp_dir().join(format!("gmux-session-default-{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", &config_home);
        std::env::set_var(SESSION_ENV_VAR, "work");
        clear_explicit_session_for_test();
        std::env::set_var(crate::api::SOCKET_PATH_ENV_VAR, "/tmp/inherited.sock");
        let args = vec![
            "gmux".to_string(),
            "--session".to_string(),
            DEFAULT_SESSION_NAME.to_string(),
            "workspace".to_string(),
            "list".to_string(),
        ];

        let cleaned = configure_from_args(&args).unwrap();

        assert_eq!(cleaned, vec!["gmux", "workspace", "list"]);
        assert!(std::env::var(SESSION_ENV_VAR).is_err());
        assert!(explicit_session_requested());
        assert_eq!(
            active_api_socket_path(),
            config_home
                .join(crate::config::app_dir_name())
                .join("gmux.sock")
        );
        std::env::remove_var("XDG_CONFIG_HOME");
        std::env::remove_var(SESSION_ENV_VAR);
        clear_explicit_session_for_test();
        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);
    }

    #[test]
    fn env_session_does_not_mark_session_explicit() {
        let _guard = crate::test_support::env_lock();
        std::env::set_var(SESSION_ENV_VAR, "env-session");
        EXPLICIT_SESSION_REQUESTED.store(true, Ordering::Relaxed);
        let args = vec![
            "gmux".to_string(),
            "workspace".to_string(),
            "list".to_string(),
        ];

        let cleaned = configure_from_args(&args).unwrap();

        assert_eq!(cleaned, vec!["gmux", "workspace", "list"]);
        assert_eq!(std::env::var(SESSION_ENV_VAR).as_deref(), Ok("env-session"));
        assert!(!explicit_session_requested());
        std::env::remove_var(SESSION_ENV_VAR);
    }

    #[test]
    fn env_default_session_name_uses_default_path() {
        let _guard = crate::test_support::env_lock();
        let config_home =
            std::env::temp_dir().join(format!("gmux-env-session-default-{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", &config_home);
        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);
        std::env::set_var(SESSION_ENV_VAR, DEFAULT_SESSION_NAME);
        EXPLICIT_SESSION_REQUESTED.store(true, Ordering::Relaxed);
        let args = vec![
            "gmux".to_string(),
            "workspace".to_string(),
            "list".to_string(),
        ];

        let cleaned = configure_from_args(&args).unwrap();

        assert_eq!(cleaned, vec!["gmux", "workspace", "list"]);
        assert!(std::env::var(SESSION_ENV_VAR).is_err());
        assert!(!explicit_session_requested());
        assert_eq!(
            active_api_socket_path(),
            config_home
                .join(crate::config::app_dir_name())
                .join("gmux.sock")
        );
        std::env::remove_var("XDG_CONFIG_HOME");
        std::env::remove_var(SESSION_ENV_VAR);
        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);
        clear_explicit_session_for_test();
    }

    #[test]
    fn local_attach_command_uses_default_launch_for_default_session() {
        let _guard = crate::test_support::env_lock();
        std::env::remove_var(SESSION_ENV_VAR);

        assert_eq!(local_attach_command(), "gmux");
    }

    #[test]
    fn local_attach_command_uses_session_attach_for_named_session() {
        let _guard = crate::test_support::env_lock();
        std::env::set_var(SESSION_ENV_VAR, "work");

        assert_eq!(local_attach_command(), "gmux session attach work");

        std::env::remove_var(SESSION_ENV_VAR);
    }

    #[test]
    fn local_stop_command_uses_server_stop_for_default_session() {
        let _guard = crate::test_support::env_lock();
        std::env::remove_var(SESSION_ENV_VAR);

        assert_eq!(local_stop_command(), "gmux server stop");

        std::env::remove_var(SESSION_ENV_VAR);
    }

    #[test]
    fn local_stop_command_uses_session_stop_for_named_session() {
        let _guard = crate::test_support::env_lock();
        std::env::set_var(SESSION_ENV_VAR, "work");

        assert_eq!(local_stop_command(), "gmux session stop work");

        std::env::remove_var(SESSION_ENV_VAR);
    }

    #[test]
    fn update_guidance_prefers_a_live_handoff_of_the_active_session() {
        let _guard = crate::test_support::env_lock();
        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);
        std::env::set_var(SESSION_ENV_VAR, "work");
        clear_explicit_session_for_test();

        assert_eq!(
            active_restart_after_update_guidance(),
            "Run `gmux --session work server live-handoff` to move the running panes to the new version.\nIf that fails, run `gmux session stop work`, which ends pane processes, then run `gmux session attach work` again."
        );

        std::env::remove_var(SESSION_ENV_VAR);
    }

    #[test]
    fn update_guidance_respects_socket_override() {
        let _guard = crate::test_support::env_lock();
        std::env::set_var(crate::api::SOCKET_PATH_ENV_VAR, "/tmp/custom-gmux.sock");
        std::env::remove_var(SESSION_ENV_VAR);
        clear_explicit_session_for_test();

        assert_eq!(
            active_restart_after_update_guidance(),
            "Run `GMUX_SOCKET_PATH=/tmp/custom-gmux.sock gmux server live-handoff` to move the running panes to the new version.\nIf that fails, run `GMUX_SOCKET_PATH=/tmp/custom-gmux.sock gmux server stop`, which ends pane processes, then restart Gmux with the same socket override."
        );

        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);
    }

    #[test]
    fn explicit_session_socket_ignores_inherited_socket_override() {
        let _guard = crate::test_support::env_lock();
        let config_home =
            std::env::temp_dir().join(format!("gmux-session-precedence-{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", &config_home);
        std::env::set_var(SESSION_ENV_VAR, "work");
        EXPLICIT_SESSION_REQUESTED.store(true, Ordering::Relaxed);
        std::env::set_var(crate::api::SOCKET_PATH_ENV_VAR, "/tmp/inherited.sock");

        let path = active_api_socket_path();

        assert_eq!(
            path,
            config_home
                .join(crate::config::app_dir_name())
                .join("sessions")
                .join("work")
                .join("gmux.sock")
        );
        std::env::remove_var("XDG_CONFIG_HOME");
        std::env::remove_var(SESSION_ENV_VAR);
        clear_explicit_session_for_test();
        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);
    }

    #[test]
    fn env_socket_override_wins_without_explicit_session() {
        let _guard = crate::test_support::env_lock();
        std::env::set_var(SESSION_ENV_VAR, "work");
        clear_explicit_session_for_test();
        std::env::set_var(crate::api::SOCKET_PATH_ENV_VAR, "/tmp/explicit.sock");

        assert_eq!(
            active_api_socket_path(),
            PathBuf::from("/tmp/explicit.sock")
        );

        std::env::remove_var(SESSION_ENV_VAR);
        clear_explicit_session_for_test();
        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);
    }

    #[test]
    fn env_socket_override_skips_invalid_env_session_validation_without_explicit_session() {
        let _guard = crate::test_support::env_lock();
        std::env::set_var(SESSION_ENV_VAR, "bad/name");
        clear_explicit_session_for_test();
        std::env::set_var(crate::api::SOCKET_PATH_ENV_VAR, "/tmp/gmux.sock");
        let args = vec![
            "gmux".to_string(),
            "workspace".to_string(),
            "list".to_string(),
        ];

        let cleaned = configure_from_args(&args).unwrap();

        assert_eq!(cleaned, vec!["gmux", "workspace", "list"]);
        assert!(!explicit_session_requested());
        assert_eq!(active_api_socket_path(), PathBuf::from("/tmp/gmux.sock"));
        assert_eq!(std::env::var(SESSION_ENV_VAR).as_deref(), Ok("bad/name"));

        std::env::remove_var(SESSION_ENV_VAR);
        clear_explicit_session_for_test();
        std::env::remove_var(crate::api::SOCKET_PATH_ENV_VAR);
    }

    #[test]
    fn stop_session_fails_when_socket_remains_reachable_after_timeout() {
        let _guard = crate::test_support::env_lock();
        let config_home = PathBuf::from(format!("/tmp/hs-stop-{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", &config_home);
        let session_name = "slow";
        let socket_path = api_socket_path_for(Some(session_name));
        std::fs::create_dir_all(socket_path.parent().unwrap()).unwrap();
        let _ = std::fs::remove_file(&socket_path);
        let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let keep_running = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
        let keep_running_for_thread = keep_running.clone();
        let handle = std::thread::spawn(move || {
            while keep_running_for_thread.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if let Ok(reader_stream) = stream.try_clone() {
                            let mut request = String::new();
                            match BufReader::new(reader_stream).read_line(&mut request) {
                                Ok(0) => continue,
                                Ok(_) if request.trim().is_empty() => continue,
                                Ok(_) => {}
                                Err(_) => continue,
                            }
                        }
                        let _ = stream.write_all(b"{\"id\":\"cli:session:stop\",\"result\":{}}\n");
                        let _ = stream.flush();
                    }
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });

        let err = stop_session_with_timeout(Some(session_name), Duration::from_millis(75))
            .expect_err("still-running session should fail");

        assert!(err.contains("did not stop"), "{err}");
        assert!(
            err.contains(socket_path.to_string_lossy().as_ref()),
            "{err}"
        );
        keep_running.store(false, Ordering::Relaxed);
        handle.join().unwrap();
        let _ = std::fs::remove_dir_all(&config_home);
        std::env::remove_var("XDG_CONFIG_HOME");
    }

    #[test]
    fn invalid_names_are_rejected() {
        let _guard = crate::test_support::env_lock();
        assert!(validate_name("../prod").is_err());
        assert!(validate_name("").is_err());
        assert!(validate_name("work session").is_err());
    }

    #[test]
    fn parse_default_target_name_maps_to_default_session() {
        assert_eq!(parse_target_name(DEFAULT_SESSION_NAME).unwrap(), None);
        assert_eq!(parse_target_name("work").unwrap(), Some("work".to_string()));
    }

    #[test]
    fn delete_default_session_removes_only_session_owned_files() {
        let _guard = crate::test_support::env_lock();
        let config_home = std::env::temp_dir().join(format!(
            "gmux-session-delete-default-{}",
            std::process::id()
        ));
        std::env::set_var("XDG_CONFIG_HOME", &config_home);
        let default_dir = data_dir_for(None);
        std::fs::create_dir_all(&default_dir).unwrap();
        std::fs::write(default_dir.join("session.json"), "{}").unwrap();
        std::fs::write(default_dir.join("session-history.json"), "{}").unwrap();
        std::fs::create_dir_all(session_backup_dir(None)).unwrap();
        std::fs::write(session_backup_dir(None).join("last-good.json"), "{}").unwrap();
        std::fs::write(default_dir.join("gmux.log"), "keep").unwrap();
        std::fs::write(default_dir.join("config.toml"), "onboarding = false\n").unwrap();

        let info = delete_session(DEFAULT_SESSION_NAME).unwrap();

        assert_eq!(info.name, DEFAULT_SESSION_NAME);
        assert!(!default_dir.join("session.json").exists());
        assert!(!default_dir.join("session-history.json").exists());
        assert!(!session_backup_dir(None).exists());
        assert!(default_dir.join("gmux.log").exists());
        assert!(default_dir.join("config.toml").exists());
        std::fs::remove_dir_all(&config_home).unwrap();
        std::env::remove_var("XDG_CONFIG_HOME");
    }

    #[test]
    fn rename_to_default_merges_backups_left_by_a_closed_default_session() {
        let _guard = crate::test_support::env_lock();
        let config_home =
            std::env::temp_dir().join(format!("gmux-session-backups-{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", &config_home);
        for name in [None, Some("work")] {
            std::fs::create_dir_all(session_backup_dir(name)).unwrap();
        }
        std::fs::write(session_backup_dir(None).join("1-old.json"), "old").unwrap();
        std::fs::write(session_backup_dir(Some("work")).join("2-work.json"), "work").unwrap();
        std::fs::write(data_dir_for(Some("work")).join("session.json"), "{}").unwrap();

        rename_session("work", DEFAULT_SESSION_NAME).unwrap();

        assert!(data_dir_for(None).join("session.json").exists());
        assert!(session_backup_dir(None).join("1-old.json").exists());
        assert!(session_backup_dir(None).join("2-work.json").exists());
        std::fs::remove_dir_all(&config_home).unwrap();
        std::env::remove_var("XDG_CONFIG_HOME");
    }

    #[test]
    fn rename_stopped_session_moves_directory() {
        let _guard = crate::test_support::env_lock();
        let config_home =
            std::env::temp_dir().join(format!("gmux-session-rename-{}", std::process::id()));
        std::env::set_var("XDG_CONFIG_HOME", &config_home);
        let old_dir = data_dir_for(Some("work"));
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::write(old_dir.join("state.json"), "{}").unwrap();

        let info = rename_session("work", "api").unwrap();

        assert_eq!(info.name, "api");
        assert!(!old_dir.exists());
        assert!(data_dir_for(Some("api")).join("state.json").exists());
        std::fs::remove_dir_all(&config_home).unwrap();
        std::env::remove_var("XDG_CONFIG_HOME");
    }

    #[test]
    fn rename_session_rejects_running_source() {
        let _guard = crate::test_support::env_lock();
        let config_home = std::env::temp_dir().join(format!(
            "gmux-session-rename-running-{}",
            std::process::id()
        ));
        std::env::set_var("XDG_CONFIG_HOME", &config_home);
        let socket_path = api_socket_path_for(Some("work"));
        std::fs::create_dir_all(socket_path.parent().unwrap()).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(&socket_path).unwrap();

        let err = rename_session("work", "api").expect_err("running source should be rejected");

        assert!(err.contains("session work is running"), "{err}");
        drop(listener);
        std::fs::remove_dir_all(&config_home).unwrap();
        std::env::remove_var("XDG_CONFIG_HOME");
    }

    #[test]
    fn rename_default_session_moves_only_session_owned_files() {
        let _guard = crate::test_support::env_lock();
        let config_home = std::env::temp_dir().join(format!(
            "gmux-session-rename-default-{}",
            std::process::id()
        ));
        std::env::set_var("XDG_CONFIG_HOME", &config_home);
        let default_dir = data_dir_for(None);
        std::fs::create_dir_all(&default_dir).unwrap();
        std::fs::write(default_dir.join("session.json"), "{}").unwrap();
        std::fs::write(default_dir.join("session-history.json"), "{}").unwrap();
        std::fs::write(default_dir.join("gmux.log"), "keep").unwrap();
        std::fs::write(default_dir.join("config.toml"), "onboarding = false\n").unwrap();

        let info = rename_session(DEFAULT_SESSION_NAME, "api").unwrap();

        assert_eq!(info.name, "api");
        assert!(!default_dir.join("session.json").exists());
        assert!(!default_dir.join("session-history.json").exists());
        assert!(default_dir.join("gmux.log").exists());
        assert!(default_dir.join("config.toml").exists());
        assert!(data_dir_for(Some("api")).join("session.json").exists());
        assert!(data_dir_for(Some("api"))
            .join("session-history.json")
            .exists());
        std::fs::remove_dir_all(&config_home).unwrap();
        std::env::remove_var("XDG_CONFIG_HOME");
    }

    #[test]
    fn rename_named_session_to_default_moves_session_owned_files() {
        let _guard = crate::test_support::env_lock();
        let config_home = std::env::temp_dir().join(format!(
            "gmux-session-rename-to-default-{}",
            std::process::id()
        ));
        std::env::set_var("XDG_CONFIG_HOME", &config_home);
        let old_dir = data_dir_for(Some("work"));
        std::fs::create_dir_all(&old_dir).unwrap();
        std::fs::write(old_dir.join("session.json"), "{}").unwrap();
        std::fs::write(old_dir.join("session-history.json"), "{}").unwrap();

        let info = rename_session("work", DEFAULT_SESSION_NAME).unwrap();

        assert_eq!(info.name, DEFAULT_SESSION_NAME);
        assert!(!old_dir.exists());
        assert!(data_dir_for(None).join("session.json").exists());
        assert!(data_dir_for(None).join("session-history.json").exists());
        std::fs::remove_dir_all(&config_home).unwrap();
        std::env::remove_var("XDG_CONFIG_HOME");
    }

    #[test]
    fn list_sessions_skips_reserved_default_directory() {
        let _guard = crate::test_support::env_lock();
        let config_home =
            std::env::temp_dir().join(format!("gmux-session-list-{}", std::process::id()));
        let sessions_dir = config_home
            .join(crate::config::app_dir_name())
            .join("sessions");
        std::fs::create_dir_all(sessions_dir.join(DEFAULT_SESSION_NAME)).unwrap();
        std::fs::create_dir_all(sessions_dir.join("work")).unwrap();
        std::env::set_var("XDG_CONFIG_HOME", &config_home);
        std::env::remove_var(SESSION_ENV_VAR);
        clear_explicit_session_for_test();

        let sessions = list_sessions().unwrap();
        let names: Vec<_> = sessions
            .iter()
            .map(|session| session.name.as_str())
            .collect();

        assert_eq!(names, vec![DEFAULT_SESSION_NAME, "work"]);
        std::fs::remove_dir_all(&config_home).unwrap();
        std::env::remove_var("XDG_CONFIG_HOME");
    }
}
