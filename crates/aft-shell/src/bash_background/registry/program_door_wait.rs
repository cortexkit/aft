use super::*;
#[cfg(any(target_os = "linux", target_os = "macos"))]
use aft_base::awake_time::AwakeTime;

#[derive(Clone)]
pub struct ProgramDoorWait {
    pub opened_at: Instant,
    pub line: String,
}

impl BgTaskRegistry {
    pub fn program_door_wait(&self, task_id: &str, session_id: &str) -> Option<ProgramDoorWait> {
        let task = self.task_for_session(task_id, session_id)?;
        let state = task.lock_state().ok()?;
        (state.metadata.status == BgTaskStatus::Running && !state.kill_in_flight)
            .then(|| state.program_door_wait.clone())
            .flatten()
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn program_door_task(&self, task_id: &str, session_id: &str) -> Option<Arc<BgTask>> {
        self.task_for_session(task_id, session_id)
    }

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn open_program_door_wait(
        &self,
        task: Arc<BgTask>,
        shown_call: &str,
    ) -> Option<OpenProgramDoorWait> {
        let mut db = DeferredDbWrites::new(self, &task);
        let mut state = task.lock_state().ok()?;
        let used = task.time_used(&state.metadata);
        if state.metadata.status != BgTaskStatus::Running
            || state.kill_in_flight
            || state.program_door_wait.is_some()
            || state
                .metadata
                .timeout_ms
                .is_some_and(|ms| used >= Duration::from_millis(ms))
        {
            return None;
        }
        let mut metadata = state.metadata.clone();
        metadata.program_door_paused_ms = Some(used.as_millis() as u64);
        self.persist_task_locked(&task, &metadata, &mut db).ok()?;
        state.metadata = metadata;
        state.program_door_wait = Some(ProgramDoorWait {
            opened_at: Instant::now(),
            line: format!("Waiting for the person to allow `{shown_call}`."),
        });
        drop(state);
        drop(db);
        self.inner.terminal_transition.notify_waiters();
        Some(OpenProgramDoorWait {
            registry: self.clone(),
            task,
        })
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) struct OpenProgramDoorWait {
    registry: BgTaskRegistry,
    task: Arc<BgTask>,
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
impl Drop for OpenProgramDoorWait {
    fn drop(&mut self) {
        let mut db = DeferredDbWrites::new(&self.registry, &self.task);
        let Ok(mut state) = self.task.lock_state() else {
            return;
        };
        state.program_door_wait = None;
        let Some(used) = state.metadata.program_door_paused_ms.take() else {
            return;
        };
        state.metadata.time_used = Some(AwakeTime::with_used(Duration::from_millis(used)));
        let checkpoint = self
            .registry
            .persist_task_locked(&self.task, &state.metadata, &mut db);
        drop(state);
        drop(db);
        self.registry.inner.terminal_transition.notify_waiters();
        if let Err(error) = checkpoint {
            tracing::warn!(code = ?error.kind(), "could not checkpoint the resumed bash timeout");
        }
        super::super::hard_kill_timer::arm(&self.registry, &self.task);
    }
}
