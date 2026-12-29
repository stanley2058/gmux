use std::io::{self, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use tracing::warn;

use super::snapshot::{
    parse_history_snapshot, parse_snapshot, SessionHistorySnapshot, SessionSnapshot,
    SNAPSHOT_VERSION,
};

/// Directory next to the session files that holds recovery copies.
pub(crate) const BACKUP_DIR_NAME: &str = "session-backups";
const LAST_GOOD_NAME: &str = "last-good.json";
const PRESERVED_LIMIT: usize = 8;

/// Where one session is stored.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct SessionFiles {
    pub(super) session: PathBuf,
    pub(super) history: PathBuf,
}

impl SessionFiles {
    pub(super) fn current() -> Self {
        Self::in_dir(&crate::session::data_dir())
    }

    pub(super) fn in_dir(dir: &Path) -> Self {
        Self {
            session: dir.join("session.json"),
            history: dir.join("session-history.json"),
        }
    }

    fn backup_dir(&self) -> PathBuf {
        self.session.with_file_name(BACKUP_DIR_NAME)
    }

    fn last_good(&self) -> PathBuf {
        self.backup_dir().join(LAST_GOOD_NAME)
    }
}

/// Session read from disk.
pub struct LoadedSession {
    pub snapshot: SessionSnapshot,
    /// The session file was unusable and this is the previous good copy, so
    /// other files on disk may not match it.
    pub from_backup: bool,
}

// Follow symlinks manually so a write through a (possibly dangling) symlink
// lands on the target. `fs::canonicalize` requires the target to exist, which
// excludes the dangling-symlink case stow users hit on the very first save.
fn resolve_write_target(path: &Path) -> std::io::Result<PathBuf> {
    let mut current = path.to_path_buf();
    for _ in 0..16 {
        let meta = match std::fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(_) => return Ok(current),
        };
        if !meta.file_type().is_symlink() {
            return Ok(current);
        }
        let link = std::fs::read_link(&current)?;
        current = if link.is_absolute() {
            link
        } else {
            current
                .parent()
                .unwrap_or_else(|| Path::new("."))
                .join(link)
        };
    }
    Ok(current)
}

pub(super) fn save_session(files: &SessionFiles, snapshot: &SessionSnapshot) -> io::Result<()> {
    keep_recovery_copy(files)?;
    write_json(&files.session, snapshot)
}

pub(super) fn save_history(
    files: &SessionFiles,
    history: &SessionHistorySnapshot,
) -> io::Result<()> {
    write_json(&files.history, history)
}

pub(super) fn clear_session(files: &SessionFiles) -> io::Result<()> {
    keep_recovery_copy(files)?;
    clear_path(&files.session)
}

fn write_json<T: serde::Serialize>(path: &Path, value: &T) -> io::Result<()> {
    write_private_file(path, serde_json::to_string_pretty(value)?.as_bytes())
}

/// Replaces `path` so that a crash or power loss leaves either the old or the
/// new content. Session files contain command lines and terminal output, so
/// only the owner may read them.
fn write_private_file(path: &Path, content: &[u8]) -> io::Result<()> {
    let target = resolve_write_target(path)?;
    let dir = parent_dir(&target);
    std::fs::create_dir_all(dir)?;
    let (mut file, tmp_path) = create_temp_file(&target)?;
    let written = file
        .write_all(content)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&tmp_path, &target));
    drop(file);
    if let Err(err) = written {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    sync_dir(dir)
}

fn parent_dir(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn sync_dir(dir: &Path) -> io::Result<()> {
    match std::fs::File::open(dir)?.sync_all() {
        // Some network and FUSE filesystems cannot sync a directory.
        Err(err) if matches!(err.raw_os_error(), Some(libc::EINVAL | libc::ENOTSUP)) => Ok(()),
        result => result,
    }
}

fn temp_path(target: &Path) -> PathBuf {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = target.file_name().unwrap_or_default().to_string_lossy();
    target.with_file_name(format!(
        ".{name}.{}.{}.tmp",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ))
}

fn create_temp_file(target: &Path) -> io::Result<(std::fs::File, PathBuf)> {
    loop {
        let path = temp_path(target);
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => return Ok((file, path)),
            // Left behind by an earlier process with the same id.
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }
}

/// Deletes temporary files of processes that died while saving.
pub(super) fn remove_abandoned_temp_files(files: &SessionFiles) {
    for path in [&files.session, &files.history] {
        let Ok(target) = resolve_write_target(path) else {
            continue;
        };
        let prefix = format!(
            ".{}.",
            target.file_name().unwrap_or_default().to_string_lossy()
        );
        let Ok(entries) = std::fs::read_dir(parent_dir(&target)) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let owner = name
                .to_str()
                .and_then(|name| name.strip_prefix(&prefix)?.strip_suffix(".tmp"))
                .and_then(|rest| rest.split_once('.')?.0.parse::<u32>().ok());
            if owner.is_some_and(|pid| !crate::platform::process_exists(pid)) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

enum Stored<T> {
    Missing,
    Good(T),
    Newer(u32),
    Bad(String),
}

fn read_stored<T>(path: &Path, parse: fn(&str) -> Result<T, String>) -> Stored<T> {
    #[derive(serde::Deserialize)]
    struct FileVersion {
        #[serde(default)]
        version: u32,
    }

    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Stored::Missing,
        Err(err) => return Stored::Bad(err.to_string()),
    };
    let content = String::from_utf8_lossy(&bytes);
    match parse(&content) {
        Ok(value) => Stored::Good(value),
        Err(err) => match serde_json::from_str::<FileVersion>(&content) {
            Ok(file) if file.version > SNAPSHOT_VERSION => Stored::Newer(file.version),
            _ => Stored::Bad(err),
        },
    }
}

/// Keeps a copy of the session file that is about to be replaced or removed.
/// A file this version cannot read is never destroyed: if it cannot be copied,
/// the caller must leave it alone.
fn keep_recovery_copy(files: &SessionFiles) -> io::Result<()> {
    let kind = match read_stored(&files.session, parse_snapshot) {
        Stored::Missing => return Ok(()),
        Stored::Good(snapshot) if snapshot.tabs.is_empty() => return Ok(()),
        Stored::Good(_) => {
            if let Err(err) = copy_aside(&files.session, &files.last_good()) {
                warn!(err = %err, "failed to keep the previous session file");
            }
            return Ok(());
        }
        Stored::Newer(version) => format!("v{version}"),
        Stored::Bad(_) => "unreadable".to_string(),
    };
    preserve(files, &files.session, &format!("session-{kind}"))
}

/// Keeps a copy of a history file this version cannot read.
pub(super) fn keep_unreadable_history(files: &SessionFiles) -> io::Result<()> {
    let kind = match read_stored(&files.history, parse_history_snapshot) {
        Stored::Missing | Stored::Good(_) => return Ok(()),
        Stored::Newer(version) => format!("v{version}"),
        Stored::Bad(_) => "unreadable".to_string(),
    };
    preserve(files, &files.history, &format!("history-{kind}"))
}

/// Keeps the session file when some of its panes could not be restored, because
/// the next save describes only the panes that were.
pub fn keep_partially_restored_session() {
    let files = SessionFiles::current();
    if let Err(err) = preserve(&files, &files.session, "session-incomplete") {
        warn!(err = %err, "failed to keep the partially restored session file");
    }
}

/// Keeps the session file as it was before a panic, because later saves may
/// describe damaged state.
pub(crate) fn keep_session_before_panic_recovery() {
    let files = SessionFiles::current();
    if !files.session.exists() {
        return;
    }
    if let Err(err) = preserve(&files, &files.session, "session-before-panic") {
        warn!(err = %err, "failed to keep the session file after a panic");
    }
}

fn preserve(files: &SessionFiles, source: &Path, label: &str) -> io::Result<()> {
    let dir = files.backup_dir();
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    let copy = (stamp..)
        .map(|stamp| dir.join(format!("{stamp:015}-{label}.json")))
        .find(|copy| !copy.exists())
        .unwrap_or_else(|| dir.join(format!("{label}.json")));
    // Not a link: the README has users copy files over the session file.
    copy_aside_with(source, &copy, copy_synced)?;
    warn!(
        path = %source.display(),
        copy = %copy.display(),
        "kept a copy of a session file"
    );
    prune_preserved(&dir);
    Ok(())
}

fn prune_preserved(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut preserved: Vec<PathBuf> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(|first: char| first.is_ascii_digit()))
        })
        .collect();
    preserved.sort();
    let excess = preserved.len().saturating_sub(PRESERVED_LIMIT);
    for path in &preserved[..excess] {
        let _ = std::fs::remove_file(path);
    }
}

/// Atomically makes `copy` hold the content of `source`. A hard link is enough
/// because session files are only ever replaced, never modified.
fn copy_aside(source: &Path, copy: &Path) -> io::Result<()> {
    copy_aside_with(source, copy, |source, copy| {
        std::fs::hard_link(source, copy).or_else(|_| copy_synced(source, copy))
    })
}

fn copy_synced(source: &Path, copy: &Path) -> io::Result<()> {
    std::fs::copy(source, copy)?;
    std::fs::File::open(copy)?.sync_all()
}

fn copy_aside_with(
    source: &Path,
    copy: &Path,
    create: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let source = resolve_write_target(source)?;
    let dir = parent_dir(copy);
    std::fs::create_dir_all(dir)?;
    let tmp_path = temp_path(copy);
    let result = create(&source, &tmp_path)
        .and_then(|()| std::fs::set_permissions(&tmp_path, std::fs::Permissions::from_mode(0o600)))
        .and_then(|()| std::fs::rename(&tmp_path, copy));
    // Renaming one link over another link of the same file leaves both.
    let _ = std::fs::remove_file(&tmp_path);
    result?;
    sync_dir(dir)
}

pub(super) fn clear_path(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

pub fn load() -> Option<LoadedSession> {
    load_from(&SessionFiles::current())
}

fn load_from(files: &SessionFiles) -> Option<LoadedSession> {
    match read_stored(&files.session, parse_snapshot) {
        Stored::Missing => return None,
        Stored::Good(snapshot) => {
            return Some(LoadedSession {
                snapshot,
                from_backup: false,
            })
        }
        Stored::Newer(version) => warn!(
            file_version = version,
            supported = SNAPSHOT_VERSION,
            "session file is from a newer gmux version, using the last good copy"
        ),
        Stored::Bad(err) => {
            warn!(err = %err, "failed to read session file, using the last good copy")
        }
    }
    match read_stored(&files.last_good(), parse_snapshot) {
        Stored::Good(snapshot) => Some(LoadedSession {
            snapshot,
            from_backup: true,
        }),
        Stored::Missing | Stored::Newer(_) | Stored::Bad(_) => None,
    }
}

pub fn load_history() -> Option<SessionHistorySnapshot> {
    match read_stored(&SessionFiles::current().history, parse_history_snapshot) {
        Stored::Good(history) => Some(history),
        Stored::Missing => None,
        Stored::Newer(version) => {
            warn!(
                file_version = version,
                supported = SNAPSHOT_VERSION,
                "session history file is from a newer gmux version, ignoring"
            );
            None
        }
        Stored::Bad(err) => {
            warn!(err = %err, "failed to read session history file, ignoring");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::persist::snapshot::{PaneHistorySnapshot, TabHistorySnapshot};

    fn temp_files(name: &str) -> SessionFiles {
        let dir = std::env::temp_dir().join(format!(
            "gmux-session-tests-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        SessionFiles::in_dir(&dir)
    }

    fn snapshot(name: &str) -> SessionSnapshot {
        crate::persist::snapshot::test_snapshot(name)
    }

    fn tab_name(snapshot: &SessionSnapshot) -> &str {
        snapshot.tabs[0].custom_name.as_deref().unwrap()
    }

    fn stored_name(path: &Path) -> String {
        let content = std::fs::read_to_string(path).unwrap();
        tab_name(&parse_snapshot(&content).unwrap()).to_string()
    }

    fn preserved(files: &SessionFiles) -> Vec<(String, String)> {
        let mut found: Vec<_> = std::fs::read_dir(files.backup_dir())
            .into_iter()
            .flatten()
            .flatten()
            .map(|entry| {
                (
                    entry.file_name().to_string_lossy().into_owned(),
                    std::fs::read_to_string(entry.path()).unwrap(),
                )
            })
            .filter(|(name, _)| name != LAST_GOOD_NAME)
            .collect();
        found.sort();
        found
    }

    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn session_and_history_are_private_and_leave_no_temp_files() {
        let files = temp_files("private");
        std::fs::write(&files.session, "{}").unwrap();
        std::fs::set_permissions(&files.session, std::fs::Permissions::from_mode(0o644)).unwrap();
        let history = SessionHistorySnapshot {
            version: SNAPSHOT_VERSION,
            tabs: vec![TabHistorySnapshot {
                panes: std::collections::HashMap::from([(
                    0,
                    PaneHistorySnapshot {
                        ansi: "split-secret".to_string(),
                        lines: 1,
                    },
                )]),
            }],
        };

        save_session(&files, &snapshot("a")).unwrap();
        save_session(&files, &snapshot("b")).unwrap();
        save_history(&files, &history).unwrap();

        assert_eq!(mode(&files.session), 0o600);
        assert_eq!(mode(&files.history), 0o600);
        assert_eq!(mode(&files.last_good()), 0o600);
        assert!(!std::fs::read_to_string(&files.session)
            .unwrap()
            .contains("split-secret"));
        assert!(std::fs::read_to_string(&files.history)
            .unwrap()
            .contains("split-secret"));
        let mut names: Vec<_> = std::fs::read_dir(parent_dir(&files.session))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        assert_eq!(
            names,
            [BACKUP_DIR_NAME, "session-history.json", "session.json"]
        );
    }

    #[test]
    fn damaged_session_file_is_kept_and_the_last_good_copy_is_loaded() {
        let files = temp_files("damaged");
        save_session(&files, &snapshot("old")).unwrap();
        save_session(&files, &snapshot("new")).unwrap();
        std::fs::write(&files.session, "{\"version\": 4, \"tabs\": [").unwrap();

        let loaded = load_from(&files).unwrap();
        assert!(loaded.from_backup);
        assert_eq!(tab_name(&loaded.snapshot), "old");

        save_session(&files, &snapshot("next")).unwrap();
        assert_eq!(stored_name(&files.session), "next");
        assert_eq!(stored_name(&files.last_good()), "old");
        let kept = preserved(&files);
        assert_eq!(kept.len(), 1);
        assert!(kept[0].0.ends_with("-session-unreadable.json"));
        assert_eq!(kept[0].1, "{\"version\": 4, \"tabs\": [");
    }

    #[test]
    fn newer_session_file_survives_a_save_and_a_clear() {
        let newer = format!("{{\"version\": {}, \"tabs\": 7}}", SNAPSHOT_VERSION + 1);
        for clear in [false, true] {
            let files = temp_files(&format!("newer-{clear}"));
            std::fs::write(&files.session, &newer).unwrap();
            assert!(load_from(&files).is_none());

            if clear {
                clear_session(&files).unwrap();
                assert!(!files.session.exists());
            } else {
                save_session(&files, &snapshot("mine")).unwrap();
                assert_eq!(stored_name(&files.session), "mine");
            }

            let kept = preserved(&files);
            assert_eq!(kept.len(), 1);
            assert!(kept[0]
                .0
                .ends_with(&format!("-session-v{}.json", SNAPSHOT_VERSION + 1)));
            assert_eq!(kept[0].1, newer);
        }
    }

    #[test]
    fn unreadable_file_is_not_replaced_when_it_cannot_be_kept() {
        let files = temp_files("no-backup");
        std::fs::write(&files.session, "garbage").unwrap();
        std::fs::write(files.backup_dir(), "not a directory").unwrap();

        assert!(save_session(&files, &snapshot("mine")).is_err());

        assert_eq!(std::fs::read_to_string(&files.session).unwrap(), "garbage");
    }

    #[test]
    fn cleared_session_stays_cleared_but_keeps_a_copy() {
        let files = temp_files("cleared");
        save_session(&files, &snapshot("closed")).unwrap();

        clear_session(&files).unwrap();
        clear_session(&files).unwrap();

        assert!(load_from(&files).is_none());
        assert_eq!(stored_name(&files.last_good()), "closed");
    }

    #[test]
    fn preserved_file_keeps_its_content_when_the_session_file_is_edited() {
        let files = temp_files("edited");
        std::fs::create_dir_all(files.session.parent().unwrap()).unwrap();
        std::fs::write(&files.session, "garbage").unwrap();
        load_from(&files);
        save_session(&files, &snapshot("mine")).unwrap();
        let (name, _) = preserved(&files).remove(0);

        let backup = files.backup_dir().join(name);
        std::fs::copy(&backup, &files.session).unwrap();
        std::fs::write(&files.session, "other garbage").unwrap();
        save_session(&files, &snapshot("mine")).unwrap();
        std::fs::write(&files.session, "edited in place").unwrap();

        let kept: Vec<_> = preserved(&files)
            .into_iter()
            .map(|(_, text)| text)
            .collect();
        assert_eq!(kept, ["garbage", "other garbage"]);
    }

    #[test]
    fn preserved_files_are_limited() {
        let files = temp_files("limit");
        std::fs::create_dir_all(files.backup_dir()).unwrap();
        for i in 0..PRESERVED_LIMIT + 3 {
            std::fs::write(files.backup_dir().join(format!("{i:015}-x.json")), "x").unwrap();
        }
        std::fs::write(&files.session, "garbage").unwrap();

        save_session(&files, &snapshot("mine")).unwrap();

        let kept = preserved(&files);
        assert_eq!(kept.len(), PRESERVED_LIMIT);
        assert_eq!(kept[PRESERVED_LIMIT - 1].1, "garbage");
    }

    #[test]
    fn only_temp_files_of_dead_processes_are_removed() {
        let files = temp_files("abandoned");
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let dead = child.id();
        child.wait().unwrap();
        let sibling = |name: String| files.session.with_file_name(name);
        let abandoned = sibling(format!(".session.json.{dead}.0.tmp"));
        let live = sibling(format!(".session.json.{}.999.tmp", std::process::id()));
        let unrelated = sibling(".session.json.notes.tmp".to_string());
        for path in [&abandoned, &live, &unrelated] {
            std::fs::write(path, "x").unwrap();
        }

        remove_abandoned_temp_files(&files);

        assert!(!abandoned.exists());
        assert!(live.exists());
        assert!(unrelated.exists());
    }

    #[test]
    fn saves_write_through_symlinks() {
        for dangling in [false, true] {
            let files = temp_files(&format!("symlink-{dangling}"));
            let target = files.session.with_file_name("real.json");
            std::os::unix::fs::symlink("real.json", &files.session).unwrap();
            if !dangling {
                std::fs::write(&target, "{}").unwrap();
            }

            save_session(&files, &snapshot("linked")).unwrap();
            save_session(&files, &snapshot("again")).unwrap();

            assert!(std::fs::symlink_metadata(&files.session)
                .unwrap()
                .file_type()
                .is_symlink());
            assert_eq!(stored_name(&target), "again");
            assert_eq!(stored_name(&files.last_good()), "linked");
        }
    }
}
