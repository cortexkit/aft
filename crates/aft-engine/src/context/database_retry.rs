use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::AppContext;

impl AppContext {
    /// Outer `None` means a busy slot; `Some(None)` means no handle is installed.
    pub(crate) fn try_database_handle(
        &self,
    ) -> Option<Option<Arc<Mutex<crate::db::TrackedConnection>>>> {
        let slot = self.app.db.try_lock()?;
        Some(slot.as_ref().map(|(_, db)| Arc::clone(db)))
    }

    /// Skip optional maintenance rather than queue on an in-progress stdin
    /// reopen. Daemon and library callers keep the blocking handle lookup.
    pub fn database_for_background_observation(
        &self,
    ) -> Option<Arc<Mutex<crate::db::TrackedConnection>>> {
        if self.transport_defers_database_retry.load(Ordering::Acquire) {
            self.try_database_handle().flatten()
        } else {
            self.db()
        }
    }

    pub fn claim_database_runtime_retry(&self, command: &str) -> bool {
        if !crate::persistence_gate::requires_database(command) {
            return false;
        }
        let state = self.database_runtime_state.load(Ordering::Acquire);
        // Only the registered database-open callback can finish an initializing retry.
        if !matches!(state, 3 | 5) || crate::runtime_drain::configure::database_runtime().is_none()
        {
            return false;
        }
        if state == 3 {
            // Concurrent calls must neither queue on a retry nor start their
            // own open. Only the claimant changes failed to initializing.
            let Some(failure) = self.database_runtime_failure.try_lock() else {
                return false;
            };
            if failure.retry_at.is_none_or(|at| Instant::now() < at) {
                return false;
            }
            return self
                .database_runtime_state
                .compare_exchange(3, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok();
        }
        self.database_runtime_state
            .compare_exchange(5, 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Standalone stdin parks the claimant itself; nested handlers must only
    /// report readiness, even if a retry becomes due after transport admission.
    pub fn defer_database_retry_at_transport(&self) {
        self.transport_defers_database_retry
            .store(true, Ordering::Release);
    }

    pub fn retry_database_runtime_inline(&self, command: &str) {
        if !self.transport_defers_database_retry.load(Ordering::Acquire)
            && self.claim_database_runtime_retry(command)
        {
            self.retry_database_runtime();
        }
    }

    pub fn retry_database_runtime(&self) {
        self.retry_database_runtime_for_epoch(
            self.database_open_epoch(),
            self.canonical_cache_root_opt(),
        );
    }

    /// A transport worker uses the root and config snapshot from admission.
    /// If configure opens a different database meanwhile, only it can publish.
    pub fn retry_database_runtime_for_epoch(&self, epoch: u64, root: Option<PathBuf>) {
        if self.database_open_epoch() != epoch {
            return;
        }
        let Some(root) = root else {
            let error = "Cannot retry project persistence: configured database root is missing";
            log::warn!("{error}");
            self.publish_database_open(epoch, |_| {
                self.finish_database_runtime_error(error.into(), false)
            });
            return;
        };
        let Some(database_runtime) = crate::runtime_drain::configure::database_runtime() else {
            return;
        };
        let storage = crate::storage_path::storage_dir(self.config().storage_dir.as_deref());
        if let Err(error) = crate::reader_floor::refresh_refused(&storage) {
            self.publish_database_open(epoch, |_| {
                self.finish_database_runtime_error(error.to_string(), false)
            });
            return;
        }
        database_runtime(
            self,
            &root,
            &storage,
            crate::db::OpenMode::SingleAttempt,
            epoch,
        );
    }
}
