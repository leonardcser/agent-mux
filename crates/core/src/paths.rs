//! Directory paths as agent-mux writes and compares them.

use std::path::{Component, Path, PathBuf};

const DELETED: &str = " (deleted)";

/// `path` with a leading `~` replaced by the home directory.
pub fn expand_home(path: &str) -> String {
    let home = || std::env::var("HOME").unwrap_or_default();
    match path.strip_prefix('~') {
        Some("") => home(),
        Some(rest) if rest.starts_with('/') => format!("{}{rest}", home()),
        _ => path.to_string(),
    }
}

/// `path` with the home directory written `~`, as lists show it.
pub fn shorten_home(path: &str) -> String {
    let home = std::env::var("HOME").unwrap_or_default();
    match path.strip_prefix(&home) {
        Some(rest) if !home.is_empty() && (rest.is_empty() || rest.starts_with('/')) => {
            format!("~{rest}")
        }
        _ => path.to_string(),
    }
}

/// `path` with `.` and `..` resolved without touching the file system.
pub fn clean_path(path: &Path) -> PathBuf {
    let mut clean = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                clean.pop();
            }
            other => clean.push(other),
        }
    }
    clean
}

/// A directory tmux reports for a pane, without the mark of a deleted one.
pub fn strip_deleted(path: &str) -> &str {
    path.strip_suffix(DELETED).unwrap_or(path)
}

/// The directory a pane works in, marked `<dir> (deleted)` while it does not
/// exist. Linux reports the marker itself for a process whose directory was
/// removed, and keeps doing so after the directory is created again, because
/// the process still holds the old one; macOS reports the old path unmarked.
/// Either way, a path that exists is the directory the user means.
pub fn live_path(path: &str) -> String {
    let live = strip_deleted(path);
    if live.is_empty() || Path::new(live).is_dir() {
        live.to_string()
    } else {
        format!("{live}{DELETED}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn home_is_written_as_a_tilde_both_ways() {
        let home = std::env::var("HOME").unwrap();
        assert_eq!(expand_home("~/dev"), format!("{home}/dev"));
        assert_eq!(expand_home("~"), home);
        assert_eq!(expand_home("~other/x"), "~other/x");
        assert_eq!(shorten_home(&format!("{home}/dev")), "~/dev");
        assert_eq!(shorten_home(&format!("{home}x")), format!("{home}x"));
    }

    #[test]
    fn missing_directories_carry_the_deleted_marker_until_recreated() {
        let temporary = tempfile::tempdir().unwrap();
        let dir = temporary.path().join("worktree");
        let plain = dir.to_str().unwrap();
        let reported = format!("{plain} (deleted)");
        // Gone, whether or not the system marks it.
        assert_eq!(live_path(&reported), reported);
        assert_eq!(live_path(plain), reported);
        std::fs::create_dir(&dir).unwrap();
        assert_eq!(live_path(&reported), plain);
        assert_eq!(live_path(plain), plain);
        assert_eq!(live_path(""), "");
    }

    #[test]
    fn clean_paths_resolve_dots_without_the_file_system() {
        assert_eq!(clean_path(Path::new("/a/./b/../c/")), PathBuf::from("/a/c"));
    }
}
