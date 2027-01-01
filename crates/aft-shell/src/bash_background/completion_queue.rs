//! The in-memory queue of completion notices awaiting delivery, and its
//! bounds.
//!
//! A notice leaves the queue only when its session acknowledges it. A session
//! that stops acknowledging (often one that has ended) would otherwise keep
//! its notices in memory for the daemon's lifetime, and each response to that
//! session re-sends all of them. So the queue holds a bounded number of
//! notices per session and overall. A notice that finds the queue full waits
//! as its task id; as the session acknowledges what is queued, the queue
//! refills from those tasks oldest first, a bounded batch at a time.
//!
//! Waiting ids are not capped, so no deliverable notice is ever dropped.
//! Their bound is the registry's own task retention: the periodic cleanup
//! pass removes the id of every task the registry no longer holds.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ops::{Deref, DerefMut};

use super::*;
use crate::protocol::BashLongRunningFrame;

struct NormalCompletionPush<'a>(&'a BgTask);

impl<'a> NormalCompletionPush<'a> {
    fn claim(task: &'a BgTask) -> Option<Self> {
        let mut notice = task.terminal_notification.lock().ok()?;
        if notice.watch_took_over || notice.sending_normal_push {
            return None;
        }
        notice.sending_normal_push = true;
        Some(Self(task))
    }
}

impl Drop for NormalCompletionPush<'_> {
    fn drop(&mut self) {
        self.0
            .terminal_notification
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .sending_normal_push = false;
        self.0.terminal_notification_sent.notify_all();
    }
}

impl BgTask {
    /// Once the normal publisher claims the push, a late watch must wait for
    /// that callback before sending its own frame. Call with no locks held.
    pub(super) fn lock_terminal_notification_for_watch(
        &self,
    ) -> Result<std::sync::MutexGuard<'_, TerminalNotification>, &'static str> {
        const SEND_WAIT: Duration = Duration::from_secs(2);
        const POISONED: &str = "terminal_notification_poisoned";
        let notice = self.terminal_notification.lock().map_err(|_| POISONED)?;
        if !notice.sending_normal_push {
            return Ok(notice);
        }
        #[cfg(test)]
        tests::WAITING_FOR_NORMAL_COMPLETION_PUSH.with(|hook| {
            if let Some(hook) = hook.take() {
                hook();
            }
        });
        let (notice, _) = self
            .terminal_notification_sent
            .wait_timeout_while(notice, SEND_WAIT, |notice| notice.sending_normal_push)
            .map_err(|_| POISONED)?;
        if notice.sending_normal_push {
            drop(notice);
            crate::slog_warn!(
                "bash watch for {} timed out waiting for the normal completion push; proceeding with registration",
                self.task_id
            );
            return self.terminal_notification.lock().map_err(|_| POISONED);
        }
        Ok(notice)
    }

    pub(super) fn set_completion_delivered(
        &self,
        delivered: bool,
        registry: &BgTaskRegistry,
    ) -> std::io::Result<()> {
        registry.retry_terminal_persist(self)?;
        let mut db = DeferredDbWrites::new(registry, self);
        let mut state = self
            .lock_state()
            .map_err(|_| std::io::Error::other("background task lock poisoned"))?;
        if delivered && state.metadata.has_unsettled_awaited_work() {
            return Ok(());
        }
        let updated =
            registry.update_task_metadata_locked(self, &state.metadata, &mut db, |metadata| {
                metadata.completion_delivered = delivered;
            })?;
        state.metadata = updated;
        Ok(())
    }
}

impl BgTaskRegistry {
    pub(super) fn refresh_queued_no_start_completion(&self, task: &BgTask) {
        let publisher = match self.notice_target(&task.task_id) {
            NoticeTarget::Here => self.clone(),
            NoticeTarget::Elsewhere(registry) => registry,
            NoticeTarget::Nowhere => return,
        };
        let Ok(state) = task.lock_state() else {
            return;
        };
        if state.metadata.completion_delivered
            || !completion_preview::windows_pause_never_started(&state.metadata)
        {
            return;
        }
        let Ok(mut queue) = publisher.inner.completions.lock() else {
            return;
        };
        if let Some(completion) = queue
            .iter_mut()
            .find(|notice| notice.task_id == task.task_id)
        {
            completion_preview::correct_no_start_heading(&mut completion.output_preview);
        }
    }

    pub(super) fn emit_bash_pattern_match(&self, session_id: &str, pattern_match: PatternMatch) {
        let mut frame = pattern_notice_frame(session_id, pattern_match);
        frame.launching_identity = self.task_launching_identity(session_id, &frame.task_id);
        if self.publish_awaited_progress(&frame) {
            return;
        }
        if frame.launching_identity.is_none()
            && !self.originating_session_has_live_route(session_id)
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
        if let Some(sender) = progress_sender.as_ref() {
            frame.display_command = self.watch_display_command(&frame);
            sender(PushFrame::BashPatternMatch(frame));
        }
    }

    pub(super) fn enqueue_completion_if_needed(
        &self,
        metadata: &PersistedTask,
        paths: Option<&TaskPaths>,
        emit_frame: bool,
    ) {
        if metadata.status.is_terminal()
            && (!metadata.completion_delivered || metadata.awaited_work.is_some())
        {
            let cache =
                paths.and_then(|paths| self.render_terminal_output_from_paths(metadata, paths));
            self.enqueue_completion_from_parts(
                metadata,
                None,
                paths,
                emit_frame,
                cache.as_ref(),
                CompletionTokenPolicy::Count,
            );
        }
    }

    pub(super) fn render_terminal_output_from_paths(
        &self,
        metadata: &PersistedTask,
        paths: &TaskPaths,
    ) -> Option<TerminalOutputCache> {
        if metadata.command_not_started || metadata.mode == BgMode::Pty {
            return None;
        }
        let mut buffer = BgBuffer::registered(paths, BgMode::Pipes);
        let disk_truncation = buffer.enforce_terminal_cap();
        Some(self.render_terminal_output(metadata, &buffer, disk_truncation, Some(paths)))
    }

    pub(super) fn enqueue_completion_from_parts(
        &self,
        metadata: &PersistedTask,
        buffer: Option<&BgBuffer>,
        paths: Option<&TaskPaths>,
        emit_frame: bool,
        terminal_render: Option<&TerminalOutputCache>,
        token_policy: CompletionTokenPolicy,
    ) {
        if !metadata.status.is_terminal() {
            return;
        }
        // A task shared with a project registry publishes through it, and a
        // `bash.kill_scope` recovery registry publishes nothing: it has no
        // session and is detached afterwards, so a notice queued there (and
        // the routed flag below, which it would set) would be lost.
        match self.notice_target(&metadata.task_id) {
            NoticeTarget::Here => {}
            NoticeTarget::Elsewhere(registry) => {
                return registry.enqueue_completion_from_parts(
                    metadata,
                    buffer,
                    paths,
                    emit_frame,
                    terminal_render,
                    token_policy,
                );
            }
            NoticeTarget::Nowhere => return,
        }

        let owner = self.task(&metadata.task_id);
        if let Some(task) = owner.as_ref() {
            let buffer = buffer
                .cloned()
                .or_else(|| task.lock_state().ok().map(|state| state.buffer.clone()));
            if let Some(buffer) = buffer {
                self.capture_display_terminal(task, metadata, &buffer);
            }
        }
        if owner.as_ref().is_some_and(|task| {
            task.terminal_notification
                .lock()
                .is_ok_and(|notice| notice.routed)
        }) {
            return;
        }

        let owned_buffer = if buffer.is_none() && metadata.mode != BgMode::Pty {
            paths.map(|paths| BgBuffer::registered(paths, BgMode::Pipes))
        } else {
            None
        };
        let render_buffer = buffer.or(owned_buffer.as_ref());
        #[cfg(unix)]
        if let Some(buffer) = buffer {
            self.finish_db_hint(metadata, buffer);
        }
        let owned_render = if terminal_render.is_none() && !metadata.command_not_started {
            render_buffer.map(|buffer| {
                let mut capped_buffer = buffer.clone();
                let disk_truncation = capped_buffer.enforce_terminal_cap();
                self.render_terminal_output(metadata, &capped_buffer, disk_truncation, paths)
            })
        } else {
            None
        };
        let render = terminal_render.or(owned_render.as_ref());

        let preview = self.saved_completion_preview(metadata).unwrap_or_else(|| {
            let preview = self.completion_output(metadata, render, paths);
            self.save_completion_preview(
                &metadata.task_id,
                &preview.output_preview,
                preview.output_truncated,
                &preview.bash_output_list_envelope,
            )
        });
        if let Some(task) = owner.as_ref() {
            // Without a new preview, the results that the finish collected are
            // still unsaved. They are saved before the notice becomes visible.
            if let Err(error) = self.save_owed_terminal_state(task) {
                crate::slog_warn!(
                    "failed to save what followed the end of {}: {error}",
                    task.task_id
                );
            }
        }
        // Rendering may call an external compressor, so do not hold the
        // publication mutex across it. Recheck afterwards: a concurrent kill
        // can publish while the original completion is being rendered.
        if let Some(task) = owner.as_ref() {
            let Ok(mut notice) = task.terminal_notification.lock() else {
                return;
            };
            if notice.routed {
                return;
            }
            let Ok(current) = task.lock_state() else {
                return;
            };
            // A foreground exit snapshot suppresses its notice. If promotion
            // has since made a notice due, leave routing to the promoted snapshot.
            if (!metadata.notify_on_completion
                && metadata.completion_delivered
                && current.metadata.notify_on_completion)
                || self.awaited_opening(&current.metadata)
            {
                return;
            }
            if notice.inline_watchers > 0 {
                let (emit, _) = notice
                    .deferred_notice
                    .get_or_insert((emit_frame, token_policy));
                *emit |= emit_frame;
                return;
            }
            notice.routed = true;
        }
        #[cfg(any(test, feature = "test-support"))]
        self.inner
            .completion_processing_attempts
            .fetch_add(1, Ordering::SeqCst);

        let token_counts = self.completion_token_counts(
            metadata,
            buffer,
            paths,
            render.map(|render| render.output_preview.as_str()),
            token_policy,
        );
        let mut completion = BgCompletion {
            ingress_missed: Default::default(),
            changed_files: self.changed_files_report(&metadata.task_id),
            task_id: metadata.task_id.clone(),
            session_id: metadata.session_id.clone(),
            launching_identity: metadata.launching_identity.clone(),
            status: metadata.status.clone(),
            exit_code: metadata.exit_code,
            command: metadata.command.clone(),
            display_command: None,
            output_preview: preview.output_preview,
            bash_output_list_envelope: preview.bash_output_list_envelope,
            output_truncated: preview.output_truncated,
            original_tokens: token_counts.original_tokens,
            compressed_tokens: token_counts.compressed_tokens,
            tokens_skipped: token_counts.tokens_skipped,
            status_reason: metadata.completion_status_reason(),
            remote_oom_kill: remote::remote_oom_kill(metadata),
            remote_result_warning: remote::remote_result_warning(metadata),
            output_incomplete: metadata.output_incomplete && !metadata.command_not_started,
            live_descendants: metadata.live_descendants.clone(),
            live_descendants_omitted: metadata.live_descendants_omitted,
            live_descendants_unavailable: live_descendants_unavailable(metadata),
            live_descendants_summary: live_descendants_summary(metadata),
        }
        .with_single_remote_refusal(self, metadata)
        .with_timeout_cleanup_warning(metadata);

        // Account once per registered task, including foreground tasks whose
        // delivery flag is preset to suppress notices. Queue delivery/acks and
        // restart replay are separate from this in-process publication fence;
        // the database also deduplicates compression events across restarts.
        self.record_compression_event_if_applicable(metadata, &token_counts);
        if let Some(task) = owner.as_ref() {
            if self.publish_awaited_completion(task, &completion) {
                self.clear_task_watch_state(&metadata.task_id);
                return;
            }
        } else if metadata.suppresses_legacy_completion() {
            return;
        }

        // A session ack can arrive through another root actor. Reconcile with
        // the shared rows before task-local watch flags decide terminal routing.
        let persisted = owner
            .as_ref()
            .and_then(|task| self.read_persisted_watch_state(task));
        #[cfg(test)]
        tests::BEFORE_TERMINAL_NOTICE_ROUTE.with(|hook| {
            if let Some(hook) = hook.take() {
                hook();
            }
        });
        // A terminal watch can take over while the publisher prepares the
        // notice. Keep the publication mutex through the queue insertion
        // (publication -> task state -> completions), as registration takes
        // it before removing a queued notice. No DB reads or sends beneath it.
        let notice = owner
            .as_ref()
            .and_then(|task| task.terminal_notification.lock().ok());
        if notice.as_ref().is_some_and(|notice| notice.watch_took_over) {
            return;
        }
        self.reconcile_watch_state(&metadata.task_id, persisted);
        let (watch_controlled, watch_matched) = self.task_watch_state(&metadata.task_id);
        if watch_controlled {
            // Clear only in-memory control state. The saved match remains
            // available for delivery until it is acknowledged or expires.
            self.clear_task_watch_state(&metadata.task_id);
            drop(notice);
            if !watch_matched && !metadata.completion_delivered {
                self.record_bash_watch_exit(&completion, emit_frame);
            }
            return;
        }

        // Push-frame queue is gated on `completion_delivered` so foreground
        // bash with `notify_on_completion=false` does not leak a user-visible
        // completion notification. `mark_terminal` pre-sets
        // `completion_delivered=true` for those tasks; honoring it here keeps
        // the suppression invariant the test
        // `no_notify_foreground_poll_completion_does_not_enqueue_completion`
        // asserts. The compression-event recording above intentionally runs
        // before this gate so foreground bash still contributes to the
        // session/project aggregates.
        // Rendering uses a snapshot taken before the reply may have acked
        // this task. Hold the current state through queue insertion so the ack
        // can fence any late snapshot instead of restoring a notification.
        let ack_state = owner.as_ref().and_then(|task| task.lock_state().ok());
        if metadata.completion_delivered
            || owner.as_ref().is_some_and(|task| {
                task.db_write_order
                    .recovered_reply_delivered
                    .load(Ordering::Acquire)
            })
            || ack_state
                .as_ref()
                .is_some_and(|state| state.metadata.completion_delivered)
        {
            return;
        }

        completion.display_command = match (owner.as_deref(), ack_state.as_deref()) {
            (Some(task), Some(state)) => {
                status::completion_display_command(&state.metadata, Some(task))
            }
            (None, _) => status::completion_display_command(metadata, None),
            _ => None,
        };

        #[cfg(unix)]
        {
            // An owner pause can finish rendering from an older snapshot. Use
            // the state held through insertion to avoid queuing stale text.
            let current = ack_state.as_ref().map_or(metadata, |state| &state.metadata);
            if completion_preview::windows_pause_never_started(current) {
                completion_preview::correct_no_start_heading(&mut completion.output_preview);
            }
        }

        // Push-frame queue dedupe stays per-task to prevent duplicate
        // user-visible completion notifications.
        let pushed = self.inner.completions.lock().is_ok_and(|mut queue| {
            completion.launching_identity = self.metadata_effective_owner(metadata);
            queue.push(completion.clone())
        });

        drop(ack_state);
        drop(notice);
        if pushed && emit_frame {
            #[cfg(test)]
            tests::BEFORE_NORMAL_COMPLETION_PUSH.with(|hook| {
                if let Some(hook) = hook.take() {
                    hook();
                }
            });
            // Queue insertion is not a push claim: a watch can remove the
            // notice before we get here. Claim just before sending, without
            // holding the publication mutex across the callback.
            let _push = if let Some(task) = owner.as_deref() {
                let Some(claim) = NormalCompletionPush::claim(task) else {
                    return;
                };
                Some(claim)
            } else {
                None
            };
            self.emit_bash_completed(completion);
        }
    }

    pub(super) fn take_over_terminal_notice(
        &self,
        task_id: &str,
        notice: &mut TerminalNotification,
    ) -> Option<BgCompletion> {
        // The caller holds the publication mutex, then takes the queue mutex
        // here. Watch state can be cleared before a publisher reaches the queue.
        notice.watch_took_over = true;
        self.remove_pending_completion(task_id)
    }

    pub(super) fn sync_memory_watches_from_persistence(&self, task_id: &str) {
        let Some(task) = self.task(task_id) else {
            return;
        };
        self.reconcile_watch_state(task_id, self.read_persisted_watch_state(&task));
    }

    fn read_persisted_watch_state(&self, task: &BgTask) -> Option<(HashSet<String>, bool)> {
        let (harness, pool) = self.db_harness_and_pool_for_task(task)?;
        let conn = pool.lock().ok()?;
        let rows = crate::db::bash_watches::list_bash_pattern_watches_for_task(
            &conn,
            &harness,
            &task.session_id,
            &task.task_id,
        )
        .ok()?;
        let has_pending_match = rows.iter().any(|row| {
            row.pending_match
                && row
                    .match_batch
                    .as_deref()
                    .and_then(|value| {
                        serde_json::from_str::<crate::task_watch_lines::LineBatch>(value).ok()
                    })
                    .is_none_or(|batch| batch.has_matches())
        });
        Some((
            rows.into_iter().map(|row| row.watch_id).collect(),
            has_pending_match,
        ))
    }

    fn reconcile_watch_state(&self, task_id: &str, persisted: Option<(HashSet<String>, bool)>) {
        if let Some((remaining, has_pending_match)) = persisted {
            if let Ok(mut registry) = self.inner.watch_registry.lock() {
                registry.reconcile_watch_ids(task_id, &remaining, has_pending_match);
            }
        }
    }

    pub(crate) fn maybe_emit_long_running_reminder(&self, task: &Arc<BgTask>) {
        if !self
            .inner
            .long_running_reminder_enabled
            .load(Ordering::SeqCst)
        {
            return;
        }
        let policy = match task.lock_state() {
            Ok(state) if state.metadata.suppresses_legacy_completion() => return,
            Ok(state) => state.metadata.runner_notice_policy,
            Err(_) => None,
        };
        let interval_ms = policy
            .map(|policy| policy.reminder_interval_ms)
            .unwrap_or_else(|| {
                self.inner
                    .long_running_reminder_interval_ms
                    .load(Ordering::SeqCst)
            });
        if interval_ms == 0 {
            return;
        }
        let interval = Duration::from_millis(interval_ms);
        let now = Instant::now();
        let Ok(mut last_reminder_at) = task.last_reminder_at.lock() else {
            return;
        };
        let since = last_reminder_at.unwrap_or(task.started);
        if now.duration_since(since) < interval {
            return;
        }
        let (command, display_command, remote_timing, elapsed_ms, waiting_for_server) = task
            .lock_state()
            .map(|state| {
                let now_ms = super::remote::admission_now_ms(Some(&task.project_root));
                let timing = super::remote::remote_reminder_timing(&state.metadata, now_ms);
                let elapsed_ms = if timing.is_some() {
                    now_ms.saturating_sub(state.metadata.started_at)
                } else {
                    task.started.elapsed().as_millis() as u64
                };
                // The timing also calls early submission and setup "queued".
                // Only a runner report or saved queue position proves a wait.
                let waiting_for_server = matches!(
                    timing,
                    Some(crate::protocol::BashRemoteTiming::Queued { .. })
                ) && state.remote_admission_progress.as_ref().map_or_else(
                    || {
                        state.metadata.remote.as_ref().is_some_and(|remote| {
                            matches!(
                                super::remote::RemotePhase::of(remote),
                                super::remote::RemotePhase::Queued { .. }
                                    | super::remote::RemotePhase::QueueWait { .. }
                            )
                        })
                    },
                    |progress| progress.is_waiting_for_placement(),
                );
                (
                    state.metadata.command.clone(),
                    status::notice_display_command(&state.metadata, Some(task)),
                    timing,
                    elapsed_ms,
                    waiting_for_server,
                )
            })
            .unwrap_or_else(|_| {
                (
                    String::new(),
                    None,
                    None,
                    task.started.elapsed().as_millis() as u64,
                    false,
                )
            });
        *last_reminder_at = Some(now);
        let mut frame = BashLongRunningFrame::new(
            task.task_id.clone(),
            task.session_id.clone(),
            command,
            elapsed_ms,
        );
        frame.display_command = display_command;
        frame.remote_timing = remote_timing;
        frame.waiting_for_server = waiting_for_server;
        self.emit_bash_long_running(task, frame);
    }

    pub(super) fn emit_bash_long_running(&self, task: &BgTask, mut frame: BashLongRunningFrame) {
        frame.launching_identity = self.task_effective_owner(task);
        if !self.originating_session_has_live_route(&frame.session_id) {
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
        if let Some(sender) = progress_sender.as_ref() {
            #[cfg(all(test, unix))]
            tests::BEFORE_REMINDER_SEND.with(|hook| {
                if let Some(hook) = hook.take() {
                    hook();
                }
            });
            // The task can finish while this pass prepares the reminder.
            if task.is_running() {
                sender(PushFrame::BashLongRunning(frame));
            }
        }
    }

    /// Check an already-queued reminder without reading task state or artifacts.
    pub fn task_has_published_terminal(&self, task_id: &str) -> bool {
        self.compact_task(task_id).is_some()
            || self
                .task(task_id)
                .is_some_and(|task| task.terminal_published.load(Ordering::Acquire))
    }
}

fn pattern_notice_frame(session_id: &str, mut pattern: PatternMatch) -> BashPatternMatchFrame {
    let terminal_summary = pattern.batch.as_mut().is_some_and(|batch| {
        if !batch.terminal_summary {
            return false;
        }
        batch.lines.clear();
        pattern.context = crate::task_watch_lines::format_watch_line_batch(&pattern.task_id, batch);
        true
    });
    let mut frame = if !terminal_summary && pattern.match_text == WATCH_TASK_EXIT_TEXT {
        BashPatternMatchFrame::task_exit(
            pattern.task_id,
            session_id,
            pattern.match_text,
            pattern.context,
        )
    } else {
        BashPatternMatchFrame::new(
            pattern.task_id,
            session_id,
            pattern.watch_id,
            pattern.match_text,
            pattern.match_offset,
            pattern.context,
            pattern.once,
        )
    };
    frame.batch = pattern.batch;
    frame.durable_pending = pattern.durable_pending;
    frame
}

/// Notices queued for one session.
pub const MAX_QUEUED_PER_SESSION: usize = 128;
/// Notices queued across all sessions.
const MAX_QUEUED: usize = 4096;
/// Notices one refill loads for a session.
const REFILL_BATCH: usize = 32;

/// What the bounds need to know about a queued notice.
pub(crate) trait QueuedNotice {
    fn task_id(&self) -> &str;
    fn session_id(&self) -> &str;
}

impl QueuedNotice for BgCompletion {
    fn task_id(&self) -> &str {
        &self.task_id
    }
    fn session_id(&self) -> &str {
        &self.session_id
    }
}

/// Queued notices in delivery order, plus the notices that found the queue
/// full, in the order they arrived.
pub(crate) struct NoticeQueue<N> {
    queued: VecDeque<N>,
    /// (session id, task id) of each notice waiting outside the queue.
    overflowed: VecDeque<(String, String)>,
    /// The task ids in `overflowed`, so a repeated notice is found without
    /// scanning the whole waiting list.
    overflowed_tasks: HashSet<String>,
}

impl<N> Default for NoticeQueue<N> {
    fn default() -> Self {
        Self {
            queued: VecDeque::new(),
            overflowed: VecDeque::new(),
            overflowed_tasks: HashSet::new(),
        }
    }
}

impl<N> Deref for NoticeQueue<N> {
    type Target = VecDeque<N>;
    fn deref(&self) -> &VecDeque<N> {
        &self.queued
    }
}

impl<N> DerefMut for NoticeQueue<N> {
    fn deref_mut(&mut self) -> &mut VecDeque<N> {
        &mut self.queued
    }
}

impl<N: QueuedNotice> NoticeQueue<N> {
    pub(crate) fn pending_session_ids(&self) -> impl Iterator<Item = &str> {
        self.queued
            .iter()
            .map(QueuedNotice::session_id)
            .chain(self.overflowed.iter().map(|(session, _)| session.as_str()))
    }

    fn queued_for(&self, session: &str) -> usize {
        self.queued
            .iter()
            .filter(|queued| queued.session_id() == session)
            .count()
    }

    /// Queue `notice` unless its task already has one queued or the queue is
    /// full for its session or overall; a full queue remembers the task so a
    /// refill can load its notice later. Returns whether it was queued.
    pub(crate) fn push(&mut self, notice: N) -> bool {
        if self
            .queued
            .iter()
            .any(|queued| queued.task_id() == notice.task_id())
        {
            return false;
        }
        if self.queued.len() >= MAX_QUEUED
            || self.queued_for(notice.session_id()) >= MAX_QUEUED_PER_SESSION
        {
            if self.overflowed_tasks.insert(notice.task_id().to_string()) {
                self.overflowed.push_back((
                    notice.session_id().to_string(),
                    notice.task_id().to_string(),
                ));
            }
            return false;
        }
        self.queued.push_back(notice);
        true
    }

    /// Take the task ids of the next waiting notices that fit, oldest first:
    /// at most [`REFILL_BATCH`] per session and never past either bound.
    fn take_refill(&mut self) -> Vec<String> {
        let mut free_overall = MAX_QUEUED.saturating_sub(self.queued.len());
        let mut taken_for: HashMap<String, usize> = HashMap::new();
        let mut taken = Vec::new();
        let mut index = 0;
        while index < self.overflowed.len() && free_overall > 0 {
            let session = &self.overflowed[index].0;
            let already = taken_for.get(session).copied().unwrap_or(0);
            let free = MAX_QUEUED_PER_SESSION.saturating_sub(self.queued_for(session) + already);
            if already >= REFILL_BATCH || free == 0 {
                index += 1;
                continue;
            }
            let (session, task) = self.overflowed.remove(index).expect("index in range");
            self.overflowed_tasks.remove(&task);
            *taken_for.entry(session).or_default() += 1;
            taken.push(task);
            free_overall -= 1;
        }
        taken
    }

    /// Forget waiting ids for which `held` is false.
    fn prune_waiting(&mut self, held: impl Fn(&str) -> bool) {
        let tasks = &mut self.overflowed_tasks;
        self.overflowed.retain(|(_, task)| {
            let keep = held(task);
            if !keep {
                tasks.remove(task);
            }
            keep
        });
    }
}

impl BgTaskRegistry {
    /// Drop waiting notice ids whose task the registry no longer holds; such a
    /// notice can never be refilled. Task lookups run without the queue lock.
    pub(crate) fn prune_completion_overflow(&self) {
        let Some(waiting) = self.inner.completions.lock().ok().map(|queue| {
            queue
                .overflowed
                .iter()
                .map(|(_, task)| task.clone())
                .collect::<Vec<_>>()
        }) else {
            return;
        };
        let gone = waiting
            .into_iter()
            .filter(|task_id| !self.holds_registered_task(task_id))
            .collect::<HashSet<_>>();
        if gone.is_empty() {
            return;
        }
        if let Ok(mut queue) = self.inner.completions.lock() {
            queue.prune_waiting(|task| !gone.contains(task));
        }
    }

    /// Publish the completion of a task that had already finished when it was
    /// promoted to the background. While it ran in the foreground its notice
    /// was suppressed (the foreground reply was meant to carry the result), but
    /// the routing that suppressed it still marked the task routed, which would
    /// stop this publication too. Clear that mark so the notice the promotion
    /// now owes is queued; the queue's per-task dedupe keeps it to one. A task
    /// that was already a background task when promoted keeps its mark, so a
    /// notice it already delivered is not sent again.
    pub(super) fn publish_promoted_terminal(
        &self,
        task: &Arc<BgTask>,
        before_promote: &PersistedTask,
    ) -> Result<(), String> {
        if !before_promote.notify_on_completion && before_promote.completion_delivered {
            if let Ok(mut notice) = task.terminal_notification.lock() {
                notice.routed = false;
            }
        }
        self.post_terminal_transition(task, true)
    }

    /// Refill the queue from notices that found it full, oldest first, as
    /// acknowledgements make room. Each is enqueued again from its task, which
    /// re-checks the delivered mark and the queued task ids, so a notice is
    /// never delivered twice; one that finds the queue full again waits again.
    pub(super) fn refill_completion_queue(&self) {
        let Some(waiting) = self
            .inner
            .completions
            .lock()
            .ok()
            .map(|mut queue| queue.take_refill())
        else {
            return;
        };
        for task_id in waiting {
            let Some(task) = self.task(&task_id) else {
                continue;
            };
            let Some(metadata) = task.lock_state().ok().map(|state| state.metadata.clone()) else {
                continue;
            };
            // Its first routing found the queue full and queued nothing; let
            // this enqueue route it again.
            if let Ok(mut notice) = task.terminal_notification.lock() {
                notice.routed = false;
            }
            self.enqueue_completion_if_needed(&metadata, Some(&task.paths), true);
        }
    }
}

#[cfg(test)]
pub(super) fn after_terminal_watch_install_for_test() {
    tests::AFTER_TERMINAL_WATCH_INSTALL.with(|hook| {
        if let Some(hook) = hook.take() {
            hook();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bash_background::persistence::{task_paths, write_task};

    thread_local! {
        pub(super) static BEFORE_TERMINAL_NOTICE_ROUTE: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
        pub(super) static AFTER_TERMINAL_WATCH_INSTALL: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
        pub(super) static BEFORE_NORMAL_COMPLETION_PUSH: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
        pub(super) static WAITING_FOR_NORMAL_COMPLETION_PUSH: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
    }

    fn terminal_watch_fixture(
        storage: &Path,
    ) -> (BgTaskRegistry, Arc<BgTask>, Arc<Mutex<Vec<PushFrame>>>) {
        terminal_fixture_with_command(storage, "printf output", Some("opencode"))
    }

    fn terminal_fixture_with_command(
        storage: &Path,
        command: &str,
        harness: Option<&str>,
    ) -> (BgTaskRegistry, Arc<BgTask>, Arc<Mutex<Vec<PushFrame>>>) {
        let (registry, _, frames) = test_support::registry_with_db_and_frames(storage);
        // Drive publication and scanning ourselves so the scheduler cannot
        // choose which one runs first.
        registry
            .inner
            .watchdog_started
            .store(true, Ordering::SeqCst);
        registry
            .inner
            .persisted_gc_started
            .store(true, Ordering::SeqCst);
        let paths = task_paths(storage, "session", &random_slug()).unwrap();
        let mut metadata = PersistedTask::starting(
            paths.task_id.clone(),
            "session".into(),
            command.into(),
            storage.into(),
            Some(storage.into()),
            None,
            true,
            false,
        );
        let task_id = metadata.task_id.clone();
        metadata.harness = harness.map(str::to_owned);
        metadata.status = BgTaskStatus::Completed;
        metadata.exit_code = Some(0);
        metadata.finished_at = Some(unix_millis());
        metadata.completion_has_env_secrets = Some(false);
        metadata.completion_has_non_ticket_env_secrets = Some(false);
        write_task(&paths.json, &metadata).unwrap();
        fs::write(&paths.stdout, "output\n").unwrap();
        fs::write(&paths.stderr, "").unwrap();
        registry
            .insert_rehydrated_task(metadata, paths, true)
            .unwrap();
        let task = registry.task(&task_id).unwrap();
        registry.record_live_delivery_session(&task.session_id);
        (registry, task, frames)
    }

    fn publish_normal_completion(registry: &BgTaskRegistry, task: &BgTask) {
        let metadata = task.lock_state().unwrap().metadata.clone();
        registry.enqueue_completion_if_needed(&metadata, Some(&task.paths), true);
    }

    fn assert_notice_display_command(harness: Option<&str>, command: &str, expected: Option<&str>) {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task, frames) = terminal_fixture_with_command(dir.path(), command, harness);

        publish_normal_completion(&registry, &task);
        let completions = registry.drain_completions_for_session(Some(&task.session_id));
        assert_eq!(completions.len(), 1);
        let completion = serde_json::to_value(&completions[0]).unwrap();
        assert_eq!(completion["display_command"].as_str(), expected);
        let recovered = registry.completion_snapshot_for_task(&task).unwrap();
        assert_eq!(recovered.display_command.as_deref(), expected);

        registry.emit_bash_pattern_match(
            &task.session_id,
            PatternMatch {
                durable_pending: false,
                watch_id: "watch-output".into(),
                task_id: task.task_id.clone(),
                match_text: "output".into(),
                match_offset: 0,
                context: "output".into(),
                once: true,
                batch: None,
                literal_pattern: true,
            },
        );

        task.lock_state().unwrap().metadata.status = BgTaskStatus::Running;
        registry.configure_long_running_reminders(true, 1);
        *task.last_reminder_at.lock().unwrap() = Some(Instant::now() - Duration::from_secs(1));
        registry.maybe_emit_long_running_reminder(&task);

        let frames = frames.lock().unwrap();
        for kind in ["bash_completed", "bash_pattern_match", "bash_long_running"] {
            let frame = frames
                .iter()
                .map(|frame| serde_json::to_value(frame).unwrap())
                .find(|frame| frame["type"] == kind)
                .unwrap_or_else(|| panic!("missing {kind}"));
            assert_eq!(frame["display_command"].as_str(), expected, "{kind}");
        }
    }

    #[test]
    fn notice_display_command_is_redacted_before_push_and_drain() {
        assert_notice_display_command(
            Some("opencode"),
            "TOKEN=example-secret pytest\r\nnext",
            Some("TOKEN=<REDACTED_SECRET> pytest"),
        );
    }

    #[test]
    fn untagged_notice_display_command_caps_the_redacted_line_in_unicode_scalars() {
        let prefix = "é".repeat(49);
        assert_notice_display_command(
            None,
            &format!("{prefix};TOKEN=example-secret pytest\nnext"),
            Some(&format!("{prefix};TOKEN=<RED")),
        );
    }

    #[test]
    fn notice_display_command_is_omitted_for_other_harnesses() {
        for harness in ["runner", "pi"] {
            assert_notice_display_command(Some(harness), "pytest", None);
        }
    }

    #[test]
    fn watch_notice_display_command_does_not_wait_for_task_state() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task, _) = terminal_watch_fixture(dir.path());
        let frame = BashPatternMatchFrame::new(
            &task.task_id,
            &task.session_id,
            "watch-output",
            "output",
            0,
            "output",
            true,
        );
        assert_eq!(
            registry.watch_display_command(&frame).as_deref(),
            Some("printf output")
        );
        let _busy = task.lock_state().unwrap();
        assert!(registry.watch_display_command(&frame).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn inline_watch_defers_awaited_finish_until_reply_or_drop() {
        use super::awaited_work::{Event, Sink};

        #[derive(Default)]
        struct SinkEvents(Mutex<Vec<Event>>);

        impl Sink for SinkEvents {
            fn submit(
                self: Arc<Self>,
                _: BgTaskRegistry,
                _: Arc<BgTask>,
                _: String,
                event: Event,
                _: Option<PushFrame>,
                _: bool,
            ) {
                self.0.lock().unwrap().push(event);
            }

            fn replay_terminal(&self, run: Box<dyn FnOnce() + Send>) {
                run();
            }
        }

        for acknowledged in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let registry = BgTaskRegistry::default();
            registry
                .inner
                .watchdog_started
                .store(true, Ordering::SeqCst);
            let task = registry.seed_awaited_task_for_test(dir.path(), dir.path());
            let sink = Arc::new(SinkEvents::default());
            registry.attach_awaited_for_test(sink.clone());
            let hold = registry
                .hold_completion_for_watch(&task, "shell-session")
                .unwrap();
            registry.publish_awaited_for_test(&task);
            assert!(
                sink.0.lock().unwrap().is_empty(),
                "published before watch reply"
            );
            if acknowledged {
                assert!(registry.ack_awaited_terminal_reply(&task, "shell-session"));
            }
            drop(hold);
            registry.flush_released_watch_notices();
            let events = sink.0.lock().unwrap();
            if acknowledged {
                assert!(matches!(events.as_slice(), [Event::Cancel]));
            } else {
                assert!(matches!(events.as_slice(), [Event::Finish { .. }]));
            }
        }
    }

    fn install_terminal_watch(registry: &BgTaskRegistry, task: &BgTask) {
        registry
            .register_watch(
                task.task_id.clone(),
                WatchPattern::Substring("output".to_string()),
                true,
            )
            .unwrap();
    }

    fn assert_only_terminal_watch(
        registry: &BgTaskRegistry,
        task: &BgTask,
        frames: &Mutex<Vec<PushFrame>>,
    ) {
        assert!(
            registry.drain_completions().is_empty(),
            "a watch took over the terminal notice, but a normal completion remains queued"
        );
        let frames: Vec<_> = frames
            .lock()
            .unwrap()
            .iter()
            .map(|frame| serde_json::to_value(frame).unwrap())
            .filter(|frame| frame["task_id"] == task.task_id)
            .collect();
        assert_eq!(frames.len(), 1, "unexpected terminal frames: {frames:?}");
        assert_eq!(frames[0]["type"], "bash_pattern_match");
        assert_eq!(frames[0]["reason"], "pattern_match");
        assert_eq!(frames[0]["match_text"], "output");
        assert!(!task.lock_state().unwrap().metadata.completion_delivered);
    }

    #[test]
    fn terminal_watch_removes_queued_completion_when_watchdog_matches_first() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task, frames) = terminal_watch_fixture(dir.path());
        publish_normal_completion(&registry, &task);
        assert_eq!(registry.drain_completions().len(), 1);
        assert!(
            matches!(frames.lock().unwrap().as_slice(), [PushFrame::BashCompleted(frame)] if frame.task_id == task.task_id)
        );
        frames.lock().unwrap().clear();

        let scanner = registry.clone();
        let scanned_task = Arc::clone(&task);
        AFTER_TERMINAL_WATCH_INSTALL.set(Some(Box::new(move || {
            assert!(scanner.scan_task_watch_output(&scanned_task));
            assert!(scanner.task_watch_state(&scanned_task.task_id).1);
        })));
        install_terminal_watch(&registry, &task);
        assert_only_terminal_watch(&registry, &task, &frames);
    }

    #[test]
    fn terminal_watch_prevents_in_flight_publisher_from_queueing_normal_completion() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task, frames) = terminal_watch_fixture(dir.path());
        let watcher = registry.clone();
        let watched_task = Arc::clone(&task);
        BEFORE_TERMINAL_NOTICE_ROUTE.set(Some(Box::new(move || {
            install_terminal_watch(&watcher, &watched_task);
            assert_eq!(
                watcher.task_watch_state(&watched_task.task_id),
                (false, false)
            );
        })));
        publish_normal_completion(&registry, &task);
        assert_only_terminal_watch(&registry, &task, &frames);
    }

    #[test]
    fn terminal_watch_suppresses_unclaimed_push_of_already_queued_completion() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task, frames) = terminal_watch_fixture(dir.path());
        let watcher = registry.clone();
        let watched_task = Arc::clone(&task);
        BEFORE_NORMAL_COMPLETION_PUSH.set(Some(Box::new(move || {
            assert_eq!(watcher.drain_completions().len(), 1);
            install_terminal_watch(&watcher, &watched_task);
        })));
        publish_normal_completion(&registry, &task);
        assert_only_terminal_watch(&registry, &task, &frames);
    }

    #[test]
    fn terminal_watch_waits_for_claimed_completion_push_to_finish() {
        const WAIT: Duration = Duration::from_secs(30);
        let dir = tempfile::tempdir().unwrap();
        let (registry, task, frames) = terminal_watch_fixture(dir.path());
        let (started, claimed) = std::sync::mpsc::channel();
        let (resume, paused) = std::sync::mpsc::channel();
        let paused = Mutex::new(paused);
        let mut sender = registry.inner.progress_sender.lock().unwrap();
        let capture = sender.take().unwrap();
        *sender = Some(Arc::new(Box::new(move |frame| {
            if matches!(frame, PushFrame::BashCompleted(_)) {
                started.send(()).unwrap();
                paused.lock().unwrap().recv_timeout(WAIT).unwrap();
            }
            capture(frame);
        })));
        drop(sender);

        std::thread::scope(|scope| {
            scope.spawn(|| publish_normal_completion(&registry, &task));
            claimed.recv_timeout(WAIT).unwrap();
            let registry = &registry;
            let task = &task;
            scope.spawn(move || {
                // Release the callback only when the watch reaches the wait.
                WAITING_FOR_NORMAL_COMPLETION_PUSH.set(Some(Box::new(move || {
                    resume.send(()).unwrap();
                })));
                install_terminal_watch(registry, task);
            });
        });

        let frames = frames.lock().unwrap();
        assert!(
            matches!(frames.as_slice(), [PushFrame::BashCompleted(normal), PushFrame::BashPatternMatch(watch)]
                if normal.task_id == task.task_id && watch.task_id == task.task_id && watch.match_text == "output"),
            "expected the claimed normal push before the late watch: {frames:?}"
        );
        assert!(registry.drain_completions().is_empty());
        assert!(!task.lock_state().unwrap().metadata.completion_delivered);
    }

    #[cfg(unix)]
    thread_local! {
        pub(super) static BEFORE_REMINDER_SEND: std::cell::Cell<Option<Box<dyn FnOnce()>>> =
            const { std::cell::Cell::new(None) };
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn inline_watch_acknowledges_runon_completion_without_a_notice() {
        use super::super::remote::fixture;
        use crate::bash_background::HardKill;
        use crate::exec_remote::wire_fixture::{daemon, Script};

        let server = daemon(Script::GatedStages { position: 1 }, "exec-remote/v1").await;
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        registry
            .inner
            .watchdog_started
            .store(true, Ordering::SeqCst);
        let mut launch = fixture::launch(server.connection.clone());
        launch.explicit_runon = true;
        let task = fixture::start_with_launch(
            &registry,
            dir.path(),
            launch,
            HardKill::After(Duration::from_secs(30)),
        );
        let hold = registry
            .hold_completion_for_watch(&task, "session")
            .unwrap();
        server.output_gate.notify_one();
        server.completion_gate.notify_one();
        fixture::remote_worker_exited(&task).await;

        assert_eq!(
            registry
                .observed_status(&task, "session", 0)
                .unwrap()
                .info
                .status,
            BgTaskStatus::Completed
        );
        assert!(!registry.has_completions_for_session(Some("session")));
        registry.ack_terminal_watch_reply(&task, "session");
        drop(hold);
        registry.flush_released_watch_notices();
        assert!(
            registry
                .notice_metadata(&task)
                .unwrap()
                .completion_delivered
        );
        assert!(!registry.has_completions_for_session(Some("session")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stale_runon_reminder_is_not_enqueued_after_inline_result() {
        use super::super::remote::{fixture, seams::wait_for, RemotePhase};
        use crate::bash_background::{watchdog, HardKill};
        use crate::exec_remote::wire_fixture::{daemon, Script};

        let server = daemon(Script::GatedStages { position: 1 }, "exec-remote/v1").await;
        let dir = tempfile::tempdir().unwrap();
        let frames = Arc::new(Mutex::new(Vec::new()));
        let captured = frames.clone();
        let sender: aft_base::progress_sender::ProgressSender = Arc::new(Box::new(move |frame| {
            captured.lock().unwrap().push(frame);
        }));
        let registry = BgTaskRegistry::new(Arc::new(Mutex::new(Some(sender))));
        // Drive watchdog passes directly so the scheduler cannot win the reminder slot.
        registry
            .inner
            .watchdog_started
            .store(true, Ordering::SeqCst);
        registry.configure_long_running_reminders(true, 1_000);
        let mut launch = fixture::launch(server.connection.clone());
        launch.explicit_runon = true;
        let id = fixture::start_with_launch(
            &registry,
            dir.path(),
            launch,
            HardKill::After(Duration::from_secs(30)),
        );
        let task = registry.task(&id).unwrap();
        server.output_gate.notify_one();
        // The output file can be readable before the Running transition is published.
        wait_for("the first output must mark the job running", || {
            registry
                .remote_progress(&id, "session")
                .filter(|progress| progress.phase == RemotePhase::Running)?;
            registry
                .status(&id, "session", None, None, 8192)?
                .output_preview
                .contains("started")
                .then_some(())
        })
        .await;
        let make_due = || {
            *task.last_reminder_at.lock().unwrap() = Some(Instant::now() - Duration::from_secs(60))
        };
        let is_reminder = |frame: &PushFrame| matches!(frame, PushFrame::BashLongRunning(frame) if frame.task_id == id);
        make_due();
        watchdog::run_pass(&registry, WatchdogPassCause::Tick, &mut HashMap::new());
        assert!(
            frames.lock().unwrap().iter().any(|frame| matches!(
                frame,
                PushFrame::BashLongRunning(frame) if frame.task_id == id && matches!(
                    frame.remote_timing,
                    Some(crate::protocol::BashRemoteTiming::Running { .. })
                )
            )),
            "running jobs get reminders with the remote timing split"
        );
        // Opting out of completion notices sets the delivery bit at launch.
        // That bit alone does not mean a running command has finished.
        let delivery_bit = std::mem::replace(
            &mut task.lock_state().unwrap().metadata.completion_delivered,
            true,
        );
        assert!(!registry.reminder_task_is_terminal("session", &id));
        task.lock_state().unwrap().metadata.completion_delivered = delivery_bit;
        frames.lock().unwrap().clear();

        make_due();
        let (reached, at_send) = tokio::sync::oneshot::channel();
        let (resume, held) = std::sync::mpsc::channel();
        let watchdog_registry = registry.clone();
        let pass = tokio::task::spawn_blocking(move || {
            BEFORE_REMINDER_SEND.set(Some(Box::new(move || {
                reached.send(()).unwrap();
                held.recv_timeout(Duration::from_secs(15)).unwrap();
            })));
            watchdog::run_pass(
                &watchdog_registry,
                WatchdogPassCause::Tick,
                &mut HashMap::new(),
            );
        });
        tokio::time::timeout(Duration::from_secs(30), at_send)
            .await
            .unwrap()
            .unwrap();
        server.completion_gate.notify_one();
        fixture::remote_worker_exited(&id).await;
        let result = registry.status(&id, "session", None, None, 8192).unwrap();
        assert_eq!(result.info.status, BgTaskStatus::Completed);
        assert!(registry.reminder_task_is_terminal("session", &id));
        assert!(!registry.reminder_task_is_terminal("other-session", &id));
        assert!(result.output_preview.contains("started"));
        resume.send(()).unwrap();
        pass.await.unwrap();
        assert!(
            !frames.lock().unwrap().iter().any(is_reminder),
            "watchdog enqueued a reminder after the terminal result"
        );
    }

    struct Notice(String, String);

    impl QueuedNotice for Notice {
        fn task_id(&self) -> &str {
            &self.0
        }
        fn session_id(&self) -> &str {
            &self.1
        }
    }

    fn notice(session: &str, task: usize) -> Notice {
        Notice(format!("bash-{task:016x}"), session.to_string())
    }

    #[test]
    fn a_full_session_keeps_its_oldest_notices_and_refills_in_order() {
        let mut queue = NoticeQueue::default();
        for task in 0..MAX_QUEUED_PER_SESSION + 40 {
            assert_eq!(
                queue.push(notice("busy", task)),
                task < MAX_QUEUED_PER_SESSION
            );
        }
        assert!(queue.push(notice("other", 1_000)));
        // Refused again while waiting: still one entry for the task.
        assert!(!queue.push(notice("busy", MAX_QUEUED_PER_SESSION)));
        assert_eq!(queue.queued_for("busy"), MAX_QUEUED_PER_SESSION);
        assert!(queue.take_refill().is_empty(), "no room until an ack");
        for _ in 0..40 {
            queue.pop_front();
        }
        let refill = queue.take_refill();
        assert_eq!(refill.len(), REFILL_BATCH);
        assert_eq!(refill[0], format!("bash-{:016x}", MAX_QUEUED_PER_SESSION));
        assert_eq!(
            refill[REFILL_BATCH - 1],
            format!("bash-{:016x}", MAX_QUEUED_PER_SESSION + REFILL_BATCH - 1)
        );
        // A task's notice is queued once.
        assert!(!queue.push(notice("other", 1_000)));
    }

    #[test]
    fn the_whole_queue_is_bounded_across_sessions() {
        let mut queue = NoticeQueue::default();
        for task in 0..MAX_QUEUED + 5 {
            queue.push(notice(&format!("session-{}", task % 64), task));
        }
        assert_eq!(queue.len(), MAX_QUEUED);
    }

    #[test]
    fn acknowledgements_deliver_every_notice_past_the_cap_without_a_restart() {
        let fixture = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let total = MAX_QUEUED_PER_SESSION * 2 + 7;
        let mut finished = Vec::new();
        for _ in 0..total {
            let (task_id, task) = super::super::tests::insert_terminal_piped_task(
                &registry, &fixture, "cmd", "done\n", "", false,
            );
            let metadata = task.lock_state().unwrap().metadata.clone();
            registry.enqueue_completion_if_needed(&metadata, Some(&task.paths), false);
            finished.push(task_id);
        }
        let mut delivered = Vec::new();
        loop {
            let resident = registry.drain_completions_for_session(Some("session"));
            assert!(
                resident.len() <= MAX_QUEUED_PER_SESSION,
                "{}",
                resident.len()
            );
            if resident.is_empty() {
                break;
            }
            let ids: Vec<String> = resident.into_iter().map(|notice| notice.task_id).collect();
            for id in &ids {
                assert!(!delivered.contains(id), "{id} delivered twice");
            }
            registry.ack_completions_for_session(Some("session"), &ids);
            delivered.extend(ids);
        }
        // Every notice arrived, in the order its task finished.
        assert_eq!(delivered, finished);
    }

    /// Notices that found the queue full wait as task ids. Once the registry
    /// no longer holds a task, its id can never be delivered, so the cleanup
    /// pass removes it; waiting ids for retained tasks stay.
    #[test]
    fn cleanup_prunes_waiting_ids_of_tasks_the_registry_dropped() {
        let fixture = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let total = MAX_QUEUED_PER_SESSION + 50;
        let mut finished = Vec::new();
        for _ in 0..total {
            let (task_id, task) = super::super::tests::insert_terminal_piped_task(
                &registry, &fixture, "cmd", "done\n", "", false,
            );
            let metadata = task.lock_state().unwrap().metadata.clone();
            registry.enqueue_completion_if_needed(&metadata, Some(&task.paths), false);
            finished.push(task_id);
        }
        let waiting =
            |registry: &BgTaskRegistry| registry.inner.completions.lock().unwrap().overflowed.len();
        assert_eq!(waiting(&registry), 50);
        // The registry forgets the first 30 waiting tasks.
        {
            let mut tasks = registry.inner.tasks.lock().unwrap();
            for task_id in &finished[MAX_QUEUED_PER_SESSION..MAX_QUEUED_PER_SESSION + 30] {
                tasks.remove(task_id);
            }
        }
        crate::bash_background::watchdog::run_cleanup([registry.clone()]);
        let queue = registry.inner.completions.lock().unwrap();
        assert_eq!(queue.overflowed.len(), 20);
        assert!(queue
            .overflowed
            .iter()
            .all(|(_, task)| finished[MAX_QUEUED_PER_SESSION + 30..].contains(task)));
    }
}
