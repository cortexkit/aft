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
/// FSEvents: on a busy machine building the marker file itself can take most of a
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
}
