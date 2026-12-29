//! Path admission shared by full and bounded listings of indexed files.

use std::path::{Path, PathBuf};

use aft_base::project_walk::{GuardedWalkBuilder, WalkGuard};

use super::{
    canonicalize_for_search_membership, is_within_search_root, project_walk_builder_pruned,
    PathFilters,
};

pub struct IndexedGlobMatcher {
    filters: PathFilters,
    raw_root: PathBuf,
    canonical_root: PathBuf,
    file_scope: bool,
    guard: WalkGuard,
}

impl IndexedGlobMatcher {
    pub fn new(pattern: &str, search_root: &Path, secondary_root: Option<&Path>) -> Option<Self> {
        let (_, mut filters) = crate::grep_executor::glob_path_filters(pattern).ok()?;
        if let Some(root) = secondary_root {
            filters = filters.with_secondary_filter_root(root);
        }
        Some(Self {
            filters,
            raw_root: search_root.to_path_buf(),
            canonical_root: canonicalize_for_search_membership(search_root),
            file_scope: search_root.is_file(),
            guard: WalkGuard::for_root(search_root),
        })
    }

    pub fn matches(&self, path: &Path) -> bool {
        if path.as_os_str().is_empty() {
            return false;
        }
        // A stored Windows path can use the raw or canonical spelling, such
        // as a short filename alias. Use the spelling that contains the path
        // as the searched-folder base.
        let root = if is_within_search_root(&self.raw_root, path) {
            self.raw_root.as_path()
        } else if is_within_search_root(&self.canonical_root, path) {
            self.canonical_root.as_path()
        } else {
            return false;
        };
        // A file scope matches its basename, not the empty path relative to itself.
        let base = if self.file_scope {
            root.parent().unwrap_or(root)
        } else {
            root
        };
        !self.guard.prunes(path) && self.filters.matches(base, path)
    }
}

/// Walk files before an index snapshot is available and record any gaps in coverage.
pub fn checked_project_walk_builder(
    root: &Path,
    coverage: crate::grep_executor::WalkCoverage,
    filters: PathFilters,
) -> GuardedWalkBuilder {
    crate::io_accounting::WORK
        .full_walks
        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let boundary = crate::walk_boundary::DeviceBoundary::for_root(root)
        .inspect_err(|error| coverage.record_error(root, error))
        .ok();
    let bounded_ignores = (!crate::data_layer::read_fence::active())
        .then(|| crate::project_walk::BoundedIgnoreRules::for_root(root))
        .flatten();
    project_walk_builder_pruned(root, checked_project_content_excludes, move |entry| {
        let is_dir = entry.file_type().is_some_and(|kind| kind.is_dir());
        filters.admits_walk_entry(entry.path(), is_dir)
            && !bounded_ignores
                .as_ref()
                .is_some_and(|rules| rules.is_ignored(entry.path(), is_dir))
            && (!is_dir || coverage.allows_device(entry.path(), boundary.as_ref()))
    })
}

fn checked_project_content_excludes(path: &Path, kind: Option<&std::fs::FileType>) -> bool {
    if crate::project_content::is_cortexkit_data_read_denied(path) {
        crate::data_layer::read_fence::capture().record_floor(path);
        return true;
    }
    crate::project_content::is_excluded_with_file_type(path, kind)
}
