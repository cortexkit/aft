//! Sends a lost submission again under its saved key until the runner answers
//! or the interruption's attempts and window run out.

use super::*;

impl KeyedSubmission {
    pub(super) fn recovered(&mut self) {
        self.recovery_started_at_ms = None;
        self.attempts = 0;
    }

    pub(super) fn expires_at(&self, metadata: &PersistedTask) -> u64 {
        let retention_end = self.created_at_ms.saturating_add(SUBMISSION_RETENTION_MS);
        if metadata.remote.as_ref().is_some_and(|r| !r.accepted) {
            // Placement can wait longer than our queue estimate. Once that
            // route closes, allow recovery time independent of the run timeout.
            return retention_end.min(
                self.recovery_started_at_ms
                    .unwrap_or_else(unix_millis)
                    .saturating_add(duration_ms(PRE_ACCEPTANCE_RECOVERY_WINDOW)),
            );
        }
        let run_timeout = metadata
            .timeout_ms
            .map(Duration::from_millis)
            .unwrap_or(DEFAULT_BG_TIMEOUT);
        let submitted_at = metadata
            .remote
            .as_ref()
            .and_then(|r| r.retry.as_ref())
            .and_then(|r| r.resubmitted_at_ms)
            .unwrap_or(metadata.started_at);
        // Admission can wait before execution starts; that wait does not
        // consume the runner's execution timeout.
        let job_end_ms = submitted_at
            .saturating_add(duration_ms(admission::task_recovery_queue_wait_allowance(
                metadata,
                run_timeout,
            )))
            .saturating_add(duration_ms(run_timeout));
        retention_end.min(job_end_ms)
    }
}

const SUBMISSION_RETENTION_MS: u64 = 24 * 60 * 60 * 1000;
pub(super) const SUBMISSION_RECOVERY_ATTEMPTS: u8 = 3;

/// A provider restart takes seconds, not the subsecond three-attempt budget
/// used for recovering an unknown terminal. Keep pre-acceptance recovery open
/// for at most 30 seconds, with eight exponential pauses (100ms to 12.8s).
const PRE_ACCEPTANCE_RECOVERY_WINDOW: Duration = Duration::from_secs(30);
pub(super) const PRE_ACCEPTANCE_RECOVERY_ATTEMPTS: u8 = 8;

/// How long a resubmission's stream must stay open after its first record
/// before the interruption counts as over.
///
/// The runner opens the stream before it has placed the job, so an open stream
/// proves nothing: an error can still follow. If opening ended the
/// interruption, each such error would start again at the shortest pause and
/// AFT would resubmit about ten times a second. This is more than twice the
/// longest pause (12.8 seconds), so a stream that keeps failing uses up its
/// attempts first. It equals the recovery window, so an outage that comes later
/// in a wait of many minutes finds that window over and starts a full new one.
const RECOVERED_STREAM_SETTLE: Duration = PRE_ACCEPTANCE_RECOVERY_WINDOW;

/// Wait out the pause before a resubmission or reconnect. A test that controls
/// the paused clock sees each pause and ends it by advancing that clock.
pub(super) async fn recovery_pause(_root: &Path, delay: Duration) {
    #[cfg(test)]
    if let Some(clock) = seams::reattach_clock(_root) {
        if let Some(pauses) = clock.pauses.get() {
            let due = clock.now().saturating_add(delay);
            let mut ticks = clock.ticks.subscribe();
            pauses.send_replace(delay);
            let _ = ticks.wait_for(|now| *now >= due).await;
            return;
        }
    }
    tokio::time::sleep(delay).await;
}

pub(super) fn new_submission_key(task_id: &str) -> Result<String, String> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
    Ok(format!("aft:{task_id}:{}", Uuid::from_bytes(nonce)))
}

impl TaskSink {
    pub(super) fn begin_submission_recovery(&mut self) -> io::Result<()> {
        // A stream opened before this interruption says nothing about the next.
        self.stream_reported_at_ms = None;
        let now = admission_now_ms(Some(&self.task.project_root));
        self.commit(|r| {
            if let Some(submission) = &mut r.submission {
                // Save the first interruption so an AFT restart cannot grant
                // another recovery window to the same uncertain dispatch.
                submission.recovery_started_at_ms.get_or_insert(now);
            }
        })
    }

    /// Remember when the current stream sent its first record. Only the first
    /// one counts, so steady progress records cannot postpone the settling.
    pub(super) fn note_stream_report(&mut self) {
        let now = admission_now_ms(Some(&self.task.project_root));
        self.stream_reported_at_ms.get_or_insert(now);
    }

    /// End the interruption once its stream has stayed open long enough. A
    /// later outage then gets a full new window, even if placement is still
    /// pending. After acceptance the attempts stay counted, because an accepted
    /// job that keeps ending with an unknown result must not be asked about
    /// forever.
    pub(super) fn settle_recovered_stream(&mut self) {
        let now = admission_now_ms(Some(&self.task.project_root));
        if self.stream_reported_at_ms.is_none_or(|reported| {
            now.saturating_sub(reported) < duration_ms(RECOVERED_STREAM_SETTLE)
        }) {
            return;
        }
        let interrupted = self.task.state.lock().is_ok_and(|state| {
            state.metadata.remote.as_ref().is_some_and(|remote| {
                !remote.accepted
                    && remote
                        .submission
                        .as_ref()
                        .is_some_and(|s| s.recovery_started_at_ms.is_some())
            })
        });
        if interrupted {
            if let Err(error) = self.commit(|remote| {
                if let Some(submission) = &mut remote.submission {
                    submission.recovered();
                }
            }) {
                // Keep following the job. The next pass saves it again.
                crate::slog_warn!(
                    "runon: could not save the recovered submission task_id={}: {error}",
                    self.task.task_id,
                );
                return;
            }
        }
        self.stream_reported_at_ms = None;
    }

    pub(super) fn settle_never_accepted(&mut self) -> io::Result<()> {
        let mut proven_never_accepted = false;
        self.commit(|r| {
            // Dispatch clears terminal and submission.refusal for the next key.
            // Only a refusal still belonging to the current key permits fallback.
            let current_refusal = r
                .submission
                .as_ref()
                .and_then(|s| s.refusal.as_ref())
                .or(r.terminal.as_ref());
            let current_proof = current_refusal.is_some_and(|record| {
                matches!(
                    exec::grade(record),
                    Verdict::RunLocally {
                        reason: RefusalReason::SubmissionNeverAccepted,
                        ..
                    }
                )
            });
            if !current_proof {
                return;
            }
            proven_never_accepted = true;
            if let Some(submission) = r.submission.as_mut() {
                submission.resuming = false;
                if let Some(refusal) = submission.refusal.take() {
                    r.job_id = Some(refusal.job_id);
                    r.terminal = Some(refusal);
                }
            }
            r.cancel_pending = false;
        })?;
        if !proven_never_accepted {
            return Err(io::Error::other(
                "current keyed submission outcome unknown; local fallback withheld",
            ));
        }
        Ok(())
    }
}

impl BgTaskRegistry {
    /// Recover only a durable key within its retention and recovery window.
    /// Both the attempt count and first interruption survive AFT restarts.
    pub(super) async fn recover_submission(
        &self,
        client: &mut ExecRemoteClient,
        sink: &mut TaskSink,
        root: &Path,
        mut fresh: bool,
    ) -> Result<Option<exec::RemoteStream>, String> {
        sink.begin_submission_recovery()
            .map_err(|e| e.to_string())?;
        sink.checkpoint_progress().map_err(|e| e.to_string())?;
        loop {
            let mut timings = exec::LaunchTimings::new(Instant::now(), "submission_recovery");
            let metadata = sink
                .task
                .state
                .lock()
                .map_err(|_| "task lock poisoned")?
                .metadata
                .clone();
            let remote = metadata.remote.as_ref().unwrap();
            let Some(mut submission) = remote.submission.clone() else {
                return Ok(None);
            };
            let now = admission_now_ms(Some(root));
            let expires = submission.expires_at(&metadata);
            let attempt_limit = if remote.accepted {
                SUBMISSION_RECOVERY_ATTEMPTS
            } else {
                PRE_ACCEPTANCE_RECOVERY_ATTEMPTS
            };
            if remote.cancel_requested
                || now >= expires
                || now < submission.created_at_ms
                || submission
                    .recovery_started_at_ms
                    .is_some_and(|started| now < started)
                || submission.attempts >= attempt_limit
            {
                return Ok(None);
            }
            let delay = Duration::from_millis(100 << submission.attempts);
            if delay.as_millis() as u64 >= expires - now {
                return Ok(None);
            }
            recovery_pause(root, delay).await;
            if fresh {
                if submission.fresh_key_used {
                    return Ok(None);
                }
                submission.key = new_submission_key(&sink.task.task_id)?;
                submission.created_at_ms = admission_now_ms(Some(root));
                submission.fresh_key_used = true;
            }
            let mut request = restore_retry_request(&sink.task, &submission.request_digest)?
                .with_submission_key(&submission.key);
            if !fresh {
                if let Some(seq) = remote.last_seq {
                    request = request.with_resume_from_seq(seq);
                }
            }
            submission.attempts += 1;
            submission.resuming = !fresh;
            submission.refusal = None;
            // Save the attempt and key before dispatch. A crash can then repeat
            // only the same request, never invent an untracked second job.
            let mut cancelled = false;
            sink.commit(|r| {
                cancelled = r.cancel_requested;
                if cancelled {
                    return;
                }
                r.submission = Some(submission);
                r.terminal = None;
                if fresh {
                    r.job_id = None;
                    r.admission_deadline_ms = None;
                    // A new job copies the files again.
                    r.capture_notes.inputs_captured_at_ms = None;
                    r.last_seq = None;
                    r.accepted = false;
                    r.started = None;
                    r.execution_observed_at_ms = None;
                    r.host_connect_seen = false;
                }
            })
            .map_err(|e| e.to_string())?;
            if cancelled {
                return Ok(None);
            }
            fresh = false;
            let remaining = expires.saturating_sub(admission_now_ms(Some(root)));
            if remaining == 0 {
                return Ok(None);
            }
            let submit = async {
                // The SDK may have reconnected the transport while its old
                // provider route remains closed. Reopen it before looking up
                // capabilities; an absent provider during restart is retryable.
                let identity = subc_protocol::BindIdentity::new(
                    remote.harness.clone(),
                    remote.session.clone(),
                );
                if let Err(error) = client.reopen_route().await {
                    let path = remote.connection_file.as_ref().ok_or(error)?;
                    *client = ExecRemoteClient::connect(path, identity).await?;
                }
                timings.enter("supports_submission_key");
                if !client.supports_submission_key().await? {
                    return Err(exec::Error::Protocol(
                        "executor does not advertise submission keys".into(),
                    ));
                }
                let result = run_diagnosed(self, client, &sink.task, &request, timings).await;
                #[cfg(any(test, feature = "test-support"))]
                let result = if result.is_ok() && seams::lose_submission_replies(root) {
                    // A round trip confirms dispatch reached the fake executor
                    // before losing the caller's dispatch result.
                    let _ = client.status().await;
                    Err(exec::Error::RecoveryRequired {
                        resume: None,
                        reason: "submission dispatch reply lost".into(),
                    })
                } else {
                    result
                };
                result
            };
            match tokio::time::timeout(Duration::from_millis(remaining), submit).await {
                // An open stream alone doesn't end the interruption: see
                // `RECOVERED_STREAM_SETTLE`.
                Ok(Ok(stream)) => return Ok(Some(stream)),
                Ok(Err(exec::Error::CancelledBeforeCapture)) => return Ok(None),
                result => crate::slog_warn!(
                    "runon: keyed recovery failed task_id={} attempt={} reason={}",
                    sink.task.task_id,
                    remote.submission.as_ref().unwrap().attempts + 1,
                    match result {
                        Ok(Err(error)) => error.to_string(),
                        Err(_) => "remote connection timed out".into(),
                        Ok(Ok(_)) => unreachable!(),
                    },
                ),
            }
        }
    }
}
