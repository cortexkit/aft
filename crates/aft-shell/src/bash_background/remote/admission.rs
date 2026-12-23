use super::*;
use source_cancel::{runner_wall_now_ms, unstarted_job, wait_runner_deadline};
use terminal_proof::{cancel_once, follow, read_proof, saved_proof};

const QUEUE_WAIT_WRITE_INTERVAL: Duration = Duration::from_secs(1);

impl TaskSink {
    /// Keep the first reported time for the job. It changes only what replies
    /// and the copy warning say.
    pub(super) fn save_inputs_captured(&mut self, at_ms: u64) {
        let mut db = DeferredDbWrites::new(&self.registry, &self.task);
        let Ok(mut state) = self.task.lock_state() else {
            return;
        };
        let Some(remote) = state.metadata.remote.as_mut() else {
            return;
        };
        if remote.inputs_copied() {
            return;
        }
        remote.capture_notes.inputs_captured_at_ms = Some(at_ms);
        if remote.accepted {
            // Acceptance already noted overlapping commands without this time.
            runon_capture::store_warning(&self.task, remote);
        }
        if let Err(error) = self
            .registry
            .persist_task_locked(&self.task, &state.metadata, &mut db)
        {
            log::warn!("could not persist the remote input copy time: {error}");
        }
        self.task.publish_runon_launch_state(&state);
    }

    pub(super) fn update_admission_progress(&mut self, progress: &Progress) {
        let received_at_ms = admission_now_ms(Some(&self.task.project_root));
        let queue_wait_ms = queue_wait_progress_ms(progress);
        let connecting = matches!(progress.phase(), ProgressPhase::Connect);
        let admission = RemoteAdmissionProgress::from_frame(progress, received_at_ms);
        if admission.is_none() && progress.job_id().is_none() {
            return;
        }
        let mut db = DeferredDbWrites::new(&self.registry, &self.task);
        let Ok(mut state) = self.task.lock_state() else {
            return;
        };
        let mut save = false;
        if let Some(job_id) = progress.job_id().map(|id| id.to_string()) {
            // This displays the ID without making the task accepted. The
            // separate submission_job callback saves the recovery ID at once.
            if state.metadata.shell_remote_job_id.as_ref() != Some(&job_id) {
                state.metadata.shell_remote_job_id = Some(job_id);
                save = true;
            }
        }
        if let Some(remote) = state.metadata.remote.as_mut() {
            if connecting && !remote.host_connect_seen {
                remote.host_connect_seen = true;
                save = true;
            }
            if queue_wait_ms.is_some()
                && remote.terminal.is_none()
                && (remote.queue_wait_ms != queue_wait_ms
                    || remote.queue_wait_received_at_ms != Some(received_at_ms))
            {
                // Keep status current on every frame. Only the displayed
                // timing sample can lag on disk; transitions still save it
                // with the job's actual recovery state.
                let now = self.progress_now();
                save |= remote.queue_wait_received_at_ms.is_none()
                    || self.last_queue_wait_write.is_none_or(|last| {
                        now.saturating_duration_since(last) >= QUEUE_WAIT_WRITE_INTERVAL
                    });
                remote.queue_wait_ms = queue_wait_ms;
                remote.queue_wait_received_at_ms = Some(received_at_ms);
                if save {
                    self.last_queue_wait_write = Some(now);
                }
            }
        }
        if save {
            if let Err(error) =
                self.registry
                    .persist_task_locked(&self.task, &state.metadata, &mut db)
            {
                log::warn!("could not persist remote admission progress: {error}");
            }
        }
        if let Some(admission) = admission {
            self.show_waiting_line(&mut state, admission);
        }
    }

    /// Progress of an accepted job changes only the line that replies show.
    /// Nothing is saved, so retries, cancellation and time limits, which read
    /// the saved record, cannot depend on it.
    pub(super) fn update_accepted_progress(&mut self, progress: &Progress) {
        let received_at_ms = admission_now_ms(Some(&self.task.project_root));
        let Some(line) = RemoteAdmissionProgress::from_frame(progress, received_at_ms) else {
            return;
        };
        if let Ok(mut state) = self.task.lock_state() {
            self.show_waiting_line(&mut state, line);
        }
    }

    /// Progress is neither output nor evidence that the command started.
    fn show_waiting_line(&self, state: &mut BgTaskState, line: RemoteAdmissionProgress) {
        let line_shown = state.remote_admission_progress.is_some();
        if line.is_current(&state.metadata, line_shown) {
            state.remote_admission_progress = Some(line);
            self.task.publish_runon_launch_state(state);
        }
    }
}

pub(super) fn admission_progress_detail(detail: &str) -> String {
    const MAX_DETAIL_CHARS: usize = 120;
    let single_line: String = detail
        .chars()
        .map(|character| {
            if character.is_control() || matches!(character, '\u{2028}' | '\u{2029}') {
                ' '
            } else {
                character
            }
        })
        .collect();
    let normalized = single_line.split_whitespace().collect::<Vec<_>>().join(" ");
    // Mask complete credentials before a display cut could split their shape.
    let redacted = crate::log_redact::aft_redactor(&normalized);
    if redacted.chars().count() <= MAX_DETAIL_CHARS {
        return redacted.into_owned();
    }
    let (boundary, _) = redacted.char_indices().nth(MAX_DETAIL_CHARS - 1).unwrap();
    format!("{}…", &redacted[..boundary])
}

fn queue_wait_progress_ms(progress: &Progress) -> Option<u64> {
    matches!(progress.phase(), ProgressPhase::QueueWait).then(|| progress.phase_elapsed_ms())
}

#[cfg(test)]
pub(super) fn admission_progress_line(progress: &Progress) -> Option<String> {
    RemoteAdmissionProgress::from_frame(progress, 0).map(|admission| admission.render(0))
}

pub(super) const ADMISSION_EXPIRED_NOTE: &str =
    "runner never admitted the job within its queue limit; it did not run";
pub(super) const ADMISSION_UNCONFIRMED_NOTE: &str =
    "runner never admitted the job within its queue limit; cancellation not confirmed, so it may still run";

/// Six hours. Remote Builds stores a job's `queue_wait_limit_s` as given on
/// every target and never clamps or refuses it. The one-hour ceiling was the
/// limit of the earlier route that sent the job straight to the runner; jobs
/// are no longer admitted that way.
const QUEUE_WAIT_LIMIT_CAP_S: u64 = 21_600;

/// How long a job without an explicit timeout waits for a build machine. The
/// machines are few on every platform, so a queue can take several hours, and
/// a job that gives up early starts again at the end of it.
const DEFAULT_QUEUE_WAIT_S: u64 = 14_400;

/// The shortest wait for a job with an explicit timeout. That timeout limits
/// how long the command runs; a caller who gives a short job a short limit
/// doesn't mean that it should give up its place in the queue as quickly.
const MIN_QUEUE_WAIT_S: u64 = 3_600;

/// When the runner's limits for a task's latest submission pass.
pub(super) struct JobLimits {
    pub(super) submitted_at_ms: u64,
    /// The command started by now, or can start until then.
    pub(super) latest_start_ms: u64,
    /// AFT saw the command start, so no queue wait is left.
    pub(super) started: bool,
}

impl JobLimits {
    pub(super) fn of(metadata: &PersistedTask, run_timeout: Duration) -> Self {
        let remote = metadata.remote.as_ref();
        let submitted_at_ms = remote
            .and_then(|remote| remote.retry.as_ref())
            .and_then(|retry| retry.resubmitted_at_ms)
            .unwrap_or(metadata.started_at);
        // The saved deadline is the limit AFT sent, plus the grace that callers
        // add themselves. Without one, the record comes from an AFT that saved
        // none or from a submission still being sent. Nothing then says which
        // limit applies, so allow the longest that this timeout can have.
        let queue_end_ms = remote
            .and_then(|remote| remote.admission_deadline_ms)
            .map_or_else(
                || {
                    let explicit = run_timeout.as_secs().min(QUEUE_WAIT_LIMIT_CAP_S);
                    submitted_at_ms.saturating_add(DEFAULT_QUEUE_WAIT_S.max(explicit) * 1000)
                },
                |deadline| deadline.saturating_sub(duration_ms(REMOTE_REATTACH_GRACE)),
            );
        // AFT can see the start late, after an outage. The queue limit still
        // bounds the real one.
        let started_at_ms = remote
            .and_then(|remote| remote.execution_observed_at_ms)
            .map(|at| at.min(queue_end_ms.saturating_add(duration_ms(REMOTE_REATTACH_GRACE))));
        Self {
            submitted_at_ms,
            latest_start_ms: started_at_ms.unwrap_or(queue_end_ms),
            started: started_at_ms.is_some(),
        }
    }

    /// The queue part of these limits as shown to a reader. For a waiting job
    /// it is the limit AFT sent, without the moments spent sending it.
    pub(super) fn queue_wait_ms(&self) -> u64 {
        let wait_ms = self.latest_start_ms.saturating_sub(self.submitted_at_ms);
        if self.started {
            wait_ms
        } else {
            wait_ms.saturating_add(30_000) / 60_000 * 60_000
        }
    }
}

/// The queue wait limit of a request. A retry request saved by an older AFT can
/// name none; the runner then applies its own, which is no longer than this.
pub(super) fn queue_wait_limit(request: &RunRequest) -> Duration {
    Duration::from_secs(request.queue_wait_limit_s.unwrap_or(DEFAULT_QUEUE_WAIT_S))
}

pub(super) fn request_queue_wait_limit_s(
    hard_kill: super::super::super::HardKill,
    timeout_seconds: u64,
) -> u64 {
    match hard_kill {
        super::super::super::HardKill::After(_) => queue_wait_limit_s(timeout_seconds),
        _ => DEFAULT_QUEUE_WAIT_S,
    }
}

/// The queue wait for a job with this explicit timeout.
pub(super) fn queue_wait_limit_s(timeout_seconds: u64) -> u64 {
    timeout_seconds.clamp(MIN_QUEUE_WAIT_S, QUEUE_WAIT_LIMIT_CAP_S)
}

impl BgTaskRegistry {
    pub(super) fn record_admission_deadline(&self, task: &BgTask, request: &RunRequest) {
        let mut db = DeferredDbWrites::new(self, task);
        let Ok(mut state) = task.state.lock() else {
            return;
        };
        if state.metadata.is_terminal() {
            return;
        }
        let now = runner_wall_now_ms(state.metadata.project_root.as_deref());
        let Some(remote) = state.metadata.remote.as_mut() else {
            return;
        };
        if remote.admission_deadline_ms.is_some() {
            return;
        }
        // Reconnecting to the same job keeps its original window. Fresh
        // dispatches clear the previous deadline with the previous job ID.
        remote.admission_deadline_ms = Some(now.saturating_add(duration_ms(
            queue_wait_limit(request).saturating_add(REMOTE_REATTACH_GRACE),
        )));
        if let Err(error) = self.persist_task_locked(task, &state.metadata, &mut db) {
            crate::slog_warn!(
                "runon: could not save admission deadline task_id={}: {error}",
                task.task_id,
            );
        }
        task.remote_cancel_notify.notify_waiters();
    }
}

fn candidate(metadata: &PersistedTask) -> Option<(Uuid, u64)> {
    let remote = metadata.remote.as_ref()?;
    if metadata.is_terminal() || remote.cancel_requested || !unstarted_job(remote) {
        return None;
    }
    Some((remote.job_id?, remote.admission_deadline_ms?))
}

pub(super) async fn wait_admission(task: &BgTask) -> Uuid {
    loop {
        // A job can become addressable after its deadline. Register for job-ID
        // updates before inspecting the record so that change cannot be lost.
        let updated = task.remote_cancel_notify.notified();
        let saved = task.state.lock().ok().and_then(|state| {
            let (job, deadline) = candidate(&state.metadata)?;
            Some((job, deadline, state.metadata.project_root.clone()))
        });
        let Some((job, deadline, root)) = saved else {
            updated.await;
            continue;
        };
        tokio::select! {
            biased;
            _ = updated => continue,
            () = wait_runner_deadline(root.as_deref(), deadline, Duration::MAX) => {},
        }
        if task.state.lock().ok().and_then(|s| candidate(&s.metadata)) == Some((job, deadline)) {
            return job;
        }
    }
}

pub(super) async fn expire(
    registry: &BgTaskRegistry,
    task: &Arc<BgTask>,
    active: &mut worker::ActiveRemote,
    job: Uuid,
) {
    let client = active.client.as_ref();
    let brief = source_cancel::REMOTE_PLACEMENT_CANCEL_ACK_WAIT;
    // The cancel RPC acknowledges the request. Wait briefly for the separate
    // terminal proof without dropping the subscription or its return files.
    if active.sink.is_none() {
        active.sink = TaskSink::new(registry, task.clone()).ok();
    }
    let _ = tokio::time::timeout(brief, async {
        tokio::join!(cancel_once(client, task, job), async {
            read_proof(task, client, &mut active.stream, active.sink.as_mut()?).await
        })
    })
    .await;
    if let Some(sink) = active.sink.as_mut() {
        let _ = sink.checkpoint_progress();
    }
    let proof = task
        .state
        .lock()
        .ok()
        .and_then(|state| saved_proof(&state.metadata).cloned());
    if let Some(record) = proof {
        if exec::grade(&record) == Verdict::Cancelled && record.ran == Some(Ran::None) {
            registry.remote_terminal_with_note(
                task,
                RemoteFinish::AdmissionExpired,
                None,
                Some(ADMISSION_EXPIRED_NOTE),
            );
        } else {
            registry.remote_terminal(task, exec::grade(&record), None);
        }
        return;
    }
    registry.remote_terminal_with_note(task, RemoteFinish::AdmissionUnconfirmed, None, None);
    follow(registry, task, active).await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bash_background::persistence::{read_task, work_counts};
    use crate::exec_remote::wire_fixture::id;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn remote_admission_progress_placement_wait_ages_without_another_frame() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, _) =
            fixture::persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "true");
        let clock = fixture::PausedReattachClock::new(dir.path());
        let task = registry.task(&task_id).unwrap();
        {
            let mut state = task.state.lock().unwrap();
            let remote = state.metadata.remote.as_mut().unwrap();
            remote.accepted = false;
            remote.explicit_runon = true;
        }
        let mut sink = TaskSink::new(&registry, task).unwrap();
        sink.admission_progress(
            &Progress::new(
                ProgressPhase::PlacementWait,
                0,
                Some("resuming after a Remote Builds restart".into()),
            )
            .unwrap(),
        );
        let status_note = || {
            registry
                .status(&task_id, "session", Some(dir.path()), None, 0)
                .unwrap()
                .remote_phase_note
                .unwrap()
        };
        assert_eq!(
            status_note(),
            "The remote job is waiting for a free build host (0s so far): resuming after a Remote Builds restart."
        );

        clock.advance(Duration::from_secs(40 * 60));
        let expected = "The remote job is waiting for a free build host (40m so far): resuming after a Remote Builds restart.";
        assert_eq!(status_note(), expected);
        assert_eq!(
            registry
                .runon_launch_state(&task_id, "session")
                .unwrap()
                .admission_note
                .as_deref(),
            Some(expected)
        );
    }

    #[test]
    fn remote_admission_progress_queue_wait_ages_after_registry_restart() {
        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, paths) =
            fixture::persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "true");
        let clock = fixture::PausedReattachClock::new(dir.path());
        let task = registry.task(&task_id).unwrap();
        {
            let mut state = task.state.lock().unwrap();
            let remote = state.metadata.remote.as_mut().unwrap();
            remote.accepted = false;
            remote.queue_position = None;
            remote.explicit_runon = true;
        }
        TaskSink::new(&registry, task)
            .unwrap()
            .admission_progress(&Progress::new(ProgressPhase::QueueWait, 9_000, None).unwrap());
        let status_note = |registry: &BgTaskRegistry| {
            registry
                .status(&task_id, "session", Some(dir.path()), None, 0)
                .unwrap()
                .remote_phase_note
                .unwrap()
        };
        assert_eq!(status_note(&registry), "queued on the runner (9 s)");
        clock.advance(Duration::from_secs(60));
        assert_eq!(status_note(&registry), "queued on the runner (69 s)");
        drop(registry);

        clock.advance(Duration::from_secs(39 * 60));
        let restarted = fixture::registry();
        let saved = read_task(&paths.json).unwrap();
        assert_eq!(saved.remote.as_ref().unwrap().queue_wait_ms, Some(9_000));
        restarted
            .insert_rehydrated_task(saved, paths, false)
            .unwrap();
        assert_eq!(status_note(&restarted), "queued on the runner (2409 s)");
    }

    #[test]
    fn remote_admission_progress_queue_writes_are_coalesced() {
        let dir = tempfile::tempdir().unwrap();
        let _clock = fixture::PausedReattachClock::new(dir.path());
        let (registry, task_id, paths) = fixture::persist_accepted_with_snapshot(
            dir.path(),
            dir.path().join("unused"),
            "printf remote",
        );
        let task = registry.task(&task_id).unwrap();
        {
            let mut state = task.state.lock().unwrap();
            let remote = state.metadata.remote.as_mut().unwrap();
            remote.accepted = false;
            remote.job_id = None;
            registry.persist_task(&paths, &state.metadata).unwrap();
        }
        let mut sink = TaskSink::new(&registry, task.clone()).unwrap();
        let start = Instant::now();
        let elapsed_ms = Arc::new(AtomicU64::new(0));
        let clock_ticks = Arc::clone(&elapsed_ms);
        sink.set_progress_clock_for_test(Arc::new(move || {
            start + Duration::from_millis(clock_ticks.load(Ordering::Relaxed))
        }));
        let mut consumer = exec::StreamConsumer::new();
        work_counts::reset();

        // A simulated minute: 20 seconds queued at 10 updates/s, then a
        // 40-second build at 20 output chunks/s. No wall-clock sleeps.
        for ms in (100..=20_000).step_by(100) {
            elapsed_ms.store(ms, Ordering::Relaxed);
            let progress = Progress::new(ProgressPhase::QueueWait, ms, None)
                .unwrap()
                .with_job_id(id());
            consumer
                .consume(StreamRecord::Progress(progress), &mut sink)
                .unwrap();
            if ms == 100 {
                let saved = read_task(&paths.json).unwrap().remote.unwrap();
                assert_eq!(saved.job_id, Some(id()));
                assert_eq!(saved.queue_wait_ms, Some(ms));
                assert_eq!(saved.last_seq, None);
            }
        }
        let queue_writes = work_counts::get().renames;
        assert_eq!(
            task.snapshot(0).remote_phase_note.as_deref(),
            Some("queued on the runner (20 s)")
        );

        consumer
            .consume(StreamRecord::Accepted(Accepted::new(id(), 1)), &mut sink)
            .unwrap();
        consumer
            .consume(StreamRecord::Started(Started::new(0, 20_000, 1)), &mut sink)
            .unwrap();
        let transition_writes = work_counts::get().renames - queue_writes;
        for seq in 1..=800 {
            elapsed_ms.store(20_000 + seq * 50, Ordering::Relaxed);
            consumer
                .consume(
                    StreamRecord::Output(Output::new(
                        seq,
                        OutputStream::Stdout,
                        BytePayload(b"line\n".to_vec()),
                    )),
                    &mut sink,
                )
                .unwrap();
        }
        let output_writes = work_counts::get().renames - queue_writes - transition_writes;
        consumer
            .consume(
                StreamRecord::Terminal(TerminalRecord::new(
                    id(),
                    Outcome::Exit { code: 0 },
                    40_000,
                    20_000,
                    0,
                )),
                &mut sink,
            )
            .unwrap();
        let writes_per_minute = work_counts::get().renames;
        eprintln!("simulated remote job: {writes_per_minute} writes/min ({queue_writes} while queued, {output_writes} output checkpoints)");
        let saved = read_task(&paths.json).unwrap().remote.unwrap();
        assert_eq!(saved.job_id, Some(id()));
        assert_eq!(saved.queue_wait_ms, Some(20_000));
        assert!(saved.accepted && saved.started.is_some() && saved.terminal.is_some());
        assert_eq!((saved.last_seq, saved.stdout_len), (Some(800), 4_000));
        assert_eq!(output_writes, 8);
        assert_eq!(
            writes_per_minute, 32,
            "queue elapsed time should not force one write per frame"
        );
    }
}
