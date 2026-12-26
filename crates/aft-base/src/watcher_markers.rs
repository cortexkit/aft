//! Filename protocols reserved for watcher acknowledgments, not project content,
//! and how long a finished command waits for one.

use std::path::Path;
use std::time::Duration;

pub const MARKER_PREFIX: &str = ".aft-flush-";
pub const GIT_MARKER_PREFIX: &str = "aft-flush-";
const PREFIX: &str = ".aft-cookie-";

/// How long a finished command waits for the watcher to acknowledge its flush marker.
///
/// Native Windows file notifications are slower and less prompt than inotify or
/// FSEvents: on a busy machine creating the marker folder itself can take most of a
/// second, so a 300 ms cap reports changes as incomplete even though every file was
/// seen. The larger Windows cap gives the acknowledgement more time without
/// delaying the usual case where the marker is seen and removed promptly.
#[cfg(windows)]
#[doc(hidden)]
pub const BASH_FLUSH_LIMIT: Duration = Duration::from_millis(1500);
#[cfg(not(windows))]
#[doc(hidden)]
pub const BASH_FLUSH_LIMIT: Duration = Duration::from_millis(300);

pub fn is_cookie_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .and_then(|name| name.strip_prefix(PREFIX))
        .and_then(|suffix| suffix.split_once('-'))
        .is_some_and(|(pid, nonce)| {
            !pid.is_empty()
                && pid.bytes().all(|byte| byte.is_ascii_digit())
                && !nonce.is_empty()
                && nonce
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        })
}

const REMOVE_ATTEMPTS: u32 = 10;

/// Removes a watcher marker without recursing. Markers are empty folders;
/// a leftover marker from an older AFT can still be a file, so accept both.
/// A path that is already gone counts as removed.
pub fn remove_marker(path: &Path) -> std::io::Result<()> {
    for attempt in 1..=REMOVE_ATTEMPTS {
        match std::fs::remove_dir(path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(_) if !cfg!(windows) || !path.is_dir() => break,
            Err(error) if attempt == REMOVE_ATTEMPTS => return Err(error),
            // Windows refuses while anybody, such as a virus scanner, has the folder open.
            Err(_) => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

pub fn is_marker_path(path: &Path) -> bool {
    // Project content excludes both acknowledgment protocols. Command-completion
    // intake uses only flush markers so index-delivery cookies still reach their
    // ordered event queue.
    is_cookie_path(path) || is_flush_marker_path(path)
}

pub fn is_flush_marker_path(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
        return false;
    };
    let suffix = name.strip_prefix(MARKER_PREFIX).or_else(|| {
        path.parent()
            .and_then(Path::file_name)
            .filter(|parent| *parent == ".git")
            .and_then(|_| name.strip_prefix(GIT_MARKER_PREFIX))
    });
    suffix
        .and_then(|suffix| suffix.split_once('-'))
        .is_some_and(|(pid, number)| {
            !pid.is_empty()
                && !number.is_empty()
                && pid.bytes().all(|byte| byte.is_ascii_digit())
                && number.bytes().all(|byte| byte.is_ascii_digit())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserved_marker_names_require_valid_suffixes_and_git_parent() {
        for name in [
            ".aft-flush-12-3",
            ".git/aft-flush-12-3",
            ".aft-cookie-12-a-b",
        ] {
            assert!(is_marker_path(Path::new(name)), "{name}");
        }
        for name in [
            "aft-flush-12-3",
            "other/aft-flush-12-3",
            ".aft-flush--3",
            ".aft-flush-12-x",
            ".aft-cookie-12-",
            ".aft-cookie-x-ok",
        ] {
            assert!(!is_marker_path(Path::new(name)), "{name}");
        }
    }

    #[test]
    fn remove_marker_deletes_folders_and_leftover_files_without_recursing() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join(".aft-cookie-12-a");
        std::fs::create_dir(&folder).unwrap();
        remove_marker(&folder).unwrap();
        assert!(!folder.exists());

        let leftover = root.path().join(".aft-flush-12-3");
        std::fs::write(&leftover, b"").unwrap();
        remove_marker(&leftover).unwrap();
        assert!(!leftover.exists());

        let absent = root.path().join(".aft-flush-12-4");
        remove_marker(&absent).unwrap();

        let nonempty = root.path().join(".aft-cookie-12-b");
        std::fs::create_dir(&nonempty).unwrap();
        let child = nonempty.join("kept.txt");
        std::fs::write(&child, b"keep").unwrap();
        assert!(remove_marker(&nonempty).is_err());
        assert!(child.exists(), "marker removal must never be recursive");
    }
}
