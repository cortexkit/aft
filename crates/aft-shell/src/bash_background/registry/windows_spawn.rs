use super::super::{commit_spawn_receipt, spawn_receipt_committed, BashShell, HardKill, TaskSlot};
use super::*;

impl BgTaskRegistry {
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
        mut env: HashMap<String, String>,
        hard_kill: HardKill,
        memory_limit_mib: Option<u64>,
        storage_dir: PathBuf,
        slot: TaskSlot,
        notify_on_completion: bool,
        compressed: bool,
        project_root: Option<PathBuf>,
        _linux_scope: bool,
    ) -> Result<String, RegistryError> {
        let canonical_project_root =
            canonicalized_path(project_root.as_deref().unwrap_or(&workdir));
        self.start_watchdog();

        let _admission = self.background_admission_guard(slot);
        self.check_background_slot_typed(slot, &session_id)?;

        let timeout_ms = Some(hard_kill.limit().as_millis() as u64);
        let task_layout = allocate_task_layout(&storage_dir, &session_id)
            .map_err(|error| format!("failed to create background task layout: {error}"))?;
        let layout_cleanup = UncommittedLayout::new(&task_layout);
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
        metadata.default_hard_kill = hard_kill.renewable();
        let completion_secrets = crate::sandbox_spawn::completion_secrets(&spawn_plan, &env);
        metadata.completion_has_env_secrets = Some(!completion_secrets.values.is_empty());
        metadata.completion_has_non_ticket_env_secrets =
            Some(completion_secrets.has_non_ticket_secrets);
        metadata.completion_ticket_digest = completion_secrets.ticket_digest.clone();
        attach_sandbox_metadata(&mut metadata, &spawn_plan);
        let mut memory_monitor = if metadata.sandbox_native {
            // The MXC owner joins its own commit-limited job before spawning
            // the guest. The daemon neither attaches it nor queries job peaks.
            metadata.sandbox_temp_dir = Some(paths.io_dir.join("mxc-temp"));
            metadata.memory_policy = memory_limit_mib.filter(|&mib| mib != 0).map(|mib| {
                super::super::memory_limit::MemoryPolicy {
                    mib,
                    kind: "Windows job-object memory limit".to_owned(),
                    cgroup: None,
                }
            });
            None
        } else {
            let monitor = Self::prepare_memory_limit(memory_limit_mib, &task_id)?;
            metadata.memory_policy = monitor.as_ref().map(|monitor| monitor.policy.clone());
            monitor
        };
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
        self.dual_write_task(&paths, &metadata);

        let mut child = match spawn_detached_child(
            &spawn_plan,
            command,
            shell,
            &shell_path,
            &paths,
            &workdir,
            &env,
            &mut io_handles,
            false,
            memory_limit_mib,
            None,
        ) {
            Ok(child) => child,
            Err(error) => {
                crate::slog_warn!("failed to spawn background bash task {task_id}: {error}");
                if spawn_receipt_committed() {
                    metadata.notify_on_completion = true;
                    metadata.mark_terminal(BgTaskStatus::Failed, None, Some(error.clone()));
                    let _ = self.persist_task(&paths, &metadata);
                    self.record_live_delivery_session(&metadata.session_id);
                    self.enqueue_completion_if_needed(&metadata, Some(&paths), true);
                } else {
                    let _ = delete_task_bundle(&paths);
                }
                return Err(error.into());
            }
        };

        let child_pid = child.id();
        child.declare_agent();
        if let Some(monitor) = &mut memory_monitor {
            if let Err(error) = monitor.attach(child_pid) {
                log_bash_kill(
                    &task_id,
                    Some(child_pid),
                    None,
                    "spawn_memory_attach_failed",
                );
                let _ = child.kill();
                let _ = child.wait();
                self.fail_memory_spawn(&mut metadata, &paths, &error, canonical_project_root);
                return Err(error.into());
            }
        }
        use std::io::Write;
        let released = if let SpawnPlan::WindowsHost(invocation) = &spawn_plan {
            child
                .stdin
                .take()
                .ok_or_else(|| std::io::Error::other("missing approved host supervisor pipe"))
                .and_then(|pipe| invocation.send(pipe, &paths.exit, &env))
                .map_err(|error| {
                    crate::slog_warn!("could not send approved host payload: {error}");
                    crate::sandbox_spawn::sandbox_escape::UNAVAILABLE.to_owned()
                })
        } else if memory_monitor.is_some() {
            if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(b"aft-memory-ready\n")
                    .map_err(|error| error.to_string())
            } else {
                crate::windows_shell::release_memory_file_gate(&paths.exit)
            }
        } else {
            Ok(())
        };
        if let Err(error) = released {
            if let Some(monitor) = &mut memory_monitor {
                monitor.terminate();
            }
            log_bash_kill(&task_id, Some(child_pid), None, "spawn_memory_gate_failed");
            let _ = child.kill();
            let _ = child.wait();
            self.fail_memory_spawn(&mut metadata, &paths, &error, canonical_project_root);
            return Err(error.into());
        }
        if let Some(monitor) = memory_monitor {
            metadata.memory_policy = Some(monitor.policy.clone());
            self.inner
                .memory_monitors
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(task_id.clone(), monitor);
        }
        log_bash_spawn(&task_id, child_pid, &session_id, &spawn_log_root, command);
        metadata.status = BgTaskStatus::Running;
        metadata.child_pid = Some(child_pid);
        metadata.pgid = None;
        if let Err(error) = self.persist_task(&paths, &metadata) {
            crate::slog_warn!(
                "running bash task {task_id} persistence failed; retaining live task: {error}"
            );
        }

        let task = Arc::new(BgTask {
            start_view: Mutex::new(None),
            #[cfg(unix)]
            provider_preflight: Mutex::new(None),
            changed_files: crate::bash_changed_files::current(),
            completion_secrets: Mutex::new(Some(completion_secrets.values)),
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
            terminal_notification_routed: Mutex::new(false),
            notice_registry: Mutex::new(None),
            exit_marker_probe: Mutex::new(Default::default()),
            #[cfg(unix)]
            adopted_exit: Mutex::new(Default::default()),
            terminal_persist_dirty: AtomicBool::new(false),
            timeout_kill_queued: AtomicBool::new(false),
            kill_settled: std::sync::Condvar::new(),
            descendant_sample_saved: std::sync::Condvar::new(),
            #[cfg(unix)]
            remote_cancel_notify: tokio::sync::Notify::new(),
            #[cfg(unix)]
            local_capture_command: Default::default(),
            #[cfg(unix)]
            runon_copy_overlaps: Mutex::default(),
            remote_launch_ready: AtomicBool::new(false),
            runon_launch_state: Mutex::new(None),
            #[cfg(unix)]
            remote_worker_running: AtomicBool::new(false),
            terminal_render: Mutex::new(()),
            state: Mutex::new(BgTaskState {
                remote_admission_note: None,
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
                root_reclaim_group_unowned: false,
                kill_in_flight: false,
                buffer: BgBuffer::registered(&paths, BgMode::Pipes),
                terminal_output_cache: None,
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
        self.inner
            .cleanup_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(task_id.clone());
        self.inner
            .watchdog_tasks
            .lock()
            .map_err(|_| "background watchdog lock poisoned")?
            .insert(task_id.clone(), task);

        Ok(task_id)
    }
}
