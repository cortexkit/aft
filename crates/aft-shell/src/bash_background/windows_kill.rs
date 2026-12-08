use super::super::memory_limit::windows::Job;
use super::verified_kill::{join_kill_warnings, replay_process, taskkill_outcome_note, ReplayKill};
use super::*;

pub(super) const UNCONFIRMED: &str = "killed; Windows did not confirm that every process the command started has stopped, so some may still be running";

pub(super) fn verified_root(metadata: &PersistedTask) -> Option<u32> {
    match replay_process(metadata, |saved| {
        ProcessIdentity::of(saved.pid).is_some_and(|current| saved.same_process(&current))
    }) {
        ReplayKill::Process(pid) => Some(pid),
        _ => None,
    }
}

pub(super) fn terminate_interrupted_launch(metadata: &PersistedTask) {
    // Closing the setup handle normally kills the suspended root. Another AFT
    // instance can keep the job open, or an older launcher can leave a handle
    // in the root.
    let job = scope_spawn::reopen_windows_job(metadata).ok().flatten();
    let pid = verified_root(metadata).filter(|&pid| is_process_alive(pid));
    if job.is_none() && pid.is_none() {
        return;
    }
    if let Some(note) = terminate(
        metadata,
        job.as_deref(),
        pid,
        &mut || log_bash_kill(&metadata.task_id, pid, None, "spawn_memory_gate_failed"),
        |pid| !is_process_alive(pid),
    ) {
        crate::slog_warn!(
            "could not confirm cleanup of interrupted Windows task {}: {note}",
            metadata.task_id
        );
    }
}

pub(super) fn terminate(
    metadata: &PersistedTask,
    job: Option<&Job>,
    pid: Option<u32>,
    before_first_signal: &mut dyn FnMut(),
    process_gone: impl FnOnce(u32) -> bool,
) -> Option<String> {
    let taskkill = |pid| taskkill_outcome_note(terminate_pid(pid), || process_gone(pid));
    let reopened;
    let job = match job {
        Some(job) => Ok(Some(job)),
        None => {
            reopened = scope_spawn::reopen_windows_job(metadata);
            reopened.as_ref().map(|job| job.as_deref())
        }
    };
    match job {
        Ok(Some(job)) => {
            if matches!(job.active_processes(), Ok(0)) {
                return None;
            }
            before_first_signal();
            let result = job.terminate();
            let fallback = if result.is_err() {
                pid.and_then(taskkill)
            } else {
                None
            };
            let error = job.wait_empty().err()?;
            let error = match result {
                Ok(()) => error,
                Err(cause) => format!("TerminateJobObject: {cause}; {error}"),
            };
            join_kill_warnings(Some(format!("{UNCONFIRMED}: {error}")), fallback)
        }
        Ok(None) => {
            let pid = pid?;
            before_first_signal();
            taskkill(pid)
        }
        Err(error) => {
            // After a restart, the job's name may be gone if its root exited
            // after AFT closed its handle. A descendant can still hold the job
            // alive. Even successful taskkill of a verified PID cannot prove
            // that the now-unnameable job has emptied.
            let fallback = pid.and_then(|pid| {
                before_first_signal();
                taskkill(pid)
            });
            join_kill_warnings(Some(format!("{UNCONFIRMED}: {error}")), fallback)
        }
    }
}

impl BgTaskRegistry {
    pub(super) fn kill_terminal_windows_job(
        &self,
        task: &BgTask,
        reason: &str,
    ) -> Result<(), String> {
        let metadata = task
            .lock_state()
            .map_err(|_| "background task lock poisoned")?
            .metadata
            .clone();
        if !metadata.windows_job {
            return Ok(());
        }
        let pid = verified_root(&metadata);
        let note = terminate(
            &metadata,
            task.windows_job.as_deref(),
            pid,
            &mut || {
                log_bash_kill(&task.task_id, pid, None, reason);
            },
            |pid| !is_process_alive(pid),
        );
        note.map_or(Ok(()), Err)
    }
}
