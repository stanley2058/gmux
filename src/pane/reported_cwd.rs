//! Working directories that programs report with OSC 7.

use std::path::PathBuf;

/// The directory `report` names, if it exists on this machine. A shell on
/// another host reports its own directories.
pub(super) fn local_directory(report: &str) -> Option<PathBuf> {
    let path = if report.starts_with('/') {
        report.to_owned()
    } else {
        let (scheme, rest) = report.split_once("://")?;
        let (host, path) = rest.split_at(rest.find('/')?);
        if !is_local_host(host) {
            return None;
        }
        match scheme {
            "file" => percent_decoded(path)?,
            "kitty-shell-cwd" => path.to_owned(),
            _ => return None,
        }
    };
    let path = PathBuf::from(path);
    (path.is_absolute() && path.is_dir()).then_some(path)
}

fn is_local_host(host: &str) -> bool {
    host.is_empty()
        || host.eq_ignore_ascii_case("localhost")
        || crate::platform::hostname().is_some_and(|name| host.eq_ignore_ascii_case(&name))
}

fn percent_decoded(text: &str) -> Option<String> {
    let mut decoded = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte != b'%' {
            decoded.push(byte);
            continue;
        }
        let mut digit = || char::from(bytes.next()?).to_digit(16);
        decoded.push((digit()? * 16 + digit()?) as u8);
    }
    String::from_utf8(decoded).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_existing_directories_on_this_machine_are_used() {
        let base = std::env::temp_dir().join(format!("gmux-osc7-{}", std::process::id()));
        let directory = base.join("a b%漢");
        std::fs::create_dir_all(&directory).unwrap();
        let file = directory.join("file");
        std::fs::write(&file, "").unwrap();
        let raw = directory.to_str().unwrap();
        let encoded = raw.replace('%', "%25").replace(' ', "%20");
        let encoded = encoded.replace('漢', "%E6%BC%a2");
        let hostname = crate::platform::hostname().unwrap_or_default();

        for report in [
            raw.to_owned(),
            format!("file://{encoded}"),
            format!("file://localhost{encoded}"),
            format!("file://{hostname}{encoded}"),
            format!("kitty-shell-cwd://{hostname}{raw}"),
        ] {
            assert_eq!(
                local_directory(&report),
                Some(directory.clone()),
                "{report}"
            );
        }
        for report in [
            String::new(),
            "relative".to_owned(),
            "file://".to_owned(),
            "file:///%".to_owned(),
            "file:///%zz".to_owned(),
            format!("file://not-this-machine.example{encoded}"),
            format!("http://localhost{encoded}"),
            format!("file://{encoded}/missing"),
            format!("file://{encoded}/file"),
        ] {
            assert_eq!(local_directory(&report), None, "{report}");
        }
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[tokio::test]
    async fn a_pane_without_a_readable_process_uses_the_reported_directory() {
        let directory = std::env::temp_dir().canonicalize().unwrap();
        let report = format!("\x1b]7;file://{}\x1b\\", directory.display());
        let runtime = crate::pane::PaneRuntime::test_with_screen_bytes(20, 3, report.as_bytes());
        assert_eq!(runtime.cwd(), Some(directory));
        let silent = crate::pane::PaneRuntime::test_with_screen_bytes(20, 3, b"");
        assert_eq!(silent.cwd(), None);
    }
}
