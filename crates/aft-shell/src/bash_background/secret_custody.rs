use super::*;
use crate::bash_background::secret_restart::Helpers;

/// Clean up partially launched tasks until a durable task owns the resources.
pub(super) struct SecretLaunchGuard<'a> {
    registry: &'a BgTaskRegistry,
    task_id: String,
    runtime: Option<crate::bash_background::secrets::SharedRuntime>,
    committed: bool,
}

impl<'a> SecretLaunchGuard<'a> {
    pub(super) fn new(
        registry: &'a BgTaskRegistry,
        task_id: &str,
        runtime: Option<crate::bash_background::secrets::SharedRuntime>,
    ) -> Self {
        Self {
            registry,
            task_id: task_id.to_owned(),
            runtime,
            committed: false,
        }
    }
    pub(super) fn commit(&mut self) {
        self.committed = true;
    }

    pub(super) fn helpers(&self) -> Option<Helpers> {
        let runtime = self
            .runtime
            .as_ref()?
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        Some(if runtime.is_local() {
            Helpers::SignIns
        } else {
            Helpers::SavedKeys
        })
    }
}

impl Drop for SecretLaunchGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.registry.stop_secret_proxy(&self.task_id);
            if let Some(runtime) = &self.runtime {
                runtime.lock().unwrap_or_else(|p| p.into_inner()).stop();
            }
        }
    }
}

#[cfg(test)]
thread_local! {
    pub(super) static AFTER_PROXY_REGISTRATION: std::cell::RefCell<Option<Box<dyn FnOnce(&crate::bash_background::secrets::SharedRuntime)>>> = const { std::cell::RefCell::new(None) };
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) static SECRET_DATABASE_WAIT: std::cell::Cell<Option<crossbeam_channel::Sender<()>>> = const { std::cell::Cell::new(None) };
}

impl BgTaskRegistry {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn defer_secret_recovery(&self, metadata: &PersistedTask) -> bool {
        use crate::sandbox_spawn::sign_in_floor::{eligibility, Eligibility};
        if metadata.secret_continuity.is_none()
            || metadata.secret_helpers_lost_at.is_some()
            || metadata.status != BgTaskStatus::Running
            || self.inner.saved_task_recovery.load(Ordering::Acquire)
            || self.inner.shutdown.load(Ordering::Acquire)
            || !matches!(eligibility(), Eligibility::Pending)
        {
            return false;
        }
        let mut slot = self
            .inner
            .deferred_sign_ins
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let start = slot.is_none();
        slot.get_or_insert_with(HashMap::new)
            .entry(metadata.task_id.clone())
            .or_insert_with(|| Instant::now() + Duration::from_secs(120));
        if !start {
            return true;
        }
        let registry = self.clone();
        if std::thread::Builder::new()
            .name("aft-sign-in-replay".into())
            .spawn(move || registry.finish_deferred_sign_ins())
            .is_err()
        {
            *slot = None;
            return false;
        }
        true
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn finish_deferred_sign_ins(&self) {
        use crate::sandbox_spawn::sign_in_floor::{eligibility, Eligibility};
        let mut database_deadline = None;
        loop {
            let now = Instant::now();
            let pending = matches!(eligibility(), Eligibility::Pending);
            let batch = {
                let mut slot = self
                    .inner
                    .deferred_sign_ins
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                let jobs = slot
                    .as_mut()
                    .expect("only the active replay worker drains this queue");
                if jobs.is_empty() || self.inner.shutdown.load(Ordering::Acquire) {
                    *slot = None;
                    return;
                }
                let mut batch = Vec::new();
                jobs.retain(|id, deadline| {
                    if pending && now < *deadline {
                        return true;
                    }
                    if let Some(task) = self.task(id) {
                        batch.push((task, now >= *deadline));
                        return false;
                    }
                    // Replay queues the task just before adding it to the index.
                    now < *deadline
                });
                batch
            };
            for (task, timed_out) in batch {
                let metadata = match task.lock_state() {
                    Ok(state) if state.metadata.status == BgTaskStatus::Running => {
                        state.metadata.clone()
                    }
                    _ => continue,
                };
                if !timed_out
                    && self.continue_secret_proxy(
                        &metadata,
                        &task.paths,
                        *database_deadline
                            .get_or_insert_with(|| Instant::now() + Duration::from_secs(10)),
                    )
                {
                    continue;
                }
                if self.inner.shutdown.load(Ordering::Acquire) {
                    break;
                }
                let mut writes = DeferredDbWrites::new(self, &task);
                if let Ok(mut state) = task.lock_state() {
                    if state.metadata.status != BgTaskStatus::Running
                        || !state.metadata.record_secret_helper_loss()
                    {
                        continue;
                    }
                    // On timeout there wasn't an authoritative user setting;
                    // leave the reader alone and let its own lease timer expire.
                    let _ = self.persist_task_locked(&task, &state.metadata, &mut writes);
                }
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn continue_secret_proxy(
        &self,
        metadata: &PersistedTask,
        paths: &TaskPaths,
        database_deadline: Instant,
    ) -> bool {
        use crate::local_secret::caller::ProcessIdentity as ReaderIdentity;
        use crate::local_secret::refusal::Program;
        let Some(pid) = metadata.child_pid else {
            return false;
        };
        if metadata.secret_helpers.is_none()
            || metadata.secret_helpers_lost_at.is_some()
            || !metadata.detached_output
            || metadata.status != BgTaskStatus::Running
        {
            return false;
        }
        let Ok(task) = resolve_task_layout(&paths.session_dir, &paths.task_id) else {
            return false;
        };
        let shutting_down = || self.inner.shutdown.load(Ordering::Acquire);
        let storage = door_result_storage(metadata, &paths.session_dir);
        let retract = |force| {
            if !shutting_down() {
                if let Some(storage) = storage {
                    let _ = super::super::secret_handover::request_close(storage, &task, force);
                }
            }
        };
        if self.inner.saved_task_recovery.load(Ordering::Acquire) {
            retract(true);
            return false;
        }
        if shutting_down() {
            return false;
        }
        use crate::sandbox_spawn::sign_in_floor::{eligibility, Eligibility};
        let generation = match eligibility() {
            Eligibility::Allowed(generation) => generation,
            Eligibility::Refused => {
                retract(false);
                return false;
            }
            Eligibility::Pending => return false,
        };
        let holds_proxy = || {
            self.inner
                .secret_proxies
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(&paths.task_id)
        };
        if holds_proxy() {
            return true;
        }
        let Some(storage) = storage else {
            retract(false);
            return false;
        };
        if metadata.secret_continuity.is_none() {
            retract(false);
            return false;
        }
        if !super::super::secret_handover::offered(storage, &task) {
            retract(false);
            return false;
        }
        let Ok(leader) = ReaderIdentity::of_pid(pid, Program::Ssh) else {
            retract(false);
            return false;
        };
        let db = if metadata.secret_helpers == Some(Helpers::SignIns) {
            self.wait_for_secret_database(database_deadline)
        } else {
            None
        };
        // An on-demand recovery and the startup scan can discover the same
        // task. Serialize their hand-overs without blocking unrelated tasks.
        let flight = {
            let mut flights = self
                .inner
                .secret_recoveries
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(flight) = flights
                .get(&paths.task_id)
                .and_then(std::sync::Weak::upgrade)
            {
                flight
            } else {
                flights.retain(|_, flight| flight.strong_count() > 0);
                let flight = Arc::new(Mutex::new(()));
                flights.insert(paths.task_id.clone(), Arc::downgrade(&flight));
                flight
            }
        };
        let _claim = flight.lock().unwrap_or_else(|p| p.into_inner());
        if shutting_down() {
            return false;
        }
        if holds_proxy() {
            return true;
        }
        if metadata.secret_helpers == Some(Helpers::SignIns) && db.is_none() {
            retract(false);
            return false;
        }
        let allowed = |policy: &super::super::secret_handover::Policy| {
            self.secret_scope_available(&policy.lifetime, &policy.authorization)
                && policy.matches_task(metadata, &task)
        };
        let runtime = match super::super::secrets::Runtime::recover(
            storage,
            &task,
            leader,
            db,
            allowed,
            shutting_down,
            generation,
        ) {
            Ok(runtime) => runtime,
            Err(_) => {
                if holds_proxy() {
                    return true;
                }
                retract(false);
                return false;
            }
        };
        let mut proxies = self
            .inner
            .secret_proxies
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if proxies.contains_key(&paths.task_id) {
            drop(proxies);
            runtime
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .detach_for_restart();
            return true;
        }
        let mut proxy = runtime.lock().unwrap_or_else(|p| p.into_inner());
        if shutting_down() {
            proxy.detach_for_restart();
            return false;
        }
        if ReaderIdentity::from_peer_pid(pid) != Some(leader)
            || !self.secret_scope_available(proxy.lifetime.stamp(), proxy.authorization.stamp())
        {
            drop(proxies);
            if shutting_down() {
                proxy.detach_for_restart();
            } else {
                proxy.stop();
            }
            return false;
        }
        drop(proxy);
        proxies.insert(paths.task_id.clone(), runtime);
        drop(proxies);
        aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
        true
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn wait_for_secret_database(
        &self,
        deadline: Instant,
    ) -> Option<crate::local_secret::cards::CardDb> {
        // The card database is attached by a separate startup job. The replay
        // batch shares a deadline whether one task or several hundred need it.
        loop {
            if let Some(db) = self.inner.db_pool.read().ok()?.clone() {
                return Some(db);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || self.inner.shutdown.load(Ordering::Acquire) {
                return None;
            }
            #[cfg(test)]
            SECRET_DATABASE_WAIT.with(|slot| {
                if let Some(waiting) = slot.take() {
                    let _ = waiting.send(());
                }
            });
            std::thread::sleep(remaining.min(Duration::from_millis(25)));
        }
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    fn secret_scope_available(
        &self,
        lifetime: &subc_protocol::scope::ScopeStamp,
        authorization: &subc_protocol::scope::ScopeStamp,
    ) -> bool {
        !self.inner.shutdown.load(Ordering::Acquire)
            && !self.scope_revoked(lifetime)
            && !self.scope_revoked(authorization)
            && !self
                .inner
                .revoked_secret_authorizations
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains(&(
                    serde_json::to_string(&authorization.owner).expect("principal is JSON"),
                    authorization.scope_ref.clone(),
                    authorization.scope_epoch,
                ))
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(super) fn offer_secret_proxy(
        &self,
        storage: &Path,
        task: &super::super::persistence::ResolvedTask,
        pid: u32,
        reader: &crate::local_secret::scrub::ReaderProcess,
        generation: u64,
    ) -> Option<super::super::secret_handover::Authority> {
        let runtime = self
            .inner
            .secret_proxies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&task.paths.task_id)
            .cloned();
        runtime?
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .install_handover(storage, task, reader, pid, generation)
            .ok()
    }

    pub fn set_local_secret_scrubbing(&self, enabled: bool) {
        self.inner
            .local_secret_scrubbing
            .store(enabled, Ordering::Release);
    }

    /// Keep what the end of a command needs to know about the logins that its
    /// sandbox closes. Git's approval cards for logins come with the setting
    /// for local secrets.
    pub(super) fn note_closed_logins(
        &self,
        metadata: &mut PersistedTask,
        plan: &SpawnPlan,
        env: &HashMap<String, String>,
        powershell: bool,
        door: Option<&crate::bash_background::closed_login::DoorHints>,
    ) {
        let git_cards = self.inner.local_secret_scrubbing.load(Ordering::Acquire);
        crate::bash_background::closed_login::note_launch(
            metadata, plan, env, git_cards, powershell, door,
        );
    }

    #[cfg(unix)]
    pub(super) fn local_secret_pipe_masks(&self) -> Option<&crate::local_secret::scrub::Sessions> {
        self.inner
            .local_secret_scrubbing
            .load(Ordering::Acquire)
            .then_some(&*self.inner.local_secret_masks)
    }

    pub fn register_local_secret_mask(
        &self,
        session_id: &str,
        lifetime: &subc_protocol::scope::ScopeStamp,
        request_id: &str,
        value: &[u8],
    ) -> Result<String, crate::local_secret::refusal::Refusal<'static>> {
        self.register_local_secret_mask_in(session_id, lifetime, request_id, value, None)
    }

    pub fn register_local_secret_mask_in(
        &self,
        session_id: &str,
        lifetime: &subc_protocol::scope::ScopeStamp,
        request_id: &str,
        value: &[u8],
        session_dir: Option<&Path>,
    ) -> Result<String, crate::local_secret::refusal::Refusal<'static>> {
        if !self.inner.local_secret_scrubbing.load(Ordering::Acquire) {
            return Err(crate::local_secret::refusal::Refusal::SecretNotMaskable);
        }
        #[cfg(unix)]
        let revoke = super::super::detached_output::revoke_session_previews;
        #[cfg(not(unix))]
        let revoke = |_: &Path| Ok(());
        self.inner.local_secret_masks.register_before_release(
            session_id,
            lifetime,
            request_id,
            value,
            session_dir,
            revoke,
        )
    }

    pub fn end_local_secret_session(&self, session_id: &str) {
        self.inner.local_secret_masks.end(session_id);
    }

    pub(crate) fn local_secret_output_sink(
        &self,
        session_id: &str,
        task_id: &str,
    ) -> Option<crate::local_secret::scrub::Sink> {
        self.inner
            .local_secret_scrubbing
            .load(Ordering::Acquire)
            .then(|| self.inner.local_secret_masks.task_sink(session_id, task_id))
            .flatten()
    }

    /// Transfer listener ownership before returning a foreground or background
    /// reply. Attachment is atomic with terminalization; late owners are revoked.
    pub fn attach_local_secret_listener(
        &self,
        task_id: &str,
        listener: crate::local_secret::helper::Listener,
    ) -> Result<(), String> {
        let task = self
            .task(task_id)
            .ok_or_else(|| "task not found".to_string())?;
        let state = task
            .lock_state()
            .map_err(|_| "task lock poisoned".to_string())?;
        if state.metadata.status.is_terminal()
            || state.kill_in_flight
            || state
                .metadata
                .scope
                .as_ref()
                .is_some_and(|scope| self.scope_revoked(scope))
        {
            listener.revoke();
            return Err("task is no longer live".into());
        }
        let mut listeners = task
            .local_secret_listeners
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let listeners = listeners
            .as_mut()
            .ok_or_else(|| "task listeners revoked".to_string())?;
        listeners.push(listener);
        Ok(())
    }

    /// The per-call Job is available only while the task is live. Callers must
    /// keep this exact Job for both pipe and TCP peer checks.
    #[cfg(windows)]
    pub fn local_secret_job(
        &self,
        task_id: &str,
    ) -> Option<Arc<crate::local_secret::windows_job::WindowsJob>> {
        let task = self.task(task_id)?;
        let state = task.lock_state().ok()?;
        if state.metadata.status.is_terminal() {
            return None;
        }
        let job = task.local_secret_job.lock().ok()?.clone();
        job
    }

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

    pub fn kill_scope(&self, scope: &subc_protocol::scope::ScopeStamp) {
        // Remember the end before taking the task snapshot. A dispatch already
        // queued on another thread may register its process after this pass.
        self.fence_scope_end(scope);
        {
            let mut proxies = self
                .inner
                .secret_proxies
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let mut stopped = Vec::new();
            proxies.retain(|task_id, runtime| {
                let proxy = runtime.lock().unwrap_or_else(|p| p.into_inner());
                if [proxy.lifetime.stamp(), proxy.authorization.stamp()]
                    .iter()
                    .any(|stamp| {
                        stamp.owner == scope.owner
                            && stamp.scope_ref == scope.scope_ref
                            && stamp.scope_epoch == scope.scope_epoch
                    })
                {
                    self.begin_proxy_stop(task_id, runtime);
                    stopped.push((task_id.clone(), runtime.clone()));
                    false
                } else {
                    true
                }
            });
            drop(proxies);
            let removed_proxy = !stopped.is_empty();
            for (task_id, runtime) in stopped {
                self.stop_removed_proxy(&task_id, &runtime);
            }
            if removed_proxy {
                aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
            }
        }
        if let Err(error) = self.stop_scope_tasks(scope, false, None, None) {
            tracing::warn!(error = %error, "could not stop a task after its scope was revoked");
        }
        // Finished commands of the ended scope keep no scratch for later reads.
        self.release_scope_scratch(scope);
        self.inner.local_secret_masks.end_scope(scope);
    }

    /// An authorization rebind invalidates secret use, not the command's own
    /// lifetime. This secret-authorization revocation marker never kills
    /// ordinary shell tasks.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub fn revoke_secret_authorization(&self, scope: &subc_protocol::scope::ScopeStamp) {
        crate::local_secret::authorization::revoke(scope);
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
        proxies.retain(|task_id, runtime| {
            let proxy = runtime.lock().unwrap_or_else(|p| p.into_inner());
            let auth = proxy.authorization.stamp();
            if auth.owner == scope.owner
                && auth.scope_ref == scope.scope_ref
                && auth.scope_epoch == scope.scope_epoch
            {
                self.begin_proxy_stop(task_id, runtime);
                stopped.push((task_id.clone(), runtime.clone()));
                false
            } else {
                true
            }
        });
        drop(proxies);
        for (task_id, runtime) in stopped {
            self.stop_removed_proxy(&task_id, &runtime);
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
        let Some(runtime) = plan
            .prepared_task()
            .and_then(|task| task.take_secret_runtime())
        else {
            return Ok(());
        };
        self.register_secret_proxy(runtime, task_id, pid)
    }

    pub(super) fn register_secret_proxy(
        &self,
        runtime: crate::bash_background::secrets::SharedRuntime,
        task_id: &str,
        pid: u32,
        #[cfg(windows)] job: Arc<crate::local_secret::windows_job::WindowsJob>,
    ) -> Result<(), String> {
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
                return Err(crate::bash_background::secrets::PROXY_UNAVAILABLE.to_owned());
            }
            #[cfg(unix)]
            proxy.arm(pid)?;
            #[cfg(windows)]
            proxy.arm_job(pid, job)?;
        }
        proxies.insert(task_id.to_owned(), runtime.clone());
        drop(proxies);
        aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
        #[cfg(test)]
        if let Some(hook) = AFTER_PROXY_REGISTRATION.with(|slot| slot.borrow_mut().take()) {
            hook(&runtime);
            return Err("injected failure after proxy registration".into());
        }
        Ok(())
    }

    pub(super) fn note_person_stop(&self, task_id: &str) {
        if let Some(task) = self.task(task_id) {
            task.person_stopped.store(true, Ordering::Release);
        }
        let runtime = self
            .inner
            .secret_proxies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(task_id)
            .cloned();
        if let Some(runtime) = runtime {
            runtime
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .note_person_stop();
        }
    }

    pub(crate) fn stop_secret_proxy(&self, task_id: &str) {
        // Save the lines before the proxy leaves the registry, so a reader that
        // already sees the ended command never misses them. If another thread
        // is stopping this proxy, this waits for its last lines: a client that
        // loses its proxy can end the command before the stop is complete.
        self.save_live_secret_lines(task_id);
        let runtime = {
            let mut proxies = self
                .inner
                .secret_proxies
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let runtime = proxies.remove(task_id);
            if let Some(runtime) = &runtime {
                self.begin_proxy_stop(task_id, runtime);
            }
            runtime
        };
        if let Some(runtime) = runtime {
            self.stop_removed_proxy(task_id, &runtime);
            aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
        }
    }

    /// Keep a proxy findable until its lines are saved. Call this while the
    /// registry's proxies are locked, so that a reader finds it in one place.
    fn begin_proxy_stop(
        &self,
        task_id: &str,
        runtime: &crate::bash_background::secrets::SharedRuntime,
    ) {
        self.inner
            .stopping_secret_proxies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(task_id.to_owned(), runtime.clone());
    }

    /// Stop a proxy that has left the registry and keep its lines with the task.
    /// Stopping waits for the last requests, which can still add a line.
    fn stop_removed_proxy(
        &self,
        task_id: &str,
        runtime: &crate::bash_background::secrets::SharedRuntime,
    ) {
        let lines = {
            let mut runtime = runtime.lock().unwrap_or_else(|p| p.into_inner());
            runtime.stop();
            SecretLines::of(&runtime)
        };
        self.save_secret_lines(task_id, lines);
        self.inner
            .stopping_secret_proxies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(task_id);
    }

    /// Commands keep running when AFT stops, but their proxies don't. Save what
    /// these had to say for the AFT that finds the commands again.
    pub(super) fn save_all_live_secret_lines(&self) {
        let tasks = self
            .inner
            .secret_proxies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for task_id in tasks {
            self.save_live_secret_lines(&task_id);
        }
    }

    /// A task whose proxy is already gone keeps the lines it has.
    fn save_live_secret_lines(&self, task_id: &str) {
        if let Some(lines) = self.live_secret_lines(task_id) {
            self.save_secret_lines(task_id, lines);
        }
    }

    pub(super) fn live_secret_lines(&self, task_id: &str) -> Option<SecretLines> {
        let find =
            |proxies: &Mutex<HashMap<String, crate::bash_background::secrets::SharedRuntime>>| {
                proxies
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .get(task_id)
                    .cloned()
            };
        let runtime = find(&self.inner.secret_proxies)
            .or_else(|| find(&self.inner.stopping_secret_proxies))?;
        let runtime = runtime.lock().unwrap_or_else(|p| p.into_inner());
        Some(SecretLines::of(&runtime))
    }

    pub(super) fn local_secret_proxy_status(&self, task_id: &str) -> Option<bool> {
        let runtime = self
            .inner
            .secret_proxies
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(task_id)
            .cloned();
        runtime.map(|runtime| {
            let runtime = runtime.lock().unwrap_or_else(|error| error.into_inner());
            runtime.has_open_approval_card()
        })
    }

    pub(super) fn ssh_disconnect_reported(&self, task_id: &str) -> bool {
        let runtime = self
            .inner
            .secret_proxies
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .get(task_id)
            .cloned();
        let Some(runtime) = runtime else {
            return false;
        };
        let observation = runtime
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .ssh_disconnect
            .clone();
        observation.reported()
    }

    fn save_secret_lines(&self, task_id: &str, lines: SecretLines) {
        let Some(task) = self.task(task_id) else {
            return;
        };
        let mut db = DeferredDbWrites::new(self, &task);
        let Ok(mut state) = task.lock_state() else {
            return;
        };
        if SecretLines::saved(&state.metadata) == lines {
            return;
        }
        state.metadata.approval_lines = lines.approvals;
        state.metadata.saved_key_lines = lines.saved_keys;
        if let Err(error) = self.persist_task_locked(&task, &state.metadata, &mut db) {
            crate::slog_warn!("failed to save the secret lines of {task_id}: {error}");
        }
    }

    /// The live call's proxy, helper pipe and trust bundle, for tests that
    /// check them from inside and outside a real sandbox.
    #[cfg(all(windows, any(test, feature = "test-support")))]
    #[doc(hidden)]
    pub fn local_secret_call_for_test(
        &self,
        task_id: &str,
    ) -> Option<crate::bash_background::secrets::windows_test_support::CallForTest> {
        self.inner
            .secret_proxies
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(task_id)
            .cloned()
            .map(crate::bash_background::secrets::windows_test_support::CallForTest::new)
    }

    // Only the test bridge and dependent crates' tests read the address.
    #[cfg(all(feature = "test-support", unix))]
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
}

/// AFT's own lines about the secrets of a command, for the end of its result. A
/// running command's lines come from its proxy, an ended one's from its task.
#[derive(Default, PartialEq)]
pub(super) struct SecretLines {
    /// Why an approval gave ssh or Git nothing.
    approvals: Vec<String>,
    /// Saved keys that weren't filled in.
    saved_keys: Vec<String>,
}

impl SecretLines {
    fn of(runtime: &crate::bash_background::secrets::Runtime) -> Self {
        Self {
            approvals: if runtime.is_local() {
                runtime.approval_status()
            } else {
                Vec::new()
            },
            saved_keys: runtime.saved_key_lines(),
        }
    }

    pub(super) fn saved(metadata: &PersistedTask) -> Self {
        Self {
            approvals: metadata.approval_lines.clone(),
            saved_keys: metadata.saved_key_lines.clone(),
        }
    }

    /// Take the task's saved lines where its proxy has none.
    pub(super) fn add_saved(&mut self, metadata: &PersistedTask) {
        let saved = Self::saved(metadata);
        if self.approvals.is_empty() {
            self.approvals = saved.approvals;
        }
        if self.saved_keys.is_empty() {
            self.saved_keys = saved.saved_keys;
        }
    }

    /// Add the lines below the command's output and above its list trailer.
    pub(super) fn append(&self, snapshot: &mut BgTaskSnapshot) {
        for lines in [&self.approvals, &self.saved_keys] {
            append_lines(
                &mut snapshot.output_preview,
                lines,
                snapshot.bash_output_list_envelope.as_ref(),
            );
        }
    }
}

pub(super) fn append_lines(output: &mut String, lines: &[String], envelope: Option<&ListEnvelope>) {
    let trailer = envelope.map(aft_compress::bash_list_surface::envelope_trailer);
    for line in lines {
        crate::local_secret::refusal::append_ending_line(output, line, trailer.as_deref());
    }
}

impl BgTask {
    pub(super) fn revoke_local_secret_listeners(&self) {
        let mut listeners = self
            .local_secret_listeners
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for listener in listeners.take().into_iter().flatten() {
            listener.revoke();
        }
    }
}
