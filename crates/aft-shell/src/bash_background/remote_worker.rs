use super::*;
use subc_client_rs::CallError;

pub(super) fn call_not_sent(error: &CallError) -> bool {
    matches!(
        error,
        CallError::NotSent(_)
            | CallError::StaleRouteHandle(_)
            | CallError::CapabilityUnprovided { .. }
            | CallError::CapabilityAmbiguous { .. }
            | CallError::InvalidCapabilityIdentifier { .. }
    )
}

pub(super) fn proves_no_start(error: &exec::Error) -> bool {
    match error {
        exec::Error::Transport(error) => call_not_sent(error),
        exec::Error::Protocol(_) | exec::Error::MissingCapability { .. } => true,
        _ => false,
    }
}

pub(super) fn unconfirmed_sent_caller_cancel(
    metadata: &PersistedTask,
    job_id: Option<Uuid>,
) -> bool {
    let Some(remote) = metadata.remote.as_ref() else {
        return false;
    };
    matches!(
        remote.caller_cancel,
        Some(remote_types::CallerCancel::Sent(sent_job_id)) if Some(sent_job_id) == job_id
    ) && !terminal_proof::confirmed_caller_cancel(metadata)
}

/// Only an offline remote job is safe to repeat without checking outside effects.
/// Local fallback has its own warnings and never uses this advice.
///
/// The runner has no operation an agent can call to fetch a job AFT stopped
/// following, so the advice names the job and how to stop it or wait for its
/// run timeout before rerunning. Once AFT has sent a caller's cancel without
/// confirmation, the advice instead avoids repeating that same request.
pub(super) fn remote_unknown_outcome(
    job_id: Option<Uuid>,
    granted_network: bool,
    run_timeout_ms: Option<u64>,
    unconfirmed_cancel_sent: bool,
) -> String {
    let mut text = "remote outcome unknown".to_owned();
    if let Some(job_id) = job_id {
        text.push_str(&format!(" (job {job_id})"));
    }
    if granted_network {
        text.push_str("; the job may have had outside effects through outbound network access, so check before rerunning");
    } else {
        text.push_str(
            "; the remote job could not affect this machine or the network, so rerunning is safe",
        );
    }
    if let Some(job_id) = job_id {
        if unconfirmed_cancel_sent {
            text.push_str(&format!(
                "; AFT sent a cancellation request for job {job_id}, but Remote Builds did not confirm that the job stopped. Before you rerun in this workspace, check that the job ended or wait until its queue and run time limits pass. A rerun before then can be refused with queue_wait_exceeded."
            ));
        } else {
            let limit = run_timeout_ms.map_or_else(
                || "until it ends".to_owned(),
                |ms| format!("for up to its run timeout of {}", retry_duration(ms)),
            );
            text.push_str(&format!(
                "; job {job_id} may still be running on {RUNNER_ID} and holding this workspace {limit}, and AFT can no longer fetch its result: a rerun in this workspace waits behind it and can be refused with queue_wait_exceeded, so wait for it to end{hint}, then rerun",
                hint = aft_base::tool_gate::reply_hint("bash_kill", " or cancel it with bash_kill"),
            ));
        }
    }
    text
}

pub(super) async fn prepare_worktree_inputs(
    client: &ExecRemoteClient,
    request: &mut RunRequest,
    timings: &mut exec::LaunchTimings,
) -> Option<String> {
    timings.enter("worktree_include");
    if !client.supports_named_ignored_files().await {
        return None;
    }
    // Use the checkout the runner snapshots, not the repository or command cwd.
    // Save these paths so retrying with the same submission key sends the same inputs.
    let root = PathBuf::from(&request.workspace_key);
    let inputs = tokio::task::spawn_blocking(move || worktree_inputs::select(&root))
        .await
        .unwrap_or_else(|_| worktree_inputs::unavailable());
    request.ignored_files = inputs.paths;
    inputs.report
}

/// Report snapshot inputs and what the runner reported after the command.
pub(crate) fn remote_report(metadata: &PersistedTask) -> Option<String> {
    let remote = metadata.remote.as_ref()?;
    let mut reports: Vec<String> = remote
        .capture_notes
        .worktree_include_report
        .clone()
        .into_iter()
        .collect();
    if let Some(terminal) = remote.terminal.as_ref().filter(|terminal| {
        !matches!(terminal.outcome, Outcome::RefusedBeforeStart { .. })
            && terminal.ran != Some(Ran::None)
    }) {
        use super::super::return_files::{self, ReturnOutcome};
        let returned = remote.returned_files.as_deref().unwrap_or_default();
        // Both the runner and the return report name files relative to the
        // checkout. Do not list a copied-back file as left on the server.
        let mut copied_back: Vec<&str> = returned
            .iter()
            .filter(|entry| {
                matches!(entry.outcome, ReturnOutcome::Returned { .. }) || entry.beside.is_some()
            })
            .filter_map(|entry| entry.checkout_path.as_deref())
            .collect();
        let changes = terminal.workspace_changes.as_deref().unwrap_or_default();
        for file in &remote.capture_notes.new_files {
            // The names come from the command before it ran. Only the server's
            // list of changes says that the file was really written.
            if !changes.contains(&file.checkout_path) {
                continue;
            }
            // This line already says that the file stayed on the server.
            copied_back.push(&file.checkout_path);
            reports.push(format!(
                "{} was written on the build server only. Name it in return_paths if you need it here.",
                file.path.escape_default()
            ));
        }
        if !returned.is_empty() {
            reports.push(return_files::render_report_with_cap(
                returned,
                remote.return_max_bytes,
                disk_full(terminal),
            ));
        }
        reports.extend(render_terminal_report(terminal, &copied_back));
    }
    (!reports.is_empty()).then(|| reports.join("\n"))
}

/// Send a retry's resubmission. Tests can make it fail as a call that never
/// reached the runner (see `seams::refuse_resubmission`).
pub(super) async fn resubmit(
    registry: &BgTaskRegistry,
    client: &ExecRemoteClient,
    task: &Arc<BgTask>,
    request: &RunRequest,
    _root: &Path,
    timings: exec::LaunchTimings,
) -> Result<exec::RemoteStream, exec::Error> {
    #[cfg(any(test, feature = "test-support"))]
    if seams::refuse_resubmission(_root) {
        return Err(exec::Error::Protocol(
            "test: resubmission failed before it was sent".into(),
        ));
    }
    run_diagnosed(registry, client, task, request, timings).await
}

pub(super) async fn run_diagnosed(
    registry: &BgTaskRegistry,
    client: &ExecRemoteClient,
    task: &Arc<BgTask>,
    request: &RunRequest,
    timings: exec::LaunchTimings,
) -> Result<exec::RemoteStream, exec::Error> {
    let capture = task.state.lock().ok().and_then(|state| {
        state
            .metadata
            .remote
            .as_ref()
            .filter(|r| r.explicit_runon)
            .map(|_| {
                super::super::runon_capture::Submission::new(
                    task.clone(),
                    Path::new(&request.workspace_key),
                )
            })
    });
    let stream = client
        .run_with_diagnostics(
            request,
            Some(exec::RunDiagnostics {
                capture,
                task_id: &task.task_id,
                session: &task.session_id,
                timings,
            }),
        )
        .await?;
    registry.record_admission_deadline(task, request);
    Ok(stream)
}

pub(super) enum RemoteFinish {
    Runner(Verdict),
    NeverStarted(TerminalRecord),
    PlatformMismatch { job_id: Uuid, cancel_owed: bool },
    AdmissionExpired,
    AdmissionUnconfirmed,
    KillUnconfirmed(source_cancel::KillDeadline),
}

pub(super) struct RemoteTaskOutcome {
    pub(super) status: BgTaskStatus,
    pub(super) code: Option<i64>,
    pub(super) reason: Option<String>,
    pub(super) late_proof: bool,
    pub(super) settled_owner_pause: bool,
}

impl RemoteFinish {
    pub(super) fn outcome(
        self,
        error: Option<String>,
        metadata: &mut PersistedTask,
    ) -> Option<RemoteTaskOutcome> {
        // Pausing the task's scope can already have ended the task locally.
        // Save runner proof and settle the owed cancel without publishing
        // another completion or replacing the pause reason.
        let settled_owner_pause = matches!(&self, Self::NeverStarted(_))
            && metadata.status_reason.as_deref() == Some(super::super::OWNER_PAUSED_REASON);
        let late_proof = metadata.is_terminal()
            && (settled_owner_pause
                || (terminal_proof::awaiting_proof(metadata)
                    && terminal_proof::saved_proof(metadata).is_some()));
        if metadata.is_terminal() && !late_proof {
            return None;
        }
        let (mut status, code, reason) = match self {
            Self::Runner(verdict @ (Verdict::Cancelled | Verdict::CancelKilled)) => {
                let (status, code, reason) = terminal_outcome(verdict, None);
                (
                    status,
                    code,
                    reason.map(|reason| cancel_reason(reason, metadata)),
                )
            }
            Self::Runner(verdict) => terminal_outcome(verdict, error),
            Self::PlatformMismatch {
                job_id,
                cancel_owed,
            } => {
                let remote = metadata.remote.as_mut()?;
                if remote.job_id != Some(job_id) {
                    return None;
                }
                if cancel_owed {
                    // This debt lives only in the task record. If AFT crashes
                    // before saving it, or the project is never reopened, the
                    // build job stops at the runner's own time limit.
                    remote.cancel_requested = true;
                    remote.cancel_pending = true;
                }
                terminal_outcome(Verdict::OutcomeUnknown, error)
            }
            Self::NeverStarted(record) => {
                let cancelled = matches!(record.outcome, Outcome::Cancelled);
                if let Some(remote) = metadata.remote.as_mut() {
                    // Retain the no-start proof, not details about a run on an
                    // unverified platform (such as pipeline statuses).
                    remote.terminal = Some(
                        TerminalRecord::new(record.job_id, record.outcome, 0, 0, 0)
                            .with_ran(Ran::None),
                    );
                    remote.gap_recovery = None;
                }
                if cancelled {
                    terminal_outcome(Verdict::Cancelled, None)
                } else {
                    (BgTaskStatus::Failed, None, None)
                }
            }
            Self::AdmissionExpired => (BgTaskStatus::Failed, None, None),
            Self::AdmissionUnconfirmed => (
                BgTaskStatus::FateUnknown,
                None,
                Some(admission::ADMISSION_UNCONFIRMED_NOTE.into()),
            ),
            Self::KillUnconfirmed(deadline) => (
                BgTaskStatus::FateUnknown,
                None,
                Some(deadline.unconfirmed_note().into()),
            ),
        };
        if settled_owner_pause {
            if let Some(remote) = metadata.remote.as_mut() {
                source_cancel::record_owner_pause_receipt(remote, Ok(()));
            }
            status = BgTaskStatus::Killed;
        }
        Some(RemoteTaskOutcome {
            status,
            code,
            reason,
            late_proof,
            settled_owner_pause,
        })
    }
}

impl From<Verdict> for RemoteFinish {
    fn from(verdict: Verdict) -> Self {
        Self::Runner(verdict)
    }
}

/// Adds the runner's words on who ended the build, unless this AFT asked for it.
fn cancel_reason(reason: String, metadata: &PersistedTask) -> String {
    let detail = metadata
        .remote
        .as_ref()
        .filter(|remote| !remote.cancel_requested)
        .and_then(|remote| remote.terminal.as_ref())
        .filter(|terminal| {
            matches!(terminal.outcome, Outcome::Cancelled) || terminal.killed.is_some()
        })
        .and_then(TerminalRecord::refusal_detail)
        .and_then(|detail| detail.lines().next())
        .filter(|detail| !detail.trim().is_empty());
    match detail {
        Some(detail) => format!("{reason}: {}", detail.chars().take(200).collect::<String>()),
        None => reason,
    }
}

pub(super) fn terminal_outcome(
    verdict: Verdict,
    error: Option<String>,
) -> (BgTaskStatus, Option<i64>, Option<String>) {
    match verdict {
        Verdict::Exited { code } => (
            if code == 0 {
                BgTaskStatus::Completed
            } else {
                BgTaskStatus::Failed
            },
            Some(code),
            None,
        ),
        Verdict::Signalled { signal } => (
            BgTaskStatus::Failed,
            128_i32.checked_add(signal).map(i64::from),
            Some(format!("remote signal {signal}")),
        ),
        Verdict::DeadlineKilled => (
            BgTaskStatus::TimedOut,
            Some(124),
            Some("remote deadline kill".into()),
        ),
        Verdict::Cancelled | Verdict::CancelKilled => {
            (BgTaskStatus::Killed, None, Some("remote cancel".into()))
        }
        Verdict::HistoryExpired => (
            BgTaskStatus::FateUnknown,
            None,
            Some("remote history_expired; prior outcome unavailable; command not rerun".into()),
        ),
        Verdict::RunLocally { .. } => (BgTaskStatus::Failed, None, error),
        _ => (
            BgTaskStatus::FateUnknown,
            None,
            error.or_else(|| {
                Some("remote terminal proof reported outcome unknown; command not rerun".into())
            }),
        ),
    }
}

impl BgTaskRegistry {
    /// Everything between building a new job's request and sending it. An
    /// error means nothing was sent, so the command did not run. Returns the
    /// request to send, and the same request without its submission key.
    pub(super) async fn prepare_submission(
        &self,
        client: &ExecRemoteClient,
        sink: &mut TaskSink,
        mut request: RunRequest,
        timings: &mut exec::LaunchTimings,
    ) -> Result<(RunRequest, RunRequest), String> {
        let task = Arc::clone(&sink.task);
        if !request.return_paths.is_empty() {
            // Build outputs may not exist locally yet. Reserve the selected
            // runner's allowance independently of the current local files.
            request.return_max_bytes =
                Some(client.return_max_bytes().await.map_err(|e| e.to_string())?);
        }
        let explicit_runon = task.state.lock().is_ok_and(|state| {
            let remote = state.metadata.remote.as_ref();
            remote.is_some_and(|remote| remote.explicit_runon)
        });
        if explicit_runon {
            let report = prepare_worktree_inputs(client, &mut request, timings).await;
            let request_digest = super::save_retry_request(&task, &request)?;
            sink.commit(|r| {
                r.capture_notes.worktree_include_report = report;
                r.retry = Some(super::DrainingRetry {
                    request_digest,
                    attempts: 1,
                    first_refusal_at_ms: None,
                    next_retry_at_ms: None,
                    waited_ms: None,
                    resubmitted_at_ms: None,
                })
            })
            .map_err(|e| e.to_string())?;
        }
        let keyed = self
            .key_fresh_request(client, &task, request.clone(), timings)
            .await?;
        Ok((keyed, request))
    }

    /// End a job that never reached the runner: an explicit `runon` is
    /// refused, any other command runs here instead.
    pub(super) async fn end_undispatched(
        &self,
        task: &Arc<BgTask>,
        local: Option<LocalFallback>,
        remote: &super::RemoteTask,
        error: &str,
    ) -> Result<(), String> {
        if remote.explicit_runon {
            self.refuse_remote_before_dispatch(task, error)
        } else {
            self.fallback_off_executor(task, local, remote, error, None)
                .await
        }
    }

    /// End a task that is already registered but can get no worker. Its id is
    /// still the launch's result, so the reply carries the refusal instead of
    /// an error that leaves the task listed as running.
    pub(super) fn refuse_registered(
        &self,
        task: &Arc<BgTask>,
        error: &str,
    ) -> Result<String, String> {
        self.refuse_remote_before_dispatch(task, error)?;
        Ok(task.task_id.clone())
    }

    pub(super) fn cancel_before_dispatch(&self, task: &Arc<BgTask>) {
        if !self.finish_owner_pause_cancel(task, Ok(())) {
            self.remote_terminal_with_note(
                task,
                Verdict::Cancelled,
                None,
                Some("cancelled before remote dispatch to ck-motor; command never started"),
            );
        }
    }
}

/// Keep the subscription and its output cursor when the local wait finishes,
/// so the worker can still account for the runner's terminal result.
#[derive(Default)]
pub(super) struct ActiveRemote {
    pub(super) client: Option<ExecRemoteClient>,
    pub(super) stream: Option<exec::RemoteStream>,
    pub(super) sink: Option<TaskSink>,
    pub(super) platform_cancel: Option<tokio::task::JoinHandle<Option<Uuid>>>,
}

/// Build a large future in its own stack frame and keep its state on the heap.
/// Otherwise an unoptimised build holds several copies of the state in every
/// frame that awaits it, and the worker's nested futures together outgrow the
/// thread's stack.
#[inline(never)]
pub(super) fn on_heap<F: std::future::Future>(build: impl FnOnce() -> F) -> std::pin::Pin<Box<F>> {
    Box::pin(build())
}

enum WorkerEnd {
    Runner(Result<(), String>),
    KillDeadline(source_cancel::KillDeadline),
    AdmissionExpired(Uuid),
}

/// Stack of a remote worker's thread. One worker runs for each remote job, and
/// an overflow in any of them ends the whole process.
const STACK_BYTES: usize = 2 * 1024 * 1024;

/// Unit tests give the worker half the product's stack. Their unoptimised build
/// needs several times the stack of a release build, so frames that grow too
/// large abort the tests long before they could overflow in the product.
const THREAD_STACK_BYTES: usize = if cfg!(test) {
    STACK_BYTES / 2
} else {
    STACK_BYTES
};

pub(super) fn spawn(
    registry: BgTaskRegistry,
    task: Arc<BgTask>,
    initial: Option<(preflight::Request, LocalFallback)>,
    timings: Option<exec::LaunchTimings>,
) -> io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name(format!("aft-remote-{}", task.task_id))
        .stack_size(THREAD_STACK_BYTES)
        .spawn(move || run(registry, task, initial, timings))
}

/// Lets another worker take the task once this one stops. It runs on drop
/// because a worker that panics must free the task too: otherwise no worker
/// could follow or cancel its job until AFT restarts.
struct ReleaseWorker<'a> {
    registry: &'a BgTaskRegistry,
    task: &'a Arc<BgTask>,
}

impl Drop for ReleaseWorker<'_> {
    fn drop(&mut self) {
        release_worker_owed_cancel_claim(&self.task.task_id);
        if self.registry.inner.remote_detached.is_cancelled() {
            self.registry.release_detached_remote_worker(self.task);
        } else {
            self.task
                .remote_worker_running
                .store(false, Ordering::Release);
        }
    }
}

fn run(
    registry: BgTaskRegistry,
    task: Arc<BgTask>,
    initial: Option<(preflight::Request, LocalFallback)>,
    timings: Option<exec::LaunchTimings>,
) {
    // Counted in the live-connection gauge line: a worker can
    // outlive its task's reported end while it waits for the
    // runner to confirm a cancel, and it holds its connection.
    let _live_worker = aft_base::registration::count_live("remote_worker_thread");
    let fresh = initial.is_some();
    let release = ReleaseWorker {
        registry: &registry,
        task: &task,
    };
    let run = || {
        #[cfg(test)]
        seams::panic_remote_worker(&task.task_id);
        let runtime = exec::connections::runtime();
        let mut active = ActiveRemote::default();
        let replaying_cancel = task
            .state
            .lock()
            .is_ok_and(|state| terminal_proof::record_cancel_job(&state.metadata).is_some());
        let replayed_job = if fresh {
            None
        } else {
            task.state
                .lock()
                .ok()
                .and_then(|state| state.metadata.remote.as_ref()?.job_id)
        };
        let result = runtime.as_ref().map_err(|e| e.to_string()).and_then(|rt| {
            rt.block_on(on_heap(|| async {
                let follow_job = on_heap(|| async {
                    if replaying_cancel {
                        return Ok(());
                    }
                    if task.state.lock().is_ok_and(|state| terminal_proof::awaiting_proof(&state.metadata)) {
                        on_heap(|| terminal_proof::follow(&registry, &task, &mut active)).await;
                        return Ok(());
                    }
                    let result = tokio::select! {
                        biased;
                        result = on_heap(|| registry.run_remote_task(task.clone(), initial, timings, &mut active)) => WorkerEnd::Runner(result),
                        deadline = source_cancel::wait_kill_deadline(&task) => WorkerEnd::KillDeadline(deadline),
                        job_id = admission::wait_admission(&task, replayed_job) => WorkerEnd::AdmissionExpired(job_id),
                    };
                    match result {
                        WorkerEnd::Runner(result) => return result,
                        WorkerEnd::KillDeadline(deadline) => {
                            if let Some(sink) = active.sink.as_mut() {
                                let _ = sink.checkpoint_progress();
                            }
                            registry.remote_terminal_with_note(&task, RemoteFinish::KillUnconfirmed(deadline), None, None);
                            on_heap(|| terminal_proof::follow(&registry, &task, &mut active)).await;
                        }
                        WorkerEnd::AdmissionExpired(job_id) => {
                            on_heap(|| admission::expire(&registry, &task, &mut active, job_id)).await;
                        }
                    }
                    Ok(())
                });
                tokio::select! {
                    biased;
                    () = registry.inner.remote_detached.cancelled() => Ok(()),
                    result = follow_job => result,
                }
            }))
        });
        let cancel = active.platform_cancel.take();
        drop(active);
        if registry.inner.detached.load(Ordering::Acquire) {
            // The durable record still owns the outcome. Wait until detach has
            // finished clearing shared task state before handing off the worker.
            if let Ok(rt) = &runtime {
                rt.block_on(registry.inner.remote_detached.cancelled());
            }
            task.remote_launch_ready.store(true, Ordering::Release);
            return;
        }
        match result {
            // Without a runtime this worker never reached the runner.
            Err(error)
                if fresh
                    && runtime.is_err()
                    && crate::process_spawn::names_no_file_handles(&error) =>
            {
                let _ = registry.refuse_registered(&task, &error);
            }
            Err(error) => finish_runner_error(&registry, &task, error),
            Ok(()) => {}
        }
        // Publish the terminal result before waiting for a cancel that the
        // original stream beat. Keep its runtime alive until the RPC finishes.
        task.remote_launch_ready.store(true, Ordering::Release);
        if let (Ok(rt), Some(cancel)) = (&runtime, cancel) {
            #[cfg(test)]
            if let Some(root) = task
                .state
                .lock()
                .ok()
                .and_then(|state| state.metadata.project_root.clone())
            {
                rt.block_on(seams::draining_gate(
                    &root,
                    seams::DrainingGate::PlatformCancelBeforeDrain,
                ));
                if seams::stop_draining_worker(&root) {
                    // Stands for a process that ends, so nothing goes on here.
                    cancel.abort();
                    return;
                }
            }
            if let Some(job_id) = rt.block_on(cancel).ok().flatten() {
                terminal_proof::settle_record_cancel(&registry, &task, job_id);
            }
        }
        if let Ok(rt) = &runtime {
            rt.block_on(terminal_proof::retry_record_cancel(
                &registry,
                &task,
                replaying_cancel,
            ));
            #[cfg(test)]
            {
                let root = task
                    .lock_state()
                    .ok()
                    .and_then(|state| state.metadata.project_root.clone());
                if let Some(root) = root {
                    rt.block_on(seams::draining_gate(
                        &root,
                        seams::DrainingGate::BeforeWorkerExit,
                    ));
                }
            }
        }
    };
    #[cfg(any(test, feature = "test-support"))]
    seams::capture_remote_launch_logs(&task, run);
    #[cfg(not(any(test, feature = "test-support")))]
    run();
    drop(release);
    #[cfg(any(test, feature = "test-support"))]
    seams::note_remote_worker_exit(&task.task_id);
    #[cfg(test)]
    if let Some(clock) = task
        .state
        .lock()
        .ok()
        .and_then(|state| seams::reattach_clock(state.metadata.project_root.as_deref()?))
    {
        clock.worker_exits.send_modify(|exits| *exits += 1);
    }
}

fn finish_runner_error(registry: &BgTaskRegistry, task: &Arc<BgTask>, mut error: String) {
    if task.state.lock().is_ok_and(|state| {
        state
            .metadata
            .remote
            .as_ref()
            .is_some_and(|remote| remote.cancel_requested && remote.job_id.is_none())
    }) {
        error = format!("{PRE_ACCEPTANCE_CANCEL_UNCONFIRMED}: {error}");
    }
    if registry.finish_owner_pause_cancel(task, Err(error.clone())) {
        return;
    }
    let point = task
        .state
        .lock()
        .ok()
        .and_then(|state| {
            let remote = state.metadata.remote.as_ref()?;
            platform_acknowledged(remote)
                .then(|| remote.point())
                .flatten()
        })
        .filter(|point| point.gap_recovery.is_some());
    let verdict = point
        .map(|point| {
            // Exhausted attach/connect recovery cannot invalidate a
            // terminal already received. Preserve buffered output
            // and mark only its missing sequences as lost.
            let known = exec::grade(&point.gap_recovery.as_ref().unwrap().terminal);
            let mut consumer = exec::StreamConsumer::resume(point.clone());
            match TaskSink::new(registry, task.clone()) {
                Ok(mut sink) => consumer.finish_lost_output(&mut sink).unwrap_or(known),
                Err(_) => known,
            }
        })
        .unwrap_or(Verdict::OutcomeUnknown);
    if !registry.finish_caller_cancel(task) {
        registry.remote_terminal(task, verdict, Some(error));
    }
}

#[cfg(test)]
mod tests {
    use super::super::fixture::*;
    use super::super::seams::{panicking_remote_workers, wait_for};
    use super::*;
    use crate::bash_background::persistence::read_task;
    use crate::exec_remote::wire_fixture::{outage_daemon_with_replay, OutageReplay};

    #[tokio::test]
    async fn a_worker_that_panics_frees_its_task_for_the_next_worker() {
        let daemon = outage_daemon_with_replay(OutageReplay::NotFoundOnce).await;
        let dir = tempfile::tempdir().unwrap();
        let (registry, task_id, paths) =
            persist_accepted_with_snapshot(dir.path(), daemon.connection.clone(), "printf unused");
        let task = registry.task(&task_id).unwrap();
        panicking_remote_workers()
            .lock()
            .unwrap()
            .insert(task_id.clone());

        registry.resume_remote_task(&task_id).unwrap();
        wait_for("the panicked worker must free its task", || {
            (!task.remote_worker_running.load(Ordering::Acquire)).then_some(())
        })
        .await;
        assert!(panicking_remote_workers().lock().unwrap().is_empty());
        assert!(!owed_cancels().lock().unwrap().claims.contains_key(&task_id));
        assert!(!task.is_terminal());

        registry.resume_remote_task(&task_id).unwrap();
        terminal(&registry, &task_id).await;
        assert!(!daemon.methods("exec.attach").is_empty());
        assert!(read_task(&paths.json).unwrap().is_terminal());
    }
}
