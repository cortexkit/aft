//! When the root's watcher reports every change of the index store's files.

use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::context::AppContext;
use crate::data_layer::host::WatcherCoverage;

impl AppContext {
    /// Unlike `watcher_coverage`, this only checks if an expected watcher is
    /// running. A live watcher can temporarily lose coverage during recovery.
    #[doc(hidden)]
    pub fn watcher_unavailable_for_query(&self) -> bool {
        if self.config().project_root.is_none()
            || self.root_too_broad()
            || self.subc_unbound_quiesced()
            || crate::watcher_filter::file_watcher_disabled_for_test()
        {
            return false;
        }
        let _runtime = self.watcher_runtime_lock.lock();
        let not_running = self.watcher_thread.lock().as_ref().is_none_or(|runtime| {
            runtime.is_finished() || runtime.attachment_timed_out(Instant::now())
        });
        not_running || self.watcher_rx.lock().is_none()
    }

    /// How the watcher covers the root now, or `None` when a change can go
    /// unreported: file watching is off or has not started yet, events were
    /// lost and the disk has not been compared since, or no route holds the
    /// root. Also `None` in a standalone AFT, whose binds are rare enough to
    /// compare every file.
    pub(crate) fn watcher_coverage(&self) -> Option<WatcherCoverage> {
        self.data_executor()?;
        let _runtime = self.watcher_runtime_lock.lock();
        if self.subc_unbound_quiesced() || self.watcher_gap_pending() {
            return None;
        }
        let watcher = {
            let thread = self.watcher_thread.lock();
            let runtime = thread.as_ref().filter(|runtime| {
                !runtime.is_finished()
                    && runtime.watch_repair_slot().pending_native_loss().is_none()
            })?;
            runtime.attached_flag()?.clone()
        };
        self.watcher_rx.lock().as_ref()?;
        let counters = self.index_watcher_counters();
        let rules = self.gitignore_generation.load(Ordering::SeqCst);
        if counters.watched_rules() != rules {
            // The backend still watches the folders the last rules left in.
            return None;
        }
        Some(WatcherCoverage {
            watcher,
            breaks: counters.reporting_breaks()?,
            rules,
            configured: self.configure_generation(),
        })
    }
}
