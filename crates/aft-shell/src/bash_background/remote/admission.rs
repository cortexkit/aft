use super::*;
use source_cancel::{runner_wall_now_ms, unstarted_job, wait_runner_deadline};
use terminal_proof::{cancel_once, follow, read_proof, saved_proof};

pub(super) const ADMISSION_EXPIRED_NOTE: &str =
    "runner never admitted the job within its queue limit; it did not run";
pub(super) const ADMISSION_UNCONFIRMED_NOTE: &str =
    "runner never admitted the job within its queue limit; cancellation not confirmed, so it may still run";

/// Six hours. Remote Builds stores a job's `queue_wait_limit_s` as given on
/// every target and never clamps or refuses it. The one-hour ceiling was the
/// limit of the earlier route that sent the job straight to the runner; jobs
/// are no longer admitted that way.
const QUEUE_WAIT_LIMIT_CAP_S: u64 = 21_600;

/// A short runtime should still get the usual chance to find an available
/// runner. Longer calls wait at most six hours.
pub(super) fn queue_wait_limit_s(timeout_seconds: u64) -> u64 {
    timeout_seconds.clamp(RUNNER_QUEUE_WAIT_LIMIT.as_secs(), QUEUE_WAIT_LIMIT_CAP_S)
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
        let run_timeout = request
            .timeout
            .map_or(DEFAULT_BG_TIMEOUT, Duration::from_secs);
        let queue_wait = request.queue_wait_limit_s.map_or_else(
            || recovery_queue_wait_allowance(run_timeout),
            Duration::from_secs,
        );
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
            queue_wait.saturating_add(REMOTE_REATTACH_GRACE),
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
