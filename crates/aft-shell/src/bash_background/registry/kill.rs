//! Task termination, hard-kill deadlines, and root reclaim.

use super::*;
use crate::bash_background::sandbox_refusal;
use crate::local_secret::scrub::PipeDrain;

/// How long a reader that must answer with a settled status (`bash_status`,
/// a second kill) waits for a kill already in flight on the same task: the
/// SIGTERM grace period plus a margin for the SIGKILL, the reap and the
/// terminal write. A kill still in flight after that (a signal stuck in the
/// kernel) is reported as in flight rather than waited out.
pub(super) const KILL_IN_FLIGHT_WAIT: Duration =
    Duration::from_secs(super::super::process::TERMINATE_GRACE.as_secs() + 2);

/// How many surviving processes the line names before "+N more".
const KILL_SURVIVORS_NAMED: usize = 3;

pub(super) fn kill_survivors_line(members: &[LiveDescendant], omitted: usize) -> String {
    let total = members.len() + omitted;
    let mut processes = members
        .iter()
        .take(KILL_SURVIVORS_NAMED)
        .map(|member| {
            let command = member.command.as_deref().unwrap_or(&member.argv0);
            format!(
                "pid {}, user {}, `{command}`",
                member.pid,
                member.user.as_deref().unwrap_or("unknown"),
            )
        })
        .collect::<Vec<_>>()
        .join("; ");
    let unnamed = total.saturating_sub(members.len().min(KILL_SURVIVORS_NAMED));
    if unnamed > 0 {
        processes.push_str(&format!("; +{unnamed} more"));
    }
    let (count, verb) = if total == 1 {
        ("1 process".to_string(), "is")
    } else {
        (format!("{total} processes"), "are")
    };
    KILL_SURVIVORS_LINE
        .replace("{count}", &count)
        .replace("{verb}", verb)
        .replace("{processes}", &processes)
}

/// Why a finished task's list of surviving group members is missing or only
/// partial. A running task has not been checked yet and carries no reason; a
/// finished one whose list is missing always does, and an incomplete listing
/// keeps its reason next to the members it did find.
pub(super) fn live_descendants_unavailable(
    metadata: &PersistedTask,
) -> Option<LiveDescendantsUnavailable> {
    if !metadata.status.is_terminal() {
        return None;
    }
    match (
        metadata.live_descendants_unavailable,
        &metadata.live_descendants,
    ) {
        (Some(reason), _) => Some(reason),
        (None, None) => Some(LiveDescendantsUnavailable::NotChecked),
        (None, Some(_)) => None,
    }
}

pub(super) fn live_descendants_summary(metadata: &PersistedTask) -> Option<String> {
    let summary = members_summary(metadata);
    if metadata.live_descendants_unavailable != Some(LiveDescendantsUnavailable::ListingIncomplete)
        || !metadata.status.is_terminal()
    {
        return summary;
    }
    Some(match summary {
        Some(summary) => format!("{summary} {INCOMPLETE_LISTING_NOTE}"),
        None => INCOMPLETE_LISTING_NOTE.to_string(),
    })
}

fn members_summary(metadata: &PersistedTask) -> Option<String> {
    let Some(members) = metadata.live_descendants.as_deref() else {
        #[cfg(windows)]
        return (metadata.mode == BgMode::Pipes && metadata.remote.is_none()).then(|| {
            "live descendant check n/a on Windows (background tasks do not use a Job Object)"
                .to_string()
        });
        #[cfg(not(windows))]
        return None;
    };
    let total = members.len() + metadata.live_descendants_omitted;
    if total == 0 {
        return None;
    }
    if metadata.group_kill_sent {
        return Some(kill_survivors_line(
            members,
            metadata.live_descendants_omitted,
        ));
    }

    let mut counts = BTreeMap::<&str, usize>::new();
    for member in members {
        *counts.entry(member.comm.as_str()).or_default() += 1;
    }
    let mut processes = counts
        .into_iter()
        .map(|(comm, count)| {
            if count == 1 {
                comm.to_string()
            } else {
                format!("{comm} ×{count}")
            }
        })
        .collect::<Vec<_>>()
        .join(", ");
    if metadata.live_descendants_omitted > 0 {
        processes.push_str(&format!(" +{} more", metadata.live_descendants_omitted));
    }
    let workload = ["vitest", "jest", "cargo test"]
        .into_iter()
        .find(|name| metadata.command.contains(name))
        .map(|name| format!(" ({name})"))
        .unwrap_or_default();
    Some(format!(
        "{total} live descendants still running: {processes}{workload} — they keep the task's process group; bash_kill({}) stops them",
        metadata.task_id
    ))
}

/// Windows canonicalization adds a verbatim prefix, but a deleted root can
/// only supply its plain routing path. Normalize the comparison, not the
/// stored identity, without probing a directory that may no longer exist.
pub(super) fn reclaim_root_paths_match(stored: &Path, requested: &Path, windows: bool) -> bool {
    if windows {
        crate::windows_path::normalize_windows_path(stored)
            == crate::windows_path::normalize_windows_path(requested)
    } else {
        stored == requested
    }
}

pub(super) fn pending_resource_stop_reason(state: &BgTaskState) -> Option<String> {
    (state.pending_terminal_override == Some(BgTaskStatus::Failed)
        && (state.metadata.memory_policy.is_some()
            || state.metadata.status_reason.as_deref()
                == Some(super::super::buffer::OUTPUT_LIMIT_REASON)))
    .then(|| state.metadata.status_reason.clone())
    .flatten()
}

/// The result of a stop that has not looked, or could not look, for processes
/// that left the command's process group.
#[cfg(target_os = "macos")]
pub(super) const CLEANUP_UNCHECKED: super::super::process::TimeoutCleanup =
    super::super::process::TimeoutCleanup {
        incomplete: true,
        observed_survivors: 0,
    };

/// List the command's descendants while their parents still prove them.
/// `child` is the command's own process, if it is a child of this AFT that has
/// not been reaped. A command that an earlier AFT started has none, and its
/// descendants can't be proven.
#[cfg(target_os = "macos")]
fn capture_ancestry(
    metadata: &PersistedTask,
    child: Option<u32>,
) -> super::super::process::macos_ancestry::Ledger {
    let launch = metadata
        .child_pid
        .and_then(|pid| metadata.child_identity(pid));
    super::super::process::macos_ancestry::Ledger::capture(launch, child)
}

/// Whether a terminal command's exit is this kill's doing. A command that ended
/// on its own keeps what it left running, as one without a terminal does.
#[cfg(target_os = "macos")]
fn pty_kill_owns_exit(task: &BgTask) -> bool {
    let killed = task.lock_state().is_ok_and(|state| {
        matches!(&state.runtime, TaskRuntime::Pty(Some(pty)) if pty.was_killed.load(Ordering::SeqCst))
    });
    killed
        && matches!(
            read_exit_marker(&task.paths),
            Ok(None | Some(ExitMarker::Killed))
        )
}

impl BgTaskRegistry {
    #[cfg(any(test, feature = "test-support"))]
    pub fn kill_relaxed(
        &self,
        task_id: &str,
        project_root: &Path,
        storage_dir: &Path,
    ) -> Result<BgTaskSnapshot, String> {
        self.kill_relaxed_typed(task_id, project_root, storage_dir)
            .map_err(|error| error.to_string())
    }

    pub fn kill_relaxed_typed(
        &self,
        task_id: &str,
        project_root: &Path,
        storage_dir: &Path,
    ) -> Result<BgTaskSnapshot, RegistryError> {
        let task = self
            .status_relaxed_task(task_id, project_root, storage_dir, false, |metadata| {
                metadata.scope.is_none()
            })
            .ok_or_else(|| RegistryError::TaskNotFound(task_id.into()))?;
        if task
            .lock_state()
            .map_or(true, |state| state.metadata.scope.is_some())
        {
            return Err(RegistryError::TaskNotFound(task_id.into()));
        }
        self.kill_with_status_reason(task_id, &task.session_id, BgTaskStatus::Killed, None)
    }

    /// Terminate live tasks and terminal tasks' surviving process groups after
    /// subc's consecutive directory-absence scans confirm their root is absent.
    /// Root deletion is a definitive end, like scope termination: descendants
    /// must not outlive the root just because their command already completed.
    ///
    /// The absence signal intentionally cannot distinguish deletion from
    /// renaming: a task's cwd handle can follow a moved directory even while
    /// the registered path is absent. A renamed root is nevertheless a retired
    /// registry identity, so killing those tasks is accepted; operational
    /// guidance is to rename a project only after its live tasks have ended.
    pub fn kill_running_tasks_for_root(&self, project_root: &Path) -> usize {
        #[cfg(any(test, feature = "test-support"))]
        {
            self.inner
                .reclaim_kill_attempts
                .fetch_add(1, Ordering::SeqCst);
            if self.inner.reclaim_kill_noop.load(Ordering::SeqCst) {
                return 0;
            }
        }
        let canonical_root = canonicalized_path(project_root);
        let tasks = self.task_arcs();
        let targets: Vec<_> = tasks
            .into_iter()
            .filter(|task| {
                reclaim_root_paths_match(&task.project_root, &canonical_root, cfg!(windows))
            })
            .filter_map(|task| {
                let terminal_group = {
                    let state = task.lock_state().ok()?;
                    // The first sampler may still be discovering owned group
                    // members after the leader exited. Let it save identities
                    // before deciding that the task no longer owns the group.
                    if state.metadata.status.is_terminal() && state.descendant_sample_pending {
                        return None;
                    }
                    (cfg!(unix)
                        && state.metadata.status.is_terminal()
                        && state.metadata.pgid.is_some())
                    .then(|| state.metadata.clone())
                };
                if let Some(metadata) = terminal_group {
                    // Completion-time samples can outlive the processes they
                    // describe. Check saved identities before resampling: a
                    // reused group number must not authorize killing its new
                    // occupants or keep this deleted root alive.
                    let pgid = metadata.pgid.expect("terminal group has a pgid");
                    if finished_group_is_still_the_tasks(&metadata, pgid) {
                        self.sample_task_process_group(&task);
                    } else {
                        task.lock_state().ok()?.root_reclaim_group_unowned = true;
                    }
                }
                let needs_reclaim = {
                    let state = task.lock_state().ok()?;
                    BgTask::state_needs_root_reclaim(&state)
                };
                needs_reclaim.then(|| (task.task_id.clone(), task.session_id.clone()))
            })
            .collect();

        let mut killed = 0;
        for result in stop_tasks_in_parallel(targets, |(task_id, session_id)| {
            let result = self.kill_with_status_reason(
                &task_id,
                &session_id,
                BgTaskStatus::Killed,
                Some(ROOT_RECLAIMED_REASON.to_string()),
            );
            (task_id, result)
        }) {
            let (task_id, result) = result;
            match result {
                Ok(_) => killed += 1,
                Err(error) => crate::slog_warn!(
                    "failed to terminate background task {task_id} for reclaimed root {}: {error}",
                    project_root.display()
                ),
            }
        }
        killed
    }

    /// Pushes a running task's implicit default hard kill to at least `window`
    /// from now, because a delegated worker is waiting on it. Returns the
    /// task's new limit (milliseconds since it started) when it was extended.
    ///
    /// A worker's wait is capped (`bash.worker_wait_max_ms`) and the worker
    /// then waits again if it wants the result, so a long build it keeps
    /// watching would otherwise hit the 30-minute default kill, a timer the
    /// worker cannot see. Each wait therefore grants another window; once the
    /// worker stops waiting the task is killed at most `window` later, so
    /// nothing runs unbounded. Waits only renew the default timeout, and the
    /// limit only ever grows.
    ///
    /// The new limit is written to the task's record through the normal
    /// metadata write (JSON under the task's state lock like every other
    /// metadata write, the aft.db row after it is released), but only once
    /// it is [`RENEWAL_PERSIST_STEP_MS`] past the last written one, so a
    /// worker polling every second costs about one write a minute. Without
    /// the write, a restart would reload the 30-minute limit and kill a long
    /// watched build at once.
    pub fn renew_hard_kill(
        &self,
        task_id: &str,
        session_id: &str,
        window: Duration,
    ) -> Option<u64> {
        self.set_worker_wait_window(window);
        let task = self.task_for_session(task_id, session_id)?;
        if !task.hard_kill_renewable {
            return None;
        }
        // Declared before the lock so the aft.db write runs after it is released.
        let mut db = DeferredDbWrites::new(self, &task);
        let mut state = task.lock_state().ok()?;
        if state.metadata.status.is_terminal() || state.metadata.remote.is_some() {
            return None;
        }
        let wanted = task
            .time_used(&state.metadata)
            .saturating_add(window)
            .as_millis() as u64;
        let current = state.metadata.timeout_ms?;
        if wanted <= current {
            return None;
        }
        state.metadata.timeout_ms = Some(wanted);
        // Renewals below the persistence step, including failed writes, still
        // extend the in-memory deadline that a module-drain reply must name.
        task.drain_reply
            .publish_metadata(&state.metadata, task.hard_kill_renewable);
        #[cfg(unix)]
        crate::gh_shim_ticket::renew_worker_read_deadline(task_id, Instant::now() + window);
        let persisted = task.persisted_hard_kill_ms.load(Ordering::Relaxed);
        if wanted >= persisted.saturating_add(RENEWAL_PERSIST_STEP_MS) {
            state.metadata.settle_time_used();
            match self.persist_task_locked(&task, &state.metadata, &mut db) {
                Ok(()) => task.persisted_hard_kill_ms.store(wanted, Ordering::Relaxed),
                Err(error) => crate::slog_warn!(
                    "failed to persist the renewed hard kill of background task {task_id}: {error}"
                ),
            }
        }
        Some(wanted)
    }

    /// Adds time to a task owned by this session and scope, and saves the new
    /// limit before the watchdog can observe it.
    pub fn extend_hard_kill(
        &self,
        task_id: &str,
        session_id: &str,
        extra: std::num::NonZeroU64,
        scopes: &[Option<crate::db::access_grants::ScopeKey>],
    ) -> Result<u64, ExtendHardKillError> {
        if let Some(entry) = self
            .compact_task_for_session(task_id, session_id)
            .filter(|entry| scopes.contains(&entry.origin.scope_key))
        {
            return Err(if entry.remote {
                ExtendHardKillError::Remote
            } else {
                ExtendHardKillError::NotRunning
            });
        }
        let task = self
            .task_for_session(task_id, session_id)
            .filter(|task| scopes.contains(&task.scope_key))
            .ok_or(ExtendHardKillError::NotFound)?;
        let mut db = DeferredDbWrites::new(self, &task);
        let mut state = task
            .lock_state()
            .map_err(|_| ExtendHardKillError::SaveFailed)?;
        if state.metadata.remote.is_some() {
            return Err(ExtendHardKillError::Remote);
        }
        if state.metadata.status != BgTaskStatus::Running
            || state.kill_in_flight
            || task.timeout_kill_queued.load(Ordering::Acquire)
        {
            return Err(ExtendHardKillError::NotRunning);
        }
        let current = state
            .metadata
            .timeout_ms
            .ok_or(ExtendHardKillError::SaveFailed)?;
        // The SQLite mirror stores this limit as a signed integer.
        let wanted = current
            .checked_add(extra.get())
            .filter(|&value| i64::try_from(value).is_ok())
            .ok_or(ExtendHardKillError::TooLarge)?;
        #[cfg(target_os = "linux")]
        self.check_timeout_extension_backstop(&state.metadata, current, wanted)?;
        let mut metadata = state.metadata.clone();
        metadata.timeout_ms = Some(wanted);
        metadata.timeout_explicitly_extended = true;
        metadata.settle_time_used();
        if let Err(error) = self.persist_task_locked(&task, &metadata, &mut db) {
            task.drain_reply
                .publish_metadata(&state.metadata, task.hard_kill_renewable);
            crate::slog_warn!(
                "failed to save timeout extension for background task {task_id}: {error}"
            );
            return Err(ExtendHardKillError::SaveFailed);
        }
        state.metadata = metadata;
        task.persisted_hard_kill_ms.store(wanted, Ordering::Relaxed);
        Ok(wanted)
    }

    #[cfg(target_os = "linux")]
    fn check_timeout_extension_backstop(
        &self,
        metadata: &PersistedTask,
        current: u64,
        wanted: u64,
    ) -> Result<(), ExtendHardKillError> {
        use super::super::{memory_limit::MemoryPolicy, task_scope};

        let backstop = if let Some(recorded) = metadata.task_scope_runtime_ms {
            Duration::from_millis(recorded)
        } else if self.inner.task_scopes.get(&metadata.task_id).is_some()
            || metadata
                .memory_policy
                .as_ref()
                .is_some_and(|policy| policy.kind == MemoryPolicy::TASK_SCOPE_MEMORY_KIND)
            || metadata
                .child_pid
                .is_some_and(|pid| task_scope::process_in_task_scope(&metadata.task_id, pid))
        {
            // Old scoped records did not save the backstop. Explicit timeouts
            // had a fixed margin, but today's config may not match the
            // default ceiling that was in force when the scope was launched.
            if metadata.default_hard_kill {
                return Err(ExtendHardKillError::TooLarge);
            }
            task_scope::timeout_with_margin(Duration::from_millis(current))
        } else {
            return Ok(());
        };
        if task_scope::timeout_with_margin(Duration::from_millis(wanted)) > backstop {
            return Err(ExtendHardKillError::TooLarge);
        }
        Ok(())
    }

    /// Kills a task whose hard kill has come due, recording which limit
    /// killed it. A worker that only sees "timed out, exit 124" cannot tell
    /// AFT's own default limit from its command failing, and once read the
    /// kill as a failed gate and re-ran the command twice more.
    pub(crate) fn kill_for_timeout(&self, task_id: &str, session_id: &str) -> Result<(), String> {
        let reason = self.task_for_session(task_id, session_id).and_then(|task| {
            let state = task.lock_state().ok()?;
            let deadline = HardKillDeadline::from_metadata(state.metadata.timeout_ms, task.hard_kill_renewable)?;
            Some(if state.metadata.timeout_explicitly_extended {
                let limit = crate::shell_format::format_wait_limit(deadline.limit_ms);
                format!("killed by the extended timeout of {limit} (exit 124); the command itself did not fail")
            } else {
                hard_kill_reason(deadline)
            })
        });
        self.kill_with_status_reason(task_id, session_id, BgTaskStatus::TimedOut, reason)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    pub fn task_is_outside_timeout_scopes(
        &self,
        task_id: &str,
        session_id: &str,
        scopes: &[Option<crate::db::access_grants::ScopeKey>],
    ) -> bool {
        self.task_for_session(task_id, session_id)
            .is_some_and(|task| !scopes.contains(&task.scope_key))
    }

    /// The task's own kill deadline, for replies that hand the task back.
    pub fn hard_kill_deadline(&self, task_id: &str, session_id: &str) -> Option<HardKillDeadline> {
        let task = self.task_for_session(task_id, session_id)?;
        let state = task.lock_state().ok()?;
        if state.metadata.remote.is_some() {
            return None;
        }
        HardKillDeadline::reported(&state.metadata, task.hard_kill_renewable)
    }

    /// Time left until the task's own hard kill, measured the way the kill
    /// measures it so wait handoffs can avoid racing a timeout terminal.
    pub fn hard_kill_remaining(&self, task_id: &str, session_id: &str) -> Option<Duration> {
        let task = self.task_for_session(task_id, session_id)?;
        let state = task.lock_state().ok()?;
        if state.metadata.status.is_terminal() || state.metadata.remote.is_some() {
            return None;
        }
        let timeout_ms = state.metadata.timeout_ms?;
        Some(Duration::from_millis(timeout_ms).saturating_sub(task.time_used(&state.metadata)))
    }

    /// The task's hard-kill limit and the command start time that its absolute
    /// deadline is measured from.
    pub fn hard_kill_deadline_with_start(
        &self,
        task_id: &str,
        session_id: &str,
    ) -> Option<(HardKillDeadline, u64)> {
        let task = self.task_for_session(task_id, session_id)?;
        let state = task.lock_state().ok()?;
        Some((
            HardKillDeadline::reported(&state.metadata, task.hard_kill_renewable)?,
            state.metadata.started_at,
        ))
    }

    /// The task's current hard-kill limit in milliseconds since it started.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn hard_kill_limit_ms_for_test(
        &self,
        task_id: &str,
        session_id: &str,
    ) -> Option<u64> {
        let task = self.task_for_session(task_id, session_id)?;
        let state = task.lock_state().ok()?;
        state.metadata.timeout_ms
    }

    /// Replaces the task's hard-kill limit, so a test can bring the kill close
    /// without waiting out the 30-minute default.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) fn set_hard_kill_limit_ms_for_test(
        &self,
        task_id: &str,
        session_id: &str,
        limit_ms: u64,
    ) {
        let task = self
            .task_for_session(task_id, session_id)
            .expect("task for hard-kill limit");
        task.lock_state().unwrap().metadata.timeout_ms = Some(limit_ms);
    }

    #[cfg(test)]
    pub(super) fn kill_with_status(
        &self,
        task_id: &str,
        session_id: &str,
        terminal_status: BgTaskStatus,
    ) -> Result<BgTaskSnapshot, String> {
        self.kill_with_status_reason(task_id, session_id, terminal_status, None)
            .map_err(|error| error.to_string())
    }

    /// Kill a task in three steps so its state lock is never held while
    /// signals are delivered or the process group is reaped. Signaling can
    /// take seconds (a SIGTERM grace period, then `wait()` on the direct
    /// child), and `killpg` itself has been seen to sit in the kernel for over
    /// a minute. Everything that reads the task's state (status polls, the
    /// health rollup, the watchdog) would otherwise wait for all of it.
    ///
    /// 1. Under the lock: publish `Killing` and take what signaling needs
    ///    (the process group, the direct child handle).
    /// 2. Unlocked: signal, wait out the grace period, reap the child.
    /// 3. Under the lock again: publish the terminal state, unless another
    ///    path published one first. A task can exit on its own while the
    ///    signal is in flight, and the first terminal state stands.
    pub(super) fn kill_with_status_reason(
        &self,
        task_id: &str,
        session_id: &str,
        terminal_status: BgTaskStatus,
        reason: Option<String>,
    ) -> Result<BgTaskSnapshot, RegistryError> {
        self.kill_with_reply_intent(task_id, session_id, terminal_status, reason, false)
    }

    pub(super) fn kill_with_reply_intent(
        &self,
        task_id: &str,
        session_id: &str,
        terminal_status: BgTaskStatus,
        reason: Option<String>,
        reply_kill: bool,
    ) -> Result<BgTaskSnapshot, RegistryError> {
        #[cfg(feature = "test-timing-hooks")]
        let scope_diagnostic = scope_end_label(reason.as_deref()).is_some();
        #[cfg(feature = "test-timing-hooks")]
        let diagnostic_start = Instant::now();
        #[cfg(feature = "test-timing-hooks")]
        if scope_diagnostic {
            crate::slog_info!(
                "scope diagnostic phase=kill_started task={task_id} session={session_id}"
            );
        }
        let Some(task) = self.task_for_session(task_id, session_id) else {
            // Finished long ago, but its saved files are gone or damaged.
            return match self.compact_task_for_session(task_id, session_id) {
                Some(entry) => Ok(self.snapshot_without_saved_files(&entry)),
                None => Err(RegistryError::TaskNotFound(task_id.into())),
            };
        };
        // Only local piped commands can have cards. For their timeouts, decide
        // the outcome before revoking helpers: losing a helper can end the command.
        let defer_helper_stop = terminal_status == BgTaskStatus::TimedOut
            && task.lock_state().is_ok_and(|state| {
                state.metadata.mode == BgMode::Pipes && state.metadata.remote.is_none()
            });
        if !defer_helper_stop {
            task.revoke_local_secret_listeners();
            self.stop_secret_proxy(task_id);
        }
        let pending_resource_reason = task
            .lock_state()
            .ok()
            .and_then(|state| pending_resource_stop_reason(&state));
        let terminal_status = if pending_resource_reason.is_some() {
            BgTaskStatus::Failed
        } else {
            terminal_status
        };
        let reason = pending_resource_reason.or(reason);
        let mut saves = KillStateSave::default();
        let audit_reason = reason.clone();
        let kill_reason = audit_reason.as_deref().unwrap_or("kill_requested");
        let resource_kill = terminal_status == BgTaskStatus::Failed
            && reason.is_some()
            && (reason.as_deref() == Some(super::super::buffer::OUTPUT_LIMIT_REASON)
                || task
                    .lock_state()
                    .is_ok_and(|state| state.metadata.memory_policy.is_some()));
        let speech_path = self
            .inner
            .speech_db_path
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
            .or_else(|| {
                let tasks = task.paths.session_dir.parent()?;
                if tasks.file_name() != Some(std::ffi::OsStr::new("bash-tasks")) {
                    return None;
                }
                let path = tasks.parent()?.join("aft.db");
                path.is_file().then_some(path)
            });
        if let Some(path) = speech_path {
            let _ = crate::gh_shim_speech::service::revoke_at(&path, session_id, task_id);
        } else {
            let _ = crate::gh_shim_speech::service::revoke_task_records(session_id, task_id);
        }
        if task.lock_state().is_ok_and(|s| s.metadata.remote.is_some()) {
            let person_stop = person_stop_label(reason.as_deref()).is_some();
            if scope_end_label(reason.as_deref()).is_some() {
                let mut db = DeferredDbWrites::new(self, &task);
                let mut state = task
                    .lock_state()
                    .map_err(|_| "background task lock poisoned")?;
                if !state.metadata.is_terminal() {
                    state.metadata.status_reason = reason.clone();
                    saves.record(
                        &task,
                        self.persist_task_locked(&task, &state.metadata, &mut db),
                        false,
                    );
                }
            }
            if reason.as_deref() == Some(OWNER_PAUSED_REASON) {
                self.record_owner_pause_remote(&task, &mut saves)
                    .map_err(RegistryError::from)?;
                let mut snapshot =
                    self.snapshot_with_terminal_cache(&task, RUNNING_OUTPUT_PREVIEW_BYTES);
                snapshot.kill_state_warning = saves.into_warning();
                return Ok(snapshot);
            }
            return self.kill_remote_task_with_saves(
                &task,
                saves,
                reply_kill && !resource_kill,
                person_stop,
            );
        }
        let mut terminalized = false;
        let mut kill_signaled = false;
        let mut kill_reached = 0;
        // Release retained handles on every exit, after the state lock.
        let _release_handles = ReleaseIoHandlesOnExit(&task);

        // The Killing row is captured under the state lock, but its database
        // mirror must not flush until after signaling. An unrelated aft.db
        // holder must not consume the command's entire timeout budget.
        let mut killing_db = DeferredDbWrites::new(self, &task);
        // A PTY kill's evidence is gathered before the plan's lock is taken:
        // listing a process group can be slow, and status must not wait on it.
        // On macOS that evidence includes the command's descendants, because the
        // hangup can end the parents that prove them.
        #[cfg(unix)]
        let pty_target = task
            .lock_state()
            .ok()
            .and_then(|state| match &state.runtime {
                TaskRuntime::Pty(Some(pty)) => Some((
                    state.metadata.clone(),
                    !pty.exit_observed.load(Ordering::SeqCst),
                )),
                _ => None,
            });
        #[cfg(target_os = "macos")]
        let pty_ancestry = pty_target.as_ref().map(|(metadata, leader_unreaped)| {
            capture_ancestry(metadata, metadata.child_pid.filter(|_| *leader_unreaped))
        });
        #[cfg(unix)]
        let pty_evidence = pty_target.and_then(|(metadata, leader_unreaped)| {
            verified_kill::pty_evidence_before_hangup(&metadata, leader_unreaped)
        });
        #[cfg(not(unix))]
        let pty_evidence: Option<verified_kill::GroupEvidence> = None;
        let mut helper_timeout = false;
        let plan = {
            let mut state = task
                .lock_state()
                .map_err(|_| "background task lock poisoned".to_string())?;
            if state.metadata.status.is_terminal() {
                if person_stop_label(reason.as_deref()).is_some() {
                    drop(state);
                    #[cfg(unix)]
                    self.finish_door_stop(&task, kill_reason);
                    return Ok(
                        self.snapshot_with_terminal_cache(&task, RUNNING_OUTPUT_PREVIEW_BYTES)
                    );
                }
                state.pending_terminal_override = None;
                let live_count = state
                    .metadata
                    .live_descendants
                    .as_ref()
                    .map(Vec::len)
                    .unwrap_or(0)
                    + state.metadata.live_descendants_omitted;
                match state.metadata.pgid {
                    Some(pgid)
                        if cfg!(unix)
                            && finished_group_is_still_the_tasks(&state.metadata, pgid) =>
                    {
                        KillSignalPlan::TerminalSurvivors { pgid, live_count }
                    }
                    _ => KillSignalPlan::Nothing,
                }
            } else if state.kill_in_flight {
                // Another kill owns this command's outcome; it must not be
                // published over, even from an exit marker.
                KillSignalPlan::AwaitOtherKill
            } else if let Some(marker) = read_exit_marker(&task.paths)
                .ok()
                .flatten()
                .filter(|_| reason.as_deref() != Some(super::super::buffer::OUTPUT_LIMIT_REASON))
            {
                let resource_reason = pending_resource_stop_reason(&state);
                let resource_kill = resource_kill || resource_reason.is_some();
                let reason = resource_reason.or_else(|| reason.clone());
                // A cap violation is a forced stop, not a natural exit. Polling
                // for output here would reschedule the same cap kill before
                // ConPTY can close, leaving the task running indefinitely.
                #[cfg(any(windows, test, feature = "test-support"))]
                let needs_pty_drain = matches!(&state.runtime, TaskRuntime::Pty(Some(pty))
                    if pty.output_drain.is_some() && !pty.was_killed.load(Ordering::SeqCst) && !resource_kill);
                #[cfg(not(any(windows, test, feature = "test-support")))]
                let needs_pty_drain = false;
                let needs_pipe_drain = !resource_kill
                    && self
                        .inner
                        .local_secret_masks
                        .poll_pipe_drain(&task.task_id, super::super::process::TERMINATE_GRACE)
                        != PipeDrain::Complete;
                if needs_pipe_drain {
                    KillSignalPlan::DrainPipes(marker)
                } else if needs_pty_drain {
                    #[cfg(any(windows, test, feature = "test-support"))]
                    {
                        KillSignalPlan::DrainPty
                    }
                    #[cfg(not(any(windows, test, feature = "test-support")))]
                    {
                        unreachable!()
                    }
                } else {
                    // A repeated kill can observe the first kill's committed
                    // waiter result; a PTY's `killed` marker keeps its outcome,
                    // with the reason stored for it, not this kill's.
                    let committed_piped_override =
                        if state.metadata.mode == BgMode::Pipes || marker == ExitMarker::Killed {
                            state.pending_terminal_override.clone()
                        } else {
                            None
                        };
                    let terminal_reason = if resource_kill {
                        reason.clone()
                    } else if committed_piped_override.is_some() {
                        state.metadata.status_reason.clone()
                    } else if marker == ExitMarker::Killed
                        && person_stop_label(reason.as_deref()).is_none()
                    {
                        reason.clone()
                    } else {
                        None
                    };
                    state.metadata = if let Some(target_status) = committed_piped_override {
                        let mut metadata = state.metadata.clone();
                        let exit_code = terminal_exit_code_for_status(&target_status);
                        metadata.mark_terminal(target_status, exit_code, terminal_reason);
                        metadata
                    } else {
                        let mut metadata = terminal_metadata_from_marker(
                            state.metadata.clone(),
                            marker,
                            terminal_reason,
                        );
                        sandbox_refusal::record(
                            &mut metadata,
                            &state.buffer,
                            &state
                                .io_handles
                                .as_ref()
                                .map(TaskIoHandles::enforced)
                                .unwrap_or_default(),
                        );
                        metadata
                    };
                    if resource_kill {
                        state.metadata.mark_terminal(
                            BgTaskStatus::Failed,
                            Some(137),
                            reason.clone(),
                        );
                    }

                    state.pending_terminal_override = None;
                    task.mark_terminal_now(&mut state.metadata);
                    match &mut state.runtime {
                        // Exit marker already present: the child finished on its
                        // own before this kill observed it. Reap it rather than
                        // dropping the handle so it doesn't become a zombie.
                        // The active-kill branch reaps separately
                        // after signaling.
                        TaskRuntime::Piped(child_slot) => {
                            if reap_piped_child(child_slot) {
                                state.child_exit_observed = true;
                            }
                        }
                        TaskRuntime::Pty(_) => {}
                    }
                    // Move the PTY runtime out of the task while holding the lock;
                    // it is closed after the lock is released.
                    let retired_pty = match &mut state.runtime {
                        TaskRuntime::Pty(runtime) => runtime.take(),
                        TaskRuntime::Piped(_) => None,
                    };
                    state.detached = true;
                    saves.record(
                        &task,
                        self.persist_task_locked(&task, &state.metadata, &mut killing_db),
                        true,
                    );
                    terminalized = true;
                    KillSignalPlan::RetirePty(retired_pty)
                }
            } else {
                let was_already_killing = state.metadata.status == BgTaskStatus::Killing;
                if reply_kill && !was_already_killing && terminal_status == BgTaskStatus::Killed {
                    self.reserve_awaited_kill_reply(&task, &mut state);
                }
                let mut killing = state.metadata.clone();
                if !was_already_killing {
                    killing.status = BgTaskStatus::Killing;
                    if defer_helper_stop
                        && terminal_status == BgTaskStatus::TimedOut
                        && pending_resource_stop_reason(&state).is_none()
                    {
                        let proxy = self.local_secret_proxy_status(task_id);
                        let has_listeners = task
                            .local_secret_listeners
                            .lock()
                            .unwrap_or_else(|error| error.into_inner())
                            .as_ref()
                            .is_some_and(|listeners| !listeners.is_empty());
                        // The marker check let an existing exit win. From now on
                        // a command with helpers may exit because we close them.
                        killing.timeout_before_helper_stop = proxy.is_some() || has_listeners;
                        killing.timeout_waiting_on_local_approval = proxy.unwrap_or(false);
                    }
                }
                // Both plans below signal the task's whole process group, so
                // any member found afterwards survived the kill.
                killing.group_kill_sent |= matches!(
                    state.runtime,
                    TaskRuntime::Piped(_) | TaskRuntime::Pty(Some(_))
                );
                if reason.is_some() {
                    killing.status_reason = reason.clone();
                }
                if !was_already_killing || reason.is_some() {
                    saves.record(
                        &task,
                        self.persist_task_locked(&task, &killing, &mut killing_db),
                        false,
                    );
                }
                state.metadata = killing;
                helper_timeout = state.metadata.has_committed_helper_timeout();
                if resource_kill
                    || helper_timeout
                    || (!was_already_killing
                        && state.metadata.mode == BgMode::Pty
                        && matches!(
                            terminal_status,
                            BgTaskStatus::TimedOut | BgTaskStatus::Failed
                        ))
                {
                    state.pending_terminal_override = Some(terminal_status.clone());
                }

                let (pgid, child_pid) = adopted_identity::signal_targets(&state);
                let plan = match &mut state.runtime {
                    // The child handle leaves the slot for the unlocked wait.
                    // With the slot empty and the task not yet detached, the
                    // watchdog's reap pass leaves the task alone.
                    TaskRuntime::Piped(child_slot) => KillSignalPlan::Piped {
                        pgid,
                        child_pid,
                        child: child_slot.take(),
                    },
                    TaskRuntime::Pty(Some(pty)) => {
                        // ConPTY has no signals to commit at; the kill owns the exit.
                        #[cfg(windows)]
                        pty.was_killed.store(true, Ordering::SeqCst);
                        // Hang up only a leader still proven to be the task's:
                        // its pid is otherwise free for reuse. The hangup is
                        // the kill's commit point (see `was_killed`).
                        #[cfg(not(windows))]
                        if pty_evidence.as_ref().is_some_and(|e| e.leader_running()) {
                            pty.was_killed.store(true, Ordering::SeqCst);
                            log_bash_kill(task_id, pty.child_pid, pgid, kill_reason);
                            if let Err(error) = pty.killer.kill() {
                                crate::slog_warn!(
                                    "pty-kill: {task_id} ChildKiller::kill failed: {error}"
                                );
                            }
                        }
                        KillSignalPlan::Pty {
                            pid: pty.child_pid,
                            master: pty.master.take(),
                            evidence: pty_evidence,
                        }
                    }
                    TaskRuntime::Pty(None) => KillSignalPlan::Nothing,
                };
                if !matches!(plan, KillSignalPlan::Nothing) {
                    state.kill_in_flight = true;
                }
                plan
            }
        };
        let mut in_flight = verified_kill::KillInFlight::new(
            &task,
            matches!(
                plan,
                KillSignalPlan::Piped { .. } | KillSignalPlan::Pty { .. }
            ),
        );
        if defer_helper_stop {
            task.revoke_local_secret_listeners();
            self.stop_secret_proxy(task_id);
        }

        let mut scope_kill_attempted = false;
        let mut coverage_note = None;
        let mut deferred_error = None;
        let owns_command_stop = matches!(
            &plan,
            KillSignalPlan::Piped { .. } | KillSignalPlan::Pty { .. }
        );
        // A second stop answers with the outcome of the one it waited for.
        let reports_command_stop =
            owns_command_stop || matches!(&plan, KillSignalPlan::AwaitOtherKill);
        #[cfg(unix)]
        let door_stop_worker = (!matches!(&plan, KillSignalPlan::AwaitOtherKill)
            && super::program_starts::has_door_records(&task.paths))
        .then(|| {
            // End both groups together: killing the in-sandbox client first
            // can make its supervisor exit before Stop checks for root survivors.
            let registry = self.clone();
            let task = task.clone();
            let reason = kill_reason.to_owned();
            std::thread::Builder::new()
                .name("aft-door-stop".into())
                .spawn(move || registry.finish_door_stop(&task, &reason))
        });
        match plan {
            KillSignalPlan::Nothing => {}
            KillSignalPlan::DrainPipes(marker) => {
                self.finish_task_pipe_drain(&task);
                self.finalize_from_marker(&task, marker, None)?;
            }
            #[cfg(any(windows, test, feature = "test-support"))]
            KillSignalPlan::DrainPty => {
                #[cfg(windows)]
                {
                    deferred_error = self.kill_terminal_windows_job(&task, kill_reason).err();
                    scope_kill_attempted = true;
                }
                self.poll_task(&task)?;
            }
            KillSignalPlan::RetirePty(runtime) => {
                if let Some(mut runtime) = runtime {
                    close_pty_master(runtime.master.take());
                }
            }
            KillSignalPlan::AwaitOtherKill => {
                // The kill in flight owns the scope too.
                #[cfg(test)]
                wait_on_kill_signal_gate_for_test(&format!("{task_id}:awaiting-other-kill"));
                self.await_kill_in_flight(&task);
                scope_kill_attempted = true;
            }
            KillSignalPlan::TerminalSurvivors { pgid, live_count } => {
                kill_reached = live_count;
                log_bash_kill(task_id, None, Some(pgid), kill_reason);
                match self.terminate_terminal_survivors(&task, pgid, kill_reason) {
                    Ok(outcome) => (kill_signaled, coverage_note) = outcome,
                    Err(error) => deferred_error = Some(error),
                }
            }
            KillSignalPlan::Piped {
                pgid,
                child_pid,
                mut child,
            } => {
                #[cfg(any(test, feature = "test-support"))]
                wait_on_kill_signal_gate_for_test(&task.task_id);
                #[cfg(target_os = "macos")]
                let ancestry = {
                    let metadata = task
                        .lock_state()
                        .map_err(|_| "background task lock poisoned".to_string())?
                        .metadata
                        .clone();
                    capture_ancestry(&metadata, child.as_ref().map(|child| child.id()))
                };
                // A command may have finished after Killing was published but
                // before any signal was delivered. Its own marker wins even
                // when no status reader has published the terminal state yet.
                // Unless closing the helper committed a timeout, the kill only
                // commits right before its first signal.
                let mut natural_exit_before_signal = None;
                let mut committed = false;
                #[cfg(target_os = "macos")]
                let mut may_stop_escaped = false;
                let mut commit = || {
                    committed = true;
                    if let Ok(mut state) = task.lock_state() {
                        let marker = read_exit_marker(&task.paths);
                        #[cfg(target_os = "macos")]
                        let marker_readable = marker.is_ok();
                        let marker = marker.ok().flatten();
                        natural_exit_before_signal = marker.filter(|marker| {
                            !resource_kill && matches!(marker, ExitMarker::Code(_))
                        });
                        if (natural_exit_before_signal.is_none() || helper_timeout)
                            && !state.metadata.status.is_terminal()
                        {
                            // Serialize the signal decision with marker finalization.
                            // A later numeric marker can be the waiter's report of
                            // this kill, not an independent natural completion.
                            if pending_resource_stop_reason(&state).is_none() {
                                state.pending_terminal_override = Some(terminal_status.clone());
                            }
                            #[cfg(target_os = "macos")]
                            {
                                may_stop_escaped = marker_readable;
                                // While there is more to end or check than the
                                // group, the watchdog leaves the outcome to this
                                // kill. Otherwise it may publish it at once.
                                if terminal_status == BgTaskStatus::TimedOut
                                    || ancestry.needs_more_than_group(pgid)
                                {
                                    state.metadata.timeout_cleanup = Some(CLEANUP_UNCHECKED);
                                }
                            }
                        }
                    }
                    #[cfg(any(test, feature = "test-support"))]
                    wait_on_kill_signal_gate_for_test(&format!("{}:committed", task.task_id));
                };
                #[cfg(feature = "test-timing-hooks")]
                if scope_diagnostic {
                    crate::slog_info!("scope diagnostic phase=signal_started task={task_id} child_pid={child_pid:?} elapsed_ms={}", diagnostic_start.elapsed().as_millis());
                }
                let (scope_result, note) = self.signal_live_piped_kill(
                    &task,
                    pgid,
                    child_pid,
                    kill_reason,
                    child.as_mut(),
                    &mut commit,
                );
                coverage_note = note;
                scope_kill_attempted = true;
                #[cfg(test)]
                wait_on_kill_signal_gate_for_test(&format!("{}:signalled", task.task_id));
                // With nothing sent, any numeric marker is the command's own.
                if !committed {
                    natural_exit_before_signal = read_exit_marker(&task.paths)
                        .ok()
                        .flatten()
                        .filter(|marker| !resource_kill && matches!(marker, ExitMarker::Code(_)));
                }
                #[cfg(target_os = "macos")]
                let escaped_signal_sent = may_stop_escaped
                    && pgid
                        .filter(|group| *group > 0)
                        .is_some_and(|group| ancestry.stop_escaped(group));
                #[cfg(target_os = "macos")]
                if escaped_signal_sent {
                    coverage_note = verified_kill::without_outside_group_note(coverage_note);
                }
                #[cfg(feature = "test-timing-hooks")]
                if scope_diagnostic {
                    crate::slog_info!(
                        "scope diagnostic phase=signal_returned task={task_id} elapsed_ms={}",
                        diagnostic_start.elapsed().as_millis()
                    );
                }
                let child_exit_observed = verified_kill::reap_within(&mut child);
                let helper_exit_observed = helper_timeout
                    && (child_exit_observed
                        || matches!(read_exit_marker(&task.paths), Ok(Some(ExitMarker::Code(_)))));
                #[cfg(unix)]
                let sudo_refusal = child_pid.and_then(crate::local_secret::sudo::finish_capture);
                let (pipe_drain, output_withheld) = self.finish_task_pipe_drain(&task);
                #[cfg(feature = "test-timing-hooks")]
                if scope_diagnostic {
                    crate::slog_info!("scope diagnostic phase=child_reaped task={task_id} observed={child_exit_observed} natural_marker={natural_exit_before_signal:?} elapsed_ms={}", diagnostic_start.elapsed().as_millis());
                }
                settle_killed_process_group(&task.task_id, pgid);
                #[cfg(target_os = "macos")]
                let cleanup = ancestry.observe(escaped_signal_sent, &task.task_id);

                let mut db = DeferredDbWrites::new(self, &task);
                let mut state = task
                    .lock_state()
                    .map_err(|_| "background task lock poisoned".to_string())?;
                // A wrapper that outlived the reap wait goes back to its slot,
                // where the watchdog's reap pass collects it later.
                if let (Some(child), TaskRuntime::Piped(slot)) = (child, &mut state.runtime) {
                    *slot = Some(child);
                }
                state.kill_in_flight = false;
                state.child_exit_observed |= child_exit_observed;
                state.metadata.output_withheld |= output_withheld;
                #[cfg(unix)]
                if let Some(refusal) = sudo_refusal {
                    state.metadata.sudo_refusal = Some(refusal);
                }
                if state.metadata.execution_mode.as_deref() == Some("host_sudo") {
                    if let Some(note) =
                        child_pid.and_then(crate::local_secret::sudo::root_left_running)
                    {
                        state.metadata.sudo_refusal = Some(note);
                    }
                }
                task.kill_settled.notify_all();
                // A terminal state published while the signal was in flight
                // (the task's own exit marker, read by the watchdog) stands.
                if !state.metadata.status.is_terminal() {
                    state.detached = true;
                    #[cfg(target_os = "macos")]
                    {
                        state.metadata.timeout_cleanup = None;
                    }
                    let resource_reason = pending_resource_stop_reason(&state);
                    let resource_kill = resource_kill || resource_reason.is_some();
                    let reason = resource_reason.or(reason);
                    let terminal_status = if resource_kill {
                        BgTaskStatus::Failed
                    } else {
                        terminal_status
                    };

                    let unconfirmed = verified_kill::unconfirmed_kill_reason(
                        &scope_result,
                        coverage_note.as_deref(),
                    )
                    .or_else(|| {
                        (state.metadata.execution_mode.as_deref() == Some("host_sudo")
                            && !child_exit_observed
                            && matches!(state.runtime, TaskRuntime::Piped(Some(_))))
                        .then(|| "Task outcome is unknown: sudo did not confirm exit.".to_owned())
                    })
                    .filter(|_| {
                        !helper_exit_observed
                            && (scope_result.is_err() || natural_exit_before_signal.is_none())
                    });
                    if let Some(unconfirmed) = unconfirmed {
                        kill_state::mark_piped_kill_unconfirmed(
                            &mut state.metadata,
                            reason.as_deref(),
                            unconfirmed,
                        );
                    } else if let Some(marker) =
                        natural_exit_before_signal.filter(|_| !resource_kill && !helper_timeout)
                    {
                        let gap = pipe_drain.gap();
                        let mut metadata = terminal_metadata_from_marker(
                            state.metadata.clone(),
                            marker,
                            gap.map(str::to_owned),
                        );
                        sandbox_refusal::record(
                            &mut metadata,
                            &state.buffer,
                            &state
                                .io_handles
                                .as_ref()
                                .map(TaskIoHandles::enforced)
                                .unwrap_or_default(),
                        );
                        state.metadata = metadata;
                        state.metadata.output_incomplete |= gap.is_some();
                    } else {
                        if helper_timeout {
                            state.metadata.output_incomplete |= pipe_drain.gap().is_some();
                        }
                        let marker_written = if let Some(handles) = state.io_handles.as_mut() {
                            match handles.write(TaskArtifact::Exit, b"killed") {
                                Ok(()) => Ok(()),
                                Err(error)
                                    if error.kind() == std::io::ErrorKind::Interrupted
                                        && error.to_string().contains(
                                            super::super::persistence::ARTIFACT_CONCURRENTLY_REPLACED,
                                        ) =>
                                {
                                    // The child's own temp+rename exit write landed
                                    // between wait() and this write, leaving the
                                    // retained handle at zero links (Windows). The
                                    // replacement is the child's real exit marker;
                                    // re-open by path and keep whichever is there.
                                    write_kill_marker_if_absent(&task.paths).map_err(|e| {
                                        format!("failed to write kill marker after replace: {e}")
                                    })
                                }
                                Err(error) => {
                                    Err(format!("failed to write retained kill marker: {error}"))
                                }
                            }
                        } else {
                            write_kill_marker_if_absent(&task.paths)
                                .map_err(|e| format!("failed to write kill marker: {e}"))
                        };
                        // The process group has already been terminated, so a
                        // failed marker write must not leave the task in
                        // `killing`: nothing would ever finish it. End it with
                        // a reason that names the failed write instead.
                        let terminal_reason = match marker_written {
                            Ok(()) => reason.clone(),
                            Err(error) => {
                                crate::slog_warn!(
                                "background task {task_id} was terminated but its exit marker could not be written: {error}"
                            );
                                kill_outcome_reason(
                                    reason.as_deref(),
                                    kill_marker_failure_reason(reason.as_deref(), &error),
                                )
                            }
                        };

                        let exit_code = forced_terminal_exit_code(&terminal_status, resource_kill);
                        state
                            .metadata
                            .mark_terminal(terminal_status, exit_code, terminal_reason);
                        #[cfg(target_os = "macos")]
                        {
                            state.metadata.timeout_cleanup = Some(cleanup);
                        }
                    }

                    state.pending_terminal_override = None;
                    task.mark_terminal_now(&mut state.metadata);
                    saves.record(
                        &task,
                        self.persist_task_locked(&task, &state.metadata, &mut db),
                        true,
                    );
                    terminalized = true;
                }
                // The watchdog published this kill's outcome because only the
                // group had to be ended, but something in it is still running.
                // The completion notice is only queued below, so it carries this.
                #[cfg(target_os = "macos")]
                if !terminalized && may_stop_escaped && cleanup.is_unconfirmed() {
                    state.metadata.timeout_cleanup = Some(cleanup);
                    saves.record(
                        &task,
                        self.persist_task_locked(&task, &state.metadata, &mut db),
                        true,
                    );
                }
            }
            KillSignalPlan::Pty {
                pid,
                master,
                mut evidence,
            } => {
                #[cfg(windows)]
                log_bash_kill(task_id, pid, None, kill_reason);
                if let Some(pid) = pid {
                    coverage_note = self.signal_live_pty_kill(&task, pid, &mut evidence);
                }
                #[cfg(target_os = "macos")]
                let ancestry = pty_ancestry.filter(|_| pty_kill_owns_exit(&task));
                #[cfg(target_os = "macos")]
                let escaped_signal_sent = ancestry
                    .as_ref()
                    .zip(pid.and_then(|pid| i32::try_from(pid).ok()))
                    .is_some_and(|(ancestry, group)| ancestry.stop_escaped(group));
                #[cfg(target_os = "macos")]
                if escaped_signal_sent {
                    coverage_note = verified_kill::without_outside_group_note(coverage_note);
                }
                #[cfg(windows)]
                if task.windows_job.is_none() {
                    // For a task without a job, kill the root by handle only
                    // after taskkill has had a chance to find descendants.
                    let mut state = task
                        .lock_state()
                        .map_err(|_| "background task lock poisoned".to_string())?;
                    if let TaskRuntime::Pty(Some(pty)) = &mut state.runtime {
                        let _ = pty.killer.kill();
                    }
                }
                settle_killed_process_group(&task.task_id, pid.map(|pid| pid as i32));
                close_pty_master(master);
                // Saved with the exit, which waits for this kill to finish.
                #[cfg(target_os = "macos")]
                if let Some(ancestry) = ancestry {
                    let cleanup = ancestry.observe(escaped_signal_sent, &task.task_id);
                    if let Ok(mut state) = task.lock_state() {
                        state.metadata.timeout_cleanup = Some(cleanup);
                    }
                }
                #[cfg(windows)]
                let scope_result = Ok(());
                #[cfg(not(windows))]
                let scope_result = self.end_pty_scope(&task, evidence.as_ref(), kill_reason);
                scope_kill_attempted = true;
                let unconfirmed =
                    verified_kill::unconfirmed_kill_reason(&scope_result, coverage_note.as_deref());
                terminalized = self.finish_pty_kill(
                    &task,
                    terminal_status,
                    reason,
                    resource_kill,
                    unconfirmed.clone(),
                    &mut saves,
                )?;
                // Wait, bounded, for the leader's exit; one that outlived
                // every signal of an unconfirmed kill is never seen to exit.
                #[cfg(unix)]
                if !terminalized {
                    terminalized =
                        self.settle_pty_kill(&task, unconfirmed.is_some(), &mut saves)?;
                }
                // Finalization waited for this kill's outcome; publish it now if
                // the command has already exited.
                #[cfg(unix)]
                verified_kill::poll_as_kill(self, &task);
            }
        }
        #[cfg(unix)]
        if let Some(worker) = door_stop_worker {
            let door_stop = worker
                .ok()
                .and_then(|worker| worker.join().ok())
                .unwrap_or_else(|| self.finish_door_stop(&task, kill_reason));
            kill_signaled |= door_stop.signalled;
            coverage_note = verified_kill::join_kill_warnings(coverage_note, door_stop.warning);
        }
        in_flight.finish();

        if !scope_kill_attempted {
            if let Err(error) = self.kill_task_scope_with_reason(&task.task_id, kill_reason) {
                deferred_error.get_or_insert(error);
            }
        }
        if terminalized {
            #[cfg(any(test, feature = "test-support"))]
            wait_on_kill_signal_gate_for_test(&format!("{task_id}:terminal-published"));
            self.post_terminal_transition_with_token_policy(
                &task,
                true,
                CompletionTokenPolicy::Skip,
            )?;
        } else {
            self.check_group_after_kill(&task);
        }
        let mut snapshot = self.snapshot_with_terminal_cache(&task, RUNNING_OUTPUT_PREVIEW_BYTES);
        if snapshot.info.status.is_terminal() {
            // Another publisher may have set the terminal state without yet
            // queuing its notification, or deferred it for descendant sampling.
            // A terminal kill reply must not outrun the session's completion.
            // Removing a project root also kills surviving descendants of
            // already-completed commands; skip statistics even when their
            // terminal status stays Completed or Failed.
            self.finish_terminal_transition(&task, true, CompletionTokenPolicy::Skip)?;
            self.inner.terminal_transition.notify_waiters();
            aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
        }
        snapshot.kill_signaled = kill_signaled;
        if owns_command_stop && snapshot.info.status == BgTaskStatus::Killed {
            snapshot.stop_evidence = Some(SessionStopOutcome::Stopped);
        }
        snapshot.kill_reached = kill_reached;
        snapshot.kill_state_warning =
            verified_kill::join_kill_warnings(saves.into_warning(), coverage_note);
        if reports_command_stop {
            snapshot.kill_state_warning = verified_kill::join_kill_warnings(
                snapshot.kill_state_warning.take(),
                snapshot.timeout_cleanup_warning().map(str::to_owned),
            );
        }
        #[cfg(feature = "test-timing-hooks")]
        if scope_diagnostic {
            crate::slog_info!(
                "scope diagnostic phase=terminal_snapshot task={task_id} status={:?} elapsed_ms={}",
                snapshot.info.status,
                diagnostic_start.elapsed().as_millis()
            );
        }
        // The completion is posted above even when a scope could not be ended.
        match deferred_error {
            Some(error) => Err(error.into()),
            None => Ok(snapshot),
        }
    }

    /// Check the process group of a task whose terminal state was published by
    /// someone else while this kill was in flight. That publisher saw the kill
    /// still running and skipped the check, which would leave the task without
    /// a list of what survived the kill. Does nothing once a check has started.
    fn check_group_after_kill(&self, task: &Arc<BgTask>) {
        let due = task.lock_state().ok().is_some_and(|mut state| {
            let due = state.metadata.status.is_terminal()
                && !state.kill_in_flight
                && !state.descendant_sampling_started
                && (state.metadata.mode == BgMode::Pipes || state.metadata.group_kill_sent);
            if due {
                state.descendant_sampling_started = true;
                state.descendant_sample_pending = true;
            }
            due
        });
        if due {
            #[cfg(test)]
            wait_on_group_sample_gate_for_test(&task.task_id);
            let _ = self.sample_task_process_group(task);
        }
    }

    /// Wait, without holding the task's state lock, for a kill that another
    /// caller has in flight, so this caller also answers with the outcome.
    /// Bounded by the longest a kill should take; past that the caller
    /// answers with whatever state the task is in.
    fn await_kill_in_flight(&self, task: &Arc<BgTask>) {
        let _ = task.wait_for_kill_settled(KILL_IN_FLIGHT_WAIT);
    }
}
