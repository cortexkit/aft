//! Task metadata writes and the task-row mirror in aft.db.

use super::*;

impl BgTaskRegistry {
    pub(crate) fn uses_db_pool(&self, conn: &Arc<crate::db::DbMutex>) -> bool {
        self.inner
            .db_pool
            .read()
            .is_ok_and(|slot| slot.as_ref().is_some_and(|pool| Arc::ptr_eq(pool, conn)))
    }

    pub fn set_db_pool(&self, conn: Arc<crate::db::DbMutex>) {
        crate::db::deferred_checkpoint::register_shared(&conn);
        let path = conn
            .lock()
            .ok()
            .and_then(|conn| conn.path().map(PathBuf::from));
        *self
            .inner
            .speech_db_path
            .write()
            .unwrap_or_else(|error| error.into_inner()) = path;
        if let Ok(connection) = conn.lock() {
            self.load_personal_task_claims(&connection);
            if self
                .inner
                .runner_completion_delivery_cutover
                .get()
                .is_none()
            {
                match crate::db::state::runner_completion_delivery_cutover(
                    &connection,
                    unix_millis(),
                ) {
                    Ok(cutover) => {
                        let _ = self.inner.runner_completion_delivery_cutover.set(cutover);
                    }
                    Err(error) => {
                        log::warn!("could not record runner completion delivery cutover: {error}")
                    }
                }
            }
            crate::db::bash_watches::refresh_watch_gap_health(&connection);
        }
        if let Ok(mut slot) = self.inner.db_pool.write() {
            if slot.as_ref().is_none_or(|old| !Arc::ptr_eq(old, &conn)) {
                if let Err(error) = crate::db::call_ledger::recover_pool_once(&conn) {
                    tracing::warn!(error = %error, "call ledger recovery failed after restart");
                }
            }
            *slot = Some(conn);
        }
        self.inner.compression_aggregates.clear();
        self.inner.db_detached_logged.store(false, Ordering::SeqCst);
        // Read after the handle is installed: a write that found no handle
        // recorded its task while holding the handle's read lock, so it is
        // either in this set or saw the new handle and wrote its own row.
        let awaiting = self
            .inner
            .db_writes_awaiting_pool
            .lock()
            .map(|awaiting| awaiting.keys().cloned().collect::<HashSet<_>>())
            .unwrap_or_default();
        let tasks = self
            .inner
            .tasks
            .lock()
            .map(|tasks| tasks.values().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        let mut written = 0usize;
        for task in tasks {
            if awaiting.contains(&task.task_id) {
                // Its last row write was skipped, so the row is missing or
                // older than the task, whatever its status now.
                self.write_current_task_row(&task);
                written += 1;
            } else if !task.is_terminal() {
                // The in-memory task is authoritative while it runs; write
                // its row if it has none.
                self.ensure_task_row(&task);
            }
        }
        // Evicted tasks can no longer supply a row. Release their queued
        // tickets but retain their scoped gaps rather than claiming DB authority.
        let held = self
            .inner
            .tasks
            .lock()
            .ok()
            .map(|tasks| tasks.ids().cloned().collect::<HashSet<_>>());
        if let (Ok(mut awaiting), Some(held)) = (self.inner.db_writes_awaiting_pool.lock(), held) {
            awaiting.retain(|id, ticket| {
                let held = held.contains(id);
                if !held {
                    ticket.on_drop("evicted_before_pool_attached");
                }
                held
            });
        }
        if written > 0 {
            crate::slog_info!(
                "wrote {written} bash_task row(s) skipped while aft.db was not attached to this registry"
            );
        }
    }

    /// Writes the task's current metadata as its aft.db row, in the same
    /// order as the JSON writes it mirrors.
    pub(super) fn write_current_task_row(&self, task: &BgTask) {
        // Declared first so it drops last: the row is written after both
        // locks below are released.
        let mut db = DeferredDbWrites::new(self, task);
        let Ok(state) = task.lock_state() else {
            return;
        };
        let _json_writes = task.db_write_order.lock_json_writes();
        db.capture(&state.metadata);
    }

    pub fn clear_db_pool(&self) {
        if let Ok(mut slot) = self.inner.db_pool.write() {
            *slot = None;
        }
        self.inner.compression_aggregates.clear();
    }

    /// Writes a task's JSON and aft.db row for a caller that does not hold
    /// the task's state lock (spawn before the task is registered, replay
    /// recovery). The row write is fenced so a snapshot another holder of the
    /// same task captured earlier cannot land on top of it.
    pub(super) fn persist_task(
        &self,
        paths: &TaskPaths,
        metadata: &PersistedTask,
    ) -> std::io::Result<()> {
        let task = resolve_task_layout(&paths.session_dir, &paths.task_id)?;
        write_task_at(&task, metadata)?;
        with_task_db_fence(&metadata.session_id, &metadata.task_id, || {
            self.dual_write_task(paths, metadata)
        });
        Ok(())
    }

    // Call with task.state held. Detach marks the registry detached, then takes
    // each registered task's state lock, so it waits for writes that already
    // passed this check and refuses writes from later-acquired state locks.
    fn check_attached_for_metadata_write(&self) -> std::io::Result<()> {
        if self.inner.detached.load(Ordering::Acquire) {
            return Err(std::io::Error::other("background task registry detached"));
        }
        Ok(())
    }

    /// [`Self::persist_task`] for a caller holding `task.state`: writes the
    /// JSON now and leaves the aft.db write to `db`, which runs it once the
    /// lock is released. Every metadata write for a task that is already in
    /// the registry goes through here or [`Self::update_task_metadata_locked`].
    pub(super) fn persist_task_locked(
        &self,
        task: &BgTask,
        metadata: &PersistedTask,
        db: &mut DeferredDbWrites<'_>,
    ) -> std::io::Result<()> {
        self.check_attached_for_metadata_write()?;
        let noted;
        let metadata = if task.owes_end_note(metadata) {
            noted = PersistedTask {
                launcher_saw_end: true,
                ..metadata.clone()
            };
            &noted
        } else {
            metadata
        };
        // Some callers retain the in-memory change even if persistence fails.
        // Callers that roll it back also restore the published metadata.
        task.drain_reply
            .publish_metadata(metadata, task.hard_kill_renewable);
        let layout = resolve_task_layout(&task.paths.session_dir, &task.paths.task_id)?;
        let mut json_writes = task.db_write_order.lock_json_writes();
        write_task_at(&layout, metadata)?;
        *json_writes += 1;
        db.capture(metadata);
        Ok(())
    }

    /// Updates task JSON under `task.state`, deferring SQLite as in [`Self::persist_task_locked`].
    /// The scope index relies on the scope being fixed at spawn or replay.
    /// A scope rewrite must also reindex the task.
    ///
    /// `update` starts from the saved record, and the caller replaces its
    /// `current` metadata with the result. A finished task can be ahead of its
    /// record for a moment (see [`SaveResult`]); then `update` starts from
    /// `current`, and the write saves both.
    pub(super) fn update_task_metadata_locked<F>(
        &self,
        task: &BgTask,
        current: &PersistedTask,
        db: &mut DeferredDbWrites<'_>,
        update: F,
    ) -> std::io::Result<PersistedTask>
    where
        F: FnOnce(&mut PersistedTask),
    {
        // The end's hints are found before this write. Drop the list they came
        // from here, so that no reader of an ended record meets it.
        let update = |metadata: &mut PersistedTask| {
            update(metadata);
            if metadata.is_terminal() {
                super::super::closed_login::drop_program_floor(metadata);
                metadata.launcher_saw_end |= task.owes_end_note(metadata);
            }
        };
        self.check_attached_for_metadata_write()?;
        let layout = resolve_task_layout(&task.paths.session_dir, &task.paths.task_id)?;
        let mut json_writes = task.db_write_order.lock_json_writes();
        let owed = current.is_terminal() && task.terminal_persist_dirty.load(Ordering::SeqCst);
        let metadata = if owed {
            super::super::persistence::update_task_from(&layout, current.clone(), update)?
        } else {
            update_task_at(&layout, update)?
        };
        if owed {
            task.terminal_persist_dirty.store(false, Ordering::SeqCst);
        }
        *json_writes += 1;
        db.capture(&metadata);
        task.drain_reply
            .publish_metadata(&metadata, task.hard_kill_renewable);
        Ok(metadata)
    }

    /// Writes a remote task's output-progress checkpoint without holding its
    /// state lock, so status readers are not blocked behind the file syncs.
    ///
    /// `metadata` was cloned under the state lock after the new cursor was
    /// stored in the shared metadata, and `json_writes_seen` is the JSON write
    /// count read at that moment. If another write has happened since, it
    /// serialized the shared metadata, which already holds this cursor, and
    /// this older snapshot must not replace it: the checkpoint is skipped.
    /// Returns whether it was written.
    pub(super) fn persist_task_checkpoint(
        &self,
        task: &BgTask,
        metadata: &PersistedTask,
        json_writes_seen: u64,
    ) -> std::io::Result<bool> {
        let layout = resolve_task_layout(&task.paths.session_dir, &task.paths.task_id)?;
        let mut db = DeferredDbWrites::new(self, task);
        let mut json_writes = task.db_write_order.lock_json_writes();
        if *json_writes != json_writes_seen {
            return Ok(false);
        }
        super::super::persistence::write_task_checkpoint_at(&layout, metadata)?;
        *json_writes += 1;
        // Captured under the JSON write lock, so the aft.db rows keep the
        // order of the JSON writes they mirror.
        db.capture(metadata);
        drop(json_writes);
        Ok(true)
    }

    /// The task's JSON write count, read with its state lock held.
    pub(super) fn json_writes_seen(task: &BgTask) -> u64 {
        *task.db_write_order.lock_json_writes()
    }

    pub(super) fn delete_gc_task_from_db(&self, metadata: &PersistedTask) {
        let pool = self.inner.db_pool.read().ok().and_then(|slot| slot.clone());
        let Some(pool) = pool else {
            return;
        };
        let harness = metadata
            .harness
            .clone()
            .or_else(|| self.fallback_db_harness());
        let Some(harness) = harness else {
            crate::slog_warn!(
                "GC bash_task DB delete skipped for {}: harness not configured",
                metadata.task_id
            );
            return;
        };
        // Fenced: a row snapshot still queued by a registry that holds this
        // task must land before the delete, not re-insert the row after it.
        with_task_db_fence(&metadata.session_id, &metadata.task_id, || {
            let conn = match pool.lock() {
                Ok(conn) => conn,
                Err(_) => {
                    crate::slog_warn!(
                        "GC bash_task DB delete failed for {}: db mutex poisoned",
                        metadata.task_id
                    );
                    return;
                }
            };
            if let Err(error) = crate::db::bash_tasks::delete_delivered_terminal_bash_task(
                &conn,
                &harness,
                &metadata.session_id,
                &metadata.task_id,
                "persisted_gc_delivered_terminal",
            ) {
                crate::slog_warn!(
                    "GC bash_task DB delete failed for {}: {}",
                    metadata.task_id,
                    error
                );
            }
        });
    }

    pub(super) fn db_has_live_process_for_task(&self, task_id: &str) -> bool {
        self.db_live_process_task_ids(std::slice::from_ref(&task_id.to_string()))
            .contains(task_id)
    }

    /// Which of `task_ids` have an aft.db row, under any harness, whose
    /// recorded process is still alive, from one query. The liveness probes
    /// run after the aft.db mutex is released.
    pub(super) fn db_live_process_task_ids(&self, task_ids: &[String]) -> HashSet<String> {
        let Some(pool) = self.inner.db_pool.read().ok().and_then(|slot| slot.clone()) else {
            return HashSet::new();
        };
        let rows = {
            let Ok(conn) = pool.lock() else {
                return HashSet::new();
            };
            #[cfg(test)]
            self.inner
                .gc_db_liveness_queries
                .fetch_add(1, Ordering::SeqCst);
            // A failed query reads as no live row.
            crate::db::bash_tasks::list_bash_task_process_ids(&conn, task_ids).unwrap_or_default()
        };
        rows.into_iter()
            .filter(|row| {
                let started_at = u64::try_from(row.started_at).unwrap_or_default();
                row.pid
                    .and_then(|pid| u32::try_from(pid).ok())
                    .into_iter()
                    .chain(row.pgid.and_then(|pid| u32::try_from(pid).ok()))
                    .any(|pid| is_recorded_process_alive(pid, started_at))
            })
            .map(|row| row.task_id)
            .collect()
    }

    /// The harness of the most recent configure of this root. Only a fallback
    /// for a task, session or request that cannot name its own harness.
    pub(super) fn fallback_db_harness(&self) -> Option<String> {
        self.inner
            .db_harness
            .read()
            .ok()
            .and_then(|slot| slot.clone())
    }

    pub(super) fn remember_session_harness(&self, task: &BgTask) {
        if let Ok(mut sessions) = self.inner.session_task_ids.lock() {
            sessions
                .entry(task.session_id.clone())
                .or_default()
                .insert(task.task_id.clone());
        }
        let Some(harness) = task.db_harness.as_ref() else {
            return;
        };
        if let Ok(mut seen) = self.inner.seen_harnesses.lock() {
            seen.insert(harness.clone());
        }
        if let Ok(mut harnesses) = self.inner.session_harnesses.lock() {
            harnesses
                .entry(task.session_id.clone())
                .or_insert_with(|| harness.clone());
        }
    }

    /// Explicit erase/detach paths reconcile the session index. Periodic
    /// cleanup updates one removed task at a time instead of scanning history.
    pub(super) fn prune_session_harnesses(&self) {
        let mut sessions: HashMap<String, HashSet<String>> = HashMap::new();
        if let Ok(tasks) = self.inner.tasks.lock() {
            for task in tasks.values() {
                sessions
                    .entry(task.session_id.clone())
                    .or_default()
                    .insert(task.task_id.clone());
            }
            for entry in tasks.compacted() {
                sessions
                    .entry(entry.origin.session_id.clone())
                    .or_default()
                    .insert(entry.task_id.clone());
            }
        }
        if let Ok(mut harnesses) = self.inner.session_harnesses.lock() {
            harnesses.retain(|session_id, _| sessions.contains_key(session_id));
        }
        if let Ok(mut index) = self.inner.session_task_ids.lock() {
            *index = sessions;
        }
    }

    /// The shared aft.db handle and every harness seen on this root, for
    /// root-wide scans that must cover rows of all of them.
    pub(super) fn db_seen_harnesses_and_pool(
        &self,
    ) -> Option<(Vec<String>, Arc<crate::db::DbMutex>)> {
        let pool = self
            .inner
            .db_pool
            .read()
            .ok()
            .and_then(|slot| slot.clone())?;
        let harnesses = self
            .inner
            .seen_harnesses
            .lock()
            .map(|seen| seen.iter().cloned().collect::<Vec<_>>())
            .unwrap_or_default();
        (!harnesses.is_empty()).then_some((harnesses, pool))
    }

    /// The harness namespace a session's aft.db rows are keyed under.
    ///
    /// One project root is shared by routes from several harnesses, and each
    /// configure replaces `db_harness` with its own. A session's task rows are
    /// written under the harness of the route that started them, so this
    /// prefers the harness recorded for the session's tasks, then the calling
    /// route's harness, and finally the root configuration. Task-specific work
    /// uses the task's own stored harness instead.
    pub(super) fn db_harness_for_session(&self, session_id: &str) -> Option<String> {
        self.inner
            .session_harnesses
            .lock()
            .ok()
            .and_then(|harnesses| harnesses.get(session_id).cloned())
            .or_else(|| super::super::route_harness().map(|harness| harness.storage_segment()))
            .or_else(|| self.fallback_db_harness())
    }

    pub(super) fn db_harness_for_task(&self, task: &BgTask) -> Option<String> {
        task.db_harness
            .clone()
            .or_else(|| self.db_harness_for_session(&task.session_id))
    }

    pub(super) fn db_harness_and_pool_for_session(
        &self,
        session_id: &str,
    ) -> Option<(String, Arc<crate::db::DbMutex>)> {
        let pool = self
            .inner
            .db_pool
            .read()
            .ok()
            .and_then(|slot| slot.clone())?;
        Some((self.db_harness_for_session(session_id)?, pool))
    }

    pub(super) fn db_harness_and_pool_for_task(
        &self,
        task: &BgTask,
    ) -> Option<(String, Arc<crate::db::DbMutex>)> {
        let pool = self
            .inner
            .db_pool
            .read()
            .ok()
            .and_then(|slot| slot.clone())?;
        Some((self.db_harness_for_task(task)?, pool))
    }

    pub(super) fn db_harness_and_pool_for_task_id(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Option<(String, Arc<crate::db::DbMutex>)> {
        match self.registered_task(task_id) {
            Some(compact_tasks::Registered::Full(task)) => {
                return self.db_harness_and_pool_for_task(&task);
            }
            Some(compact_tasks::Registered::Compact(entry)) => {
                return self.db_harness_and_pool_for_compact_task(&entry);
            }
            None => {}
        }
        let (fallback, pool) = self.db_harness_and_pool_for_session(session_id)?;
        let stored = {
            let conn = pool.lock().ok()?;
            conn.query_row(
                "SELECT harness FROM bash_tasks WHERE task_id = ?1 AND session_id = ?2 LIMIT 1",
                rusqlite::params![task_id, session_id],
                |row| row.get::<_, String>(0),
            )
            .ok()
        };
        Some((stored.unwrap_or(fallback), pool))
    }

    /// Whether a response-data status names a finished task. Kept next to the
    /// attach point so every delivery path agrees on which replies may carry
    /// a record: terminal snapshots only, never a running reply.
    pub(super) fn response_status_is_terminal(status: Option<&str>) -> bool {
        matches!(
            status,
            Some("completed" | "failed" | "killed" | "timed_out" | "fate_unknown")
        )
    }

    /// Writes the task's row from its in-memory metadata when aft.db has no
    /// row for it, and reports whether the row exists afterwards.
    ///
    /// The registry's in-memory task is authoritative while it runs; its row
    /// can be missing because the spawn-time write happened before this
    /// registry had an aft.db handle, failed, or was deleted underneath it.
    /// Watch rows reference the task row, so a watch is only durable once
    /// the row exists.
    pub(super) fn ensure_task_row(&self, task: &BgTask) -> bool {
        let Some((harness, pool)) = self.db_harness_and_pool_for_task(task) else {
            return false;
        };
        // Fenced so a snapshot queued before this check is written first and
        // none captured later can be overtaken by the one written here.
        with_task_db_fence(&task.session_id, &task.task_id, || {
            let metadata = match task.lock_state() {
                Ok(state) => state.metadata.clone(),
                Err(_) => return false,
            };
            let row = match metadata.to_bash_task_row(&harness, &task.paths) {
                Ok(row) => row,
                Err(error) => {
                    crate::slog_warn!("bash_task row rewrite failed for {}: {error}", task.task_id);
                    return false;
                }
            };
            let Ok(conn) = pool.lock() else {
                crate::slog_warn!(
                    "bash_task row rewrite failed for {}: db mutex poisoned",
                    task.task_id
                );
                return false;
            };
            match crate::db::bash_tasks::get_bash_task(
                &conn,
                &harness,
                &task.session_id,
                &task.task_id,
            ) {
                Ok(Some(_)) => true,
                Ok(None) => match (|| -> rusqlite::Result<()> {
                    // The missing-row rewrite commits the row and its view
                    // record together, like every other terminal upsert.
                    let tx = conn.unchecked_transaction()?;
                    crate::db::bash_tasks::upsert_bash_task(&tx, &row)?;
                    tx.commit()
                })() {
                    Ok(()) => {
                        self.task_row_mirrored(&task.paths, &harness, &task.task_id);
                        crate::slog_warn!(
                            "bash_task row for {} was missing under harness {harness}; rewrote it from the live task",
                            task.task_id
                        );
                        true
                    }
                    Err(error) => {
                        crate::slog_warn!(
                            "bash_task row rewrite failed for {}: {error}",
                            task.task_id
                        );
                        false
                    }
                },
                Err(error) => {
                    crate::slog_warn!("bash_task row check failed for {}: {error}", task.task_id);
                    false
                }
            }
        })
    }

    pub fn record_scanner_report(
        &self,
        task_id: &str,
        session_id: &str,
        scanner_report: Vec<PermissionAsk>,
    ) -> Result<(), String> {
        if scanner_report.is_empty() {
            return Ok(());
        }
        let task = self.task_for_session(task_id, session_id).ok_or_else(|| {
            "background task not found while recording scanner report".to_string()
        })?;
        let mut db = DeferredDbWrites::new(self, &task);
        let mut state = task
            .lock_state()
            .map_err(|_| "background task lock poisoned".to_string())?;
        state.metadata.scanner_report = scanner_report;
        // Written under the lock so a later terminal write cannot be
        // overwritten on disk by this older snapshot.
        self.persist_task_locked(&task, &state.metadata, &mut db)
            .map_err(|error| format!("failed to persist scanner report: {error}"))
    }
}
