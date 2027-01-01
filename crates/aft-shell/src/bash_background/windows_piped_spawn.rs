use super::super::{
    commit_spawn_receipt, memory_limit::windows::Job, BashShell, HardKill, TaskSlot,
};
use super::*;

fn resume_suspended_child(pid: u32) -> Result<(), String> {
    use std::io;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Thread32First, Thread32Next, TH32CS_SNAPTHREAD, THREADENTRY32,
    };
    use windows_sys::Win32::System::Threading::{
        GetProcessIdOfThread, OpenThread, ResumeThread, THREAD_QUERY_LIMITED_INFORMATION,
        THREAD_SUSPEND_RESUME,
    };

    // Command returns the process handle, not the primary thread handle.
    // Before the new process has run any code it still has only that thread.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return Err(format!(
                "snapshot suspended Windows thread: {}",
                io::Error::last_os_error()
            ));
        }
        let snapshot = OwnedHandle::from_raw_handle(snapshot);
        let mut entry = THREADENTRY32 {
            dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
            ..Default::default()
        };
        let mut found = Thread32First(snapshot.as_raw_handle(), &mut entry);
        while found != 0 {
            if entry.th32OwnerProcessID == pid {
                let thread = OpenThread(
                    THREAD_QUERY_LIMITED_INFORMATION | THREAD_SUSPEND_RESUME,
                    0,
                    entry.th32ThreadID,
                );
                if thread.is_null() {
                    return Err(format!(
                        "open suspended Windows thread: {}",
                        io::Error::last_os_error()
                    ));
                }
                let thread = OwnedHandle::from_raw_handle(thread);
                if GetProcessIdOfThread(thread.as_raw_handle()) != pid {
                    return Err("suspended Windows thread no longer belongs to the task".into());
                }
                return match ResumeThread(thread.as_raw_handle()) {
                    1 => Ok(()),
                    u32::MAX => Err(format!(
                        "resume suspended Windows thread: {}",
                        io::Error::last_os_error()
                    )),
                    count => Err(format!("unexpected Windows thread suspend count: {count}")),
                };
            }
            entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
            found = Thread32Next(snapshot.as_raw_handle(), &mut entry);
        }
    }
    Err("suspended Windows task thread not found".into())
}

fn release_piped_child(
    child: &mut Child,
    plan: &SpawnPlan,
    paths: &TaskPaths,
    env: &HashMap<String, String>,
    suspended: bool,
) -> Result<(), String> {
    if let SpawnPlan::WindowsHost(invocation) = plan {
        // The supervisor cannot start the payload until it receives the
        // verified invocation. For capped tasks, send it only after job setup.
        child
            .stdin
            .take()
            .ok_or_else(|| std::io::Error::other("missing approved host supervisor pipe"))
            .and_then(|pipe| invocation.send(pipe, &paths.exit, env))
            .map_err(|error| {
                tracing::warn!(error = %error, "could not send the approved host shell payload");
                crate::sandbox_spawn::sandbox_escape::UNAVAILABLE.to_owned()
            })
    } else if suspended {
        resume_suspended_child(child.id())
    } else {
        Ok(())
    }
}

impl BgTaskRegistry {
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        &self,
        spawn_plan: SpawnPlan,
        command: &str,
        session_id: String,
        workdir: PathBuf,
        env: HashMap<String, String>,
        hard_kill: HardKill,
        memory_limit_mib: Option<u64>,
        storage_dir: PathBuf,
        max_running: usize,
        notify_on_completion: bool,
        compressed: bool,
        project_root: Option<PathBuf>,
    ) -> Result<String, String> {
        self.spawn_with_shell(
            spawn_plan,
            command,
            BashShell::Bash,
            PathBuf::from("cmd.exe"),
            session_id,
            workdir,
            env,
            hard_kill,
            memory_limit_mib,
            storage_dir,
            max_running,
            notify_on_completion,
            compressed,
            project_root,
        )
    }

    /// Spawns a background launch: refused when `max_running` background
    /// tasks already run in this registry. See [`Self::spawn_with_shell_in_slot`].
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_shell(
        &self,
        spawn_plan: SpawnPlan,
        command: &str,
        shell: BashShell,
        shell_path: PathBuf,
        session_id: String,
        workdir: PathBuf,
        env: HashMap<String, String>,
        hard_kill: HardKill,
        memory_limit_mib: Option<u64>,
        storage_dir: PathBuf,
        max_running: usize,
        notify_on_completion: bool,
        compressed: bool,
        project_root: Option<PathBuf>,
    ) -> Result<String, String> {
        self.spawn_with_shell_in_slot(
            spawn_plan,
            command,
            shell,
            shell_path,
            session_id,
            workdir,
            env,
            hard_kill,
            memory_limit_mib,
            storage_dir,
            TaskSlot::Background { max: max_running },
            notify_on_completion,
            compressed,
            project_root,
        )
    }

    /// Spawns a piped task. A [`TaskSlot::Foreground`] command always
    /// starts; a background launch is refused when its slots are all taken.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_with_shell_in_slot_typed(
        &self,
        spawn_plan: SpawnPlan,
        command: &str,
        shell: BashShell,
        shell_path: PathBuf,
        session_id: String,
        workdir: PathBuf,
        env: HashMap<String, String>,
        hard_kill: HardKill,
        memory_limit_mib: Option<u64>,
        storage_dir: PathBuf,
        slot: TaskSlot,
        notify_on_completion: bool,
        compressed: bool,
        project_root: Option<PathBuf>,
        linux_scope: bool,
    ) -> Result<String, RegistryError> {
        self.spawn_with_shell_and_layout(
            spawn_plan,
            command,
            shell,
            shell_path,
            session_id,
            workdir,
            env,
            hard_kill,
            memory_limit_mib,
            storage_dir,
            slot,
            notify_on_completion,
            compressed,
            project_root,
            linux_scope,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(in crate::bash_background) fn spawn_with_shell_and_layout(
        &self,
        mut spawn_plan: SpawnPlan,
        command: &str,
        shell: BashShell,
        shell_path: PathBuf,
        session_id: String,
        workdir: PathBuf,
        mut env: HashMap<String, String>,
        hard_kill: HardKill,
        memory_limit_mib: Option<u64>,
        storage_dir: PathBuf,
        slot: TaskSlot,
        notify_on_completion: bool,
        compressed: bool,
        project_root: Option<PathBuf>,
        _linux_scope: bool,
        prepared: Option<ResolvedTask>,
    ) -> Result<String, RegistryError> {
        let prepared_cleanup = prepared.as_ref().map(UncommittedLayout::new);
        let canonical_project_root =
            canonicalized_path(project_root.as_deref().unwrap_or(&workdir));
        self.start_watchdog();

        let _admission = self.background_admission_guard(slot);
        self.check_background_slot_typed(slot, &session_id)?;

        let timeout_ms = Some(hard_kill.limit().as_millis() as u64);
        let _ = prepared_cleanup.map(UncommittedLayout::disarm);
        let task_layout = match prepared {
            Some(task) => task,
            None => allocate_task_layout(&storage_dir, &session_id)
                .map_err(|error| format!("failed to create background task layout: {error}"))?,
        };
        let layout_cleanup = UncommittedLayout::new(&task_layout);
        let local_proxy = super::super::secrets::prepare_local(
            &mut spawn_plan,
            &task_layout,
            command,
            &env,
            &workdir,
        )?;
        let mut secret_launch =
            SecretLaunchGuard::new(self, &task_layout.paths.task_id, local_proxy.clone());
        crate::pinned_executable::retain_task_environment(&task_layout.paths.io_dir, &mut env)
            .map_err(|error| format!("failed to retain task startup image: {error}"))?;
        let task_id = task_layout.paths.task_id.clone();
        let paths = task_layout.paths.clone();
        let spawn_log_root = project_root.as_deref().unwrap_or(&workdir).to_path_buf();

        let mut metadata = PersistedTask::starting(
            task_id.clone(),
            session_id.clone(),
            command.to_string(),
            workdir.clone(),
            project_root.clone(),
            timeout_ms,
            notify_on_completion,
            compressed,
        );
        metadata.harness = metadata.harness.or_else(|| self.fallback_db_harness());
        metadata.secret_helpers = secret_launch.helpers();
        metadata.default_hard_kill = hard_kill.renewable();
        let completion_secrets = crate::sandbox_spawn::completion_secrets(&spawn_plan, &env);
        metadata.completion_has_env_secrets = Some(!completion_secrets.values.is_empty());
        metadata.completion_has_non_ticket_env_secrets =
            Some(completion_secrets.has_non_ticket_secrets);
        metadata.completion_ticket_digest = completion_secrets.ticket_digest.clone();
        attach_sandbox_metadata(&mut metadata, &spawn_plan);
        self.note_closed_logins(
            &mut metadata,
            &spawn_plan,
            &env,
            shell.is_powershell(),
            None,
        );
        let local_secret_job = local_proxy
            .as_ref()
            .map(|_| crate::local_secret::windows_job::WindowsJob::new().map(Arc::new))
            .transpose()
            .map_err(|error| format!("failed to create call Job: {error}"))?;
        metadata.launch_owner = ProcessIdentity::of(std::process::id());
        let mut windows_job = if metadata.sandbox_native {
            // MXC puts its own owner and guest in a commit-limited job. The
            // registry records the policy but must not attach a second job.
            metadata.sandbox_temp_dir = Some(paths.io_dir.join("mxc-temp"));
            metadata.memory_policy = memory_limit_mib
                .filter(|&mib| mib != 0)
                .map(super::super::memory_limit::Monitor::windows_policy);
            None
        } else {
            Job::prepare_suspended(memory_limit_mib, &task_id)?
        };
        metadata.windows_job = windows_job.is_some();
        // A local secret launch stays suspended until its proxy is registered
        // against the call's Job, as a memory-limited launch does for its job.
        let suspended = (windows_job.is_some() || local_secret_job.is_some())
            && !matches!(&spawn_plan, SpawnPlan::WindowsHost(_));
        if let Err(error) = write_task_at(&task_layout, &metadata) {
            let _ = delete_resolved_task(&task_layout);
            return Err(format!("failed to persist background task metadata: {error}").into());
        }
        let mut io_handles = TaskIoHandles::create(&task_layout, BgMode::Pipes, false)
            .map_err(|error| format!("failed to pre-open task output handles: {error}"))?;
        write_unenforced_sandbox_warning(&spawn_plan, &io_handles, TaskArtifact::Stderr)?;

        // Commit point; see the Unix `spawn_with_shell`.
        if let Err(error) = commit_spawn_receipt(&task_id) {
            let _ = delete_resolved_task(&task_layout);
            return Err(RegistryError::StartupDeadline(error));
        }
        layout_cleanup.disarm();
        self.record_start(&mut metadata, &paths, &canonical_project_root)?;

        // The command can edit the checkout as soon as it runs, so a build job
        // must see it from here. An early return drops this and ends that.
        let local_capture_command = if slot.holds_slot() {
            std::sync::OnceLock::new()
        } else {
            std::sync::OnceLock::from(runon_capture::LocalCommand::start_before_task(
                &task_id,
                metadata.harness.clone(),
                &session_id,
                crate::bash_changed_files::current(),
                &workdir,
                command,
                shell,
            ))
        };
        let settings_watch = aft_base::settings_notes::take_command();
        if let Some(watch) = &settings_watch {
            watch.starts();
        }
        let mut child = match spawn_detached_child(
            &spawn_plan,
            command,
            shell,
            &shell_path,
            &paths,
            &workdir,
            &env,
            &mut io_handles,
            self.inner
                .local_secret_scrubbing
                .load(Ordering::Acquire)
                .then_some(&*self.inner.local_secret_masks),
            &session_id,
            false,
            suspended,
            windows_job.is_some() && memory_limit_mib.is_some_and(|mib| mib != 0),
            memory_limit_mib,
            None,
            local_secret_job.as_deref(),
            local_proxy.as_ref(),
        ) {
            Ok(child) => child,
            Err(error) => {
                tracing::warn!(task_id = %task_id, error = %error, "failed to spawn a background bash task");
                let error = super::super::start_error::text(error, !slot.holds_slot());
                metadata.command_not_started = true;
                let error = self.finish_local_launch_failure(
                    &mut metadata,
                    &paths,
                    canonical_project_root,
                    &error,
                    &completion_secrets.values,
                );
                return Err(error.into());
            }
        };

        let child_pid = child.id();
        let mut payload_may_have_run =
            !suspended && !matches!(&spawn_plan, SpawnPlan::WindowsHost(_));
        if payload_may_have_run {
            super::super::note_command_started();
        }
        child.declare_agent();
        if let (Some(runtime), Some(job)) = (local_proxy, &local_secret_job) {
            if let Err(error) =
                self.register_secret_proxy(runtime, &task_id, child_pid, job.clone())
            {
                let _ = child.kill();
                let _ = child.wait();
                metadata.command_not_started = !payload_may_have_run;
                let error = self.finish_local_launch_failure(
                    &mut metadata,
                    &paths,
                    canonical_project_root,
                    &error,
                    &completion_secrets.values,
                );
                return Err(error.into());
            }
            #[cfg(any(test, feature = "test-support"))]
            super::super::secrets::windows_test_support::run_before_release(child_pid, job);
        }
        // A bot write counts only from the running process that this launch is
        // tied to, so tie it before the command may start.
        let mut release = |metadata: &PersistedTask, child: &mut _| {
            crate::gh_shim_ticket::seal_spawn(metadata);
            if let Some(watch) = settings_watch.as_ref().filter(|_| suspended) {
                watch.starts();
            }
            payload_may_have_run = true;
            release_piped_child(child, &spawn_plan, &paths, &env, suspended)?;
            // For a host escape the supervisor owns the command after handoff.
            // It creates the shell afterwards; failure appears in the task result.
            super::super::note_command_started();
            Ok(())
        };
        let released = if windows_job.is_some() {
            // Kill-on-close only protects the root after assignment. Rust's
            // std::process::Command cannot assign the root atomically at creation,
            // so a crash between spawn and assignment can still strand it.
            Job::attach_pending(&mut windows_job, &task_id, child_pid)
                .and_then(|()| {
                    #[cfg(test)]
                    super::windows_job_tests::pause_piped_launch("before-persist", &paths, &child);
                    self.persist_windows_launch(
                        &mut metadata,
                        &paths,
                        windows_job.is_some(),
                        child_pid,
                        memory_limit_mib,
                    )
                })
                .and_then(|()| {
                    #[cfg(test)]
                    super::windows_job_tests::pause_piped_launch("after-persist", &paths, &child);
                    release(&metadata, &mut child)
                })
                .and_then(|()| {
                    if let Some(job) = &windows_job {
                        // Replay may adopt the root only after the payload is released.
                        // Keep kill-on-close armed until that state is durable.
                        metadata.status = BgTaskStatus::Running;
                        metadata.restart_time_used();
                        self.persist_task(&paths, &metadata)
                            .map_err(|error| error.to_string())?;
                        #[cfg(test)]
                        super::windows_job_tests::pause_piped_launch(
                            "before-handoff",
                            &paths,
                            &child,
                        );
                        job.finish_suspended_setup(&child).map_err(|error| {
                            crate::slog_warn!(
                                "could not hand off Windows bash task {task_id}: {error}"
                            );
                            "spawn aborted".to_string()
                        })?;
                    }
                    Ok(())
                })
        } else {
            metadata.child_pid = Some(child_pid);
            metadata.record_child_identity(child_pid);
            release(&metadata, &mut child)
        };
        if let Err(error) = released {
            self.stop_secret_proxy(&task_id);
            log_bash_kill(&task_id, Some(child_pid), None, "spawn_memory_gate_failed");
            if let Some(job) = &windows_job {
                let _ = job.terminate();
            }
            let _ = child.kill();
            let _ = child.wait();
            metadata.command_not_started = !payload_may_have_run;
            let error = self.finish_local_launch_failure(
                &mut metadata,
                &paths,
                canonical_project_root,
                &error,
                &completion_secrets.values,
            );
            return Err(error.into());
        }
        if let Some(monitor) =
            scope_spawn::windows_memory_monitor(memory_limit_mib, windows_job.as_ref())
        {
            self.inner
                .memory_monitors
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(task_id.clone(), monitor);
        }
        log_bash_spawn(&task_id, child_pid, &session_id, &spawn_log_root, command);
        if metadata.status == BgTaskStatus::Starting {
            metadata.status = BgTaskStatus::Running;
            metadata.restart_time_used();
            if let Err(error) = self.persist_task(&paths, &metadata) {
                crate::slog_warn!(
                    "running bash task {task_id} persistence failed; retaining live task: {error}"
                );
            }
        }

        let task = Arc::new(BgTask {
            local_secret_job: Mutex::new(local_secret_job),
            local_secret_job_released: std::sync::Condvar::new(),
            local_secret_listeners: Mutex::new(Some(Vec::new())),
            windows_job,
            start_view: Mutex::new(None),
            changed_files: crate::bash_changed_files::current(),
            settings_watch,
            completion_secrets: Mutex::new(Some(completion_secrets.values)),
            launched_here: AtomicBool::new(true),
            db_write_order: DbWriteOrder::for_task(&session_id, &task_id),
            shell_output: Default::default(),
            db_harness: metadata.harness.clone(),
            launching_identity: metadata.launching_identity.clone(),
            scope_key: metadata
                .lifecycle_scope()
                .map(task_records::ScopeKey::from_stamp),
            task_id: task_id.clone(),
            session_id,
            paths: paths.clone(),
            artifact_root: canonical_artifact_root(&paths),
            project_root: canonical_project_root,
            recorded_started_at: metadata.started_at,
            started: Instant::now(),
            terminal_reader_done: Arc::new(AtomicBool::new(true)),
            holds_background_slot: AtomicBool::new(slot.holds_slot()),
            hard_kill_renewable: hard_kill.renewable(),
            drain_reply: self.new_drain_reply_cache(&metadata, hard_kill.renewable()),
            persisted_hard_kill_ms: AtomicU64::new(timeout_ms.unwrap_or(0)),
            last_reminder_at: Mutex::new(None),
            terminal_at: Mutex::new(None),
            terminal_published: AtomicBool::new(false),
            terminal_image_cleaned: AtomicBool::new(false),
            terminal_notification: Mutex::default(),
            terminal_notification_sent: Default::default(),
            notice_registry: Mutex::new(None),
            exit_marker_probe: Mutex::new(Default::default()),
            poll_artifacts: Default::default(),
            terminal_persist_dirty: AtomicBool::new(false),
            timeout_kill_queued: AtomicBool::new(false),
            kill_settled: std::sync::Condvar::new(),
            descendant_sample_saved: std::sync::Condvar::new(),
            remote_cancel_notify: tokio::sync::Notify::new(),
            remote_control: Default::default(),
            person_stopped: Default::default(),
            local_capture_command,
            runon_copy_overlaps: Mutex::default(),
            staged_probe: Mutex::default(),
            earlier_step_calls: Default::default(),
            remote_launch_ready: AtomicBool::new(false),
            runon_launch_state: Mutex::new(None),
            remote_worker_running: AtomicBool::new(false),
            terminal_render: Mutex::new(false),
            terminal_render_ready: Default::default(),
            state: Mutex::new(BgTaskState {
                remote_admission_progress: None,
                temp_cleanup: None,
                temp_cleanup_retry: Default::default(),
                removed_temp_dir: None,
                scratch_released: false,
                awaited_runtime: awaited_work::Runtime::spawning(&metadata),
                metadata,
                runtime: TaskRuntime::Piped(Some(child)),
                io_handles: Some(io_handles),
                detached: false,
                child_exit_observed: false,
                descendant_sampling_started: false,
                descendant_sample_pending: false,
                launcher_stays: false,
                launch_failure_written: false,
                root_reclaim_group_unowned: false,
                kill_in_flight: false,
                program_door_wait: None,
                buffer: BgBuffer::registered(&paths, BgMode::Pipes),
                display_text_cache: Default::default(),
                terminal_output_cache: None,
                agent_terminal_preview: None,
                terminal_output_revision: 0,
                terminal_output_cache_bytes: 0,
                pending_terminal_override: None,
            }),
        });

        self.record_live_delivery_session(&task.session_id);
        self.remember_session_harness(&task);
        self.inner
            .tasks
            .lock()
            .map_err(|_| "background task registry lock poisoned".to_string())?
            .insert(task_id.clone(), Arc::clone(&task));
        aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
        #[cfg(any(test, feature = "test-support"))]
        self.wait_before_watchdog_registration_for_test(&task_id);
        self.inner
            .cleanup_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(task_id.clone());
        self.enter_watchdog(&task)?;
        super::super::hard_kill_timer::arm(self, &task);

        secret_launch.commit();
        Ok(task_id)
    }
}
