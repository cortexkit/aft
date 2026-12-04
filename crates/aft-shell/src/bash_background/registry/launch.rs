//! Background pipe and PTY launch, including platform-specific wrappers.

use super::*;

pub(super) struct UncommittedLayout<'a> {
    task: &'a ResolvedTask,
    armed: bool,
}

impl<'a> UncommittedLayout<'a> {
    pub(super) fn new(task: &'a ResolvedTask) -> Self {
        Self { task, armed: true }
    }

    pub(super) fn disarm(mut self) {
        // Once a receipt/record commits, status must retain even a failed
        // launch. Later failure handling owns that record, not this guard.
        self.armed = false;
    }
}

impl Drop for UncommittedLayout<'_> {
    fn drop(&mut self) {
        if self.armed {
            let _ = delete_resolved_task(self.task);
        }
    }
}

thread_local! {
    pub(super) static LEDGER_SPAWN: std::cell::RefCell<Option<crate::db::call_ledger::Key>> = const { std::cell::RefCell::new(None) };
    static SCOPE_SPAWN: std::cell::RefCell<Option<subc_protocol::scope::ScopeStamp>> = const { std::cell::RefCell::new(None) };
}

/// Carry the shell task's daemon-authenticated scope identity separately
/// from tool arguments, so the caller cannot invent or change its owner.
pub fn with_scope_spawn<T>(
    scope: Option<subc_protocol::scope::ScopeStamp>,
    run: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<subc_protocol::scope::ScopeStamp>);
    impl Drop for Restore {
        fn drop(&mut self) {
            SCOPE_SPAWN.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(SCOPE_SPAWN.with(|slot| slot.replace(scope)));
    run()
}

pub fn scope_for_spawn() -> Option<subc_protocol::scope::ScopeStamp> {
    SCOPE_SPAWN.with(|slot| slot.borrow().clone())
}

/// The registry's first task write runs synchronously during dispatch. Carry
/// its durable admission identity without putting host data in tool arguments.
pub fn with_ledger_spawn<T>(
    key: Option<crate::db::call_ledger::Key>,
    run: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<crate::db::call_ledger::Key>);
    impl Drop for Restore {
        fn drop(&mut self) {
            LEDGER_SPAWN.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(LEDGER_SPAWN.with(|slot| slot.replace(key)));
    run()
}

pub(super) fn log_bash_spawn(task_id: &str, pid: u32, session: &str, root: &Path, command: &str) {
    // Mask before shortening: a credential cut by the length limit would no
    // longer match its pattern.
    let command: String = crate::log_redact::redact_command(command)
        .chars()
        .take(200)
        .map(|character| match character {
            '\n' | '\r' => ' ',
            other => other,
        })
        .collect();
    let line = format!(
        "bash spawned task={task_id} pid={pid} session={session} root={} cmd={command}",
        root.display()
    );
    crate::slog_info!("{line}");
}

#[cfg(unix)]
pub(super) fn should_capture_pipeline_status(
    spawn_plan: &SpawnPlan,
    has_pipeline: bool,
    shell: &Path,
) -> bool {
    if spawn_plan.is_native_launcher() {
        // Preserve the existing native-launcher capture policy; this transport
        // change does not expand which spawn plans collect pipeline statuses.
        return false;
    }
    has_pipeline && super::super::process::pipeline_shell_kind(shell).is_some()
}

pub(super) fn attach_sandbox_metadata(metadata: &mut PersistedTask, spawn_plan: &SpawnPlan) {
    metadata.sandbox_native = spawn_plan.is_native_launcher();
    metadata.sandbox_temp_dir = spawn_plan.temp_dir().map(Path::to_path_buf);
}

pub(super) fn write_unenforced_sandbox_warning(
    plan: &SpawnPlan,
    handles: &TaskIoHandles,
    artifact: TaskArtifact,
) -> Result<(), String> {
    let warning = match plan {
        SpawnPlan::RelaxedUnenforced => "sandbox: profile=relaxed unenforced=[all filesystem read/write denies,operator gh fence: unenforced] (Windows has no native sandbox backend; command runs with full user rights)\n",
        SpawnPlan::Unsandboxed if crate::sandbox_spawn::worker_jail_active() => "sandbox: profile=off unenforced=[operator gh fence: unenforced (no OS sandbox)]\n",
        _ => return Ok(()),
    };
    // Write before the child starts, using the same capture handle offset so
    // both pipes and PTYs retain the warning alongside the command's output.
    handles
        .clone_file(artifact)
        .and_then(|mut file| file.write_all(warning.as_bytes()))
        .map_err(|error| format!("failed to report unenforced sandbox denies: {error}"))
}

#[cfg(unix)]
pub(crate) fn resolve_posix_shell() -> PathBuf {
    static POSIX_SHELL: OnceLock<PathBuf> = OnceLock::new();
    POSIX_SHELL
        .get_or_init(|| {
            std::env::var_os("BASH")
                .filter(|value| !value.is_empty())
                .map(PathBuf::from)
                .filter(|path| path.exists())
                .or_else(|| which::which("bash").ok())
                .or_else(|| which::which("zsh").ok())
                .unwrap_or_else(|| PathBuf::from("/bin/sh"))
        })
        .clone()
}

#[cfg(windows)]
pub(super) fn detached_shell_command_for(
    shell: crate::windows_shell::WindowsShell,
    command: &str,
    exit_path: &Path,
    paths: &TaskPaths,
    creation_flags: u32,
    memory_gated: bool,
    workdir: &Path,
    environment: &HashMap<String, String>,
) -> Result<(Command, Option<(String, String)>, bool), String> {
    use crate::windows_shell::WindowsShell;
    // User command text stays in a private file. Only generated loader text
    // and paths are transported to the shell and its exit-status waiter.
    let wrapper_ext = match shell {
        WindowsShell::Pwsh | WindowsShell::Powershell => "ps1",
        WindowsShell::Cmd => "bat",
        // POSIX shells (git-bash etc.) execute the wrapper through `-c`,
        // so the file extension is purely cosmetic; `.sh` matches what an
        // operator would expect when grepping the spill directory.
        WindowsShell::Posix(_) => "sh",
    };
    let wrapper_path = paths.dir.join(format!(
        "{}.{}",
        paths
            .json
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("wrapper"),
        wrapper_ext
    ));
    let wrapper_body = if memory_gated {
        shell.memory_gated_wrapper_bytes(command, exit_path)
    } else {
        shell.wrapper_script_bytes(command, exit_path)
    };
    crate::private_storage::write(&wrapper_path, wrapper_body)
        .map_err(|e| format!("failed to write background bash wrapper script: {e}"))?;

    let mut cmd = Command::new(shell.binary().as_ref());
    match shell {
        WindowsShell::Pwsh | WindowsShell::Powershell => {
            cmd.args(["-NoLogo", "-ExecutionPolicy", "Bypass"]);
            cmd.args(shell.wrapper_file_args(&wrapper_path));
        }
        WindowsShell::Cmd => {
            // `cmd /D /C "<bat-file-path>"` — invoking a .bat
            // file via /C is well-defined; the file's contents are
            // read line-by-line by cmd's batch processor, NOT
            // re-interpreted by the /C parser. This avoids the
            // "filename syntax incorrect" errors that came from
            // having complex compound commands on the cmd line.
            cmd.args(["/D", "/C"]);
            cmd.arg(&wrapper_path);
        }
        WindowsShell::Posix(_) => {
            // git-bash and other POSIX shells run the wrapper script with
            // `<binary> <wrapper-path>` (the wrapper is just a shell
            // script). No special flags needed — the `trap` and atomic
            // exit-marker rename in `wrapper_script` are POSIX-standard.
            cmd.arg(&wrapper_path);
        }
    }

    let mut waiter_environment = None;
    let mut memory_file_gate = shell.uses_memory_file_gate();
    if matches!(shell, WindowsShell::Pwsh | WindowsShell::Powershell) {
        let args = cmd.get_args().map(OsString::from).collect::<Vec<_>>();
        if let Some(waiter) = super::super::windows_waiter::wrap(
            cmd.get_program(),
            &args,
            paths,
            workdir,
            environment,
            false,
            memory_gated,
        )
        .map_err(|error| format!("failed to prepare PowerShell waiter: {error}"))?
        {
            cmd = Command::new(waiter.program);
            cmd.args(waiter.args);
            waiter_environment = Some(waiter.environment);
            // The cmd root blocks on stdin before creating PowerShell. Attach
            // the Job Object to that root before the parent releases the gate.
            memory_file_gate = false;
            if memory_gated {
                shell
                    .write_wrapper(command, exit_path, &wrapper_path)
                    .map_err(|error| format!("failed to write PowerShell payload: {error}"))?;
            }
        } else {
            shell
                .write_direct_wrapper(command, exit_path, &wrapper_path, memory_gated)
                .map_err(|error| format!("failed to write direct PowerShell wrapper: {error}"))?;
        }
    }

    // Win32 process creation flags. Caller selects whether to include
    // CREATE_BREAKAWAY_FROM_JOB — see `detached_shell_command_for` callers
    // for the breakaway-fallback strategy.
    cmd.creation_flags(creation_flags);
    Ok((cmd, waiter_environment, memory_file_gate))
}

#[cfg(unix)]
#[derive(Clone, Copy)]
pub(super) enum LocalIdentityGate {
    /// Caller publishes the ordinary local PID checkpoint, then releases stdin.
    Required,
    /// A remote refusal already persisted local_fallback_started, so recovery
    /// reports an uncertain local run rather than executing the command twice.
    CommittedFallback,
}

struct PtyBootstrapGateGuard<'a> {
    task: &'a BgTask,
    armed: bool,
}

impl Drop for PtyBootstrapGateGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            let mut state = self
                .task
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let TaskRuntime::Pty(Some(runtime)) = &mut state.runtime {
                runtime.stop_bootstrap();
            }
        }
    }
}

#[cfg(unix)]
struct BootstrapGateGuard<'a> {
    task: &'a BgTask,
    armed: bool,
}

#[cfg(unix)]
impl BootstrapGateGuard<'_> {
    pub(super) fn new(task: &BgTask) -> BootstrapGateGuard<'_> {
        BootstrapGateGuard { task, armed: true }
    }

    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

#[cfg(unix)]
impl Drop for BootstrapGateGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        // Closing the child process's stdin makes it exit before running the user's command.
        // Recover a poisoned task lock so failed registration can still close stdin.
        let mut state = self
            .task
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let TaskRuntime::Piped(Some(child)) = &mut state.runtime {
            drop(child.stdin.take());
        }
    }
}

impl BgTaskRegistry {
    #[cfg(all(
        any(test, feature = "test-support"),
        debug_assertions,
        any(target_os = "linux", target_os = "macos")
    ))]
    pub(crate) fn install_pty_seal_pause_for_test(
        &self,
        arrived: std::sync::mpsc::Sender<String>,
        release: std::sync::mpsc::Receiver<()>,
    ) {
        *self.inner.before_bootstrap_release.lock().unwrap() = Some((arrived, release));
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        &self,
        spawn_plan: SpawnPlan,
        command: &str,
        session_id: String,
        workdir: PathBuf,
        env: HashMap<String, String>,
        hard_kill: super::super::HardKill,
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
            super::super::BashShell::Bash,
            resolve_posix_shell(),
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
    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_shell(
        &self,
        spawn_plan: SpawnPlan,
        command: &str,
        shell: super::super::BashShell,
        shell_path: PathBuf,
        session_id: String,
        workdir: PathBuf,
        env: HashMap<String, String>,
        hard_kill: super::super::HardKill,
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
            super::super::TaskSlot::Background { max: max_running },
            notify_on_completion,
            compressed,
            project_root,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_shell_in_slot(
        &self,
        spawn_plan: SpawnPlan,
        command: &str,
        shell: super::super::BashShell,
        shell_path: PathBuf,
        session_id: String,
        workdir: PathBuf,
        env: HashMap<String, String>,
        hard_kill: super::super::HardKill,
        memory_limit_mib: Option<u64>,
        storage_dir: PathBuf,
        slot: super::super::TaskSlot,
        notify_on_completion: bool,
        compressed: bool,
        project_root: Option<PathBuf>,
    ) -> Result<String, String> {
        self.spawn_with_shell_in_slot_typed(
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
            false,
        )
        .map_err(|error| error.to_string())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_pty_with_shell(
        &self,
        spawn_plan: SpawnPlan,
        command: &str,
        shell: super::super::BashShell,
        shell_path: PathBuf,
        session_id: String,
        workdir: PathBuf,
        env: HashMap<String, String>,
        hard_kill: super::super::HardKill,
        memory_limit_mib: Option<u64>,
        storage_dir: PathBuf,
        max_running: usize,
        notify_on_completion: bool,
        compressed: bool,
        project_root: Option<PathBuf>,
        rows: u16,
        cols: u16,
    ) -> Result<String, String> {
        self.spawn_pty_with_shell_typed(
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
            max_running,
            notify_on_completion,
            compressed,
            project_root,
            rows,
            cols,
            false,
        )
        .map_err(|error| error.to_string())
    }

    /// Spawns a piped task. A [`super::super::TaskSlot::Foreground`] command always
    /// starts; a background launch is refused when its slots are all taken.
    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_with_shell_in_slot_typed(
        &self,
        spawn_plan: SpawnPlan,
        command: &str,
        shell: super::super::BashShell,
        shell_path: PathBuf,
        session_id: String,
        workdir: PathBuf,
        mut env: HashMap<String, String>,
        hard_kill: super::super::HardKill,
        memory_limit_mib: Option<u64>,
        storage_dir: PathBuf,
        slot: super::super::TaskSlot,
        notify_on_completion: bool,
        compressed: bool,
        project_root: Option<PathBuf>,
        linux_scope: bool,
    ) -> Result<String, RegistryError> {
        let canonical_project_root =
            canonicalized_path(project_root.as_deref().unwrap_or(&workdir));
        self.start_watchdog();

        env.remove(LINUX_SCOPE_ENV);

        let _admission = self.background_admission_guard(slot);
        if let Err(refusal) = self.check_background_slot_typed(slot, &session_id) {
            if let Some(prepared) = spawn_plan.prepared_task() {
                let _ = delete_resolved_task(&prepared.resolved_task());
            }
            return Err(refusal);
        }

        let timeout_ms = Some(hard_kill.limit().as_millis() as u64);
        let (spawn_plan, task_layout) = if let Some(prepared) = spawn_plan.prepared_task() {
            (spawn_plan.clone(), prepared.resolved_task())
        } else {
            super::super::enter_bash_startup_step(super::super::BashStartupStep::TaskDirectory);
            let task = allocate_task_layout(&storage_dir, &session_id)
                .map_err(|error| format!("failed to create background task layout: {error}"))?;
            let root = project_root.as_deref().unwrap_or(&workdir);
            super::super::enter_bash_startup_step(super::super::BashStartupStep::Environment);
            let environment =
                crate::sandbox_spawn::approved_payload_environment(&env, &std::env::temp_dir());
            super::super::enter_bash_startup_step(super::super::BashStartupStep::ControlFiles);
            let prepared = match crate::sandbox_spawn::prepare_task_payload(
                &task,
                command.as_bytes(),
                root,
                &workdir,
                &crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
                &shell_path,
                &environment,
            ) {
                Ok(prepared) => prepared,
                Err(error) => {
                    let _ = delete_resolved_task(&task);
                    return Err(error.into());
                }
            };
            let task = prepared.resolved_task();
            (spawn_plan.with_prepared_task(prepared), task)
        };
        let layout_cleanup = UncommittedLayout::new(&task_layout);
        if !spawn_plan.is_native_launcher() {
            crate::pinned_executable::retain_task_environment(&task_layout.paths.io_dir, &mut env)
                .map_err(|error| format!("failed to retain task startup image: {error}"))?;
        }
        let task_id = task_layout.paths.task_id.clone();
        let paths = task_layout.paths.clone();
        let spawn_log_root = project_root.as_deref().unwrap_or(&workdir).to_path_buf();

        if self.task(&task_id).is_some() {
            let _ = delete_resolved_task(&task_layout);
            return Err(RegistryError::Operation(
                "background task id collided with a live task".into(),
            ));
        }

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
        metadata.launch_owner = ProcessIdentity::of(std::process::id());
        // Pipeline-status capture is a Unix-only mechanism: the wrapper needs
        // bash/zsh PIPESTATUS, which does not exist on the Windows spawn path.
        #[cfg(unix)]
        let capture_pipeline_status = {
            let pipeline = single_top_level_pipeline(command);
            let has_pipeline = pipeline.is_some();
            let capture = !shell.is_powershell()
                && should_capture_pipeline_status(&spawn_plan, has_pipeline, &shell_path);
            if !shell.is_powershell() {
                metadata.pipeline_segments = pipeline
                    .as_ref()
                    .map(|pipeline| {
                        pipeline
                            .segments
                            .iter()
                            .map(|segment| segment.label.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                if has_pipeline && !capture {
                    metadata.pipeline_status_unavailable =
                        Some(if spawn_plan.is_native_launcher() {
                            "native sandbox launcher".to_string()
                        } else {
                            shell_path
                                .file_name()
                                .and_then(|name| name.to_str())
                                .unwrap_or("unknown shell")
                                .to_string()
                        });
                }
            }
            capture
        };
        #[cfg(windows)]
        let capture_pipeline_status = false;
        let completion_secrets = crate::sandbox_spawn::completion_secrets(&spawn_plan, &env);
        metadata.completion_has_env_secrets = Some(!completion_secrets.values.is_empty());
        metadata.completion_has_non_ticket_env_secrets =
            Some(completion_secrets.has_non_ticket_secrets);
        metadata.completion_ticket_digest = completion_secrets.ticket_digest.clone();
        attach_sandbox_metadata(&mut metadata, &spawn_plan);
        let mut scope = self
            .inner
            .task_scopes
            .policy(linux_scope, None, spawn_plan.is_native_launcher())
            .map(|policy| {
                self.inner.task_scopes.prepare(
                    policy,
                    &task_id,
                    hard_kill,
                    memory_limit_mib,
                    super::super::persistence::task_store_root(&paths.session_dir)
                        .ok_or("task store root is unavailable")?,
                )
            })
            .transpose()?
            .flatten();
        super::super::enter_bash_startup_step(super::super::BashStartupStep::ControlFiles);
        let mut memory_monitor = if scope.is_some() {
            None
        } else {
            Self::prepare_memory_limit(memory_limit_mib, &task_id)?
        };
        metadata.memory_policy = memory_monitor
            .as_ref()
            .map(|monitor| monitor.policy.clone());
        if let Err(error) = write_task_at(&task_layout, &metadata) {
            let _ = delete_resolved_task(&task_layout);
            return Err(format!("failed to persist background task metadata: {error}").into());
        }

        let mut io_handles =
            TaskIoHandles::create(&task_layout, BgMode::Pipes, capture_pipeline_status)
                .map_err(|error| format!("failed to pre-open task output handles: {error}"))?;
        // Commit point: the starting record and every control/output file
        // exist; the process is created next. A refused receipt deletes the
        // record, and the database row is mirrored only after the commit, so
        // a refused startup leaves no task record anywhere.
        if let Err(error) = super::super::commit_spawn_receipt(&task_id) {
            let _ = delete_resolved_task(&task_layout);
            return Err(RegistryError::StartupDeadline(error));
        }
        layout_cleanup.disarm();
        self.dual_write_task(&paths, &metadata);
        #[cfg(all(target_os = "linux", feature = "test-hooks"))]
        replay_liveness::test_hook::before_child_identity(&paths.json);
        let mut spawn_child = |scope: Option<&super::super::task_scope::ScopeLaunch>| {
            spawn_detached_child(
                &spawn_plan,
                command,
                shell,
                &shell_path,
                &paths,
                &workdir,
                &env,
                &mut io_handles,
                capture_pipeline_status,
                memory_limit_mib.is_some(),
                scope,
                LocalIdentityGate::Required,
            )
        };
        let child_result = spawn_child(scope.as_ref()).and_then(|mut child| {
            if let Some(launch) = scope.as_ref() {
                if self.place_task_scope(&mut child, launch)? {
                    scope = None;
                    memory_monitor = Self::prepare_memory_limit(memory_limit_mib, &task_id)?;
                    return spawn_child(None);
                }
            }
            Ok(child)
        });
        let mut child = match child_result {
            Ok(child) => child,
            Err(error) => {
                crate::slog_warn!("failed to spawn background bash task {task_id}: {error}");
                if super::super::spawn_receipt_committed() {
                    metadata.notify_on_completion = true;
                    metadata.mark_terminal(BgTaskStatus::Failed, None, Some(error.clone()));
                    let _ = self.persist_task(&paths, &metadata);
                    let _ = self.insert_rehydrated_task_with_root(
                        metadata.clone(),
                        paths.clone(),
                        true,
                        canonical_project_root,
                    );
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
        #[cfg(target_os = "linux")]
        if scope.is_some() {
            match self.scoped_memory_limit(memory_limit_mib, &task_id) {
                Ok(monitor) => memory_monitor = monitor,
                Err(error) => {
                    drop(child.stdin.take());
                    if let Some(scope) = scope.as_ref() {
                        log_bash_kill(&task_id, Some(child_pid), None, "spawn_memory_setup_failed");
                        let _ = scope.stop();
                    }
                    let _ = child.wait();
                    self.fail_memory_spawn(&mut metadata, &paths, &error, canonical_project_root);
                    return Err(error.into());
                }
            }
        }
        if let Err(error) = self.arm_secret_proxy(&spawn_plan, &task_id, child_pid) {
            drop(_admission);
            log_bash_kill(
                &task_id,
                Some(child_pid),
                Some(child_pid as i32),
                "spawn_secret_proxy_failed",
            );
            super::super::process::terminate_pgid_with(child_pid as i32, || {
                matches!(child.try_wait(), Ok(Some(_)))
            });
            if let Err(kill_error) =
                self.cleanup_failed_scope_spawn(&task_id, &mut child, scope.as_ref())
            {
                crate::slog_warn!("failed spawn scope cleanup: {kill_error}");
            }
            return Err(error.into());
        }
        if let Some(mut monitor) = memory_monitor.take() {
            if let Err(error) = monitor.attach(child_pid) {
                drop(_admission);
                log_bash_kill(
                    &task_id,
                    Some(child_pid),
                    Some(child_pid as i32),
                    "spawn_memory_attach_failed",
                );
                super::super::process::terminate_pgid_with(child_pid as i32, || {
                    matches!(child.try_wait(), Ok(Some(_)))
                });
                if let Err(kill_error) =
                    self.cleanup_failed_scope_spawn(&task_id, &mut child, scope.as_ref())
                {
                    crate::slog_warn!("failed spawn scope cleanup: {kill_error}");
                }
                self.fail_memory_spawn(&mut metadata, &paths, &error, canonical_project_root);
                return Err(error.into());
            }
            metadata.memory_policy = Some(monitor.policy.clone());
            self.inner
                .memory_monitors
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(task_id.clone(), monitor);
        }
        // The wrapper cannot execute the command until its identity is durable.
        // Keep Starting here so a failed later Running write still leaves a
        // recoverable PID checkpoint in the existing record format.
        metadata.child_pid = Some(child_pid);
        metadata.pgid = Some(child_pid as i32);
        metadata.record_child_identity(child_pid);
        #[cfg(target_os = "linux")]
        {
            metadata.task_scope_runtime_ms = scope.as_ref().map(|scope| scope.runtime_ms());
        }
        if let Err(error) = self.persist_task(&paths, &metadata) {
            drop(child.stdin.take());
            if let Some(scope) = scope.as_ref() {
                log_bash_kill(
                    &task_id,
                    Some(child_pid),
                    None,
                    "spawn_identity_persist_failed",
                );
                let _ = scope.stop();
            }
            let _ = child.wait();
            metadata.mark_terminal(
                BgTaskStatus::Failed,
                None,
                Some("spawn aborted".to_string()),
            );
            let _ = self.persist_task(&paths, &metadata);
            let _ = self.insert_rehydrated_task_with_root(
                metadata,
                paths.clone(),
                true,
                canonical_project_root,
            );
            return Err(format!("failed to persist background task metadata: {error}").into());
        }
        metadata.mark_running(child_pid, child_pid as i32);
        if crate::privacy_spawn::requested(&env) {
            crate::privacy_spawn::note_session(&session_id);
        }

        let task = Arc::new(BgTask {
            start_view: Mutex::new(None),
            #[cfg(unix)]
            provider_preflight: Mutex::new(None),
            changed_files: crate::bash_changed_files::current(),
            completion_secrets: Mutex::new(Some(completion_secrets.values)),
            db_write_order: DbWriteOrder::for_task(&session_id, &task_id),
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
        let mut bootstrap_gate = BootstrapGateGuard::new(&task);

        if !shell.is_powershell() {
            let job = Arc::new(crate::bash_db_hints::HintJob::new(
                command,
                &workdir,
                &env,
                &spawn_plan,
                self.inner.db_schema_hints.load(Ordering::Relaxed),
            ));
            if let Ok(mut jobs) = self.inner.db_hint_jobs.lock() {
                jobs.retain(|_, (task, _)| task.strong_count() > 0);
                jobs.insert(task_id.clone(), (Arc::downgrade(&task), job));
            }
        }
        self.record_live_delivery_session(&task.session_id);
        self.remember_session_harness(&task);
        // Hold visibility while the wrapper is still gated; command execution
        // cannot precede an addressable task and its background-slot reservation.
        #[cfg(feature = "test-timing-hooks")]
        if let Some(gate) = std::env::var_os("AFT_TEST_BASH_REGISTRATION_GATE") {
            let gate = PathBuf::from(gate);
            if gate.exists() {
                let _ = std::fs::write(gate.with_extension("reached"), b"spawned");
                let until = Instant::now() + Duration::from_secs(10);
                while gate.exists() && Instant::now() < until {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        self.inner
            .tasks
            .lock()
            .map_err(|_| "background task registry lock poisoned".to_string())?
            .insert(task_id.clone(), Arc::clone(&task));
        aft_base::scope_watch_events::changed(aft_base::scope_watch_events::Source::Shell);
        #[cfg(all(unix, any(test, feature = "test-support")))]
        self.wait_before_watchdog_registration_for_test(&task_id);
        self.inner
            .cleanup_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(task_id.clone());
        // Register watchdog monitoring before releasing the wrapper so timeout
        // and exit observation do not lag behind command execution.
        self.inner
            .watchdog_tasks
            .lock()
            .map_err(|_| "background watchdog lock poisoned")?
            .insert(task_id.clone(), Arc::clone(&task));
        // Admission is now represented by the registered task, not this lock.
        // A kill while startup is paused must let another background call start.
        drop(_admission);
        #[cfg(test)]
        self.wait_before_bootstrap_release_for_test(&task_id);
        let released = {
            let mut state = task
                .lock_state()
                .map_err(|_| "background task lock poisoned".to_string())?;
            if state.metadata.status.is_terminal() || state.kill_in_flight {
                false
            } else if let TaskRuntime::Piped(Some(child)) = &mut state.runtime {
                if let Some(mut release) = child.stdin.take() {
                    if !task.holds_background_slot.load(Ordering::Acquire) {
                        runon_capture::track_local(&task, &workdir, command);
                    }
                    if let Err(error) = release.write_all(b"run\n") {
                        crate::slog_warn!(
                            "background task {task_id} bootstrap release failed: {error}"
                        );
                    }
                }
                true
            } else {
                false
            }
        };
        if released {
            bootstrap_gate.disarm();
        }
        #[cfg(feature = "test-timing-hooks")]
        if released {
            if let Some(gate) = std::env::var_os("AFT_TEST_BASH_AFTER_CREATE_GATE") {
                let gate = PathBuf::from(gate);
                if gate.exists() {
                    std::fs::write(
                        gate.with_extension("held"),
                        serde_json::to_vec(&serde_json::json!({
                            "task_id": task_id, "child_pid": child_pid, "metadata_path": paths.json,
                        }))
                        .unwrap(),
                    )
                    .expect("publish child-created recovery checkpoint");
                    while gate.exists() {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            }
        }
        if released {
            log_bash_spawn(
                &task_id,
                child_pid,
                &task.session_id,
                &spawn_log_root,
                command,
            );
            let mut db = DeferredDbWrites::new(self, &task);
            let state = task
                .lock_state()
                .map_err(|_| "background task lock poisoned".to_string())?;
            // A concurrent kill owns its terminal state; never publish Running
            // over it when the spawner resumes after the gate was released.
            if !state.metadata.status.is_terminal() && !state.kill_in_flight {
                if let Err(error) = self.persist_task_locked(&task, &state.metadata, &mut db) {
                    crate::slog_warn!("running bash task {task_id} persistence failed; retaining live task: {error}");
                }
            }
        }
        Ok(task_id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn spawn_pty(
        &self,
        spawn_plan: SpawnPlan,
        command: &str,
        session_id: String,
        workdir: PathBuf,
        env: HashMap<String, String>,
        hard_kill: super::super::HardKill,
        memory_limit_mib: Option<u64>,
        storage_dir: PathBuf,
        max_running: usize,
        notify_on_completion: bool,
        compressed: bool,
        project_root: Option<PathBuf>,
        rows: u16,
        cols: u16,
    ) -> Result<String, String> {
        self.spawn_pty_with_shell(
            spawn_plan,
            command,
            super::super::BashShell::Bash,
            super::super::resolve_shell_path(true, super::super::BashShell::Bash)
                .expect("POSIX shell must resolve for bash PTY"),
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
            rows,
            cols,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_pty_with_shell_typed(
        &self,
        spawn_plan: SpawnPlan,
        command: &str,
        shell: super::super::BashShell,
        shell_path: PathBuf,
        session_id: String,
        workdir: PathBuf,
        mut env: HashMap<String, String>,
        hard_kill: super::super::HardKill,
        memory_limit_mib: Option<u64>,
        storage_dir: PathBuf,
        max_running: usize,
        notify_on_completion: bool,
        compressed: bool,
        project_root: Option<PathBuf>,
        rows: u16,
        cols: u16,
        linux_scope: bool,
    ) -> Result<String, RegistryError> {
        let canonical_project_root =
            canonicalized_path(project_root.as_deref().unwrap_or(&workdir));
        self.start_watchdog();

        let _admission = self
            .background_admission_guard(super::super::TaskSlot::Background { max: max_running });
        if let Err(refusal) = self.check_background_slot_typed(
            super::super::TaskSlot::Background { max: max_running },
            &session_id,
        ) {
            #[cfg(unix)]
            if let Some(prepared) = spawn_plan.prepared_task() {
                let _ = delete_resolved_task(&prepared.resolved_task());
            }
            return Err(refusal);
        }

        let timeout_ms = Some(hard_kill.limit().as_millis() as u64);
        #[cfg(unix)]
        let (spawn_plan, task_layout) = if let Some(prepared) = spawn_plan.prepared_task() {
            (spawn_plan.clone(), prepared.resolved_task())
        } else {
            super::super::enter_bash_startup_step(super::super::BashStartupStep::TaskDirectory);
            let task = allocate_task_layout(&storage_dir, &session_id)
                .map_err(|error| format!("failed to create PTY task layout: {error}"))?;
            let root = project_root.as_deref().unwrap_or(&workdir);
            super::super::enter_bash_startup_step(super::super::BashStartupStep::Environment);
            let environment =
                crate::sandbox_spawn::approved_payload_environment(&env, &std::env::temp_dir());
            super::super::enter_bash_startup_step(super::super::BashStartupStep::ControlFiles);
            let prepared = match crate::sandbox_spawn::prepare_task_payload(
                &task,
                command.as_bytes(),
                root,
                &workdir,
                &crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
                &shell_path,
                &environment,
            ) {
                Ok(prepared) => prepared,
                Err(error) => {
                    let _ = delete_resolved_task(&task);
                    return Err(error.into());
                }
            };
            let task = prepared.resolved_task();
            (spawn_plan.with_prepared_task(prepared), task)
        };
        #[cfg(windows)]
        let task_layout = allocate_task_layout(&storage_dir, &session_id)
            .map_err(|error| format!("failed to create PTY task layout: {error}"))?;
        let layout_cleanup = UncommittedLayout::new(&task_layout);
        if !spawn_plan.is_native_launcher() {
            crate::pinned_executable::retain_task_environment(&task_layout.paths.io_dir, &mut env)
                .map_err(|error| format!("failed to retain task startup image: {error}"))?;
        }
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
        metadata.mode = BgMode::Pty;
        metadata.launch_owner = ProcessIdentity::of(std::process::id());
        let defer_bootstrap = crate::gh_shim_ticket::pty_seal_required();
        if defer_bootstrap {
            crate::gh_shim_ticket::mark_spawn_background(true);
        }
        metadata.pty_rows = Some(rows);
        metadata.pty_cols = Some(cols);
        super::super::enter_bash_startup_step(super::super::BashStartupStep::ControlFiles);
        // Like a piped task, a terminal command runs in its own Linux task
        // scope when the daemon's scope policy applies, so a kill reaches
        // descendants that left its process group.
        #[cfg(target_os = "linux")]
        let mut scope = self
            .inner
            .task_scopes
            .policy(linux_scope, None, spawn_plan.is_native_launcher())
            .map(|policy| {
                let root = super::super::persistence::task_store_root(&paths.session_dir)
                    .ok_or("task store root is unavailable")?;
                self.inner
                    .task_scopes
                    .prepare(policy, &task_id, hard_kill, memory_limit_mib, root)
            })
            .transpose()?
            .flatten();
        #[cfg(not(target_os = "linux"))]
        let mut scope: Option<super::super::task_scope::ScopeLaunch> = {
            let _ = linux_scope;
            None
        };
        let mut memory_monitor = if scope.is_some() {
            None
        } else {
            Self::prepare_memory_limit(memory_limit_mib, &task_id)?
        };
        metadata.memory_policy = memory_monitor
            .as_ref()
            .map(|monitor| monitor.policy.clone());
        if let Err(error) = write_task_at(&task_layout, &metadata) {
            let _ = delete_resolved_task(&task_layout);
            return Err(format!("failed to persist background task metadata: {error}").into());
        }
        let mut io_handles = TaskIoHandles::create(&task_layout, BgMode::Pty, false)
            .map_err(|error| format!("failed to pre-open PTY output handles: {error}"))?;
        write_unenforced_sandbox_warning(&spawn_plan, &io_handles, TaskArtifact::Pty)?;

        // Commit point; see `spawn_with_shell`.
        if let Err(error) = super::super::commit_spawn_receipt(&task_id) {
            let _ = delete_resolved_task(&task_layout);
            return Err(RegistryError::StartupDeadline(error));
        }
        layout_cleanup.disarm();
        self.dual_write_task(&paths, &metadata);

        let mut spawned_pgid = None;
        let spawned = loop {
            // Attach may choose sampling; publish that policy before opening the gate.
            let mut publish_memory_policy = |policy: &super::super::memory_limit::MemoryPolicy| {
                metadata.memory_policy = Some(policy.clone());
                self.persist_task(&paths, &metadata)
                    .map_err(|error| error.to_string())
            };
            let spawned = spawn_pty_for_command(
                self,
                &spawn_plan,
                &task_id,
                &session_id,
                command,
                shell,
                &shell_path,
                &paths,
                &workdir,
                &env,
                rows,
                cols,
                self.inner.wake_tx.clone(),
                &mut io_handles,
                &mut spawned_pgid,
                &mut memory_monitor,
                &mut publish_memory_policy,
                defer_bootstrap,
                scope.as_ref().map(|scope| (scope, memory_limit_mib)),
            );
            // The scope could not be created; the command never ran, so it
            // starts again without one, as a piped task does.
            if scope.is_some()
                && spawned.as_ref().err().map(String::as_str) == Some(PTY_SCOPE_RETRY)
            {
                scope = None;
                memory_monitor = Self::prepare_memory_limit(memory_limit_mib, &task_id)?;
                continue;
            }
            break spawned;
        };
        #[cfg(target_os = "linux")]
        if spawned.is_ok() {
            metadata.task_scope_runtime_ms = scope.as_ref().map(|scope| scope.runtime_ms());
        }
        let mut runtime = match spawned {
            Ok(runtime) => runtime,
            Err(error) => {
                crate::slog_warn!("failed to spawn PTY background bash task {task_id}: {error}");
                if super::super::spawn_receipt_committed() {
                    metadata.notify_on_completion = true;
                    metadata.pgid = spawned_pgid;
                    metadata.mark_terminal(BgTaskStatus::Failed, None, Some(error.clone()));
                    let _ = self.persist_task(&paths, &metadata);
                    let _ = self.insert_rehydrated_task_with_root(
                        metadata.clone(),
                        paths.clone(),
                        true,
                        canonical_project_root,
                    );
                    self.record_live_delivery_session(&metadata.session_id);
                    self.enqueue_completion_if_needed(&metadata, Some(&paths), true);
                } else {
                    let _ = delete_task_bundle(&paths);
                }
                return Err(error.into());
            }
        };

        if defer_bootstrap {
            if let Some(pid) = runtime.child_pid {
                metadata.child_pid = Some(pid);
                metadata.pgid = Some(pid as i32);
                metadata.record_child_identity(pid);
            }
            if let Err(error) = self.persist_task(&paths, &metadata) {
                let _ = crate::gh_shim_speech::service::revoke_task_records(&session_id, &task_id);
                return Err(self.fail_deferred_pty_start(
                    &mut runtime,
                    &mut metadata,
                    &paths,
                    error.to_string(),
                ));
            }
            #[cfg(all(unix, any(test, feature = "test-support")))]
            self.wait_before_bootstrap_release_for_test(&task_id);
        }

        if let Some(monitor) = memory_monitor {
            metadata.memory_policy = Some(monitor.policy.clone());
            self.inner
                .memory_monitors
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(task_id.clone(), monitor);
        }
        if let Some(child_pid) = runtime.child_pid {
            log_bash_spawn(&task_id, child_pid, &session_id, &spawn_log_root, command);
            metadata.mark_running(child_pid, child_pid as i32);
        } else {
            metadata.status = BgTaskStatus::Running;
            metadata.pgid = None;
        }
        if let Err(error) = self.persist_task(&paths, &metadata) {
            if defer_bootstrap {
                let _ = crate::gh_shim_speech::service::revoke_task_records(&session_id, &task_id);
                return Err(self.fail_deferred_pty_start(
                    &mut runtime,
                    &mut metadata,
                    &paths,
                    error.to_string(),
                ));
            }
            crate::slog_warn!(
                "running PTY task {task_id} persistence failed; retaining live task: {error}"
            );
        }
        if defer_bootstrap {
            if let Err(error) = crate::gh_shim_ticket::finish_pty_seal_or_revoke(&task_id) {
                return Err(self.fail_deferred_pty_start(
                    &mut runtime,
                    &mut metadata,
                    &paths,
                    error.agent_text(),
                ));
            }
        }

        let terminal_reader_done = Arc::clone(&runtime.reader_done);
        let task = Arc::new(BgTask {
            start_view: Mutex::new(None),
            #[cfg(unix)]
            provider_preflight: Mutex::new(None),
            changed_files: crate::bash_changed_files::current(),
            completion_secrets: Mutex::new(Some(completion_secrets.values)),
            db_write_order: DbWriteOrder::for_task(&session_id, &task_id),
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
            terminal_reader_done,
            // A PTY always runs in the background.
            holds_background_slot: AtomicBool::new(true),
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
                runtime: TaskRuntime::Pty(Some(runtime)),
                io_handles: Some(io_handles),
                detached: false,
                child_exit_observed: false,
                descendant_sampling_started: false,
                descendant_sample_pending: false,
                root_reclaim_group_unowned: false,
                kill_in_flight: false,
                buffer: BgBuffer::registered(&paths, BgMode::Pty),
                terminal_output_cache: None,
                terminal_output_revision: 0,
                terminal_output_cache_bytes: 0,
                pending_terminal_override: None,
            }),
        });

        let mut bootstrap_guard = PtyBootstrapGateGuard {
            task: &task,
            armed: defer_bootstrap,
        };

        #[cfg(unix)]
        if !shell.is_powershell() {
            let job = Arc::new(crate::bash_db_hints::HintJob::new(
                command,
                &workdir,
                &env,
                &spawn_plan,
                self.inner.db_schema_hints.load(Ordering::Relaxed),
            ));
            if let Ok(mut jobs) = self.inner.db_hint_jobs.lock() {
                jobs.retain(|_, (task, _)| task.strong_count() > 0);
                jobs.insert(task_id.clone(), (Arc::downgrade(&task), job));
            }
        }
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
            .insert(task_id.clone(), Arc::clone(&task));

        drop(_admission);
        if defer_bootstrap {
            let released = {
                let mut state = task
                    .lock_state()
                    .map_err(|_| "background task lock poisoned".to_string())?;
                if state.metadata.status.is_terminal() || state.kill_in_flight {
                    false
                } else if let TaskRuntime::Pty(Some(runtime)) = &mut state.runtime {
                    match runtime.release_bootstrap() {
                        Ok(()) => true,
                        Err(error) => {
                            crate::slog_warn!(
                                "PTY task {task_id} bootstrap release failed: {error}"
                            );
                            runtime.stop_bootstrap();
                            false
                        }
                    }
                } else {
                    false
                }
            };
            if released {
                bootstrap_guard.armed = false;
            }
        }

        Ok(task_id)
    }

    fn fail_deferred_pty_start(
        &self,
        runtime: &mut super::super::pty_runtime::PtyRuntime,
        metadata: &mut PersistedTask,
        paths: &TaskPaths,
        error: String,
    ) -> RegistryError {
        runtime.abort_bootstrap();
        self.inner
            .memory_monitors
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&metadata.task_id);
        metadata.mark_terminal(BgTaskStatus::Failed, None, Some(error.clone()));
        let _ = self.persist_task(paths, metadata);
        crate::gh_shim_ticket::revoke_task(&metadata.task_id);
        if super::super::spawn_receipt_committed() {
            let _ = self.insert_rehydrated_task(metadata.clone(), paths.clone(), true);
            self.record_live_delivery_session(&metadata.session_id);
            self.enqueue_completion_if_needed(metadata, Some(paths), true);
        } else {
            let _ = delete_task_bundle(paths);
        }
        error.into()
    }

    #[cfg(windows)]
    #[allow(clippy::too_many_arguments)]
    pub fn spawn(
        &self,
        spawn_plan: SpawnPlan,
        command: &str,
        session_id: String,
        workdir: PathBuf,
        env: HashMap<String, String>,
        hard_kill: super::super::HardKill,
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
            super::super::BashShell::Bash,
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
    #[cfg(windows)]
    #[allow(clippy::too_many_arguments)]
    pub fn spawn_with_shell(
        &self,
        spawn_plan: SpawnPlan,
        command: &str,
        shell: super::super::BashShell,
        shell_path: PathBuf,
        session_id: String,
        workdir: PathBuf,
        env: HashMap<String, String>,
        hard_kill: super::super::HardKill,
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
            super::super::TaskSlot::Background { max: max_running },
            notify_on_completion,
            compressed,
            project_root,
        )
    }

    /// Spawns a piped task. A [`super::super::TaskSlot::Foreground`] command always
    /// starts; a background launch is refused when its slots are all taken.
    #[cfg(windows)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_with_shell_in_slot_typed(
        &self,
        spawn_plan: SpawnPlan,
        command: &str,
        shell: super::super::BashShell,
        shell_path: PathBuf,
        session_id: String,
        workdir: PathBuf,
        mut env: HashMap<String, String>,
        hard_kill: super::super::HardKill,
        memory_limit_mib: Option<u64>,
        storage_dir: PathBuf,
        slot: super::super::TaskSlot,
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
        let mut memory_monitor = Self::prepare_memory_limit(memory_limit_mib, &task_id)?;
        metadata.memory_policy = memory_monitor
            .as_ref()
            .map(|monitor| monitor.policy.clone());
        if let Err(error) = write_task_at(&task_layout, &metadata) {
            let _ = delete_resolved_task(&task_layout);
            return Err(format!("failed to persist background task metadata: {error}").into());
        }
        let mut io_handles = TaskIoHandles::create(&task_layout, BgMode::Pipes, false)
            .map_err(|error| format!("failed to pre-open task output handles: {error}"))?;
        write_unenforced_sandbox_warning(&spawn_plan, &io_handles, TaskArtifact::Stderr)?;

        // Commit point; see the Unix `spawn_with_shell`.
        if let Err(error) = super::super::commit_spawn_receipt(&task_id) {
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
            memory_monitor.is_some(),
            None,
        ) {
            Ok(child) => child,
            Err(error) => {
                crate::slog_warn!("failed to spawn background bash task {task_id}: {error}");
                if super::super::spawn_receipt_committed() {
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
        if let Some(mut monitor) = memory_monitor.take() {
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
            use std::io::Write;
            let released = if let Some(mut stdin) = child.stdin.take() {
                stdin
                    .write_all(b"aft-memory-ready\n")
                    .map_err(|error| error.to_string())
            } else {
                crate::windows_shell::release_memory_file_gate(&paths.exit)
            };
            if let Err(error) = released {
                log_bash_kill(&task_id, Some(child_pid), None, "spawn_memory_gate_failed");
                monitor.terminate();
                let _ = child.kill();
                let _ = child.wait();
                self.fail_memory_spawn(&mut metadata, &paths, &error, canonical_project_root);
                return Err(error.into());
            }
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
