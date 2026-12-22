//! When the root's watcher reports every change of the index store's files.

use std::sync::atomic::Ordering;

use crate::context::AppContext;
use crate::data_layer::host::WatcherCoverage;

impl AppContext {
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
