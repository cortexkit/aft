//! Task status, observations, and snapshots used by background task queries.

use super::completion_preview::{RESTART_PREVIEW_WITHHELD, TRUNCATED_PREVIEW_WITHHELD};
use super::task_types::CachedTaskDisplayText;
use super::*;

#[cfg(test)]
#[path = "display_text_tests.rs"]
mod display_text_tests;

#[cfg(test)]
thread_local! {
    static DISPLAY_REDACTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn display_text(
    metadata: &PersistedTask,
    secrets: Option<&crate::log_redact::SecretValues>,
    text: &str,
) -> Option<String> {
    if secret_rules::placeholder::contains_placeholder_prefix_loose(text)
        || (secrets.is_none() && !metadata.has_safe_completion_redaction_after_restart())
    {
        return None;
    }
    #[cfg(test)]
    DISPLAY_REDACTIONS.with(|count| count.set(count.get() + 1));
    // Mask task-specific values before the shell-word redactor can split them
    // across a replacement. A ticket scan that exhausts its budget withholds the text.
    let text = secrets.map_or(std::borrow::Cow::Borrowed(text), |secrets| {
        secrets.redact(text)
    });
    let text = crate::log_redact::redact_ticket_digest(
        &text,
        metadata.completion_ticket_digest.as_deref(),
    )
    .ok()?;
    Some(crate::log_redact::redact_command(&text).into_owned())
}

pub(super) fn notice_display_command(
    metadata: &PersistedTask,
    task: Option<&BgTask>,
) -> Option<String> {
    // Standalone OpenCode may not tag its tasks. Explicitly identified other
    // hosts and runner or awaited deliveries never use this title field.
    if metadata.harness.as_deref().is_some_and(|h| h != "opencode")
        || metadata
            .launching_raw_harness
            .as_deref()
            .is_some_and(|h| h != "opencode")
        || metadata
            .launching_identity
            .as_ref()
            .is_some_and(|identity| identity.harness != "opencode")
        || metadata.runner_notice_policy.is_some()
        || metadata.suppresses_legacy_completion()
    {
        return None;
    }
    let secrets = task
        .map(|task| task.completion_secrets.try_lock())
        .transpose()
        .ok()?;
    let redacted = display_text(
        metadata,
        secrets.as_deref().and_then(Option::as_ref),
        &metadata.command,
    )?;
    // Cutting the input before masking could hide the rest of a secret from the redactor.
    let line = redacted
        .split(['\r', '\n', '\u{2028}', '\u{2029}'])
        .next()?;
    let end = line
        .char_indices()
        .nth(60)
        .map_or(line.len(), |(end, _)| end);
    let label = &line[..end];
    (!label.trim().is_empty()).then(|| label.to_owned())
}

pub(super) fn completion_display_command(
    metadata: &PersistedTask,
    task: Option<&BgTask>,
) -> Option<String> {
    if !metadata.notify_on_completion || metadata.completion_delivered {
        return None;
    }
    notice_display_command(metadata, task)
}

impl BgTask {
    pub(super) fn cached_display_text(
        &self,
        state: &BgTaskState,
    ) -> (Option<String>, Option<String>) {
        // An output masker can hold this lock. Without the current values we
        // can't confirm that cached text covers every secret, so withhold it.
        let Ok(secrets) = self.completion_secrets.try_lock() else {
            return (None, None);
        };
        let metadata = &state.metadata;
        if secrets.is_none() && !metadata.has_safe_completion_redaction_after_restart() {
            return (None, None);
        }

        let generation = secrets
            .as_ref()
            .map(crate::log_redact::SecretValues::generation);
        let mut cache = state.display_text_cache.borrow_mut();
        // Command and description are fixed at launch. Only the exact values
        // and ticket digest can change how those launch facts are redacted.
        if let Some(entry) = cache.as_ref().filter(|entry| {
            entry.secret_generation == generation
                && entry.ticket_digest == metadata.completion_ticket_digest
        }) {
            return entry.text.clone();
        }

        let mask = |text: &str| display_text(metadata, secrets.as_ref(), text);
        let text = (
            mask(&metadata.command),
            metadata
                .shell_call
                .as_ref()
                .and_then(|call| mask(call.description.as_deref()?)),
        );
        *cache = Some(Box::new(CachedTaskDisplayText {
            secret_generation: generation,
            ticket_digest: metadata.completion_ticket_digest.clone(),
            text: text.clone(),
        }));
        text
    }
}

pub(super) fn terminal_db_row_snapshot(
    row: BashTaskRow,
    metadata: PersistedTask,
) -> BgTaskSnapshot {
    let existing_path = |path: Option<String>| {
        path.filter(|path| {
            fs::metadata(path)
                .map(|metadata| metadata.is_file())
                .unwrap_or(false)
        })
    };
    let mut snapshot = terminal_metadata_snapshot(metadata);
    snapshot.output_path = existing_path(row.stdout_path);
    snapshot.stderr_path = existing_path(row.stderr_path);
    snapshot
}

/// Terminal facts without command output or artifact access. The normal
/// snapshot renderer fills those details once they are available.
pub(super) fn terminal_metadata_snapshot(metadata: PersistedTask) -> BgTaskSnapshot {
    let duration_ms = metadata.duration_ms.or_else(|| {
        metadata
            .finished_at
            .map(|finished_at| finished_at.saturating_sub(metadata.started_at))
    });
    let live_descendants_summary = live_descendants_summary(&metadata);
    let live_descendants_unavailable = live_descendants_unavailable(&metadata);
    let hard_kill = HardKillDeadline::reported(&metadata, metadata.default_hard_kill);
    let remote_refusal = remote::remote_refusal(&metadata);
    let remote_inputs_captured = metadata
        .remote
        .as_ref()
        .filter(|r| r.explicit_runon)
        .map(|r| r.accepted);
    let remote_inputs_copied = metadata.remote.as_ref().is_some_and(|r| r.inputs_copied());
    let remote_job_id = remote_job_id(&metadata);
    let remote_oom_kill = remote::remote_oom_kill(&metadata);
    let remote_result_warning = remote::remote_result_warning(&metadata);
    let display_command = display_text(&metadata, None, &metadata.command);
    let description = metadata
        .shell_call
        .as_ref()
        .and_then(|call| display_text(&metadata, None, call.description.as_deref()?));
    BgTaskSnapshot {
        #[cfg(unix)]
        program_door_result_note: super::program_starts::rendered_door_results(&metadata, None),
        #[cfg(not(unix))]
        program_door_result_note: None,
        execution_mode: metadata.execution_mode.clone(),
        sudo_refusal: metadata.sudo_refusal.clone(),
        app_launch_blocked: metadata.app_launch_blocked,
        escape_advice: crate::bash_background::closed_login::EscapeAdvice::for_task(&metadata),
        missed_login: metadata.missed_login.clone(),
        saved_key_write_refused: metadata.sandbox_saved_key_raised
            && metadata.saved_key_write_refused,
        secret_restart_notice_at: metadata.secret_restart_notice_at(),
        macos_exec_refusal: metadata.macos_exec_refusal,
        windows_change_refusal: metadata.windows_change_refusal,
        windows_msys_refusal: metadata.windows_msys_refusal,
        linux_namespace_refusal: metadata.linux_namespace_refusal.clone(),
        settings_protection_notice: metadata.settings_protection_notice,
        changed_files: None,
        info: BgTaskInfo {
            task_id: metadata.task_id,
            status: metadata.status,
            command: metadata.command,
            mode: metadata.mode.clone(),
            started_at: metadata.started_at,
            duration_ms,
            status_reason: metadata.status_reason,
        },
        display_command,
        description,
        finished_at: metadata.finished_at,
        exit_code: metadata.exit_code,
        timeout_cleanup: metadata.timeout_cleanup,
        timeout_waiting_on_local_approval: metadata.timeout_waiting_on_local_approval,
        ssh_disconnect_after_question: metadata.ssh_disconnect_after_question,
        exit_marker_unavailable: metadata.exit_marker_unavailable,
        child_pid: metadata.child_pid,
        workdir: metadata.workdir.display().to_string(),
        output_preview: String::new(),
        bash_output_list_envelope: None,
        output_truncated: false,
        output_path: None,
        output_incomplete: metadata.output_incomplete,
        stderr_path: None,
        pty_rows: (metadata.mode == BgMode::Pty).then_some(metadata.pty_rows.unwrap_or(24)),
        pty_cols: (metadata.mode == BgMode::Pty).then_some(metadata.pty_cols.unwrap_or(80)),
        pty_screen: None,
        scanner_report: metadata.scanner_report,
        sandbox_native: metadata.sandbox_native,
        sandbox_unavailable: false,
        remote_refusal,
        remote_oom_kill,
        remote_result_warning,
        remote_inputs_captured,
        remote_inputs_copied,
        phase: None,
        live_descendants: metadata.live_descendants.clone(),
        live_descendants_omitted: metadata.live_descendants_omitted,
        live_descendants_unavailable,
        live_descendants_summary,
        kill_signaled: false,
        kill_reached: 0,
        kill_state_warning: None,
        remote_cancel: None,
        stop_evidence: None,
        hard_kill,
        elapsed_ms: None,
        remote_job_id,
        remote_phase_note: None,
        remote_not_started: false,
    }
}

/// A remote task's job ID as text; `None` for a local task or a remote one
/// the runner has not accepted yet.
pub(super) fn remote_job_id(metadata: &PersistedTask) -> Option<String> {
    metadata
        .remote
        .as_ref()
        .and_then(|remote| remote.job_id)
        .map(|job_id| job_id.to_string())
}

impl BgTaskRegistry {
    /// Resolve a runner job alias only within the caller's own task records.
    /// Leave misses unchanged so the tool's ordinary task-not-found path applies.
    pub fn resolve_task_reference(
        &self,
        reference: &str,
        session: &str,
        storage_dir: &Path,
    ) -> String {
        let Ok(job_id) = crate::exec_remote::types::Uuid::parse_str(reference) else {
            return reference.to_owned();
        };
        let matches = |metadata: &PersistedTask| {
            metadata.session_id == session
                && super::super::TaskIdentity::allows_current(metadata.launching_identity.as_ref())
                && metadata.remote.as_ref().and_then(|remote| remote.job_id) == Some(job_id)
        };
        for task in self.task_arcs() {
            if task.session_id == session {
                if let Ok(state) = task.lock_state() {
                    if matches(&state.metadata) {
                        return task.task_id.clone();
                    }
                }
            }
        }
        let compacted = self.compact_tasks_where(|entry| {
            entry.remote_job_id == Some(job_id) && entry.visible_to(session)
        });
        if let Some(entry) = compacted.first() {
            return entry.task_id.clone();
        }
        // Stored task files can be newer than the database or not loaded yet.
        // Read only this session; resolving an alias must not start recovery.
        let dir = session_tasks_dir(storage_dir, session);
        let Ok((task_ids, _)) = discover_task_ids(&dir) else {
            return reference.to_owned();
        };
        // The database only says which file to read first. The file decides,
        // and without a hint that holds, all files are read.
        let hinted = self.tasks_with_job_in_row(&task_ids, session, job_id);
        let (first, others): (Vec<_>, Vec<_>) = task_ids
            .into_iter()
            .partition(|task_id| hinted.contains(task_id));
        first
            .into_iter()
            .chain(others)
            .find(|task_id| {
                resolve_uninitialized_task_layout(&dir, task_id)
                    .and_then(|task| read_task_at(&task))
                    .is_ok_and(|metadata| metadata.task_id == *task_id && matches(&metadata))
            })
            .unwrap_or_else(|| reference.to_owned())
    }

    /// Which of `task_ids` have a database row that holds the runner job
    /// `job_id`. Empty when the database can't say.
    fn tasks_with_job_in_row(
        &self,
        task_ids: &[String],
        session: &str,
        job_id: crate::exec_remote::types::Uuid,
    ) -> Vec<String> {
        /// Rows read in one hold of the connection, which every session shares.
        const ROWS_PER_HOLD: usize = 128;
        let pool = self.inner.db_pool.read().ok().and_then(|pool| pool.clone());
        let Some(pool) = pool else {
            return Vec::new();
        };
        // As `RemoteTask` is saved. A command that only mentions the job has
        // its quotes escaped in the row, so it doesn't match.
        let saved = format!("\"job_id\":\"{job_id}\"");
        for names in task_ids.chunks(ROWS_PER_HOLD) {
            let Ok(conn) = pool.lock() else {
                return Vec::new();
            };
            let found =
                crate::db::bash_tasks::task_ids_with_metadata_text(&conn, session, names, &saved);
            drop(conn);
            match found {
                Ok(found) if found.is_empty() => {}
                Ok(found) => return found,
                Err(error) => {
                    crate::slog_warn!("runner job lookup in the task database failed: {error}");
                    return Vec::new();
                }
            }
        }
        Vec::new()
    }

    /// `None` means this was not an explicit runon request. Local commands and
    /// commands routed remotely by legacy configuration retain immediate launches.
    pub fn runon_launch_pending(&self, task_id: &str, session: &str) -> Option<bool> {
        let task = self.task_for_session(task_id, session)?;
        let state = task.lock_state().ok()?;
        state
            .metadata
            .remote
            .as_ref()
            .filter(|r| r.explicit_runon)?;
        Some(!task.remote_launch_ready.load(Ordering::Acquire))
    }

    /// Whether the runner accepted the job. A runner that doesn't report when it
    /// copied the files (`runon_inputs_copied`) proves that only by accepting;
    /// the dispatch worker can also finish after an uncaptured refusal or error.
    pub fn runon_inputs_captured(&self, task_id: &str, session: &str) -> Option<bool> {
        let task = self.task_for_session(task_id, session)?;
        let state = task.lock_state().ok()?;
        let remote = state
            .metadata
            .remote
            .as_ref()
            .filter(|r| r.explicit_runon)?;
        Some(remote.accepted)
    }

    /// Whether the build server said it has its copy of the task's files.
    pub fn runon_inputs_copied(&self, task_id: &str, session: &str) -> bool {
        self.task_for_session(task_id, session).is_some_and(|task| {
            task.lock_state().is_ok_and(|state| {
                let remote = state.metadata.remote.as_ref();
                remote.is_some_and(|remote| remote.inputs_copied())
            })
        })
    }

    pub fn runon_launch_state(&self, task_id: &str, session: &str) -> Option<RunonLaunchState> {
        let task = self.task_for_session(task_id, session)?;
        let launch = task.runon_launch_state.lock().ok()?.clone()?;
        Some(RunonLaunchState {
            accepted: launch.accepted,
            inputs_copied: launch.inputs_copied,
            progress: launch.progress,
            admission_note: launch.admission_progress.as_ref().map(|progress| {
                progress.render(remote::admission_now_ms(Some(&task.project_root)))
            }),
            terminal: launch.terminal,
        })
    }

    /// Whether the last published state of a `runon` task shows no sign that its
    /// command started. Reads no task state, so a deadline reply can ask.
    pub fn runon_not_started(&self, task_id: &str, session: &str) -> bool {
        self.task_for_session(task_id, session).is_some_and(|task| {
            let launch = task.runon_launch_state.lock();
            launch.is_ok_and(|launch| launch.as_ref().is_some_and(|launch| launch.not_started))
        })
    }

    pub fn drain_reply_cache(&self, task_id: &str, session: &str) -> BashDrainReplyCache {
        // The published values of a compact task come back with its record,
        // which must live until the caller holds the slot it publishes to.
        let _loaded = self
            .compact_task(task_id)
            .and_then(|entry| self.load_compact_task(&entry));
        self.drain_reply_slot(task_id, session)
    }

    /// Drop the slot of a task that is no longer held in full, unless a caller
    /// still holds its cache.
    pub(super) fn forget_unused_drain_reply_slot(&self, task_id: &str, session: &str) {
        let mut slots = self
            .inner
            .drain_reply_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (task_id.to_owned(), session.to_owned());
        if slots.get(&key).is_some_and(|slot| slot.strong_count() == 0) {
            slots.remove(&key);
        }
    }

    /// The reply cache shared by everything that names this task, without
    /// loading the task.
    pub(super) fn drain_reply_slot(&self, task_id: &str, session: &str) -> BashDrainReplyCache {
        // Startup can hand back an ID before inserting the task. Keep that
        // target and the eventual task on the same slot, without retaining
        // cache values after both have gone away.
        let mut slots = self
            .inner
            .drain_reply_slots
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (task_id.to_owned(), session.to_owned());
        if let Some(cache) = slots.get(&key).and_then(std::sync::Weak::upgrade) {
            return BashDrainReplyCache(cache);
        }
        slots.retain(|_, slot| slot.strong_count() > 0);
        let cache = BashDrainReplyCache::default();
        slots.insert(key, Arc::downgrade(&cache.0));
        cache
    }

    pub(super) fn new_drain_reply_cache(
        &self,
        metadata: &PersistedTask,
        renewable: bool,
    ) -> BashDrainReplyCache {
        let cache = self.drain_reply_slot(&metadata.task_id, &metadata.session_id);
        cache.publish_metadata(metadata, renewable);
        cache
    }

    pub fn is_remote_task(&self, task_id: &str, session: &str) -> bool {
        self.task_for_session(task_id, session)
            .is_some_and(|t| t.lock_state().is_ok_and(|s| s.metadata.remote.is_some()))
    }

    /// A remote task's job ID and phase; `None` for a local task.
    pub fn remote_progress(&self, task_id: &str, session: &str) -> Option<remote::RemoteProgress> {
        self.task_for_session(task_id, session)?
            .lock_state()
            .ok()?
            .metadata
            .remote
            .as_ref()
            .map(remote::RemoteProgress::of)
    }

    pub fn observed_status(
        &self,
        task_id: &str,
        session_id: &str,
        preview_bytes: usize,
    ) -> Option<BgTaskSnapshot> {
        validate_task_id(task_id).ok()?;
        let task = self.task_for_session(task_id, session_id)?;
        Some(self.snapshot_with_terminal_cache(&task, preview_bytes))
    }

    /// Prefer the bounded completion preview for an owning terminal watch.
    pub fn apply_terminal_watch_preview(&self, session_id: &str, snapshot: &mut BgTaskSnapshot) {
        if !snapshot.info.status.is_terminal() || snapshot.info.mode != BgMode::Pipes {
            return;
        }
        let Some(task) = self.task_for_session(&snapshot.info.task_id, session_id) else {
            return;
        };
        let Ok(state) = task.lock_state() else {
            return;
        };
        let metadata = state.metadata.clone();
        drop(state);
        let cached = super::recovery_hints::use_shared_recovery_preview()
            .then(|| self.saved_completion_preview(&metadata))
            .flatten();
        let mut preview = cached.unwrap_or_else(|| {
            let cache = self.ensure_terminal_output_cache(&task);
            self.completion_output(&metadata, cache.as_ref(), Some(&task.paths))
        });
        if [RESTART_PREVIEW_WITHHELD, TRUNCATED_PREVIEW_WITHHELD]
            .iter()
            .any(|reason| preview.output_preview.lines().any(|line| line == *reason))
        {
            return;
        }
        if snapshot.info.status == BgTaskStatus::Failed {
            self.deduplicate_remote_refusal(
                &metadata,
                &mut preview.output_preview,
                &mut snapshot.info.status_reason,
                true,
            );
        }
        snapshot.output_preview = preview.output_preview;
        snapshot.output_truncated = preview.output_truncated;
        snapshot.bash_output_list_envelope = preview.bash_output_list_envelope;
    }

    /// Read existing task facts and output without adopting, polling, renewing,
    /// acknowledging, or populating output caches. If the task is not already
    /// registered, read its session's persisted bundle without starting recovery
    /// and its watchdog.
    pub fn observation_status(
        &self,
        task_id: &str,
        session_id: &str,
        project_root: Option<&Path>,
        storage_dir: &Path,
        preview_bytes: usize,
    ) -> Option<(BgTaskSnapshot, TaskPaths)> {
        validate_task_id(task_id).ok()?;
        if let Some(task) = self.task_for_session(task_id, session_id) {
            let mut snapshot = task.snapshot(0);
            if snapshot.info.mode == BgMode::Pipes && preview_bytes > 0 {
                (snapshot.output_preview, snapshot.output_truncated) = self.agent_pipe_preview(
                    task_id,
                    session_id,
                    Some(&task.paths),
                    !snapshot.info.status.is_terminal(),
                    preview_bytes,
                );
            }
            return Some((snapshot, task.paths.clone()));
        }
        if let Some(entry) = self.compact_task_for_session(task_id, session_id) {
            return Some((self.snapshot_without_saved_files(&entry), entry.paths()));
        }
        let resolved =
            resolve_task_layout(&session_tasks_dir(storage_dir, session_id), task_id).ok()?;
        let mut metadata = read_task_at(&resolved).ok()?;
        if metadata.session_id != session_id
            || !super::super::TaskIdentity::allows_current(metadata.launching_identity.as_ref())
            || metadata.task_id != task_id
            || project_root.is_some_and(|root| {
                metadata.project_root.as_deref().map(canonicalized_path)
                    != Some(canonicalized_path(root))
            })
        {
            return None;
        }
        if !metadata.is_terminal() {
            #[cfg(unix)]
            let drained =
                super::super::detached_output::replay_status(&mut metadata, &resolved.paths);
            #[cfg(not(unix))]
            let drained = true;
            if let Some(marker) = read_exit_marker(&resolved.paths)
                .ok()
                .flatten()
                .filter(|_| drained)
            {
                metadata =
                    terminal_metadata_from_found_marker(metadata, &resolved.paths, marker, None);
            }
        }
        let elapsed_ms =
            (!metadata.is_terminal()).then(|| unix_millis().saturating_sub(metadata.started_at));
        let row = metadata.to_bash_task_row("", &resolved.paths).ok()?;
        let mut snapshot = terminal_db_row_snapshot(row, metadata);
        if snapshot.info.mode == BgMode::Pipes && preview_bytes > 0 {
            (snapshot.output_preview, snapshot.output_truncated) = self.agent_pipe_preview(
                task_id,
                session_id,
                Some(&resolved.paths),
                !snapshot.info.status.is_terminal(),
                preview_bytes,
            );
        }
        snapshot.elapsed_ms = elapsed_ms;
        Some((snapshot, resolved.paths))
    }

    pub fn observation_artifact_page_until(
        &self,
        paths: TaskPaths,
        artifact: TaskArtifact,
        offset: u64,
        deadline: Instant,
    ) -> std::io::Result<ArtifactPage> {
        let dir = paths.dir.clone();
        crate::bounded_io::run(&dir, Some(deadline), move |_| {
            super::super::capture_cut::read_page_with(&paths, artifact, offset, || {})
        })
    }

    /// Explain failed adoption without importing a task from another namespace.
    pub fn unadopted_task_message(
        &self,
        task_id: &str,
        session_id: &str,
        project_root: &Path,
    ) -> Option<String> {
        if !self.task_identity_allows_current(session_id, task_id) {
            return None;
        }
        validate_task_id(task_id).ok()?;
        let pool = self.inner.db_pool.read().ok()?.clone()?;
        let conn = pool.lock().ok()?;
        let project_key = crate::path_identity::project_scope_key(project_root);
        conn.query_row(
            "SELECT harness, stdout_path, stderr_path FROM bash_tasks WHERE task_id = ?1 AND session_id = ?2 AND project_key = ?3 ORDER BY started_at DESC LIMIT 1",
            rusqlite::params![task_id, session_id, project_key],
            |row| {
                let harness: String = row.get(0)?;
                let stdout: Option<String> = row.get(1)?;
                let stderr: Option<String> = row.get(2)?;
                Ok(format!("background task could not be adopted: {task_id} (persisted namespace: {harness}). Output: {}. Stderr: {}. The task has not been adopted or signaled; inspect these files before rerunning the command.", stdout.as_deref().unwrap_or("unavailable"), stderr.as_deref().unwrap_or("unavailable")))
            },
        ).ok()
    }

    /// A snapshot of the task as it is now, including `killing` while a kill
    /// is signaling it. Never waits for a kill, so pending-response polls and
    /// other loop-driven readers can call it.
    pub fn status(
        &self,
        task_id: &str,
        session_id: &str,
        project_root: Option<&Path>,
        storage_dir: Option<&Path>,
        preview_bytes: usize,
    ) -> Option<BgTaskSnapshot> {
        self.status_with_kill_wait(
            task_id,
            session_id,
            project_root,
            storage_dir,
            preview_bytes,
            Duration::ZERO,
            true,
        )
    }

    /// Arm while the registered child handle still protects its process identity.
    /// Readiness only wakes the caller; the ordinary status poll still owns
    /// reaping, exit-marker interpretation and the final output read.
    pub fn observe_foreground_exit(
        &self,
        task_id: &str,
        session_id: &str,
        wake: impl FnOnce() + Send + 'static,
    ) -> Option<super::super::exit_observer::ForegroundExitObserver> {
        let task = self.task_for_session(task_id, session_id)?;
        let state = task.lock_state().ok()?;
        if state.metadata.remote.is_some() {
            return None;
        }
        let TaskRuntime::Piped(Some(child)) = &state.runtime else {
            return None;
        };
        match super::super::exit_observer::observe_foreground_exit(child.id(), wake) {
            Ok(observer) => Some(observer),
            Err(error) => {
                log::debug!("cannot arm foreground exit observer; using poll fallback: {error}");
                None
            }
        }
    }

    /// Whether the task a held foreground bash call waits on has finished, or
    /// is no longer registered for the session (the same answer
    /// [`Self::status`] gives through its snapshot's status). It polls the
    /// task's child, so a piped command's exit is noticed between watchdog
    /// passes, but builds no snapshot: a snapshot opens task files on disk,
    /// and every held call asks this once per poll interval.
    pub fn wait_target_finished(&self, task_id: &str, session_id: &str) -> bool {
        if validate_task_id(task_id).is_err() {
            return true;
        }
        let Some(task) = self.task_for_session(task_id, session_id) else {
            return true;
        };
        let _ = self.poll_task(&task);
        task.is_terminal()
    }

    /// Subscribe independently of the caller's wait or completion notice delivery.
    /// Task lookup can read storage; callers on the frame loop must do it elsewhere.
    pub fn command_end(
        &self,
        task_id: &str,
        session_id: &str,
    ) -> Option<tokio::sync::watch::Receiver<CommandEnd>> {
        let task = self.task_for_session(task_id, session_id)?;
        Some(task.remote_control.subscribe())
    }

    /// Read a finished task's files without registering tasks, rewriting records,
    /// or starting threads to monitor surviving processes.
    pub fn terminal_status_from_disk(
        &self,
        task_id: &str,
        session_id: &str,
        project_root: Option<&Path>,
        storage_dir: &Path,
    ) -> Option<(BgTaskSnapshot, TaskPaths)> {
        let resolved =
            resolve_task_layout(&session_tasks_dir(storage_dir, session_id), task_id).ok()?;
        let mut metadata = read_task_at(&resolved).ok()?;
        if metadata.session_id != session_id
            || !super::super::TaskIdentity::allows_current(metadata.launching_identity.as_ref())
            || project_root.is_some_and(|root| {
                metadata.project_root.as_deref().map(canonicalized_path)
                    != Some(canonicalized_path(root))
            })
        {
            return None;
        }
        if !metadata.is_terminal() {
            #[cfg(unix)]
            if !super::super::detached_output::replay_status(&mut metadata, &resolved.paths) {
                return None;
            }
            let remote_proof = remote::terminal_metadata_from_proof(&mut metadata).is_some();
            if !remote_proof {
                let marker = read_exit_marker(&resolved.paths).ok()??;
                metadata =
                    terminal_metadata_from_found_marker(metadata, &resolved.paths, marker, None);
                let buffer = BgBuffer::registered(&resolved.paths, metadata.mode.clone());
                crate::bash_background::sandbox_refusal::record(
                    &mut metadata,
                    &buffer,
                    &Default::default(),
                );
            }
        }
        #[cfg(unix)]
        super::program_starts::restore_door_results(&mut metadata, &resolved.paths);
        let row = metadata.to_bash_task_row("", &resolved.paths).ok()?;
        let mut snapshot = terminal_db_row_snapshot(row, metadata.clone());
        let buffer = BgBuffer::registered(&resolved.paths, metadata.mode.clone());
        let cache = self.render_terminal_output(
            &metadata,
            &buffer,
            DiskTruncation::default(),
            Some(&resolved.paths),
        );
        (snapshot.output_preview, snapshot.output_truncated) =
            self.terminal_preview_for_reply(&metadata, &cache, Some(&resolved.paths));
        if snapshot.remote_oom_kill.is_some() {
            if let Some(note) = rendered_execution_note(&metadata) {
                snapshot.output_preview = format!("{note}\n{}", snapshot.output_preview);
            }
        }
        let note = cache.read_only_note.as_deref();
        push_read_only_note(&mut snapshot.output_preview, note);
        SecretLines::saved(&metadata).append(&mut snapshot);
        Some((snapshot, resolved.paths))
    }

    /// The status `bash_status` answers with. A kill in flight publishes
    /// `killing` while it signals and reaps without the state lock; callers
    /// of `bash_status` never saw that state before kills released the lock,
    /// and treat any non-running status as final. So this waits (without the
    /// state lock, bounded by [`KILL_IN_FLIGHT_WAIT`]) for an in-flight kill
    /// to publish its outcome, and only reports `killing` if the kill is
    /// still in flight when the bound expires.
    pub fn status_settled(
        &self,
        task_id: &str,
        session_id: &str,
        project_root: Option<&Path>,
        storage_dir: Option<&Path>,
        preview_bytes: usize,
    ) -> Option<BgTaskSnapshot> {
        self.status_with_kill_wait(
            task_id,
            session_id,
            project_root,
            storage_dir,
            preview_bytes,
            KILL_IN_FLIGHT_WAIT,
            true,
        )
    }

    pub fn status_settled_owned(
        &self,
        task_id: &str,
        session_id: &str,
        project_root: Option<&Path>,
        storage_dir: &Path,
        preview_bytes: usize,
    ) -> Option<BgTaskSnapshot> {
        self.status_with_kill_wait(
            task_id,
            session_id,
            project_root,
            Some(storage_dir),
            preview_bytes,
            KILL_IN_FLIGHT_WAIT,
            false,
        )
    }

    fn status_with_kill_wait(
        &self,
        task_id: &str,
        session_id: &str,
        project_root: Option<&Path>,
        storage_dir: Option<&Path>,
        preview_bytes: usize,
        kill_wait: Duration,
        allow_relaxed: bool,
    ) -> Option<BgTaskSnapshot> {
        validate_task_id(task_id).ok()?;
        let terminal_db_fallback_allowed = storage_dir
            .is_some_and(|storage_dir| task_bundle_is_absent(storage_dir, session_id, task_id));
        let mut task = self.task_for_session(task_id, session_id);
        if task.is_none() {
            // The task finished here, so recovery has nothing to add.
            if let Some(entry) = self.compact_task_for_session(task_id, session_id) {
                return Some(self.snapshot_without_saved_files(&entry));
            }
            if let Some(storage_dir) = storage_dir {
                // Project replay skips delivered bundles and may stop at its
                // scan budget. An explicit status request can recover its one
                // task, including artifact handles, without redelivering a notice.
                let harness = self.db_harness_for_session(session_id);
                let _ = self.recover_watch_task(
                    storage_dir,
                    session_id,
                    task_id,
                    project_root,
                    harness.as_deref(),
                );
                task = self.task_for_session(task_id, session_id);
                if task.is_none() {
                    let _ = if let Some(project_root) = project_root {
                        self.replay_session_for_project(storage_dir, session_id, project_root)
                    } else {
                        self.replay_session(storage_dir, session_id)
                    };
                    task = self.task_for_session(task_id, session_id);
                }
            }
        }
        let Some(task) = task else {
            if terminal_db_fallback_allowed {
                if let Some(snapshot) = storage_dir.and_then(|storage_dir| {
                    self.terminal_db_status_for_session(session_id, task_id, storage_dir)
                }) {
                    return Some(snapshot);
                }
            }
            if !allow_relaxed {
                return None;
            }
            return self.status_relaxed(
                task_id,
                session_id,
                project_root?,
                storage_dir?,
                preview_bytes,
                terminal_db_fallback_allowed,
                kill_wait,
            );
        };
        let _ = self.poll_task(&task);
        // After a wait, poll again: a PTY's exit marker may have landed while
        // the kill settled, and this reader can publish it itself.
        if !kill_wait.is_zero() && task.wait_for_kill_settled(kill_wait) {
            let _ = self.poll_task(&task);
        }
        Some(self.snapshot_with_terminal_cache(&task, preview_bytes))
    }

    // Remote restoration starts a worker, so reject an out-of-scope match
    // before registering it rather than leaving that check to the caller.
    pub(super) fn status_relaxed_task(
        &self,
        task_id: &str,
        project_root: &Path,
        storage_dir: &Path,
        resume_remote: bool,
        accept: impl Fn(&PersistedTask) -> bool,
    ) -> Option<Arc<BgTask>> {
        let accept = |metadata: &PersistedTask| {
            super::super::TaskIdentity::allows_current(metadata.launching_identity.as_ref())
                && accept(metadata)
        };
        validate_task_id(task_id).ok()?;
        let canonical_project = canonicalized_path(project_root);
        match self.lookup_relaxed_task_from_db(task_id, project_root) {
            Some(Ok(Some(row))) => {
                let metadata = PersistedTask::from(row);
                if let Some(task) = self.task(task_id) {
                    let matches_project = task
                        .lock_state()
                        .map(|state| {
                            state
                                .metadata
                                .project_root
                                .as_deref()
                                .map(canonicalized_path)
                                .as_deref()
                                == Some(canonical_project.as_path())
                                && accept(&state.metadata)
                        })
                        .unwrap_or(false);
                    return matches_project.then_some(task);
                }
                let resolved = resolve_task_layout(
                    &session_tasks_dir(storage_dir, &metadata.session_id),
                    &metadata.task_id,
                )
                .ok()?;
                let disk = read_task_at(&resolved).ok()?;
                if disk.task_id != metadata.task_id || disk.session_id != metadata.session_id {
                    return None;
                }
                // Remote output and its replay cursor commit to disk together;
                // the database row can still describe an older checkpoint.
                let metadata = if disk.remote.is_some() || metadata.remote.is_some() {
                    disk
                } else {
                    metadata
                };
                if !accept(&metadata)
                    || metadata
                        .project_root
                        .as_deref()
                        .map(canonicalized_path)
                        .as_deref()
                        != Some(canonical_project.as_path())
                {
                    return None;
                }
                if self
                    .restore_relaxed_task(metadata, resolved.paths, resume_remote)
                    .is_err()
                {
                    return None;
                }
                return self.task(task_id);
            }
            Some(Ok(None)) => {
                crate::slog_info!(
                    "bash task relaxed DB miss for {}; falling back to disk",
                    task_id
                );
            }
            Some(Err(error)) => {
                crate::slog_warn!(
                    "bash task relaxed DB lookup failed for {}; falling back to disk: {}",
                    task_id,
                    error
                );
            }
            None => {
                crate::slog_info!(
                    "bash task relaxed DB unavailable for {}; falling back to disk",
                    task_id
                );
            }
        }
        let entries = self.task_namespaces(storage_dir).ok()?;
        for entry in entries.flatten() {
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let resolved = match resolve_task_layout(&dir, task_id) {
                Ok(task) => task,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => {
                    if skip_unread_task(task_id, "relaxed lookup", &error) {
                        continue;
                    }
                    if self.db_has_live_process_for_task(task_id) {
                        crate::slog_warn!(
                            "refusing to quarantine unresolved live background task {task_id} during relaxed lookup: {error}"
                        );
                        continue;
                    }
                    crate::slog_warn!(
                        "quarantining unresolved background task {task_id} during relaxed lookup: {error}"
                    );
                    let _ = quarantine_task_layout(storage_dir, &dir, task_id, "invalid");
                    continue;
                }
            };
            let metadata = match read_task_at(&resolved) {
                Ok(metadata) => metadata,
                Err(error) => {
                    if skip_unread_task(task_id, "relaxed lookup", &error) {
                        continue;
                    }
                    if self.db_has_live_process_for_task(task_id) {
                        crate::slog_warn!(
                            "refusing to quarantine unreadable live background task {task_id} during relaxed lookup: {error}"
                        );
                        continue;
                    }
                    crate::slog_warn!(
                        "quarantining invalid background task metadata {task_id} during relaxed lookup: {error}"
                    );
                    let _ = quarantine_task_layout(storage_dir, &dir, task_id, "invalid");
                    continue;
                }
            };
            let metadata_project = metadata.project_root.as_deref().map(canonicalized_path);
            if metadata_project.as_deref() != Some(canonical_project.as_path()) {
                continue;
            }
            if !accept(&metadata) {
                continue;
            }
            if let Some(task) = self.task(task_id) {
                let matches_project = task
                    .lock_state()
                    .map(|state| {
                        state
                            .metadata
                            .project_root
                            .as_deref()
                            .map(canonicalized_path)
                            .as_deref()
                            == Some(canonical_project.as_path())
                            && accept(&state.metadata)
                    })
                    .unwrap_or(false);
                return matches_project.then_some(task);
            }
            if self
                .restore_relaxed_task(metadata, resolved.paths, resume_remote)
                .is_err()
            {
                return None;
            }
            return self.task(task_id);
        }
        None
    }

    fn restore_relaxed_task(
        &self,
        metadata: PersistedTask,
        paths: TaskPaths,
        resume_remote: bool,
    ) -> Result<(), String> {
        if !resume_remote && metadata.remote.is_some() && !metadata.is_terminal() {
            // Kill settlement also needs a worker, but its cancellation must
            // be durable before the worker can consider a local fallback.
            self.restore_claimed_remote_task(metadata, paths, true)?;
            self.start_watchdog();
            return Ok(());
        }
        if resume_remote && metadata.remote.is_some() {
            // Registering a saved remote task is not enough: its worker must
            // attach to the runner. Session recovery shares one worker across
            // registries and lets an owner's pending pause reach it first.
            let session_id = metadata.session_id.clone();
            self.rehydrate_resolved_task(metadata, paths, &session_id)?;
            self.start_watchdog();
            Ok(())
        } else {
            self.insert_rehydrated_task(metadata, paths, true)
        }
    }

    fn lookup_relaxed_task_from_db(
        &self,
        task_id: &str,
        project_root: &Path,
    ) -> Option<Result<Option<BashTaskRow>, String>> {
        let pool = self
            .inner
            .db_pool
            .read()
            .ok()
            .and_then(|slot| slot.clone())?;
        // Task rows are keyed by the harness of the route that started them;
        // the calling route's harness finds them even when another harness
        // configured this root more recently.
        let harness = super::super::route_harness()
            .map(|harness| harness.storage_segment())
            .or_else(|| self.fallback_db_harness())?;
        let conn = match pool.lock() {
            Ok(conn) => conn,
            Err(_) => return Some(Err("db mutex poisoned".to_string())),
        };
        let project_key = crate::path_identity::project_scope_key(project_root);
        Some(
            crate::db::bash_tasks::find_bash_task_for_project(
                &conn,
                &harness,
                &project_key,
                task_id,
            )
            .map_err(|error| error.to_string()),
        )
    }

    pub(crate) fn status_relaxed(
        &self,
        task_id: &str,
        session_id: &str,
        project_root: &Path,
        storage_dir: &Path,
        preview_bytes: usize,
        allow_terminal_db_fallback: bool,
        kill_wait: Duration,
    ) -> Option<BgTaskSnapshot> {
        let fallback_row = if allow_terminal_db_fallback {
            self.lookup_relaxed_task_from_db(task_id, project_root)
        } else {
            None
        }
        .and_then(Result::ok)
        .flatten()
        .filter(|row| task_bundle_is_absent(storage_dir, &row.session_id, &row.task_id));
        if let Some(task) =
            self.status_relaxed_task(task_id, project_root, storage_dir, true, |metadata| {
                metadata.session_id == session_id || metadata.scope.is_none()
            })
        {
            if task.session_id != session_id
                && task
                    .lock_state()
                    .map_or(true, |state| state.metadata.scope.is_some())
            {
                return None;
            }
            let _ = self.poll_task(&task);
            if !kill_wait.is_zero() && task.wait_for_kill_settled(kill_wait) {
                let _ = self.poll_task(&task);
            }
            return Some(self.snapshot_with_terminal_cache(&task, preview_bytes));
        }
        let row = fallback_row?;
        let metadata = PersistedTask::from(row.clone());
        if !super::super::TaskIdentity::allows_current(metadata.launching_identity.as_ref()) {
            return None;
        }
        if metadata.session_id != session_id && metadata.scope.is_some() {
            return None;
        }
        metadata
            .status
            .is_terminal()
            .then(|| terminal_db_row_snapshot(row, metadata))
    }

    /// Full snapshots of every task, output included. This opens files for each
    /// task; the daemon's own lists use the scope listing, health and census.
    pub fn list(&self, preview_bytes: usize) -> Vec<BgTaskSnapshot> {
        let compacted = self.compact_tasks_where(|_| true);
        let mut snapshots: Vec<_> = self
            .task_arcs()
            .into_iter()
            .map(|task| {
                let _ = self.poll_task(&task);
                self.snapshot_with_terminal_cache(&task, preview_bytes)
            })
            .collect();
        snapshots.extend(
            compacted
                .into_iter()
                .map(|entry| match self.load_compact_task(&entry) {
                    Some(task) => self.snapshot_with_terminal_cache(&task, preview_bytes),
                    None => self.snapshot_without_saved_files(&entry),
                }),
        );
        snapshots
    }

    /// Enumerate active persisted records for the caller's exact session and
    /// harness. Directory names and replay's legacy owner fallbacks are not
    /// ownership evidence for automatic cancellation.
    pub fn owned_running_task_ids(
        &self,
        storage_dir: &Path,
        project_root: &Path,
        session_id: &str,
        started_before_ms: Option<u64>,
    ) -> Result<(Vec<String>, usize), String> {
        let harness = super::super::route_harness()
            .map(|harness| harness.storage_segment())
            .or_else(|| self.fallback_db_harness())
            .ok_or_else(|| "background task harness unavailable".to_string())?;
        let project_key = crate::path_identity::project_scope_key(project_root);
        let mut ids = HashSet::new();
        let mut skipped_missing_owner = HashSet::new();
        let pool = self.inner.db_pool.read().ok().and_then(|slot| slot.clone());
        if let Some(pool) = pool {
            let rows = {
                let conn = pool.lock().map_err(|_| "db mutex poisoned".to_string())?;
                crate::db::bash_tasks::list_replayable_bash_tasks_for_project(
                    &conn,
                    &harness,
                    &project_key,
                )
                .map_err(|error| error.to_string())?
            };
            for row in rows {
                if row.session_id != session_id {
                    continue;
                }
                let metadata = match serde_json::from_str::<PersistedTask>(&row.metadata) {
                    Ok(metadata) => metadata,
                    Err(_) => {
                        skipped_missing_owner.insert(row.task_id);
                        continue;
                    }
                };
                if metadata.session_id.is_empty() || metadata.harness.is_none() {
                    skipped_missing_owner.insert(row.task_id);
                    continue;
                }
                if metadata.session_id != row.session_id
                    || !super::super::TaskIdentity::allows_current(
                        metadata.launching_identity.as_ref(),
                    )
                    || metadata.task_id != row.task_id
                    || metadata.harness.as_deref() != Some(harness.as_str())
                {
                    continue;
                }
                if !metadata.status.is_terminal()
                    && started_before_ms.is_none_or(|before| metadata.started_at <= before)
                {
                    ids.insert(row.task_id);
                }
            }
        }
        // Atomic task files can be ahead of the database mirror, including
        // when a stop arrives before the lazy database handle was attached.
        let dir = session_tasks_dir(storage_dir, session_id);
        if dir.exists() {
            let (task_ids, _) = discover_task_ids(&dir).map_err(|error| error.to_string())?;
            for task_id in task_ids {
                // A newer atomic record wins over an older database mirror,
                // including a record whose owner can no longer be proved.
                ids.remove(&task_id);
                let metadata =
                    resolve_task_layout(&dir, &task_id).and_then(|task| read_task_at(&task));
                let metadata = match metadata {
                    Ok(metadata) => metadata,
                    Err(_) => {
                        skipped_missing_owner.insert(task_id);
                        continue;
                    }
                };
                if metadata.session_id.is_empty() || metadata.harness.is_none() {
                    skipped_missing_owner.insert(task_id);
                    continue;
                }
                if metadata.session_id != session_id
                    || !super::super::TaskIdentity::allows_current(
                        metadata.launching_identity.as_ref(),
                    )
                    || metadata.harness.as_deref() != Some(harness.as_str())
                {
                    continue;
                }
                let root = metadata
                    .project_root
                    .as_deref()
                    .unwrap_or(&metadata.workdir);
                if crate::path_identity::project_scope_key(root) == project_key
                    && !metadata.status.is_terminal()
                    && started_before_ms.is_none_or(|before| metadata.started_at <= before)
                {
                    ids.insert(task_id);
                }
            }
        }
        let mut ids: Vec<_> = ids.into_iter().collect();
        ids.sort();
        Ok((ids, skipped_missing_owner.len()))
    }

    /// Replace terminal pipe snapshots with the task's rendered preview. PTY
    /// screen and raw projections use the terminal parser instead.
    pub(super) fn maybe_compress_snapshot(
        &self,
        task: &Arc<BgTask>,
        snapshot: &mut BgTaskSnapshot,
        agent: bool,
    ) {
        if !snapshot.info.status.is_terminal() {
            return;
        }
        if snapshot.info.mode == BgMode::Pty {
            #[cfg(unix)]
            if let Ok(state) = task.lock_state() {
                let (metadata, buffer) = (state.metadata.clone(), state.buffer.clone());
                drop(state);
                self.finish_db_hint(&metadata, &buffer);
            }
            return;
        }
        if let Some(cache) = self.ensure_terminal_output_cache(task) {
            let (mut output_preview, truncated) = if agent {
                self.cached_agent_terminal_preview(task, &cache)
            } else {
                (cache.output_preview.clone(), cache.output_truncated)
            };
            self.append_db_hint(&task.task_id, &mut output_preview);
            push_read_only_note(&mut output_preview, cache.read_only_note.as_deref());
            let envelope = append_bash_output_envelope(&cache, &mut output_preview, None);
            snapshot.output_preview = output_preview;
            snapshot.bash_output_list_envelope = envelope;
            snapshot.output_truncated = truncated;
        }
    }
}
