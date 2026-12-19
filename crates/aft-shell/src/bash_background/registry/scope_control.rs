//! Live scope authorization, owner pause, and restoration of held remote workers.

use super::*;

#[cfg(unix)]
fn remote_worker_needed(task: &BgTask) -> bool {
    task.lock_state().is_ok_and(|state| {
        // A refusal can replace the remote run with a local fallback. Its
        // still-running task then has no remote job to follow.
        state.metadata.remote.is_some()
            && (!state.metadata.is_terminal() || remote::needs_terminal_recovery(&state.metadata))
    })
}

impl BgTaskRegistry {
    #[cfg(unix)]
    pub fn secret_authorization_scope_stamps(&self) -> Vec<subc_protocol::scope::ScopeStamp> {
        self.inner
            .secret_proxies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .map(|runtime| {
                runtime
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .authorization
                    .stamp()
                    .clone()
            })
            .collect()
    }

    /// Serialize the final approval/dispatch check with confirmed scope ends.
    /// Callers hold the owning database lock first; the closure must not take
    /// task-state locks. Scope-end insertion itself never takes the database lock.
    pub fn with_live_scope<T>(
        &self,
        scope: &subc_protocol::scope::ScopeStamp,
        run: impl FnOnce() -> T,
    ) -> Option<T> {
        let revoked = self
            .inner
            .revoked_scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if revoked.contains(&(
            serde_json::to_string(&scope.owner).expect("principal is JSON"),
            scope.scope_ref.clone(),
            scope.scope_epoch,
        )) {
            None
        } else {
            Some(run())
        }
    }

    // Only the test-support bridge probes the fence; no test in this crate
    // calls it directly, so plain test builds leave it unused.
    #[cfg(feature = "test-support")]
    pub(crate) fn scope_fence_unlocked_for_test(&self) -> bool {
        self.inner.revoked_scopes.try_lock().is_ok()
    }

    pub fn kill_scope(&self, scope: &subc_protocol::scope::ScopeStamp) {
        // Remember the end before taking the task snapshot. A dispatch already
        // queued on another thread may register its process after this pass.
        self.fence_scope_end(scope);
        #[cfg(unix)]
        {
            let mut proxies = self
                .inner
                .secret_proxies
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut stopped = Vec::new();
            proxies.retain(|_, runtime| {
                let proxy = runtime.lock().unwrap_or_else(|p| p.into_inner());
                if [proxy.lifetime.stamp(), proxy.authorization.stamp()]
                    .iter()
                    .any(|stamp| {
                        stamp.owner == scope.owner
                            && stamp.scope_ref == scope.scope_ref
                            && stamp.scope_epoch == scope.scope_epoch
                    })
                {
                    stopped.push(runtime.clone());
                    false
                } else {
                    true
                }
            });
            drop(proxies);
            let removed_proxy = !stopped.is_empty();
            for runtime in stopped {
                runtime.lock().unwrap_or_else(|p| p.into_inner()).stop();
            }
            if removed_proxy {
                aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
            }
        }
        if let Err(error) = self.stop_scope_tasks(scope, false, None, None) {
            log::warn!("scope revocation kill failed: {error}");
        }
        // Finished commands of the ended scope keep no scratch for later reads.
        self.release_scope_scratch(scope);
    }

    /// An authorization rebind invalidates secret use, not the command's own
    /// lifetime. This secret-authorization revocation marker never kills
    /// ordinary shell tasks.
    #[cfg(unix)]
    pub fn revoke_secret_authorization(&self, scope: &subc_protocol::scope::ScopeStamp) {
        self.inner
            .revoked_secret_authorizations
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert((
                serde_json::to_string(&scope.owner).expect("principal is JSON"),
                scope.scope_ref.clone(),
                scope.scope_epoch,
            ));
        let mut proxies = self
            .inner
            .secret_proxies
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let mut stopped = Vec::new();
        proxies.retain(|_, runtime| {
            let proxy = runtime.lock().unwrap_or_else(|p| p.into_inner());
            let auth = proxy.authorization.stamp();
            if auth.owner == scope.owner
                && auth.scope_ref == scope.scope_ref
                && auth.scope_epoch == scope.scope_epoch
            {
                stopped.push(runtime.clone());
                false
            } else {
                true
            }
        });
        drop(proxies);
        for runtime in stopped {
            runtime.lock().unwrap_or_else(|p| p.into_inner()).stop();
        }
        aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
    }

    #[cfg(unix)]
    pub(crate) fn arm_secret_proxy(
        &self,
        plan: &SpawnPlan,
        task_id: &str,
        pid: u32,
    ) -> Result<(), String> {
        let Some(runtime) = plan.prepared_task().and_then(|task| task.secret_runtime()) else {
            return Ok(());
        };
        let mut proxies = self
            .inner
            .secret_proxies
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        {
            let mut proxy = runtime.lock().unwrap_or_else(|p| p.into_inner());
            if self.inner.shutdown.load(Ordering::SeqCst)
                || self.scope_revoked(proxy.lifetime.stamp())
                || self.scope_revoked(proxy.authorization.stamp())
                || self
                    .inner
                    .revoked_secret_authorizations
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .contains(&(
                        serde_json::to_string(&proxy.authorization.stamp().owner)
                            .expect("principal is JSON"),
                        proxy.authorization.stamp().scope_ref.clone(),
                        proxy.authorization.stamp().scope_epoch,
                    ))
            {
                #[cfg(test)]
                eprintln!("secret proxy authorization revoked before arming");
                proxy.stop();
                return Err(super::super::secrets::PROXY_UNAVAILABLE.to_owned());
            }
            proxy.arm(pid)?;
        }
        proxies.insert(task_id.to_owned(), runtime);
        aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
        Ok(())
    }

    #[cfg(unix)]
    pub(crate) fn stop_secret_proxy(&self, task_id: &str) {
        let runtime = self
            .inner
            .secret_proxies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(task_id);
        if let Some(runtime) = runtime {
            runtime.lock().unwrap_or_else(|p| p.into_inner()).stop();
            aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
        }
    }

    #[cfg(all(any(test, feature = "test-support"), unix))]
    pub(crate) fn secret_proxy_address_for_test(
        &self,
        task_id: &str,
    ) -> Option<std::net::SocketAddr> {
        self.inner
            .secret_proxies
            .lock()
            .unwrap()
            .get(task_id)
            .map(|runtime| runtime.lock().unwrap().address())
    }

    /// Cancel this scope's current tasks without ending its authority to spawn.
    ///
    /// `bash.kill_scope` calls this once for local tasks and once for remote
    /// ones, after [`Self::begin_scope_pause`] chose `members`, the tasks the
    /// pause covers. A member already finished by the pause itself (its
    /// worker settled the recorded intent first) is reported as stopped.
    pub fn pause_scope(
        &self,
        scope: &subc_protocol::scope::ScopeStamp,
        remote: bool,
        members: &HashSet<String>,
    ) -> Result<ScopeKillReport, String> {
        self.stop_scope_tasks(scope, true, Some(remote), Some(members))
    }

    /// Choose the tasks an owner's pause of `scope` covers, its unfinished
    /// tasks, and record the pause on each remote one before any task is
    /// stopped. `bash.kill_scope` then stops local and remote tasks in two
    /// passes, each deciding by where a task runs. Without the recorded
    /// intent a remote task the runner refuses between the passes could fall
    /// back to a local command that neither pass stops; with it, the fallback
    /// does not start and the task ends as paused.
    pub fn begin_scope_pause(
        &self,
        scope: &subc_protocol::scope::ScopeStamp,
    ) -> Result<HashSet<String>, String> {
        let mut members = HashSet::new();
        for task in self.task_arcs() {
            let in_scope = task
                .lock_state()
                .ok()
                .and_then(|state| state.metadata.lifecycle_scope().cloned())
                .is_some_and(|stamp| {
                    stamp.owner == scope.owner
                        && stamp.scope_ref == scope.scope_ref
                        && stamp.scope_epoch == scope.scope_epoch
                });
            if !in_scope || task.is_terminal() {
                continue;
            }
            #[cfg(unix)]
            self.record_owner_pause_intent(&task)?;
            members.insert(task.task_id.clone());
        }
        Ok(members)
    }

    /// The members of an owner's pause (see [`Self::begin_scope_pause`])
    /// that are still running, which the pause must not report as done.
    pub fn unstopped_pause_members(&self, members: &HashSet<String>) -> Vec<String> {
        let mut running = members
            .iter()
            .filter(|task_id| self.task(task_id).is_some_and(|task| !task.is_terminal()))
            .cloned()
            .collect::<Vec<_>>();
        running.sort();
        running
    }

    /// Keep a restored remote task without a worker while this registry
    /// holds them (see `recover_saved_scope_tasks`). Returns false when the
    /// worker should start now.
    #[cfg(unix)]
    pub(super) fn hold_remote_worker(&self, task_id: &str) -> bool {
        match self
            .inner
            .held_remote_workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_mut()
        {
            Some(held) => {
                held.push(task_id.to_string());
                true
            }
            None => false,
        }
    }

    /// Start the remote workers that recovery held back, once the owner's
    /// pause has been recorded. Each such worker then finds the pause and
    /// settles it (cancelling a runner job, or withholding a resubmission or
    /// local fallback) without running anything.
    ///
    /// A held task with no recorded cancellation (its pause failed part way)
    /// gets no worker here; starting one would run a command of a scope its
    /// owner is stopping. If a project's replay already registered the same
    /// task (see [`SavedRemoteTaskClaim`]), that project registry runs its
    /// worker, as its replay would have. Otherwise the task's saved record
    /// stays unfinished, so a later replay of its project resumes it.
    pub fn start_held_remote_workers(&self) {
        let held = self
            .inner
            .held_remote_workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .unwrap_or_default();
        #[cfg(unix)]
        for task_id in held {
            let cancel_recorded = self.task(&task_id).is_some_and(|task| {
                task.lock_state().is_ok_and(|state| {
                    state
                        .metadata
                        .remote
                        .as_ref()
                        .is_some_and(|remote| remote.cancel_requested)
                })
            });
            // Settled under the claim lock, so a replay registering the task
            // at the same moment sees either the hold or its outcome.
            let mut claims = saved_remote_task_claims()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let started = if cancel_recorded {
                if let Some(claim) = claims.get_mut(&task_id) {
                    claim.held = false;
                }
                self.resume_remote_task(&task_id)
            } else {
                let adopter = claims.get(&task_id).and_then(|claim| {
                    claim
                        .adopters
                        .iter()
                        .filter_map(std::sync::Weak::upgrade)
                        .map(|inner| BgTaskRegistry { inner })
                        .find(|registry| {
                            registry.task(&task_id).is_some() && !registry.holds_remote_workers()
                        })
                });
                match adopter {
                    Some(adopter) => {
                        if let Some(claim) = claims.get_mut(&task_id) {
                            claim.held = false;
                        }
                        adopter.resume_remote_task(&task_id)
                    }
                    None => {
                        // This registry is detached next, which drops the
                        // task; a later replay builds it again from its record.
                        claims.remove(&task_id);
                        log::warn!(
                            "saved remote task {task_id} was not paused; left for its project's replay"
                        );
                        Ok(())
                    }
                }
            };
            drop(claims);
            if let Err(error) = started {
                log::warn!("saved remote task {task_id}: worker could not start: {error}");
            }
        }
        #[cfg(not(unix))]
        let _ = held;
    }

    /// Whether this registry is holding restored remote tasks without
    /// workers for an owner's pause (see `recover_saved_scope_tasks`).
    #[cfg(unix)]
    fn holds_remote_workers(&self) -> bool {
        self.inner
            .held_remote_workers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// A replay can register a task while its previous registry still owns the
    /// worker. Release that worker and look for such a replay under the same
    /// lock, so a replay racing this check either takes over or sees the worker
    /// is free. If no registry has adopted the task, its record is replayable.
    #[cfg(unix)]
    pub(super) fn release_detached_remote_worker(&self, task: &Arc<BgTask>) {
        let claims = saved_remote_task_claims()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        task.remote_worker_running.store(false, Ordering::Release);
        if !remote_worker_needed(task) {
            return;
        }
        let adopter = claims.get(&task.task_id).and_then(|claim| {
            claim
                .adopters
                .iter()
                .filter_map(std::sync::Weak::upgrade)
                .map(|inner| BgTaskRegistry { inner })
                .find(|registry| {
                    !registry.inner.detached.load(Ordering::Acquire)
                        && !registry.holds_remote_workers()
                        && registry.task(&task.task_id).is_some()
                })
        });
        if let Some(adopter) = adopter {
            let publishes = adopter.claim_task_notices(task);
            if let Err(error) = adopter.resume_remote_task(&task.task_id) {
                log::warn!(
                    "saved remote task {}: worker handoff failed: {error}",
                    task.task_id
                );
            }
            // Notice publication takes task and completion locks, which must
            // not nest inside the saved-task claim lock.
            drop(claims);
            if publishes {
                if let Err(error) = adopter.publish_registered_task_notices(task) {
                    log::warn!(
                        "saved remote task {}: notice handoff failed: {error}",
                        task.task_id
                    );
                }
            }
        }
    }

    /// Restore an unfinished saved remote task into this registry, sharing
    /// one in-memory task with any other registry that restored it (see
    /// [`SavedRemoteTaskClaim`]).
    ///
    /// The first registry to restore the task builds it from `metadata` and
    /// owns its worker: it starts the worker now, or holds it back for a
    /// pause. A later registry registers that same task instead, so a stop
    /// recorded through either registry reaches the one state every worker
    /// check reads, and it starts no worker of its own while the owner holds
    /// the task or a worker runs.
    /// A kill records its cancellation in that shared task before permitting
    /// a recovery worker to start, so recovery cannot launch a local fallback.
    #[cfg(unix)]
    pub(super) fn restore_claimed_remote_task(
        &self,
        metadata: PersistedTask,
        paths: TaskPaths,
        cancel_before_resume: bool,
    ) -> Result<(), String> {
        let task_id = metadata.task_id.clone();
        let canonical_project_root = canonicalized_path(
            metadata
                .project_root
                .as_deref()
                .unwrap_or(&metadata.workdir),
        );
        // Held while the task is built and its worker started, so another
        // registry can neither build a second copy nor start a worker first.
        // Released before this registry publishes the task's pending
        // notices below (see the lock order at `saved_remote_task_claims`).
        let mut claims = saved_remote_task_claims()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        claims.retain(|_, claim| claim.task.strong_count() > 0);
        if let Some(claim) = claims.get_mut(&task_id) {
            if let Some(task) = claim.task.upgrade() {
                claim.adopters.push(Arc::downgrade(&self.inner));
                let held = claim.held;
                let publishes = self.register_claimed_task(&task)?;
                let resume_allowed =
                    !cancel_before_resume || self.record_remote_cancel_owed(&task, false)?;
                // The owner's worker stopped without finishing the task: run
                // it here, unless this registry is itself holding tasks for a
                // pause, which must reach a task before its worker does.
                if resume_allowed
                    && !held
                    && !self.holds_remote_workers()
                    && !task.remote_worker_running.load(Ordering::Acquire)
                    && remote_worker_needed(&task)
                {
                    self.resume_remote_task(&task_id)?;
                }
                drop(claims);
                if publishes {
                    self.publish_registered_task_notices(&task)?;
                }
                return Ok(());
            }
        }
        self.insert_rehydrated_task_with_root(metadata, paths, true, canonical_project_root)?;
        let task = self
            .task(&task_id)
            .ok_or_else(|| format!("{task_id}: restored remote task missing"))?;
        if cancel_before_resume && !self.record_remote_cancel_owed(&task, false)? {
            return Ok(());
        }
        let held = self.hold_remote_worker(&task_id);
        if !self.inner.saved_task_recovery.load(Ordering::Acquire) {
            *task
                .notice_registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(Arc::downgrade(&self.inner));
        }
        claims.insert(
            task_id.clone(),
            SavedRemoteTaskClaim {
                task: Arc::downgrade(&task),
                held,
                adopters: Vec::new(),
            },
        );
        if !held {
            self.resume_remote_task(&task_id)?;
        }
        Ok(())
    }

    /// Make a task another registry restored addressable here too, as
    /// `insert_rehydrated_task` registers a task it builds. Returns whether
    /// this registry has just become the task's notice publisher, in which
    /// case the caller must publish its pending notices with
    /// `publish_registered_task_notices` once the claim lock is released.
    #[cfg(unix)]
    fn register_claimed_task(&self, task: &Arc<BgTask>) -> Result<bool, String> {
        self.record_live_delivery_session(&task.session_id);
        self.remember_session_harness(task);
        {
            let mut tasks = self
                .inner
                .tasks
                .lock()
                .map_err(|_| "background task registry lock poisoned".to_string())?;
            if tasks.contains_key(&task.task_id) {
                return Ok(false);
            }
            tasks.insert(task.task_id.clone(), Arc::clone(task));
        }
        aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
        self.inner
            .cleanup_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(task.task_id.clone());
        if task.is_running() {
            self.inner
                .watchdog_tasks
                .lock()
                .map_err(|_| "background watchdog lock poisoned")?
                .insert(task.task_id.clone(), Arc::clone(task));
            super::super::hard_kill_timer::arm(self, task);
        }
        Ok(self.claim_task_notices(task))
    }

    /// Register a task another registry restored, as a project's replay
    /// adopts a saved remote task (see `restore_claimed_remote_task`).
    #[cfg(all(unix, test))]
    pub(crate) fn adopt_claimed_task_for_test(&self, task: &Arc<BgTask>) -> Result<bool, String> {
        self.register_claimed_task(task)
    }

    #[cfg(unix)]
    fn claim_task_notices(&self, task: &BgTask) -> bool {
        if self.inner.saved_task_recovery.load(Ordering::Acquire) {
            return false;
        }
        // A project registry publishes the task's notices from now on, unless
        // another project registry already does.
        let mut publisher = task
            .notice_registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let taken = publisher
            .as_ref()
            .and_then(std::sync::Weak::upgrade)
            .is_some_and(|inner| !inner.detached.load(Ordering::Acquire));
        if !taken {
            *publisher = Some(Arc::downgrade(&self.inner));
        }
        !taken
    }

    /// Publish the notices of a task this registry has just become the
    /// publisher of. A `bash.kill_scope` recovery registry may have stopped
    /// the task before this registry registered it, and kept no notice of
    /// it. The publisher was set before the task's state is read here, and a
    /// stop sets its state before it looks up the publisher, so each notice
    /// is published by this call, by the stop, or by both; the task's routed
    /// flag keeps the completion from being queued twice, and the
    /// cancelled-call index is a set.
    #[cfg(unix)]
    fn publish_registered_task_notices(&self, task: &Arc<BgTask>) -> Result<(), String> {
        let metadata = task
            .lock_state()
            .map_err(|_| "background task lock poisoned")?
            .metadata
            .clone();
        if metadata.cancelled_call_unannounced {
            self.index_cancelled_call_here(&task.session_id, &task.task_id);
        }
        self.enqueue_completion_if_needed(&metadata, Some(&task.paths), false);
        Ok(())
    }

    pub fn wait_owner_pause_cancel(
        &self,
        task_id: &str,
        session_id: &str,
        deadline: Instant,
    ) -> ScopeRemoteCancel {
        let failed = |reason: &str| ScopeRemoteCancel {
            job_id: None,
            cancel: format!("failed: {reason}"),
        };
        let Some(task) = self.task_for_session(task_id, session_id) else {
            return failed("task not found");
        };
        let Ok(state) = task.lock_state() else {
            return failed("task lock poisoned");
        };
        let Ok((state, _)) = task.kill_settled.wait_timeout_while(
            state,
            deadline.saturating_duration_since(Instant::now()),
            |state| {
                state
                    .metadata
                    .remote
                    .as_ref()
                    .is_some_and(|remote| remote.owner_pause_cancel.is_none())
            },
        ) else {
            return failed("task lock poisoned");
        };
        let Some(remote) = state.metadata.remote.as_ref() else {
            return failed("remote task no longer available");
        };
        ScopeRemoteCancel {
            job_id: remote.job_id.map(|id| id.to_string()),
            cancel: remote
                .owner_pause_cancel
                .clone()
                .unwrap_or_else(|| "failed: did not settle within 10 seconds".into()),
        }
    }

    fn stop_scope_tasks(
        &self,
        scope: &subc_protocol::scope::ScopeStamp,
        paused: bool,
        remote: Option<bool>,
        pause_members: Option<&HashSet<String>>,
    ) -> Result<ScopeKillReport, String> {
        let mut report = ScopeKillReport::default();
        let mut errors = Vec::new();
        let mut targets = Vec::new();
        for task in self.task_arcs() {
            let stamp = task
                .lock_state()
                .ok()
                .and_then(|state| {
                    if remote.is_some_and(|remote| remote != state.metadata.remote.is_some()) {
                        return None;
                    }
                    state.metadata.lifecycle_scope().cloned()
                })
                .filter(|stamp| {
                    stamp.owner == scope.owner
                        && stamp.scope_ref == scope.scope_ref
                        && stamp.scope_epoch == scope.scope_epoch
                });
            if let Some(stamp) = stamp {
                #[cfg(unix)]
                let cancel_unknown = !paused
                    && task.lock_state().is_ok_and(|state| {
                        remote::unknown_remote_cancel_job(&state.metadata).is_some()
                    });
                #[cfg(not(unix))]
                let cancel_unknown = false;
                if task.is_terminal() && !cancel_unknown && !task.has_live_windows_job() {
                    // A member the pause's own recorded intent already ended
                    // (its worker settled the pause first) was stopped by this
                    // pause, not finished before it.
                    let stopped_by_pause = pause_members
                        .is_some_and(|members| members.contains(&task.task_id))
                        && task.lock_state().is_ok_and(|state| {
                            state.metadata.status == BgTaskStatus::Killed
                                && state.metadata.status_reason.as_deref()
                                    == Some(OWNER_PAUSED_REASON)
                        });
                    if stopped_by_pause {
                        self.report_paused_task(&task, &mut report)?;
                    } else {
                        report.already_finished += 1;
                    }
                    continue;
                }
                targets.push((task, stamp));
            }
        }
        let stopped = stop_tasks_in_parallel(targets, |(task, stamp)| {
            // A run scope's tasks were started by a codemode program.
            let killed = if paused {
                self.kill_with_status_reason(
                    &task.task_id,
                    &task.session_id,
                    BgTaskStatus::Killed,
                    Some(OWNER_PAUSED_REASON.into()),
                )
                .map_err(|error| error.to_string())
            } else if stamp.attributes.run_id.is_some() {
                self.kill_for_run_end(&task.task_id, &task.session_id)
            } else {
                self.kill_for_scope_revocation(&task.task_id, &task.session_id)
            };
            (task, killed)
        });
        for (task, killed) in stopped {
            match killed {
                Ok(snapshot) if snapshot.info.status == BgTaskStatus::Killed => {
                    if paused {
                        self.report_paused_task(&task, &mut report)?;
                    } else {
                        report.killed.push(ScopeKilledTask {
                            task_id: task.task_id.clone(),
                            session_id: task.session_id.clone(),
                            remote: scope_remote_cancel(&task),
                            from_saved_record: false,
                        });
                    }
                }
                Ok(snapshot) => {
                    #[cfg(windows)]
                    if let Some(warning) = snapshot
                        .kill_state_warning
                        .as_deref()
                        .filter(|warning| warning.contains(verified_kill::WINDOWS_KILL_UNCONFIRMED))
                    {
                        errors.push(format!("{}: {warning}", task.task_id));
                        continue;
                    }
                    if let Some(cancel) = snapshot.remote_cancel.as_deref() {
                        crate::slog_info!(
                            "scope-end remote cancel task={}: {cancel}",
                            task.task_id
                        );
                    }
                    report.already_finished += 1;
                }
                Err(error) => errors.push(format!("{}: {error}", task.task_id)),
            }
        }
        if errors.is_empty() {
            Ok(report)
        } else {
            Err(errors.join("; "))
        }
    }

    /// Report a task an owner's pause stopped, and leave the session one
    /// notice that its call was cancelled.
    fn report_paused_task(
        &self,
        task: &Arc<BgTask>,
        report: &mut ScopeKillReport,
    ) -> Result<(), String> {
        {
            let mut db = DeferredDbWrites::new(self, task);
            let mut state = task.lock_state().map_err(|_| "task lock poisoned")?;
            // Saved after the stop's terminal record: a replay reading between the two writes misses this notice until its next replay.
            state.metadata.cancelled_call_unannounced = true;
            self.persist_task_locked(task, &state.metadata, &mut db)
                .map_err(|e| e.to_string())?;
        }
        self.index_cancelled_call(&task.session_id, &task.task_id);
        report.killed.push(ScopeKilledTask {
            task_id: task.task_id.clone(),
            session_id: task.session_id.clone(),
            remote: scope_remote_cancel(task),
            from_saved_record: false,
        });
        Ok(())
    }

    pub fn kill_scope_if_revoked(&self, scope: &subc_protocol::scope::ScopeStamp) {
        if self.scope_revoked(scope) {
            self.kill_scope(scope);
        }
    }

    /// Whether `scope` has ended, as recorded by [`Self::kill_scope`].
    pub(super) fn scope_revoked(&self, scope: &subc_protocol::scope::ScopeStamp) -> bool {
        self.inner
            .revoked_scopes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&(
                serde_json::to_string(&scope.owner).expect("principal is JSON"),
                scope.scope_ref.clone(),
                scope.scope_epoch,
            ))
    }
}
