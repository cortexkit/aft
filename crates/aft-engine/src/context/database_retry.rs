use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use super::{database_path_key, lock_database_slot, App, AppContext};
use crate::database_open::DatabaseOpenSlot;
use crate::db::{OpenError, OpenMode, TrackedConnection};

type SharedConnection = Arc<Mutex<TrackedConnection>>;
pub(super) type AppDbSlot = Option<(PathBuf, SharedConnection)>;

impl App {
    /// Return the process-shared database handle, opening it only when the
    /// requested path is not already resident. The connection mutex serializes
    /// transactions from all roots; callers never hold the App lock while using
    /// the returned connection.
    pub fn open_db(&self, path: &Path) -> Result<SharedConnection, OpenError> {
        self.open_db_with_mode(path, OpenMode::Deferred)
    }

    pub fn open_db_with_mode(
        &self,
        path: &Path,
        mode: OpenMode,
    ) -> Result<SharedConnection, OpenError> {
        self.open_db_with_epoch_check(path, mode, None)
            .map(|connection| connection.expect("opening without an epoch cannot be superseded"))
    }

    fn open_db_with_epoch_check(
        &self,
        path: &Path,
        mode: OpenMode,
        expected_epoch: Option<(&parking_lot::Mutex<DatabaseOpenSlot>, u64)>,
    ) -> Result<Option<SharedConnection>, OpenError> {
        let key = database_path_key(path);
        let mut slot = lock_database_slot(&self.db, mode)?;
        if let Some((existing_path, conn)) = slot.as_ref() {
            if existing_path == &key {
                return Ok(Some(Arc::clone(conn)));
            }
        }

        let created = !path.exists();
        let conn = Arc::new(Mutex::new(crate::db::open_with_mode(path, mode)?));
        crate::db::deferred_checkpoint::register_shared(&conn);
        // Take the App slot before the configure-epoch mutex. The epoch mutex
        // orders the swap against a newer configure, but never covers SQLite
        // opening or closing a handle. Configure's reattach checks the App slot
        // with try_lock because it already holds the epoch mutex.
        let epoch = expected_epoch.map(|(slot, expected)| (slot.lock(), expected));
        if epoch
            .as_ref()
            .is_some_and(|(slot, expected)| slot.epoch != *expected)
        {
            return Ok(None);
        }
        let previous = slot.replace((key, Arc::clone(&conn)));
        drop(epoch);
        drop(previous);
        aft_base::scope_watch_events::context_changed();
        drop(slot);
        if created {
            // The startup catalog cannot declare a database that does not
            // exist yet, so on a fresh machine it would stay undeclared until
            // the next restart. Describe the storage root again now that it
            // has one.
            if let Some(storage_root) = path.parent() {
                #[cfg(test)]
                super::DB_CATALOG_REFRESHES_FOR_TEST.with(|count| count.set(count.get() + 1));
                crate::engram_catalog::refresh_catalog(storage_root);
            }
        }
        Ok(Some(conn))
    }
}

impl AppContext {
    /// Install a newly opened handle only if the configure epoch still owns
    /// publication. Otherwise discard the candidate and return `Ok(None)`.
    #[doc(hidden)]
    pub fn open_db_for_configure_epoch(
        &self,
        path: &Path,
        mode: OpenMode,
        epoch: u64,
    ) -> Result<Option<SharedConnection>, OpenError> {
        self.app
            .open_db_with_epoch_check(path, mode, Some((&self.database_open, epoch)))
    }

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
