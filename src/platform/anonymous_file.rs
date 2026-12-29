use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// Creates a private file without a name, which disappears with its last
/// descriptor. It lives in memory where the system supports that.
pub fn anonymous_file(name: &str) -> io::Result<File> {
    #[cfg(target_os = "linux")]
    match memory_file(name) {
        Ok(file) => return Ok(file),
        Err(err) => tracing::debug!(%err, "memory file unavailable; using a temporary file"),
    }
    unlinked_file(&std::env::temp_dir(), name)
}

#[cfg(target_os = "linux")]
fn memory_file(name: &str) -> io::Result<File> {
    use std::os::fd::FromRawFd;

    let name = std::ffi::CString::new(name)?;
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn unlinked_file(directory: &Path, name: &str) -> io::Result<File> {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let path = directory.join(format!("{name}-{}-{nanos}", std::process::id()));
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    std::fs::remove_file(&path)?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Seek, Write};
    use std::os::unix::fs::MetadataExt;

    #[test]
    fn unlinked_file_is_private_and_leaves_no_name() {
        let directory = std::env::temp_dir().join(format!("gmux-unlinked-{}", std::process::id()));
        std::fs::create_dir_all(&directory).unwrap();

        let mut file = unlinked_file(&directory, "test").unwrap();

        assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
        let metadata = file.metadata().unwrap();
        assert_eq!(metadata.nlink(), 0);
        assert_eq!(metadata.mode() & 0o777, 0o600);
        file.write_all(b"contents").unwrap();
        file.rewind().unwrap();
        let mut contents = String::new();
        file.read_to_string(&mut contents).unwrap();
        assert_eq!(contents, "contents");
        std::fs::remove_dir(&directory).unwrap();
    }
}
