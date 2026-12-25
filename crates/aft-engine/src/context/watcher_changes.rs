use std::any::Any;
use std::ops::Deref;
use std::path::PathBuf;
use std::sync::Arc;

use crate::bash_changed_files::{Journal, WatcherRules};
use crate::lsp::manager::LspManager;
use crate::lsp::pending_changes::send_or_queue_lsp_change;
use crate::watcher_backend::change_sink::WatcherChangeSink;
use crate::watcher_backend::counters::WatcherCounters;

#[path = "inspect_diagnostics_host.rs"]
mod inspect_diagnostics_host;

/// The rules the project's watcher applies to its own events.
struct ProjectWatcherRules<'a> {
    root: &'a std::path::Path,
    matcher: &'a crate::watcher_filter::SharedGitignore,
}

impl WatcherRules for ProjectWatcherRules<'_> {
    fn ignores(&self, path: &std::path::Path, is_dir: bool) -> bool {
        crate::watcher_filter::watcher_path_is_ignored_by_matcher_with_kind(
            self.matcher,
            path,
            self.root,
            is_dir,
        )
    }

    fn invalidates(&self, kind: &notify::EventKind) -> bool {
        crate::watcher_filter::watcher_event_invalidates(kind)
    }
}

#[derive(Debug)]
struct JournalSink(Arc<Journal>);

impl WatcherChangeSink for JournalSink {
    fn event_for_root(
        &self,
        event: &notify::Event,
        root: &std::path::Path,
        matcher: &crate::watcher_filter::SharedGitignore,
    ) {
        self.0
            .event_for_root(event, &ProjectWatcherRules { root, matcher });
    }

    fn gap(&self) {
        self.0.gap();
    }
}

/// Retains field-style access to Bash change tracking on a context's counters.
#[doc(hidden)]
pub struct WatcherCountersHandle {
    pub bash_changes: BashChanges,
}

impl WatcherCountersHandle {
    pub(crate) fn new(counters: Arc<WatcherCounters>) -> Self {
        Self {
            bash_changes: BashChanges(counters),
        }
    }
}

impl Deref for WatcherCountersHandle {
    type Target = WatcherCounters;

    fn deref(&self) -> &Self::Target {
        &self.bash_changes.0
    }
}

/// Typed access to the journal installed in the root's single watcher slot.
#[doc(hidden)]
pub struct BashChanges(Arc<WatcherCounters>);

impl BashChanges {
    fn journal(sink: &Arc<dyn WatcherChangeSink>) -> Arc<Journal> {
        let sink: Arc<dyn Any + Send + Sync> = sink.clone();
        sink.downcast::<JournalSink>()
            .unwrap_or_else(|_| {
                panic!("WatcherCounters::bash_changes must hold a Bash change journal")
            })
            .0
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn get(&self) -> Option<Arc<Journal>> {
        self.0.bash_changes().get().map(Self::journal)
    }

    #[doc(hidden)]
    pub fn get_or_init(&self, init: impl FnOnce() -> Arc<Journal>) -> Arc<Journal> {
        Self::journal(
            self.0
                .bash_changes()
                .get_or_init(|| Arc::new(JournalSink(init()))),
        )
    }
}

impl super::AppContext {
    /// Record applicability and possible TypeScript project membership changes
    /// at intake, before later drain slices forward watched-file notifications.
    pub(crate) fn lsp_note_watcher_batch(&self, paths: &[PathBuf], content_only: bool) {
        let config = self.config();
        let Some(root) = &config.project_root else {
            return;
        };
        if !content_only {
            // Some backends report creation as an ambiguous modification. The
            // filter only labels a batch content-only when every path is proven
            // to be a data edit. Do not invent a wire event for ambiguous paths.
            let members = paths
                .iter()
                .filter(|path| LspManager::is_typescript_project_member(path))
                .cloned()
                .collect::<Vec<_>>();
            if !members.is_empty() {
                send_or_queue_lsp_change(
                    &self.lsp_manager,
                    &self.lsp_pending_change_slot,
                    Arc::clone(&config),
                    |lsp| {
                        lsp.invalidate_typescript_project_membership(
                            members.iter().map(PathBuf::as_path),
                        )
                    },
                    |pending| pending.queue_typescript_project_membership(&members),
                );
            }
        }
        if crate::lsp::manager::invalidate_applicability_batch(root, paths, content_only, &config) {
            self.refresh_applicability_after_change(config);
        }
    }

    pub fn watcher_counters(&self) -> WatcherCountersHandle {
        WatcherCountersHandle::new(self.index_watcher_counters())
    }

    pub(crate) fn index_watcher_counters(&self) -> Arc<WatcherCounters> {
        Arc::clone(
            &self
                .watcher_counters
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}
