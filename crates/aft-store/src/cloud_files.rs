//! Residency from an existing file metadata observation, without a content open.

use std::fs::Metadata;
use std::path::Path;

#[cfg(any(test, target_os = "macos"))]
const SF_DATALESS: u32 = 0x4000_0000;
#[cfg(any(test, windows))]
const RECALL_ON_DATA_ACCESS: u32 = 0x0040_0000;
#[cfg(any(test, windows))]
const RECALL_ON_OPEN: u32 = 0x0004_0000;
#[cfg(any(test, windows))]
const OFFLINE: u32 = 0x0000_1000;

/// Whether the file has content available locally. Use metadata of the file
/// that would be opened, rather than metadata of a symlink pointing to it.
/// A provider can still evict the file between this observation and an open.
/// Tests use the path to control this check.
#[must_use]
pub fn content_is_local(path: &Path, metadata: &Metadata) -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if test_support::is_cloud_only(path) {
        return false;
    }
    let _ = (path, metadata);
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt;
        mac_content_is_local(metadata.st_flags())
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        windows_content_is_local(metadata.file_attributes())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    true
}

#[cfg(any(test, target_os = "macos"))]
fn mac_content_is_local(flags: u32) -> bool {
    flags & SF_DATALESS == 0
}

#[cfg(any(test, windows))]
fn windows_content_is_local(attributes: u32) -> bool {
    attributes & (RECALL_ON_DATA_ACCESS | RECALL_ON_OPEN | OFFLINE) == 0
}

#[cfg(any(test, feature = "test-support"))]
pub mod test_support {
    use std::collections::BTreeSet;
    use std::path::{Path, PathBuf};
    use std::sync::{LazyLock, Mutex};

    static CLOUD_ONLY: LazyLock<Mutex<BTreeSet<PathBuf>>> = LazyLock::new(Mutex::default);

    /// One spelling per file: on Windows a walk may name a fixture by its long
    /// path while the test holds the short one, and a Mac has two names for its
    /// temporary folder.
    fn one_spelling(path: &Path) -> PathBuf {
        path.canonicalize().unwrap_or_else(|_| path.to_owned())
    }

    /// Marks a fixture file for all threads until the guard is dropped.
    #[must_use]
    pub fn mark_cloud_only(path: &Path) -> CloudOnly {
        let path = one_spelling(path);
        assert!(CLOUD_ONLY.lock().unwrap().insert(path.clone()));
        CloudOnly(path)
    }

    #[derive(Debug)]
    pub struct CloudOnly(PathBuf);

    impl Drop for CloudOnly {
        fn drop(&mut self) {
            CLOUD_ONLY.lock().unwrap().remove(&self.0);
        }
    }

    pub(super) fn is_cloud_only(path: &Path) -> bool {
        let marked = CLOUD_ONLY.lock().unwrap();
        !marked.is_empty() && marked.contains(&one_spelling(path))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_flags_identify_nonresident_content() {
        assert!(mac_content_is_local(0x20));
        assert!(!mac_content_is_local(SF_DATALESS | 0x20));
        assert!(windows_content_is_local(0x20));
        for flag in [RECALL_ON_DATA_ACCESS, RECALL_ON_OPEN, OFFLINE] {
            assert!(!windows_content_is_local(flag | 0x20));
        }
    }

    #[test]
    fn cloud_metadata_marks_an_ordinary_file_local() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let metadata = std::fs::symlink_metadata(file.path()).unwrap();
        assert!(content_is_local(file.path(), &metadata));
    }

    #[cfg(windows)]
    #[test]
    fn cloud_metadata_reads_the_windows_offline_attribute() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("offline.txt");
        std::fs::write(&file, "content").unwrap();
        assert!(
            std::process::Command::new("attrib")
                .arg("+O")
                .arg(&file)
                .status()
                .unwrap()
                .success()
        );
        let metadata = std::fs::symlink_metadata(&file).unwrap();
        assert!(!content_is_local(&file, &metadata));
        let listed = std::fs::read_dir(dir.path())
            .unwrap()
            .next()
            .unwrap()
            .unwrap();
        assert!(!content_is_local(&file, &listed.metadata().unwrap()));
    }
}
