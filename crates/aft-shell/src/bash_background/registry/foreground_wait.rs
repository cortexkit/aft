//! Foreground wait registration, detachment, and in-flight cancellation.

use super::*;

impl BgTaskRegistry {
    pub fn register_foreground_task(&self, session_id: &str, task_id: &str) {
        if let Ok(mut tasks) = self.inner.wait_registered_tasks.lock() {
            tasks
                .entry(session_id.to_string())
                .or_default()
                .insert(task_id.to_string());
        }
    }

    pub fn begin_wait_mode_session(&self, session_id: &str, task_id: &str) {
        self.begin_wait_mode_session_at(session_id, task_id, || {});
    }

    pub(super) fn begin_wait_mode_session_at(
        &self,
        session_id: &str,
        task_id: &str,
        registered: impl FnOnce(),
    ) {
        if let Ok(mut state) = self.inner.wait_detach.lock() {
            // Admission and registration share this lock: a message either
            // marks this active task or leaves one request for it to consume.
            let pending = state
                .pending
                .remove(session_id)
                .is_some_and(|at| at.elapsed() < PENDING_WAIT_DETACH_TTL);
            registered();
            state
                .active
                .entry(session_id.to_string())
                .or_default()
                .insert(task_id.to_string());
            if pending {
                state
                    .detached
                    .entry(session_id.to_string())
                    .or_default()
                    .insert(task_id.to_string());
            }
        }
        self.register_foreground_task(session_id, task_id);
    }

    pub fn foreground_wait_guard(
        &self,
        session_id: &str,
        task_id: &str,
        wait_mode: bool,
    ) -> ForegroundWaitGuard {
        if wait_mode {
            self.begin_wait_mode_session(session_id, task_id);
        } else {
            self.register_foreground_task(session_id, task_id);
        }
        ForegroundWaitGuard {
            registry: self.clone(),
            session_id: session_id.into(),
            task_id: task_id.into(),
            wait_mode,
        }
    }

    pub fn unregister_foreground_task(&self, session_id: &str, task_id: &str) {
        if let Ok(mut tasks) = self.inner.wait_registered_tasks.lock() {
            if let Some(session_tasks) = tasks.get_mut(session_id) {
                session_tasks.remove(task_id);
                if session_tasks.is_empty() {
                    tasks.remove(session_id);
                }
            }
        }
    }

    pub fn end_wait_mode_session(&self, session_id: &str, task_id: &str) {
        if let Ok(mut state) = self.inner.wait_detach.lock() {
            match state.active.get_mut(session_id) {
                Some(tasks) => {
                    tasks.remove(task_id);
                    if tasks.is_empty() {
                        state.active.remove(session_id);
                    }
                }
                None => {}
            }
            if let Some(tasks) = state.detached.get_mut(session_id) {
                tasks.remove(task_id);
            }
            if !state.active.contains_key(session_id)
                || state
                    .detached
                    .get(session_id)
                    .is_some_and(HashSet::is_empty)
            {
                state.detached.remove(session_id);
            }
        }
        self.unregister_foreground_task(session_id, task_id);
    }

    /// Kill the foreground bash task(s) still registered for an in-flight
    /// call. Explicit background and PTY tasks are never registered
    /// here, so an abort cannot affect those deliberately detached tasks.
    pub fn abort_inflight(&self, session_id: &str) -> Result<usize, String> {
        let task_ids = self
            .inner
            .wait_registered_tasks
            .lock()
            .map(|mut tasks| tasks.remove(session_id).unwrap_or_default())
            .map_err(|_| "wait registration lock poisoned".to_string())?;
        if let Ok(mut state) = self.inner.wait_detach.lock() {
            state.active.remove(session_id);
            state.detached.remove(session_id);
            state.pending.remove(session_id);
        }

        let results = stop_tasks_in_parallel(task_ids, |task_id| {
            let Some(task) = self.task_for_session(&task_id, session_id) else {
                return Ok(false);
            };
            let is_terminal = task
                .lock_state()
                .unwrap_or_else(|poison| poison.into_inner())
                .metadata
                .is_terminal();
            if is_terminal {
                return Ok(false);
            }
            let snapshot = match self.kill_with_status_reason(
                &task_id,
                session_id,
                BgTaskStatus::Killed,
                Some("call_aborted".to_string()),
            ) {
                Ok(snapshot) => snapshot,
                Err(error) => {
                    self.register_foreground_task(session_id, &task_id);
                    return Err(error);
                }
            };
            Ok(snapshot.info.status == BgTaskStatus::Killed
                && snapshot.info.status_reason.as_deref() == Some("call_aborted"))
        });
        let mut killed = 0;
        let mut first_error = None;
        for result in results {
            match result {
                Ok(true) => killed += 1,
                Ok(false) => {}
                Err(error) => {
                    first_error.get_or_insert(error);
                }
            }
        }
        match first_error {
            Some(error) => Err(error.to_string()),
            None => Ok(killed),
        }
    }

    pub fn signal_wait_mode_detach(&self, session_id: &str) -> bool {
        self.signal_wait_detach(session_id, false)
    }

    fn signal_wait_detach(&self, session_id: &str, remember: bool) -> bool {
        let detached = self
            .inner
            .wait_detach
            .lock()
            .map(|mut state| {
                let active = state.active.get(session_id).cloned().unwrap_or_default();
                state
                    .pending
                    .retain(|_, at| at.elapsed() < PENDING_WAIT_DETACH_TTL);
                if active.is_empty() {
                    if remember {
                        state.pending.insert(session_id.to_string(), Instant::now());
                    }
                    return false;
                }
                let pending = state.detached.entry(session_id.to_string()).or_default();
                let before = pending.len();
                pending.extend(active);
                pending.len() > before
            })
            .unwrap_or(false);
        if detached {
            // The held call sleeps until something happens to it.
            self.inner.terminal_transition.notify_waiters();
        }
        detached
    }

    pub fn request_wait_mode_detach(&self, session_id: &str) -> bool {
        self.signal_wait_detach(session_id, true)
    }

    pub fn clear_pending_wait_detach(&self, session_id: &str) {
        if let Ok(mut state) = self.inner.wait_detach.lock() {
            state.pending.remove(session_id);
        }
    }

    /// Number of sessions currently blocked in a detachable foreground bash.
    /// Diagnostic only (the detach-signal trace log).
    pub fn active_wait_session_count(&self) -> usize {
        self.inner
            .wait_detach
            .lock()
            .map(|state| state.active.len())
            .unwrap_or(0)
    }

    pub fn take_wait_mode_detach(&self, session_id: &str) -> bool {
        let task_id = self
            .inner
            .wait_detach
            .lock()
            .ok()
            .and_then(|state| state.detached.get(session_id)?.iter().next().cloned());
        task_id.is_some_and(|task_id| self.take_task_wait_mode_detach(session_id, &task_id))
    }

    pub fn take_task_wait_mode_detach(&self, session_id: &str, task_id: &str) -> bool {
        self.inner
            .wait_detach
            .lock()
            .map(|mut state| {
                let removed = state
                    .detached
                    .get_mut(session_id)
                    .is_some_and(|tasks| tasks.remove(task_id));
                if state
                    .detached
                    .get(session_id)
                    .is_some_and(HashSet::is_empty)
                {
                    state.detached.remove(session_id);
                }
                removed
            })
            .unwrap_or(false)
    }

    pub fn wait_mode_detach_pending(&self, session_id: &str) -> bool {
        self.inner
            .wait_detach
            .lock()
            .map(|state| state.detached.contains_key(session_id))
            .unwrap_or(false)
    }

    /// Ends when a task of this registry finishes or a message asks a held call
    /// to let go. The future counts from its creation: created before reading a
    /// task's state, it also ends for a change right after that read.
    pub fn terminal_transition_notified(&self) -> tokio::sync::futures::Notified<'_> {
        self.inner.terminal_transition.notified()
    }

    /// Whether the end of this task is announced by its worker for a
    /// build-server job. A local process, also one that replaced such a job,
    /// ends without a word: someone has to watch or poll it.
    pub fn runs_on_build_server(&self, task_id: &str, session_id: &str) -> bool {
        self.task_for_session(task_id, session_id)
            .is_some_and(|task| {
                task.lock_state().is_ok_and(|state| {
                    state.metadata.remote.is_some() && !state.metadata.local_fallback_started
                })
            })
    }
}
