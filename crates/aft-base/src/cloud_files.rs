//! Background file opens may only use content that is already local.

pub use aft_store::cloud_files::*;

use std::io;
use std::path::Path;

pub(crate) const REASON: &str = "content is only in the cloud";

#[derive(Debug)]
struct CloudOnly;

impl std::fmt::Display for CloudOnly {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        out.write_str(REASON)
    }
}

impl std::error::Error for CloudOnly {}

pub fn is_cloud_only_error(error: &io::Error) -> bool {
    error.get_ref().is_some_and(|cause| cause.is::<CloudOnly>())
}

pub fn require_local_metadata(path: &Path, metadata: &std::fs::Metadata) -> io::Result<()> {
    if content_is_local(path, metadata) {
        Ok(())
    } else {
        Err(io::Error::other(CloudOnly))
    }
}

/// Use when the reader does not already have metadata. On Linux this is a
/// no-op in production. Check the link's target only when the file is a link.
pub fn require_local(path: &Path) -> io::Result<()> {
    if cfg!(any(
        target_os = "macos",
        windows,
        test,
        feature = "test-support"
    )) {
        let metadata = crate::network_share::look::symlink_metadata(path)?;
        if metadata.file_type().is_symlink() {
            require_local_metadata(path, &crate::network_share::look::metadata(path)?)
        } else {
            require_local_metadata(path, &metadata)
        }
    } else {
        Ok(())
    }
}

pub fn note_omission(path: &Path) {
    crate::bounded_io::note_skipped_file(path, REASON);
}

/// A broad search must also disclose the coverage it lost at this open.
pub fn require_local_for_search(path: &Path) -> io::Result<()> {
    require_local(path).inspect_err(|error| note_search_error(path, error))
}

pub fn note_search_error(path: &Path, error: &io::Error) {
    if is_cloud_only_error(error) {
        note_omission(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cloud_source_reads_and_freshness_never_open_the_placeholder() {
        use crate::cache_freshness::{self, FreshnessVerdict};

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let path = root.join("document.txt");
        std::fs::write(&path, "needle").unwrap();
        let cached = cache_freshness::collect(&path).unwrap();
        let _cloud = test_support::mark_cloud_only(&path);
        let probe = crate::project_content::Probe::new(&root);
        assert!(is_cloud_only_error(
            &crate::project_content::read(&path).unwrap_err()
        ));
        assert!(is_cloud_only_error(
            &cache_freshness::hash_file_if_small(&path, 6).unwrap_err()
        ));
        assert_eq!(
            cache_freshness::verify_file_strict(&path, &cached),
            FreshnessVerdict::HotFresh
        );
        assert!(probe.paths().is_empty());
    }

    #[test]
    fn cloud_gap_counts_distinct_paths_and_caps_the_preview() {
        let reply = crate::bounded_io::with_skip_disclosure(|| {
            for n in 0..23 {
                let path = format!("cloud-{n:02}.txt");
                note_omission(Path::new(&path));
                note_omission(Path::new(&path));
            }
            crate::protocol::Response::success("cloud", serde_json::json!({"text": "No results."}))
        });
        assert_eq!(reply.data["cloud_only"]["count"], 23);
        assert_eq!(
            reply.data["cloud_only"]["paths"].as_array().unwrap().len(),
            20
        );
        assert_eq!(reply.data["complete"], false);
        let text = reply.data["text"].as_str().unwrap();
        assert_eq!(
            text.matches("23 files are only in the cloud, so AFT didn't read them.")
                .count(),
            1
        );
    }
}
