//! What the inspect cache stores for a file the dead-code scan could not read.

use super::*;

/// `oversized` is the stamp whose size is over the limit. Pass `None` when only a
/// read found the file oversized while its metadata shows a small file: a stamp
/// of the small file would make this skip look current.
pub(super) fn oversized_file_contribution(
    file: &Path,
    file_name: &str,
    oversized: Option<SourceStamp>,
) -> FileContribution {
    FileContribution::new(
        InspectCategory::DeadCode,
        file.to_path_buf(),
        oversized.unwrap_or_else(|| SourceStamp::unread(None)),
        json!({
            "file": file_name, "facts_format_version": DEAD_CODE_FACTS_FORMAT_VERSION,
            "exports": [], "skipped_files": [{"file": file_name, "reason": GRAPH_TOO_LARGE}]
        }),
    )
}
