use std::cell::RefCell;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Held by every test that reads or changes the process environment. A test that fails
/// while holding it must not fail the others, so poisoning is ignored.
pub(crate) fn env_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) struct TestDir(pub PathBuf);

impl TestDir {
    pub(crate) fn new() -> Self {
        // macOS's TMPDIR can leave too little room for a Unix socket name.
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = PathBuf::from(format!("/tmp/gmux-{}-{nanos}-{id}", std::process::id()));
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// UI actions can save settings even in tests that never set up a config file.
// Only the thread that owns a fixture may read or write its settings.
thread_local! {
    static CONFIG_PATH: RefCell<Option<Rc<Path>>> = const { RefCell::new(None) };
}

pub(crate) fn config_path() -> Option<PathBuf> {
    CONFIG_PATH.with_borrow(|path| path.as_deref().map(Path::to_owned))
}

pub(crate) struct TestConfig {
    _dir: TestDir,
    path: Rc<Path>,
}

impl TestConfig {
    pub(crate) fn new() -> Self {
        let dir = TestDir::new();
        let path: Rc<Path> = dir.0.join("config.toml").into();
        assert!(CONFIG_PATH.replace(Some(path.clone())).is_none());
        Self { _dir: dir, path }
    }
}

impl AsRef<Path> for TestConfig {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestConfig {
    fn drop(&mut self) {
        CONFIG_PATH.take();
    }
}
