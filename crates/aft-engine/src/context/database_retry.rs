use std::panic::Location;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{database_connection_busy, database_path_key, lock_database_slot, App, AppContext};
use crate::database_open::{DatabaseFloorPhases, DatabaseOpenSlot};
use crate::db::damage::{self, Damage};
use crate::db::{DbMutex, OpenError, OpenMode};
use crate::protocol::Response;
use serde_json::json;

type SharedConnection = Arc<DbMutex>;
pub(super) type AppDbSlot = Option<(PathBuf, SharedConnection)>;

#[derive(Default)]
pub(super) struct DatabaseRuntimeFailure {
    pub(super) error: Option<String>,
    pub(super) retry_at: Option<Instant>,
    pub(super) backoff: Duration,
    newer_schema: Option<(u64, u32)>,
}

impl DatabaseRuntimeFailure {
    fn record(&mut self, error: String, busy: bool, newer_schema: Option<(u64, u32)>) {
        self.error = Some(error);
        self.newer_schema = newer_schema;
        if !busy {
            self.backoff = if self.backoff.is_zero() {
                Duration::from_secs(2)
            } else {
                (self.backoff * 2).min(Duration::from_secs(60))
            };
            // Measure from completion: even a slow failed open gets a full
            // pause before another call can attempt it.
            self.retry_at = Some(Instant::now() + self.backoff);
        }
    }
}

struct OpenSlotHold<'a> {
    path: &'a Path,
    site: &'static Location<'static>,
    started: Instant,
    sqlite_open: Duration,
}

impl Drop for OpenSlotHold<'_> {
    fn drop(&mut self) {
        let held = self.started.elapsed();
        if held > crate::db::connection_mutex::LONG_HOLD {
            crate::slog_warn!(
                "long database App-slot hold: site={} path={} held_ms={} sqlite_open_ms={}",
                self.site,
                self.path.display(),
                held.as_millis(),
                self.sqlite_open.as_millis(),
            );
        }
    }
}

impl App {
    pub fn db(&self) -> Option<SharedConnection> {
        self.db.lock().as_ref().map(|(_, conn)| Arc::clone(conn))
    }

    /// [`Self::db`] without waiting for the handle slot: the outer `None`
    /// means another thread holds it right now. The subc frame loop's
    /// maintenance sweep uses this and skips its database chores for the tick.
    pub fn try_db(&self) -> Option<Option<SharedConnection>> {
        self.db
            .try_lock()
            .map(|slot| slot.as_ref().map(|(_, conn)| Arc::clone(conn)))
    }

    /// The resident handle only when it was opened for `path`. Callers that must
    /// not open a second connection to a file this process already holds use
    /// this to tell "holding it" from "holding some other database".
    pub fn db_for_path(&self, path: &Path) -> Option<SharedConnection> {
        let key = database_path_key(path);
        self.db
            .lock()
            .as_ref()
            .filter(|(existing_path, _)| existing_path == &key)
            .map(|(_, conn)| Arc::clone(conn))
    }

    /// Damage found so far in the database this process last asked for. It
    /// waits for no open and reads no database.
    pub fn database_damage(&self) -> Option<Arc<Damage>> {
        damage::known(self.db_path.lock().as_deref()?)
    }

    /// [`Self::database_damage`] that keeps the database from being opened.
    pub fn database_unusable(&self) -> Option<Arc<Damage>> {
        self.database_damage().filter(|damage| !damage.opened)
    }

    pub fn database_schema_version(
        &self,
        path: &Path,
        mode: OpenMode,
    ) -> Result<(Option<u32>, bool), OpenError> {
        self.database_schema_version_timed(path, mode, &mut DatabaseFloorPhases::default())
    }

    /// Peek through the resident handle if this process already owns the file.
    /// Opening and closing another descriptor can release SQLite's process-wide
    /// locks. Hold the App slot through a cold peek so a different thread cannot
    /// install a writable handle before the read-only descriptor closes.
    #[doc(hidden)]
    pub fn database_schema_version_timed(
        &self,
        path: &Path,
        mode: OpenMode,
        phases: &mut DatabaseFloorPhases,
    ) -> Result<(Option<u32>, bool), OpenError> {
        let key = database_path_key(path);
        let started = Instant::now();
        let slot = lock_database_slot(&self.db, mode);
        phases.app_slot = started.elapsed();
        let slot = slot?;
        if let Some((existing_path, shared)) = slot.as_ref() {
            if existing_path == &key {
                let shared = Arc::clone(shared);
                drop(slot);
                let started = Instant::now();
                let conn = if mode == OpenMode::SingleAttempt {
                    shared.try_lock().map_err(|_| database_connection_busy())
                } else {
                    Ok(shared
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner))
                };
                phases.connection_mutex = started.elapsed();
                let mut conn = conn?;
                let started = Instant::now();
                let version = crate::db::schema_version_without_wait(&mut conn);
                phases.schema_peek = started.elapsed();
                return version
                    .map(|version| (Some(version), true))
                    .map_err(Into::into);
            }
        }
        let started = Instant::now();
        let version = crate::db::peek_schema_version(path);
        phases.schema_peek = started.elapsed();
        Ok((version, false))
    }

    /// Return the process-shared database handle, opening it only when the
    /// requested path is not already resident. The connection mutex serializes
    /// transactions from all roots; callers never hold the App lock while using
    /// the returned connection.
    #[track_caller]
    pub fn open_db(&self, path: &Path) -> Result<SharedConnection, OpenError> {
        self.open_db_with_mode(path, OpenMode::Deferred)
    }

    #[track_caller]
    pub fn open_db_with_mode(
        &self,
        path: &Path,
        mode: OpenMode,
    ) -> Result<SharedConnection, OpenError> {
        self.open_db_with_epoch_check(path, mode, None)
            .map(|connection| connection.expect("opening without an epoch cannot be superseded"))
    }

    #[track_caller]
    fn open_db_with_epoch_check(
        &self,
        path: &Path,
        mode: OpenMode,
        expected_epoch: Option<(&parking_lot::Mutex<DatabaseOpenSlot>, u64)>,
    ) -> Result<Option<SharedConnection>, OpenError> {
        *self.db_path.lock() = Some(path.to_path_buf());
        if let Some(damage) = damage::unusable(path) {
            return Err(OpenError::Damaged(damage));
        }
        let key = database_path_key(path);
        // Declare the timing guard first so failures release the App slot
        // before logging, just as on success.
        let mut hold;
        let mut slot = lock_database_slot(&self.db, mode)?;
        if let Some((existing_path, conn)) = slot.as_ref() {
            if existing_path == &key {
                return Ok(Some(Arc::clone(conn)));
            }
        }

        hold = OpenSlotHold {
            path,
            site: Location::caller(),
            started: Instant::now(),
            sqlite_open: Duration::ZERO,
        };
        let created = !path.exists();
        let started = Instant::now();
        let opened = crate::db::open_with_mode(path, mode);
        hold.sqlite_open = started.elapsed();
        let opened = opened?;
        crate::db::store_journal::repair_on_open(
            &opened,
            path,
            aft_shell::bash_background::find_journal_tasks,
        )
        .map_err(|error| OpenError::after_open(&opened, path, error))?;
        let conn = Arc::new(DbMutex::new(opened));
        crate::db::call_ledger::recover_pool_once(&conn)
            .map_err(|error| OpenError::before_publishing(&conn, path, error))?;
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
        drop(hold);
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
    pub fn database_runtime_failed(&self) -> bool {
        matches!(
            self.database_runtime_state.load(Ordering::Acquire),
            3 | 4 | 5
        ) || self.app.database_unusable().is_some()
    }

    pub fn database_runtime_unavailable_reason(&self) -> Option<String> {
        if self.app.database_unusable().is_some() {
            return Some(damage::REFUSAL.into());
        }
        match self.database_runtime_state.load(Ordering::Acquire) {
            1 => Some("project persistence is still initializing".into()),
            3 | 4 | 5 => Some(
                self.database_runtime_failure
                    .lock()
                    .error
                    .clone()
                    .unwrap_or_else(|| "project persistence could not be opened".into()),
            ),
            _ => None,
        }
    }

    /// The answer to a call that needs the database once its file is known to
    /// be unusable. Nothing changes that before the next start, so it isn't
    /// worth a retry.
    fn unusable_database_refusal(&self, request_id: &str) -> Option<Response> {
        let damage = self.app.database_unusable()?;
        Some(Response::error_with_data(
            request_id,
            "database_unavailable",
            damage::REFUSAL,
            json!({ "retryable": false, "database": damage.path.display().to_string() }),
        ))
    }

    /// A call that failed because it met a damaged part of the open database
    /// says so, not what the failed step made of it.
    pub fn explain_damage(response: Response) -> Response {
        let met = !response.success
            && response.data["message"]
                .as_str()
                .is_some_and(damage::told_in);
        if !met {
            return response;
        }
        Response::error_with_data(
            response.id,
            "database_unavailable",
            damage::PART_REFUSAL,
            json!({ "retryable": false }),
        )
    }

    pub fn finish_database_runtime_error(&self, error: String, busy: bool) {
        self.record_database_runtime_error(error, busy, None);
    }

    pub fn finish_database_runtime_schema_refusal(
        &self,
        error: String,
        found: u64,
        supported: u32,
    ) {
        self.record_database_runtime_error(error, false, Some((found, supported)));
    }

    fn record_database_runtime_error(
        &self,
        error: String,
        busy: bool,
        newer_schema: Option<(u64, u32)>,
    ) {
        let mut failure = self.database_runtime_failure.lock();
        failure.record(error, busy, newer_schema);
        self.database_runtime_state
            .store(if busy { 4 } else { 3 }, Ordering::Release);
        drop(failure);
        self.database_runtime_changed.notify_waiters();
    }

    /// Persistence-dependent commands must not silently use a JSON fallback.
    /// Read-only commands and unconfigured library contexts remain available.
    pub fn database_runtime_refusal(&self, request_id: &str, command: &str) -> Option<Response> {
        if !crate::persistence_gate::requires_database(command) {
            return None;
        }
        // Some library callers enter this gate without transport admission.
        // They get the same bounded reopen as standalone and daemon calls,
        // never the bind's longer deferred initialization retry loop.
        self.retry_database_runtime_inline(command);
        if let Some(refusal) = self.unusable_database_refusal(request_id) {
            return Some(refusal);
        }
        let message = match self.database_runtime_state.load(Ordering::Acquire) {
            1 => return Some(Self::database_initializing_refusal(request_id)),
            4 | 5 => {
                // Report exhaustion once before permitting another bounded attempt.
                // Otherwise the waiter that exhausted the budget would reopen again.
                let _ = self.database_runtime_state.compare_exchange(
                    4,
                    5,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                format!(
                    "Project persistence is busy after bounded initialization retries: {}. Retry the tool shortly; no rebind is needed. No tool operation was performed.",
                    self.database_runtime_failure.lock().error.as_deref().unwrap_or("database busy")
                )
            }
            3 => {
                let state = self.database_runtime_failure.lock();
                if let Some((db_version, supported)) = state.newer_schema {
                    let advice = if self.is_daemon_mode() {
                        "Update CortexKit: run ck upgrade in a terminal."
                    } else {
                        "Update the plugin: run npx @cortexkit/aft@latest doctor --fix in a terminal, then restart the coding app."
                    };
                    return Some(Response::error_with_data(
                        request_id,
                        "database_unavailable",
                        format!("A newer AFT has updated the data that this one shares with it, so this AFT can't edit files or run commands. Reading and searching still work. {advice}"),
                        json!({ "retryable": false, "db_version": db_version, "supported": supported }),
                    ));
                }
                let remaining = state.retry_at.map_or(Duration::ZERO, |at| {
                    at.saturating_duration_since(Instant::now())
                });
                format!(
                    "Project persistence could not be opened: {}. Read-only tools still work. AFT retries on the next persistence-requiring call after {} seconds; no rebind is needed. No tool operation was performed.",
                    state.error.as_deref().unwrap_or("unknown database error"),
                    remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0),
                )
            }
            _ => return None,
        };
        Some(Response::error_with_data(
            request_id,
            "database_unavailable",
            message,
            json!({ "retryable": true }),
        ))
    }

    /// Install a newly opened handle only if the configure epoch still owns
    /// publication. Otherwise discard the candidate and return `Ok(None)`.
    #[doc(hidden)]
    #[track_caller]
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
    pub(crate) fn try_database_handle(&self) -> Option<Option<Arc<crate::db::DbMutex>>> {
        let slot = self.app.db.try_lock()?;
        Some(slot.as_ref().map(|(_, db)| Arc::clone(db)))
    }

    /// Skip optional maintenance rather than queue on an in-progress stdin
    /// reopen. Daemon and library callers keep the blocking handle lookup.
    pub fn database_for_background_observation(&self) -> Option<Arc<crate::db::DbMutex>> {
        if self.transport_defers_database_retry.load(Ordering::Acquire) {
            self.try_database_handle().flatten()
        } else {
            self.db()
        }
    }

    pub fn claim_database_runtime_retry(&self, command: &str) -> bool {
        if !crate::persistence_gate::requires_database(command)
            || self.app.database_unusable().is_some()
        {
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn late_database_open_recovers_the_task_of_a_lost_keyed_call() {
        use crate::db::call_ledger as ledger;
        use aft_shell::bash_background::{persistence, TaskCallKey};

        ledger::with_provider_for_test(|| {
            let storage = tempfile::tempdir().unwrap();
            let path = storage.path().join("aft.db");
            let backup = storage.path().join("prior.db");
            let key = ledger::Key {
                carrier: "direct".into(),
                call_key: "key".into(),
            };
            drop(crate::db::open(&path).unwrap());
            std::fs::copy(&path, &backup).unwrap();

            let db = crate::db::open(&path).unwrap();
            assert!(matches!(
                ledger::admit(&db, &key, "args", None, ledger::State::DispatchStarted).unwrap(),
                ledger::Admission::New
            ));
            drop(db);
            let id = "bash-ab12000000000000";
            let layout =
                persistence::create_task_layout(&storage.path().join("pi"), "session", id).unwrap();
            let mut task = persistence::PersistedTask::starting(
                id.into(),
                "session".into(),
                "test command".into(),
                storage.path().to_owned(),
                None,
                None,
                false,
                false,
            );
            task.harness = Some("pi".into());
            task.call_key = Some(TaskCallKey {
                requester: key.carrier.clone(),
                key: key.call_key.clone(),
                minted: false,
            });
            persistence::write_task_at(&layout, &task).unwrap();
            std::fs::copy(&backup, &path).unwrap();

            let app = App::default_shared();
            let pool = app
                .open_db_with_mode(&path, OpenMode::SingleAttempt)
                .unwrap();
            let conn = pool.lock().unwrap();
            let row = ledger::get(&conn, &key).unwrap().unwrap();
            assert_eq!(row.state, ledger::State::DispatchStarted);
            assert_eq!(row.task_id.as_deref(), Some(id));
            let recovered: bool = conn
                .query_row("SELECT recovered FROM call_ledger", [], |row| row.get(0))
                .unwrap();
            assert!(recovered);
            let saved = crate::db::bash_tasks::get_bash_task(&conn, "pi", "session", id)
                .unwrap()
                .unwrap();
            assert_eq!(saved.command, "test command");
        });
    }

    /// The recovery of lost calls runs on a connection that isn't published
    /// yet. If it meets damage, no part of the database is usable: AFT must not
    /// call it partly damaged, open it again and again, or write to it.
    #[test]
    fn damage_met_by_the_start_up_recovery_closes_the_database_until_the_next_start() {
        use crate::db::call_ledger as ledger;

        ledger::with_provider_for_test(|| {
            let storage = tempfile::tempdir().unwrap();
            let path = storage.path().join("aft.db");
            let key = ledger::Key {
                carrier: "direct".into(),
                call_key: "key".into(),
            };
            let db = crate::db::open(&path).unwrap();
            ledger::admit(&db, &key, "args", None, ledger::State::DispatchStarted).unwrap();
            drop(db);
            damage::overwrite_root_page_for_test(&path, "call_ledger");
            drop(crate::db::open(&path).expect("opening alone doesn't read this page"));
            let before = std::fs::read(&path).unwrap();

            let app = App::default_shared();
            for _ in 0..2 {
                let Err(OpenError::Damaged(found)) = app.open_db(&path) else {
                    panic!("the damaged journal must stop the opening");
                };
                assert!(!found.opened, "{found:?}");
            }
            assert!(damage::unusable(&path).is_some());
            assert_eq!(std::fs::read(&path).unwrap(), before);
        });
    }

    #[test]
    fn schema_peek_timings_distinguish_the_app_slot_and_connection_mutex() {
        let storage = tempfile::tempdir().unwrap();
        let path = storage.path().join("aft.db");
        let app = App::default_shared();
        let resident = app.open_db(&path).unwrap();

        let held = app.db.lock();
        let mut phases = DatabaseFloorPhases::default();
        assert!(app
            .database_schema_version_timed(&path, OpenMode::SingleAttempt, &mut phases)
            .unwrap_err()
            .is_busy());
        drop(held);
        assert!(phases.app_slot >= crate::db::TOOL_RETRY_BUSY_WAIT);
        assert_eq!(phases.connection_mutex, Duration::ZERO);
        assert_eq!(phases.schema_peek, Duration::ZERO);
        eprintln!(
            "busy app slot: {}ms before a schema peek",
            phases.app_slot.as_millis()
        );

        let held = resident.lock().unwrap();
        let mut phases = DatabaseFloorPhases::default();
        assert!(app
            .database_schema_version_timed(&path, OpenMode::SingleAttempt, &mut phases)
            .unwrap_err()
            .is_busy());
        drop(held);
        assert!(phases.connection_mutex > Duration::ZERO);
        assert_eq!(phases.schema_peek, Duration::ZERO);
    }
}
