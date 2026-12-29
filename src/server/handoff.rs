#[cfg(unix)]
use std::fs::File;
#[cfg(unix)]
use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
#[cfg(unix)]
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::{Child, Command};
#[cfg(unix)]
use std::time::Duration;

#[cfg(unix)]
use serde::{Deserialize, Serialize};
#[cfg(unix)]
use tracing::{info, warn};

#[cfg(unix)]
use crate::server::handoff_screens::{imported_screens, ImportedScreens, ScreensEntry};

#[cfg(unix)]
const HANDOFF_VERSION: u32 = 1;
#[cfg(unix)]
const READY_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(unix)]
const OWNED_ACK_TIMEOUT: Duration = Duration::from_millis(500);
/// One message can carry at most 253 descriptors on Linux and 254 on macOS.
/// Older servers expect up to 64 panes in a single message.
#[cfg(unix)]
const FDS_PER_MESSAGE: usize = 64;
#[cfg(unix)]
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
/// Servers before this protocol report modifyOtherKeys for every pane with text
/// on its screen, so a shell would get escape sequences for capital letters.
#[cfg(unix)]
const FIRST_PROTOCOL_WITH_MODIFY_OTHER_KEYS: u32 = 18;
#[cfg(unix)]
const VALIDATED: &str = "validated";
/// Sent instead of [`VALIDATED`] by servers that take complete screens.
#[cfg(unix)]
const VALIDATED_WITH_SCREENS: &str = "validated-with-screens";
#[cfg(unix)]
pub(crate) const MAX_HISTORY_REPLAY_BYTES_PER_PANE: usize = 8 * 1024;
#[cfg(unix)]
pub(crate) const MAX_ALT_SCREEN_REPLAY_BYTES_PER_PANE: usize = 1024 * 1024;

#[cfg(unix)]
#[derive(Serialize, Deserialize)]
pub(crate) struct HandoffManifest {
    pub version: u32,
    pub source_version: String,
    pub source_protocol: u32,
    pub expected_version: Option<String>,
    pub expected_protocol: Option<u32>,
    pub snapshot: crate::persist::SessionSnapshot,
    pub panes: Vec<crate::handoff_runtime::HandoffRuntimeState>,
    /// Popups among `panes`, which the snapshot leaves out.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub popups: Vec<crate::server::handoff_popups::PopupHandoff>,
    /// Offers the complete screens. Older servers ignore this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screens: Option<Vec<ScreensEntry>>,
}

#[cfg(unix)]
impl HandoffManifest {
    fn drop_unreliable_state(&mut self) {
        if self.source_protocol >= FIRST_PROTOCOL_WITH_MODIFY_OTHER_KEYS {
            return;
        }
        for state in self.panes.iter_mut().filter_map(|p| p.input_state.as_mut()) {
            state.modify_other_keys = false;
        }
    }

    fn to_line(&self) -> io::Result<Vec<u8>> {
        let mut line = serde_json::to_vec(self).map_err(io::Error::other)?;
        line.push(b'\n');
        Ok(line)
    }

    /// Serializes the manifest within the limit of the receiving server.
    fn into_line(mut self) -> io::Result<Vec<u8>> {
        let line = self.to_line()?;
        if line.len() <= MAX_LINE_BYTES {
            return Ok(line);
        }
        warn!(
            bytes = line.len(),
            "handoff manifest is too large; leaving out the shortened screens"
        );
        for pane in &mut self.panes {
            pane.initial_history_ansi = None;
            pane.initial_alternate_screen_ansi = None;
        }
        self.to_line()
    }
}

#[cfg(unix)]
pub(crate) struct ReceivedHandoff {
    pub manifest: HandoffManifest,
    pub fds: Vec<OwnedFd>,
    pub screens: Vec<ImportedScreens>,
    pub stream: UnixStream,
}

#[cfg(unix)]
pub(crate) fn handoff_socket_path() -> PathBuf {
    crate::session::data_dir().join(format!("gmux-handoff-{}.sock", std::process::id()))
}

#[cfg(unix)]
pub(crate) fn spawn_handoff_import(
    import_exe: Option<&Path>,
    socket_path: &Path,
    token: &str,
) -> io::Result<Child> {
    let fallback_exe;
    let exe = if let Some(import_exe) = import_exe {
        import_exe
    } else {
        fallback_exe = std::env::current_exe().map_err(|err| {
            io::Error::new(
                err.kind(),
                format!("failed to determine gmux executable path: {err}"),
            )
        })?;
        &fallback_exe
    };
    let mut command = Command::new(exe);
    command
        .arg("server")
        .arg("--handoff-import")
        .arg(socket_path)
        .arg(token)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    crate::platform::restore_nofile_limit_on_exec(&mut command);
    crate::server::autodetect::detach_server(&mut command);
    command.spawn().map_err(|err| {
        io::Error::new(
            err.kind(),
            format!(
                "failed to spawn handoff import server at {}: {err}",
                exe.display()
            ),
        )
    })
}

#[cfg(unix)]
pub(crate) fn cleanup_failed_import_child(child: &mut Child) {
    let pid = child.id();
    match child.try_wait() {
        Ok(Some(status)) => {
            info!(pid, status = %status, "handoff import server exited during rollback");
            return;
        }
        Ok(None) => {}
        Err(err) => {
            warn!(pid, err = %err, "failed to inspect handoff import server before rollback");
        }
    }

    if let Err(err) = child.kill() {
        warn!(pid, err = %err, "failed to kill handoff import server during rollback");
    }
    match child.wait() {
        Ok(status) => {
            info!(pid, status = %status, "handoff import server reaped during rollback");
        }
        Err(err) => {
            warn!(pid, err = %err, "failed to reap handoff import server during rollback");
        }
    }
}

#[cfg(unix)]
pub(crate) fn bind_listener(socket_path: &Path) -> io::Result<UnixListener> {
    let _ = std::fs::remove_file(socket_path);
    let listener = UnixListener::bind(socket_path)?;
    listener.set_nonblocking(true)?;
    restrict_socket_permissions(socket_path)?;
    Ok(listener)
}

#[cfg(unix)]
pub(crate) fn accept_and_validate_on(
    listener: UnixListener,
    socket_path: &Path,
    token: &str,
    import_child: &mut Child,
    manifest: HandoffManifest,
    screens: Option<&File>,
) -> io::Result<UnixStream> {
    let (mut stream, _) = accept_with_timeout(&listener, READY_TIMEOUT, import_child)?;
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(READY_TIMEOUT))?;
    stream.set_write_timeout(Some(READY_TIMEOUT))?;
    let token_line = read_line_unbuffered(&mut stream)?;
    if token_line.trim_end() != token {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "handoff import token mismatch",
        ));
    }

    stream.write_all(&manifest.into_line()?)?;
    stream.flush()?;

    stream.set_read_timeout(Some(READY_TIMEOUT))?;
    let validated = read_line_unbuffered(&mut stream)?;
    match (validated.trim_end(), screens) {
        (VALIDATED_WITH_SCREENS, Some(screens)) => send_fds(&stream, &[screens.as_raw_fd()])?,
        (VALIDATED, None) => {}
        (VALIDATED, Some(_)) => {
            warn!("the replacement server only takes the most recent lines of each pane");
        }
        _ => return Err(io::Error::other("handoff import did not validate manifest")),
    }
    let _ = std::fs::remove_file(socket_path);
    Ok(stream)
}

#[cfg(unix)]
pub(crate) fn send_fds_and_wait_restored(stream: &mut UnixStream, fds: &[RawFd]) -> io::Result<()> {
    send_fds(stream, fds)?;

    stream.set_read_timeout(Some(READY_TIMEOUT))?;
    let restored = read_line_unbuffered(&mut *stream)?;
    if restored.trim_end() != "restored" {
        return Err(io::Error::other(
            "handoff import did not report restored runtimes",
        ));
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn wait_ready(stream: &mut UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(READY_TIMEOUT))?;
    let ready = read_line_unbuffered(&mut *stream)?;
    if ready.trim_end() != "ready" {
        return Err(io::Error::other("handoff import did not report ready"));
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn report_committed(stream: &mut UnixStream) -> io::Result<()> {
    stream.write_all(b"committed\n")?;
    stream.flush()
}

#[cfg(unix)]
pub(crate) fn wait_owned_ack(stream: &mut UnixStream) {
    if let Err(err) = stream.set_read_timeout(Some(OWNED_ACK_TIMEOUT)) {
        warn!(err = %err, "failed to set handoff ownership ack timeout");
        return;
    }
    match read_line_unbuffered(&mut *stream) {
        Ok(owned) if owned.trim_end() == "owned" => {}
        Ok(other) => {
            warn!(
                response = %other.trim_end(),
                "handoff import sent unexpected ownership ack after commit"
            );
        }
        Err(err) => {
            warn!(err = %err, "handoff import ownership ack was not received after commit");
        }
    }
}

#[cfg(unix)]
pub(crate) fn receive(socket_path: &Path, token: &str) -> io::Result<ReceivedHandoff> {
    let mut stream = UnixStream::connect(socket_path)?;
    stream.write_all(token.as_bytes())?;
    stream.write_all(b"\n")?;
    stream.flush()?;

    let manifest_line = read_line_unbuffered(&mut stream)?;
    let mut manifest: HandoffManifest =
        serde_json::from_str(&manifest_line).map_err(io::Error::other)?;
    if manifest.version != HANDOFF_VERSION {
        return Err(io::Error::other(format!(
            "unsupported handoff version {}",
            manifest.version
        )));
    }
    if manifest
        .expected_protocol
        .is_some_and(|protocol| protocol != crate::protocol::PROTOCOL_VERSION)
    {
        return Err(io::Error::other(format!(
            "handoff expected protocol {}, but this server speaks protocol {}",
            manifest.expected_protocol.unwrap_or_default(),
            crate::protocol::PROTOCOL_VERSION
        )));
    }
    if manifest
        .expected_version
        .as_deref()
        .is_some_and(|version| version != crate::build_info::version())
    {
        return Err(io::Error::other(format!(
            "handoff expected gmux v{}, but this server is v{}",
            manifest.expected_version.as_deref().unwrap_or("unknown"),
            crate::build_info::version()
        )));
    }
    manifest.drop_unreliable_state();
    let offered_screens = manifest.screens.take();
    let reply = match &offered_screens {
        Some(_) => VALIDATED_WITH_SCREENS,
        None => VALIDATED,
    };
    stream.write_all(format!("{reply}\n").as_bytes())?;
    stream.flush()?;
    stream.set_read_timeout(Some(READY_TIMEOUT))?;
    let screens = match offered_screens {
        Some(entries) => {
            let file = recv_fds(&stream, 1)?.remove(0);
            imported_screens(File::from(file), entries)?
        }
        None => Vec::new(),
    };
    let fds = recv_fds(&stream, manifest.panes.len())?;
    Ok(ReceivedHandoff {
        manifest,
        fds,
        screens,
        stream,
    })
}

#[cfg(unix)]
pub(crate) fn report_restored(stream: &mut UnixStream) -> io::Result<()> {
    stream.write_all(b"restored\n")?;
    stream.flush()
}

#[cfg(unix)]
pub(crate) fn report_ready(stream: &mut UnixStream) -> io::Result<()> {
    stream.write_all(b"ready\n")?;
    stream.flush()
}

#[cfg(unix)]
pub(crate) fn wait_committed(stream: &mut UnixStream) -> io::Result<()> {
    stream.set_read_timeout(Some(READY_TIMEOUT))?;
    let committed = read_line_unbuffered(&mut *stream)?;
    if committed.trim_end() != "committed" {
        return Err(io::Error::other("handoff source did not commit"));
    }
    Ok(())
}

#[cfg(unix)]
pub(crate) fn report_owned(stream: &mut UnixStream) -> io::Result<()> {
    stream.write_all(b"owned\n")?;
    stream.flush()
}

#[cfg(unix)]
pub(crate) fn manifest_for(
    snapshot: crate::persist::SessionSnapshot,
    panes: Vec<crate::handoff_runtime::HandoffRuntimeState>,
    popups: Vec<crate::server::handoff_popups::PopupHandoff>,
    screens: Option<Vec<ScreensEntry>>,
    expected_protocol: Option<u32>,
    expected_version: Option<String>,
) -> HandoffManifest {
    HandoffManifest {
        version: HANDOFF_VERSION,
        source_version: crate::build_info::version(),
        source_protocol: crate::protocol::PROTOCOL_VERSION,
        expected_version,
        expected_protocol,
        snapshot,
        panes,
        popups,
        screens,
    }
}

#[cfg(unix)]
fn restrict_socket_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;

    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
}

#[cfg(unix)]
fn accept_with_timeout(
    listener: &UnixListener,
    timeout: Duration,
    import_child: &mut Child,
) -> io::Result<(UnixStream, std::os::unix::net::SocketAddr)> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match listener.accept() {
            Ok(accepted) => return Ok(accepted),
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => {
                if let Some(status) = import_child.try_wait()? {
                    return Err(io::Error::other(format!(
                        "the replacement server exited before it connected: {status}"
                    )));
                }
                if std::time::Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for handoff import connection",
                    ));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

#[cfg(unix)]
fn retry_interrupted(mut call: impl FnMut() -> isize) -> io::Result<usize> {
    loop {
        let result = call();
        if result >= 0 {
            return Ok(result as usize);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

/// Reads one line and leaves everything after it, which may carry descriptors,
/// in the socket.
#[cfg(unix)]
fn read_line_unbuffered(stream: &mut UnixStream) -> io::Result<String> {
    let mut bytes = Vec::new();
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        let peeked = retry_interrupted(|| unsafe {
            libc::recv(
                stream.as_raw_fd(),
                chunk.as_mut_ptr().cast(),
                chunk.len(),
                libc::MSG_PEEK,
            )
        })?;
        if peeked == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "handoff stream closed while reading line",
            ));
        }
        let newline = chunk[..peeked].iter().position(|byte| *byte == b'\n');
        let wanted = newline.map_or(peeked, |position| position + 1);
        stream.read_exact(&mut chunk[..wanted])?;
        bytes.extend_from_slice(&chunk[..wanted]);
        if bytes.len() > MAX_LINE_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "handoff line exceeded maximum size",
            ));
        }
        if newline.is_some() {
            return String::from_utf8(bytes)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err));
        }
    }
}

#[cfg(unix)]
fn send_fds(stream: &UnixStream, fds: &[RawFd]) -> io::Result<()> {
    for batch in fds.chunks(FDS_PER_MESSAGE) {
        send_fd_batch(stream, batch)?;
    }
    Ok(())
}

#[cfg(unix)]
fn send_fd_batch(stream: &UnixStream, fds: &[RawFd]) -> io::Result<()> {
    let byte = *b"F";
    let iov = [libc::iovec {
        iov_base: byte.as_ptr() as *mut libc::c_void,
        iov_len: byte.len(),
    }];
    let fd_bytes = std::mem::size_of_val(fds);
    let mut control = vec![0u8; unsafe { libc::CMSG_SPACE(fd_bytes as u32) as usize }];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = iov.as_ptr() as *mut libc::iovec;
    msg.msg_iovlen = iov.len() as _;
    msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = control.len() as _;

    unsafe {
        let cmsg = libc::CMSG_FIRSTHDR(&msg);
        if cmsg.is_null() {
            return Err(io::Error::other("failed to allocate fd control message"));
        }
        (*cmsg).cmsg_level = libc::SOL_SOCKET;
        (*cmsg).cmsg_type = libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = libc::CMSG_LEN(fd_bytes as u32) as _;
        std::ptr::copy_nonoverlapping(fds.as_ptr() as *const u8, libc::CMSG_DATA(cmsg), fd_bytes);
    }
    retry_interrupted(|| unsafe { libc::sendmsg(stream.as_raw_fd(), &msg, 0) })?;
    Ok(())
}

#[cfg(unix)]
fn recv_fds(stream: &UnixStream, expected: usize) -> io::Result<Vec<OwnedFd>> {
    let mut fds = Vec::with_capacity(expected);
    while fds.len() < expected {
        let wanted = (expected - fds.len()).min(FDS_PER_MESSAGE);
        fds.extend(recv_fd_batch(stream, wanted)?);
    }
    Ok(fds)
}

#[cfg(unix)]
fn recv_fd_batch(stream: &UnixStream, wanted: usize) -> io::Result<Vec<OwnedFd>> {
    let mut byte = [0u8; 1];
    let mut iov = [libc::iovec {
        iov_base: byte.as_mut_ptr() as *mut libc::c_void,
        iov_len: byte.len(),
    }];
    let fd_bytes = wanted * std::mem::size_of::<RawFd>();
    let mut control = vec![0u8; unsafe { libc::CMSG_SPACE(fd_bytes as u32) as usize }];
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = iov.as_mut_ptr();
    msg.msg_iovlen = iov.len() as _;
    msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
    msg.msg_controllen = control.len() as _;

    let read = retry_interrupted(|| unsafe { libc::recvmsg(stream.as_raw_fd(), &mut msg, 0) })?;

    let mut fds = Vec::new();
    unsafe {
        let control_end = control.as_ptr() as usize + msg.msg_controllen as usize;
        let mut cmsg = libc::CMSG_FIRSTHDR(&msg);
        while !cmsg.is_null() {
            if (*cmsg).cmsg_level == libc::SOL_SOCKET && (*cmsg).cmsg_type == libc::SCM_RIGHTS {
                let data = libc::CMSG_DATA(cmsg);
                // A truncated message can announce more than the buffer holds.
                let data_len = ((*cmsg).cmsg_len as usize)
                    .saturating_sub(libc::CMSG_LEN(0) as usize)
                    .min(control_end.saturating_sub(data as usize));
                let data = data as *const RawFd;
                for index in 0..data_len / std::mem::size_of::<RawFd>() {
                    fds.push(OwnedFd::from_raw_fd(data.add(index).read_unaligned()));
                }
            }
            cmsg = libc::CMSG_NXTHDR(&msg, cmsg);
        }
    }
    for fd in &fds {
        crate::pty::fd::set_cloexec(fd.as_raw_fd())?;
    }

    if msg.msg_flags & libc::MSG_CTRUNC != 0 {
        return Err(io::Error::other("handoff fd control message was truncated"));
    }
    if read == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "handoff stream closed while receiving file descriptors",
        ));
    }
    if fds.is_empty() || fds.len() > wanted {
        return Err(io::Error::other(format!(
            "handoff message carried {} file descriptors, expected up to {wanted}",
            fds.len()
        )));
    }
    Ok(fds)
}

#[cfg(unix)]
pub(crate) fn log_import_result(panes: usize) {
    info!(panes, "handoff import ready");
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::handoff_runtime::HandoffRuntimeState;
    use crate::server::handoff_screens::{PaneScreens, PrimaryScreen, ScreensWriter};

    fn pane(pane_id: u32) -> HandoffRuntimeState {
        HandoffRuntimeState {
            pane_id,
            child_pid: 1,
            rows: 24,
            cols: 80,
            cell_width_px: 0,
            cell_height_px: 0,
            keyboard_protocol_flags: 0,
            keyboard_protocol_ansi: None,
            input_state: None,
            initial_history_ansi: None,
            initial_alternate_screen_ansi: None,
        }
    }

    fn manifest(panes: u32, screens: Option<Vec<ScreensEntry>>) -> HandoffManifest {
        let snapshot = serde_json::from_value(serde_json::json!({
            "version": 1, "tabs": [], "active": null, "selected": 0
        }))
        .unwrap();
        manifest_for(
            snapshot,
            (0..panes).map(pane).collect(),
            Vec::new(),
            screens,
            None,
            None,
        )
    }

    struct Listener {
        listener: UnixListener,
        path: PathBuf,
    }

    fn listener(name: &str) -> Listener {
        let path = std::env::temp_dir().join(format!("gmux-{name}-{}.sock", std::process::id()));
        Listener {
            listener: bind_listener(&path).unwrap(),
            path,
        }
    }

    fn screens(ansi: &str) -> (File, Vec<ScreensEntry>) {
        let mut writer = ScreensWriter::new(1).unwrap();
        let primary = Some(PrimaryScreen {
            ansi: ansi.into(),
            layout: None,
        });
        writer
            .push(
                0,
                &PaneScreens {
                    primary,
                    alternate: None,
                },
            )
            .unwrap();
        writer.finish()
    }

    /// Stands in for the replacement server. It ends when its stdin closes.
    fn running_child() -> Child {
        Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    }

    #[test]
    fn a_replacement_that_exits_at_once_fails_the_handoff_at_once() {
        let Listener { listener, path } = listener("handoff-exited");
        let mut child = Command::new("false").spawn().unwrap();
        let started = std::time::Instant::now();

        let err = accept_and_validate_on(
            listener,
            &path,
            "token",
            &mut child,
            manifest(1, None),
            None,
        )
        .unwrap_err();

        assert!(err.to_string().contains("exited"), "{err}");
        assert!(started.elapsed() < READY_TIMEOUT / 2);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn descriptors_and_screens_arrive_in_order() {
        const PANES: u32 = 150;
        let Listener { listener, path } = listener("many-fds");
        let (file, entries) = screens("complete history");
        let target = path.clone();
        let import = std::thread::spawn(move || {
            let mut received = receive(&target, "token").unwrap();
            report_restored(&mut received.stream).unwrap();
            received
        });
        let mut stream = accept_and_validate_on(
            listener,
            &path,
            "token",
            &mut running_child(),
            manifest(PANES, Some(entries)),
            Some(&file),
        )
        .unwrap();
        let files: Vec<File> = (0..PANES)
            .map(|index| {
                let file = crate::platform::anonymous_file("gmux-test").unwrap();
                file.set_len(u64::from(index)).unwrap();
                file
            })
            .collect();
        let fds: Vec<RawFd> = files.iter().map(AsRawFd::as_raw_fd).collect();

        send_fds_and_wait_restored(&mut stream, &fds).unwrap();

        let received = import.join().unwrap();
        let sizes: Vec<u64> = received
            .fds
            .into_iter()
            .map(|fd| File::from(fd).metadata().unwrap().len())
            .collect();
        assert_eq!(sizes, (0..u64::from(PANES)).collect::<Vec<_>>());
        let primary = received.screens[0].read().unwrap().primary.unwrap();
        assert_eq!(primary.ansi, "complete history");
    }

    #[test]
    fn older_import_servers_get_only_the_manifest() {
        let Listener { listener, path } = listener("old-import");
        let target = path.clone();
        let import = std::thread::spawn(move || {
            let mut stream = UnixStream::connect(target).unwrap();
            stream.write_all(b"token\n").unwrap();
            read_line_unbuffered(&mut stream).unwrap();
            stream.write_all(b"validated\n").unwrap();
            let fds = recv_fds(&stream, 1).unwrap();
            report_restored(&mut stream).unwrap();
            File::from(fds.into_iter().next().unwrap())
                .metadata()
                .unwrap()
                .len()
        });
        let (file, entries) = screens("complete history");
        let mut stream = accept_and_validate_on(
            listener,
            &path,
            "token",
            &mut running_child(),
            manifest(1, Some(entries)),
            Some(&file),
        )
        .unwrap();
        let pane_fd = crate::platform::anonymous_file("gmux-test").unwrap();
        pane_fd.set_len(77).unwrap();

        send_fds_and_wait_restored(&mut stream, &[pane_fd.as_raw_fd()]).unwrap();

        assert_eq!(import.join().unwrap(), 77);
    }

    #[test]
    fn missing_descriptors_are_an_error() {
        let (sender, receiver) = UnixStream::pair().unwrap();
        let file = crate::platform::anonymous_file("gmux-test").unwrap();
        send_fds(&sender, &[file.as_raw_fd()]).unwrap();
        drop(sender);

        let err = recv_fds(&receiver, 2).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn oversized_manifests_drop_the_shortened_screens() {
        let mut manifest = manifest(20, None);
        for pane in &mut manifest.panes {
            pane.initial_alternate_screen_ansi = Some("x".repeat(1024 * 1024));
        }

        let line = manifest.into_line().unwrap();

        assert!(line.len() < 1024 * 1024);
        let manifest: HandoffManifest = serde_json::from_slice(&line).unwrap();
        assert_eq!(manifest.panes.len(), 20);
    }

    #[test]
    fn modify_other_keys_is_only_trusted_from_servers_that_track_it() {
        let restored_from = |source_protocol| {
            let mut manifest = manifest(1, None);
            manifest.source_protocol = source_protocol;
            manifest.panes[0].input_state = Some(crate::pane::InputState {
                alternate_screen: false,
                application_cursor: false,
                bracketed_paste: true,
                focus_reporting: false,
                mouse_protocol_mode: crate::input::MouseProtocolMode::None,
                mouse_protocol_encoding: crate::input::MouseProtocolEncoding::Default,
                mouse_alternate_scroll: true,
                modify_other_keys: true,
            });
            manifest.drop_unreliable_state();
            manifest.panes[0].input_state.unwrap()
        };

        assert!(!restored_from(17).modify_other_keys);
        assert!(restored_from(17).bracketed_paste);
        assert!(restored_from(18).modify_other_keys);
    }

    #[test]
    fn interrupted_reads_are_retried() {
        extern "C" fn ignore(_: libc::c_int) {}
        // Without SA_RESTART every blocking call fails with EINTR.
        unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = ignore as extern "C" fn(libc::c_int) as usize;
            libc::sigaction(libc::SIGURG, &action, std::ptr::null_mut());
        }
        let (mut sender, mut receiver) = UnixStream::pair().unwrap();
        let (id_tx, id_rx) = std::sync::mpsc::channel();
        let reader = std::thread::spawn(move || {
            id_tx.send(unsafe { libc::pthread_self() }).unwrap();
            let line = read_line_unbuffered(&mut receiver)?;
            recv_fds(&receiver, 1)?;
            Ok::<_, io::Error>(line)
        });
        let thread = id_rx.recv().unwrap();
        let interrupt = || {
            for _ in 0..20 {
                unsafe { libc::pthread_kill(thread, libc::SIGURG) };
                std::thread::sleep(Duration::from_millis(2));
            }
        };

        interrupt();
        sender.write_all(b"line\n").unwrap();
        interrupt();
        let file = crate::platform::anonymous_file("gmux-test").unwrap();
        send_fds(&sender, &[file.as_raw_fd()]).unwrap();

        assert_eq!(reader.join().unwrap().unwrap(), "line\n");
    }
}
