use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};

use portable_pty::CommandBuilder;
use tracing::warn;

use crate::config::DEFAULT_TERMINAL_TERM;

/// Known by every terminfo database in use, and the closest match for Ghostty.
const FALLBACK_TERM: &str = "xterm-256color";
const PANE_COLORTERM: &str = "truecolor";
const PANE_TERM_PROGRAM: &str = "gmux";

/// Directories that common ncurses builds search after the environment. A build
/// can use fewer, which only matters if the entry exists nowhere else.
const SYSTEM_TERMINFO_DIRS: [&str; 4] = [
    "/etc/terminfo",
    "/lib/terminfo",
    "/usr/share/terminfo",
    "/usr/lib/terminfo",
];

/// Variables that describe the terminal or multiplexer around the server.
/// Programs use them to pick escape sequences, but they talk to gmux.
const HOST_IDENTITY_VARS: [&str; 16] = [
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "TERM_SESSION_ID",
    "LC_TERMINAL",
    "LC_TERMINAL_VERSION",
    "VTE_VERSION",
    "XTERM_VERSION",
    "XTERM_SHELL",
    "XTERM_LOCALE",
    "TERMINATOR_UUID",
    "TILIX_ID",
    "WT_SESSION",
    "WT_PROFILE_ID",
    "TMUX",
    "TMUX_PANE",
    "STY",
];
const HOST_IDENTITY_PREFIXES: [&str; 8] = [
    "KITTY_",
    "WEZTERM_",
    "GHOSTTY_",
    "ALACRITTY_",
    "KONSOLE_",
    "ITERM_",
    "FOOT_",
    "ZELLIJ",
];

fn identifies_host_terminal(name: &OsStr) -> bool {
    name.to_str().is_some_and(|name| {
        HOST_IDENTITY_VARS.contains(&name)
            || HOST_IDENTITY_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
                // Users set these for their tools, and they identify nothing.
                && !name.contains("_CONFIG_")
    })
}

/// Makes a pane describe gmux instead of the terminal that started the server.
/// Call this before applying variables that the user or an API caller chose.
pub(super) fn apply_pane_terminal_env(cmd: &mut CommandBuilder, term: &str) {
    for (name, _) in std::env::vars_os() {
        if identifies_host_terminal(&name) {
            cmd.env_remove(name);
        }
    }
    cmd.env("TERM", normalized_pane_term(term));
    cmd.env("COLORTERM", PANE_COLORTERM);
    cmd.env("TERM_PROGRAM", PANE_TERM_PROGRAM);
    cmd.env("TERM_PROGRAM_VERSION", crate::build_info::BASE_VERSION);
}

pub(super) fn normalized_pane_term(term: &str) -> &str {
    let trimmed = term.trim();
    if trimmed.is_empty() {
        DEFAULT_TERMINAL_TERM
    } else {
        trimmed
    }
}

/// The TERM for new panes. An empty setting means Ghostty's own entry where
/// programs can find it.
pub(crate) fn resolve_pane_term(configured: &str) -> String {
    let configured = configured.trim();
    if !configured.is_empty() {
        return configured.to_string();
    }
    let directories = terminfo_directories(|name| std::env::var_os(name));
    if terminfo_entry_exists(DEFAULT_TERMINAL_TERM, &directories) {
        return DEFAULT_TERMINAL_TERM.to_string();
    }
    warn!(
        missing = DEFAULT_TERMINAL_TERM,
        term = FALLBACK_TERM,
        searched = ?directories,
        "terminfo entry not found, panes use the fallback TERM; set terminal.term to override"
    );
    FALLBACK_TERM.to_string()
}

fn terminfo_directories(var: impl Fn(&str) -> Option<OsString>) -> Vec<PathBuf> {
    let non_empty = |name| var(name).filter(|value| !value.is_empty());
    let mut directories = Vec::new();
    directories.extend(non_empty("TERMINFO").map(PathBuf::from));
    directories.extend(non_empty("HOME").map(|home| Path::new(&home).join(".terminfo")));
    if let Some(list) = non_empty("TERMINFO_DIRS") {
        directories.extend(std::env::split_paths(&list).filter(|dir| !dir.as_os_str().is_empty()));
    }
    directories.extend(SYSTEM_TERMINFO_DIRS.map(PathBuf::from));
    directories
}

fn terminfo_entry_exists(term: &str, directories: &[PathBuf]) -> bool {
    let Some(first) = term.chars().next() else {
        return false;
    };
    // Case-insensitive file systems name the directory after the hex code.
    let subdirectories = [first.to_string(), format!("{:x}", first as u32)];
    directories.iter().any(|directory| {
        subdirectories
            .iter()
            .any(|subdirectory| directory.join(subdirectory).join(term).is_file())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn configured_term_is_kept_without_a_terminfo_entry() {
        assert_eq!(resolve_pane_term(" no-such-term "), "no-such-term");
    }

    #[test]
    fn terminfo_entries_are_found_where_ncurses_looks() {
        let root = std::env::temp_dir().join(format!("gmux-terminfo-{}", std::process::id()));
        for (variable, base, subdirectory) in [
            ("TERMINFO", "info", "t"),
            ("HOME", "home/.terminfo", "74"),
            ("TERMINFO_DIRS", "dirs", "t"),
        ] {
            let directory = root.join(base).join(subdirectory);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join("test-term"), b"").unwrap();
            let value = match variable {
                "HOME" => root.join("home").into_os_string(),
                "TERMINFO_DIRS" => {
                    std::env::join_paths([PathBuf::new(), root.join("dirs")]).unwrap()
                }
                _ => root.join(base).into_os_string(),
            };
            let directories =
                terminfo_directories(|name| (name == variable).then(|| value.clone()));
            assert!(
                terminfo_entry_exists("test-term", &directories),
                "{variable}"
            );
        }
        std::fs::remove_dir_all(&root).unwrap();

        let directories = terminfo_directories(|_| None);
        assert_eq!(directories.len(), SYSTEM_TERMINFO_DIRS.len());
        assert!(!terminfo_entry_exists("gmux-no-such-term", &directories));
    }

    #[test]
    fn host_identity_is_recognized() {
        for name in [
            "TERM_PROGRAM",
            "KITTY_WINDOW_ID",
            "WEZTERM_PANE",
            "GHOSTTY_RESOURCES_DIR",
            "VTE_VERSION",
            "TMUX",
        ] {
            assert!(identifies_host_terminal(OsStr::new(name)), "{name}");
        }
        for name in [
            "TERM",
            "TERMINFO",
            "PATH",
            "GMUX_ENV",
            "TMUX_TMPDIR",
            "KITTY_CONFIG_DIRECTORY",
            "ZELLIJ_CONFIG_DIR",
        ] {
            assert!(!identifies_host_terminal(OsStr::new(name)), "{name}");
        }
    }

    #[test]
    fn pane_environment_replaces_the_host_identity() {
        let _guard = crate::test_support::env_lock();
        std::env::set_var("KITTY_WINDOW_ID", "7");
        let mut cmd = CommandBuilder::new("true");
        apply_pane_terminal_env(&mut cmd, "");
        std::env::remove_var("KITTY_WINDOW_ID");

        assert_eq!(cmd.get_env("KITTY_WINDOW_ID"), None);
        assert_eq!(cmd.get_env("TERM"), Some(OsStr::new(DEFAULT_TERMINAL_TERM)));
        assert_eq!(cmd.get_env("TERM_PROGRAM"), Some(OsStr::new("gmux")));
    }
}
