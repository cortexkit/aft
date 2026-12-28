//! Scheduled persisted sweeps, finished task deletion, and task scratch cleanup.

use super::super::{gc_cursor::Listing, gc_memo::ValidationSlice};
use super::*;
use aft_base::clock_pass::{begin_age_pass, Pass};

#[cfg(test)]
thread_local! {
    static GC_FAIL_PERSIST_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// A finished persisted-task sweep covers later requests for the same storage
/// root for this long. A daemon restart replays every project root within a
/// few minutes; one sweep is enough for all of them, and the next sweep comes
/// with the next idle registry's first replay after the window.
const PERSISTED_GC_COALESCE_WINDOW: Duration = Duration::from_secs(30);

/// One storage root's persisted-task sweep state, shared by every registry in
/// the process (see `BgTaskRegistry::request_persisted_gc`).
#[derive(Default)]
pub(super) struct PersistedGcSlot {
    pub(super) running: bool,
    /// Registries whose request arrived while the sweep ran; each records the
    /// sweep's thread name when it finishes.
    covered_waiters: Vec<BgTaskRegistry>,
    /// When the last sweep finished, and the thread it ran on.
    pub(super) last_finished: Option<(Instant, String)>,
}

/// Keyed by canonical storage root and aft.db harness: the sweep deletes and
/// probes rows under its registry's harness.
type PersistedGcSlots = HashMap<PathBuf, PersistedGcSlot>;

pub(super) fn persisted_gc_slots() -> &'static Mutex<PersistedGcSlots> {
    static SLOTS: std::sync::OnceLock<Mutex<PersistedGcSlots>> = std::sync::OnceLock::new();
    SLOTS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Quarantine history uses the same resumable iterator budget as task history.
fn gc_quarantine(registry: &BgTaskRegistry, storage_dir: &Path, now: SystemTime) -> Option<String> {
    let root = storage_dir.join("bash-tasks-quarantine");
    let key = canonicalized_path(&root);
    let walk = gc_batches(&root, key, false, |_| Listing::Read(None));
    let mut first_error = walk.error.map(|error| format!(
            "incomplete background task quarantine walk {} ({} unreadable sessions, {} directory read errors): {error}",
            root.display(),
            walk.unreadable_sessions,
            walk.directory_read_errors,
        ));
    for batch in walk.batches {
        let session_dir = batch.session;
        let related_task_sessions =
            task_session_directories_for_quarantine(storage_dir, &session_dir);
        let result =
            registry.with_session_directory_use_fence(&session_dir, &related_task_sessions, || {
                for name in batch.names {
                    let Some(set_aside) = super::super::persistence::set_aside_time(&name) else {
                        // The name of an earlier AFT says nothing about the
                        // time, so its time starts to run now.
                        let renamed = name.to_str().map(|name| {
                            super::super::persistence::set_aside_name(name, now).and_then(|dated| {
                                fs::rename(session_dir.join(name), session_dir.join(dated))
                            })
                        });
                        if let Some(Err(error)) = renamed {
                            first_error.get_or_insert_with(|| {
                                format!(
                                    "failed to date background task quarantine entry {}: {error}",
                                    session_dir.join(&name).display()
                                )
                            });
                        }
                        continue;
                    };
                    let old_enough = now
                        .duration_since(set_aside)
                        .is_ok_and(|age| age >= QUARANTINE_GC_GRACE);
                    if !old_enough {
                        continue;
                    }
                    let path = session_dir.join(name);
                    let result = if path.is_dir() {
                        fs::remove_dir_all(&path)
                    } else {
                        fs::remove_file(&path)
                    };
                    if let Err(error) = result {
                        first_error.get_or_insert_with(|| {
                            format!(
                                "failed to delete old background task quarantine entry {}: {error}",
                                path.display()
                            )
                        });
                    }
                }
                super::super::persistence::remove_empty_session_directory_locked(&session_dir)
            });
        match result {
            Ok(Some(_)) => {}
            Ok(None) => log::debug!(
                "kept background task quarantine session {} while a replay or live task owns it",
                session_dir.display()
            ),
            Err(error) => {
                first_error.get_or_insert_with(|| {
                    format!(
                        "failed to sweep background task quarantine session {}: {error}",
                        session_dir.display()
                    )
                });
            }
        }
    }
    first_error
}

fn task_session_directories_for_quarantine(
    storage_dir: &Path,
    quarantine_session: &Path,
) -> Vec<PathBuf> {
    let Some(session_hash) = quarantine_session.file_name() else {
        return Vec::new();
    };
    let mut task_roots = vec![storage_dir.join("bash-tasks")];
    if storage_dir
        .file_name()
        .is_some_and(|name| name == "opencode" || name == "pi")
    {
        if let Some(storage_root) = storage_dir.parent() {
            task_roots.push(storage_root.join("bash-tasks"));
        }
    } else {
        task_roots
            .extend(["opencode", "pi"].map(|harness| storage_dir.join(harness).join("bash-tasks")));
    }
    task_roots
        .into_iter()
        .map(|task_root| task_root.join(session_hash))
        .collect()
}

/// One pass's share of a resumable walk over a GC root.
#[derive(Default)]
struct GcWalk {
    batches: Vec<super::super::gc_cursor::Batch>,
    /// The walk reached the end of the root in this pass (or the root does
    /// not exist); the next pass starts a new lap from the beginning.
    finished: bool,
    /// The root does not exist.
    missing: bool,
    /// The root exists but could not be read, so this pass saw nothing.
    error: Option<String>,
    unreadable_sessions: usize,
    unreadable_session_paths: Vec<PathBuf>,
    directory_read_errors: usize,
    root_directory_read_error: bool,
}

/// The next budgeted slice of the walk over `root`, resuming where the
/// previous pass over the same canonical root (`key`) stopped unless restarting.
fn gc_batches(
    root: &Path,
    key: PathBuf,
    restart: bool,
    inspect_listing: impl FnMut(&Path) -> Listing,
) -> GcWalk {
    static CURSORS: std::sync::OnceLock<Mutex<HashMap<PathBuf, super::super::gc_cursor::Cursor>>> =
        std::sync::OnceLock::new();
    let mut cursors = CURSORS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if restart {
        cursors.remove(&key);
    }
    if !cursors.contains_key(&key) {
        match super::super::gc_cursor::Cursor::new(root) {
            Ok(cursor) => {
                cursors.insert(key.clone(), cursor);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return GcWalk {
                    batches: Vec::new(),
                    finished: true,
                    missing: true,
                    error: None,
                    unreadable_sessions: 0,
                    unreadable_session_paths: Vec::new(),
                    directory_read_errors: 0,
                    root_directory_read_error: false,
                }
            }
            Err(error) => {
                crate::slog_warn!(
                    "failed to read background GC root {}: {error}",
                    root.display()
                );
                return GcWalk {
                    batches: Vec::new(),
                    finished: false,
                    missing: false,
                    error: Some(format!("failed to read {}: {error}", root.display())),
                    unreadable_sessions: 0,
                    unreadable_session_paths: Vec::new(),
                    directory_read_errors: 0,
                    root_directory_read_error: false,
                };
            }
        }
    }
    let cursor = cursors.get_mut(&key).expect("GC cursor inserted");
    let result = cursor.next_batch(inspect_listing);
    let finished = cursor.finished;
    if finished {
        cursors.remove(&key);
    }
    GcWalk {
        batches: result.batches,
        finished,
        missing: false,
        error: result.first_error,
        unreadable_sessions: result.unreadable_sessions,
        unreadable_session_paths: result.unreadable_session_paths,
        directory_read_errors: result.directory_read_errors,
        root_directory_read_error: result.root_directory_read_error,
    }
}

fn is_harness_store(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(super::super::persistence::is_harness_store_name)
}

/// One bounded, resumable namespace discovery per storage base per minute,
/// independent of how many project registries ask for housekeeping.
fn gc_harness_stores(base: &Path) -> Vec<PathBuf> {
    struct Scan {
        entries: Option<fs::ReadDir>,
        last: Option<Instant>,
    }
    static SCANS: std::sync::OnceLock<Mutex<HashMap<PathBuf, Scan>>> = std::sync::OnceLock::new();
    let mut scans = SCANS
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let scan = scans.entry(base.to_path_buf()).or_insert(Scan {
        entries: None,
        last: None,
    });
    if scan
        .last
        .is_some_and(|last| last.elapsed() < Duration::from_secs(30))
    {
        return Vec::new();
    }
    scan.last = Some(Instant::now());
    let wall = SystemTime::now();
    let mut failure = None;
    if scan.entries.is_none() {
        scan.entries = match fs::read_dir(base) {
            Ok(entries) => Some(entries),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
            Err(error) => {
                Pass::CommandStores
                    .failed(format_args!("could not read {}: {error}", base.display()));
                return Vec::new();
            }
        };
    }
    let Some(entries) = &mut scan.entries else {
        return Vec::new();
    };
    let mut roots = Vec::new();
    for _ in 0..super::super::gc_cursor::GC_ENTRY_BUDGET {
        let Some(entry) = entries.next() else {
            scan.entries = None;
            break;
        };
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                failure.get_or_insert(error);
                continue;
            }
        };
        if is_harness_store(&entry.path()) && entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            roots.push(entry.path());
        }
    }
    if let Some(error) = failure {
        Pass::CommandStores.failed(format_args!("could not read {}: {error}", base.display()));
    } else {
        Pass::CommandStores.succeeded(wall);
    }
    roots
}

fn abandoned_completion(metadata: &PersistedTask, now_ms: u64, awake: Duration) -> bool {
    awake >= aft_base::awake_time::RETURN_GRACE
        && metadata.status.is_terminal()
        && !metadata.completion_delivered
        && super::super::gc_memo::abandonment_due(metadata.finished_at, now_ms)
}

impl BgTaskRegistry {
    #[cfg(test)]
    pub(in crate::bash_background) fn fail_next_gc_task_write_for_test() {
        GC_FAIL_PERSIST_FOR_TEST.with(|fail| fail.set(true));
    }

    fn persist_gc_task(&self, paths: &TaskPaths, metadata: &PersistedTask) -> std::io::Result<()> {
        #[cfg(test)]
        if GC_FAIL_PERSIST_FOR_TEST.with(|fail| fail.replace(false)) {
            return Err(std::io::Error::other(
                "test task record could not be written",
            ));
        }
        self.persist_task(paths, metadata)
    }
    /// Thread name recorded by the last `maybe_gc_persisted` run, if any.
    /// Recorded as the run exits, so `Some` also means that run has finished.
    /// A registry whose replay request was covered by another registry's
    /// sweep of the same storage root (see [`Self::request_persisted_gc`])
    /// records that sweep's thread when it finishes.
    #[doc(hidden)]
    pub fn persisted_gc_thread(&self) -> Option<String> {
        self.inner
            .persisted_gc_thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    fn record_persisted_gc_thread(&self, thread: String) {
        *self
            .inner
            .persisted_gc_thread
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(thread);
    }

    /// Asks for one persisted-task GC sweep of `storage_dir`, shared by every
    /// registry in the process.
    ///
    /// Each project root has its own registry, and each registry's first
    /// replay used to start its own sweep thread. The sweep walks the whole
    /// shared storage root (every session of every project), so after a
    /// daemon restart about ten registries swept the same tree at once, each
    /// taking the process-wide aft.db mutex once per task; that herd held the
    /// mutex for tens of seconds. Now at most one sweep per storage root runs
    /// in the process: a request that arrives while one runs is covered by
    /// it, and a request within [`PERSISTED_GC_COALESCE_WINDOW`] of a finished
    /// sweep is covered by that one.
    pub(super) fn request_persisted_gc(&self, storage_dir: &Path) {
        self.inner
            .persisted_gc_storage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(storage_dir.to_path_buf());
        // Keyed by storage root alone: the sweep reads each persisted task's
        // own harness and checks recorded processes under every harness, so
        // the harness that configured this root has no bearing on it.
        let key = canonicalized_path(storage_dir);
        // Scope cleanup must identify records to keep before GC starts.
        #[cfg(target_os = "linux")]
        self.start_task_scope_cleanup(storage_dir);
        #[cfg(target_os = "linux")]
        if self.inner.task_scopes.is_daemon()
            && !task_scope_cleanup_slots()
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .get(&key)
                .is_some_and(|slot| slot.done || slot.pending_records.is_some())
        {
            return;
        }
        {
            let mut slots = persisted_gc_slots()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let slot = slots.entry(key.clone()).or_default();
            if slot.running {
                slot.covered_waiters.push(self.clone());
                return;
            }
            if let Some((finished_at, thread)) = &slot.last_finished {
                if finished_at.elapsed() < PERSISTED_GC_COALESCE_WINDOW {
                    self.record_persisted_gc_thread(thread.clone());
                    return;
                }
            }
            slot.running = true;
        }

        /// Ends the sweep's slot on every exit path, a panicking sweep
        /// included, so a later request can start a new one.
        struct FinishSlot(Option<PathBuf>);
        impl FinishSlot {
            fn finish(&mut self) {
                let Some(key) = self.0.take() else {
                    return;
                };
                let thread = std::thread::current()
                    .name()
                    .unwrap_or("<unnamed>")
                    .to_string();
                let waiters = {
                    let mut slots = persisted_gc_slots()
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let slot = slots.entry(key).or_default();
                    slot.running = false;
                    slot.last_finished = Some((Instant::now(), thread.clone()));
                    std::mem::take(&mut slot.covered_waiters)
                };
                for waiter in waiters {
                    waiter.record_persisted_gc_thread(thread.clone());
                }
            }
        }
        impl Drop for FinishSlot {
            fn drop(&mut self) {
                self.finish();
            }
        }

        let registry = self.clone();
        let storage_dir = storage_dir.to_path_buf();
        let slot_key = key.clone();
        let spawned = std::thread::Builder::new()
            .name("aft-bash-task-gc".to_string())
            .spawn(move || {
                let mut finish = FinishSlot(Some(slot_key));
                let _ =
                    registry.scheduled_gc_persisted(&storage_dir, Instant::now(), SystemTime::now);
                finish.finish();
            });
        if let Err(error) = spawned {
            Pass::Commands.failed(format_args!("could not start the sweep: {error}"));
            let mut slots = persisted_gc_slots()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(slot) = slots.get_mut(&key) {
                slot.running = false;
                slot.covered_waiters.clear();
            }
        }
    }

    /// Shared stores get one tool-result walk and one coalesced GC request per
    /// periodic pass, even when several project registries remember the store.
    pub(in crate::bash_background) fn request_recurring_persisted_gc(registries: &[Self]) {
        let mut requested = BTreeMap::new();
        for registry in registries {
            let roots = registry
                .inner
                .persisted_gc_storage
                .lock()
                .map(|storage| storage.iter().cloned().collect::<Vec<_>>())
                .unwrap_or_default();
            for root in roots {
                requested
                    .entry(canonicalized_path(&root))
                    .or_insert((root.clone(), registry));
                // Standard storage is partitioned by harness, not project. A
                // deleted worktree may never bind again, and an inactive harness
                // has no registry left to request its sweep. Also sweep sibling
                // harness stores from the same storage base.
                if is_harness_store(&root) {
                    if let Some(base) = root.parent() {
                        for sibling in gc_harness_stores(base) {
                            requested
                                .entry(canonicalized_path(&sibling))
                                .or_insert((sibling, registry));
                        }
                    }
                }
            }
        }
        super::super::watchdog::record_cleanup_work(|work| work.gc_requests += requested.len());
        for (root, registry) in requested.into_values() {
            let report = crate::output_store::cleanup_expired(
                &root,
                super::super::watchdog::FINISHED_RETENTION,
            );
            super::super::watchdog::record_cleanup_work(|work| {
                work.tool_output_walks += 1;
                work.tool_output_read_dirs += report.read_dirs;
                work.tool_output_remove_dirs += report.remove_dirs;
            });
            registry.request_persisted_gc(&root);
        }
    }

    /// Run one explicit bounded validation slice and any due deadline work.
    /// Recurring/replay requests additionally rate-limit validation slices.
    pub fn maybe_gc_persisted(&self, storage_dir: &Path) -> Result<usize, String> {
        self.gc_persisted(
            storage_dir,
            SystemTime::now,
            Some(ValidationSlice::EXPLICIT),
            None,
            aft_base::awake_time::process_elapsed(),
        )
    }

    pub(super) fn scheduled_gc_persisted(
        &self,
        storage_dir: &Path,
        now: Instant,
        clock: impl FnMut() -> SystemTime,
    ) -> Result<usize, String> {
        let memo =
            super::super::gc_memo::GcMemo::new(canonicalized_path(&storage_dir.join("bash-tasks")));
        self.gc_persisted(
            storage_dir,
            clock,
            memo.validation_due(now),
            Some(now),
            aft_base::awake_time::process_elapsed(),
        )
    }

    #[cfg(test)]
    pub(in crate::bash_background) fn gc_persisted_with_clock(
        &self,
        storage_dir: &Path,
        clock: impl FnMut() -> SystemTime,
        validate: bool,
    ) -> Result<usize, String> {
        self.gc_persisted_with_awake_clock(
            storage_dir,
            clock,
            validate,
            aft_base::awake_time::RETURN_GRACE,
        )
    }

    #[cfg(test)]
    pub(super) fn gc_persisted_with_awake_clock(
        &self,
        storage_dir: &Path,
        clock: impl FnMut() -> SystemTime,
        validate: bool,
        awake: Duration,
    ) -> Result<usize, String> {
        self.gc_persisted(
            storage_dir,
            clock,
            validate.then_some(ValidationSlice::EXPLICIT),
            None,
            awake,
        )
    }

    fn gc_persisted(
        &self,
        storage_dir: &Path,
        mut clock: impl FnMut() -> SystemTime,
        validation: Option<ValidationSlice>,
        scheduled_at: Option<Instant>,
        awake: Duration,
    ) -> Result<usize, String> {
        #[cfg(unix)]
        let tombstone_deadline = Instant::now() + Duration::from_secs(1);
        let now = clock();
        #[cfg(test)]
        {
            let hook = GC_AFTER_START_FOR_TEST.with(|slot| slot.borrow_mut().take());
            if let Some(hook) = hook {
                hook();
            }
        }
        let now_ms = now
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            .min(u128::from(u64::MAX)) as u64;
        #[cfg(test)]
        self.inner.persisted_gc_runs.fetch_add(1, Ordering::SeqCst);
        // Recorded when the run ENDS (on every exit path, via the guard), so an
        // observer that sees the thread name knows the sweep is over. Replay
        // spawns this detached; a test that plants storage after replay returns
        // must wait for this before its fixture is safe from the sweep.
        struct RecordThreadOnExit<'a>(&'a RegistryInner);
        impl Drop for RecordThreadOnExit<'_> {
            fn drop(&mut self) {
                *self
                    .0
                    .persisted_gc_thread
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(
                    std::thread::current()
                        .name()
                        .unwrap_or("<unnamed>")
                        .to_string(),
                );
            }
        }
        let _record_thread = RecordThreadOnExit(&self.inner);

        if matches!(storage_dir.try_exists(), Ok(false)) {
            return Ok(0);
        }
        let age = begin_age_pass(storage_dir, Pass::Commands, now);
        let mut write_failed = age.error.is_some();
        let marker_error = age
            .error
            .map(|error| format!("could not check or save the sweep clock: {error}"));
        if !age.may_delete {
            if let Some(error) = marker_error {
                Pass::Commands.failed(&error);
                return Err(error);
            }
            return Ok(0);
        }

        #[cfg(target_os = "linux")]
        let protected_scope_ids: HashSet<String> = task_scope_cleanup_slots()
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(&canonicalized_path(storage_dir))
            .and_then(|slot| slot.pending_records.as_ref())
            .map(|records| records.keys().cloned().collect())
            .unwrap_or_default();

        let mut deleted = 0usize;

        let mut image_cleanup = task_image_cleanup::ImageCleanupPass::default();

        let root = storage_dir.join("bash-tasks");
        // Retire only confirmed missing artifacts; reader-floor refusals still
        // apply to the entire storage root.
        crate::persisted_format::clear_missing_artifacts(
            crate::persisted_format::PersistedStore::BashTask,
            &root,
        );
        let root_key = canonicalized_path(&root);
        let memo = super::super::gc_memo::GcMemo::new(root_key.clone());
        let walk = if let Some(slice) = &validation {
            gc_batches(&root, root_key, slice.restart, |session| {
                if scheduled_at.is_some() {
                    memo.inspect_listing(session, slice.mode)
                } else {
                    Listing::Read(None)
                }
            })
        } else {
            GcWalk::default()
        };
        for session_dir in &walk.unreadable_session_paths {
            memo.session_unreadable(session_dir);
        }
        if walk.root_directory_read_error {
            memo.root_directory_unreadable();
        }
        let mut pass = super::super::gc_memo::PassReport {
            walk_finished: walk.finished,
            validation_skipped: validation.is_none(),
            scheduled_at,
            root_missing: walk.missing,
            error: marker_error.or(walk.error),
            unreadable_sessions: walk.unreadable_sessions,
            directory_read_errors: walk.directory_read_errors,
            ..super::super::gc_memo::PassReport::default()
        };
        let mut retired = 0;
        let due = memo.due_batches(now);
        let mut examined = HashSet::new();
        {
            // Validate before deleting due bundles: deletion changes a session's
            // stamp and would otherwise invalidate unchanged sibling verdicts
            // that the validation slice is about to visit.
            for (discovery, batch) in walk
                .batches
                .into_iter()
                .map(|batch| (true, batch))
                .chain(due.into_iter().map(|batch| (false, batch)))
            {
                let session_dir = batch.session;
                pass.tasks += batch.ids.len();
                // Replay recovery rewrites the metadata of every task it
                // restores, so while it runs this directory's contents are
                // mid-flight rather than abandoned. Judging a task from a
                // half-written session is how a sweep ends up destroying a row
                // the recovery just put back, so skip the session entirely and
                // leave it to a later sweep.
                let recovery_before = self.session_recovery_state(&session_dir);
                if recovery_before.in_flight > 0 {
                    memo.session_unreadable(&session_dir);
                    log::debug!(
                        "skipping background task session {} during GC: replay recovery in flight",
                        session_dir.display()
                    );
                    continue;
                }
                // Nothing below holds the session still, so every destructive
                // step re-reads this: a recovery that starts and finishes while
                // the sweep is making up its mind about a task leaves the
                // sweep's evidence stale, and stale evidence must not destroy.
                let undisturbed = |registry: &Self| {
                    registry.session_recovery_state(&session_dir) == recovery_before
                };
                let task_ids = batch.ids;
                let invalid_entries = batch.invalid;
                let clean_listing = invalid_entries.is_empty();
                #[cfg(unix)]
                let clean_listing = {
                    use super::super::persistence::{recover_task_tombstones, task_tombstone_id};
                    let has_tombstones = batch
                        .names
                        .iter()
                        .any(|name| task_tombstone_id(name).is_some());
                    if has_tombstones {
                        match recover_task_tombstones(
                            &session_dir,
                            &batch.names,
                            now,
                            PERSISTED_GC_GRACE,
                            tombstone_deadline,
                            |_task_id| {
                                #[cfg(target_os = "linux")]
                                if protected_scope_ids.contains(_task_id) {
                                    return false;
                                }
                                undisturbed(self)
                            },
                        ) {
                            Ok(removed) => deleted += removed,
                            Err(error) => {
                                tracing::warn!(session_dir = %session_dir.display(), %error,
                                "failed to delete persisted background task bundle")
                            }
                        }
                    }
                    // A young, duplicate or unverified tombstone must remain
                    // discoverable on the next lap even if this session is quiet.
                    clean_listing && !has_tombstones
                };
                for entry in invalid_entries {
                    if !undisturbed(self) {
                        break;
                    }
                    let _ = quarantine_invalid_entry(storage_dir, &session_dir, &entry);
                }
                // Recorded-process rows for this session's tasks, read with one
                // aft.db query the first time a task needs them rather than one
                // query per task: the aft.db mutex is shared process-wide. The
                // rows are at most one session's scan old when consulted, and
                // a task written since then is inside the modification grace
                // below and skipped anyway.
                let mut session_live: Option<HashSet<String>> = None;
                let mut live_in_db = |registry: &Self, task_id: &str| {
                    session_live
                        .get_or_insert_with(|| registry.db_live_process_task_ids(&task_ids))
                        .contains(task_id)
                };
                // Stamped before any task in this batch is read, so a task
                // layout created or removed beside them while the batch runs
                // invalidates what this batch remembers about them.
                let session_stamp = super::super::gc_memo::Stamp::of(&session_dir).ok();
                let mut quiet_tasks = 0;
                for task_id in &task_ids {
                    #[cfg(target_os = "linux")]
                    if protected_scope_ids.contains(task_id) {
                        continue;
                    }
                    if !examined.insert((session_dir.clone(), task_id.clone())) {
                        continue;
                    }
                    // Deadline selection uses the pass clock, but a task may
                    // have been acknowledged after that clock was sampled.
                    let examined_at = clock();
                    let write_generation = memo.write_generation(&session_dir);
                    // Reuse a keep verdict only while its filesystem evidence holds.
                    let mut image_absent = false;
                    if let Some(quiet) = memo.still_waiting(
                        &session_dir,
                        session_stamp.as_ref(),
                        task_id,
                        PERSISTED_GC_GRACE,
                        examined_at,
                        || {
                            let result =
                                self.cleanup_saved_task_image(&session_dir, task_id, || {
                                    undisturbed(self) && !live_in_db(self, task_id)
                                });
                            image_absent = result.remaining == 0;
                            image_cleanup.record(result);
                            image_absent
                        },
                    ) {
                        quiet_tasks += usize::from(quiet);
                        pass.unchanged += 1;
                        continue;
                    }
                    pass.evaluated += 1;
                    // Stamped before the resolver opens `control/` and `io/`
                    // through it, so a folder replaced after this point never
                    // matches a verdict remembered below.
                    let task_dir_stamp =
                        super::super::gc_memo::Stamp::of(&session_dir.join(task_id)).ok();
                    let resolved = match resolve_task_layout(&session_dir, &task_id) {
                        Ok(task) => task,
                        // Uncertainty never quarantines: if the age probe itself
                        // fails (the directory vanished or is mid-creation), skip
                        // this pass; a genuinely abandoned layout is still there
                        // for the next one.
                        Err(error)
                            if error.kind() == std::io::ErrorKind::NotFound
                                && uninitialized_layout_is_recent(
                                    &session_dir,
                                    &task_id,
                                    Duration::from_secs(5 * 60),
                                )
                                .unwrap_or(true) =>
                        {
                            continue;
                        }
                        Err(error) => {
                            if skip_refused_task(task_id, "GC", &error)
                                || sweep_keeps_unread_task(&session_dir, task_id, &error)
                            {
                                continue;
                            }
                            // A metadata file replaced under the open again and
                            // again is a writer that never paused — proof the
                            // task is alive, not a layout to quarantine. Skip this
                            // pass; the next one reads whatever the writer left.
                            if concurrently_replaced(&error) {
                                continue;
                            }
                            if live_in_db(self, task_id) {
                                crate::slog_warn!(
                                    "refusing to quarantine unresolved live background task {task_id} during GC: {error}"
                                );
                                continue;
                            }
                            if !undisturbed(self) {
                                continue;
                            }
                            crate::slog_warn!(
                                "quarantining unresolved background task {task_id}: {error}"
                            );
                            if let Err(error) = quarantine_task_layout(
                                storage_dir,
                                &session_dir,
                                &task_id,
                                "invalid",
                            ) {
                                crate::slog_warn!("failed to quarantine background task {task_id} during GC: {error}");
                            }
                            continue;
                        }
                    };
                    // Taken before the metadata judged below is read: a write
                    // after this point changes the stamp, so a verdict drawn
                    // from older content is never trusted on a later lap.
                    let mut evidence = session_stamp.and_then(|session| {
                        let task_dir = match resolved.paths.layout {
                            super::super::persistence::TaskLayout::Directory => {
                                Some(task_dir_stamp?)
                            }
                            super::super::persistence::TaskLayout::Flat => None,
                        };
                        Some(super::super::gc_memo::Evidence {
                            layout: resolved.paths.layout,
                            session,
                            task_dir,
                            metadata: super::super::gc_memo::Stamp::of(&resolved.paths.json)
                                .ok()?,
                            write_generation,
                        })
                    });
                    #[cfg(test)]
                    super::super::persistence::work_counts::record_stat();
                    let modified = fs::metadata(&resolved.paths.json)
                        .and_then(|metadata| metadata.modified())
                        .ok();
                    if modified.is_some_and(|at| {
                        super::super::gc_memo::within_grace_at(at, PERSISTED_GC_GRACE, examined_at)
                    }) {
                        if let Some(evidence) = evidence.take() {
                            let time_only = memo.remember_grace(&session_dir, task_id, evidence);
                            quiet_tasks += usize::from(image_absent && time_only);
                        }
                        continue;
                    }
                    let mut metadata = match read_task_at(&resolved) {
                        Ok(metadata) => metadata,
                        Err(error) => {
                            if skip_refused_task(task_id, "GC", &error)
                                || sweep_keeps_unread_task(&session_dir, task_id, &error)
                            {
                                continue;
                            }
                            if concurrently_replaced(&error) {
                                continue;
                            }
                            if live_in_db(self, task_id) {
                                crate::slog_warn!(
                                    "refusing to quarantine unreadable live background task {task_id} during GC: {error}"
                                );
                                continue;
                            }
                            if !undisturbed(self) {
                                continue;
                            }
                            crate::slog_warn!(
                                "quarantining corrupt background task metadata {task_id}: {error}"
                            );
                            if let Err(error) = quarantine_task_layout(
                                storage_dir,
                                &session_dir,
                                &task_id,
                                "corrupt",
                            ) {
                                crate::slog_warn!("failed to quarantine background task {task_id} during GC: {error}");
                            }
                            continue;
                        }
                    };
                    // An unloaded project has no watchdog left to publish an exit.
                    let running_or_killing = matches!(
                        metadata.status,
                        BgTaskStatus::Running | BgTaskStatus::Killing
                    );
                    let abandoned_launch = modified.is_some()
                        && persisted_exit_recovery::abandoned_delivered_launch(&metadata, now_ms);
                    if (running_or_killing || abandoned_launch)
                        && !Self::persisted_task_process_is_alive(&metadata)
                        && !live_in_db(self, task_id)
                        && undisturbed(self)
                    {
                        if let Some(recovered) = persisted_exit_recovery::recover(
                            &metadata,
                            &resolved.paths,
                            modified.is_some(),
                            now_ms,
                        ) {
                            metadata = recovered;
                            // This rewrite changes the metadata file, so the
                            // file stamps captured above no longer describe it;
                            // drop them so this visit remembers nothing.
                            evidence = None;
                            if let Err(error) = self.persist_gc_task(&resolved.paths, &metadata) {
                                write_failed = true;
                                pass.error.get_or_insert_with(|| {
                                    format!("failed to persist recovered exit of background task {task_id}: {error}")
                                });
                                continue;
                            }
                        }
                    }
                    let abandoned = abandoned_completion(&metadata, now_ms, awake);
                    if !metadata.status.is_terminal()
                        || (!metadata.completion_delivered && !abandoned)
                    {
                        // A finished, undelivered result is remembered: a
                        // delivery rewrites its metadata, and abandonment is
                        // checked again on every visit. So is a running task
                        // whose recorded process is alive; any other
                        // unfinished task is judged every time.
                        if metadata.status.is_terminal() {
                            if let Some(evidence) = evidence.take() {
                                let time_only = memo.remember_undelivered(
                                    &session_dir,
                                    task_id,
                                    evidence,
                                    metadata.finished_at,
                                );
                                quiet_tasks += usize::from(image_absent && time_only);
                            }
                        } else if matches!(
                            metadata.status,
                            BgTaskStatus::Running | BgTaskStatus::Killing
                        ) && metadata.remote.is_none()
                        {
                            // A running task stays until its recorded process
                            // exits or its metadata changes, so later laps
                            // probe that process instead of rereading the
                            // task. `evidence` is gone if the exit was just
                            // recovered above.
                            let pids = Self::persisted_task_recorded_pids(&metadata);
                            if pids
                                .iter()
                                .any(|pid| is_recorded_process_alive(*pid, metadata.started_at))
                            {
                                if let Some(evidence) = evidence.take() {
                                    memo.remember_recorded_process(
                                        &session_dir,
                                        task_id,
                                        evidence,
                                        pids,
                                        metadata.started_at,
                                    );
                                }
                            }
                        }
                        continue;
                    }
                    // Another project's registry may own this scratch removal.
                    // Its worker retains task ownership through completion, even
                    // if the owning project unloads before the deletion finishes.
                    if metadata.sandbox_temp_dir.is_some()
                        && task_db_write_order_is_live(&metadata.session_id, task_id)
                    {
                        // Later laps check that ownership instead of rereading
                        // the task; the removal's own metadata write, or the
                        // owner going away, makes the sweep judge it again.
                        if let Some(evidence) = evidence.take() {
                            memo.remember_scratch_owner(
                                &session_dir,
                                task_id,
                                evidence,
                                &metadata.session_id,
                            );
                        }
                        continue;
                    }
                    if Self::persisted_task_process_is_alive(&metadata) || live_in_db(self, task_id)
                    {
                        crate::slog_warn!(
                            "refusing to delete terminal background task bundle {task_id}: recorded process is still alive"
                        );
                        continue;
                    }
                    if !undisturbed(self) {
                        continue;
                    }
                    if abandoned {
                        // Persist retirement before deleting the bundle so a
                        // failed delete is retried as delivered, never re-pushed.
                        metadata.completion_delivered = true;
                        if let Err(error) = self.persist_gc_task(&resolved.paths, &metadata) {
                            write_failed = true;
                            pass.error.get_or_insert_with(|| {
                                format!("failed to persist retirement of background task {task_id}: {error}")
                            });
                            continue;
                        }
                        retired += 1;
                        self.inner
                            .retired_undelivered_completions
                            .fetch_add(1, Ordering::Relaxed);
                    }
                    self.forget_task_read_record(&resolved.paths.dir);
                    #[cfg(test)]
                    let before_teardown = super::super::persistence::work_counts::get();
                    // Validated directory handles already hold the bundle open.
                    // Resolving it again would
                    // also search every sibling for an interrupted deletion's
                    // tombstone; a tombstoned bundle has no resolvable task path.
                    // Deletion still checks the current directory's identity.
                    let removal = super::super::persistence::delete_resolved_task(&resolved);
                    #[cfg(test)]
                    super::super::persistence::work_counts::record_gc_teardown_since(
                        before_teardown,
                    );
                    match removal {
                        Ok(()) => {
                            memo.forget(&session_dir, task_id);
                            self.forget_finished_delete_attempts(&metadata.task_id);
                            self.delete_gc_task_from_db(&metadata);
                            self.evaluate_erased_watch_targets();
                            deleted += 1;
                            log::debug!(
                                "deleted persisted background task bundle {}",
                                metadata.task_id
                            );
                        }
                        Err(error) => {
                            pass.error.get_or_insert_with(|| {
                                format!(
                                    "failed to delete background task bundle {}: {error}",
                                    metadata.task_id
                                )
                            });
                        }
                    }
                }
                if discovery {
                    memo.session_batch(
                        &session_dir,
                        batch.listing_stamp,
                        batch.listing_started,
                        batch.listing_finished,
                        clean_listing && quiet_tasks == task_ids.len(),
                    );
                } else if quiet_tasks != task_ids.len() {
                    memo.session_needs_validation(&session_dir);
                }
                if let Err(error) = self.prune_gc_session_if_empty(&session_dir, batch.names.last())
                {
                    crate::slog_warn!(
                        "failed to remove empty persisted-task session directory {}: {error}",
                        session_dir.display()
                    );
                }
            }
        }
        // Minute housekeeping normally finds nothing to retire; a zero count is the normal
        // case and logging it would flood the daemon log.
        if retired > 0 {
            crate::slog_info!("retired {retired} expired undelivered completions");
        }
        let quarantine_error = gc_quarantine(self, storage_dir, now);
        pass.error = pass.error.or(quarantine_error);
        let result = if let Some(error) = &pass.error {
            Pass::Commands.failed(error);
            if write_failed {
                Err(error.clone())
            } else {
                Ok(deleted)
            }
        } else {
            Pass::Commands.succeeded(now);
            Ok(deleted)
        };
        memo.finish_pass(pass);
        image_cleanup.report();
        result
    }

    /// Park deletion of exactly this task at the filesystem-delete boundary.
    /// Available in debug or explicitly instrumented builds so the ordinary
    /// integration suite can prove lock independence without a speed bound.
    #[doc(hidden)]
    #[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
    pub fn park_finished_delete_for_test(&self, task_id: &str) -> FinishedDeleteGateForTest {
        let (reached_tx, reached_rx) = crossbeam_channel::bounded(1);
        let (release_tx, release_rx) = crossbeam_channel::bounded(1);
        let mut parks = FINISHED_DELETE_PARKS
            .get_or_init(|| Mutex::new(HashMap::new()))
            .lock()
            .unwrap();
        assert!(
            !parks.contains_key(task_id),
            "task deletion is already parked"
        );
        parks.insert(
            task_id.to_string(),
            FinishedDeletePark {
                reached: reached_tx,
                release: release_rx,
            },
        );
        FinishedDeleteGateForTest {
            task_id: task_id.to_string(),
            reached: reached_rx,
            release: Some(release_tx),
        }
    }

    /// Inspect at most one queue slice per pass. Rotate retained tasks so a
    /// long runner or an undelivered result cannot starve later history, and
    /// remove a task from memory only after its disk deletion succeeds.
    pub fn cleanup_finished(&self, older_than: Duration) {
        self.cleanup_finished_at(older_than, Instant::now());
    }

    pub(super) fn cleanup_finished_at(&self, older_than: Duration, now: Instant) {
        self.cleanup_finished_at_with(older_than, now, |task| {
            delete_task_bundle_with_legacy_harness_root(
                &task.paths,
                &task.session_id,
                task.db_harness.as_deref(),
            )
        });
    }

    pub(super) fn cleanup_finished_at_with(
        &self,
        older_than: Duration,
        now: Instant,
        delete_bundle: impl Fn(&BgTask) -> std::io::Result<()>,
    ) {
        let cutoff = now.checked_sub(older_than);
        let candidates: Vec<_> = {
            #[cfg(all(test, unix))]
            let _timer = cleanup_phase_timing::CleanupPhaseTimer::start(false);
            let mut queue = self
                .inner
                .cleanup_queue
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let budget = queue.len().min(super::super::gc_cursor::GC_ENTRY_BUDGET);
            (0..budget).filter_map(|_| queue.pop_front()).collect()
        };
        super::super::watchdog::record_cleanup_work(|work| work.queue_entries += candidates.len());
        if let Some(cutoff) = cutoff {
            self.delete_expired_compact_tasks(cutoff, &delete_bundle);
        }
        let mut image_cleanup = task_image_cleanup::ImageCleanupPass::default();
        for task_id in candidates {
            // A task compacted since it was queued has its own age index.
            let Some(compact_tasks::Registered::Full(task)) = self.registered_task(&task_id) else {
                continue;
            };
            {
                #[cfg(all(test, unix))]
                let _timer = cleanup_phase_timing::CleanupPhaseTimer::start(true);
                image_cleanup.record(self.cleanup_terminal_task_image(&task));
            }
            let delivered_terminal = !task.terminal_persist_dirty.load(Ordering::SeqCst)
                && task.lock_state().is_ok_and(|state| {
                    state.metadata.status.is_terminal() && state.metadata.completion_delivered
                });
            let terminal_at = task.terminal_at.lock().ok().and_then(|at| *at);
            // No cutoff means the retention window reaches back past the
            // monotonic clock's origin. On Windows that origin is near boot,
            // so a 24-hour window has no cutoff on a machine up for less than
            // a day. No task can have finished before the origin, so nothing
            // is old enough to remove yet.
            let expired = match (terminal_at, cutoff) {
                (Some(terminal_at), Some(cutoff)) => terminal_at <= cutoff,
                (Some(_), None) | (None, _) => false,
            };
            // Pruning the record ends the scratch's retention too: without the
            // record nothing could find and delete the directory later.
            let ready = delivered_terminal
                && expired
                && !task.has_live_windows_job()
                && self.reap_terminal_child(&task)
                && {
                    self.release_task_scratch(&task, false);
                    self.cleanup_terminal_task_temp(&task).unwrap_or(false)
                };
            if !ready {
                if delivered_terminal
                    && self.compact_finished_task(task, now, compact_tasks::COMPACT_AFTER)
                {
                    continue;
                }
                self.inner
                    .cleanup_queue
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push_back(task_id);
                continue;
            }
            self.delete_finished_task(task, None, &delete_bundle);
        }
        image_cleanup.report();
    }

    /// Delete a bounded number of compact tasks whose retention has ended. They
    /// were compacted only after their processes and scratch were gone, so
    /// nothing but the saved bundle is left to remove.
    fn delete_expired_compact_tasks(
        &self,
        cutoff: Instant,
        delete_bundle: &impl Fn(&BgTask) -> std::io::Result<()>,
    ) {
        // Cleanup must not wait for the task map when it may have nothing to
        // do. A pass that finds it busy leaves the entries to the next pass.
        let expired = self
            .inner
            .tasks
            .try_lock()
            .map(|mut tasks| {
                tasks.expired_compacted(cutoff, super::super::gc_cursor::GC_ENTRY_BUDGET)
            })
            .unwrap_or_default();
        super::super::watchdog::record_cleanup_work(|work| work.queue_entries += expired.len());
        for entry in expired {
            let task = self.deletion_record(&entry);
            self.delete_finished_task(task, Some(Arc::clone(&entry)), delete_bundle);
            DbWriteOrder::forget_if_unused(&entry.origin.session_id, &entry.task_id);
            self.forget_unused_drain_reply_slot(&entry.task_id, &entry.origin.session_id);
        }
    }

    /// Unregister a finished task and delete its saved bundle. A failed
    /// deletion registers it again for a bounded number of retries: as
    /// `compact` when the task was held in that form, else as `task`.
    fn delete_finished_task(
        &self,
        task: Arc<BgTask>,
        compact: Option<Arc<compact_tasks::CompactTask>>,
        delete_bundle: &impl Fn(&BgTask) -> std::io::Result<()>,
    ) {
        let task_id = task.task_id.clone();
        // Release the task's owned child and pre-opened IO handles before
        // removing its bundle, including on Windows where open handles
        // would prevent safe directory deletion.
        if let Ok(mut tasks) = self.inner.tasks.lock() {
            tasks.remove(&task_id);
        }
        self.forget_task_read_record(&task.paths.dir);
        let handles_released = release_terminal_io_handles(&task);
        let paths = task.paths.clone();
        if self.finished_delete_attempt_count(&task_id) >= FINISHED_DELETE_MAX_ATTEMPTS {
            self.retire_watchdog_task(&task_id);
            self.remove_cleanup_task(&task);
            return;
        }
        let delete_result = if handles_released {
            self.retire_watchdog_task(&task_id);
            #[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
            wait_on_finished_delete_gate_for_test(&task_id);
            delete_bundle(&task)
        } else {
            Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "terminal task runtime still owns a child or PTY handle",
            ))
        };
        match delete_result {
            Ok(()) => {
                self.forget_finished_delete_attempts(&task_id);
                self.remove_cleanup_task(&task);
                let related_task_sessions = [paths.session_dir.clone()];
                if let Err(error) = self.remove_empty_session_directory_if_unused(
                    &paths.session_dir,
                    &related_task_sessions,
                ) {
                    crate::slog_warn!(
                        "failed to remove empty background task session directory {}: {error}",
                        paths.session_dir.display()
                    );
                }
                log::debug!("deleted persisted background task bundle {task_id}");
            }
            Err(error) if is_task_layout_not_found(&error) => {
                self.forget_finished_delete_attempts(&task_id);
                self.remove_cleanup_task(&task);
                let related_task_sessions = [paths.session_dir.clone()];
                if let Err(error) = self.remove_empty_session_directory_if_unused(
                    &paths.session_dir,
                    &related_task_sessions,
                ) {
                    crate::slog_warn!(
                        "failed to remove empty background task session directory {}: {error}",
                        paths.session_dir.display()
                    );
                }
                log::debug!(
                    "skipping persisted background task bundle {task_id}: no recognized layout at {}",
                    paths.dir.display()
                );
            }
            Err(error) => {
                let attempts = self.note_finished_delete_attempt(&task_id);
                if attempts == 1 {
                    crate::slog_warn!(
                        "failed to delete persisted background task bundle {task_id}; retrying up to {FINISHED_DELETE_MAX_ATTEMPTS} attempts: {error}"
                    );
                }
                if attempts >= FINISHED_DELETE_MAX_ATTEMPTS {
                    self.retire_watchdog_task(&task_id);
                    self.remove_cleanup_task(&task);
                    crate::slog_warn!(
                        "giving up deleting background task bundle {task_id} after {attempts} attempts; leftover path {} will be eligible for persisted-task GC on a later replay after its grace period: {error}",
                        paths.dir.display()
                    );
                    return;
                }
                match self.inner.tasks.lock() {
                    Ok(mut tasks) => {
                        if let Some(entry) = compact {
                            if !tasks.holds(&task_id) {
                                tasks.insert_compact(entry);
                            }
                            return;
                        }
                        if !tasks.holds(&task_id) {
                            tasks.insert(task_id.clone(), task);
                        }
                        self.inner
                            .cleanup_queue
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .push_back(task_id);
                    }
                    Err(lock_error) => {
                        let lock_message = lock_error.to_string();
                        drop(lock_error);
                        self.retire_watchdog_task(&task_id);
                        self.remove_cleanup_task(&task);
                        self.note_finished_delete_abandoned(&task_id);
                        crate::slog_warn!(
                            "giving up deleting background task bundle {task_id}; leftover path {} could not be retained for retry because the registry lock failed: {error}; {lock_message}. Persisted-task GC can reclaim it on a later replay after its grace period",
                            paths.dir.display()
                        );
                    }
                }
            }
        }
    }

    pub(super) fn remove_cleanup_task(&self, task: &BgTask) {
        self.inner
            .memory_monitors
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&task.task_id);
        if let Ok(mut tasks) = self.inner.tasks.lock() {
            tasks.remove(&task.task_id);
        }
        self.inner
            .completion_pass_cause
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&task.task_id);
        self.inner
            .persisted_watch_cursors
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&task.task_id);
        if let Ok(mut sessions) = self.inner.session_task_ids.lock() {
            if let Some(ids) = sessions.get_mut(&task.session_id) {
                ids.remove(&task.task_id);
                if ids.is_empty() {
                    sessions.remove(&task.session_id);
                    if let Ok(mut harnesses) = self.inner.session_harnesses.lock() {
                        harnesses.remove(&task.session_id);
                    }
                }
            }
        }
    }

    pub(super) fn finished_delete_attempt_count(&self, task_id: &str) -> usize {
        self.inner
            .finished_delete_attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(task_id)
            .copied()
            .unwrap_or(0)
    }

    fn note_finished_delete_attempt(&self, task_id: &str) -> usize {
        let mut attempts = self
            .inner
            .finished_delete_attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let attempts = attempts.entry(task_id.to_string()).or_default();
        *attempts = attempts.saturating_add(1);
        *attempts
    }

    fn note_finished_delete_abandoned(&self, task_id: &str) {
        self.inner
            .finished_delete_attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(task_id.to_string(), FINISHED_DELETE_MAX_ATTEMPTS);
    }

    fn forget_finished_delete_attempts(&self, task_id: &str) {
        self.inner
            .finished_delete_attempts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(task_id);
    }

    /// Settle a finished task's scratch directory without waiting for
    /// filesystem work. Returns true when nothing is left for the watchdog:
    /// the directory is gone, or it is kept until its delete time and listed
    /// for the retention sweep. Returns false while deletion is pending, so the
    /// task record and watchdog candidate stay until a later observer sees it
    /// finish.
    pub(crate) fn cleanup_terminal_task_temp(&self, task: &BgTask) -> std::io::Result<bool> {
        self.cleanup_terminal_task_temp_at(task, unix_millis())
    }

    /// [`Self::cleanup_terminal_task_temp`] with the current time passed in
    /// (Unix milliseconds), so tests can move past the retention time without
    /// waiting for it.
    pub(crate) fn cleanup_terminal_task_temp_at(
        &self,
        task: &BgTask,
        now_ms: u64,
    ) -> std::io::Result<bool> {
        self.settle_task_temp(task, now_ms, SaveResult::Now)
    }

    /// [`Self::cleanup_terminal_task_temp_at`], saving what it decides either
    /// now or with the other results found after the command's end.
    pub(super) fn settle_task_temp(
        &self,
        task: &BgTask,
        now_ms: u64,
        when: SaveResult,
    ) -> std::io::Result<bool> {
        self.cleanup_terminal_task_image(task).report();
        // Schema probes reuse the launch sandbox after the command exits. Its
        // scratch paths must still exist until the probe has finished, even if
        // another observer or the watchdog sees a quiescent process group.
        #[cfg(unix)]
        let probe_needs_scratch = self
            .db_hint_job(&task.task_id)
            .is_some_and(|job| !job.is_finished());
        #[cfg(not(unix))]
        let probe_needs_scratch = false;
        let mut db = DeferredDbWrites::new(self, task);
        let mut state = task
            .lock_state()
            .map_err(|_| std::io::Error::other("task lock poisoned"))?;
        let Some(path) = state.metadata.sandbox_temp_dir.clone() else {
            return Ok(true);
        };
        // Keep the scratch for a while after the command exits, so the same
        // session can still read what it wrote there. The delete time goes into
        // the task record, so a restarted daemon keeps the same deadline. It
        // counts from the command's end, so a daemon that finds no delete time
        // there arrives at the same one.
        //
        // The checks below mostly fail at the finish, because the command's
        // process has not been collected yet. So the time is set before them:
        // set after them, it would need a write of its own a moment later.
        let keep = state.temp_cleanup.is_none() && !state.scratch_released;
        if keep
            && state.metadata.is_terminal()
            && !state.kill_in_flight
            && state.metadata.sandbox_temp_delete_at.is_none()
        {
            state.metadata.sandbox_temp_delete_at =
                Some(scratch_retention::delete_at_for(&state.metadata, now_ms));
            self.save_result_locked(task, &state.metadata, when, &mut db)?;
        }
        if probe_needs_scratch
            || state.kill_in_flight
            || !super::super::persistence::task_temp_quiescent(&state.metadata)
        {
            return Ok(false);
        }
        if let Some(delete_at) = state.metadata.sandbox_temp_delete_at.filter(|_| keep) {
            if now_ms < delete_at {
                self.retain_scratch(&task.task_id, path.clone(), delete_at);
                // List the scratch before reading the ended scopes: a scope end
                // records itself before it reads this list, so either it sees
                // the entry and releases it, or this check sees the scope end.
                let scope_ended = state
                    .metadata
                    .lifecycle_scope()
                    .is_some_and(|scope| self.scope_revoked(scope));
                if !scope_ended {
                    return Ok(true);
                }
                // The session's scope ended before this command's scratch was
                // listed, so its scope-end pass could not release it. Nothing
                // will read the scratch any more: delete it now.
                state.scratch_released = true;
                self.forget_retained_scratch(&task.task_id);
            }
        }
        if let Some(result) = state.temp_cleanup.as_ref() {
            let result = match result.try_recv() {
                Ok(result) => result,
                Err(crossbeam_channel::TryRecvError::Empty) => return Ok(false),
                Err(crossbeam_channel::TryRecvError::Disconnected) => {
                    Err(std::io::Error::other("scratch cleanup worker stopped"))
                }
            };
            state.temp_cleanup = None;
            if let Err(error) = result {
                state.temp_cleanup_retry.failed(Instant::now());
                return Err(error);
            }
        } else {
            // A removal that just failed is not rescheduled until its backoff
            // ends; this is called on every watchdog pass.
            if !state.temp_cleanup_retry.ready(Instant::now()) {
                return Ok(false);
            }
            state.temp_cleanup =
                super::super::temp_cleanup::schedule(&path, task.db_write_order.clone());
            return Ok(false);
        }
        state.removed_temp_dir = state.metadata.sandbox_temp_dir.take();
        self.forget_retained_scratch(&task.task_id);
        // A crash before this write is harmless: deletion is idempotent, and
        // replay can retry from the old record without touching another task.
        self.save_result_locked(task, &state.metadata, when, &mut db)?;
        Ok(true)
    }
}
