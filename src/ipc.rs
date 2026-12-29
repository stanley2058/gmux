use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SocketFileIdentity {
    dev: u64,
    ino: u64,
}

/// How long to wait for another process to finish claiming the same socket.
const SOCKET_LOCK_TIMEOUT: Duration = Duration::from_secs(5);
const SOCKET_LOCK_RETRY_INTERVAL: Duration = Duration::from_millis(10);
/// A live server can be too busy to accept, so a slow connect proves nothing
/// about the socket being stale.
const SOCKET_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Binds a server socket so that only one of several concurrent starters wins.
///
/// Checking, unlinking and binding are separate syscalls. Without the lock, a
/// second starter can unlink the socket the first one just bound and leave that
/// server running but unreachable.
pub(crate) fn bind_socket(
    path: &Path,
    mode: u32,
    busy_message: impl FnOnce(&Path) -> String,
) -> io::Result<(UnixListener, SocketFileIdentity)> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    let _lock = SocketPathLock::acquire(path, SOCKET_LOCK_TIMEOUT)?;
    remove_dead_socket(path, busy_message)?;
    let listener = UnixListener::bind(path)?;
    restrict_socket_permissions(path, mode)?;
    let identity = socket_file_identity(path)?;
    Ok((listener, identity))
}

fn remove_dead_socket(path: &Path, busy_message: impl FnOnce(&Path) -> String) -> io::Result<()> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };
    // Connecting to a regular file is refused too, so check before trusting it.
    if !metadata.file_type().is_socket() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("{} exists and is not a socket", path.display()),
        ));
    }

    match probe_socket(path, SOCKET_PROBE_TIMEOUT) {
        Ok(()) => Err(io::Error::new(io::ErrorKind::AddrInUse, busy_message(path))),
        Err(err) if err.kind() == io::ErrorKind::ConnectionRefused => match fs::remove_file(path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(err),
            _ => Ok(()),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::TimedOut => {
            Err(io::Error::new(io::ErrorKind::AddrInUse, busy_message(path)))
        }
        Err(err) => Err(err),
    }
}

/// Connects with a timeout. A blocking connect hangs while the listener's
/// backlog is full, and std has no timeout for Unix sockets.
fn probe_socket(path: &Path, timeout: Duration) -> io::Result<()> {
    let (result_tx, result_rx) = std::sync::mpsc::channel();
    let path = path.to_path_buf();
    std::thread::Builder::new()
        .name("gmux-socket-probe".into())
        .spawn(move || {
            let _ = result_tx.send(UnixStream::connect(path).map(drop));
        })?;
    result_rx
        .recv_timeout(timeout)
        .unwrap_or_else(|_| Err(io::ErrorKind::TimedOut.into()))
}

/// Advisory lock serializing changes to one socket path across processes.
///
/// The lock file is never removed: unlinking it would let two processes hold
/// locks on different inodes at the same path.
struct SocketPathLock {
    /// `None` when this process has reserved the path and so holds the lock.
    _file: Option<File>,
}

static RESERVED_PATHS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

fn reserved_paths() -> std::sync::MutexGuard<'static, Vec<PathBuf>> {
    RESERVED_PATHS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Keeps other processes from binding these sockets while this one waits for
/// their current owner to give them up.
pub(crate) struct SocketReservation {
    paths: Vec<PathBuf>,
    _locks: Vec<SocketPathLock>,
}

impl SocketReservation {
    pub(crate) fn acquire(paths: &[PathBuf]) -> io::Result<Self> {
        let locks = paths
            .iter()
            .map(|path| SocketPathLock::acquire(path, SOCKET_LOCK_TIMEOUT))
            .collect::<io::Result<Vec<_>>>()?;
        reserved_paths().extend_from_slice(paths);
        Ok(Self {
            paths: paths.to_vec(),
            _locks: locks,
        })
    }
}

impl Drop for SocketReservation {
    fn drop(&mut self) {
        reserved_paths().retain(|path| !self.paths.contains(path));
    }
}

impl SocketPathLock {
    fn acquire(socket_path: &Path, timeout: Duration) -> io::Result<Self> {
        if reserved_paths().iter().any(|path| path == socket_path) {
            return Ok(Self { _file: None });
        }
        let mut file_name = socket_path.file_name().unwrap_or_default().to_os_string();
        file_name.push(".lock");
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(socket_path.with_file_name(file_name))?;

        let deadline = Instant::now() + timeout;
        loop {
            // SAFETY: the descriptor is owned by `file` for the whole call.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                return Ok(Self { _file: Some(file) });
            }
            let err = io::Error::last_os_error();
            match err.kind() {
                io::ErrorKind::Interrupted => {}
                io::ErrorKind::WouldBlock if Instant::now() < deadline => {
                    std::thread::sleep(SOCKET_LOCK_RETRY_INTERVAL);
                }
                io::ErrorKind::WouldBlock => {
                    return Err(io::Error::new(
                        io::ErrorKind::AddrInUse,
                        format!(
                            "another gmux process is starting on {}",
                            socket_path.display()
                        ),
                    ));
                }
                _ => return Err(err),
            }
        }
    }
}

pub(crate) fn socket_file_identity(path: &Path) -> io::Result<SocketFileIdentity> {
    let metadata = fs::metadata(path)?;
    Ok(SocketFileIdentity {
        dev: metadata.dev(),
        ino: metadata.ino(),
    })
}

pub(crate) fn remove_socket_file_if_owned(
    path: &Path,
    identity: SocketFileIdentity,
) -> io::Result<()> {
    // Do not remove a socket that a new server binds between check and unlink.
    // Losing the lock race is not worth leaving a stale socket behind for.
    let _lock = path
        .parent()
        .is_some_and(Path::exists)
        .then(|| SocketPathLock::acquire(path, SOCKET_LOCK_TIMEOUT));
    remove_socket_file_with_identity(path, identity)
}

/// Removes a socket this process still listens on. No other process replaces a
/// live socket, so this needs no lock, which a handoff replacement may hold.
pub(crate) fn remove_live_socket_file(path: &Path, identity: SocketFileIdentity) -> io::Result<()> {
    remove_socket_file_with_identity(path, identity)
}

fn remove_socket_file_with_identity(path: &Path, identity: SocketFileIdentity) -> io::Result<()> {
    let current = match socket_file_identity(path) {
        Ok(current) => current,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err),
    };

    if current != identity {
        return Ok(());
    }

    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub(crate) fn restrict_socket_permissions(path: &Path, mode: u32) -> io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_mode(mode);
    fs::set_permissions(path, permissions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    struct TestDir(PathBuf);

    impl TestDir {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos();
            let dir = PathBuf::from(format!("/tmp/gi-{name}-{}-{nanos}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }

        fn socket(&self) -> PathBuf {
            self.0.join("s.sock")
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn bind(path: &Path) -> io::Result<(UnixListener, SocketFileIdentity)> {
        bind_socket(path, 0o600, |_| "busy".into())
    }

    #[test]
    fn bind_socket_replaces_dead_socket_and_restricts_mode() {
        let dir = TestDir::new("dead");
        drop(UnixListener::bind(dir.socket()).unwrap());

        let _bound = bind(&dir.socket()).unwrap();

        let mode = fs::metadata(dir.socket()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert!(UnixStream::connect(dir.socket()).is_ok());
    }

    #[test]
    fn bind_socket_rejects_live_socket() {
        let dir = TestDir::new("live");
        let _listener = UnixListener::bind(dir.socket()).unwrap();

        let err = bind(&dir.socket()).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        assert!(UnixStream::connect(dir.socket()).is_ok());
    }

    #[test]
    fn bind_socket_keeps_regular_file() {
        let dir = TestDir::new("file");
        fs::write(dir.socket(), "keep me").unwrap();

        let err = bind(&dir.socket()).unwrap_err();

        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(dir.socket()).unwrap(), "keep me");
    }

    #[test]
    fn concurrent_binds_leave_exactly_one_reachable_listener() {
        const STARTERS: usize = 16;
        for _ in 0..20 {
            let dir = TestDir::new("race");
            drop(UnixListener::bind(dir.socket()).unwrap());
            let barrier = Arc::new(Barrier::new(STARTERS));
            let starters = (0..STARTERS)
                .map(|_| {
                    let barrier = barrier.clone();
                    let path = dir.socket();
                    std::thread::spawn(move || {
                        barrier.wait();
                        bind(&path)
                    })
                })
                .collect::<Vec<_>>();
            let results = starters
                .into_iter()
                .map(|starter| starter.join().unwrap())
                .collect::<Vec<_>>();

            let winners = results.iter().flatten().collect::<Vec<_>>();
            assert_eq!(winners.len(), 1);
            assert_eq!(socket_file_identity(&dir.socket()).unwrap(), winners[0].1);
            assert!(results
                .iter()
                .filter_map(|result| result.as_ref().err())
                .all(|err| err.kind() == io::ErrorKind::AddrInUse));
        }
    }

    #[test]
    fn live_socket_with_full_backlog_is_not_unlinked() {
        let dir = TestDir::new("backlog");
        let listener = UnixListener::bind(dir.socket()).unwrap();
        // SAFETY: shrinking the backlog of an owned listening socket.
        assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 0) }, 0);
        let _queued = UnixStream::connect(dir.socket()).unwrap();

        let probe = probe_socket(&dir.socket(), Duration::from_millis(100));

        // Linux blocks the connect; other systems may still accept it.
        assert!(probe.is_ok() || probe.unwrap_err().kind() == io::ErrorKind::TimedOut);
        drop(listener);
    }

    #[test]
    fn socket_lock_times_out_while_held() {
        let dir = TestDir::new("lock");
        let _held = SocketPathLock::acquire(&dir.socket(), Duration::ZERO).unwrap();

        let err = SocketPathLock::acquire(&dir.socket(), Duration::ZERO)
            .err()
            .unwrap();

        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
    }

    #[test]
    fn reserved_socket_can_only_be_bound_by_the_reserving_process() {
        let dir = TestDir::new("reserved");
        let reservation = SocketReservation::acquire(&[dir.socket()]).unwrap();

        let lock_file = File::open(dir.0.join("s.sock.lock")).unwrap();
        let try_lock =
            || unsafe { libc::flock(lock_file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        assert_eq!(try_lock(), -1);
        let _bound = bind(&dir.socket()).unwrap();
        assert_eq!(try_lock(), -1);

        drop(reservation);
        assert_eq!(try_lock(), 0);
        assert!(reserved_paths().iter().all(|path| *path != dir.socket()));
    }

    #[test]
    fn remove_socket_keeps_a_replacement() {
        let dir = TestDir::new("owned");
        let (listener, identity) = bind(&dir.socket()).unwrap();
        // Keep the first inode alive so its number cannot be reused.
        fs::rename(dir.socket(), dir.0.join("old.sock")).unwrap();
        let (_replacement, replacement_identity) = bind(&dir.socket()).unwrap();

        remove_socket_file_if_owned(&dir.socket(), identity).unwrap();
        assert!(dir.socket().exists());

        remove_socket_file_if_owned(&dir.socket(), replacement_identity).unwrap();
        assert!(!dir.socket().exists());
        drop(listener);
    }
}
