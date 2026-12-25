use super::*;

pub(super) enum Attached {
    Stream(exec::RemoteStream),
    Stopped,
}

// An owner pause can mark the local task Killed before sending exec.cancel.
// Keep that cancel, but do not follow the job again after it is sent.
fn owes_owner_pause_cancel(metadata: &PersistedTask) -> bool {
    metadata.status_reason.as_deref() == Some(super::super::OWNER_PAUSED_REASON)
        && metadata.remote.as_ref().is_some_and(|r| r.cancel_pending)
}

impl BgTaskRegistry {
    pub(super) fn remote_worker_should_stop(&self, task: &Arc<BgTask>) -> Result<bool, String> {
        if self.inner.detached.load(Ordering::Acquire) {
            return Ok(true);
        }
        let terminal = {
            let state = task.state.lock().map_err(|_| "task lock poisoned")?;
            state.metadata.is_terminal() && !owes_owner_pause_cancel(&state.metadata)
        };
        if terminal {
            // A task whose remote execution was refused can already be
            // terminal when its owner's pause starts a recovery worker. With
            // no runner cancel owed, stopping before resubmission is the
            // outcome the owner is waiting for.
            self.settle_owner_pause_without_resubmit(task);
        }
        Ok(terminal)
    }

    pub(super) async fn attach_remote(
        &self,
        client: &mut ExecRemoteClient,
        point: ResumePoint,
        remote: &RemoteTask,
        task: &Arc<BgTask>,
        recovery: &mut ReattachBudget,
    ) -> Result<Attached, String> {
        point.attach_request().map_err(|e| e.to_string())?;
        recovery.follow_record(task)?;
        loop {
            if self.remote_worker_should_stop(task)? {
                return Ok(Attached::Stopped);
            }
            let cancel = {
                let state = task.state.lock().map_err(|_| "task lock poisoned")?;
                let Some(remote) = state.metadata.remote.as_ref() else {
                    return Err("remote record absent".into());
                };
                if remote.owner_pause_cancel.is_some() && !remote.cancel_pending {
                    return Ok(Attached::Stopped);
                }
                remote.cancel_requested && recovery.cancel_acknowledged != Some(point.job_id)
            };
            let mut cancel_acknowledged = false;
            let mut attach_sent = false;
            let send = on_heap(|| async {
                if cancel {
                    let result = source_cancel::cancel_job(client, task, point.job_id).await;
                    cancel_acknowledged = result.is_ok();
                    if self.finish_owner_pause_cancel(task, result) {
                        return Ok(Attached::Stopped);
                    }
                }
                if self.inner.detached.load(Ordering::Acquire) || task.is_terminal() {
                    return Ok(Attached::Stopped);
                }
                attach_sent = true;
                client
                    .attach_once(point.clone())
                    .await
                    .map(Attached::Stream)
            });
            let attempt = recovery.wait(point.job_id, send).await;
            if cancel_acknowledged {
                recovery.cancel_acknowledged = Some(point.job_id);
            }
            if attach_sent {
                recovery.attach_attempts = recovery.attach_attempts.saturating_add(1);
            }
            match attempt? {
                Ok(attached) => return Ok(attached),
                Err(error) => recovery.log_attach_failure(&task.task_id, point.job_id, &error),
            }
            // The route may have closed with the runner (a ck-motor restart).
            // Back off, then reconnect and attach again; never resubmit.
            recovery.pause(point.job_id).await?;
            if self.remote_worker_should_stop(task)? {
                return Ok(Attached::Stopped);
            }
            if let Some(path) = &remote.connection_file {
                let identity = subc_protocol::BindIdentity::new(
                    remote.harness.clone(),
                    remote.session.clone(),
                );
                let reopen = on_heap(|| async {
                    // The SDK reconnects its transport, but the old provider
                    // route stays closed. Reuse that connection when possible;
                    // reread the connection file if the daemon itself changed.
                    if client.reopen_route().await.is_err() {
                        *client = ExecRemoteClient::connect_shared(path, identity).await?;
                    }
                    Ok::<_, exec::Error>(())
                });
                let _ = recovery.wait(point.job_id, reopen).await?;
            }
        }
    }
}

impl ReattachBudget {
    /// Whether [`BgTaskRegistry::attach_remote`] opened this stream after the
    /// runner acknowledged the job's cancel. Such a stream brings the job's end,
    /// and attaching once more would only abandon it.
    pub(super) fn stream_follows_cancel(
        &self,
        stream: &exec::RemoteStream,
        point: Option<&ResumePoint>,
    ) -> bool {
        stream.is_attach()
            && point.is_some_and(|point| self.cancel_acknowledged == Some(point.job_id))
    }
}
