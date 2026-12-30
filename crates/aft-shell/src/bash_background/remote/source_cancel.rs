use super::*;
use crate::bash_background::buffer::{running_disk_limit_bytes, OUTPUT_LIMIT_REASON};
use remote_types::CallerCancel;
use std::cell::Cell;

const PLATFORM_MISMATCH_NOTE: &str = "remote outcome unknown: Windows platform was not acknowledged; cancel requested; result not trusted";

impl TaskSink {
    pub(super) fn drop_output_over_limit(
        &mut self,
        seq: u64,
        stream: Option<&OutputStream>,
        offset: u64,
        bytes: u64,
    ) -> io::Result<bool> {
        let progress = self.output_progress;
        let previous = progress.output_limit_dropped_bytes;
        if bytes == 0
            || (previous == 0
                && progress.retains(
                    bytes,
                    running_disk_limit_bytes(&self.task.paths.session_dir),
                ))
        {
            return Ok(false);
        }
        if progress.last_seq.is_some_and(|last| seq <= last) {
            return Ok(true);
        }

        self.output_progress.output_limit_dropped_bytes = previous.saturating_add(bytes);
        if previous == 0 {
            // Use the same runner cancellation as an explicit task kill.
            // Stop writing now rather than waiting for the runner to answer.
            let mut state = self
                .task
                .lock_state()
                .map_err(|_| io::Error::other("task lock poisoned"))?;
            let remote = state
                .metadata
                .remote
                .as_mut()
                .ok_or_else(|| io::Error::other("remote record absent"))?;
            request_cancel(remote, &self.task.paths, false);
            drop(state);
            self.output_progress.last_seq = Some(seq);
            if let Err(error) = self.commit(|remote| remote.output_received |= stream.is_some()) {
                crate::slog_warn!(
                    "failed to save remote output limit for {}: {error}",
                    self.task.task_id
                );
            }
            let _ = self.registry.inner.wake_tx.try_send(());
        } else if let Err(error) = self.progress(seq, stream.cloned(), offset) {
            self.output_progress = progress;
            return Err(error);
        }
        Ok(true)
    }
}

pub(super) fn terminal_note_reason(
    metadata: &PersistedTask,
    status: &BgTaskStatus,
    mut reason: Option<String>,
    kill_unconfirmed: bool,
) -> Option<String> {
    if *status == BgTaskStatus::Killed
        && super::scope_end_label(metadata.status_reason.as_deref()).is_some()
    {
        reason = metadata.status_reason.clone();
    }
    if kill_unconfirmed {
        return reason;
    }
    with_output_limit_reason(metadata, status, reason)
}

fn with_output_limit_reason(
    metadata: &PersistedTask,
    status: &BgTaskStatus,
    reason: Option<String>,
) -> Option<String> {
    if !metadata
        .remote
        .as_ref()
        .is_some_and(|remote| remote.output_limit_dropped_bytes > 0)
    {
        return reason;
    }
    match (status, reason) {
        (BgTaskStatus::Killed, _) | (_, None) => Some(OUTPUT_LIMIT_REASON.into()),
        (_, Some(reason)) => Some(format!("{reason}\n{OUTPUT_LIMIT_REASON}")),
    }
}

pub(super) fn terminal_proof_reason(
    metadata: &PersistedTask,
    status: &BgTaskStatus,
    reason: Option<String>,
) -> Option<String> {
    let reason = remote_oom_kill(metadata)
        .map(|oom| oom.message())
        .or(reason);
    terminal_status_reason(
        metadata,
        status,
        with_output_limit_reason(metadata, status, reason),
    )
}

pub(super) fn terminal_status_reason(
    metadata: &PersistedTask,
    status: &BgTaskStatus,
    note_reason: Option<String>,
) -> Option<String> {
    if matches!(status, BgTaskStatus::Killed | BgTaskStatus::FateUnknown)
        && metadata.status_reason.as_deref() == Some(STOPPED_BY_PERSON_REASON)
    {
        Some(STOPPED_BY_PERSON_REASON.into())
    } else {
        note_reason
    }
}

fn observed_execution(remote: &RemoteTask) -> bool {
    remote.started.is_some()
        || remote.output_received
        || remote.stdout_len != 0
        || remote.stderr_len != 0
        || remote.unknown_len != 0
        || remote
            .gap_recovery
            .as_ref()
            .is_some_and(exec::GapRecovery::observed_execution)
}

pub(super) fn proves_no_start(record: &TerminalRecord) -> bool {
    // Unknown or expired history does not prove a command never ran. A kill
    // reason or a sequence cursor would contradict a pre-dispatch result.
    record.ran == Some(Ran::None)
        && record.killed.is_none()
        && record.last_seq.is_none()
        && matches!(
            record.outcome,
            Outcome::Cancelled | Outcome::RefusedBeforeStart { .. }
        )
}

impl BgTaskRegistry {
    pub(in crate::bash_background::registry) fn record_owner_pause_remote(
        &self,
        task: &Arc<BgTask>,
        saves: &mut KillStateSave,
    ) -> Result<(), String> {
        // Mark the task finished locally without losing the cancel that may
        // still be owed to the runner.
        self.record_remote_cancel_with_saves(task, true, saves)?;
        self.remote_terminal(task, Verdict::Cancelled, None);
        Ok(())
    }

    /// Stop a pending resubmission instead of sending it. AFT resubmits a
    /// job the build server refused before starting it, either because the
    /// server was draining (shutting down) or because its job-signing check
    /// refused with a hint to retry. Withholding that resubmission settles an
    /// owner's pause: the server refused the job, so nothing is left to cancel
    /// there.
    pub(super) fn cancel_draining_retry(&self, task: &Arc<BgTask>) {
        if !self.finish_owner_pause_cancel(task, Ok(())) {
            self.remote_terminal(task, Verdict::Cancelled, None);
        }
    }

    /// A retry worker that stops without resubmitting must settle any owner
    /// pause still waiting for its reported cancellation outcome.
    pub(super) fn settle_owner_pause_without_resubmit(&self, task: &Arc<BgTask>) {
        let unsettled = task.state.lock().is_ok_and(|state| {
            state
                .metadata
                .remote
                .as_ref()
                .is_some_and(|remote| remote.owner_pause_cancel.is_none())
        });
        if unsettled {
            self.finish_owner_pause_cancel(task, Ok(()));
        }
    }

    pub(super) fn finish_unacknowledged_platform_terminal(
        &self,
        task: &Arc<BgTask>,
    ) -> Result<(), String> {
        // A queued job can be cancelled before it ever sends Accepted, which
        // is the only record that can acknowledge the platform. Trust only
        // a terminal cancellation that proves the command never started.
        let proof = {
            let state = task.state.lock().map_err(|_| "task lock poisoned")?;
            state.metadata.remote.as_ref().and_then(|remote| {
                let record = remote.terminal.as_ref()?;
                (!remote.accepted
                    && remote.cancel_requested
                    && remote.last_seq.is_none()
                    && !observed_execution(remote)
                    && matches!(record.outcome, Outcome::Cancelled)
                    && proves_no_start(record))
                .then(|| record.clone())
            })
        };
        let Some(record) = proof else {
            return Err(
                "remote outcome unknown: Windows platform was not acknowledged; result not trusted"
                    .into(),
            );
        };
        self.remote_terminal_with_note(task, RemoteFinish::NeverStarted(record), None, None);
        Ok(())
    }

    pub(super) async fn cancel_unacknowledged_platform(
        &self,
        task: &Arc<BgTask>,
        client: &ExecRemoteClient,
        platform_cancel: &mut Option<tokio::task::JoinHandle<Option<Uuid>>>,
        mut stream: Option<&mut exec::RemoteStream>,
    ) -> Result<(), String> {
        let resume = task.state.lock().ok().and_then(|state| {
            let remote = state.metadata.remote.as_ref()?;
            let point = ResumePoint {
                job_id: remote.job_id?,
                last_seq: remote.last_seq,
                gap_recovery: None,
                last_output_seq: remote.last_output_seq(),
            };
            Some((point, observed_execution(remote)))
        });
        if let Some((point, observed)) = resume {
            let observed = Cell::new(observed);
            let cancel_acknowledged = Cell::new(false);
            let job_id = point.job_id;
            #[cfg(test)]
            let observation_barrier =
                task.state.lock().is_ok_and(|state| {
                    state.metadata.project_root.as_ref().is_some_and(|root| {
                        platform_proof_test_barriers().lock().unwrap().remove(root)
                    })
                });
            #[cfg(test)]
            let original_reads = tokio::sync::Notify::new();
            #[cfg(test)]
            let queue_original_terminal = task.state.lock().is_ok_and(|state| {
                state.metadata.project_root.as_ref().is_some_and(|root| {
                    platform_cancel_early_terminals()
                        .lock()
                        .unwrap()
                        .remove(root)
                })
            });
            // This proof wait does not block the executor or extend the foreground deadline.
            let read_proof = on_heap(|| async {
                #[cfg(test)]
                if queue_original_terminal {
                    // The fixture sends the run terminal before replying to status.
                    client.status().await.ok()?;
                }
                // Dropping an RPC future can remove a request the SDK has
                // queued but not written. Keep the cancel alive independently
                // of which subscription supplies the result.
                let cancel_client = client.clone();
                #[cfg(test)]
                let cancel_root = task
                    .state
                    .lock()
                    .ok()
                    .and_then(|state| state.metadata.project_root.clone());
                *platform_cancel = Some(tokio::spawn(async move {
                    let result = tokio::time::timeout(REMOTE_PLACEMENT_CANCEL_ACK_WAIT, async {
                        #[cfg(test)]
                        if let Some(root) = cancel_root.as_deref() {
                            seams::draining_gate(
                                root,
                                seams::DrainingGate::PlatformCancelBeforeWrite,
                            )
                            .await;
                        }
                        matching_cancel_ack(&cancel_client, job_id).await
                    })
                    .await;
                    matches!(result, Ok(Ok(()))).then_some(job_id)
                }));
                let cancel_and_attach = async {
                    if let Some(cancel) = platform_cancel.as_mut() {
                        cancel_acknowledged.set(cancel.await.ok().flatten().is_some());
                    }
                    *platform_cancel = None;
                    let mut stream = client.attach(point).await?;
                    #[cfg(test)]
                    if observation_barrier {
                        // The fixture sends both streams' records before answering status.
                        client.status().await?;
                        // The select has already polled the original stream in
                        // this pass, so the attached stream's terminal, which
                        // is ready, is read before the original's start.
                        original_reads.notify_one();
                    }
                    read_cancel_terminal(&mut stream, Some(&observed)).await
                };
                let original = async {
                    let stream = stream.as_deref_mut()?;
                    #[cfg(test)]
                    if observation_barrier {
                        original_reads.notified().await;
                    }
                    read_cancel_terminal(stream, Some(&observed)).await.ok()
                };
                // The cancel reply itself is not terminal proof.
                tokio::select! {
                    biased;
                    Some(record) = original => Some(record),
                    Ok(record) = cancel_and_attach => {
                        // Polling the original stream first is not enough. The
                        // connection's reader runs on another thread and can
                        // deliver a start there, and then this terminal, after
                        // that poll and before the attached stream's.
                        if let Some(stream) = stream.as_deref_mut() {
                            read_delivered_start(stream, &observed).await;
                        }
                        Some(record)
                    }
                    else => None,
                }
            });
            let proof = tokio::time::timeout(REMOTE_PLACEMENT_CANCEL_ACK_WAIT, read_proof)
                .await
                .ok()
                .flatten();
            let runner_ended = proof
                .as_ref()
                .is_some_and(terminal_proof::has_terminal_proof);
            if let Some(record) = proof.filter(|record| !observed.get() && proves_no_start(record))
            {
                self.remote_terminal_with_note(
                    task,
                    RemoteFinish::NeverStarted(record),
                    None,
                    None,
                );
                return Ok(());
            }
            if !self.finish_owner_pause_cancel(task, Err(PLATFORM_MISMATCH_NOTE.into())) {
                self.remote_terminal_with_note(
                    task,
                    RemoteFinish::PlatformMismatch {
                        job_id,
                        cancel_owed: !runner_ended && !cancel_acknowledged.get(),
                    },
                    Some(PLATFORM_MISMATCH_NOTE.into()),
                    None,
                );
            }
            return Ok(());
        }
        Err(PLATFORM_MISMATCH_NOTE.into())
    }

    #[cfg(test)]
    pub(super) fn record_remote_cancel(&self, task: &Arc<BgTask>) -> Result<bool, String> {
        self.record_remote_cancel_owed(task, false)
    }

    /// Record the cancellation intent on a remote task that is not finished
    /// yet, and wake its worker. With `owed`, also record that the runner
    /// is still owed the cancel (`RemoteTask::cancel_pending`), in the same
    /// write: a caller about to mark the task finished before the worker has
    /// sent it must leave that debt in the saved record. Nothing is owed for
    /// a job the runner already reported a terminal for. Returns false when
    /// the task runs locally.
    pub(in crate::bash_background::registry) fn record_remote_cancel_owed(
        &self,
        task: &Arc<BgTask>,
        owed: bool,
    ) -> Result<bool, String> {
        self.record_remote_cancel_with_saves(task, owed, &mut KillStateSave::default())
    }

    pub(in crate::bash_background::registry) fn claim_session_stop_cancel(
        &self,
        task: &Arc<BgTask>,
    ) -> Result<bool, String> {
        self.reserve_remote_cancel(
            task,
            true,
            &mut KillStateSave::default(),
            false,
            false,
            false,
        )
        .map(|claim| claim.is_some_and(|(_, first)| first))
    }

    pub(super) fn record_remote_cancel_with_saves(
        &self,
        task: &Arc<BgTask>,
        owed: bool,
        saves: &mut KillStateSave,
    ) -> Result<bool, String> {
        self.reserve_remote_cancel(task, owed, saves, false, false, false)
            .map(|reserved| reserved.is_some())
    }

    fn reserve_remote_cancel(
        &self,
        task: &Arc<BgTask>,
        owed: bool,
        saves: &mut KillStateSave,
        reply_kill: bool,
        bound_kill_wait: bool,
        person_stop: bool,
    ) -> Result<Option<(bool, bool)>, String> {
        let mut reply_reserved = false;
        let mut first = false;
        {
            let mut db = DeferredDbWrites::new(self, task);
            let mut state = task.state.lock().map_err(|_| "task lock poisoned")?;
            if !state.metadata.is_terminal() {
                let deadline = bound_kill_wait
                    .then(|| runner_wall_now_ms(state.metadata.project_root.as_deref()))
                    .map(|now| now.saturating_add(duration_ms(REMOTE_PLACEMENT_CANCEL_WAIT)));
                let Some(remote) = state.metadata.remote.as_mut() else {
                    return Ok(None);
                };
                first = !remote.cancel_requested;
                request_cancel(remote, &task.paths, owed);
                remote.caller_cancel.get_or_insert(CallerCancel::Requested);
                if let Some(deadline) = deadline {
                    remote.kill_deadline_ms.get_or_insert(deadline);
                }
                if first && person_stop {
                    state.metadata.status_reason = Some(STOPPED_BY_PERSON_REASON.into());
                }
                if first && reply_kill {
                    reply_reserved = self.reserve_awaited_kill_reply(task, &mut state);
                }
                saves.record(
                    task,
                    self.persist_task_locked(task, &state.metadata, &mut db),
                    false,
                );
            }
        }
        task.remote_cancel_notify.notify_waiters();
        task.remote_cancel_notify.notify_one();
        task.remote_control.signal();
        Ok(Some((reply_reserved, first)))
    }

    #[cfg(test)]
    pub(super) fn kill_remote_task(&self, task: &Arc<BgTask>) -> Result<BgTaskSnapshot, String> {
        self.kill_remote_task_with_saves(task, KillStateSave::default(), false, false)
            .map_err(|error| error.to_string())
    }

    pub(in crate::bash_background::registry) fn kill_remote_task_with_saves(
        &self,
        task: &Arc<BgTask>,
        mut saves: KillStateSave,
        reply_kill: bool,
        person_stop: bool,
    ) -> Result<BgTaskSnapshot, RegistryError> {
        let metadata = task
            .lock_state()
            .map_err(|_| "task lock poisoned")?
            .metadata
            .clone();
        if let Some(job_id) = (!person_stop)
            .then(|| unknown_remote_cancel_job(&metadata))
            .flatten()
        {
            // The job may still be running after AFT marked its fate unknown.
            // Probe without replacing the saved outcome with a cancel receipt.
            let bound = remote_kill_settle_bound().min(ReattachBudget::until_job_end(&metadata).0);
            let owes_cancel = terminal_proof::record_cancel_job(&metadata) == Some(job_id);
            let (send_probe, receive_probe) = std::sync::mpsc::sync_channel(1);
            let (reply_built, wait_for_reply) = std::sync::mpsc::sync_channel(1);
            let registry = self.clone();
            let settling = Arc::clone(task);
            let probe = std::thread::Builder::new()
                .name("aft-remote-stop-probe".into())
                .spawn(move || {
                    let runtime = match tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    {
                        Ok(runtime) => runtime,
                        Err(error) => {
                            let _ = send_probe.send(Err(error.to_string()));
                            return;
                        }
                    };
                    let result = runtime.block_on(async {
                        tokio::time::timeout(bound, cancel_unknown_remote(&metadata, job_id))
                            .await
                            .map_err(|_| "runner confirmation timed out".to_string())?
                    });
                    let ended = result.as_ref().is_ok_and(|(_, proof)| proof.is_some());
                    if send_probe.send(result).is_ok()
                        && owes_cancel
                        && ended
                        && wait_for_reply.recv().is_ok()
                    {
                        // Persistence can wait for aft.db. Keep the probe's runtime
                        // alive for settlement, not for the stop reply.
                        let _ = runtime.block_on(async {
                            tokio::task::spawn_blocking(move || {
                                terminal_proof::settle_record_cancel(&registry, &settling, job_id);
                            })
                            .await
                        });
                    }
                });
            let result = match probe {
                Ok(_) => receive_probe
                    .recv()
                    .unwrap_or_else(|_| Err("runner cancellation probe stopped".into())),
                Err(error) => Err(error.to_string()),
            };
            let mut snapshot = self.snapshot_with_terminal_cache(task, 8 * 1024);
            snapshot.stop_evidence = result.as_ref().ok().and_then(|(_, proof)| *proof);
            snapshot.remote_cancel = Some(result.map(|(note, _)| note).unwrap_or_else(|error| {
                format!("remote cancellation unconfirmed; outcome is still unknown: {error}")
            }));
            snapshot.kill_state_warning = saves.into_warning();
            let _ = reply_built.send(());
            return Ok(snapshot);
        }
        let Some((reply_reserved, first)) =
            self.reserve_remote_cancel(task, false, &mut saves, reply_kill, true, person_stop)?
        else {
            if person_stop {
                return self.kill_with_reply_intent(
                    &task.task_id,
                    &task.session_id,
                    BgTaskStatus::Killed,
                    Some(STOPPED_BY_PERSON_REASON.into()),
                    reply_kill,
                );
            }
            return Ok(self.kill(&task.task_id, &task.session_id)?);
        };
        let mut bound = remote_kill_settle_bound();
        if person_stop && !first {
            bound = bound.min(KILL_IN_FLIGHT_WAIT);
        }
        let state = task.state.lock().map_err(|_| "task lock poisoned")?;
        let (mut state, _) = task
            .kill_settled
            .wait_timeout_while(state, bound, |s| !s.metadata.is_terminal())
            .map_err(|_| "task lock poisoned")?;
        if !state.metadata.is_terminal() {
            if reply_reserved {
                state.awaited_runtime.kill_reply = false;
            }
            let job_id = state
                .metadata
                .remote
                .as_ref()
                .and_then(|remote| remote.job_id);
            drop(state);
            let hint = if aft_base::tool_gate::reply_tool_available("bash_status") {
                "; inspect bash_status (never rerun)"
            } else {
                "; never rerun"
            };
            let message = match job_id {
                None => format!(
                    "remote cancellation pending for task {}; no job id was received, so the job may still run; AFT will cancel it when its job id arrives{hint}",
                    task.task_id,
                ),
                Some(job_id) => format!(
                    "remote cancellation pending for job {job_id}; the job may still run until the build server confirms it stopped{hint}"
                ),
            };
            let mut snapshot = self.snapshot_with_terminal_cache(task, 8 * 1024);
            snapshot.kill_state_warning = saves.into_warning();
            // The job may have ended since the wait gave up.
            if snapshot.info.status.is_terminal() {
                return Ok(snapshot);
            }
            return Err(RegistryError::CancelPending {
                message,
                snapshot: Box::new(snapshot),
            });
        }
        drop(state);
        let mut snapshot = self.snapshot_with_terminal_cache(task, 8 * 1024);
        snapshot.kill_state_warning = saves.into_warning();
        Ok(snapshot)
    }
}

#[cfg(test)]
pub(super) fn platform_proof_test_barriers() -> &'static Mutex<std::collections::HashSet<PathBuf>> {
    static ROOTS: std::sync::OnceLock<Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::OnceLock::new();
    ROOTS.get_or_init(Default::default)
}

#[cfg(test)]
pub(super) fn platform_cancel_early_terminals() -> &'static Mutex<std::collections::HashSet<PathBuf>>
{
    static ROOTS: std::sync::OnceLock<Mutex<std::collections::HashSet<PathBuf>>> =
        std::sync::OnceLock::new();
    ROOTS.get_or_init(Default::default)
}

/// A locally terminal unknown outcome is not proof that the runner stopped.
/// Use the latest submission's queue/run bounds only to limit cancellation
/// attempts, never as evidence of a known outcome.
pub(in crate::bash_background) fn unknown_remote_cancel_job(
    metadata: &PersistedTask,
) -> Option<Uuid> {
    if metadata.status != BgTaskStatus::FateUnknown
        || ReattachBudget::until_job_end(metadata).0.is_zero()
    {
        return None;
    }
    let remote = metadata.remote.as_ref()?;
    if remote
        .terminal
        .as_ref()
        .is_some_and(|terminal| terminal.execution_ended())
    {
        return None;
    }
    remote
        .job_id
        .or_else(|| remote.terminal.as_ref().map(|terminal| terminal.job_id))
}

async fn cancel_unknown_remote(
    metadata: &PersistedTask,
    job_id: Uuid,
) -> Result<(String, Option<SessionStopOutcome>), String> {
    let remote = metadata
        .remote
        .as_ref()
        .ok_or("remote metadata unavailable")?;
    let connection = remote
        .connection_file
        .as_ref()
        .ok_or("no runner connection was saved")?;
    let client = ExecRemoteClient::connect(
        connection,
        subc_protocol::BindIdentity::new(remote.harness.clone(), remote.session.clone()),
    )
    .await
    .map_err(|error| error.to_string())?;
    matching_cancel_ack(&client, job_id)
        .await
        .map_err(|error| error.to_string())?;
    // A cancel reply only acknowledges intent. Do not reuse a terminal record
    // from gap recovery: the attach after cancellation must observe a new result.
    let terminal = attach_cancel_terminal(
        &client,
        ResumePoint {
            job_id,
            last_seq: remote.last_seq,
            gap_recovery: None,
            last_output_seq: remote.last_output_seq(),
        },
        None,
    )
    .await
    .map_err(|error| error.to_string())?;
    let verdict = exec::grade(&terminal);
    let proof = terminal_proof::has_terminal_proof(&terminal).then(|| match verdict {
        Verdict::Cancelled | Verdict::CancelKilled => SessionStopOutcome::Stopped,
        _ => SessionStopOutcome::AlreadyFinished,
    });
    let note = match verdict {
        Verdict::Cancelled | Verdict::CancelKilled => "runner confirmed cancellation",
        Verdict::Exited { .. }
        | Verdict::Signalled { .. }
        | Verdict::DeadlineKilled
        | Verdict::RunLocally { .. } => "runner reports job already ended",
        _ if terminal.execution_ended() => "runner reports job already ended",
        _ => "remote cancellation requested; outcome is still unknown",
    };
    Ok((note.into(), proof))
}

pub(super) async fn matching_cancel_ack(
    client: &ExecRemoteClient,
    job_id: Uuid,
) -> Result<(), exec::Error> {
    let reply = client.cancel_job(job_id).await?;
    if reply.job_id != job_id {
        return Err(exec::Error::Protocol(format!(
            "exec.cancel acknowledged job {}, expected {job_id}",
            reply.job_id
        )));
    }
    Ok(())
}

async fn attach_cancel_terminal(
    client: &ExecRemoteClient,
    point: ResumePoint,
    observed: Option<&Cell<bool>>,
) -> Result<TerminalRecord, exec::Error> {
    let mut stream = client.attach(point).await?;
    read_cancel_terminal(&mut stream, observed).await
}

async fn read_cancel_terminal(
    stream: &mut exec::RemoteStream,
    observed: Option<&Cell<bool>>,
) -> Result<TerminalRecord, exec::Error> {
    let mut probe = CancelProbe {
        terminal: None,
        observed,
    };
    loop {
        let progress = stream.next(&mut probe).await;
        if let Some(terminal) = probe.terminal.take() {
            return Ok(terminal);
        }
        progress?;
    }
}

/// Read what `stream` has already received, without waiting for more, until it
/// shows that the command started.
///
/// Both streams of a job share one connection, whose reader delivers records in
/// the order they arrive. After a terminal was read from one stream, every
/// record that arrived before it can therefore be read here. A start that
/// arrives later is not waited for: the runner orders records only within one
/// stream. The attached stream covers that case, because the runner replays the
/// job's start there before the terminal.
async fn read_delivered_start(stream: &mut exec::RemoteStream, observed: &Cell<bool>) {
    let mut probe = CancelProbe {
        terminal: None,
        observed: Some(observed),
    };
    while !observed.get() {
        // Tokio makes a task that has read many records in a row yield, which
        // would look like an empty stream here.
        let next = tokio::task::unconstrained(stream.next(&mut probe));
        let progress = tokio::select! {
            biased;
            progress = next => progress,
            () = std::future::ready(()) => return,
        };
        if !matches!(
            progress,
            Ok(StreamProgress::Record | StreamProgress::AdmissionProgress)
        ) {
            return;
        }
    }
}

pub(super) fn request_cancel(remote: &mut RemoteTask, paths: &TaskPaths, owed: bool) {
    remote.cancel_requested = true;
    if owed && remote.terminal.is_none() {
        // Index the cancellation debt before saving it in the task record.
        write_owed_cancel_marker(paths);
        remote.cancel_pending = true;
    }
}

pub(super) fn record_owner_pause_receipt(remote: &mut RemoteTask, result: Result<(), String>) {
    // A failed cancel stays owed for replay, unless there is no addressable job.
    if result.is_ok() || remote.job_id.is_none() {
        remote.cancel_pending = false;
    }
    remote.owner_pause_cancel = Some(match result {
        Ok(()) => "sent".into(),
        Err(error) => format!("failed: {error}"),
    });
}

const REMOTE_PLACEMENT_CANCEL_WAIT: Duration = Duration::from_secs(2 * 60);
pub(super) const KILL_UNCONFIRMED_NOTE: &str = "killed; the runner did not confirm cancellation within 2 minutes, so the job may still run on the build server; don't rerun it unless you have checked";
pub(super) const PLACEMENT_CANCEL_UNCONFIRMED_NOTE: &str =
    "cancelled before start; runner did not confirm cancellation";
pub(super) const REMOTE_PLACEMENT_CANCEL_ACK_WAIT: Duration = Duration::from_secs(5);

pub(super) fn unstarted_job(remote: &RemoteTask) -> bool {
    remote.job_id.is_some()
        && !remote.accepted
        && remote.started.is_none()
        && !remote.host_connect_seen
        && !remote.output_received
        && remote.last_seq.is_none()
        && !remote.submission.as_ref().is_some_and(|s| s.reattached)
        && remote.terminal.is_none()
        && remote.gap_recovery.is_none()
}

pub(super) async fn cancel_job(
    client: &ExecRemoteClient,
    task: &BgTask,
    job_id: Uuid,
) -> Result<(), String> {
    let (placement, caller_cancel) = task.state.lock().map_or((false, false), |state| {
        state
            .metadata
            .remote
            .as_ref()
            .map_or((false, false), |remote| {
                (
                    remote.kill_deadline_ms.is_some() && unstarted_job(remote),
                    remote.caller_cancel.is_some(),
                )
            })
    });
    let cancel = client.cancel_job(job_id);
    // Leave time to attach for terminal proof even when the cancel RPC stalls.
    let result = if placement {
        tokio::time::timeout(REMOTE_PLACEMENT_CANCEL_ACK_WAIT, cancel).await
    } else {
        Ok(cancel.await)
    };
    if caller_cancel
        && !matches!(&result, Ok(Err(exec::Error::Transport(error))) if
            worker::call_not_sent(error) || error.never_forwarded() == Some(true))
    {
        // A missing receipt is not a failed send. Keep the job ID with the
        // metadata so the next progress or terminal write preserves it.
        if let Ok(mut state) = task.lock_state() {
            if let Some(remote) = state.metadata.remote.as_mut() {
                remote.caller_cancel = Some(CallerCancel::Sent(job_id));
            }
        }
    }
    result
        .map_err(|_| "runner confirmation timed out".to_string())?
        .map(|_| ())
        .map_err(|error| error.to_string())
}

pub(super) fn runner_wall_now_ms(_root: Option<&Path>) -> u64 {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(clock) = _root.and_then(seams::reattach_clock) {
        return clock.wall_time_ms(clock.now());
    }
    unix_millis()
}

pub(super) enum KillDeadline {
    Unstarted,
    Unconfirmed,
}

impl KillDeadline {
    pub(super) fn unconfirmed_note(self) -> &'static str {
        match self {
            Self::Unstarted => PLACEMENT_CANCEL_UNCONFIRMED_NOTE,
            Self::Unconfirmed => KILL_UNCONFIRMED_NOTE,
        }
    }
}

pub(super) async fn wait_kill_deadline(task: &BgTask) -> KillDeadline {
    let (deadline_ms, root) = loop {
        // Register before checking the saved intent so the first kill cannot
        // slip between reading it and beginning to wait.
        let notified = task.remote_cancel_notify.notified();
        let saved = task.state.lock().ok().and_then(|state| {
            let deadline = state.metadata.remote.as_ref()?.kill_deadline_ms?;
            Some((deadline, state.metadata.project_root.clone()))
        });
        if let Some(saved) = saved {
            break saved;
        }
        notified.await;
    };
    wait_runner_deadline(root.as_deref(), deadline_ms, REMOTE_PLACEMENT_CANCEL_WAIT).await;

    // Classify the job using the latest evidence: it may have been accepted
    // while cancellation was pending, or already reported a terminal result.
    let outcome = task.state.lock().ok().and_then(|state| {
        let remote = state.metadata.remote.as_ref()?;
        if state.metadata.is_terminal()
            || !remote.cancel_requested
            || terminal_proof::saved_proof(&state.metadata).is_some()
        {
            return None;
        }
        Some(if unstarted_job(remote) {
            KillDeadline::Unstarted
        } else {
            KillDeadline::Unconfirmed
        })
    });
    match outcome {
        Some(outcome) => outcome,
        None => std::future::pending().await,
    }
}

pub(super) async fn wait_runner_deadline(_root: Option<&Path>, deadline_ms: u64, cap: Duration) {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(clock) = _root.and_then(seams::reattach_clock) {
        let mut ticks = clock.ticks.subscribe();
        let _ = ticks
            .wait_for(|now| clock.wall_time_ms(*now) >= deadline_ms)
            .await;
        return;
    }
    let remaining = deadline_ms.saturating_sub(unix_millis());
    tokio::time::sleep(Duration::from_millis(remaining).min(cap)).await;
}

/// Collect runner terminal proof without writing task artifacts.
struct CancelProbe<'a> {
    terminal: Option<TerminalRecord>,
    observed: Option<&'a Cell<bool>>,
}

impl OutputSink for CancelProbe<'_> {
    fn accepted(&mut self, _: &Accepted) -> io::Result<()> {
        Ok(())
    }
    fn observed_execution(&mut self) {
        if let Some(observed) = self.observed {
            observed.set(true);
        }
    }
    fn output(&mut self, _: u64, _: OutputStream, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn truncated(&mut self, _: u64) -> io::Result<()> {
        Ok(())
    }
    fn unknown_output(&mut self, _: u64, _: &[u8]) -> io::Result<()> {
        Ok(())
    }
    fn gap_recovery(&mut self, recovery: &exec::GapRecovery) -> io::Result<()> {
        self.terminal = Some(recovery.terminal.clone());
        Ok(())
    }
    fn terminal(&mut self, record: &TerminalRecord, _: &Verdict) -> io::Result<()> {
        self.terminal = Some(record.clone());
        Ok(())
    }
}

// The tool reply wait holds an executor thread; the worker follows the job
// after that wait ends. Reserve time for the tool to build and send its reply.
const REMOTE_KILL_SETTLE_CAP: Duration = Duration::from_secs(5);
pub(super) const REMOTE_KILL_REPLY_MARGIN: Duration = Duration::from_secs(2);

fn remote_kill_settle_bound() -> Duration {
    crate::bounded_io::current().map_or(REMOTE_KILL_SETTLE_CAP, |budget| {
        budget
            .deadline
            .saturating_duration_since(Instant::now())
            .saturating_sub(REMOTE_KILL_REPLY_MARGIN)
            .min(REMOTE_KILL_SETTLE_CAP)
    })
}
