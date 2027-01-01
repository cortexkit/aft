use super::*;

pub struct BgTask {
    pub(super) local_secret_listeners: Mutex<Option<Vec<crate::local_secret::helper::Listener>>>,
    #[cfg(windows)]
    pub(super) local_secret_job: Mutex<Option<Arc<crate::local_secret::windows_job::WindowsJob>>>,
    #[cfg(windows)]
    pub(super) local_secret_job_released: std::sync::Condvar,
    // Keep the job's name and accounting alive even if its root exits first.
    #[cfg(windows)]
    pub(super) windows_job: Option<Arc<super::super::memory_limit::windows::Job>>,
    pub(super) start_view: Mutex<Option<crate::gh_shim_speech::start_view::StartView>>,
    #[cfg(unix)]
    pub(super) provider_preflight: Mutex<Option<Arc<crate::shell_env_provider::PreflightLayout>>>,
    pub(super) changed_files: Option<Arc<crate::bash_changed_files::Capture>>,
    /// Set while a command runs that names the CortexKit settings folder.
    pub(super) settings_watch: Option<aft_base::settings_notes::CommandWatch>,
    #[cfg(target_os = "linux")]
    pub(super) control_rollback: Mutex<Option<super::super::control_rollback::PendingCapture>>,
    /// Absent after replay: secret values must never be persisted or recovered
    /// from payload files. Completion notices withhold output when this is absent.
    pub(super) completion_secrets: Mutex<Option<crate::log_redact::SecretValues>>,
    /// Whether this process launched the command, rather than taking it over
    /// from its saved record.
    pub(super) launched_here: AtomicBool,
    pub(crate) task_id: String,
    pub(crate) session_id: String,
    pub(super) launching_identity: Option<super::super::TaskIdentity>,
    /// Scope key captured from the lifecycle stamp when the task is published.
    pub(super) scope_key: Option<task_records::ScopeKey>,
    pub(crate) paths: TaskPaths,
    pub(super) artifact_root: PathBuf,
    /// Canonical root identity captured at registration and retained on deletion.
    /// Reclaim probes compare it without filesystem calls on the frame loop.
    pub(super) project_root: PathBuf,
    pub(crate) started: Instant,
    pub(super) recorded_started_at: u64,
    /// Whether this task holds one of the project root's background slots
    /// (`max_background_bash_tasks`): true for a background or PTY launch and
    /// for a task reloaded after a restart, false for a foreground command
    /// while its caller waits on it. Promotion sets it (see
    /// [`super::super::TaskSlot::Foreground`]).
    pub(super) holds_background_slot: AtomicBool,
    /// Completion of the PTY reader thread, which owns an output-file handle
    /// independently of `PtyRuntime` while it drains the pseudoterminal. Piped
    /// and replayed tasks have no reader and start complete.
    pub(super) terminal_reader_done: Arc<AtomicBool>,
    /// Whether a delegated worker's wait may push this task's hard kill later
    /// ([`BgTaskRegistry::renew_hard_kill`]): true only for the implicit
    /// default kill, which the task's record carries (`default_hard_kill`) so
    /// a task reloaded after a restart stays renewable.
    pub(super) hard_kill_renewable: bool,
    /// The hard-kill limit last written to the task's record, so renewals
    /// write it at most about once a minute (see [`RENEWAL_PERSIST_STEP_MS`]).
    pub(super) persisted_hard_kill_ms: AtomicU64,
    pub(crate) last_reminder_at: Mutex<Option<Instant>>,
    pub(crate) terminal_at: Mutex<Option<Instant>>,
    /// Mirrors the terminal transition for push dispatch, which cannot take
    /// the task-state lock. Retention still uses the timestamp above.
    pub(super) terminal_published: AtomicBool,
    /// Terminal launcher images cannot be created again. Once removal or an
    /// absent image is confirmed, later cleanup passes need no task/IO probes.
    pub(super) terminal_image_cleaned: AtomicBool,
    /// Serialize terminal notification routing. Take this before task state or
    /// the completion queue, and release it before I/O or sending frames.
    pub(super) terminal_notification: Mutex<TerminalNotification>,
    /// Lets a racing terminal watch wait without pinning the publication lock.
    pub(super) terminal_notification_sent: std::sync::Condvar,
    /// The project registry whose sessions receive this task's completion
    /// and cancelled-call notices, when the task is shared between registries
    /// (see `SavedRemoteTaskClaim`): the first registry that is not a
    /// `bash.kill_scope` recovery registry to restore or register it. `None`
    /// for a task only one registry holds; that registry publishes its notices.
    pub(super) notice_registry: Mutex<Option<std::sync::Weak<RegistryInner>>>,
    /// Lets the watchdog's per-tick exit-marker check skip the full marker
    /// read while the marker is still the empty file it found last time.
    pub(super) exit_marker_probe: Mutex<super::super::persistence::ExitMarkerProbe>,
    pub(super) poll_artifacts: poll_artifacts::TaskPollObservations,
    #[cfg(unix)]
    pub(super) adopted_exit: Mutex<super::super::exit_observer::AdoptedExit>,
    pub(crate) state: Mutex<BgTaskState>,
    /// The remote worker has observed a stream record or settled a submission
    /// failure. Kept in memory: launch callers need this only in this process.
    pub(crate) remote_launch_ready: AtomicBool,
    /// Launch-only projection, published while state is locked but read without
    /// that lock. Reply deadlines must not confuse a queued state read with a
    /// runner that has not accepted the job.
    pub(super) runon_launch_state: Mutex<Option<CachedRunonLaunchState>>,
    /// A remote worker thread is running for this task. At most one may run
    /// per task: `start_remote_worker` claims this flag before spawning one,
    /// and the worker clears it as its last step.
    pub(crate) remote_worker_running: AtomicBool,
    pub(super) drain_reply: BashDrainReplyCache,
    /// Cache construction is serialized independently of task state: renderers
    /// can read artifacts and invoke callbacks without holding the state lock.
    pub(super) terminal_render: Mutex<bool>,
    pub(super) terminal_render_ready: std::sync::Condvar,
    /// Notified, with `state` locked, when a kill clears
    /// `BgTaskState::kill_in_flight`. Readers that must answer with a settled
    /// status wait on it instead of holding `state` across the kill.
    pub(super) terminal_persist_dirty: AtomicBool,
    pub(crate) timeout_kill_queued: AtomicBool,
    pub(super) kill_settled: std::sync::Condvar,
    /// Notified when the first process-group check saves its result.
    pub(super) descendant_sample_saved: std::sync::Condvar,
    pub(super) remote_cancel_notify: tokio::sync::Notify,
    /// Wakes the remote output loop when the task's cancel or stop state changes.
    pub(super) remote_control: remote::stream_wait::ControlChanges,
    pub(super) person_stopped: AtomicBool,
    pub(super) local_capture_command: std::sync::OnceLock<runon_capture::LocalCommand>,
    pub(super) runon_copy_overlaps: Mutex<runon_capture::Overlaps>,
    pub(super) staged_probe: Mutex<Option<std::sync::mpsc::Receiver<bool>>>,
    /// Earlier calls of this build-server job's model step that it did not
    /// wait out, so its copy of the checkout may miss their changes.
    pub(super) earlier_step_calls:
        std::sync::OnceLock<Vec<Arc<crate::bash_background::EarlierStepCall>>>,
    /// Harness namespace the task's aft.db row is keyed under: the harness of
    /// the route that started it (or of the row it was replayed from). The
    /// root context is shared by routes from several harnesses, so this can
    /// differ from the registry's current `db_harness`.
    pub(super) db_harness: Option<String>,
    /// Orders this task's aft.db row writes, which happen after `state` is
    /// released; see [`DbWriteOrder`]. Shared by every `BgTask` for the same
    /// session and task id in the process.
    pub(super) db_write_order: Arc<DbWriteOrder>,
    /// The watchdog's last stamps of this task's output files and a counter
    /// it advances when they change (see `note_shell_output`).
    pub(super) shell_output: Mutex<shell_registry::ShellOutputWatch>,
}

impl BgTask {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn person_stopped(&self) -> bool {
        self.person_stopped.load(Ordering::Acquire)
    }

    pub(super) fn set_completion_secrets(
        &self,
        metadata: &mut PersistedTask,
        secrets: crate::sandbox_spawn::CompletionSecrets,
    ) {
        metadata.completion_has_env_secrets = Some(!secrets.values.is_empty());
        metadata.completion_has_non_ticket_env_secrets = Some(secrets.has_non_ticket_secrets);
        metadata.completion_ticket_digest = secrets.ticket_digest;
        *self
            .completion_secrets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(secrets.values);
        self.launched_here.store(true, Ordering::Release);
    }

    pub(super) fn set_remote_completion_environment(
        &self,
        metadata: &mut PersistedTask,
        environment: &std::collections::BTreeMap<String, String>,
    ) {
        let values = crate::log_redact::SecretValues::from_environment(
            environment
                .iter()
                .map(|(key, value)| (key.as_ref(), value.as_ref())),
        );
        // The remote request filter removes the GitHub credential in AFT_GH_SHIM_TICKET.
        self.set_completion_secrets(
            metadata,
            crate::sandbox_spawn::CompletionSecrets {
                has_non_ticket_secrets: !values.is_empty(),
                ticket_digest: None,
                values,
            },
        );
    }

    pub(super) fn has_live_windows_job(&self) -> bool {
        #[cfg(windows)]
        if let Some(job) = &self.windows_job {
            return !matches!(job.active_processes(), Ok(0));
        }
        false
    }

    /// Whether a record of the end still lacks the note that this process,
    /// which launched the command, saw it.
    pub(super) fn owes_end_note(&self, metadata: &PersistedTask) -> bool {
        metadata.is_terminal()
            && !metadata.launcher_saw_end
            && self.launched_here.load(Ordering::Acquire)
    }

    pub(super) fn mark_terminal_now(&self, metadata: &mut PersistedTask) {
        self.revoke_local_secret_listeners();
        metadata.launcher_saw_end |= self.owes_end_note(metadata);
        #[cfg(windows)]
        if let Some(job) = self
            .local_secret_job
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .as_ref()
        {
            job.revoke();
        }
        self.poll_artifacts.clear_preview();
        self.finish_local_capture_command();
        if let Ok(mut terminal_at) = self.terminal_at.lock() {
            terminal_at.get_or_insert_with(Instant::now);
        }
        // Before anybody learns of the end and changes the files again.
        self.finish_settings_watch(metadata);
        crate::bash_background::closed_login::drop_program_floor(metadata);
        self.terminal_published.store(true, Ordering::Release);
        self.remote_control.command_ended(&metadata.status);
    }

    pub(super) fn finish_settings_watch(&self, metadata: &mut PersistedTask) {
        // A worker's command can write a project settings file that AFT rolls
        // back. Compare the settings only once, after that rollback settles.
        #[cfg(target_os = "linux")]
        if metadata.control_rollback.is_some() {
            return;
        }
        if self
            .settings_watch
            .as_ref()
            .is_some_and(|watch| watch.ended())
        {
            metadata.settings_protection_notice = true;
            self.terminal_persist_dirty.store(true, Ordering::SeqCst);
        }
    }
}

pub enum TaskRuntime {
    Piped(Option<Child>),
    Pty(Option<PtyRuntime>),
}

#[derive(Default)]
pub(super) struct TerminalNotification {
    pub(super) routed: bool,
    pub(super) inline_watchers: usize,
    pub(super) deferred_notice: Option<(bool, CompletionTokenPolicy)>,
    /// The normal publisher claimed the push and has not left its callback.
    pub(super) sending_normal_push: bool,
    /// A late watch owns terminal delivery even after its scan clears the
    /// in-memory watch. This is not a delivery acknowledgement.
    pub(super) watch_took_over: bool,
    pub(super) conflict_hint_shown: bool,
}

pub struct BgTaskState {
    pub(super) awaited_runtime: awaited_work::Runtime,
    pub(super) program_door_wait: Option<ProgramDoorWait>,
    pub(crate) metadata: PersistedTask,
    pub(super) display_text_cache: std::cell::RefCell<Option<Box<CachedTaskDisplayText>>>,
    /// Latest pre-acceptance progress. Only queue timing is saved in metadata.
    pub(crate) remote_admission_progress: Option<remote::RemoteAdmissionProgress>,
    /// The path stays in persisted metadata until this worker result succeeds,
    /// so a crash or a full queue leaves enough information for the stale sweep.
    pub(super) temp_cleanup: Option<crossbeam_channel::Receiver<std::io::Result<()>>>,
    /// Spaces out removal attempts after this task's scratch removal failed.
    pub(super) temp_cleanup_retry: super::super::temp_cleanup::RetryBackoff,
    /// The scratch directory this task used, kept in memory after cleanup has
    /// deleted it and cleared `metadata.sandbox_temp_dir`. A later read of a
    /// path inside it by the same session can then fail as not-found instead
    /// of asking for permission to read a file that no longer exists.
    pub(crate) removed_temp_dir: Option<PathBuf>,
    /// Delete the scratch directory without waiting for its retention time:
    /// the retention sweep found it due, the session's scope ended, or the
    /// task record is being pruned. In memory only; a restart re-derives the
    /// time from the persisted `metadata.sandbox_temp_delete_at`.
    pub(super) scratch_released: bool,
    pub(crate) runtime: TaskRuntime,
    /// Pinned task-io directory and original O_EXCL output handles retained for
    /// the process lifetime. Daemon writes never reopen child-writable names.
    pub(crate) io_handles: Option<TaskIoHandles>,
    pub(crate) detached: bool,
    /// True once an owned child handle has observed the direct child's exit
    /// via `try_wait()` or `wait()`. Used by the two-pass watchdog to skip the racy
    /// `is_process_alive(child_pid)` probe on the second pass — we already
    /// have authoritative evidence that the child is dead, no need to
    /// re-verify via PID liveness which is unreliable on Windows where
    /// PIDs can be recycled within seconds.
    ///
    /// Remains `false` on replay-restored tasks (those have a `child_pid`
    /// but never observed exit via this process's `try_wait()`), so those
    /// continue to fall through to the `is_process_alive` probe path.
    pub(crate) child_exit_observed: bool,
    /// Prevent duplicate completion delivery while the post-exit process-group
    /// sample is waiting for its grace period.
    pub(crate) descendant_sampling_started: bool,
    /// The first check of the process group has started but its result is
    /// not saved yet. Set together with `descendant_sampling_started`, so a
    /// publisher that skips sampling because it has started waits for this to
    /// clear (see `finish_terminal_transition`) instead of sending a notice
    /// built before any check.
    pub(crate) descendant_sample_pending: bool,
    /// A part of the sandbox launcher stays in the command's process group while a
    /// program that the command left behind runs. In memory only: after a restart, a
    /// check counts that part as one more process of the command.
    pub(super) launcher_stays: bool,
    /// The launch reply that carried this task's failure was written, so the
    /// caller has the result. The saved `completion_delivered` cannot say that:
    /// a foreground task has it set from the start. In memory only, because
    /// only a promotion running after that reply reads it, and no promotion of
    /// the same call outlives the process.
    pub(super) launch_failure_written: bool,
    /// Reclamation found no saved process identity still in the terminal
    /// task's group. A stale descendant list, or a reused group number, must
    /// not retain the deleted root. Rechecked after a registry restart.
    pub(super) root_reclaim_group_unowned: bool,
    /// True while a kill has released this lock to signal and reap the
    /// process group. That kill owns the terminal transition until it clears
    /// the flag: the watchdog must not declare the task dead without an exit
    /// marker, and a second kill waits for the first rather than signaling
    /// again.
    pub(crate) kill_in_flight: bool,
    pub(crate) buffer: BgBuffer,
    pub(super) terminal_output_cache: Option<TerminalOutputCache>,
    pub(super) agent_terminal_preview: Option<(String, bool)>,
    pub(super) terminal_output_revision: u64,
    // The terminal render is immutable until invalidated. Keep its payload
    // total outside the render so the estimate's existing size formula stays
    // unchanged and health does not scan retained recovery lines every tick.
    pub(super) terminal_output_cache_bytes: u64,
    /// PTY timeout intent, a known memory stop, or a piped kill's committed
    /// outcome after observing no natural marker before the signal decision.
    pub(crate) pending_terminal_override: Option<BgTaskStatus>,
}

pub(super) struct CachedTaskDisplayText {
    pub(super) secret_generation: Option<u64>,
    pub(super) ticket_digest: Option<String>,
    pub(super) text: (Option<String>, Option<String>),
}
