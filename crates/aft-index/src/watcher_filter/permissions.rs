//! Permission changes, which the filter does not report.

use super::*;

impl WatcherFilterConfig {
    /// Notes the paths of an event that says only who may read or run a
    /// file. The filter drops it because the content is the same, but it can
    /// make a file readable that an index could not read, or the reverse, so
    /// a route bind checks these paths.
    pub(super) fn note_permission_event(&self, matcher: &SharedGitignore, event: &notify::Event) {
        use notify::event::{MetadataKind, ModifyKind};
        if !matches!(
            event.kind,
            notify::EventKind::Modify(ModifyKind::Metadata(
                MetadataKind::Permissions | MetadataKind::Ownership
            ))
        ) {
            return;
        }
        let paths = event
            .paths
            .iter()
            .filter(|path| !watcher_path_is_high_churn_infra(path))
            .map(|path| intake::canonicalize_watcher_path(path.clone()))
            .filter(|path| {
                path.starts_with(&self.project_root)
                    && !watcher_path_is_infra_skip_under(&self.project_root, path)
                    && !with_matcher_snapshot(matcher, |matcher| {
                        watcher_path_is_ignored(matcher, path, path.is_dir())
                    })
            })
            .collect::<Vec<_>>();
        self.counters.note_heard(&paths);
    }
}
