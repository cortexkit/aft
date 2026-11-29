use super::*;
use source_cancel::{runner_wall_now_ms, unstarted_job, wait_runner_deadline};

pub(super) const ADMISSION_EXPIRED_NOTE: &str =
    "runner never admitted the job within its queue limit; it did not run";
pub(super) const ADMISSION_UNCONFIRMED_NOTE: &str =
    "runner never admitted the job within its queue limit; cancellation not confirmed, so it may still run";

pub(super) fn awaiting_proof(metadata: &PersistedTask) -> bool {
    metadata.status == BgTaskStatus::FateUnknown
        && metadata.status_reason.as_deref() == Some(ADMISSION_UNCONFIRMED_NOTE)
}

pub(super) fn has_terminal_proof(record: &TerminalRecord) -> bool {
    // Ordinary terminal outcomes already prove the job ended. Only an
    // otherwise unknown outcome needs the runner's explicit liveness proof.
    !matches!(
        exec::grade(record),
        Verdict::HistoryExpired | Verdict::OutcomeUnknown
    ) || record.execution_ended()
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

async fn connect(task: &BgTask) -> Option<ExecRemoteClient> {
    let (path, identity) = {
        let state = task.state.lock().ok()?;
        let remote = state.metadata.remote.as_ref()?;
        (
            remote.connection_file.clone()?,
            subc_protocol::BindIdentity::new(remote.harness.clone(), remote.session.clone()),
        )
    };
    ExecRemoteClient::connect(&path, identity).await.ok()
}

async fn cancel_once(client: Option<&ExecRemoteClient>, task: &BgTask, job_id: Uuid) -> Option<()> {
    let connected;
    let client = if let Some(client) = client {
        client
    } else {
        connected = connect(task).await?;
        &connected
    };
    client.cancel_job(job_id).await.ok().map(|_| ())
}

async fn read_proof(
    task: &Arc<BgTask>,
    client: Option<&ExecRemoteClient>,
    stream: &mut Option<exec::RemoteStream>,
    sink: &mut TaskSink,
) -> Option<TerminalRecord> {
    if stream.is_none() {
        let point = task.state.lock().ok()?.metadata.remote.as_ref()?.point()?;
        let connected;
        let client = if let Some(client) = client {
            client
        } else {
            connected = connect(task).await?;
            &connected
        };
        *stream = Some(client.attach(point).await.ok()?);
    }
    let remote_stream = stream.as_mut()?;
    while let Ok(progress) = remote_stream.next(sink).await {
        let state = task.state.lock().ok()?;
        let remote = state.metadata.remote.as_ref()?;
        if remote.accepted && !platform_acknowledged(remote) {
            return None;
        }
        if matches!(progress, StreamProgress::Complete(_)) {
            return remote.terminal.clone().filter(has_terminal_proof);
        }
    }
    None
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
    let mut sink = TaskSink::new(registry, task.clone()).ok();
    let _ = tokio::time::timeout(brief, async {
        tokio::join!(cancel_once(client, task, job), async {
            read_proof(task, client, &mut active.stream, sink.as_mut()?).await
        })
    })
    .await;
    if let Some(sink) = sink.as_mut() {
        let _ = sink.checkpoint_progress();
    }
    if let Some(record) = saved_proof(task) {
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
    follow(registry, task, active, job).await;
}

fn saved_proof(task: &BgTask) -> Option<TerminalRecord> {
    let state = task.state.lock().ok()?;
    let remote = state.metadata.remote.as_ref()?;
    if remote.accepted && !platform_acknowledged(remote) {
        return None;
    }
    remote.terminal.clone().filter(has_terminal_proof)
}

pub(super) async fn follow(
    registry: &BgTaskRegistry,
    task: &Arc<BgTask>,
    active: &mut worker::ActiveRemote,
    job: Uuid,
) {
    // The runner could still admit the job after AFT reports its local
    // timeout. Allow a full run to report its result, even in that case.
    let follow_limit = task.state.lock().map_or(REMOTE_REATTACH_GRACE, |state| {
        let (remaining, _, run) = ReattachBudget::until_job_end(&state.metadata);
        remaining.max(run).saturating_add(REMOTE_REATTACH_GRACE)
    });
    let client = active.client.as_ref();
    let Ok(mut sink) = TaskSink::new(registry, task.clone()) else {
        return;
    };
    let retries = async {
        let mut delay = OWED_CANCEL_FIRST_BACKOFF;
        for _ in 0..OWED_CANCEL_ATTEMPTS {
            tokio::time::sleep(delay).await;
            let _ = tokio::time::timeout(
                source_cancel::REMOTE_PLACEMENT_CANCEL_ACK_WAIT,
                cancel_once(client, task, job),
            )
            .await;
            delay = delay.saturating_mul(2);
        }
        std::future::pending::<()>().await;
    };
    let result = async {
        loop {
            if let Some(record) = saved_proof(task) {
                break record;
            }
            // If the original stream disconnected, attach on a newly opened
            // route rather than reusing the failed connection.
            if let Some(record) = read_proof(task, None, &mut active.stream, &mut sink).await {
                break record;
            }
            let _ = sink.checkpoint_progress();
            active.stream = None;
            tokio::time::sleep(OWED_CANCEL_FIRST_BACKOFF).await;
        }
    };
    tokio::select! {
        proof = tokio::time::timeout(follow_limit, result) => {
            if let Ok(record) = proof {
                registry.remote_terminal(task, exec::grade(&record), None);
            }
        }
        () = retries => unreachable!("cancel retries leave the result watcher running"),
    }
    let _ = sink.checkpoint_progress();
}
