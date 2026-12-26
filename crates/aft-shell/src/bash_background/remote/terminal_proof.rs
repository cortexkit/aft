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

pub(super) fn record_cancel_job(metadata: &PersistedTask) -> Option<Uuid> {
    let remote = metadata.remote.as_ref()?;
    if metadata.status == BgTaskStatus::FateUnknown
        && !awaiting_proof(metadata)
        && remote.accepted
        && !platform_acknowledged(remote)
        && remote.cancel_pending
    {
        remote.job_id
    } else {
        None
    }
}

pub(super) fn settle_record_cancel(registry: &BgTaskRegistry, task: &BgTask, job_id: Uuid) {
    let mut db = DeferredDbWrites::new(registry, task);
    let Ok(mut state) = task.state.lock() else {
        return;
    };
    if record_cancel_job(&state.metadata) != Some(job_id) {
        return;
    }
    // The task may have been detached while the RPC was in flight. Under the
    // JSON write lock, verify the saved job and change only its debt field.
    let saved = (|| -> io::Result<bool> {
        let mut writes = task.db_write_order.lock_json_writes();
        let layout = resolve_task_layout(&task.paths.session_dir, &task.task_id)?;
        let mut record = read_task_at(&layout)?;
        if record.task_id != task.task_id {
            return Ok(false);
        }
        let Some(remote) = record.remote.as_mut() else {
            return Ok(false);
        };
        if remote.job_id != Some(job_id) {
            return Ok(false);
        }
        remote.cancel_pending = false;
        write_task_at(&layout, &record)?;
        *writes += 1;
        db.capture(&record);
        Ok(true)
    })();
    match saved {
        Ok(true) => {
            state.metadata.remote.as_mut().unwrap().cancel_pending = false;
            task.drain_reply
                .publish_metadata(&state.metadata, task.hard_kill_renewable);
        }
        Ok(false) => {
            crate::slog_warn!("runon: cancel for job {job_id} did not settle a replacement record")
        }
        Err(error) => {
            tracing::warn!(job_id = %job_id, error = %error, "could not settle a pending cancel for a remote job")
        }
    }
}

pub(super) async fn retry_record_cancel(registry: &BgTaskRegistry, task: &BgTask, replay: bool) {
    let saved = task.state.lock().ok().and_then(|state| {
        let job_id = record_cancel_job(&state.metadata)?;
        let remote = state.metadata.remote.as_ref()?;
        let connection = remote.connection_file.clone()?;
        let identity =
            subc_protocol::BindIdentity::new(remote.harness.clone(), remote.session.clone());
        let remaining_ms = ReattachBudget::job_end(&state.metadata)
            .0
            .saturating_add(duration_ms(REMOTE_REATTACH_GRACE))
            .saturating_sub(admission_now_ms(state.metadata.project_root.as_deref()));
        Some((job_id, connection, identity, remaining_ms))
    });
    let Some((job_id, connection, identity, remaining_ms)) = saved else {
        return;
    };
    // Once the runner's time limit and grace have passed, stop live retries
    // and leave the record owed. A later project replay may send one more
    // idempotent cancel, even if the runner has already ended the job.
    let replay_once = replay && remaining_ms == 0;
    let bound = if replay_once {
        source_cancel::REMOTE_PLACEMENT_CANCEL_ACK_WAIT
    } else {
        Duration::from_millis(remaining_ms)
    };
    let deadline = tokio::time::Instant::now() + bound;
    let mut backoff = OWED_CANCEL_FIRST_BACKOFF;
    while tokio::time::Instant::now() < deadline
        && !registry.inner.shutdown.load(Ordering::Acquire)
        && task
            .state
            .lock()
            .is_ok_and(|state| record_cancel_job(&state.metadata) == Some(job_id))
    {
        let attempt_end = (tokio::time::Instant::now()
            + source_cancel::REMOTE_PLACEMENT_CANCEL_ACK_WAIT)
            .min(deadline);
        match tokio::time::timeout_at(attempt_end, async {
            let client = ExecRemoteClient::connect(&connection, identity.clone()).await?;
            source_cancel::matching_cancel_ack(&client, job_id).await
        })
        .await
        {
            Ok(Ok(())) => {
                settle_record_cancel(registry, task, job_id);
                return;
            }
            Ok(Err(error)) => {
                tracing::warn!(job_id = %job_id, error = %error, "cancel failed for a remote job")
            }
            Err(_) => {
                tracing::warn!(job_id = %job_id, reason = "timeout", "cancel timed out for a remote job")
            }
        }
        if replay_once {
            return;
        }
        tokio::time::sleep_until((tokio::time::Instant::now() + backoff).min(deadline)).await;
        backoff = backoff.saturating_mul(2).min(Duration::from_secs(30));
    }
}

pub(super) fn has_terminal_proof(record: &TerminalRecord) -> bool {
    // Ordinary terminal outcomes already prove the job ended. Only an
    // otherwise unknown outcome needs the runner's explicit liveness proof.
    !matches!(
        exec::grade(record),
        Verdict::HistoryExpired | Verdict::OutcomeUnknown
    ) || record.execution_ended()
}

pub(super) fn windows_exit(task: &BgTask, stream: &exec::RemoteStream, verdict: &Verdict) -> bool {
    // A resumed stream can replay the exit without replaying acceptance.
    // The Windows-specific outcome proves the platform for the attached job,
    // but it must not override an acceptance that failed to acknowledge Windows.
    // The worker diverts platform mismatches, and the stream checks the terminal job ID.
    // A cancel or the time limit can end the job with a Windows exit code, too.
    let ended = matches!(
        verdict,
        Verdict::Exited { .. } | Verdict::CancelKilled | Verdict::DeadlineKilled
    );
    if !stream.is_attach() || !ended {
        return false;
    }
    let Some(point) = stream.resume_point() else {
        return false;
    };
    task.state.lock().is_ok_and(|state| {
        state.metadata.remote.as_ref().is_some_and(|remote| {
            !remote.accepted
                && remote.accepted_platform.is_none()
                && remote.terminal.as_ref().is_some_and(|record| {
                    record.job_id == point.job_id
                        && matches!(record.outcome, Outcome::WindowsExit { .. })
                        && record.ran != Some(Ran::None)
                })
        })
    })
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

pub(super) fn confirmed_caller_cancel(metadata: &PersistedTask) -> bool {
    let Some(remote) = metadata.remote.as_ref() else {
        return false;
    };
    // A cancel request alone is not proof: the terminal must show that the
    // same job we sent exec.cancel for has ended.
    let Some(remote_types::CallerCancel::Sent(job_id)) = remote.caller_cancel else {
        return false;
    };
    saved_proof(metadata).is_some_and(|record| {
        record.job_id == job_id
            && (platform_acknowledged(remote) || source_cancel::proves_no_start(record))
    })
}

impl BgTaskRegistry {
    pub(super) fn finish_caller_cancel(&self, task: &Arc<BgTask>) -> bool {
        if !task.state.lock().is_ok_and(|state| {
            !state.metadata.is_terminal() && confirmed_caller_cancel(&state.metadata)
        }) {
            return false;
        }
        self.remote_terminal(task, Verdict::Cancelled, None);
        true
    }
}

pub(in crate::bash_background) fn terminal_metadata_from_proof(
    metadata: &mut PersistedTask,
) -> Option<()> {
    let record = metadata.remote.as_ref()?.terminal.as_ref()?;
    let caller_cancelled = confirmed_caller_cancel(metadata);
    let verdict = if caller_cancelled {
        Verdict::Cancelled
    } else {
        exec::grade(record)
    };
    // A refusal to start can still trigger a draining retry or local fallback;
    // it is not a completed run that the read-only disk fallback may settle.
    if matches!(verdict, Verdict::RunLocally { .. }) {
        return None;
    }
    let (status, code, reason) = terminal_outcome(verdict, None);
    let reason = if caller_cancelled {
        source_cancel::terminal_note_reason(metadata, &status, reason, false)
    } else {
        reason
    };
    let reason = source_cancel::terminal_proof_reason(metadata, &status, reason);
    metadata.mark_terminal(status, code, reason);
    Some(())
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
        if sink.registry.inner.detached.load(Ordering::Acquire)
            || task
                .state
                .lock()
                .is_ok_and(|state| state.metadata.is_terminal() && !awaiting_proof(&state.metadata))
        {
            return None;
        }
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
        let mut failures = 0u32;
        while !registry.inner.detached.load(Ordering::Acquire) {
            let saved = {
                let state = task.state.lock().ok()?;
                if !awaiting_proof(&state.metadata) {
                    return None;
                }
                saved_proof(&state.metadata).cloned()
            };
            if let Some(record) = saved {
                return Some(record);
            }
            if let Some(record) = read_proof(task, None, &mut active.stream, &mut sink).await {
                return Some(record);
            }
            if registry.inner.detached.load(Ordering::Acquire) {
                break;
            }
            let _ = sink.checkpoint_progress();
            active.stream = None;
            tokio::time::sleep(reattach_backoff(failures)).await;
            failures = failures.saturating_add(1);
        }
        None
    };
    tokio::select! {
        proof = tokio::time::timeout(follow_limit, result) => {
            if let Ok(Some(record)) = proof {
                registry.remote_terminal(task, exec::grade(&record), None);
            }
        }
        () = retries => unreachable!("cancel retries leave the result watcher running"),
    }
    if !registry.inner.detached.load(Ordering::Acquire) {
        let _ = sink.checkpoint_progress();
    }
}
