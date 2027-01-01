//! Watch registration, persisted matches and cursors, and masked watch output.

use super::*;

impl BgTaskRegistry {
    pub(super) fn watch_display_command(&self, frame: &BashPatternMatchFrame) -> Option<String> {
        if frame.reason != "pattern_match" {
            return None;
        }
        // Do not load a finished task from disk just to label a notice.
        let task = self
            .inner
            .tasks
            .try_lock()
            .ok()?
            .get(&frame.task_id)
            .cloned()?;
        // A replayed pattern match can come from a different harness than the active registry.
        if task.session_id != frame.session_id
            || task.launching_identity != frame.launching_identity
        {
            return None;
        }
        let state = task.state.try_lock().ok()?;
        status::notice_display_command(&state.metadata, Some(&task))
    }

    pub fn pending_pattern_matches_for_session(
        &self,
        session_id: &str,
    ) -> Vec<BashPatternMatchFrame> {
        self.pending_pattern_matches_for_caller(
            session_id,
            super::super::TaskIdentity::current().as_ref(),
        )
    }

    /// Read pending matches without relying on a request's thread-local scope.
    /// Maintenance and watchers supply the identity retained from the authenticated bind.
    pub fn pending_pattern_matches_for_identity(
        &self,
        identity: &super::super::TaskIdentity,
    ) -> Vec<BashPatternMatchFrame> {
        self.pending_pattern_matches_for_caller(&identity.session, Some(identity))
    }

    pub(super) fn pending_pattern_matches_for_caller(
        &self,
        session_id: &str,
        identity: Option<&super::super::TaskIdentity>,
    ) -> Vec<BashPatternMatchFrame> {
        let Some((default_harness, pool)) = self.db_harness_and_pool_for_session(session_id) else {
            return Vec::new();
        };
        let mut harnesses = vec![default_harness];
        if let Some(identity) = identity {
            let Ok(owner_harness) = identity.harness.parse::<crate::harness::Harness>() else {
                return Vec::new();
            };
            harnesses.push(owner_harness.storage_segment());
            // Tasks saved without launching_identity retain session-only notice
            // visibility. Newer tasks must match the caller's attested principal,
            // harness and session below, even when several harnesses share a session.
            if let Some((seen, _)) = self.db_seen_harnesses_and_pool() {
                harnesses.extend(seen);
            }
        }
        harnesses.sort();
        harnesses.dedup();
        let rows = {
            let Ok(conn) = pool.lock() else {
                return Vec::new();
            };
            let mut retained = Vec::new();
            for harness in harnesses {
                match crate::db::bash_watches::list_bash_pattern_watches_for_session(
                    &conn, &harness, session_id,
                ) {
                    Ok(mut rows) => {
                        match list_delivery_gaps(&conn, &harness, Some(session_id)) {
                            Ok(gaps) => rows.extend(gaps),
                            Err(error) => crate::slog_warn!(
                            "failed to load retained watch gaps for session {session_id}: {error}"
                        ),
                        }
                        retained.extend(rows.into_iter().map(|row| (harness.clone(), row)));
                    }
                    Err(error) => {
                        crate::slog_warn!(
                            "failed to load pending bash watches for session {session_id}: {error}"
                        );
                        return Vec::new();
                    }
                }
            }
            retained
        };

        rows.into_iter()
            .filter(|(_, row)| row.pending_match)
            .filter(|(_, row)| !self.inner.deferred_watch_acks.suppresses(row))
            .filter(|(_, row)| !self.uses_awaited_work(&row.task_id))
            .filter(|(harness, row)| {
                self.task_launching_identity_record(session_id, &row.task_id, Some(harness))
                    .map_or(identity.is_none(), |owner| {
                        owner.as_ref().is_none_or(|owner| Some(owner) == identity)
                    })
            })
            .filter_map(|(harness, row)| {
                let launching_identity = self.task_launching_identity_in_harness(
                    session_id,
                    &row.task_id,
                    Some(&harness),
                );
                let Some(match_text) = row.match_text else {
                    crate::slog_warn!(
                        "pending bash watch {}/{} has no match text",
                        row.task_id,
                        row.watch_id
                    );
                    return None;
                };
                let context = row.match_context.unwrap_or_else(|| match_text.clone());
                let mut frame = if match_text == WATCH_TARGET_ERASED_TEXT {
                    BashPatternMatchFrame::watch_target_erased(
                        row.task_id,
                        session_id,
                        row.watch_id,
                        match_text,
                        context,
                    )
                } else if match_text == WATCH_TASK_EXIT_TEXT {
                    BashPatternMatchFrame::task_exit(row.task_id, session_id, match_text, context)
                } else {
                    BashPatternMatchFrame::new(
                        row.task_id,
                        session_id,
                        row.watch_id,
                        match_text,
                        row.match_offset.unwrap_or_default().max(0) as u64,
                        context,
                        row.once && !row.scanning,
                    )
                };
                frame.launching_identity = launching_identity;
                frame.display_command = self.watch_display_command(&frame);
                frame.durable_pending = true;
                frame.batch = row
                    .match_batch
                    .as_deref()
                    .and_then(|batch| serde_json::from_str(batch).ok());
                if frame
                    .batch
                    .as_ref()
                    .is_some_and(|batch| !batch.has_matches())
                {
                    frame.once = false;
                }
                Some(frame)
            })
            .collect()
    }

    pub(super) fn terminal_db_status_for_session(
        &self,
        session_id: &str,
        task_id: &str,
        storage_dir: &Path,
    ) -> Option<BgTaskSnapshot> {
        let (harness, pool) = self.db_harness_and_pool_for_task_id(session_id, task_id)?;
        let conn = pool.lock().ok()?;
        let row =
            crate::db::bash_tasks::get_bash_task(&conn, &harness, session_id, task_id).ok()??;
        if !task_bundle_is_absent(storage_dir, &row.session_id, &row.task_id) {
            return None;
        }
        let metadata = PersistedTask::from(row.clone());
        if !super::super::TaskIdentity::allows_current(metadata.launching_identity.as_ref()) {
            return None;
        }
        metadata
            .status
            .is_terminal()
            .then(|| terminal_db_row_snapshot(row, metadata))
    }

    pub fn has_erased_watch_reference(&self, task_id: &str) -> bool {
        self.evaluate_erased_watch_targets();
        self.observed_erased_watch_reference(task_id)
    }

    pub fn observed_erased_watch_reference(&self, task_id: &str) -> bool {
        if let Some(identity) = super::super::TaskIdentity::current() {
            if !self.task_identity_allows_current(&identity.session, task_id) {
                return false;
            }
        }
        // A task this registry still runs is not erased whatever its row
        // state: its output is still captured and its watches still scan, so
        // reporting it as a terminal storage failure would be false.
        if !self.is_task_terminal(task_id) {
            return false;
        }
        self.inner
            .watch_registry
            .lock()
            .map(|registry| registry.has_erased_task(task_id))
            .unwrap_or(false)
    }

    /// Tombstones watches whose task row is gone and whose task has ended.
    ///
    /// A missing row only means a terminal storage failure when no process
    /// is left either. For a task the registry still runs, the row is written
    /// again from the in-memory task (with the watch rows the task-row delete
    /// cascaded away) and its watches stay armed.
    pub(crate) fn evaluate_erased_watch_targets(&self) {
        let Some(pool) = self.inner.db_pool.read().ok().and_then(|slot| slot.clone()) else {
            return;
        };
        // The task deletion cascade removes durable watch rows, so only watches
        // that are still registered in this process can produce a tombstone.
        let watched_task_ids = self
            .inner
            .watch_registry
            .lock()
            .map(|registry| registry.watched_task_ids())
            .unwrap_or_default();
        if watched_task_ids.is_empty() {
            return;
        }

        // Liveness and harness are read before the aft.db mutex is taken, so
        // no task state lock is ever acquired while that mutex is held.
        let candidates = watched_task_ids
            .into_iter()
            .filter_map(|task_id| {
                let task = self.task(&task_id)?;
                if !self.originating_session_has_live_route(&task.session_id) {
                    return None;
                }
                let harness = self.db_harness_for_task(&task)?;
                let running = !task.is_terminal();
                Some((task, harness, running))
            })
            .collect::<Vec<_>>();
        let mut running_without_row = Vec::new();
        let erased_tasks = {
            let Ok(conn) = pool.lock() else {
                return;
            };
            let mut erased_tasks = Vec::new();
            for (task, harness, running) in candidates {
                let (session_id, task_id) = (&task.session_id, &task.task_id);
                match crate::db::bash_tasks::get_bash_task(&conn, &harness, session_id, task_id) {
                    Ok(None) if running => running_without_row.push(task),
                    Ok(None) => {
                        if let Err(error) =
                            crate::db::bash_watches::delete_bash_pattern_watches_for_task(
                                &conn, &harness, session_id, task_id,
                            )
                        {
                            crate::slog_warn!(
                                "failed to retire durable watches for erased task {}: {error}",
                                task_id
                            );
                        }
                        erased_tasks.push((session_id.clone(), task_id.clone()));
                    }
                    Ok(Some(_)) => {}
                    Err(error) => {
                        crate::slog_warn!(
                            "failed to inspect bash watch target {}: {error}",
                            task_id
                        );
                    }
                }
            }
            erased_tasks
        };

        for task in running_without_row {
            self.restore_running_task_rows(&task);
        }
        for (session_id, task_id) in erased_tasks {
            let watch_ids = self
                .inner
                .watch_registry
                .lock()
                .map(|mut registry| registry.terminalize_erased_task(&task_id))
                .unwrap_or_default();
            for watch_id in watch_ids {
                self.emit_bash_watch_erased(&session_id, &task_id, &watch_id);
            }
        }
    }

    /// Rewrites a running task's missing row and the rows of the watches
    /// still armed on it in this process.
    fn restore_running_task_rows(&self, task: &BgTask) {
        if !self.ensure_task_row(task) {
            return;
        }
        let specs = self
            .inner
            .watch_registry
            .lock()
            .map(|registry| registry.watch_specs(&task.task_id))
            .unwrap_or_default();
        let (stdout_offset, stderr_offset, pty_offset) = self.watch_stream_cursors(&task.task_id);
        for spec in specs {
            self.persist_watch_registration(
                &task.session_id,
                &task.task_id,
                &spec.watch_id,
                &spec.pattern,
                spec.once,
                self.inner
                    .watch_registry
                    .lock()
                    .map(|registry| registry.is_each_line(&spec.watch_id))
                    .unwrap_or(false),
                stdout_offset,
                stderr_offset,
                pty_offset,
            );
        }
    }

    fn persist_watch_registration(
        &self,
        session_id: &str,
        task_id: &str,
        watch_id: &str,
        pattern: &WatchPattern,
        once: bool,
        each_line: bool,
        stdout_offset: u64,
        stderr_offset: u64,
        pty_offset: u64,
    ) {
        let Some((harness, pool)) = self.db_harness_and_pool_for_task_id(session_id, task_id)
        else {
            return;
        };
        let Ok(conn) = pool.lock() else {
            return;
        };
        let row = BashPatternWatchRow {
            harness,
            session_id: session_id.to_string(),
            task_id: task_id.to_string(),
            watch_id: watch_id.to_string(),
            pattern_kind: pattern.kind_name().to_string(),
            pattern: pattern.pattern_text().to_string(),
            once,
            each_line,
            match_batch: None,
            created_at: unix_millis() as i64,
            stdout_offset: stdout_offset as i64,
            stderr_offset: stderr_offset as i64,
            pty_offset: pty_offset as i64,
            scanning: true,
            pending_match: false,
            match_text: None,
            match_offset: None,
            match_context: None,
        };
        if let Err(error) = crate::db::bash_watches::upsert_bash_pattern_watch(&conn, &row) {
            crate::slog_warn!(
                "persist bash_pattern_watch failed for {task_id}/{watch_id}: {error}"
            );
        }
    }

    fn delete_persisted_watch(&self, session_id: &str, task_id: &str, watch_id: &str) {
        let Some((harness, pool)) = self.db_harness_and_pool_for_task_id(session_id, task_id)
        else {
            return;
        };
        let Ok(conn) = pool.lock() else {
            return;
        };
        if let Err(error) = crate::db::bash_watches::delete_bash_pattern_watch(
            &conn, &harness, session_id, task_id, watch_id,
        ) {
            crate::slog_warn!("delete bash_pattern_watch failed for {task_id}/{watch_id}: {error}");
        }
    }

    fn delete_persisted_watches_for_task(&self, session_id: &str, task_id: &str) {
        let Some((harness, pool)) = self.db_harness_and_pool_for_task_id(session_id, task_id)
        else {
            return;
        };
        let Ok(conn) = pool.lock() else {
            return;
        };
        if let Err(error) = crate::db::bash_watches::delete_bash_pattern_watches_for_task(
            &conn, &harness, session_id, task_id,
        ) {
            crate::slog_warn!("delete bash_pattern_watches for {task_id} failed: {error}");
        }
    }

    pub fn retain_retry_gap(
        &self,
        harness: &str,
        candidate: &crate::task_watch_lines::Candidate,
    ) -> Result<(), String> {
        use super::super::watch_lines::{LineBatch, RetryGap, WatchLine};
        let frame = &candidate.frame;
        let pool = self
            .inner
            .db_pool
            .read()
            .map_err(|e| e.to_string())?
            .clone()
            .ok_or_else(|| "watch persistence unavailable".to_string())?;
        let conn = pool.lock().map_err(|e| e.to_string())?;
        let acknowledged = crate::db::bash_watches::delivery_ack_version(
            &conn,
            harness,
            &frame.session_id,
            &frame.task_id,
            &frame.watch_id,
        )
        .map_err(|e| e.to_string())?;
        if acknowledged
            .as_ref()
            .is_some_and(|(version, epoch, through)| {
                (epoch == &candidate.eviction_epoch && *through >= candidate.last_eviction)
                    || (frame.batch.is_some() && *version >= candidate.last_version)
                    || (frame.batch.is_none()
                        && candidate.same_occurrence
                        && *version == candidate.last_version)
            })
        {
            return Ok(());
        }
        let found = crate::db::bash_watches::get_bash_pattern_watch(
            &conn,
            harness,
            &frame.session_id,
            &frame.task_id,
            &frame.watch_id,
        )
        .map_err(|e| e.to_string())?;
        let registered = found.is_some();
        let found = match found {
            Some(row) => Some(row),
            None => list_delivery_gaps(&conn, harness, Some(&frame.session_id))
                .map_err(|e| e.to_string())?
                .into_iter()
                .find(|row| row.task_id == frame.task_id && row.watch_id == frame.watch_id),
        };
        let mut row =
            found
                .clone()
                .unwrap_or_else(|| crate::db::bash_watches::BashPatternWatchRow {
                    harness: harness.to_string(),
                    session_id: frame.session_id.clone(),
                    task_id: frame.task_id.clone(),
                    watch_id: frame.watch_id.clone(),
                    pattern_kind: "substring".to_string(),
                    pattern: String::new(),
                    once: true,
                    each_line: false,
                    match_batch: None,
                    created_at: 0,
                    stdout_offset: 0,
                    stderr_offset: 0,
                    pty_offset: 0,
                    scanning: false,
                    pending_match: false,
                    match_text: None,
                    match_offset: None,
                    match_context: None,
                });
        let previous = row
            .match_batch
            .as_deref()
            .and_then(|b| serde_json::from_str::<LineBatch>(b).ok());
        if frame.batch.is_some()
            && previous
                .as_ref()
                .and_then(|b| b.acknowledged_version)
                .is_some_and(|v| v >= candidate.last_version)
        {
            return Ok(());
        }
        let recoverable_batch = candidate.same_generation
            && row.pending_match
            && frame.batch.as_ref().is_some_and(|evicted| {
                previous.as_ref().is_some_and(|saved| {
                    evicted.pending_id.is_some()
                        && saved.pending_id == evicted.pending_id
                        && saved.version.is_some_and(|v| v >= candidate.last_version)
                })
            });
        let recoverable_scalar = frame.batch.is_none()
            && candidate.same_occurrence
            && row.pending_match
            && candidate.first_version == candidate.last_version
            && ((row.match_offset == Some(candidate.first_version as i64)
                && row.match_text.as_ref().is_some_and(|text| {
                    use sha2::Digest;
                    sha2::Sha256::digest(text.as_bytes()).as_slice()
                        == candidate.fingerprint.as_slice()
                }))
                || previous.as_ref().is_some_and(|b| {
                    b.lines.iter().any(|line| {
                        use sha2::Digest;
                        line.offset == candidate.first_version
                            && sha2::Sha256::digest(line.text.as_bytes()).as_slice()
                                == candidate.fingerprint.as_slice()
                    })
                }));
        if recoverable_batch || recoverable_scalar {
            return Ok(());
        }
        let mut batch = if row.pending_match {
            previous.clone().unwrap_or_default()
        } else {
            LineBatch::default()
        };
        if batch.retry_gap.as_ref().is_some_and(|g| {
            g.eviction_epoch == candidate.eviction_epoch
                && g.evicted_through >= candidate.last_eviction
        }) {
            return Ok(());
        }
        // A superseded scalar has one identifiable occurrence. Overlapping
        // snapshots and uncertain persistence never imply a lost-line count.
        let known = u64::from(
            registered
                && frame.batch.is_none()
                && candidate.same_occurrence
                && acknowledged
                    .as_ref()
                    .is_none_or(|(version, _, _)| *version < candidate.first_version)
                && batch
                    .retry_gap
                    .as_ref()
                    .is_none_or(|gap| gap.last_match_version < candidate.first_version)
                && row.pending_match
                && row
                    .match_offset
                    .is_some_and(|v| v > candidate.last_version as i64)
                && candidate.first_version == candidate.last_version,
        );
        if row.pending_match && row.match_batch.is_none() {
            if let Some(text) = &row.match_text {
                let offset = row.match_offset.unwrap_or_default().max(0) as u64;
                batch.lines.push(WatchLine {
                    stream: "output".to_string(),
                    offset,
                    end_offset: offset.saturating_add(1),
                    text: text.clone(),
                    count: 1,
                    unavailable: false,
                });
            }
        }
        let mut gap = batch.retry_gap.take().unwrap_or_else(|| RetryGap {
            reason: "retry_overflow".to_string(),
            ..RetryGap::default()
        });
        gap.dropped_notifications = gap
            .dropped_notifications
            .saturating_add(candidate.notifications);
        gap.known_missing_occurrences = gap.known_missing_occurrences.saturating_add(known);
        if gap.dropped_notifications == candidate.notifications {
            gap.first_offset = candidate.first_offset;
            gap.last_offset = candidate.last_offset;
            gap.stream = candidate.stream.clone();
        } else if gap.stream == candidate.stream {
            gap.first_offset = gap
                .first_offset
                .zip(candidate.first_offset)
                .map(|(a, b)| a.min(b));
            gap.last_offset = gap
                .last_offset
                .zip(candidate.last_offset)
                .map(|(a, b)| a.max(b));
        } else {
            gap.first_offset = None;
            gap.last_offset = None;
            gap.stream = None;
        }
        gap.evicted_through = candidate.last_eviction;
        gap.eviction_epoch = candidate.eviction_epoch.clone();
        gap.last_match_version = gap.last_match_version.max(candidate.last_version);
        let version = previous
            .as_ref()
            .and_then(|b| b.version)
            .unwrap_or_default()
            .max(row.match_offset.unwrap_or_default().max(0) as u64)
            .max(candidate.last_version)
            .saturating_add(1);
        batch.version = Some(version);
        batch
            .pending_id
            .get_or_insert_with(|| format!("{}:{version}", frame.watch_id));
        batch.snapshot = true;
        batch.retry_gap = Some(gap);
        row.pending_match = true;
        row.match_offset = Some(version as i64);
        row.match_text
            .get_or_insert_with(|| "watch delivery gap".to_string());
        row.match_context = Some(crate::task_watch_lines::format_watch_line_batch(
            &frame.task_id,
            &batch,
        ));
        row.match_batch = Some(serde_json::to_string(&batch).map_err(|e| e.to_string())?);
        if registered {
            crate::db::bash_watches::upsert_bash_pattern_watch(&conn, &row)
                .map_err(|e| e.to_string())?;
        } else {
            crate::db::bash_watches::upsert_delivery_gap(&conn, &row).map_err(|e| e.to_string())?;
        }
        drop(conn);
        if let Some(sender) = self
            .inner
            .progress_sender
            .lock()
            .map_err(|e| e.to_string())?
            .clone()
        {
            let mut notice = BashPatternMatchFrame::new(
                &frame.task_id,
                &frame.session_id,
                &frame.watch_id,
                row.match_text.unwrap_or_default(),
                version,
                row.match_context.unwrap_or_default(),
                row.once && !row.scanning && batch.has_matches(),
            );
            notice.batch = Some(batch);
            notice.durable_pending = true;
            sender(PushFrame::BashPatternMatch(notice));
        }
        Ok(())
    }

    /// Save `pattern_match` as its watch's pending match. `cursors` also
    /// moves the watch's saved stream cursors; `None` leaves them, for a scan
    /// that saves its cursors only after every match it found is saved, so a
    /// restart between two match writes rescans the unsaved one. Returns false
    /// when the match could not be saved.
    pub(super) fn persist_watch_match(
        &self,
        session_id: &str,
        task_id: &str,
        pattern_match: &mut PatternMatch,
        cursors: Option<(u64, u64, u64)>,
    ) -> bool {
        // The scanner masks the intact capture before constructing this match.
        // Save that presentation verbatim so replay does not need task secrets.
        pattern_match.durable_pending = false;
        let cursors = cursors.map(|cursors| self.watch_replay_cursors(task_id, cursors));
        let Some((harness, pool)) = self.db_harness_and_pool_for_task_id(session_id, task_id)
        else {
            return true;
        };
        let Ok(conn) = pool.lock() else {
            return false;
        };
        let mut row = match crate::db::bash_watches::get_bash_pattern_watch(
            &conn,
            &harness,
            session_id,
            task_id,
            &pattern_match.watch_id,
        ) {
            Ok(Some(row)) => row,
            Ok(None) => return true,
            Err(_) => return false,
        };
        if pattern_match.batch.is_none() {
            if let Some(previous) = row
                .match_batch
                .as_deref()
                .and_then(|b| serde_json::from_str::<super::super::watch_lines::LineBatch>(b).ok())
                .filter(|b| b.version.is_some())
            {
                let mut batch = super::super::watch_lines::LineBatch::default();
                batch.acknowledged_version = previous.acknowledged_version;
                batch.lines = vec![super::super::watch_lines::WatchLine {
                    stream: "output".to_string(),
                    offset: pattern_match.match_offset,
                    end_offset: pattern_match.match_offset.saturating_add(1),
                    text: pattern_match.match_text.clone(),
                    count: 1,
                    unavailable: false,
                }];
                pattern_match.batch = Some(batch);
            }
        }
        if let Some(batch) = pattern_match.batch.as_mut() {
            let previous = row.match_batch.as_deref().and_then(|value| {
                serde_json::from_str::<super::super::watch_lines::LineBatch>(value).ok()
            });
            let last_version = previous
                .as_ref()
                .and_then(|batch| batch.version)
                .or_else(|| row.match_offset.map(|offset| offset.max(0) as u64));
            if row.pending_match {
                if let Some(mut pending) = previous {
                    pending.merge(batch.clone());
                    *batch = pending;
                }
            } else {
                batch.pending_id = None;
            }
            // Streams can share a byte offset, and a final partial-line flush
            // need not advance a cursor. Source offsets stay in lines; the
            // outer offset is a durable, unique acknowledgement version.
            let version = last_version
                .map(|last| last.saturating_add(1).max(pattern_match.match_offset))
                .unwrap_or(pattern_match.match_offset);
            batch.version = Some(version);
            if batch.pending_id.is_none() {
                batch.pending_id = Some(format!("{}:{version}", pattern_match.watch_id));
            }
            pattern_match.match_offset = version;
            pattern_match.context =
                crate::task_watch_lines::format_watch_line_batch(task_id, batch);
        }
        if let Some((stdout_offset, stderr_offset, pty_offset)) = cursors {
            (row.stdout_offset, row.stderr_offset) = (stdout_offset as i64, stderr_offset as i64);
            row.pty_offset = pty_offset as i64;
        }
        row.pending_match = true;
        row.match_text = Some(pattern_match.match_text.clone());
        row.match_offset = Some(pattern_match.match_offset as i64);
        row.match_context = Some(pattern_match.context.clone());
        row.match_batch = pattern_match.batch.as_ref().and_then(|batch| {
            let mut saved = batch.clone();
            // Replay keeps all pending matching rows; the live notification
            // at task exit contains only a one-line summary of dropped lines.
            saved.terminal_summary = false;
            saved.snapshot = true;
            serde_json::to_string(&saved).ok()
        });
        if pattern_match.once {
            // Once-watches stop scanning after the first hit but stay durable
            // until ack so a lost push can be re-delivered after restart.
            row.scanning = false;
        }
        if let Err(error) = crate::db::bash_watches::upsert_bash_pattern_watch(&conn, &row) {
            crate::slog_warn!(
                "persist bash_pattern_watch match failed for {}/{}: {error}",
                task_id,
                pattern_match.watch_id
            );
            return false;
        }
        pattern_match.durable_pending = true;
        true
    }

    pub(super) fn persist_task_watch_cursors(
        &self,
        session_id: &str,
        task_id: &str,
        stdout_offset: u64,
        stderr_offset: u64,
        pty_offset: u64,
    ) {
        let (stdout_offset, stderr_offset, pty_offset) =
            self.watch_replay_cursors(task_id, (stdout_offset, stderr_offset, pty_offset));
        let offsets = (stdout_offset, stderr_offset, pty_offset);
        if self
            .inner
            .persisted_watch_cursors
            .lock()
            .is_ok_and(|last| last.get(task_id) == Some(&offsets))
        {
            return;
        }
        let Some((harness, pool)) = self.db_harness_and_pool_for_task_id(session_id, task_id)
        else {
            return;
        };
        let Ok(conn) = pool.lock() else {
            return;
        };
        // Recheck after database admission: a newer scan may have committed
        // while this one waited. Resume offsets must never move backwards.
        let mut last = self
            .inner
            .persisted_watch_cursors
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let offsets = last
            .get(task_id)
            .map(|previous| {
                (
                    previous.0.max(stdout_offset),
                    previous.1.max(stderr_offset),
                    previous.2.max(pty_offset),
                )
            })
            .unwrap_or(offsets);
        if last.get(task_id) == Some(&offsets) {
            return;
        }
        if let Err(error) = crate::db::bash_watches::update_watch_offsets_for_task(
            &conn,
            &harness,
            session_id,
            task_id,
            offsets.0 as i64,
            offsets.1 as i64,
            offsets.2 as i64,
        ) {
            crate::slog_warn!("persist bash_pattern_watch cursors failed for {task_id}: {error}");
        } else {
            last.insert(task_id.to_string(), offsets);
        }
    }

    fn watch_replay_cursors(&self, task_id: &str, offsets: (u64, u64, u64)) -> (u64, u64, u64) {
        self.inner
            .watch_registry
            .lock()
            .map(|registry| {
                (
                    registry.replay_cursor(task_id, "stdout", offsets.0),
                    registry.replay_cursor(task_id, "stderr", offsets.1),
                    registry.replay_cursor(task_id, "pty", offsets.2),
                )
            })
            .unwrap_or(offsets)
    }

    pub(super) fn watch_stream_cursors(&self, task_id: &str) -> (u64, u64, u64) {
        let Ok(registry) = self.inner.watch_registry.lock() else {
            return (0, 0, 0);
        };
        let stdout = registry
            .file_cursor(&format!("{task_id}:stdout"))
            .unwrap_or(0);
        let stderr = registry
            .file_cursor(&format!("{task_id}:stderr"))
            .unwrap_or(0);
        let pty = registry.file_cursor(&format!("{task_id}:pty")).unwrap_or(0);
        (stdout, stderr, pty)
    }

    /// Acknowledge only the durable match admitted by the host. A stale offset
    /// must not clear a newer sticky match, or a sibling watch on the same task.
    pub fn ack_pattern_match_for_session(
        &self,
        session_id: &str,
        task_id: &str,
        watch_id: &str,
        match_offset: u64,
    ) -> Result<Option<PatternMatchAckResult>, String> {
        if !self.task_identity_allows_current(session_id, task_id) {
            return Ok(None);
        }
        let terminal = self
            .persisted_task_is_terminal(session_id, task_id)
            .unwrap_or(false);
        let (harness, pool) = self
            .db_harness_and_pool_for_task_id(session_id, task_id)
            .ok_or_else(|| "watch persistence unavailable".to_string())?;
        let (removed, settled) = {
            let conn = pool.lock().map_err(|error| error.to_string())?;
            let registered = crate::db::bash_watches::get_bash_pattern_watch(
                &conn, &harness, session_id, task_id, watch_id,
            )
            .map_err(|error| error.to_string())?;
            let retained = registered.is_none();
            let Some(mut row) = (match registered {
                Some(row) => Some(row),
                None => list_delivery_gaps(&conn, &harness, Some(session_id))
                    .map_err(|e| e.to_string())?
                    .into_iter()
                    .find(|row| row.task_id == task_id && row.watch_id == watch_id),
            }) else {
                return Ok(None);
            };
            if !row.pending_match
                || row.match_offset.map(|offset| offset.max(0) as u64) != Some(match_offset)
            {
                return Ok(None);
            }
            let removed = (row.once && !row.scanning) || terminal;
            crate::db::bash_watches::acknowledge_delivery(
                &conn,
                &harness,
                session_id,
                task_id,
                watch_id,
                match_offset,
                row.match_batch
                    .as_deref()
                    .and_then(|value| {
                        serde_json::from_str::<super::super::watch_lines::LineBatch>(value).ok()
                    })
                    .and_then(|batch| batch.retry_gap)
                    .as_ref(),
            )
            .map_err(|error| error.to_string())?;
            if removed {
                if retained {
                    crate::db::bash_watches::delete_delivery_gap(
                        &conn, &harness, session_id, task_id, watch_id,
                    )
                    .map_err(|e| e.to_string())?;
                } else {
                    crate::db::bash_watches::delete_bash_pattern_watch(
                        &conn, &harness, session_id, task_id, watch_id,
                    )
                    .map_err(|error| error.to_string())?;
                }
            } else {
                row.pending_match = false;
                if let Some(mut batch) = row.match_batch.as_deref().and_then(|b| {
                    serde_json::from_str::<super::super::watch_lines::LineBatch>(b).ok()
                }) {
                    batch.acknowledged_version = Some(match_offset);
                    row.match_batch = serde_json::to_string(&batch).ok();
                }
                row.match_text = None;
                row.match_offset = None;
                row.match_context = None;
                crate::db::bash_watches::upsert_bash_pattern_watch(&conn, &row)
                    .map_err(|error| error.to_string())?;
            }
            let settled = terminal
                && !crate::db::bash_watches::list_bash_pattern_watches_for_task(
                    &conn, &harness, session_id, task_id,
                )
                .map_err(|error| error.to_string())?
                .iter()
                .any(|row| row.pending_match)
                && !list_delivery_gaps(&conn, &harness, Some(session_id))
                    .map_err(|e| e.to_string())?
                    .iter()
                    .any(|row| row.task_id == task_id);
            (removed, settled)
        };
        self.sync_memory_watches_from_persistence(task_id);
        // Terminal watched tasks suppress their generic completion. Only after
        // the last pending match is acknowledged is that completion settled.
        if settled {
            if let Some(task) = self.task_for_session(task_id, session_id) {
                task.set_completion_delivered(true, self)
                    .map_err(|error| error.to_string())?;
            } else {
                self.mark_persisted_completion_delivered(session_id, task_id);
            }
            let _ = self.remove_pending_completion(task_id);
            self.clear_task_watch_state(task_id);
        }
        Ok(Some(PatternMatchAckResult {
            watch_removed: removed,
            task_settled: settled,
        }))
    }

    pub fn register_watch(
        &self,
        task_id: String,
        pattern: WatchPattern,
        once: bool,
    ) -> Result<String, &'static str> {
        self.register_watch_delivery(task_id, pattern, once, false)
    }

    pub fn register_watch_delivery(
        &self,
        task_id: String,
        pattern: WatchPattern,
        once: bool,
        each_line: bool,
    ) -> Result<String, &'static str> {
        let task = self
            .task(&task_id)
            .filter(|task| {
                super::super::TaskIdentity::allows_current(task.launching_identity.as_ref())
            })
            .ok_or("task_not_found")?;
        self.record_live_delivery_session(&task.session_id);
        validate_task_id(&task_id).map_err(|_| "invalid_task_id")?;
        let (mode, terminal_at_registration) = task
            .lock_state()
            .map(|state| {
                (
                    state.metadata.mode.clone(),
                    state.metadata.status.is_terminal(),
                )
            })
            .map_err(|_| "background_task_lock_poisoned")?;
        let mut stdout = (mode == BgMode::Pipes)
            .then(|| open_task_artifact(&task.paths, TaskArtifact::Stdout))
            .transpose()
            .map_err(|_| "artifact_refused")?;
        let mut stderr = (mode == BgMode::Pipes)
            .then(|| open_task_artifact(&task.paths, TaskArtifact::Stderr))
            .transpose()
            .map_err(|_| "artifact_refused")?;
        let mut pty = (mode == BgMode::Pty)
            .then(|| open_task_artifact(&task.paths, TaskArtifact::Pty))
            .transpose()
            .map_err(|_| "artifact_refused")?;

        let stdout_len = stdout
            .as_ref()
            .and_then(|file| file.len().ok())
            .unwrap_or(0);
        let stderr_len = stderr
            .as_ref()
            .and_then(|file| file.len().ok())
            .unwrap_or(0);
        let pty_len = pty.as_ref().and_then(|file| file.len().ok()).unwrap_or(0);
        let mut terminal_matches = Vec::new();
        let completion_registry = match self.notice_target(&task_id) {
            NoticeTarget::Elsewhere(registry) => registry,
            _ => self.clone(),
        };
        let mut completion = None;
        let watch_id = {
            let mut notice = task.lock_terminal_notification_for_watch()?;
            let mut registry = self
                .inner
                .watch_registry
                .lock()
                .map_err(|_| "watch_registry_poisoned")?;
            if let Some(watch_id) = registry.same_active(&task_id, &pattern, once, each_line) {
                return Ok(watch_id.to_owned());
            }
            let watch_id = registry.register(task_id.clone(), pattern.clone(), once)?;
            if each_line {
                registry.enable_each_line(&watch_id);
            }
            match &mode {
                BgMode::Pipes => {
                    let stdout_key = format!("{task_id}:stdout");
                    let stderr_key = format!("{task_id}:stderr");
                    if terminal_at_registration {
                        registry.set_file_cursor(&stdout_key, 0);
                        registry.set_file_cursor(&stderr_key, 0);
                    } else {
                        if registry.file_cursor(&stdout_key).is_none() {
                            registry.set_file_cursor(&stdout_key, stdout_len);
                        }
                        if registry.file_cursor(&stderr_key).is_none() {
                            registry.set_file_cursor(&stderr_key, stderr_len);
                        }
                    }
                }
                BgMode::Pty => {
                    let pty_key = format!("{task_id}:pty");
                    if terminal_at_registration {
                        registry.set_file_cursor(&pty_key, 0);
                    } else if registry.file_cursor(&pty_key).is_none() {
                        registry.set_file_cursor(&pty_key, pty_len);
                    }
                }
            }
            drop(registry);
            if terminal_at_registration {
                completion = completion_registry.take_over_terminal_notice(&task_id, &mut notice);
            }
            watch_id
        };
        if terminal_at_registration {
            #[cfg(test)]
            completion_queue::after_terminal_watch_install_for_test();
            match mode {
                BgMode::Pipes => {
                    terminal_matches.extend(self.scan_watch_file(
                        &task_id,
                        &format!("{task_id}:stdout"),
                        stdout.as_mut().unwrap(),
                        true,
                    ));
                    terminal_matches.extend(self.scan_watch_file(
                        &task_id,
                        &format!("{task_id}:stderr"),
                        stderr.as_mut().unwrap(),
                        true,
                    ));
                }
                BgMode::Pty => terminal_matches.extend(self.scan_watch_file(
                    &task_id,
                    &format!("{task_id}:pty"),
                    pty.as_mut().unwrap(),
                    true,
                )),
            }
        }

        if terminal_at_registration {
            terminal_matches.extend(self.take_watch_line_batches(&task_id, true));
        }
        let (stdout_offset, stderr_offset, pty_offset) = self.watch_stream_cursors(&task_id);
        // The watch row references the task row. A running task's row can be
        // missing (spawned before this registry had its aft.db handle, or a
        // failed write), so write it first rather than lose the watch row.
        if !terminal_at_registration {
            self.ensure_task_row(&task);
        }
        self.persist_watch_registration(
            &task.session_id,
            &task_id,
            &watch_id,
            &pattern,
            once,
            each_line,
            stdout_offset,
            stderr_offset,
            pty_offset,
        );
        let single_watch = self.active_watch_count(&task_id) == 1;
        if let Ok(mut last) = self.inner.persisted_watch_cursors.lock() {
            if single_watch {
                last.insert(task_id.clone(), (stdout_offset, stderr_offset, pty_offset));
            } else {
                last.remove(&task_id);
            }
        }

        if task.is_terminal() {
            if !terminal_at_registration {
                {
                    let mut notice = task.lock_terminal_notification_for_watch()?;
                    completion =
                        completion_registry.take_over_terminal_notice(&task_id, &mut notice);
                }
                {
                    let mut registry = self
                        .inner
                        .watch_registry
                        .lock()
                        .map_err(|_| "watch_registry_poisoned")?;
                    match mode {
                        BgMode::Pipes => {
                            registry.set_file_cursor(&format!("{task_id}:stdout"), 0);
                            registry.set_file_cursor(&format!("{task_id}:stderr"), 0);
                        }
                        BgMode::Pty => registry.set_file_cursor(&format!("{task_id}:pty"), 0),
                    }
                }
                match mode {
                    BgMode::Pipes => {
                        terminal_matches.extend(self.scan_watch_file(
                            &task_id,
                            &format!("{task_id}:stdout"),
                            stdout.as_mut().unwrap(),
                            true,
                        ));
                        terminal_matches.extend(self.scan_watch_file(
                            &task_id,
                            &format!("{task_id}:stderr"),
                            stderr.as_mut().unwrap(),
                            true,
                        ));
                    }
                    BgMode::Pty => terminal_matches.extend(self.scan_watch_file(
                        &task_id,
                        &format!("{task_id}:pty"),
                        pty.as_mut().unwrap(),
                        true,
                    )),
                }
            }

            if !terminal_at_registration {
                terminal_matches.extend(self.take_watch_line_batches(&task_id, true));
            }
            let (stdout_offset, stderr_offset, pty_offset) = self.watch_stream_cursors(&task_id);
            let (watch_controlled, watch_matched) = self.task_watch_state(&task_id);
            if terminal_matches.is_empty() && (!watch_controlled || watch_matched) {
                if watch_matched {
                    self.clear_task_watch_state(&task_id);
                }
                return Ok(watch_id);
            }

            if terminal_matches.is_empty() {
                if let Some(completion) =
                    completion.or_else(|| self.completion_snapshot_for_task(&task))
                {
                    self.record_bash_watch_exit(&completion, true);
                }
            } else {
                for pattern_match in &mut terminal_matches {
                    let mut fresh = pattern_match.clone();
                    self.persist_watch_match(
                        &task.session_id,
                        &task_id,
                        pattern_match,
                        Some((stdout_offset, stderr_offset, pty_offset)),
                    );
                    fresh.copy_delivery_identity(pattern_match);
                    self.emit_bash_pattern_match(&task.session_id, fresh);
                }
            }
            self.clear_task_watch_state(&task_id);
        }

        Ok(watch_id)
    }

    pub fn unregister_watch(&self, task_id: &str, watch_id: &str) {
        let session_id = self.registered_task_session(task_id);
        if let Ok(mut registry) = self.inner.watch_registry.lock() {
            registry.unregister(task_id, watch_id);
        }
        if let Some(session_id) = session_id {
            self.delete_persisted_watch(&session_id, task_id, watch_id);
        }
    }

    pub fn active_watch_count(&self, task_id: &str) -> usize {
        self.inner
            .watch_registry
            .lock()
            .map(|registry| registry.active_count(task_id))
            .unwrap_or(0)
    }

    pub(super) fn task_watch_state(&self, task_id: &str) -> (bool, bool) {
        self.inner
            .watch_registry
            .lock()
            .map(|registry| {
                (
                    registry.has_controlled_task(task_id),
                    registry.has_matched_task(task_id),
                )
            })
            .unwrap_or((false, false))
    }

    pub(super) fn task_has_watch_control(&self, task_id: &str) -> bool {
        self.inner
            .watch_registry
            .lock()
            .map(|registry| registry.has_controlled_task(task_id))
            .unwrap_or(false)
    }

    pub(super) fn clear_task_watch_state(&self, task_id: &str) {
        if let Ok(mut registry) = self.inner.watch_registry.lock() {
            registry.clear_task(task_id);
        }
    }

    pub(super) fn take_watch_line_batches(
        &self,
        task_id: &str,
        terminal: bool,
    ) -> Vec<PatternMatch> {
        // Each substring watch's own pattern, read before taking batches
        // because a once watch is unregistered as its batch is taken.
        let mut needles = HashMap::new();
        let mut batches = self
            .inner
            .watch_registry
            .lock()
            .map(|mut registry| {
                for spec in registry.watch_specs(task_id) {
                    if let WatchPattern::Substring(needle) = spec.pattern {
                        needles.insert(spec.watch_id, needle);
                    }
                }
                registry.take_line_batches(task_id, terminal)
            })
            .unwrap_or_default();
        let task = self.task(task_id);
        for matched in &mut batches {
            let needle = needles.get(&matched.watch_id);
            if let Some(batch) = matched.batch.as_mut() {
                for line in &mut batch.lines {
                    let artifact = match line.stream.as_str() {
                        "stderr" => TaskArtifact::Stderr,
                        "pty" => TaskArtifact::Pty,
                        _ => TaskArtifact::Stdout,
                    };
                    // Render only retained rows, after releasing the scanner lock. The
                    // preview reader supplies the secret halo before redacting a line.
                    match self.masked_watch_range_checked(
                        task_id,
                        artifact,
                        line.offset,
                        line.end_offset,
                    ) {
                        Ok(text) => {
                            let masked = text.trim_end_matches('\n');
                            // The row still holds the raw line it was matched on.
                            line.text = match needle {
                                Some(needle) => completion_preview::keep_pattern_visible(
                                    &line.text, masked, needle,
                                ),
                                None => masked.to_string(),
                            };
                        }
                        Err(unavailable) if unavailable.line_limit => {
                            line.unavailable = true;
                            let limit = completion_preview::WATCH_PREVIEW_LINE_CAP_BYTES;
                            batch.masking_limit_bytes = Some(limit as u64);
                            line.text = super::super::watch_lines::unavailable_match_text(
                                line.count, limit,
                            );
                        }
                        Err(unavailable) if unavailable.restart => {
                            let output_file = task.as_ref().map(|task| match artifact {
                                TaskArtifact::Stderr => task.paths.stderr.as_path(),
                                TaskArtifact::Pty => task.paths.pty.as_path(),
                                _ => task.paths.stdout.as_path(),
                            });
                            line.text = completion_preview::restart_watch_notice(output_file);
                        }
                        Err(unavailable) => line.text = unavailable.reason.to_string(),
                    }
                }
                matched.context = crate::task_watch_lines::format_watch_line_batch(task_id, batch);
            }
        }
        batches
    }

    pub(super) fn rearm_persisted_watches(&self, task: &Arc<BgTask>) {
        let Some((harness, pool)) = self.db_harness_and_pool_for_task(task) else {
            return;
        };
        let rows = {
            let Ok(conn) = pool.lock() else {
                return;
            };
            match crate::db::bash_watches::list_bash_pattern_watches_for_task(
                &conn,
                &harness,
                &task.session_id,
                &task.task_id,
            ) {
                Ok(rows) if !rows.is_empty() => rows,
                _ => return,
            }
        };

        let mode = match task.lock_state() {
            Ok(state) => state.metadata.mode.clone(),
            Err(_) => return,
        };
        let terminal = task
            .lock_state()
            .map(|state| state.metadata.status.is_terminal())
            .unwrap_or(false);
        let completion_delivered = task
            .lock_state()
            .map(|state| state.metadata.completion_delivered)
            .unwrap_or(true);

        let mut stdout = (mode == BgMode::Pipes)
            .then(|| open_task_artifact(&task.paths, TaskArtifact::Stdout))
            .transpose()
            .ok()
            .flatten();
        let mut stderr = (mode == BgMode::Pipes)
            .then(|| open_task_artifact(&task.paths, TaskArtifact::Stderr))
            .transpose()
            .ok()
            .flatten();
        let mut pty = (mode == BgMode::Pty)
            .then(|| open_task_artifact(&task.paths, TaskArtifact::Pty))
            .transpose()
            .ok()
            .flatten();

        // Read each stream's bytes before its saved cursor before taking the
        // watch registry lock; they resume the scans' overlap.
        let resumed = watch_scan::resumed_cursors(
            task,
            &mode,
            &rows[0],
            [&mut stdout, &mut stderr, &mut pty],
        );
        let mut pending_to_emit = Vec::new();
        let mut gap_matches = Vec::new();
        {
            let Ok(mut registry) = self.inner.watch_registry.lock() else {
                return;
            };
            // All rows for a task share stream cursors; take them from the first row.
            let first = &rows[0];
            if let Ok(mut last) = self.inner.persisted_watch_cursors.lock() {
                last.insert(
                    task.task_id.clone(),
                    (
                        first.stdout_offset.max(0) as u64,
                        first.stderr_offset.max(0) as u64,
                        first.pty_offset.max(0) as u64,
                    ),
                );
            }
            for (key, offset, before) in &resumed {
                registry.restore_file_cursor(key, *offset, before, !terminal);
            }
            for row in &rows {
                let Ok(pattern) = WatchPattern::from_persisted(&row.pattern_kind, &row.pattern)
                else {
                    crate::slog_warn!(
                        "skipping unreadable persisted watch {}/{}",
                        row.task_id,
                        row.watch_id
                    );
                    continue;
                };
                if let Err(error) = registry.restore(
                    row.watch_id.clone(),
                    row.task_id.clone(),
                    pattern,
                    row.once,
                    row.scanning,
                ) {
                    crate::slog_warn!(
                        "failed to restore watch {}/{}: {error}",
                        row.task_id,
                        row.watch_id
                    );
                    continue;
                }
                if row.each_line && row.scanning {
                    registry.enable_each_line(&row.watch_id);
                }
                if row.pending_match {
                    if let (Some(match_text), Some(match_offset), Some(context)) = (
                        row.match_text.clone(),
                        row.match_offset,
                        row.match_context.clone(),
                    ) {
                        let batch = row.match_batch.as_deref().and_then(|batch| {
                            serde_json::from_str::<super::super::watch_lines::LineBatch>(batch).ok()
                        });
                        pending_to_emit.push(PatternMatch {
                            durable_pending: true,
                            watch_id: row.watch_id.clone(),
                            task_id: row.task_id.clone(),
                            match_text,
                            match_offset: match_offset.max(0) as u64,
                            context,
                            once: row.once
                                && !row.scanning
                                && batch.as_ref().is_none_or(|b| b.has_matches()),
                            batch,
                            // The saved match text and context were rendered
                            // before this row was reloaded.
                            literal_pattern: false,
                        });
                    }
                }
            }

            // Gap bytes are read after releasing the registry lock.
        }
        let should_gap_scan =
            rows.iter().any(|row| row.scanning) && !pending_to_emit.iter().any(|m| m.once);
        if should_gap_scan {
            match mode {
                BgMode::Pipes => {
                    if let (Some(stdout), Some(stderr)) = (stdout.as_mut(), stderr.as_mut()) {
                        gap_matches.extend(self.scan_watch_file(
                            &task.task_id,
                            &format!("{}:stdout", task.task_id),
                            stdout,
                            true,
                        ));
                        gap_matches.extend(self.scan_watch_file(
                            &task.task_id,
                            &format!("{}:stderr", task.task_id),
                            stderr,
                            true,
                        ));
                    }
                }
                BgMode::Pty => {
                    if let Some(pty) = pty.as_mut() {
                        gap_matches.extend(self.scan_watch_file(
                            &task.task_id,
                            &format!("{}:pty", task.task_id),
                            pty,
                            true,
                        ));
                    }
                }
            }
        }

        let (stdout_offset, stderr_offset, pty_offset) = self.watch_stream_cursors(&task.task_id);
        gap_matches.extend(self.take_watch_line_batches(&task.task_id, terminal));
        for pattern_match in &mut gap_matches {
            self.persist_watch_match(
                &task.session_id,
                &task.task_id,
                pattern_match,
                Some((stdout_offset, stderr_offset, pty_offset)),
            );
        }
        if !gap_matches.is_empty() || rows.iter().any(|row| row.scanning) {
            self.persist_task_watch_cursors(
                &task.session_id,
                &task.task_id,
                stdout_offset,
                stderr_offset,
                pty_offset,
            );
        }

        for fresh in gap_matches.iter().filter(|matched| matched.batch.is_some()) {
            pending_to_emit.retain(|pending| pending.watch_id != fresh.watch_id);
            pending_to_emit.push(fresh.clone());
        }
        // Prefer a single delivery: pending re-push first, else fresh gap matches.
        let emitted_pending = !pending_to_emit.is_empty();
        let to_emit = if emitted_pending {
            pending_to_emit
        } else {
            gap_matches
        };
        for pattern_match in to_emit {
            self.emit_bash_pattern_match(&task.session_id, pattern_match);
        }

        if !terminal {
            return;
        }

        let (watch_controlled, watch_matched) = self.task_watch_state(&task.task_id);
        if !watch_controlled {
            return;
        }
        if watch_matched {
            // The pending pattern row is the durable item, so do not also drain a
            // generic completion for the same terminal task.
            let _ = self.remove_pending_completion(&task.task_id);
            return;
        }
        if completion_delivered {
            // Already acked before restart — drop durable rows and memory state.
            self.clear_task_watch_state(&task.task_id);
            self.delete_persisted_watches_for_task(&task.session_id, &task.task_id);
            return;
        }
        if let Some(completion) = self
            .remove_pending_completion(&task.task_id)
            .or_else(|| self.completion_snapshot_for_task(task))
        {
            self.record_bash_watch_exit(&completion, true);
        }
        // Keep durable watches until bash_ack_completions confirms delivery.
        self.clear_task_watch_state(&task.task_id);
    }

    fn emit_bash_watch_erased(&self, session_id: &str, task_id: &str, watch_id: &str) {
        if !self.originating_session_has_live_route(session_id) {
            return;
        }
        let Ok(progress_sender) = self
            .inner
            .progress_sender
            .lock()
            .map(|sender| sender.clone())
        else {
            return;
        };
        let Some(sender) = progress_sender.as_ref() else {
            return;
        };
        let mut frame = BashPatternMatchFrame::watch_target_erased(
            task_id,
            session_id,
            watch_id,
            WATCH_TARGET_ERASED_TEXT,
            WATCH_TARGET_ERASED_CONTEXT,
        );
        frame.launching_identity = self.task_launching_identity(session_id, task_id);
        sender(PushFrame::BashPatternMatch(frame));
    }

    pub(super) fn record_bash_watch_exit(&self, completion: &BgCompletion, emit_frame: bool) {
        let status = completion_status_text(&completion.status, completion.exit_code);
        let preview = completion.output_preview.trim_end();
        let mut context = format!("task {} exited ({status})", completion.task_id);
        let unread = watch_scan::unreadable_streams_note(&completion.task_id);
        for line in [Some(preview), unread.as_deref()].into_iter().flatten() {
            if !line.is_empty() {
                context = format!("{context}\n{line}");
            }
        }
        let mut frame = BashPatternMatchFrame::task_exit(
            completion.task_id.clone(),
            completion.session_id.clone(),
            format!("exited ({status})"),
            context,
        );
        frame.launching_identity = completion.launching_identity.clone();
        frame.durable_pending = self.persist_bash_watch_exit(&frame);
        if emit_frame {
            self.emit_bash_watch_exit(frame);
        }
    }

    fn persist_bash_watch_exit(&self, frame: &BashPatternMatchFrame) -> bool {
        let Some((harness, pool)) =
            self.db_harness_and_pool_for_task_id(&frame.session_id, &frame.task_id)
        else {
            return false;
        };
        let Ok(conn) = pool.lock() else {
            return false;
        };
        let Ok(mut rows) = crate::db::bash_watches::list_bash_pattern_watches_for_task(
            &conn,
            &harness,
            &frame.session_id,
            &frame.task_id,
        ) else {
            return false;
        };
        let Some(mut row) = rows
            .iter()
            .position(|row| row.match_text.as_deref() == Some(WATCH_TASK_EXIT_TEXT))
            .map(|index| rows.swap_remove(index))
            .or_else(|| rows.into_iter().next())
        else {
            return false;
        };
        row.scanning = false;
        row.pending_match = true;
        row.match_text = Some(WATCH_TASK_EXIT_TEXT.to_string());
        row.match_offset = Some(0);
        row.match_context = Some(frame.context.clone());
        if let Err(error) = crate::db::bash_watches::upsert_bash_pattern_watch(&conn, &row) {
            crate::slog_warn!(
                "persist bash watch task-exit failed for {}/{}: {error}",
                frame.task_id,
                row.watch_id
            );
            return false;
        }
        true
    }

    fn emit_bash_watch_exit(&self, frame: BashPatternMatchFrame) {
        if frame.launching_identity.is_none()
            && !self.originating_session_has_live_route(&frame.session_id)
        {
            return;
        }
        let Ok(progress_sender) = self
            .inner
            .progress_sender
            .lock()
            .map(|sender| sender.clone())
        else {
            return;
        };
        let Some(sender) = progress_sender.as_ref() else {
            return;
        };
        sender(PushFrame::BashPatternMatch(frame));
    }
}
