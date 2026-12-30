//! Terminal transitions, completion accounting, and delivery or acknowledgement of notices.

use super::*;

pub(super) fn completion_matches_session(
    completion: &BgCompletion,
    session_id: Option<&str>,
) -> bool {
    session_id
        .map(|session_id| {
            completion.session_id == session_id
                && completion.launching_identity.as_ref().is_none_or(|owner| {
                    super::super::TaskIdentity::current().as_ref() == Some(owner)
                })
        })
        .unwrap_or(true)
}

pub(super) fn completion_status_text(status: &BgTaskStatus, exit_code: Option<i64>) -> String {
    match status {
        BgTaskStatus::TimedOut => "timed out".to_string(),
        BgTaskStatus::Killed => "killed".to_string(),
        _ => exit_code
            .map(|code| format!("exit {code}"))
            .unwrap_or_else(|| format!("{status:?}").to_lowercase()),
    }
}

pub(super) fn completion_counts_for_text(
    raw_output: &str,
    rendered_output: Option<&str>,
    mut count: impl FnMut(&str) -> Option<u32>,
) -> CompletionTokenCounts {
    let Some(original_tokens) = count(raw_output) else {
        return CompletionTokenCounts::skipped();
    };
    let compressed_output = rendered_output.unwrap_or(raw_output);
    let compressed_tokens = match rendered_output {
        Some(text) => match count(text) {
            Some(tokens) => tokens,
            None => return CompletionTokenCounts::skipped(),
        },
        None => original_tokens,
    };
    CompletionTokenCounts {
        original_tokens: Some(original_tokens),
        compressed_tokens: Some(compressed_tokens),
        original_bytes: Some(raw_output.len() as i64),
        compressed_bytes: Some(compressed_output.len() as i64),
        tokens_skipped: false,
        intentionally_skipped: false,
    }
}

pub(super) fn token_count_u32(text: &str) -> Option<u32> {
    aft_tokenizer::count_tokens(text).ok()?.try_into().ok()
}

fn read_for_token_count_from_disk(
    metadata: &PersistedTask,
    paths: &TaskPaths,
    max_bytes_per_stream: usize,
) -> TokenCountInput {
    if metadata.mode == BgMode::Pty {
        return TokenCountInput::Skipped;
    }
    // Read up to `max_bytes_per_stream` bytes per stream rather than
    // refusing to tokenize anything when the file exceeds the cap.
    // Mirror the in-memory `BgBuffer::read_for_token_count` policy
    // (see comment there) — large outputs are exactly the tasks that
    // benefit most from compression accounting, so silent-skipping
    // them defeats the purpose of token tracking.
    let stdout = read_file_tail_capped(paths, TaskArtifact::Stdout, max_bytes_per_stream);
    let stderr = read_file_tail_capped(paths, TaskArtifact::Stderr, max_bytes_per_stream);
    match (stdout, stderr) {
        (Ok(stdout), Ok(stderr)) => TokenCountInput::Text(combine_streams(
            String::from_utf8_lossy(&stdout).as_ref(),
            String::from_utf8_lossy(&stderr).as_ref(),
        )),
        (Ok(stdout), Err(_)) => TokenCountInput::Text(combine_streams(
            String::from_utf8_lossy(&stdout).as_ref(),
            "",
        )),
        (Err(_), Ok(stderr)) => TokenCountInput::Text(combine_streams(
            "",
            String::from_utf8_lossy(&stderr).as_ref(),
        )),
        (Err(_), Err(_)) => TokenCountInput::Skipped,
    }
}

pub(super) fn read_file_tail_capped(
    paths: &TaskPaths,
    artifact: TaskArtifact,
    max_bytes: usize,
) -> std::io::Result<Vec<u8>> {
    let mut file = open_task_artifact(paths, artifact)?;
    file.tail(max_bytes).map(|(bytes, _)| bytes)
}

impl BgTaskRegistry {
    pub(super) fn post_terminal_transition(
        &self,
        task: &Arc<BgTask>,
        emit_frame: bool,
    ) -> Result<(), String> {
        self.post_terminal_transition_with_token_policy(
            task,
            emit_frame,
            CompletionTokenPolicy::Count,
        )
    }

    pub(super) fn post_terminal_transition_with_token_policy(
        &self,
        task: &Arc<BgTask>,
        emit_frame: bool,
        token_policy: CompletionTokenPolicy,
    ) -> Result<(), String> {
        self.inner
            .local_secret_masks
            .retire_pipe_capture(&task.task_id);
        self.stop_secret_proxy(&task.task_id);
        #[cfg(target_os = "linux")]
        {
            let marker = task.lock_state().ok().and_then(|state| {
                (state.metadata.remote.is_none() || state.metadata.local_fallback_started).then(
                    || {
                        super::super::process::oom_priority_marker(
                            state.metadata.sandbox_temp_dir.as_deref(),
                            &task.paths.io_dir,
                        )
                    },
                )
            });
            if let Some(marker) = marker {
                super::super::process::observe_oom_priority_failure(&marker);
            }
        }
        self.settle_memory_accounting(task)?;
        #[cfg(any(test, feature = "test-support"))]
        {
            let gate = TERMINAL_PUBLICATION_GATES
                .get()
                .and_then(|gates| gates.lock().unwrap().remove(&task.task_id));
            if let Some(gate) = gate {
                let _ = gate.reached.send(());
                let _ = gate.release.recv_timeout(Duration::from_secs(30));
            }
        }
        // When a watchdog pass is publishing this terminal state, record that
        // pass before the completion becomes visible below, so a reader that
        // sees the completion also sees which pass observed it.
        if let Some(pass) = super::super::watchdog::current_pass() {
            self.record_completion_pass_cause(&task.task_id, pass);
        }
        let should_sample = {
            let mut state = task
                .lock_state()
                .map_err(|_| "background task lock poisoned".to_string())?;
            if !state.metadata.status.is_terminal() || state.kill_in_flight {
                return Ok(());
            }
            task.publish_runon_launch_state(&state);
            // Piped tasks are always checked. A pseudoterminal task is checked
            // only after AFT killed its group, to report what survived.
            let checked_mode =
                state.metadata.mode == BgMode::Pipes || state.metadata.group_kill_sent;
            if !checked_mode || state.descendant_sampling_started {
                false
            } else {
                state.descendant_sampling_started = true;
                state.descendant_sample_pending = true;
                true
            }
        };

        #[cfg(windows)]
        if should_sample
            && task.lock_state().is_ok_and(|state| {
                state.metadata.sandbox_native && state.metadata.exit_code == Some(78)
            })
        {
            use crate::sandbox_spawn::start_failure::{
                read_start_failure_marker, StartFailureMarker,
            };
            if let Some(StartFailureMarker::WindowsShellStart(win32_error)) =
                open_task_artifact(&task.paths, TaskArtifact::SandboxUnavailable)
                    .ok()
                    .and_then(read_start_failure_marker)
            {
                tracing::warn!(task_id = %task.task_id, code = "shell_start", win32_error, "MXC task child setup failed");
            }
        }
        #[cfg(target_os = "linux")]
        self.settle_project_controls(task);
        if let Some(capture) = &task.changed_files {
            capture.finish();
        }
        // The wrapper shell waits for every pipeline member before it exits, so
        // at the terminal transition the only survivors in the task's process
        // group are reparented grandchildren (pool workers a SIGPIPE'd producer
        // never reaped). Sample once, immediately: the common case is an empty
        // group, and that case must not pay any delay because every foreground
        // `bash` reply and `wait:true` result passes through here.
        let survivors_at_exit = should_sample
            && self
                .check_task_process_group(task, SaveResult::WithFinish)
                .is_some_and(|listing| !listing.shows_no_survivor());
        if !survivors_at_exit {
            if self.defer_watchdog_display(task, emit_frame, token_policy) {
                return Ok(());
            }
            return self.finish_and_signal_terminal(task, emit_frame, token_policy);
        }

        // Survivors exist. Give them a short grace before the frame names them
        // (a grandchild that exits on its own within 300 ms is not the class
        // being reported), then a longer settle for the row bash_status shows.
        let registry = self.clone();
        let outer_task = task;
        let task = Arc::clone(task);
        std::thread::Builder::new()
            .name(format!("aft-bg-descendants-{}", task.task_id))
            .spawn(move || {
                std::thread::sleep(Duration::from_millis(300));
                let settled = registry.sample_task_process_group(&task);
                if let Err(error) =
                    registry.finish_and_signal_terminal(&task, emit_frame, token_policy)
                {
                    crate::slog_warn!(
                        "failed to finish background task {} after descendant sampling: {error}",
                        task.task_id
                    );
                }
                if settled
                    .as_ref()
                    .is_some_and(|listing| !listing.shows_no_survivor())
                {
                    std::thread::sleep(Duration::from_millis(1_700));
                    let _ = registry.sample_task_process_group(&task);
                }
            })
            .map_err(|error| {
                // The sampler thread would have finished the transition and
                // released the handles; without it, release them here.
                release_terminal_io_handles(outer_task);
                format!("failed to start descendant sampler: {error}")
            })?;
        Ok(())
    }

    pub(super) fn finish_and_signal_terminal(
        &self,
        task: &Arc<BgTask>,
        emit_frame: bool,
        token_policy: CompletionTokenPolicy,
    ) -> Result<(), String> {
        let result = self.finish_terminal_transition(task, emit_frame, token_policy);
        self.inner.terminal_transition.notify_waiters();
        aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
        result
    }

    pub(super) fn finish_terminal_transition(
        &self,
        task: &Arc<BgTask>,
        emit_frame: bool,
        token_policy: CompletionTokenPolicy,
    ) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        self.settle_project_controls(task);
        #[cfg(unix)]
        task.provider_preflight
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Err(error) = self.settle_task_temp(task, unix_millis(), SaveResult::WithFinish) {
            crate::slog_warn!("failed to clean task scratch for {}: {error}", task.task_id);
        }
        let (metadata, buffer) = {
            let mut state = task
                .lock_state()
                .map_err(|_| "background task lock poisoned".to_string())?;
            if !state.metadata.status.is_terminal() || state.kill_in_flight {
                return Ok(());
            }
            // Another caller has started the first check of the process group
            // but not saved it. A notice built now would describe a group
            // nobody checked, and the notice is sent only once, so wait for
            // the check (it normally takes milliseconds).
            if state.descendant_sample_pending {
                state = match task.descendant_sample_saved.wait_timeout_while(
                    state,
                    FIRST_GROUP_SAMPLE_WAIT,
                    |state| state.descendant_sample_pending,
                ) {
                    Ok((state, _)) => state,
                    Err(poison) => poison.into_inner().0,
                };
            }
            let mut metadata = state.metadata.clone();
            if state.descendant_sample_pending {
                // The check did not finish in time: say AFT could not read
                // every process rather than describe a clean kill.
                metadata.live_descendants = None;
                metadata.live_descendants_omitted = 0;
                metadata.live_descendants_unavailable =
                    Some(LiveDescendantsUnavailable::ListingIncomplete);
            }
            (metadata, state.buffer.clone())
        };

        self.capture_display_terminal(task, &metadata, &buffer);
        task.start_view
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take();
        let cache = self.ensure_terminal_output_cache(task);
        self.publish_uncaptured_drain_terminal(task, &metadata);
        let save_owed = || {
            if let Err(error) = self.save_owed_terminal_state(task) {
                crate::slog_warn!(
                    "failed to save what followed the end of {}: {error}",
                    task.task_id
                );
            }
        };
        if !matches!(self.notice_target(&task.task_id), NoticeTarget::Here) {
            // Another registry writes this task's record from its own copy
            // while it publishes the notice. Its write must be the later one.
            save_owed();
        }
        // Saves the preview together with the results collected above, before
        // the notice becomes visible.
        self.enqueue_completion_from_parts(
            &metadata,
            Some(&buffer),
            None,
            emit_frame,
            cache.as_ref(),
            token_policy,
        );
        // A notice that needs no new preview leaves them unsaved.
        save_owed();
        release_terminal_io_handles(task);
        self.cleanup_terminal_task_image(task).report();
        Ok(())
    }

    pub(super) fn settle_recovered_call(
        &self,
        metadata: &PersistedTask,
        paths: &TaskPaths,
        row: BashTaskRow,
    ) {
        let Some(key) = metadata
            .call_key
            .as_ref()
            .filter(|key| !key.minted && metadata.status.is_terminal())
        else {
            return;
        };
        let Some(pool) = self.inner.db_pool.read().ok().and_then(|pool| pool.clone()) else {
            return;
        };
        let order = DbWriteOrder::for_task(&metadata.session_id, &metadata.task_id);
        let mut delivery = order
            .recovered_delivery
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if delivery.is_some() {
            if *delivery == Some(RecoveredDelivery::Notice) {
                runner_notice_scheduler::retry_held_notice_fallback(
                    self.clone(),
                    metadata.task_id.clone(),
                    crate::db::call_ledger::Key {
                        carrier: key.requester.clone(),
                        call_key: key.key.clone(),
                    },
                );
            }
            return;
        }
        let recovered = pool
            .lock()
            .ok()
            .and_then(|conn| {
                crate::db::call_ledger::observe_task(
                    &conn,
                    &key.requester,
                    &key.key,
                    &metadata.task_id,
                    None,
                    "unknown",
                )
                .ok()
            })
            .unwrap_or(false);
        if !recovered {
            return;
        }
        // Every attempted recovery releases a waiting notice, including render
        // and database failures. Only a committed held result suppresses it.
        *delivery = Some(RecoveredDelivery::Notice);
        // Output rendering may read artifacts and take registry locks. Keep it
        // outside the database mutex and never take a task-state lock here.
        crate::slog_info!("recovered bash reply phase=render_started task={} status={:?} mode={:?} captured_bytes={:?} stdout={} stderr={}",
            metadata.task_id, metadata.status, metadata.mode, row.output_bytes, paths.stdout.display(), paths.stderr.display());
        let render =
            super::super::buffer::with_recovered_read_diagnostics(&metadata.task_id, || {
                self.render_terminal_output_from_paths(metadata, paths)
            });
        let unknown_result = (metadata.status == BgTaskStatus::FateUnknown).then(|| {
            // A capture error without captured bytes is not output from a missing local process.
            let preview = render
                .as_ref()
                .filter(|_| metadata.remote.is_some() || row.output_bytes.unwrap_or(0) > 0);
            self.unknown_bash_result_from_render(metadata, paths, preview)
        });
        crate::slog_info!(
            "recovered bash reply phase=render_finished task={} preview_bytes={:?} truncated={:?}",
            metadata.task_id,
            render.as_ref().map(|render| render.output_preview.len()),
            render.as_ref().map(|render| render.output_truncated)
        );
        let mut snapshot = terminal_db_row_snapshot(row, metadata.clone());
        if let Some(render) = render {
            snapshot.output_preview = render.output_preview.clone();
            snapshot.bash_output_list_envelope =
                append_bash_output_envelope(&render, &mut snapshot.output_preview, None);
            snapshot.output_truncated = render.output_truncated;
        }
        let ledger_key = crate::db::call_ledger::Key {
            carrier: key.requester.clone(),
            call_key: key.key.clone(),
        };
        let mut fallback_error = Some("recovered result projection unavailable".to_string());
        if let Some((frame, outcome, tool_result_body)) =
            crate::bash_background::frames::recovered_bash_frame(
                snapshot,
                &ledger_key,
                metadata
                    .project_root
                    .as_deref()
                    .unwrap_or(&metadata.workdir),
                crate::output_store::OutputScope::for_task(
                    &paths.session_dir,
                    &metadata.session_id,
                    self.clone(),
                ),
            )
        {
            crate::slog_info!(
                "recovered bash reply phase=settle task={} reply_bytes={} outcome={outcome}",
                metadata.task_id,
                frame.body.len()
            );
            if let Ok(conn) = pool.lock() {
                match crate::db::call_ledger::observe_task_with_tool_result_source(
                    &conn,
                    &key.requester,
                    &key.key,
                    &metadata.task_id,
                    Some(&frame),
                    &outcome,
                    tool_result_body.as_deref(),
                    unknown_result.as_ref(),
                ) {
                    Ok(observation) if observation.delivered_held_result => {
                        fallback_error = None;
                        *delivery = Some(RecoveredDelivery::CallResult);
                        order
                            .recovered_reply_delivered
                            .store(true, Ordering::Release);
                    }
                    Ok(observation) if observation.settled_notice_fallback => {
                        fallback_error = None;
                        crate::slog_info!(
                            "recovered bash notice fallback settled task={} call_key={}",
                            metadata.task_id,
                            key.key
                        );
                    }
                    Ok(_) => {
                        fallback_error = None;
                    }
                    Err(error) => {
                        fallback_error = Some(error.to_string());
                    }
                }
            }
        }
        if let Some(error) = fallback_error {
            crate::slog_warn!("recovered bash notice fallback chosen task={} call_key={} settlement_error={error}", metadata.task_id, key.key);
            if !self.retry_held_notice_fallback(&metadata.task_id, &ledger_key) {
                runner_notice_scheduler::retry_held_notice_fallback(
                    self.clone(),
                    metadata.task_id.clone(),
                    ledger_key,
                );
            }
        }
    }

    /// Finish only the unknown-outcome hold after the real result chose the
    /// notice lane. The notice scheduler retries failures without delaying send.
    pub(crate) fn retry_held_notice_fallback(
        &self,
        task: &str,
        key: &crate::db::call_ledger::Key,
    ) -> bool {
        if self.inner.shutdown.load(Ordering::Acquire) {
            return true;
        }
        let Some(pool) = self.inner.db_pool.read().ok().and_then(|pool| pool.clone()) else {
            return false;
        };
        let Ok(conn) = pool.lock() else { return false };
        match crate::db::call_ledger::settle_task_notice_fallback(&conn, key, task) {
            Ok(settled) => {
                if settled {
                    crate::slog_info!(
                        "recovered bash notice fallback settled task={task} call_key={}",
                        key.call_key
                    );
                }
                true
            }
            Err(_) => false,
        }
    }

    pub fn unknown_bash_result_for_task(
        &self,
        task_id: &str,
        session_id: &str,
    ) -> crate::db::call_ledger::RecordedFrame {
        let Some(task) = self.task_for_session(task_id, session_id) else {
            return crate::db::call_ledger::unknown_bash_result(task_id, None, "");
        };
        let Ok(state) = task.lock_state() else {
            return crate::db::call_ledger::unknown_bash_result(task_id, None, "");
        };
        let metadata = state.metadata.clone();
        drop(state);
        let render = if metadata.mode == BgMode::Pipes {
            let buffer = BgBuffer::registered(&task.paths, BgMode::Pipes);
            Some(self.render_terminal_output(
                &metadata,
                &buffer,
                DiskTruncation::default(),
                Some(&task.paths),
            ))
        } else {
            None
        };
        self.unknown_bash_result_from_render(&metadata, &task.paths, render.as_ref())
    }

    /// Record a finished shell call when its attachment left after the task
    /// already exited. Otherwise no later terminal write would store its result.
    pub fn settle_detached_call(&self, task_id: &str) {
        let Some(task) = self.task(task_id) else {
            return;
        };
        let metadata = match task.lock_state() {
            Ok(state) => state.metadata.clone(),
            Err(_) => return,
        };
        if metadata.status.is_terminal() {
            if let Ok(row) = metadata
                .to_bash_task_row(task.db_harness.as_deref().unwrap_or("runner"), &task.paths)
            {
                self.settle_recovered_call(&metadata, &task.paths, row);
            }
        }
    }

    /// Persist the result of a program's shell call in the call ledger after
    /// its initial tool reply hands off the still-running task. Flush an
    /// already-terminal task as well, so a racing completion cannot be lost.
    pub fn hold_running_call(
        &self,
        task_id: &str,
        body: &[u8],
        include_structured: bool,
    ) -> Result<bool, String> {
        let key = self
            .task_call_key(task_id)
            .ok_or_else(|| "Call ledger is unavailable".to_owned())?;
        let pool = self
            .inner
            .db_pool
            .read()
            .map_err(|_| "Call ledger database mutex is poisoned".to_owned())?
            .clone()
            .ok_or_else(|| "Call ledger is unavailable".to_owned())?;
        let publish = {
            let conn = pool
                .lock()
                .map_err(|_| "Call ledger database mutex is poisoned".to_owned())?;
            crate::db::call_ledger::hold_running(
                &conn,
                &crate::db::call_ledger::Key {
                    carrier: key.requester,
                    call_key: key.key,
                },
                task_id,
                body,
                include_structured,
            )
            .map_err(|error| error.to_string())?
        };
        self.settle_detached_call(task_id);
        Ok(publish)
    }

    pub fn notice_metadata(&self, task_id: &str) -> Option<PersistedTask> {
        let task = self.task(task_id)?;
        let mut metadata = task.lock_state().ok()?.metadata.clone();
        metadata.completion_delivered |= task
            .db_write_order
            .recovered_reply_delivered
            .load(Ordering::Acquire);
        Some(metadata)
    }

    /// Check reminder freshness without polling the process or reading its output.
    pub fn reminder_task_is_terminal(&self, session_id: &str, task_id: &str) -> bool {
        if self.compact_task_for_session(task_id, session_id).is_some() {
            return true;
        }
        if let Some(task) = self.task_for_session(task_id, session_id) {
            // Tasks that opted out of completion notices start with the metadata
            // delivery bit set, even while the command is still running.
            return task.terminal_published.load(Ordering::Acquire)
                || task
                    .db_write_order
                    .recovered_reply_delivered
                    .load(Ordering::Acquire)
                || task.is_terminal();
        }
        self.task_identity_allows_current(session_id, task_id)
            && self.persisted_task_is_terminal(session_id, task_id) == Some(true)
    }

    /// Resolve a terminal hold even when no persistence callback reaches it,
    /// then keep the delivery decision fenced through the actual notice send.
    pub fn send_runner_completion<T>(&self, task_id: &str, send: impl FnOnce() -> T) -> Option<T> {
        self.settle_detached_call(task_id);
        let task = self.task(task_id)?;
        let mut delivery = task
            .db_write_order
            .recovered_delivery
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if *delivery == Some(RecoveredDelivery::CallResult)
            || task.drain_reply.snapshot().completion_delivered
        {
            return None;
        }
        *delivery = Some(RecoveredDelivery::Notice);
        Some(send())
    }

    /// Serialize reminder sends with completion withdrawal for the same task.
    /// A completion must not retract a reminder before the runner has received it.
    pub fn with_runner_reminders<T>(
        &self,
        task_id: &str,
        work: impl FnOnce(&mut HashMap<String, Option<String>>) -> T,
    ) -> Option<T> {
        let task = self.task(task_id)?;
        let mut reminders = task
            .db_write_order
            .runner_reminders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Submission IDs live only in memory, so after a restart start from
        // every reminder the record says was sent, keyed by its send ID.
        // Retracting one the runner no longer holds is answered harmlessly.
        let reminders = reminders.get_or_insert_with(|| {
            task.lock_state()
                .map(|state| state.metadata.runner_reminder_sends.clone())
                .unwrap_or_default()
                .into_iter()
                .map(|send_id| (send_id, None))
                .collect()
        });
        Some(work(reminders))
    }

    /// Records that the call waiting on this still-running task was cancelled
    /// (client cancel, transport loss, restart) while the task keeps running,
    /// so the session's next bash-family reply names the task once (see
    /// [`Self::take_cancelled_call_notices`]). The flag is written to the
    /// task's record, so the notice survives an AFT restart. A task that has
    /// already finished is left alone: its completion notice reports it.
    pub fn note_cancelled_call(&self, task_id: &str, session_id: &str) {
        let Some(task) = self.task_for_session(task_id, session_id) else {
            return;
        };
        {
            // Declared before the lock so the aft.db write runs after it is released.
            let mut db = DeferredDbWrites::new(self, &task);
            let Ok(mut state) = task.lock_state() else {
                return;
            };
            if state.metadata.status.is_terminal() || state.metadata.cancelled_call_unannounced {
                return;
            }
            state.metadata.cancelled_call_unannounced = true;
            if let Err(error) = self.persist_task_locked(&task, &state.metadata, &mut db) {
                crate::slog_warn!(
                    "cancelled-call notice for task {task_id} was not persisted: {error}"
                );
            }
        }
        self.index_cancelled_call(session_id, task_id);
    }

    pub(super) fn index_cancelled_call(&self, session_id: &str, task_id: &str) {
        match self.notice_target(task_id) {
            NoticeTarget::Here => self.index_cancelled_call_here(session_id, task_id),
            NoticeTarget::Elsewhere(registry) => {
                registry.index_cancelled_call_here(session_id, task_id)
            }
            // The notice stays in the task's record, which a later replay of
            // its project indexes.
            NoticeTarget::Nowhere => {}
        }
    }

    pub(super) fn index_cancelled_call_here(&self, session_id: &str, task_id: &str) {
        if let Ok(mut tasks) = self.inner.cancelled_call_tasks.lock() {
            tasks
                .entry(session_id.to_string())
                .or_default()
                .insert(task_id.to_string());
        }
    }

    /// Which registry publishes `task_id`'s completion and cancelled-call
    /// notices when this registry records them (see `BgTask::notice_registry`).
    pub(super) fn notice_target(&self, task_id: &str) -> NoticeTarget {
        let publisher = self.task(task_id).and_then(|task| {
            task.notice_registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .and_then(std::sync::Weak::upgrade)
        });
        match publisher {
            Some(inner) if !Arc::ptr_eq(&inner, &self.inner) => {
                NoticeTarget::Elsewhere(BgTaskRegistry { inner })
            }
            Some(_) => NoticeTarget::Here,
            None if self.inner.saved_task_recovery.load(Ordering::Acquire) => NoticeTarget::Nowhere,
            None => NoticeTarget::Here,
        }
    }

    pub fn drain_completions(&self) -> Vec<BgCompletion> {
        self.drain_completions_for_session(None)
    }

    pub fn drain_completions_for_session(&self, session_id: Option<&str>) -> Vec<BgCompletion> {
        if let Some(session_id) = session_id {
            let pending_matches = self.pending_pattern_matches_for_session(session_id);
            if let Ok(sender) = self
                .inner
                .progress_sender
                .lock()
                .map(|sender| sender.clone())
            {
                if let Some(sender) = sender.as_ref() {
                    for pattern_match in pending_matches {
                        sender(PushFrame::BashPatternMatch(pattern_match));
                    }
                }
            }
        }
        let completions = match self.inner.completions.lock() {
            Ok(completions) => completions,
            Err(_) => return Vec::new(),
        };

        completions
            .iter()
            .filter(|completion| completion_matches_session(completion, session_id))
            .cloned()
            .collect()
    }

    pub fn has_completions_for_session(&self, session_id: Option<&str>) -> bool {
        match self.inner.completions.lock() {
            Ok(completions) => completions
                .iter()
                .any(|completion| completion_matches_session(completion, session_id)),
            // Bias to safety: if the queue state cannot be inspected cheaply,
            // let callers take the existing drain path rather than risk
            // suppressing a pending completion.
            Err(_) => true,
        }
    }

    pub fn unacked_wake_keys(&self) -> HashSet<String> {
        let mut keys = self
            .inner
            .completions
            .lock()
            .map(|completions| {
                completions
                    .iter()
                    .map(|completion| {
                        format!(
                            "completion\0{}\0{}",
                            completion.session_id, completion.task_id
                        )
                    })
                    .collect::<HashSet<_>>()
            })
            .unwrap_or_default();
        let Some((harnesses, pool)) = self.db_seen_harnesses_and_pool() else {
            return keys;
        };
        let Ok(conn) = pool.lock() else {
            return keys;
        };
        for harness in &harnesses {
            if let Ok(rows) = crate::db::bash_watches::list_bash_pattern_watches(&conn, harness) {
                keys.extend(rows.into_iter().filter(|row| row.pending_match).map(|row| {
                    format!(
                        "match\0{}\0{}\0{}",
                        row.session_id, row.task_id, row.watch_id
                    )
                }));
            }
            if let Ok(rows) = list_delivery_gaps(&conn, harness, None) {
                keys.extend(rows.into_iter().map(|row| {
                    format!(
                        "match\0{}\0{}\0{}",
                        row.session_id, row.task_id, row.watch_id
                    )
                }));
            }
        }
        keys
    }

    pub fn unacked_wake_count_for_session(&self, session_id: Option<&str>) -> usize {
        let completion_count = self
            .inner
            .completions
            .lock()
            .map(|completions| {
                completions
                    .iter()
                    .filter(|completion| completion_matches_session(completion, session_id))
                    .count()
            })
            .unwrap_or(1);
        if let (Some(session_id), Some(identity)) =
            (session_id, super::super::TaskIdentity::current())
        {
            return completion_count.saturating_add(
                self.pending_pattern_matches_for_caller(session_id, Some(&identity))
                    .len(),
            );
        }
        // A session's watches live under its own harness; the root-wide count
        // covers every harness seen on this root.
        let db = match session_id {
            Some(session_id) => self
                .db_harness_and_pool_for_session(session_id)
                .map(|(harness, pool)| (vec![harness], pool)),
            None => self.db_seen_harnesses_and_pool(),
        };
        let Some((harnesses, pool)) = db else {
            return completion_count;
        };
        let Ok(conn) = pool.lock() else {
            return completion_count.saturating_add(1);
        };
        let pending_matches = harnesses.iter().try_fold(0usize, |total, harness| {
            let count = match session_id {
                Some(session_id) => {
                    crate::db::bash_watches::count_pending_bash_pattern_watches_for_session(
                        &conn, harness, session_id,
                    )
                }
                None => crate::db::bash_watches::count_pending_bash_pattern_watches(&conn, harness),
            }?;
            Ok::<_, rusqlite::Error>(total.saturating_add(count))
        });
        completion_count.saturating_add(pending_matches.unwrap_or(1))
    }

    pub fn has_unacked_wakes_for_session(&self, session_id: &str) -> bool {
        self.unacked_wake_count_for_session(Some(session_id)) > 0
    }

    pub fn has_unacked_wakes_for_identity(&self, identity: &super::super::TaskIdentity) -> bool {
        self.inner.completions.lock().map_or(true, |completions| {
            completions.iter().any(|completion| {
                completion.session_id == identity.session
                    && completion
                        .launching_identity
                        .as_ref()
                        .is_none_or(|owner| owner == identity)
            })
        }) || !self
            .pending_pattern_matches_for_identity(identity)
            .is_empty()
    }

    pub fn stuck_pending_watches_for_session(
        &self,
        session_id: &str,
        older_than: Duration,
    ) -> Vec<(String, String, u64)> {
        let Some((harness, pool)) = self.db_harness_and_pool_for_session(session_id) else {
            return Vec::new();
        };
        let Ok(conn) = pool.lock() else {
            return Vec::new();
        };
        let now = unix_millis();
        let minimum_age_ms = older_than.as_millis().min(u128::from(u64::MAX)) as u64;
        crate::db::bash_watches::list_bash_pattern_watches_for_session(&conn, &harness, session_id)
            .unwrap_or_default()
            .into_iter()
            .filter(|row| row.pending_match && self.holds_registered_task(&row.task_id))
            .filter_map(|row| {
                let created_at = u64::try_from(row.created_at).ok()?;
                let age_ms = now.saturating_sub(created_at);
                (age_ms >= minimum_age_ms).then_some((row.task_id, row.watch_id, age_ms))
            })
            .collect()
    }

    /// Consume a terminal result returned directly to its originating session,
    /// without treating a running-status poll or a foreign observation as ack.
    pub fn ack_terminal_result_for_session(&self, task_id: &str, session_id: &str) {
        // Only an already acknowledged result is ever compacted.
        if self.compact_task_for_session(task_id, session_id).is_some() {
            return;
        }
        if self.ack_awaited_terminal_reply(task_id, session_id) {
            return;
        }
        let Some(task) = self.task_for_session(task_id, session_id) else {
            return;
        };
        let unacknowledged_terminal = task.lock_state().is_ok_and(|state| {
            state.metadata.status.is_terminal() && !state.metadata.completion_delivered
        });
        if unacknowledged_terminal {
            self.ack_completions_for_session(Some(session_id), &[task_id.to_string()]);
        }
    }

    pub fn ack_completions_for_session(
        &self,
        session_id: Option<&str>,
        task_ids: &[String],
    ) -> Vec<String> {
        if task_ids.is_empty() {
            return Vec::new();
        }
        let requested_task_ids = task_ids.iter().map(String::as_str).collect::<HashSet<_>>();
        let mut completion_sessions = HashMap::new();
        if let Ok(completions) = self.inner.completions.lock() {
            for completion in completions.iter() {
                let session_matches = completion_matches_session(completion, session_id);
                if session_matches && requested_task_ids.contains(completion.task_id.as_str()) {
                    completion_sessions
                        .insert(completion.task_id.clone(), completion.session_id.clone());
                }
            }
        }

        let mut delivered = Vec::new();
        for task_id in task_ids {
            if let Some(session_id) = session_id {
                if !self.task_identity_allows_current(session_id, task_id) {
                    continue;
                }
            }
            if self.has_erased_watch_reference(task_id) {
                // The task's own harness when the registry still holds it;
                // otherwise every harness seen on this root.
                let db = match self.task(task_id) {
                    Some(task) => self
                        .db_harness_and_pool_for_task(&task)
                        .map(|(harness, pool)| (vec![harness], pool)),
                    None => self.db_seen_harnesses_and_pool(),
                };
                if let Some((harnesses, pool)) = db {
                    if let Ok(conn) = pool.lock() {
                        for harness in &harnesses {
                            let Ok(rows) =
                                crate::db::bash_watches::list_bash_pattern_watches_by_task_id(
                                    &conn, harness, task_id,
                                )
                            else {
                                continue;
                            };
                            for row in rows {
                                let _ = crate::db::bash_watches::delete_bash_pattern_watch(
                                    &conn,
                                    harness,
                                    &row.session_id,
                                    task_id,
                                    &row.watch_id,
                                );
                            }
                        }
                    }
                }
                self.clear_task_watch_state(task_id);
                // Retain the process-local erased marker so later status calls still
                // distinguish this task from an ID that never existed.
                let _ = self.remove_pending_completion(task_id);
                delivered.push(task_id.clone());
                continue;
            }
            let compacted = self
                .compact_task(task_id)
                .filter(|entry| session_id.is_none_or(|session_id| entry.visible_to(session_id)));
            if let Some(entry) = compacted {
                // The saved record already carries the delivered mark. Repeat
                // only the cleanup an acknowledgement does besides setting it.
                self.ack_persisted_watches_for_task(&entry.origin.session_id, task_id, true);
                self.clear_task_watch_state(task_id);
                let _ = self.remove_pending_completion(task_id);
                self.notify_completion_delivered(task_id);
                delivered.push(task_id.clone());
                continue;
            }
            let task = if let Some(session_id) = session_id {
                self.task_for_session(task_id, session_id).or_else(|| {
                    completion_sessions
                        .contains_key(task_id)
                        .then(|| self.task(task_id))
                        .flatten()
                })
            } else if let Some(completion_session_id) = completion_sessions.get(task_id) {
                self.task_for_session(task_id, completion_session_id)
                    .or_else(|| self.task(task_id))
            } else {
                self.task(task_id)
            };
            if let Some(task) = task {
                let terminal = task
                    .lock_state()
                    .map(|state| state.metadata.status.is_terminal())
                    .unwrap_or(false);
                // Pattern-watch delivery shares the completion ack lane: once the
                // plugin confirms the agent saw the notification, drop once-watches
                // (and all watches on terminal tasks) so restart cannot re-fire them.
                self.ack_persisted_watches_for_task(&task.session_id, task_id, terminal);
                if terminal {
                    self.clear_task_watch_state(task_id);
                    if let Err(error) = task.set_completion_delivered(true, self) {
                        crate::slog_warn!(
                            "bash completion of {task_id} stays pending: its delivery could not be saved: {error}"
                        );
                    } else {
                        // Remove only after the delivered mark persists, so a
                        // failed mark leaves the completion pending for plugins
                        // too. Queue writers hold the task state lock through
                        // insertion, so this also removes any pending completion
                        // inserted while the ack waited for that lock.
                        let _ = self.remove_pending_completion(task_id);
                        self.notify_completion_delivered(task_id);
                        delivered.push(task_id.clone());
                    }
                } else {
                    // Mid-run pattern-match ack must not flip completion_delivered —
                    // the task is still running and will need a real completion later.
                    self.sync_memory_watches_from_persistence(task_id);
                    delivered.push(task_id.clone());
                }
            } else if let Some(session_id) = session_id {
                // Another root actor can receive the session's ack while the task is
                // still owned by its original registry. Consult the shared row rather
                // than treating absence from this process-local map as terminal.
                let terminal = self
                    .persisted_task_is_terminal(session_id, task_id)
                    .unwrap_or(true);
                self.ack_persisted_watches_for_task(session_id, task_id, terminal);
                if terminal {
                    self.mark_persisted_completion_delivered(session_id, task_id);
                }
                let _ = self.remove_pending_completion(task_id);
                delivered.push(task_id.clone());
            }
        }
        self.refill_completion_queue();
        delivered
    }

    pub(super) fn persisted_task_is_terminal(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Option<bool> {
        let (harness, pool) = self.db_harness_and_pool_for_task_id(session_id, task_id)?;
        let conn = pool.lock().ok()?;
        let row = crate::db::bash_tasks::get_bash_task(&conn, &harness, session_id, task_id)
            .ok()
            .flatten()?;
        Some(matches!(
            row.status.as_str(),
            "completed" | "failed" | "killed" | "timed_out" | "fate_unknown"
        ))
    }

    pub(super) fn mark_persisted_completion_delivered(&self, session_id: &str, task_id: &str) {
        let Some((harness, pool)) = self.db_harness_and_pool_for_task_id(session_id, task_id)
        else {
            return;
        };
        // Drain already queued snapshots before applying the ack. The upsert
        // also preserves a delivered column: the owner can capture more stale
        // metadata while this fence holds the flush lock, or after it returns.
        with_task_db_fence(session_id, task_id, || {
            let Ok(conn) = pool.lock() else {
                return;
            };
            let _ = crate::db::bash_tasks::record_task_write(
                conn.execute(
                    "UPDATE bash_tasks SET completion_delivered = 1
                 WHERE harness = ?1 AND session_id = ?2 AND task_id = ?3
                   AND status IN ('completed', 'failed', 'killed', 'timed_out', 'fate_unknown')",
                    rusqlite::params![harness, session_id, task_id],
                ),
                task_id,
            );
        });
    }

    pub fn runner_completion_delivery_cutover(&self) -> Result<u64, String> {
        self.inner
            .runner_completion_delivery_cutover
            .get()
            .copied()
            .ok_or_else(|| "runner completion delivery cutover is not initialized".into())
    }

    /// Whether the task's result was acknowledged; `None` for an unknown task.
    /// Unlike [`Self::runner_completion_state`] this never reads a file, so the
    /// frame loop may ask it for any task.
    pub fn completion_is_delivered(&self, task_id: &str) -> Option<bool> {
        if self.compact_task(task_id).is_some() {
            return Some(true);
        }
        Some(self.runner_completion_state(task_id)?.completion_delivered)
    }

    pub fn completion_finished_at(&self, task_id: &str) -> Option<u64> {
        if let Some(entry) = self.compact_task(task_id) {
            return entry.finished_at;
        }
        self.runner_completion_state(task_id)?
            .completion_finished_at
    }

    pub fn runner_completion_state(&self, task_id: &str) -> Option<BashDrainReplyState> {
        Some(self.task(task_id)?.drain_reply.snapshot())
    }

    /// Reserve in memory only; the completion writer persists the returned count.
    pub fn reserve_runner_completion_offer(&self, task_id: &str) -> Option<usize> {
        let task = self.task(task_id)?;
        let mut published = task.drain_reply.0.lock().ok()?;
        published.runner_completion_offers = published.runner_completion_offers.saturating_add(1);
        Some(published.runner_completion_offers)
    }

    pub fn persist_runner_completion_offer(
        &self,
        session: &str,
        task_id: &str,
        offers: usize,
    ) -> std::io::Result<()> {
        let task = self
            .task_for_session(task_id, session)
            .ok_or_else(|| std::io::Error::other("completion task is not owned by this session"))?;
        self.retry_terminal_persist(&task)?;
        let mut db = DeferredDbWrites::new(self, &task);
        let mut state = task
            .lock_state()
            .map_err(|_| std::io::Error::other("background task lock poisoned"))?;
        state.metadata =
            self.update_task_metadata_locked(&task, &state.metadata, &mut db, |metadata| {
                metadata.runner_completion_offers = metadata.runner_completion_offers.max(offers);
            })?;
        Ok(())
    }

    /// Replace a completion request only after the runner definitively refused it.
    /// Refused sends record no send_id, so retries can safely use the new bytes.
    pub fn replace_runner_completion_notice(
        &self,
        session: &str,
        task_id: &str,
        request: cortexkit_role_llm_runner::send::SendRequest,
    ) -> std::io::Result<()> {
        self.persist_runner_completion_delivery(session, task_id, request, None)
    }

    /// Save the request and its delivery progress together before another network call.
    pub fn persist_runner_completion_delivery(
        &self,
        session: &str,
        task_id: &str,
        request: cortexkit_role_llm_runner::send::SendRequest,
        delivery: Option<super::super::persistence::RunnerCompletionDelivery>,
    ) -> std::io::Result<()> {
        let task = self
            .task_for_session(task_id, session)
            .ok_or_else(|| std::io::Error::other("completion task is not owned by this session"))?;
        self.retry_terminal_persist(&task)?;
        let mut db = DeferredDbWrites::new(self, &task);
        let mut state = task
            .lock_state()
            .map_err(|_| std::io::Error::other("background task lock poisoned"))?;
        let mut updated = state.metadata.clone();
        updated.runner_completion_notice = Some(request);
        if let Some(delivery) = delivery {
            updated.runner_completion_delivery = Some(delivery);
        }
        if let Err(error) = self.persist_task_locked(&task, &updated, &mut db) {
            task.drain_reply
                .publish_metadata(&state.metadata, task.hard_kill_renewable);
            return Err(error);
        }
        state.metadata = updated;
        Ok(())
    }

    pub fn freeze_runner_reminder_policy(
        &self,
        session: &str,
        task_id: &str,
        dedupe: bool,
        reminder_elapsed_ms: u64,
        send_id: &str,
    ) -> std::io::Result<super::super::persistence::RunnerNoticePolicy> {
        let task = self
            .task_for_session(task_id, session)
            .ok_or_else(|| std::io::Error::other("notice task is not owned by this session"))?;
        self.retry_terminal_persist(&task)?;
        let mut db = DeferredDbWrites::new(self, &task);
        let mut state = task
            .lock_state()
            .map_err(|_| std::io::Error::other("background task lock poisoned"))?;
        state.metadata =
            self.update_task_metadata_locked(&task, &state.metadata, &mut db, |metadata| {
                let policy = metadata.runner_notice_policy.get_or_insert(
                    super::super::persistence::RunnerNoticePolicy {
                        dedupe,
                        reminder_interval_ms: self
                            .inner
                            .long_running_reminder_interval_ms
                            .load(Ordering::SeqCst),
                    },
                );
                if Some(reminder_elapsed_ms) > metadata.runner_reminder_elapsed_ms {
                    policy.dedupe = dedupe;
                    metadata.runner_reminder_elapsed_ms = Some(reminder_elapsed_ms);
                    // Recorded before the send, so a restart cannot lose a staged reminder.
                    metadata.runner_reminder_sends.push(send_id.to_owned());
                }
            })?;
        Ok(state
            .metadata
            .runner_notice_policy
            .expect("notice policy was frozen"))
    }

    pub fn freeze_runner_completion_notice(
        &self,
        session: &str,
        task_id: &str,
        request: cortexkit_role_llm_runner::send::SendRequest,
    ) -> std::io::Result<cortexkit_role_llm_runner::send::SendRequest> {
        let task = self
            .task_for_session(task_id, session)
            .ok_or_else(|| std::io::Error::other("completion task is not owned by this session"))?;
        self.retry_terminal_persist(&task)?;
        let mut db = DeferredDbWrites::new(self, &task);
        let mut state = task
            .lock_state()
            .map_err(|_| std::io::Error::other("background task lock poisoned"))?;
        state.metadata =
            self.update_task_metadata_locked(&task, &state.metadata, &mut db, |metadata| {
                metadata.runner_notice_policy.get_or_insert(
                    super::super::persistence::RunnerNoticePolicy {
                        dedupe: request
                            .delivery_order()
                            .ok()
                            .flatten()
                            .is_some_and(|order| order.dedupe_key.is_some()),
                        reminder_interval_ms: self
                            .inner
                            .long_running_reminder_interval_ms
                            .load(Ordering::SeqCst),
                    },
                );
                metadata.runner_completion_notice.get_or_insert(request);
            })?;
        Ok(state
            .metadata
            .runner_completion_notice
            .clone()
            .expect("notice was frozen"))
    }

    pub(super) fn remove_pending_completion(&self, task_id: &str) -> Option<BgCompletion> {
        let mut completions = self.inner.completions.lock().ok()?;
        let idx = completions
            .iter()
            .position(|completion| completion.task_id == task_id)?;
        completions.remove(idx)
    }

    pub(crate) fn completion_snapshot_for_task(&self, task: &Arc<BgTask>) -> Option<BgCompletion> {
        // Completion notices do not carry the full display text used by status replies.
        let snapshot = self.snapshot_with_terminal_cache_using(task, None, || {
            task.snapshot_with_display(RUNNING_OUTPUT_PREVIEW_BYTES, false)
        });
        if !snapshot.info.status.is_terminal() {
            return None;
        }
        let (metadata, display_command) = {
            let state = task.lock_state().ok()?;
            let metadata = &state.metadata;
            let display_command = status::completion_display_command(metadata, Some(task));
            (metadata.clone(), display_command)
        };
        let (output_preview, output_truncated, bash_output_list_envelope) =
            if let Some(saved) = self.saved_completion_preview(&metadata) {
                (
                    saved.output_preview,
                    saved.output_truncated,
                    saved.bash_output_list_envelope,
                )
            } else if let Some(preview) = metadata.no_start_completion_text() {
                let saved = self.save_completion_preview(&task.task_id, &preview, false, &None);
                (saved.output_preview, false, None)
            } else {
                let (mut output_preview, output_truncated, blob_lines, cache) =
                    if snapshot.info.mode == BgMode::Pty {
                        (String::new(), false, None, None)
                    } else {
                        let metadata = task.lock_state().ok()?.metadata.clone();
                        self.ensure_terminal_output_cache(task)
                            .map(|cache| {
                                let (preview, truncated, blob_lines) = self
                                    .completion_preview_for_notice(
                                        &metadata,
                                        &cache,
                                        Some(&task.paths),
                                    );
                                (preview, truncated, blob_lines, Some(cache))
                            })
                            .unwrap_or_else(|| (String::new(), false, None, None))
                    };
                if let Ok(state) = task.lock_state() {
                    if let Some(note) = completion_preview::completion_note(&state.metadata) {
                        output_preview = format!("{note}\n{output_preview}");
                    }
                }
                let note = cache
                    .as_ref()
                    .and_then(|cache| cache.read_only_note.as_deref());
                push_read_only_note(&mut output_preview, note);
                self.append_db_hint(&task.task_id, &mut output_preview);
                let bash_output_list_envelope = cache.as_ref().and_then(|cache| {
                    append_bash_output_envelope(cache, &mut output_preview, blob_lines)
                });
                self.mask_completion_text(&task.task_id, &mut output_preview);
                completion_preview::append_ending_notices(
                    &metadata,
                    &mut output_preview,
                    bash_output_list_envelope.as_ref(),
                );
                let saved = self.save_completion_preview(
                    &task.task_id,
                    &output_preview,
                    output_truncated,
                    &bash_output_list_envelope,
                );
                (
                    saved.output_preview,
                    saved.output_truncated,
                    saved.bash_output_list_envelope,
                )
            };
        let completion = BgCompletion {
            ingress_missed: Default::default(),
            changed_files: self.changed_files_report(&metadata.task_id),
            task_id: snapshot.info.task_id,
            session_id: task.session_id.clone(),
            launching_identity: task.launching_identity.clone(),
            status: snapshot.info.status,
            exit_code: snapshot.exit_code,
            command: snapshot.info.command,
            display_command,
            output_preview,
            bash_output_list_envelope,
            output_truncated,
            original_tokens: None,
            compressed_tokens: None,
            tokens_skipped: false,
            status_reason: metadata.completion_status_reason(),
            remote_oom_kill: snapshot.remote_oom_kill,
            remote_result_warning: snapshot.remote_result_warning,
            output_incomplete: snapshot.output_incomplete && !metadata.command_not_started,
            live_descendants: snapshot.live_descendants,
            live_descendants_omitted: snapshot.live_descendants_omitted,
            live_descendants_unavailable: snapshot.live_descendants_unavailable,
            live_descendants_summary: snapshot.live_descendants_summary,
        };
        Some(
            completion
                .with_single_remote_refusal(self, &metadata)
                .with_timeout_cleanup_warning(&metadata),
        )
    }

    /// Whether a watchdog wake is queued and not yet consumed by a pass.
    pub(crate) fn wake_pending(&self) -> bool {
        !self.inner.wake_rx.is_empty()
    }

    /// Record the first watchdog pass that observed `task_id` terminal. A
    /// periodic pass that runs while a wake is already queued is serving that
    /// wake's completion signal, so it is recorded as a wake pass.
    pub(crate) fn record_completion_pass_cause(&self, task_id: &str, cause: WatchdogPassCause) {
        let cause = if cause == WatchdogPassCause::Tick && self.wake_pending() {
            WatchdogPassCause::Wake
        } else {
            cause
        };
        if let Ok(mut causes) = self.inner.completion_pass_cause.lock() {
            causes.entry(task_id.to_string()).or_insert(cause);
        }
    }

    pub(super) fn record_compression_event_if_applicable(
        &self,
        metadata: &PersistedTask,
        token_counts: &CompletionTokenCounts,
    ) {
        if metadata.mode == BgMode::Pty {
            return;
        }

        let (original_tokens, compressed_tokens, original_bytes, compressed_bytes) = match (
            token_counts.original_tokens,
            token_counts.compressed_tokens,
            token_counts.original_bytes,
            token_counts.compressed_bytes,
        ) {
            (
                Some(original_tokens),
                Some(compressed_tokens),
                Some(original_bytes),
                Some(compressed_bytes),
            ) => (
                original_tokens,
                compressed_tokens,
                original_bytes,
                compressed_bytes,
            ),
            _ => {
                if token_counts.intentionally_skipped {
                    crate::slog_debug!(
                        "compression event skipped for {}: token counting disabled for cancellation or reclamation",
                        metadata.task_id
                    );
                } else {
                    crate::slog_warn!(
                        "compression event skipped for {}: token counts unavailable (likely spill file missing or unreadable)",
                        metadata.task_id
                    );
                }
                return;
            }
        };

        let pool = self.inner.db_pool.read().ok().and_then(|slot| slot.clone());
        let Some(pool) = pool else {
            crate::slog_warn!(
                "compression event skipped for {}: db_pool not initialized — was configure run?",
                metadata.task_id
            );
            return;
        };
        let harness = metadata
            .harness
            .clone()
            .or_else(|| self.fallback_db_harness());
        let Some(harness) = harness else {
            crate::slog_warn!(
                "compression event insert skipped for {}: harness not configured",
                metadata.task_id
            );
            return;
        };

        let project_root = metadata
            .project_root
            .as_deref()
            .unwrap_or(&metadata.workdir);
        let project_key = crate::path_identity::project_scope_key(project_root);
        let row = crate::db::compression_events::CompressionEventRow {
            harness: &harness,
            session_id: Some(&metadata.session_id),
            project_key: &project_key,
            tool: "bash",
            task_id: Some(&metadata.task_id),
            compressor: if metadata.compressed {
                "registry"
            } else {
                "none"
            },
            original_bytes,
            compressed_bytes,
            original_tokens,
            compressed_tokens,
            created_at: unix_millis() as i64,
        };

        let conn = match pool.lock() {
            Ok(conn) => conn,
            Err(_) => {
                crate::slog_warn!(
                    "compression event insert failed for {}: db mutex poisoned",
                    metadata.task_id
                );
                return;
            }
        };
        match crate::db::compression_events::insert_compression_event(&conn, &row) {
            Ok(Some(row_id)) => {
                // The database mutex remains held while the matching warm entries
                // advance, so status cannot observe the durable row without its
                // in-process aggregate delta.
                self.inner
                    .compression_aggregates
                    .record_successful_insert(&conn, &row, row_id);
                // DEBUG-level: each foreground bash call records one of these,
                // which clutters info-level logs without adding diagnostic value.
                // Aggregate totals are visible via the status RPC / TUI sidebar.
                crate::slog_debug!(
                    "compression event recorded for {} (project={}, session={}, {} → {} tokens)",
                    metadata.task_id,
                    project_key,
                    metadata.session_id,
                    original_tokens,
                    compressed_tokens
                );
            }
            Ok(None) => {
                crate::slog_debug!(
                    "duplicate compression event ignored for {} (project={}, session={})",
                    metadata.task_id,
                    project_key,
                    metadata.session_id
                );
            }
            Err(error) => {
                crate::slog_warn!(
                    "compression event insert failed for {}: {}",
                    metadata.task_id,
                    error
                );
            }
        }
    }

    pub(super) fn emit_bash_completed(&self, completion: BgCompletion) {
        if completion.launching_identity.is_none()
            && !self.originating_session_has_live_route(&completion.session_id)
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
        // Clone the callback out of the registry mutex before writing to stdout;
        // otherwise a blocked push-frame write could pin the mutex and starve
        // unrelated progress-sender updates.
        // Bg task transitions are discovered by the watchdog thread, so the
        // sender is shared behind a Mutex. It still uses the same stdout writer
        // closure as foreground progress frames, preserving the existing lock/
        // flush behavior in main.rs.
        sender(completion.into_push_frame());
    }

    pub(super) fn completion_token_counts(
        &self,
        metadata: &PersistedTask,
        buffer: Option<&BgBuffer>,
        paths: Option<&TaskPaths>,
        rendered_output: Option<&str>,
        token_policy: CompletionTokenPolicy,
    ) -> CompletionTokenCounts {
        // Cancellation output is incomplete and its compression savings are not
        // useful statistics. Cleaning up a deleted project root can kill many
        // tasks in one pass: tokenizing each tail delays later kills and notices.
        if matches!(token_policy, CompletionTokenPolicy::Skip)
            || metadata.mode == BgMode::Pty
            || matches!(
                metadata.status,
                BgTaskStatus::Killed | BgTaskStatus::TimedOut
            )
        {
            return CompletionTokenCounts {
                intentionally_skipped: true,
                ..CompletionTokenCounts::skipped()
            };
        }

        let raw = match buffer {
            Some(buffer) => buffer.read_for_token_count(TOKENIZE_CAP_BYTES_PER_STREAM),
            None => paths
                .map(|paths| {
                    read_for_token_count_from_disk(metadata, paths, TOKENIZE_CAP_BYTES_PER_STREAM)
                })
                .unwrap_or(TokenCountInput::Skipped),
        };

        let TokenCountInput::Text(raw_output) = raw else {
            return CompletionTokenCounts::skipped();
        };

        completion_counts_for_text(&raw_output, rendered_output, token_count_u32)
    }
}
