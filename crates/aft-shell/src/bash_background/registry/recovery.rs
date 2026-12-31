//! Session and project replay from persisted records.

use super::*;

pub(super) fn restart_fate_unknown_reason(metadata: &PersistedTask, paths: &TaskPaths) -> String {
    let output = match metadata.mode {
        BgMode::Pipes => &paths.stdout,
        BgMode::Pty => &paths.pty,
    };
    format!(
        "task {}: daemon restarted, process fate unknown, last output at {}",
        metadata.task_id,
        output.display()
    )
}

/// Key for a session's recovery state: the name of its task directory, which
/// is what the persisted GC has in hand while walking the storage root.
fn session_recovery_key(storage_dir: &Path, session_id: &str) -> Option<String> {
    session_tasks_dir(storage_dir, session_id)
        .file_name()
        .and_then(|name| name.to_str())
        .map(str::to_string)
}

/// A live task can replace its metadata during every optimistic open attempt.
/// Retry that read while excluding registered metadata writers instead of
/// treating their progress as corruption and quarantining or skipping the task.
/// Callers hold no task state or claim lock. The retry's json_writes mutex
/// guard is dropped before returning, so registration and notice publication
/// never run under that mutex.
fn retry_replay_after_metadata_replacement<T>(
    session_id: &str,
    task_id: &str,
    mut read: impl FnMut() -> std::io::Result<T>,
) -> std::io::Result<T> {
    match read() {
        Err(error) if concurrently_replaced(&error) => {
            let order = DbWriteOrder::for_task(session_id, task_id);
            let _writes = order.lock_json_writes();
            read()
        }
        result => result,
    }
}

/// True when a validated open lost its race against an atomic replacement
/// of the same artifact for every attempt it was allowed. The persistence
/// layer reports that case distinctly so the sweep can tell a busy writer
/// from a damaged layout.
pub(super) fn concurrently_replaced(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::Interrupted
        && error
            .to_string()
            .contains(super::super::persistence::ARTIFACT_CONCURRENTLY_REPLACED)
}

pub(super) fn started_instant_from_unix_millis(started_at: u64) -> Instant {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(started_at);
    let elapsed_ms = now_ms.saturating_sub(started_at);
    Instant::now()
        .checked_sub(Duration::from_millis(elapsed_ms))
        .unwrap_or_else(Instant::now)
}

fn replay_record_reason(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::NotFound => "missing_record",
        std::io::ErrorKind::InvalidData => "corrupt_record",
        _ => "invalid_layout",
    }
}

/// A newer record is neither abandoned nor corrupt. Name it without entering
/// a destructive recovery path, then let the caller process its siblings.
pub(super) fn skip_refused_task(task_id: &str, operation: &str, error: &std::io::Error) -> bool {
    if let Some(refusal) = crate::persisted_format::UnsupportedPersistedFormat::from_io_error(error)
    {
        crate::slog_warn!("skipping background task {task_id} during {operation}: {refusal}");
        true
    } else {
        false
    }
}

/// The record's bytes were never seen: a permission, I/O or descriptor error
/// says nothing about whether the task is damaged. The other kinds mean the
/// record is absent, was read and is wrong, or has the wrong file type.
pub(super) fn record_read_failed(error: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    #[cfg(unix)]
    if error.kind() == std::io::Error::from_raw_os_error(libc::ELOOP).kind() {
        return false;
    }
    !matches!(
        error.kind(),
        ErrorKind::NotFound
            | ErrorKind::InvalidData
            | ErrorKind::InvalidInput
            | ErrorKind::NotADirectory
            | ErrorKind::IsADirectory
    )
}

/// Leave a task in place when its record couldn't be read, so that a later
/// replay or lookup can still recover it.
pub(super) fn skip_unread_task(task_id: &str, operation: &str, error: &std::io::Error) -> bool {
    if skip_refused_task(task_id, operation, error) {
        return true;
    }
    let failed = record_read_failed(error);
    if failed {
        crate::slog_warn!(
            "keeping background task {task_id} after a failed read during {operation}: {error}"
        );
    }
    failed
}

/// The sweep's form of `skip_unread_task`. A record that stays unreadable for
/// as long as an undelivered result is kept is quarantined like a damaged one.
pub(super) fn sweep_keeps_unread_task(
    session_dir: &Path,
    task_id: &str,
    error: &std::io::Error,
) -> bool {
    if !record_read_failed(error) {
        return false;
    }
    let modified = fs::symlink_metadata(session_dir.join(task_id))
        .or_else(|_| fs::symlink_metadata(session_dir.join(format!("{task_id}.json"))))
        .and_then(|metadata| metadata.modified());
    // Without an age there is no evidence that the task is old enough.
    modified.map_or(true, |at| {
        super::super::gc_memo::within_undelivered_retention(at, SystemTime::now())
    })
}

fn replay_task_layout_is_absent(session_dir: &Path, task_id: &str) -> bool {
    // Flat-layout artifacts also count as surviving task data. Only explicit
    // NotFound results prove absence; permission errors must not permit deletion.
    std::iter::once(session_dir.join(task_id))
        .chain(
            ["json", "stdout", "stderr", "pty", "exit"]
                .map(|suffix| session_dir.join(format!("{task_id}.{suffix}"))),
        )
        .all(|path| {
            fs::symlink_metadata(path)
                .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        })
}

pub(super) fn task_bundle_is_absent(storage_dir: &Path, session_id: &str, task_id: &str) -> bool {
    let session_dir = session_tasks_dir(storage_dir, session_id);
    !session_dir.join(task_id).exists() && !session_dir.join(format!("{task_id}.json")).exists()
}

impl BgTaskRegistry {
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn set_project_replay_scan_budget_for_test(
        &self,
        entries: usize,
        duration: Duration,
    ) {
        *self
            .inner
            .project_replay_scan_budget_for_test
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some((entries, duration));
    }

    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn project_replay_scan_total_examined_for_test(&self) -> Option<usize> {
        self.inner
            .project_replay_scan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .map(|cursor| cursor.total_examined)
    }

    // Only the Unix unreadable-session replay test uses this; Windows cannot
    // make a session directory unreadable the same way.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn expire_project_replay_backoff_for_test(&self) {
        if let Some(cursor) = self.inner.project_replay_scan.lock().unwrap().as_mut() {
            for failure in cursor.failures.values_mut() {
                failure.retry_at = Instant::now();
            }
        }
    }

    pub fn replay_session(&self, storage_dir: &Path, session_id: &str) -> Result<(), String> {
        self.replay_session_inner(storage_dir, session_id, None)
    }

    /// Mark `session_id`'s task directory as under replay recovery until the
    /// returned guard is dropped.
    ///
    /// Recovery rewrites the metadata of every task it restores, so for that
    /// window the directory's contents are mid-flight rather than settled. The
    /// persisted GC consults this before it deletes or quarantines anything, so
    /// a sweep cannot destroy a task the recovery just put back.
    #[doc(hidden)]
    pub fn begin_session_recovery(
        &self,
        storage_dir: &Path,
        session_id: &str,
    ) -> SessionRecoveryGuard {
        let key = session_recovery_key(storage_dir, session_id);
        if let Some(key) = key.as_ref() {
            self.inner
                .session_recovery
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .entry(key.clone())
                .or_default()
                .in_flight += 1;
        }
        SessionRecoveryGuard {
            registry: self.clone(),
            key,
        }
    }

    /// Recovery activity recorded for a session task directory, by its name.
    pub(super) fn session_recovery_state(&self, session_dir: &Path) -> SessionRecovery {
        let Some(key) = session_dir.file_name().and_then(|name| name.to_str()) else {
            return SessionRecovery::default();
        };
        self.inner
            .session_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(key)
            .copied()
            .unwrap_or_default()
    }

    pub fn replay_session_for_project(
        &self,
        storage_dir: &Path,
        session_id: &str,
        project_root: &Path,
    ) -> Result<(), String> {
        self.replay_session_inner(storage_dir, session_id, Some(project_root))
    }

    /// Reserve in memory without scanning or waiting for an earlier replay
    /// batch while holding lifecycle admission.
    pub fn claim_project_replay_batch(&self) -> Option<ProjectReplayBatch<'_>> {
        self.inner
            .project_replay_batch_claimed
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        Some(ProjectReplayBatch { registry: self })
    }

    pub fn project_replay_pending(&self, storage_dir: &Path, project_root: &Path) -> bool {
        let project_root = canonicalized_path(project_root);
        self.inner
            .project_replay_scan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|cursor| {
                cursor.storage_dir == storage_dir
                    && cursor.project_root == project_root
                    && (cursor.current.is_some()
                        || !cursor.sessions.is_empty()
                        || !cursor.failures.is_empty())
            })
    }

    pub fn project_replay_retry_at(&self) -> Option<Instant> {
        self.inner
            .project_replay_scan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .and_then(ProjectReplayScanCursor::retry_at)
    }

    /// Continue only the saved disk walk. The configure tail schedules one
    /// batch at a time, releasing recovery guards and locks between batches.
    #[cfg(test)]
    pub(crate) fn continue_project_replay(
        &self,
        storage_dir: &Path,
        session_id: &str,
        project_root: &Path,
        retry_due_failures: bool,
    ) -> Result<bool, String> {
        let harness = self.db_harness_for_session(session_id);
        self.continue_project_replay_in_harness(
            storage_dir,
            session_id,
            project_root,
            retry_due_failures,
            harness.as_deref(),
        )
    }

    pub(super) fn continue_project_replay_in_harness(
        &self,
        storage_dir: &Path,
        session_id: &str,
        project_root: &Path,
        retry_due_failures: bool,
        harness: Option<&str>,
    ) -> Result<bool, String> {
        if self.project_replay_pending(storage_dir, project_root) {
            // Only a continuation resumed by a later maintenance tick may retry
            // failed sessions. A long drain of healthy sessions must not reopen
            // a failed session even if its backoff expires during that drain.
            if retry_due_failures {
                if let Some(cursor) = self
                    .inner
                    .project_replay_scan
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .as_mut()
                {
                    cursor.retry_due_failures();
                }
            }
            self.replay_session_batch(storage_dir, session_id, Some(project_root), true, harness)?;
        }
        Ok(self.project_replay_pending(storage_dir, project_root))
    }

    pub fn repair_legacy_root_tasks(&self, storage_root: &Path, harness: Harness) {
        let root_tasks = storage_root.join("bash-tasks");
        // Replayed tasks pin their artifact directories, including after exit.
        // Defer their migration to a later daemon rather than invalidate those
        // handles during a repeated configure in this daemon.
        if self
            .task_arcs()
            .iter()
            .any(|task| task.paths.dir.starts_with(&root_tasks))
            || !self
                .compact_tasks_where(|entry| entry.paths().dir.starts_with(&root_tasks))
                .is_empty()
        {
            return;
        }
        super::super::repair_legacy_root_tasks(storage_root, harness);
    }

    pub(super) fn retire_orphaned_watch_tombstones(
        &self,
        binding_session_id: &str,
    ) -> Result<(), String> {
        // Every harness seen on this root: an orphan written by one harness's
        // route must be retired even after another harness configured it.
        let Some((harnesses, pool)) = self.db_seen_harnesses_and_pool() else {
            return Ok(());
        };
        let retired = {
            let conn = pool
                .lock()
                .map_err(|_| "background task database lock poisoned".to_string())?;
            let mut rows = Vec::new();
            for harness in &harnesses {
                rows.extend(
                    crate::db::bash_watches::list_bash_pattern_watches(&conn, harness).map_err(
                        |error| format!("failed to inspect persisted bash watches: {error}"),
                    )?,
                );
            }
            let mut retired = Vec::new();
            for row in rows {
                let harness = &row.harness;
                let task_exists = match crate::db::bash_tasks::get_bash_task(
                    &conn,
                    harness,
                    &row.session_id,
                    &row.task_id,
                ) {
                    Ok(task) => task.is_some(),
                    // Fail-safe retention on transient DB error: destructive retirement
                    // requires confirmed absence (Ok(None)). Treating a transient SQLite
                    // read error as absent would permanently delete active watches on lock
                    // contention; defer retirement until a clean read verifies absence.
                    Err(_) => true,
                };
                let is_erased_target = !task_exists
                    || (row.pending_match
                        && row.match_text.as_deref() == Some(WATCH_TARGET_ERASED_TEXT));
                if !is_erased_target
                    || !self.should_retire_foreign_delivery(&row.session_id, binding_session_id)
                {
                    continue;
                }
                let deleted = crate::db::bash_watches::delete_bash_pattern_watch(
                    &conn,
                    harness,
                    &row.session_id,
                    &row.task_id,
                    &row.watch_id,
                )
                .map_err(|error| {
                    format!(
                        "failed to retire orphaned bash watch {}/{}: {error}",
                        row.task_id, row.watch_id
                    )
                })?;
                if deleted > 0 {
                    retired.push((row.session_id, row.task_id));
                }
            }
            retired
        };

        for (originating_session_id, task_id) in retired {
            self.clear_task_watch_state(&task_id);
            if let Ok(mut registry) = self.inner.watch_registry.lock() {
                registry.forget_erased_task(&task_id);
            }
            crate::slog_info!(
                "retired orphaned background watch tombstone: task_id={} originating_session={}",
                task_id,
                originating_session_id
            );
        }
        Ok(())
    }

    /// Return false after a failed delete so a task already in memory remains
    /// eligible for retry. One orphan's database error must not abort replay.
    fn retire_already_reaped_orphaned_completion(
        &self,
        originating_session_id: &str,
        task_id: &str,
        task_harness: Option<&str>,
    ) -> bool {
        // Keep deletion tied to the persisted owner even if the root's
        // configured harness has changed since the replay was scheduled.
        let harness = task_harness
            .map(str::to_owned)
            .or_else(|| self.db_harness_for_session(originating_session_id));
        let pool = self.inner.db_pool.read().ok().and_then(|pool| pool.clone());
        let retired = if let (Some(harness), Some(pool)) = (harness, pool) {
            // Fenced so a queued row snapshot cannot re-insert the row.
            let result = with_task_db_fence(originating_session_id, task_id, || {
                let conn = pool
                    .lock()
                    .map_err(|_| "database_lock_poisoned".to_string())?;
                // Keep the dependency checks and delete in one write transaction:
                // cascading foreign keys must not erase watches or view records.
                let tx = rusqlite::Transaction::new_unchecked(
                    &conn,
                    rusqlite::TransactionBehavior::Immediate,
                )
                .map_err(|error| error.to_string())?;
                let (watches, views): (i64, i64) = tx
                    .query_row(
                        "SELECT
                            (SELECT count(*) FROM bash_pattern_watches
                             WHERE harness = ?1 AND session_id = ?2 AND task_id = ?3),
                            (SELECT count(*) FROM bash_view_records
                             WHERE harness = ?1 AND session_id = ?2 AND task_id = ?3)",
                        rusqlite::params![harness, originating_session_id, task_id],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .map_err(|error| error.to_string())?;
                if watches != 0 || views != 0 {
                    return Err(format!(
                        "dependent rows retained: bash_pattern_watches={watches} bash_view_records={views}"
                    ));
                }
                let removed = crate::db::bash_tasks::delete_bash_task(
                    &tx,
                    &harness,
                    originating_session_id,
                    task_id,
                )
                .map_err(|error| error.to_string())?;
                tx.commit().map_err(|error| error.to_string())?;
                Ok(removed > 0)
            });
            match result {
                Ok(retired) => retired,
                Err(error) => {
                    crate::slog_warn!(
                        "failed to retire already-reaped task {task_id}: source=bash_tasks error={error}"
                    );
                    return false;
                }
            }
        } else {
            false
        };
        let _ = self.remove_pending_completion(task_id);
        self.ack_persisted_watches_for_task(originating_session_id, task_id, true);
        if retired {
            crate::slog_warn!(
                "orphaned completion already reaped: task_id={task_id} reason=layout_missing source=bash_tasks"
            );
        }
        true
    }

    fn retire_rehydrated_orphaned_completion(
        &self,
        task: &Arc<BgTask>,
        binding_session_id: &str,
    ) -> Result<(), String> {
        let should_retire = task
            .lock_state()
            .map_err(|_| "background task lock poisoned".to_string())
            .map(|state| {
                state.metadata.status.is_terminal()
                    && !state.metadata.completion_delivered
                    && state.metadata.launching_identity.is_none()
                    && (self.should_retire_foreign_completion(&task.session_id, binding_session_id)
                        || !task.paths.dir.exists())
            })?;
        if !should_retire {
            return Ok(());
        }

        match task.set_completion_delivered(true, self) {
            Ok(()) => {
                let _ = self.remove_pending_completion(&task.task_id);
                self.ack_persisted_watches_for_task(&task.session_id, &task.task_id, true);
                crate::slog_info!(
                    "retired orphaned background completion: task_id={} originating_session={}",
                    task.task_id,
                    task.session_id
                );
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if self.retire_already_reaped_orphaned_completion(
                    &task.session_id,
                    &task.task_id,
                    task.db_harness.as_deref(),
                ) {
                    if let Ok(mut state) = task.lock_state() {
                        state.metadata.completion_delivered = true;
                    }
                }
            }
            Err(error) => {
                return Err(format!("failed to update completion delivery: {error}"));
            }
        }
        Ok(())
    }

    pub(super) fn replay_session_inner(
        &self,
        storage_dir: &Path,
        session_id: &str,
        project_root: Option<&Path>,
    ) -> Result<(), String> {
        let harness = self.db_harness_for_session(session_id);
        self.replay_session_in_harness(storage_dir, session_id, project_root, harness.as_deref())
    }

    pub(super) fn replay_session_in_harness(
        &self,
        storage_dir: &Path,
        session_id: &str,
        project_root: Option<&Path>,
        harness: Option<&str>,
    ) -> Result<(), String> {
        self.replay_session_batch(storage_dir, session_id, project_root, false, harness)
    }

    fn replay_session_batch(
        &self,
        storage_dir: &Path,
        session_id: &str,
        project_root: Option<&Path>,
        continuation: bool,
        harness: Option<&str>,
    ) -> Result<(), String> {
        // Held for the whole call: from here on this session's task directory is
        // being rewritten, and the persisted GC below sweeps the same storage
        // root from another thread. Tasks belonging to other sessions are
        // guarded as they are recovered, once the replay set is known.
        let mut recovering = vec![self.begin_session_recovery(storage_dir, session_id)];
        // Standalone NDJSON: every session for a project replays through the same
        // bridge, so replay unions this session into live delivery routes.
        // A daemon registry instead reads the installed-route snapshot.
        if !continuation {
            self.record_live_delivery_session(session_id);
            self.retire_orphaned_watch_tombstones(session_id)?;
            self.start_watchdog();
        }
        self.start_task_scope_cleanup(storage_dir);
        if !self.inner.persisted_gc_started.swap(true, Ordering::SeqCst) {
            // The persisted GC walks every session under the shared storage root
            // (liveness probes, row deletes, quarantines) and scales with the
            // machine's task history, not this session's. Replay runs before the
            // first request after configure, so keeping the GC inline made that
            // request wait on storage-wide housekeeping: 2.4 s on a warm box,
            // past the plugin's 5 s request timeout under load. Replay itself
            // needs only this project's rows, so the GC runs detached; a row it
            // would have deleted is at worst rehydrated as terminal and reaped
            // by the watchdog. Detaching it means it walks the same directories
            // this replay is rewriting, so the recovery guard above is what
            // keeps the two apart.
            self.request_persisted_gc(storage_dir);
        }

        let canonical_project = project_root.map(canonicalized_path);
        // Replay strategy: DB is the post-v0.27 source of truth. Disk
        // fallback handles pre-v0.27 tasks that haven't been migrated and
        // the cold-start `__default__` namespace (configure runs before any
        // user session exists, so plugin-init triggers a session-less DB
        // lookup that will be empty until a real session writes a task).
        //
        // We deliberately keep the empty-DB / empty-disk path silent — it's
        // the normal startup case and would otherwise fire on every configure
        // (see GitHub user report against v0.27.0). INFO-level logs only when
        // disk actually returned tasks (real migration signal); WARN when the
        // DB lookup itself errored.
        let database_replay = if continuation {
            None
        } else {
            self.replay_session_from_db(session_id, project_root, harness)
        };
        // A failed task-list query means every later acknowledgement lookup on
        // this pool would fail for the same reason. Remember that across the
        // batch so disk recovery does not repeat the failing read per task.
        let mut db_ack_lookup_unavailable = matches!(&database_replay, Some(Err(_)));
        // A project recovery can yield between disk batches. Store its card
        // database deadline on the cursor so resuming can't start a new wait.
        let project_database_deadline = |fallback| {
            let Some(project) = &canonical_project else {
                return fallback;
            };
            self.inner
                .project_replay_scan
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_mut()
                .filter(|cursor| {
                    cursor.storage_dir == storage_dir && &cursor.project_root == project
                })
                .map_or(fallback, |cursor| {
                    *cursor.secret_database_deadline.get_or_insert(fallback)
                })
        };
        let secret_database_deadline =
            project_database_deadline(Instant::now() + Duration::from_secs(10));
        let tasks = match database_replay {
            _ if continuation => {
                let batch = self.replay_session_from_disk_for_project(
                    storage_dir,
                    project_root.expect("project replay continuation requires a root"),
                    std::iter::empty(),
                    &HashSet::new(),
                    false,
                );
                if !batch.retry_deferred || !batch.tasks.is_empty() {
                    crate::slog_info!(
                        "replay merged {} disk tasks; scan {}: {}, examined {}",
                        batch.tasks.len(),
                        if batch.incomplete_reason.is_some() {
                            "incomplete"
                        } else {
                            "complete"
                        },
                        batch.incomplete_reason.unwrap_or("iterator exhausted"),
                        batch.examined
                    );
                }
                batch.tasks
            }
            Some(Ok(mut tasks)) if !tasks.is_empty() => {
                // A task can be written to its disk bundle while this registry
                // has no database pool. Preserve DB rows as authoritative for
                // matching IDs, but add replayable disk records omitted by the
                // query. Delivered terminal bundles are intentionally retired
                // from DB replay and must not be resurrected from disk.
                let mut seen = tasks
                    .iter()
                    .map(|task| (task.session_id.clone(), task.task_id.clone()))
                    .collect::<HashSet<_>>();
                let mut database_sessions = tasks
                    .iter()
                    .map(|task| task.session_id.clone())
                    .collect::<BTreeSet<_>>();
                database_sessions.remove(session_id);
                let mut disk_sessions = VecDeque::from([session_id.to_string()]);
                disk_sessions.extend(database_sessions);
                let database_tasks = tasks
                    .iter()
                    .map(|task| (task.session_id.clone(), task.task_id.clone()))
                    .collect::<HashSet<_>>();
                let disk_batch = if let Some(project_root) = project_root {
                    self.replay_session_from_disk_for_project(
                        storage_dir,
                        project_root,
                        disk_sessions,
                        &database_tasks,
                        false,
                    )
                } else {
                    let mut disk_tasks = Vec::new();
                    for disk_session in disk_sessions {
                        match self.replay_session_from_disk(storage_dir, &disk_session) {
                            Ok(session_tasks) => disk_tasks.extend(session_tasks),
                            Err(error) => crate::slog_warn!(
                                "bash task replay disk merge failed for session {disk_session}; retaining DB results: {error}"
                            ),
                        }
                    }
                    ProjectReplayDiskBatch {
                        tasks: disk_tasks,
                        examined: 0,
                        incomplete_reason: None,
                        retry_deferred: false,
                        #[cfg(test)]
                        bundle_reads: Vec::new(),
                    }
                };
                let mut merged = 0usize;
                for task in disk_batch.tasks {
                    if task.is_terminal() && task.completion_delivered {
                        continue;
                    }
                    let key = (task.session_id.clone(), task.task_id.clone());
                    if seen.insert(key) {
                        tasks.push(task);
                        merged = merged.saturating_add(1);
                    }
                }
                if let Some(reason) = disk_batch
                    .incomplete_reason
                    .filter(|_| !disk_batch.retry_deferred || merged > 0)
                {
                    crate::slog_info!(
                        "replay merged {merged} disk tasks; scan incomplete: {reason}, examined {}",
                        disk_batch.examined
                    );
                }
                tasks
            }
            Some(Ok(_)) => {
                let disk_tasks = match project_root {
                    Some(project_root) => {
                        let batch = self.replay_session_from_disk_for_project(
                            storage_dir,
                            project_root,
                            [session_id.to_string()],
                            &HashSet::new(),
                            false,
                        );
                        if let Some(reason) = batch
                            .incomplete_reason
                            .filter(|_| !batch.retry_deferred || !batch.tasks.is_empty())
                        {
                            crate::slog_info!(
                                "replay merged {} disk tasks; scan incomplete: {reason}, examined {}",
                                batch.tasks.len(),
                                batch.examined
                            );
                        }
                        batch.tasks
                    }
                    None => self.replay_session_from_disk(storage_dir, session_id)?,
                };
                if !disk_tasks.is_empty() {
                    crate::slog_info!(
                        "bash task replay: 0 in DB for session {}, {} from disk fallback",
                        session_id,
                        disk_tasks.len()
                    );
                }
                disk_tasks
            }
            Some(Err(error)) => {
                crate::slog_warn!(
                    "bash task replay DB lookup failed for session {}; falling back to disk without durable completion acknowledgements: {}",
                    session_id,
                    error
                );
                match project_root {
                    Some(project_root) => {
                        let batch = self.replay_session_from_disk_for_project(
                            storage_dir,
                            project_root,
                            [session_id.to_string()],
                            &HashSet::new(),
                            true,
                        );
                        if let Some(reason) = batch
                            .incomplete_reason
                            .filter(|_| !batch.retry_deferred || !batch.tasks.is_empty())
                        {
                            crate::slog_info!(
                                "replay merged {} disk tasks; scan incomplete: {reason}, examined {}",
                                batch.tasks.len(),
                                batch.examined
                            );
                        }
                        batch.tasks
                    }
                    None => self.replay_session_from_disk(storage_dir, session_id)?,
                }
            }
            None => {
                // DB pool unconfigured — common in tests + before harness is set.
                match project_root {
                    Some(project_root) => {
                        let batch = self.replay_session_from_disk_for_project(
                            storage_dir,
                            project_root,
                            [session_id.to_string()],
                            &HashSet::new(),
                            false,
                        );
                        if let Some(reason) = batch
                            .incomplete_reason
                            .filter(|_| !batch.retry_deferred || !batch.tasks.is_empty())
                        {
                            crate::slog_info!(
                                "replay merged {} disk tasks; scan incomplete: {reason}, examined {}",
                                batch.tasks.len(),
                                batch.examined
                            );
                        }
                        batch.tasks
                    }
                    None => self.replay_session_from_disk(storage_dir, session_id)?,
                }
            }
        };

        // A shared root can have records for several harnesses. Reject foreign
        // metadata before recovery guards, retirement or quarantine use this
        // replay's harness directory, including records found by disk fallback.
        let tasks = tasks
            .into_iter()
            .filter(|metadata| {
                harness.is_none_or(|harness| {
                    metadata
                        .harness
                        .as_deref()
                        .is_none_or(|owner| owner == harness)
                })
            })
            .collect::<Vec<_>>();

        // A project-scoped replay restores tasks from sessions other than the
        // one being bound, so guard those directories too before the loop
        // touches them.
        let mut guarded = HashSet::from([session_id.to_string()]);
        for metadata in &tasks {
            if guarded.insert(metadata.session_id.clone()) {
                recovering.push(self.begin_session_recovery(storage_dir, &metadata.session_id));
            }
        }

        let secret_database_deadline = project_database_deadline(secret_database_deadline);
        for mut metadata in tasks {
            if project_root.is_none() && metadata.session_id != session_id {
                continue;
            }
            if let Some(canonical_project) = canonical_project.as_deref() {
                let metadata_project = metadata.project_root.as_deref().map(canonicalized_path);
                if metadata_project.as_deref() != Some(canonical_project) {
                    continue;
                }
            }

            if validate_task_id(&metadata.task_id).is_err() {
                // Only the historical eight-hex form is safe to use as an artifact prefix.
                // A still-running process must keep its durable row and artifacts even when
                // this daemon can no longer rehydrate its identifier.
                let id = metadata.task_id.as_bytes();
                let old_id = id.len() == 13
                    && id.starts_with(b"bash-")
                    && id[5..].iter().all(|byte| byte.is_ascii_hexdigit());
                if !old_id || Self::persisted_task_process_is_alive(&metadata) {
                    crate::slog_warn!(
                        "ignoring persisted background task with invalid id {:?}: reason={}",
                        metadata.task_id,
                        if old_id {
                            "process_alive"
                        } else {
                            "unrecognized_id"
                        }
                    );
                    continue;
                }
                let session_dir = session_tasks_dir(storage_dir, &metadata.session_id);
                let prefix = format!("{}.", metadata.task_id);
                let cleanup = (|| -> std::io::Result<()> {
                    match fs::read_dir(&session_dir) {
                        Ok(entries) => {
                            for entry in entries {
                                let entry = entry?;
                                let name = entry.file_name();
                                if name == std::ffi::OsStr::new(&metadata.task_id)
                                    || name.to_str().is_some_and(|name| name.starts_with(&prefix))
                                {
                                    quarantine_invalid_entry(storage_dir, &session_dir, &name)?;
                                }
                            }
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                        Err(error) => return Err(error),
                    }
                    Ok(())
                })();
                if let Err(error) = cleanup {
                    crate::slog_warn!(
                        "failed to retire old-id background task {}: reason=bundle_cleanup_failed error={error}",
                        metadata.task_id
                    );
                    continue;
                }
                if let Some((harness, pool)) =
                    self.db_harness_and_pool_for_session(&metadata.session_id)
                {
                    let result =
                        with_task_db_fence(&metadata.session_id, &metadata.task_id, || {
                            pool.lock()
                                .map_err(|_| "database_lock_poisoned".to_string())
                                .and_then(|conn| {
                                    crate::db::bash_tasks::delete_bash_task(
                                        &conn,
                                        &harness,
                                        &metadata.session_id,
                                        &metadata.task_id,
                                    )
                                    .map_err(|error| error.to_string())
                                })
                        });
                    match result {
                        Ok(removed) if removed > 0 => crate::slog_warn!(
                            "retired old-id background task {}: reason=invalid_legacy_id",
                            metadata.task_id
                        ),
                        Ok(_) => {},
                        Err(error) => crate::slog_warn!(
                            "failed to retire old-id background task {}: reason=row_delete_failed error={error}",
                            metadata.task_id
                        ),
                    }
                }
                continue;
            }
            // Another session in this daemon may bind the same project. Keep the
            // authoritative child handle and pinned artifact handles already in memory;
            // replacing them with a disk-only replay would orphan control of a live task.
            if self.compact_task(&metadata.task_id).is_some() {
                // Already delivered, so there is no completion to retire.
                continue;
            }
            if let Some(task) = self.task(&metadata.task_id) {
                self.retire_rehydrated_orphaned_completion(&task, session_id)?;
                continue;
            }
            let session_dir = session_tasks_dir(storage_dir, &metadata.session_id);
            let resolved = match retry_replay_after_metadata_replacement(
                &metadata.session_id,
                &metadata.task_id,
                || resolve_task_layout(&session_dir, &metadata.task_id),
            ) {
                Ok(task) => task,
                Err(error) => {
                    if skip_unread_task(&metadata.task_id, "replay", &error) {
                        continue;
                    }
                    if Self::persisted_task_process_is_alive(&metadata)
                        || self.db_has_live_process_for_task(&metadata.task_id)
                    {
                        crate::slog_warn!(
                            "refusing to quarantine unresolved live background task {}: {error}",
                            metadata.task_id
                        );
                        continue;
                    }
                    if error.kind() == std::io::ErrorKind::NotFound
                        && replay_task_layout_is_absent(&session_dir, &metadata.task_id)
                    {
                        // An unfinished task's row can land before its layout.
                        // A terminal row already records the launch's outcome.
                        if !metadata.is_terminal()
                            && unix_millis().saturating_sub(metadata.started_at) < 5 * 60 * 1000
                        {
                            crate::slog_warn!(
                                "deferring background task {} during replay: reason=pending_initial_record",
                                metadata.task_id
                            );
                            continue;
                        }
                        self.retire_already_reaped_orphaned_completion(
                            &metadata.session_id,
                            &metadata.task_id,
                            metadata.harness.as_deref(),
                        );
                        continue;
                    }
                    crate::slog_warn!(
                        "quarantining unresolved background task {}: reason={} error={error}",
                        metadata.task_id,
                        replay_record_reason(&error)
                    );
                    if let Err(quarantine_error) = quarantine_task_layout(
                        storage_dir,
                        &session_dir,
                        &metadata.task_id,
                        replay_record_reason(&error),
                    ) {
                        crate::slog_warn!(
                            "failed to quarantine unresolved background task {} during replay after layout error ({error}): {quarantine_error}",
                            metadata.task_id
                        );
                    }
                    continue;
                }
            };
            match retry_replay_after_metadata_replacement(
                &metadata.session_id,
                &metadata.task_id,
                || read_task_at(&resolved),
            ) {
                Ok(disk)
                    if harness.is_some_and(|harness| {
                        disk.harness
                            .as_deref()
                            .is_some_and(|owner| owner != harness)
                    }) =>
                {
                    continue
                }
                Ok(disk)
                    if disk.task_id == metadata.task_id
                        && disk.session_id == metadata.session_id =>
                {
                    // JSON is written before the database mirror. Read the
                    // first helper-loss time from either record so a stale DB
                    // row cannot replace it with a later restart time.
                    let secret_helpers_lost_at = (metadata.started_at == disk.started_at)
                        .then(|| {
                            metadata
                                .secret_helpers_lost_at
                                .into_iter()
                                .chain(disk.secret_helpers_lost_at)
                                .min()
                        })
                        .flatten();
                    // Output, cursor and direct terminal acknowledgement can
                    // commit to the task file before its database mirror.
                    if (disk.is_terminal()
                        && disk.completion_delivered
                        && !metadata.completion_delivered)
                        || disk.remote.is_some()
                        || disk.local_fallback_started
                        || metadata.remote.is_some()
                        || (metadata.status == BgTaskStatus::Starting
                            && disk.started_at == metadata.started_at
                            && disk.harness == metadata.harness
                            && (disk.child_pid.is_some() || disk.pgid.is_some()))
                    {
                        metadata = disk;
                    }
                    if secret_helpers_lost_at.is_some() {
                        metadata.secret_helpers_lost_at = secret_helpers_lost_at;
                    }
                }
                Err(error) if skip_unread_task(&metadata.task_id, "replay", &error) => continue,
                Ok(_) | Err(_) => {
                    if Self::persisted_task_process_is_alive(&metadata) {
                        crate::slog_warn!(
                            "refusing to quarantine mismatched live background task {}",
                            metadata.task_id
                        );
                        continue;
                    }
                    if let Err(error) = quarantine_task_layout(
                        storage_dir,
                        &session_dir,
                        &metadata.task_id,
                        "mismatch",
                    ) {
                        crate::slog_warn!(
                            "failed to quarantine mismatched background task {} during replay: {error}",
                            metadata.task_id
                        );
                    }
                    continue;
                }
            }
            self.rehydrate_resolved_task_with_db_ack_state(
                metadata,
                resolved.paths,
                session_id,
                Self::persisted_task_process_is_alive,
                &mut db_ack_lookup_unavailable,
                secret_database_deadline,
            )?;
        }

        // Every recovery write for this replay has landed; release the
        // directories so the sweep can judge them as settled storage.
        drop(recovering);
        #[cfg(all(target_os = "linux", feature = "test-hooks"))]
        if !continuation {
            replay_liveness::test_hook::after_replay(self, storage_dir);
        }
        Ok(())
    }

    /// Recover only the requested task when a watch arrives before configure's
    /// deferred session replay. The lookup is confined to the route's storage
    /// namespace and session directory: it never scans other sessions or uses
    /// the project-wide relaxed status fallback.
    pub fn recover_watch_task(
        &self,
        storage_dir: &Path,
        session_id: &str,
        task_id: &str,
        project_root: Option<&Path>,
        harness: Option<&str>,
    ) -> Result<(), String> {
        self.recover_task_if(
            storage_dir,
            session_id,
            task_id,
            project_root,
            harness,
            |_| true,
        )
    }

    /// Restore one task that the running scan of saved folders may not have
    /// reached, so that its session does not read that it doesn't exist. Leaves
    /// out what the scan leaves out: tasks whose result was delivered.
    /// Returns whether the task may now be known.
    pub fn recover_task_ahead_of_scan(
        &self,
        storage_dir: &Path,
        session_id: &str,
        task_id: &str,
        project_root: &Path,
        harness: Option<&str>,
    ) -> bool {
        self.project_replay_pending(storage_dir, project_root)
            && self
                .recover_task_if(
                    storage_dir,
                    session_id,
                    task_id,
                    Some(project_root),
                    harness,
                    |metadata| !(metadata.is_terminal() && metadata.completion_delivered),
                )
                .is_ok()
    }

    /// Restore an explicitly requested task before an owning session kills it.
    /// Delivered terminals are omitted by project replay, but may still name
    /// a runner job whose outcome is unknown.
    pub fn recover_kill_task(
        &self,
        storage_dir: &Path,
        session_id: &str,
        task_id: &str,
        project_root: &Path,
        harness: Option<&str>,
        scope: Option<&subc_protocol::scope::ScopeStamp>,
    ) -> Result<(), String> {
        self.recover_task_if(
            storage_dir,
            session_id,
            task_id,
            Some(project_root),
            harness,
            |metadata| match metadata.lifecycle_scope() {
                None => true,
                // A newer epoch rebinds the same scope after a restart; it does
                // not give another scope or an older binding control of the job.
                Some(saved) => scope.is_some_and(|current| {
                    current.owner == saved.owner
                        && current.scope_ref == saved.scope_ref
                        && current.scope_epoch >= saved.scope_epoch
                }),
            },
        )
    }

    fn recover_task_if(
        &self,
        storage_dir: &Path,
        session_id: &str,
        task_id: &str,
        project_root: Option<&Path>,
        harness: Option<&str>,
        accept: impl FnOnce(&PersistedTask) -> bool,
    ) -> Result<(), String> {
        if validate_task_id(task_id).is_err() || self.holds_registered_task(task_id) {
            return Ok(());
        }
        let _recovering = self.begin_session_recovery(storage_dir, session_id);
        let session_dir = session_tasks_dir(storage_dir, session_id);
        let resolved = match retry_replay_after_metadata_replacement(session_id, task_id, || {
            resolve_task_layout(&session_dir, task_id)
        }) {
            Ok(resolved) => resolved,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("background task record could not be read: {error}")),
        };
        let metadata = retry_replay_after_metadata_replacement(session_id, task_id, || {
            read_task_at(&resolved)
        })
        .map_err(|error| error.to_string())?;
        if metadata.task_id != task_id
            || metadata.session_id != session_id
            || metadata
                .harness
                .as_deref()
                .is_some_and(|owner| Some(owner) != harness)
            || project_root.is_some_and(|project| {
                metadata.project_root.as_deref().map(canonicalized_path)
                    != Some(canonicalized_path(project))
            })
            || !accept(&metadata)
        {
            return Ok(());
        }
        self.rehydrate_resolved_task(metadata, resolved.paths, session_id)?;
        self.start_watchdog();
        Ok(())
    }

    /// Apply the same restart rules to a single-task watch recovery and the
    /// configure replay, including exit markers, lost PTYs and dead processes.
    pub(super) fn rehydrate_resolved_task(
        &self,
        metadata: PersistedTask,
        paths: TaskPaths,
        session_id: &str,
    ) -> Result<(), String> {
        self.rehydrate_resolved_task_with_process_probe(
            metadata,
            paths,
            session_id,
            Self::persisted_task_process_is_alive,
        )
    }

    pub(super) fn rehydrate_resolved_task_with_process_probe(
        &self,
        metadata: PersistedTask,
        paths: TaskPaths,
        session_id: &str,
        process_is_alive: impl FnOnce(&PersistedTask) -> bool,
    ) -> Result<(), String> {
        let mut db_ack_lookup_unavailable = false;
        self.rehydrate_resolved_task_with_db_ack_state(
            metadata,
            paths,
            session_id,
            process_is_alive,
            &mut db_ack_lookup_unavailable,
            Instant::now() + Duration::from_secs(10),
        )
    }

    fn rehydrate_resolved_task_with_db_ack_state(
        &self,
        mut metadata: PersistedTask,
        paths: TaskPaths,
        session_id: &str,
        process_is_alive: impl FnOnce(&PersistedTask) -> bool,
        db_ack_lookup_unavailable: &mut bool,
        secret_database_deadline: Instant,
    ) -> Result<(), String> {
        if replay_liveness::has_live_launch_owner(&metadata) {
            return Ok(());
        }
        if !metadata.is_terminal() {
            metadata.outlived_launcher = true;
        }
        #[cfg(unix)]
        if metadata.detached_output && metadata.session_id == session_id {
            self.inner.local_secret_masks.claim_restart_preview(
                session_id,
                &paths.control_dir,
                || super::super::detached_output::claim_preview(&metadata, &paths),
            );
        }
        // Disk fallback and remote checkpoints can replace the DB metadata.
        // A foreign ack only changes the durable column, so reconcile it
        // before any recovery write or completion enqueue uses the snapshot.
        // If the database lookup fails, keep the acknowledgement state stored with
        // the task on disk. This may enqueue the completion again, but it is safer
        // than abandoning this task or the remaining tasks.
        if !*db_ack_lookup_unavailable {
            if let Some((harness, pool)) =
                self.db_harness_and_pool_for_session(&metadata.session_id)
            {
                let harness = metadata.harness.clone().unwrap_or(harness);
                let lookup = match pool.lock() {
                    Ok(conn) => crate::db::bash_tasks::get_bash_task(
                        &conn,
                        &harness,
                        &metadata.session_id,
                        &metadata.task_id,
                    )
                    .map_err(|error| error.to_string()),
                    Err(_) => Err("db mutex poisoned".to_string()),
                };
                match lookup {
                    Ok(Some(row)) => {
                        let checkpoint_ack = promotion::reconcile_completion(&mut metadata, &row);
                        if checkpoint_ack {
                            // Checkpoint only the authoritative acknowledgement,
                            // not this potentially older recovery snapshot. The
                            // next project replay can then skip the terminal row.
                            let result =
                                with_task_db_fence(&metadata.session_id, &metadata.task_id, || {
                                    let conn =
                                        pool.lock().map_err(|_| "db mutex poisoned".to_string())?;
                                    crate::db::bash_tasks::checkpoint_bash_task_acknowledgement(
                                        &conn,
                                        &harness,
                                        &metadata.session_id,
                                        &metadata.task_id,
                                    )
                                    .map_err(|error| error.to_string())
                                });
                            if let Err(error) = result {
                                crate::slog_warn!(
                                    "bash task replay could not checkpoint acknowledgement for {}: {error}",
                                    metadata.task_id
                                );
                            }
                        }
                    }
                    Ok(None) => {}
                    Err(error) => {
                        *db_ack_lookup_unavailable = true;
                        crate::slog_warn!(
                            "bash task replay completion acknowledgement lookup failed for session {}; keeping disk task state and skipping remaining database reads in this batch: {error}",
                            metadata.session_id
                        );
                    }
                }
            }
        }
        #[cfg(unix)]
        if super::program_starts::restore_door_results(&mut metadata, &paths) {
            if let Err(error) = self.persist_task(&paths, &metadata) {
                tracing::warn!(error = %error, "the recovered results of started programs could not be saved");
            }
        }
        if metadata.remote.is_some() && metadata.is_terminal() {
            remote::persist_terminal_artifacts(&paths, &mut metadata);
            self.persist_task(&paths, &metadata)
                .map_err(|error| error.to_string())?;
        }
        if metadata.remote.is_some() && !metadata.is_terminal() {
            return self.restore_claimed_remote_task(metadata, paths, false);
        }
        // A finished remote task can still owe its runner a cancellation (an
        // owner pause marks the task finished before its worker sends it).
        // Its worker is started once the task is registered below.
        let owed_cancel =
            remote::needs_terminal_recovery(&metadata).then(|| metadata.task_id.clone());
        // A saved folder grant this command's sandbox holds may have been
        // revoked while AFT was down, when no revoke could see the command.
        let folder_check = metadata
            .folder_grants
            .is_some()
            .then(|| (metadata.task_id.clone(), metadata.session_id.clone()));
        self.await_foreign_kill(&metadata);
        // Lets a test start another registry's kill after the check above.
        #[cfg(test)]
        wait_on_kill_signal_gate_for_test(&format!("{}:before-exit-probe", metadata.task_id));
        let (marker, process_alive, memory_reason) =
            self.replay_exit_observation(&mut metadata, &paths, process_is_alive);
        #[cfg(unix)]
        super::program_starts::recover_door_starts(&metadata, &paths);
        #[cfg(unix)]
        if metadata.is_terminal() || marker.is_some() || !process_alive {
            let door_stop = self.terminate_door_starts(&paths, "replayed_task_door_cleanup");
            if let Some(root) = door_stop.root {
                metadata.sudo_refusal = Some(root);
            }
        }
        #[cfg(unix)]
        let awaiting_reader = !metadata.is_terminal()
            && !super::super::detached_output::replay_status(&mut metadata, &paths);
        #[cfg(not(unix))]
        let awaiting_reader = false;
        match metadata.status {
            // While output is still arriving, keep the task in the watchdog
            // even if its exit marker is already on disk.
            BgTaskStatus::Starting | BgTaskStatus::Running | BgTaskStatus::Killing
                if memory_reason.is_none()
                    && ((metadata.detached_output && marker.is_some())
                        || (awaiting_reader && !process_alive)) =>
            {
                self.insert_rehydrated_task(metadata, paths, true)?;
            }
            BgTaskStatus::Starting => {
                let completion_was_delivered = metadata.completion_delivered;
                metadata = scope_runtime::replay_starting_metadata(
                    metadata,
                    &paths,
                    marker,
                    process_alive,
                    memory_reason,
                );
                metadata.completion_delivered |= completion_was_delivered;
                self.recover_secret_helpers(&mut metadata, &paths, secret_database_deadline);
                let _ = self.persist_task(&paths, &metadata);
                self.enqueue_replay_completion_if_needed(&mut metadata, &paths, session_id)?;
                self.insert_rehydrated_task(metadata, paths, true)?;
            }
            BgTaskStatus::Running | BgTaskStatus::Killing => {
                if metadata.mode == BgMode::Pty {
                    if let Some(marker) = marker {
                        let completion_was_delivered = metadata.completion_delivered;
                        metadata = scope_runtime::replay_terminal_metadata(
                            metadata,
                            &paths,
                            marker,
                            None,
                            memory_reason,
                        );
                        metadata.completion_delivered |= completion_was_delivered;
                        let _ = self.persist_task(&paths, &metadata);
                        self.enqueue_replay_completion_if_needed(
                            &mut metadata,
                            &paths,
                            session_id,
                        )?;
                        self.insert_rehydrated_task(metadata, paths, true)?;
                    } else if metadata.status.is_terminal() {
                        self.insert_rehydrated_task(metadata, paths, true)?;
                    } else {
                        let completion_was_delivered = metadata.completion_delivered;
                        verified_kill::settle_unattached_pty(self, &mut metadata, &paths);
                        metadata.completion_delivered |= completion_was_delivered;
                        let _ = self.persist_task(&paths, &metadata);
                        self.enqueue_replay_completion_if_needed(
                            &mut metadata,
                            &paths,
                            session_id,
                        )?;
                        self.insert_rehydrated_task(metadata, paths, true)?;
                    }
                } else if let Some(marker) = marker {
                    let reason = (metadata.status == BgTaskStatus::Killing
                        && !metadata.has_committed_helper_timeout())
                    .then(|| "recovered from inconsistent killing state on replay".to_string());
                    if reason.is_some() {
                        crate::slog_warn!("background task {} had killing state with exit marker; preferring marker",
                            metadata.task_id);
                    }
                    let completion_was_delivered = metadata.completion_delivered;
                    metadata = scope_runtime::replay_terminal_metadata(
                        metadata,
                        &paths,
                        marker,
                        reason,
                        memory_reason,
                    );
                    metadata.completion_delivered |= completion_was_delivered;
                    let _ = self.persist_task(&paths, &metadata);
                    self.enqueue_replay_completion_if_needed(&mut metadata, &paths, session_id)?;
                    self.insert_rehydrated_task(metadata, paths, true)?;
                } else if metadata.status == BgTaskStatus::Killing {
                    // Killing records intent, not proof that the daemon sent a
                    // signal. Finish that work before publishing its outcome.
                    let completion_was_delivered = metadata.completion_delivered;
                    self.resume_replay_kill(
                        &mut metadata,
                        &paths,
                        "recovered from inconsistent killing state on replay",
                    );
                    metadata.completion_delivered |= completion_was_delivered;
                    let _ = self.persist_task(&paths, &metadata);
                    self.enqueue_replay_completion_if_needed(&mut metadata, &paths, session_id)?;
                    self.insert_rehydrated_task(metadata, paths, true)?;
                } else if process_alive {
                    if self.recover_secret_helpers(&mut metadata, &paths, secret_database_deadline)
                    {
                        // Keep the first adoption time even if AFT restarts
                        // again before the command writes its exit marker.
                        if let Err(error) = self.persist_task(&paths, &metadata) {
                            tracing::warn!(
                                task_id = %metadata.task_id,
                                error = %error,
                                "could not save that a command lost its sign-ins"
                            );
                        }
                    }
                    self.insert_rehydrated_task(metadata, paths, true)?;
                } else {
                    let completion_was_delivered = metadata.completion_delivered;
                    metadata.mark_terminal(
                        BgTaskStatus::FateUnknown,
                        None,
                        Some(restart_fate_unknown_reason(&metadata, &paths)),
                    );
                    super::super::persistence::persist_terminal_exit(&paths, &mut metadata);
                    metadata.completion_delivered |= completion_was_delivered;
                    let _ = self.persist_task(&paths, &metadata);
                    self.enqueue_replay_completion_if_needed(&mut metadata, &paths, session_id)?;
                    self.insert_rehydrated_task(metadata, paths, true)?;
                }
            }
            _ if metadata.status.is_terminal() => {
                // Borrow `paths` for the completion enqueue BEFORE
                // `insert_rehydrated_task` consumes it. The completion
                // helper only reads from `paths` (stdout/stderr/exit) to
                // reconstruct a tail preview, so it must see the same
                // paths the rehydrated task will own.
                self.enqueue_replay_completion_if_needed(&mut metadata, &paths, session_id)?;
                self.insert_rehydrated_task(metadata, paths, true)?;
            }
            _ => {}
        }
        if let Some(task_id) = owed_cancel {
            if !self.hold_remote_worker(&task_id) {
                self.resume_remote_task(&task_id)?;
            }
        }
        if let Some((task_id, session)) = folder_check {
            self.stop_if_folder_grant_revoked(&task_id, &session, self.grant_db());
        }
        Ok(())
    }

    fn recover_secret_helpers(
        &self,
        metadata: &mut PersistedTask,
        paths: &TaskPaths,
        database_deadline: Instant,
    ) -> bool {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.defer_secret_recovery(metadata) {
            return false;
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.continue_secret_proxy(metadata, paths, database_deadline)
            || self.inner.saved_task_recovery.load(Ordering::Acquire)
            || self.inner.shutdown.load(Ordering::Acquire)
        {
            return false;
        }
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let _ = (paths, database_deadline);
        metadata.record_secret_helper_loss()
    }

    /// Another registry in this process may be killing this saved command:
    /// after a restart, a session stop recovers it into a private registry
    /// while startup recovery or a project bind replays it here. The command
    /// dies at that kill's signal, before the kill writes its exit marker, so
    /// observing it now would record a stopped command's outcome as unknown.
    /// Wait, bounded like any reader of a kill in flight, for the kill to
    /// write its outcome first. Replay checks before observing the command and
    /// again once it finds the command gone without a marker, since a kill can
    /// start between the two.
    pub(super) fn await_foreign_kill(&self, metadata: &PersistedTask) {
        if metadata.remote.is_some()
            || !matches!(
                metadata.status,
                BgTaskStatus::Starting | BgTaskStatus::Running | BgTaskStatus::Killing
            )
        {
            return;
        }
        let Some(order) = DbWriteOrder::lookup(&metadata.session_id, &metadata.task_id) else {
            return;
        };
        if !order.kill_in_flight() {
            return;
        }
        #[cfg(test)]
        wait_on_kill_signal_gate_for_test(&format!("{}:awaiting-foreign-kill", metadata.task_id));
        order.wait_for_kills(KILL_IN_FLIGHT_WAIT);
    }

    pub(super) fn replay_session_from_db(
        &self,
        session_id: &str,
        project_root: Option<&Path>,
        harness: Option<&str>,
    ) -> Option<Result<Vec<PersistedTask>, String>> {
        let pool = self
            .inner
            .db_pool
            .read()
            .ok()
            .and_then(|slot| slot.clone())?;
        let harness = harness?;
        let conn = match pool.lock() {
            Ok(conn) => conn,
            Err(_) => return Some(Err("db mutex poisoned".to_string())),
        };
        let rows = if let Some(project_root) = project_root {
            let project_key = crate::path_identity::project_scope_key(project_root);
            // Resolve only rows owned by the harness whose task directory this
            // replay scans. A different harness's missing path is not a lost task.
            crate::db::bash_tasks::list_replayable_bash_tasks_for_project(
                &conn,
                harness,
                &project_key,
            )
        } else {
            crate::db::bash_tasks::list_bash_tasks_for_session(&conn, harness, session_id)
        };
        Some(
            rows.map(|rows| rows.into_iter().map(PersistedTask::from).collect())
                .map_err(|error| error.to_string()),
        )
    }

    pub(super) fn replay_session_from_disk(
        &self,
        storage_dir: &Path,
        session_id: &str,
    ) -> Result<Vec<PersistedTask>, String> {
        let dir = session_tasks_dir(storage_dir, session_id);
        if !dir.exists() {
            return Ok(Vec::new());
        }

        let (task_ids, invalid_entries) = discover_task_ids(&dir)
            .map_err(|error| format!("failed to discover background task layouts: {error}"))?;
        for entry in invalid_entries {
            if let Err(error) = quarantine_invalid_entry(storage_dir, &dir, &entry) {
                crate::slog_warn!(
                    "failed to quarantine invalid background task entry during replay: {error}"
                );
            }
        }

        let mut tasks = Vec::new();
        for task_id in task_ids {
            let task = match retry_replay_after_metadata_replacement(session_id, &task_id, || {
                resolve_task_layout(&dir, &task_id)
            }) {
                Ok(task) => task,
                Err(error)
                    if error.kind() == std::io::ErrorKind::NotFound
                        && uninitialized_layout_is_recent(
                            &dir,
                            &task_id,
                            Duration::from_secs(5 * 60),
                        )
                        .unwrap_or(false) =>
                {
                    crate::slog_warn!("deferring background task {task_id} during replay: reason=pending_initial_record");
                    continue;
                }
                Err(error) => {
                    if skip_unread_task(&task_id, "disk replay", &error) {
                        continue;
                    }
                    if self.db_has_live_process_for_task(&task_id) {
                        crate::slog_warn!(
                            "refusing to quarantine unresolved live background task {task_id} during replay: {error}"
                        );
                        continue;
                    }
                    crate::slog_warn!(
                        "quarantining unresolved background task {task_id} during replay: reason={} error={error}", replay_record_reason(&error)
                    );
                    if let Err(quarantine_error) = quarantine_task_layout(
                        storage_dir,
                        &dir,
                        &task_id,
                        replay_record_reason(&error),
                    ) {
                        crate::slog_warn!(
                            "failed to quarantine unresolved background task {task_id} during replay after layout error ({error}): {quarantine_error}"
                        );
                    }
                    continue;
                }
            };
            match retry_replay_after_metadata_replacement(session_id, &task_id, || {
                read_task_at(&task)
            }) {
                Ok(metadata) if metadata.session_id == session_id => tasks.push(metadata),
                Ok(_) => {
                    crate::slog_warn!(
                        "quarantining background task {task_id} with mismatched session metadata"
                    );
                    if let Err(error) =
                        quarantine_task_layout(storage_dir, &dir, &task_id, "mismatch")
                    {
                        crate::slog_warn!(
                            "failed to quarantine background task {task_id} with mismatched session metadata during replay: {error}"
                        );
                    }
                }
                Err(error) => {
                    if skip_unread_task(&task_id, "disk replay", &error) {
                        continue;
                    }
                    if self.db_has_live_process_for_task(&task_id) {
                        crate::slog_warn!(
                            "refusing to quarantine unreadable live background task {task_id} during replay: {error}"
                        );
                        continue;
                    }
                    crate::slog_warn!(
                        "quarantining invalid background task metadata {task_id} during replay: reason={} error={error}", replay_record_reason(&error)
                    );
                    if let Err(quarantine_error) = quarantine_task_layout(
                        storage_dir,
                        &dir,
                        &task_id,
                        replay_record_reason(&error),
                    ) {
                        crate::slog_warn!(
                            "failed to quarantine invalid background task metadata {task_id} during replay after read error ({error}): {quarantine_error}"
                        );
                    }
                }
            }
        }
        Ok(tasks)
    }

    /// Which of `task_ids` have a row, and the state of the rows they were
    /// found in. `None` in place of the names when no row changed since `known`,
    /// so there was nothing to ask.
    pub(super) fn replay_recorded_task_ids(
        &self,
        session_id: &str,
        task_ids: &[String],
        known: Option<replay_memo::RowStamp>,
    ) -> Result<(replay_memo::RowStamp, Option<HashSet<String>>), &'static str> {
        let pool = self
            .inner
            .db_pool
            .read()
            .ok()
            .and_then(|slot| slot.clone())
            .ok_or("task database unavailable")?;
        let conn = pool.lock().map_err(|_| "task database unavailable")?;
        (|| {
            let rows = replay_memo::RowStamp::read(&pool, &conn)?;
            if known == Some(rows) {
                return Ok((rows, None));
            }
            #[cfg(test)]
            self.inner
                .project_replay_names_asked
                .fetch_add(task_ids.len(), Ordering::Relaxed);
            let found = crate::db::bash_tasks::recorded_task_ids(&conn, session_id, task_ids)?;
            Ok((rows, Some(found)))
        })()
        .map_err(|error: rusqlite::Error| {
            crate::slog_warn!("bash replay ownership lookup failed for {session_id}: {error}");
            "task database ownership lookup failed"
        })
    }

    /// Sort the names a scan has listed into those with a row, which need no
    /// more work, and those whose record has to be read.
    fn look_up_listed_tasks(
        &self,
        scan: &mut ProjectReplaySessionScan,
        database_replay_failed: bool,
        incomplete_reason: &mut Option<&'static str>,
    ) {
        let names = std::mem::take(&mut scan.unasked);
        if database_replay_failed {
            scan.unrecorded.extend(names);
            return;
        }
        match self.replay_recorded_task_ids(&scan.session_id, &names, None) {
            Ok((rows, found)) => {
                scan.rows.get_or_insert(rows);
                let found = found.unwrap_or_default();
                scan.unrecorded
                    .extend(names.into_iter().filter(|id| !found.contains(id)));
            }
            Err(reason) => {
                *incomplete_reason = Some(reason);
                scan.memo_stamp = None;
                scan.unrecorded.extend(names);
            }
        }
    }

    pub(super) fn record_replay_discovery(
        &self,
        metadata: &PersistedTask,
        paths: &TaskPaths,
    ) -> Result<(), &'static str> {
        let (harness, pool) = self
            .db_harness_and_pool_for_session(&metadata.session_id)
            .ok_or("task database unavailable")?;
        let result = with_task_db_fence(&metadata.session_id, &metadata.task_id, || {
            let harness = metadata.harness.as_deref().unwrap_or(&harness);
            let row = metadata
                .to_bash_task_row(harness, paths)
                .map_err(|error| error.to_string())?;
            let conn = pool.lock().map_err(|_| "db mutex poisoned".to_string())?;
            crate::db::bash_tasks::insert_bash_task_if_missing(&conn, &row)
                .map_err(|error| error.to_string())
        });
        result.map_err(|error| {
            crate::slog_warn!(
                "bash replay could not record disk task {}: {error}",
                metadata.task_id
            );
            "disk task database recording failed"
        })
    }

    pub(super) fn replay_session_from_disk_for_project(
        &self,
        storage_dir: &Path,
        project_root: &Path,
        sessions: impl IntoIterator<Item = String>,
        database_tasks: &HashSet<(String, String)>,
        database_replay_failed: bool,
    ) -> ProjectReplayDiskBatch {
        let project_root = canonicalized_path(project_root);
        // Session directory names are hashed, and one session can contain tasks
        // from several projects. DB rows identify project sessions before the
        // walk; the current route session is included for disk-only task rows.
        let (entry_budget, time_budget) = {
            #[cfg(any(test, feature = "test-support"))]
            if let Some(limits) = *self
                .inner
                .project_replay_scan_budget_for_test
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
            {
                limits
            } else {
                (
                    PROJECT_REPLAY_SCAN_ENTRY_BUDGET,
                    PROJECT_REPLAY_SCAN_TIME_BUDGET,
                )
            }
            #[cfg(not(any(test, feature = "test-support")))]
            {
                (
                    PROJECT_REPLAY_SCAN_ENTRY_BUDGET,
                    PROJECT_REPLAY_SCAN_TIME_BUDGET,
                )
            }
        };
        #[cfg(feature = "test-timing-hooks")]
        let entry_budget = std::env::var("AFT_TEST_BASH_REPLAY_SCAN_ENTRY_BUDGET")
            .ok()
            .map(|value| value.parse().expect("replay scan entry budget"))
            .unwrap_or(entry_budget);
        let entry_budget = entry_budget.max(1);
        let mut scan_slot = self
            .inner
            .project_replay_scan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if scan_slot.as_ref().is_none_or(|cursor| {
            cursor.storage_dir != storage_dir || cursor.project_root != project_root
        }) {
            *scan_slot = Some(ProjectReplayScanCursor::new(storage_dir, &project_root));
        }
        let cursor = scan_slot.as_mut().expect("project replay cursor installed");
        let mut memo = self
            .inner
            .project_replay_memo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cursor.enqueue_sessions(sessions);
        // Continuations do not repeat the project query. Keep its exclusions
        // until the saved directory iterator is exhausted.
        cursor.database_tasks.extend(database_tasks.iter().cloned());
        cursor.database_replay_failed |= database_replay_failed;
        if cursor.database_replay_failed {
            // A failed row query may still leave ID-only lookups working.
            // Those IDs cannot exclude files needed for disk recovery.
            cursor.database_incomplete_reason = Some("project database replay failed");
            cursor.database_tasks.clear();
            if let Some(current) = cursor.current.as_mut() {
                current.memo_stamp = None;
            }
        }

        let started = Instant::now();
        let mut examined = 0usize;
        let mut tasks = Vec::new();
        let mut incomplete_reason = None;
        #[cfg(test)]
        let mut bundle_reads = Vec::new();
        loop {
            if cursor.current.is_none() && cursor.sessions.is_empty() {
                break;
            }
            if started.elapsed() >= time_budget {
                incomplete_reason = Some(if examined >= entry_budget {
                    "entry budget"
                } else {
                    "time budget"
                });
                break;
            }
            // Every entry a batch lists is also looked up and, if its row is
            // missing, read in that batch, as long as its time lasts.
            let listed = cursor.current.as_mut().and_then(|current| {
                let group_ready = current.entries_done
                    || current.unasked.len() >= PROJECT_REPLAY_LOOKUP_GROUP
                    || examined >= entry_budget;
                if group_ready && !current.unasked.is_empty() {
                    self.look_up_listed_tasks(
                        current,
                        cursor.database_replay_failed,
                        &mut cursor.database_incomplete_reason,
                    );
                }
                let task_id = current.unrecorded.pop_front()?;
                Some((
                    current.session_id.clone(),
                    current.session_dir.clone(),
                    task_id,
                ))
            });
            let Some((session_id, session_dir, task_id)) = listed else {
                if cursor
                    .current
                    .as_ref()
                    .is_some_and(|current| current.entries_done)
                {
                    let current = cursor.current.take().expect("finished replay session");
                    cursor.failures.remove(&current.session_id);
                    // Without a lookup there were no names to find a row for.
                    if let (Some(stamp), Some(rows)) = (current.memo_stamp, current.rows) {
                        if replay_memo::DirectoryStamp::read(&current.session_dir) == Some(stamp) {
                            memo.remember(current.session_dir, stamp, rows, current.seen_task_ids);
                        }
                    }
                    continue;
                }
                if examined >= entry_budget {
                    incomplete_reason = Some("entry budget");
                    break;
                }
                if cursor.current.is_none() {
                    let session_id = cursor.sessions.pop_front().expect("pending session");
                    examined = examined.saturating_add(1);
                    #[cfg(any(test, feature = "test-support"))]
                    {
                        cursor.total_examined = cursor.total_examined.saturating_add(1);
                    }
                    let session_dir = session_tasks_dir(storage_dir, &session_id);
                    let stamp = if cursor.database_replay_failed {
                        None
                    } else {
                        replay_memo::DirectoryStamp::read(&session_dir)
                            .filter(|stamp| stamp.is_settled())
                    };
                    if let Some(scan) = stamp.and_then(|stamp| memo.lookup(&session_dir, stamp)) {
                        // A row could have been removed since the last scan without
                        // touching the directory. Reuse only coverage that still exists.
                        let covered = self
                            .replay_recorded_task_ids(&session_id, &scan.task_ids, Some(scan.rows))
                            .is_ok_and(|(rows, found)| {
                                let covered = found.is_none_or(|found| {
                                    scan.task_ids.iter().all(|id| found.contains(id))
                                });
                                if covered {
                                    scan.rows = rows;
                                }
                                covered
                            });
                        if covered {
                            cursor.failures.remove(&session_id);
                            continue;
                        }
                    }
                    match fs::read_dir(&session_dir) {
                        Ok(entries) => {
                            cursor.current = Some(ProjectReplaySessionScan {
                                session_id,
                                session_dir,
                                entries,
                                entries_done: false,
                                seen_task_ids: HashSet::new(),
                                unasked: Vec::new(),
                                unrecorded: VecDeque::new(),
                                rows: None,
                                memo_stamp: stamp,
                            });
                        }
                        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                            cursor.known_sessions.remove(&session_id);
                            cursor.failures.remove(&session_id);
                        }
                        Err(error) => {
                            let reason = if error.kind() == std::io::ErrorKind::PermissionDenied {
                                ProjectReplayFailureReason::SessionDirectoryPermissionDenied
                            } else {
                                ProjectReplayFailureReason::SessionDirectoryOpenFailed
                            };
                            cursor.park_session(session_id, reason, error);
                        }
                    }
                    continue;
                }

                examined = examined.saturating_add(1);
                #[cfg(any(test, feature = "test-support"))]
                {
                    cursor.total_examined = cursor.total_examined.saturating_add(1);
                }
                let next_entry = cursor
                    .current
                    .as_mut()
                    .expect("current project replay session")
                    .entries
                    .next();
                let entry = match next_entry {
                    None => {
                        cursor
                            .current
                            .as_mut()
                            .expect("finished project replay session")
                            .entries_done = true;
                        continue;
                    }
                    Some(Ok(entry)) => entry,
                    Some(Err(error)) => {
                        let current = cursor
                            .current
                            .take()
                            .expect("failed project replay session");
                        cursor.park_session(
                            current.session_id,
                            ProjectReplayFailureReason::SessionDirectoryReadFailed,
                            error,
                        );
                        continue;
                    }
                };
                let name = entry.file_name();
                let Some(text) = name.to_str() else {
                    let current = cursor
                        .current
                        .as_mut()
                        .expect("current project replay session");
                    if let Err(error) =
                        quarantine_invalid_entry(storage_dir, &current.session_dir, &name)
                    {
                        current.memo_stamp = None;
                        crate::slog_warn!(
                        "failed to quarantine invalid Bash task entry during project replay: {error}"
                    );
                    }
                    continue;
                };
                let task_id = match text.split_once('.') {
                    Some((task_id, "json")) => task_id,
                    Some(_) => continue,
                    None => text,
                };
                if validate_task_id(task_id).is_err() {
                    if task_id.starts_with("bash-") {
                        let current = cursor
                            .current
                            .as_mut()
                            .expect("current project replay session");
                        if let Err(error) =
                            quarantine_invalid_entry(storage_dir, &current.session_dir, &name)
                        {
                            current.memo_stamp = None;
                            crate::slog_warn!(
                            "failed to quarantine invalid Bash task entry during project replay: {error}"
                        );
                        }
                    }
                    continue;
                }
                let current = cursor
                    .current
                    .as_mut()
                    .expect("current project replay session");
                if current.seen_task_ids.insert(task_id.to_string()) {
                    current.unasked.push(task_id.to_string());
                }
                continue;
            };
            // The project query may already have returned the task, or it is in
            // memory: a command can have started since its folder was listed.
            if self.holds_task_for_session(&task_id, &session_id)
                || cursor
                    .database_tasks
                    .contains(&(session_id.clone(), task_id.clone()))
            {
                // It has no row, so a later scan must look at it again.
                cursor.invalidate_current_memo();
                continue;
            }
            let task_id = task_id.as_str();

            let resolved =
                match retry_replay_after_metadata_replacement(&session_id, task_id, || {
                    resolve_uninitialized_task_layout(&session_dir, task_id)
                }) {
                    Ok(resolved) => resolved,
                    Err(_) => {
                        cursor.invalidate_current_memo();
                        continue;
                    }
                };
            #[cfg(test)]
            bundle_reads.push(task_id.to_string());
            let metadata =
                match retry_replay_after_metadata_replacement(&session_id, task_id, || {
                    read_task_at(&resolved)
                }) {
                    Ok(metadata) => metadata,
                    Err(error) => {
                        crate::slog_warn!(
                            "failed to read Bash task {task_id} during project replay: {error}"
                        );
                        // Initial metadata may appear inside an existing bundle
                        // without modifying the parent session directory.
                        cursor.invalidate_current_memo();
                        continue;
                    }
                };
            if metadata.task_id != task_id
                || metadata.session_id != session_id
                || session_tasks_dir(storage_dir, &metadata.session_id) != session_dir
            {
                cursor.invalidate_current_memo();
                continue;
            }
            // Index every valid unindexed file before filtering by project or
            // delivery state, so later replays do not decode the file again.
            // An existing row may already record a client-acknowledged completion
            // and must not be replaced with this older disk snapshot.
            if let Err(reason) = self.record_replay_discovery(&metadata, &resolved.paths) {
                cursor.database_incomplete_reason = Some(reason);
                cursor.invalidate_current_memo();
            }
            if metadata.is_terminal() && metadata.completion_delivered {
                continue;
            }
            if metadata
                .project_root
                .as_deref()
                .is_some_and(|root| canonicalized_path(root) == project_root)
            {
                tasks.push(metadata);
            }
        }

        let retry_deferred = cursor.retry_at().is_some();
        if incomplete_reason.is_none() {
            incomplete_reason = cursor.database_incomplete_reason;
        }
        if retry_deferred {
            incomplete_reason = Some("session directory retry deferred");
        }
        if cursor.current.is_none() && cursor.sessions.is_empty() && cursor.failures.is_empty() {
            scan_slot.take();
        }
        #[cfg(test)]
        self.inner
            .project_replay_examined
            .fetch_add(examined, Ordering::Relaxed);
        ProjectReplayDiskBatch {
            tasks,
            examined,
            incomplete_reason,
            retry_deferred,
            #[cfg(test)]
            bundle_reads,
        }
    }

    /// Records the worker wait limit in force, which a task reloaded after a
    /// restart is granted from the restart (see `insert_rehydrated_task`).
    pub fn set_worker_wait_window(&self, window: Duration) {
        self.inner
            .worker_wait_window_ms
            .store(window.as_millis() as u64, Ordering::Relaxed);
    }
}
