use super::*;

pub(in crate::bash_background::registry) fn awaiting_proof(metadata: &PersistedTask) -> bool {
    metadata.status == BgTaskStatus::FateUnknown
        && matches!(
            metadata.status_reason.as_deref(),
            Some(
                admission::ADMISSION_UNCONFIRMED_NOTE
                    | source_cancel::KILL_UNCONFIRMED_NOTE
                    | source_cancel::PLACEMENT_CANCEL_UNCONFIRMED_NOTE
            )
        )
}

pub(in crate::bash_background::registry) fn needs_terminal_recovery(
    metadata: &PersistedTask,
) -> bool {
    metadata.is_terminal()
        && metadata
            .remote
            .as_ref()
            .is_some_and(|remote| remote.cancel_pending || awaiting_proof(metadata))
}

pub(super) fn has_terminal_proof(record: &TerminalRecord) -> bool {
    // Ordinary terminal outcomes already prove the job ended. Only an
    // otherwise unknown outcome needs the runner's explicit liveness proof.
    !matches!(
        exec::grade(record),
        Verdict::HistoryExpired | Verdict::OutcomeUnknown
    ) || record.execution_ended()
}

pub(super) fn saved_proof(metadata: &PersistedTask) -> Option<&TerminalRecord> {
    let remote = metadata.remote.as_ref()?;
    if remote.accepted && !platform_acknowledged(remote) {
        return None;
    }
    remote
        .terminal
        .as_ref()
        .filter(|record| has_terminal_proof(record))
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

pub(super) async fn cancel_once(
    client: Option<&ExecRemoteClient>,
    task: &BgTask,
    job: Uuid,
) -> Option<()> {
    let connected;
    let client = if let Some(client) = client {
        client
    } else {
        connected = connect(task).await?;
        &connected
    };
    client.cancel_job(job).await.ok().map(|_| ())
}

pub(super) async fn read_proof(
    task: &BgTask,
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
    let stream = stream.as_mut()?;
    while let Ok(progress) = stream.next(sink).await {
        let state = task.state.lock().ok()?;
        let remote = state.metadata.remote.as_ref()?;
        if remote.accepted && !platform_acknowledged(remote) {
            return None;
        }
        if matches!(progress, StreamProgress::Complete(_)) {
            return saved_proof(&state.metadata).cloned();
        }
    }
    None
}

fn job_id(task: &BgTask) -> Option<Uuid> {
    task.state.lock().ok()?.metadata.remote.as_ref()?.job_id
}

pub(super) async fn follow(
    registry: &BgTaskRegistry,
    task: &Arc<BgTask>,
    active: &mut worker::ActiveRemote,
) {
    // Nothing can reach an unidentified job after the original stream is lost.
    if active.stream.is_none() && job_id(task).is_none() {
        return;
    }
    // The runner could still start the job after AFT reports its local end.
    let follow_limit = task.state.lock().map_or(REMOTE_REATTACH_GRACE, |state| {
        let (remaining, _, run) = ReattachBudget::until_job_end(&state.metadata);
        remaining.max(run).saturating_add(REMOTE_REATTACH_GRACE)
    });
    let Some(mut sink) = active
        .sink
        .take()
        .or_else(|| TaskSink::new(registry, task.clone()).ok())
    else {
        return;
    };
    let retries = async {
        let mut cancel_client = active.client.as_ref();
        let mut delay = OWED_CANCEL_FIRST_BACKOFF;
        for _ in 0..OWED_CANCEL_ATTEMPTS {
            tokio::time::sleep(delay).await;
            let job = loop {
                if let Some(job) = job_id(task) {
                    break job;
                }
                tokio::time::sleep(OWED_CANCEL_FIRST_BACKOFF).await;
            };
            if !matches!(
                tokio::time::timeout(
                    source_cancel::REMOTE_PLACEMENT_CANCEL_ACK_WAIT,
                    cancel_once(cancel_client, task, job),
                )
                .await,
                Ok(Some(()))
            ) {
                // Try a fresh route for cancellation without dropping the
                // client that owns the original result subscription.
                cancel_client = None;
            }
            delay = delay.saturating_mul(2);
        }
        std::future::pending::<()>().await;
    };
    let result = async {
        loop {
            if let Some(record) = task
                .state
                .lock()
                .ok()
                .and_then(|state| saved_proof(&state.metadata).cloned())
            {
                break record;
            }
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
