use super::*;
use source_cancel::{runner_wall_now_ms, unstarted_job, wait_runner_deadline};

pub(super) const ADMISSION_EXPIRED_NOTE: &str =
    "runner never admitted the job within its queue limit; it did not run";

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

pub(super) async fn cancel_expired_admission(
    client: Option<&ExecRemoteClient>,
    task: &BgTask,
    job_id: Uuid,
) {
    let cancel = async {
        if let Some(client) = client {
            return client.cancel_job(job_id).await.ok();
        }
        // The deadline may expire while a restarted worker is still connecting.
        // Try the saved route once without starting another recovery loop.
        let (path, identity) = {
            let state = task.state.lock().ok()?;
            let remote = state.metadata.remote.as_ref()?;
            (
                remote.connection_file.clone()?,
                subc_protocol::BindIdentity::new(remote.harness.clone(), remote.session.clone()),
            )
        };
        let client = ExecRemoteClient::connect(&path, identity).await.ok()?;
        client.cancel_job(job_id).await.ok()
    };
    if !matches!(
        tokio::time::timeout(source_cancel::REMOTE_PLACEMENT_CANCEL_ACK_WAIT, cancel).await,
        Ok(Some(_))
    ) {
        crate::slog_warn!(
            "runon: runner did not acknowledge cancel after admission deadline task_id={} job_id={job_id}",
            task.task_id,
        );
    }
}
