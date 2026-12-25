//! The files the exact lane reads when there is no text index.
//!
//! One search can run several passes: for the whole query, for each identifier
//! in it, and for each spelling of an identifier. They all go through the same
//! files in the same order, so the request walks the checkout once and keeps
//! the sorted list for its later passes.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::super::{folder_scope, request_files};
use crate::grep_executor;
use crate::search_state::request_files::{WalkScope, WalkedFiles};

/// The files a pass reads, in reading order. A pass with a file limit of its
/// own, or one that keeps the order of the walk, does its own walk.
pub(super) fn collect_fallback_files(
    root: &Path,
    include_tests: bool,
    file_limit: usize,
    budget: Duration,
    deadline: Instant,
    directory_order: bool,
) -> Arc<WalkedFiles> {
    let filters = folder_scope::filters();
    let walk = || {
        let walk = if file_limit == usize::MAX {
            grep_executor::source_first_fallback_walk_files(root, deadline, &filters)
        } else {
            grep_executor::bounded_fallback_walk_files_with_limits(
                root,
                root,
                &filters,
                file_limit.saturating_add(1).max(1024),
                budget,
            )
        };
        let visible = folder_scope::candidates(root, include_tests);
        let mut files = walk.files;
        files.retain(|path| visible(path));
        if !directory_order {
            files = source_first(files, root);
        }
        WalkedFiles {
            files,
            walk_truncated: walk.walk_truncated,
            skipped_foreign_mounts: walk.skipped_foreign_mounts,
            entries_visited: walk.entries_visited,
        }
    };
    match request_files::current() {
        Some(request) if file_limit == usize::MAX && !directory_order => {
            let scope = WalkScope {
                root: root.to_path_buf(),
                folder: folder_scope::folder(),
                include_tests,
            };
            request.walked(scope, walk)
        }
        _ => Arc::new(walk()),
    }
}

/// Source before documentation and data, and byte-wise path order within each
/// group, so that bounded pages do not depend on directory order.
fn source_first(files: Vec<PathBuf>, root: &Path) -> Vec<PathBuf> {
    let (mut source, mut other): (Vec<_>, Vec<_>) = files
        .into_iter()
        .partition(|path| grep_executor::is_fallback_source_path(path));
    for group in [&mut source, &mut other] {
        group.sort_by(|a, b| relative_bytes(a, root).cmp(relative_bytes(b, root)));
    }
    source.append(&mut other);
    source
}

fn relative_bytes<'a>(path: &'a Path, root: &Path) -> &'a [u8] {
    path.strip_prefix(root)
        .unwrap_or(path)
        .as_os_str()
        .as_encoded_bytes()
}
