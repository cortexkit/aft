//! Background pipe and PTY launch, including platform-specific wrappers.

use super::*;
#[cfg(unix)]
use crate::bash_background::scope_start::CaptureMarks;

pub(in crate::bash_background) struct UncommittedLayout<'a> {
    task: &'a ResolvedTask,
    armed: bool,
}

impl<'a> UncommittedLayout<'a> {
    pub(in crate::bash_background) fn new(task: &'a ResolvedTask) -> Self {
        Self { task, armed: true }
    }

    pub(in crate::bash_background) fn disarm(mut self) {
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
    let route = super::super::spawn_log_route()
        .map_or_else(String::new, |(channel, epoch, corr)| {
            format!(" channel={channel} epoch={epoch} corr={corr}")
        });
    let line = format!(
        "bash spawned task={task_id} pid={pid} session={session}{route} root={} cmd={command}",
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

/// The program the Bash tool is asked to start on Windows. The launch then picks
/// the shell that is installed.
#[cfg(all(windows, any(test, feature = "test-support")))]
pub(crate) fn resolve_posix_shell() -> PathBuf {
    crate::bash_background::resolve_shell_path(false, crate::bash_background::BashShell::Bash)
        .expect("the Bash tool has a shell on Windows")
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

#[cfg(unix)]
#[derive(Clone, Copy)]
pub(super) enum LocalIdentityGate {
    /// Caller publishes the ordinary local PID checkpoint, then releases stdin.
    Required,
    /// A remote refusal already persisted local_fallback_started, so recovery
    /// reports an uncertain local run rather than executing the command twice.
    CommittedFallback,
}

#[cfg(unix)]
fn release_shell(
    child: &mut Child,
    task: &BgTask,
    workdir: &Path,
    command: &str,
    shell: super::super::BashShell,
) -> bool {
    if let Some(mut release) = child.stdin.take() {
        if !task.holds_background_slot.load(Ordering::Acquire) {
            runon_capture::track_local(task, workdir, command, shell);
        }
        if let Err(error) = release.write_all(b"run\n") {
            let task_id = &task.task_id;
            crate::slog_warn!("background task {task_id} bootstrap release failed: {error}");
            return false;
        }
    }
    true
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
    kill_unreleased: bool,
}

#[cfg(unix)]
impl BootstrapGateGuard<'_> {
    pub(super) fn new(task: &BgTask) -> BootstrapGateGuard<'_> {
        BootstrapGateGuard {
            task,
            armed: true,
            kill_unreleased: false,
        }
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
            if self.kill_unreleased {
                super::super::process::terminate_pgid_with(child.id() as i32, || {
                    matches!(child.try_wait(), Ok(Some(_)))
                });
            }
        }
    }
}

impl BgTaskRegistry {
    #[cfg(all(
        any(test, feature = "test-support"),
        debug_assertions,
        any(target_os = "linux", target_os = "macos", windows)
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

    #[cfg(any(test, feature = "test-support"))]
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
        env: HashMap<String, String>,
        hard_kill: super::super::HardKill,
        memory_limit_mib: Option<u64>,
        storage_dir: PathBuf,
        slot: super::super::TaskSlot,
        notify_on_completion: bool,
        compressed: bool,
        project_root: Option<PathBuf>,
        linux_scope: bool,
    ) -> Result<String, RegistryError> {
        self.spawn_with_shell_and_door(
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
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            None,
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            None,
        )
    }

    #[cfg(unix)]
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn spawn_with_shell_and_door(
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
        #[cfg(any(target_os = "linux", target_os = "macos"))] door: Option<
            crate::local_secret::program_door::DoorLaunch,
        >,
        #[cfg(any(target_os = "linux", target_os = "macos"))] sign_in_storage: Option<&Path>,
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
        let host_sudo = crate::local_secret::sudo::pending();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let program_input = crate::local_secret::program_input::pending();
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let program_input = false;
        let (mut spawn_plan, task_layout) = if host_sudo {
            let task = allocate_task_layout(&storage_dir, &session_id)
                .map_err(|error| format!("failed to create sudo task layout: {error}"))?;
            (SpawnPlan::Unsandboxed, task)
        } else if let Some(prepared) = spawn_plan.prepared_task() {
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
        let local_proxy = if host_sudo || program_input {
            None
        } else {
            super::super::secrets::prepare_local(
                &mut spawn_plan,
                &task_layout,
                command,
                &env,
                &workdir,
            )?
        };
        let mut secret_launch = SecretLaunchGuard::new(
            self,
            &task_layout.paths.task_id,
            local_proxy.or_else(|| {
                spawn_plan
                    .prepared_task()
                    .and_then(|task| task.secret_runtime())
            }),
        );
        // A verified host escape already retained its image during grant handling.
        if !host_sudo
            && !spawn_plan.is_native_launcher()
            && !matches!(spawn_plan.policy(), SpawnPlan::Host { .. })
        {
            crate::pinned_executable::retain_task_environment(&task_layout.paths.io_dir, &mut env)
                .map_err(|error| format!("failed to retain task startup image: {error}"))?;
        }
        let task_id = task_layout.paths.task_id.clone();
        let paths = task_layout.paths.clone();
        let spawn_log_root = project_root.as_deref().unwrap_or(&workdir).to_path_buf();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let door = door
            .map(|door| {
                door.prepare(
                    self,
                    &mut spawn_plan,
                    &task_layout,
                    &session_id,
                    &workdir,
                    &shell_path,
                    &env,
                )
            })
            .transpose()
            .map_err(|error| error.to_string())?
            .flatten();

        if self.holds_registered_task(&task_id) {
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
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if door.is_some() {
            metadata.program_door_results = Some(Vec::new());
            metadata.program_door_may_have_password = Some(false);
        }
        if host_sudo {
            metadata.execution_mode = Some("host_sudo".into());
        }
        metadata.secret_helpers = secret_launch.helpers();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let offer = sign_in_storage
            .filter(|storage| {
                metadata.secret_helpers.is_some()
                    && spawn_plan.protects_sign_in_root(storage)
                    && door_result_storage(&metadata, &task_layout.paths.session_dir)
                        .is_some_and(|root| canonicalized_path(root) == canonicalized_path(storage))
            })
            .and_then(
                |storage| match crate::sandbox_spawn::sign_in_floor::eligibility() {
                    crate::sandbox_spawn::sign_in_floor::Eligibility::Allowed(generation) => {
                        Some((storage, generation))
                    }
                    _ => None,
                },
            );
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
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let door_hints = door.as_ref().map(|door| &door.hints);
        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
        let door_hints = None;
        self.note_closed_logins(
            &mut metadata,
            &spawn_plan,
            &env,
            shell.is_powershell(),
            door_hints,
        );
        let mut scope = self
            .inner
            .task_scopes
            .policy(linux_scope && !host_sudo, None)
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
        #[cfg(target_os = "linux")]
        let project_controls = super::super::control_rollback::Capture::for_plan(
            &spawn_plan,
            &canonical_project_root,
            &task_layout.dirs.control,
            &mut metadata,
        );
        if let Err(error) = write_task_at(&task_layout, &metadata) {
            let _ = delete_resolved_task(&task_layout);
            return Err(format!("failed to persist background task metadata: {error}").into());
        }

        let mut io_handles =
            TaskIoHandles::create(&task_layout, BgMode::Pipes, capture_pipeline_status)
                .map_err(|error| format!("failed to pre-open task output handles: {error}"))?;
        let capture_marks = scope
            .as_ref()
            .map(|_| CaptureMarks::take(&io_handles))
            .transpose()
            .map_err(|error| format!("failed to measure task output captures: {error}"))?;
        // Commit point: the starting record and every control/output file
        // exist; the process is created next. A refused receipt deletes the
        // record, and the database row is mirrored only after the commit, so
        // a refused startup leaves no task record anywhere.
        if let Err(error) = super::super::commit_spawn_receipt(&task_id) {
            let _ = delete_resolved_task(&task_layout);
            return Err(RegistryError::StartupDeadline(error));
        }
        layout_cleanup.disarm();
        self.record_start(&mut metadata, &paths, &canonical_project_root)?;
        #[cfg(all(target_os = "linux", feature = "test-hooks"))]
        replay_liveness::test_hook::before_child_identity(&paths.json);
        let mut reader = None;
        let mut spawn_child = |scope: Option<&super::super::task_scope::ScopeLaunch>,
                               reader: &mut Option<_>| {
            spawn_detached_child(
                &spawn_plan,
                command,
                shell,
                &shell_path,
                &paths,
                &workdir,
                &env,
                &mut io_handles,
                {
                    let masks = self.local_secret_pipe_masks();
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    let masks = masks.or_else(|| offer.map(|_| &*self.inner.local_secret_masks));
                    masks
                },
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                offer.is_some(),
                &session_id,
                capture_pipeline_status,
                true,
                memory_limit_mib.is_some(),
                scope,
                LocalIdentityGate::Required,
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                door.as_ref().map(|door| door.path.as_os_str()),
                reader,
            )
        };
        // Direct sudo and program-input launches do not use the shell's
        // identity gate. A setup error there need not mean nothing ran.
        let mut payload_may_have_run = host_sudo || program_input;
        let child_result = spawn_child(scope.as_ref(), &mut reader).and_then(|mut child| {
            payload_may_have_run |= child.stdin.is_none();
            if let (Some(launch), Some(marks)) = (scope.as_ref(), &capture_marks) {
                let detached = reader.as_ref().map(|reader| (&paths, reader));
                let retry = if program_input {
                    self.place_task_scope_once(&mut child, launch, marks, detached)?
                } else {
                    self.place_task_scope(&mut child, launch, marks, detached)?
                };
                if retry {
                    scope = None;
                    memory_monitor = Self::prepare_memory_limit(memory_limit_mib, &task_id)?;
                    return spawn_child(None, &mut reader);
                }
                #[cfg(target_os = "linux")]
                self.weigh_task_scopes(&task_id, &env);
            }
            Ok(child)
        });
        #[cfg(target_os = "linux")]
        spawn_plan.finish_helper_launch();
        let mut child = match child_result {
            Ok(child) => child,
            Err(error) => {
                tracing::warn!(task_id = %task_id, error = %error, "failed to spawn a background bash task");
                let error = super::super::start_error::text(error, !slot.holds_slot());
                // These refusals come from checking that the approval still
                // stands or from failing to create sudo, before its monitor runs.
                let sudo_refused_before_spawn = host_sudo
                    && error.split_once(": ").is_some_and(|(code, _)| {
                        matches!(
                            code,
                            "sudo_not_started"
                                | "secret_asker_ended"
                                | "secret_card_withdrawn"
                                | "secret_approval_ran_out"
                                | "secret_route_lost"
                        )
                    });
                metadata.command_not_started = !payload_may_have_run || sudo_refused_before_spawn;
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
        payload_may_have_run |= child.stdin.is_none();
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
            }
        }
        let armed = self.arm_secret_proxy(&spawn_plan, &task_id, child_pid);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let armed = armed.and_then(|()| door.as_ref().map_or(Ok(()), |door| door.arm(child_pid)));
        if let Err(error) = armed {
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
                tracing::warn!(error = %kill_error, "could not clean up the task scope after a failed launch");
            }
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
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let (Some((storage, generation)), Some(reader)) = (offer, reader.as_ref()) {
            metadata.secret_continuity =
                self.offer_secret_proxy(storage, &task_layout, child_pid, reader, generation);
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
                    tracing::warn!(error = %kill_error, "could not clean up the task scope after a failed launch");
                }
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
        metadata.detached_output = reader.is_some();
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
            if host_sudo || program_input {
                super::super::process::terminate_pgid(child_pid as i32, None);
            }
            let _ = child.wait();
            metadata.command_not_started = !payload_may_have_run;
            let error = self.finish_local_launch_failure(
                &mut metadata,
                &paths,
                canonical_project_root,
                &format!("failed to persist background task metadata: {error}"),
                &completion_secrets.values,
            );
            return Err(error.into());
        }
        metadata.mark_running(child_pid, child_pid as i32);
        if crate::privacy_spawn::requested(&env) {
            crate::privacy_spawn::note_session(&session_id);
        }

        let task = Arc::new(BgTask {
            #[cfg(windows)]
            local_secret_job: Mutex::new(None),
            #[cfg(windows)]
            local_secret_job_released: std::sync::Condvar::new(),
            local_secret_listeners: Mutex::new(Some(
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                door.into_iter().map(|door| door.listener).collect(),
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                Vec::new(),
            )),
            start_view: Mutex::new(None),
            #[cfg(unix)]
            provider_preflight: Mutex::new(None),
            changed_files: crate::bash_changed_files::current(),
            settings_watch: aft_base::settings_notes::take_command(),
            #[cfg(target_os = "linux")]
            control_rollback: Mutex::new(project_controls),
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
            started: Instant::now(),
            recorded_started_at: metadata.started_at,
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
            #[cfg(unix)]
            adopted_exit: Mutex::new(Default::default()),
            terminal_persist_dirty: AtomicBool::new(false),
            timeout_kill_queued: AtomicBool::new(false),
            kill_settled: std::sync::Condvar::new(),
            descendant_sample_saved: std::sync::Condvar::new(),
            remote_cancel_notify: tokio::sync::Notify::new(),
            remote_control: Default::default(),
            person_stopped: Default::default(),
            local_capture_command: Default::default(),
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
        let mut bootstrap_gate = BootstrapGateGuard::new(&task);
        bootstrap_gate.kill_unreleased = program_input;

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
        #[cfg(any(test, feature = "test-support"))]
        self.wait_before_watchdog_registration_for_test(&task_id);
        self.inner
            .cleanup_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(task_id.clone());
        // Register watchdog monitoring before releasing the wrapper so timeout
        // and exit observation do not lag behind command execution.
        self.enter_watchdog(&task)?;
        super::super::hard_kill_timer::arm(self, &task);
        // Admission is now represented by the registered task, not this lock.
        // A kill while startup is paused must let another background call start.
        drop(_admission);
        #[cfg(test)]
        self.wait_before_bootstrap_release_for_test(&task_id);
        if let Some(watch) = &task.settings_watch {
            watch.starts();
        }
        // A sandbox can take seconds to prepare. The proof deadline is a
        // ceiling; an observed exec or early launcher exit ends the wait.
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let proof_deadline =
            (task.started + hard_kill.limit()).min(Instant::now() + Duration::from_secs(10));
        let mut started = false;
        let released = loop {
            let mut state = task
                .lock_state()
                .map_err(|_| "background task lock poisoned".to_string())?;
            if state.metadata.status.is_terminal() || state.kill_in_flight {
                break false;
            } else if let TaskRuntime::Piped(Some(child)) = &mut state.runtime {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                if program_input {
                    if let Some(released) =
                        crate::local_secret::program_input::release_step(child, proof_deadline)
                    {
                        started = released;
                        break released;
                    }
                    // Stop and the watchdog need the same task lock while
                    // the program is not yet ready to receive input.
                    drop(state);
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                }
                started = release_shell(child, &task, &workdir, command, shell);
                break true;
            } else {
                break false;
            }
        };
        if started {
            super::super::note_command_started();
        }
        if released {
            bootstrap_gate.disarm();
        }
        if program_input && !released {
            let _ = self.kill_with_status_reason(
                &task_id,
                &task.session_id,
                BgTaskStatus::Failed,
                None,
            );
            return Err(RegistryError::Operation("program_input_unverified".into()));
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
            if host_sudo {
                crate::slog_info!(
                    "bash execution mode=host_sudo task_id={task_id} child_pid={child_pid}"
                );
            }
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
        secret_launch.commit();
        Ok(task_id)
    }

    #[cfg(any(test, feature = "test-support"))]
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
        #[cfg(unix)]
        let proxy_runtime = spawn_plan
            .prepared_task()
            .and_then(|task| task.secret_runtime());
        #[cfg(not(unix))]
        let proxy_runtime = None;
        let mut secret_launch =
            SecretLaunchGuard::new(self, &task_layout.paths.task_id, proxy_runtime);
        if !spawn_plan.is_native_launcher()
            && !matches!(spawn_plan.policy(), SpawnPlan::Host { .. })
        {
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
        self.note_closed_logins(
            &mut metadata,
            &spawn_plan,
            &env,
            shell.is_powershell(),
            None,
        );
        metadata.mode = BgMode::Pty;
        metadata.secret_helpers = secret_launch.helpers();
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
            // AFT holds the controlling end of the terminal, so a terminal
            // command ends with AFT, and a scope can't carry a sandboxed one
            // over a restart.
            .policy(linux_scope && !spawn_plan.is_native_launcher(), None)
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
        let scope: Option<super::super::task_scope::ScopeLaunch> = {
            let _ = linux_scope;
            None
        };
        #[cfg(unix)]
        let mut memory_monitor = if scope.is_some() {
            None
        } else {
            Self::prepare_memory_limit(memory_limit_mib, &task_id)?
        };
        #[cfg(unix)]
        {
            metadata.memory_policy = memory_monitor
                .as_ref()
                .map(|monitor| monitor.policy.clone());
        }
        #[cfg(windows)]
        let mut windows_job =
            super::super::memory_limit::windows::Job::prepare(memory_limit_mib, &task_id)?;
        #[cfg(target_os = "linux")]
        let project_controls = super::super::control_rollback::Capture::for_plan(
            &spawn_plan,
            &canonical_project_root,
            &task_layout.dirs.control,
            &mut metadata,
        );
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
        self.record_start(&mut metadata, &paths, &canonical_project_root)?;

        let settings_watch = aft_base::settings_notes::take_command();
        if let Some(watch) = &settings_watch {
            watch.starts();
        }
        let mut spawned_pgid = None;
        let mut payload_may_have_run = false;
        let spawned = loop {
            // Attach may choose sampling; publish that policy before opening the gate.
            #[cfg(unix)]
            let mut publish_memory_policy = |policy: &super::super::memory_limit::MemoryPolicy| {
                metadata.memory_policy = Some(policy.clone());
                self.persist_task(&paths, &metadata)
                    .map_err(|error| error.to_string())
            };
            #[cfg(windows)]
            let mut publish_job = |assigned, pid| {
                self.persist_windows_launch(&mut metadata, &paths, assigned, pid, memory_limit_mib)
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
                &mut payload_may_have_run,
                #[cfg(unix)]
                &mut memory_monitor,
                #[cfg(unix)]
                &mut publish_memory_policy,
                #[cfg(windows)]
                &mut windows_job,
                #[cfg(windows)]
                &mut publish_job,
                defer_bootstrap,
                scope.as_ref().map(|scope| (scope, memory_limit_mib)),
            );
            // The scope could not be created; the command never ran, so it
            // starts again without one, as a piped task does.
            #[cfg(target_os = "linux")]
            if scope.is_some()
                && spawned.as_ref().err().map(String::as_str) == Some(PTY_SCOPE_RETRY)
            {
                scope = None;
                match Self::prepare_memory_limit(memory_limit_mib, &task_id) {
                    Ok(monitor) => memory_monitor = monitor,
                    Err(error) => break Err(error),
                }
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
                #[cfg(windows)]
                if let Some(job) = windows_job.as_ref().filter(|_| metadata.windows_job) {
                    let _ = job.terminate();
                }
                tracing::warn!(task_id = %task_id, error = %error, "failed to spawn a background bash task with a PTY");
                let error = if !payload_may_have_run {
                    super::super::start_error::text(error, false)
                } else {
                    error
                };
                metadata.pgid = spawned_pgid;
                metadata.command_not_started = !payload_may_have_run;
                let error = self.finish_local_launch_failure(
                    &mut metadata,
                    &paths,
                    canonical_project_root,
                    &error,
                    &completion_secrets.values,
                );
                return Err(if payload_may_have_run {
                    RegistryError::AfterStart(error)
                } else {
                    RegistryError::Operation(error)
                });
            }
        };

        if !defer_bootstrap {
            super::super::note_command_started();
        }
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
                    &error.to_string(),
                    &completion_secrets.values,
                ));
            }
            #[cfg(any(test, feature = "test-support"))]
            self.wait_before_bootstrap_release_for_test(&task_id);
        }

        #[cfg(windows)]
        let memory_monitor =
            scope_spawn::windows_memory_monitor(memory_limit_mib, windows_job.as_ref());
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
            metadata.restart_time_used();
            metadata.pgid = None;
        }
        if let Err(error) = self.persist_task(&paths, &metadata) {
            if defer_bootstrap {
                let _ = crate::gh_shim_speech::service::revoke_task_records(&session_id, &task_id);
                return Err(self.fail_deferred_pty_start(
                    &mut runtime,
                    &mut metadata,
                    &paths,
                    &error.to_string(),
                    &completion_secrets.values,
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
                    &error.agent_text(),
                    &completion_secrets.values,
                ));
            }
        }

        let terminal_reader_done = Arc::clone(&runtime.reader_done);
        let task = Arc::new(BgTask {
            #[cfg(windows)]
            local_secret_job: Mutex::new(None),
            #[cfg(windows)]
            local_secret_job_released: std::sync::Condvar::new(),
            local_secret_listeners: Mutex::new(Some(Vec::new())),
            #[cfg(windows)]
            windows_job,
            start_view: Mutex::new(None),
            #[cfg(unix)]
            provider_preflight: Mutex::new(None),
            changed_files: crate::bash_changed_files::current(),
            settings_watch,
            #[cfg(target_os = "linux")]
            control_rollback: Mutex::new(project_controls),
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
            started: Instant::now(),
            recorded_started_at: metadata.started_at,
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
            terminal_notification: Mutex::default(),
            terminal_notification_sent: Default::default(),
            notice_registry: Mutex::new(None),
            exit_marker_probe: Mutex::new(Default::default()),
            poll_artifacts: Default::default(),
            #[cfg(unix)]
            adopted_exit: Mutex::new(Default::default()),
            terminal_persist_dirty: AtomicBool::new(false),
            timeout_kill_queued: AtomicBool::new(false),
            kill_settled: std::sync::Condvar::new(),
            descendant_sample_saved: std::sync::Condvar::new(),
            remote_cancel_notify: tokio::sync::Notify::new(),
            remote_control: Default::default(),
            person_stopped: Default::default(),
            local_capture_command: Default::default(),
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
                runtime: TaskRuntime::Pty(Some(runtime)),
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
                buffer: BgBuffer::registered(&paths, BgMode::Pty),
                display_text_cache: Default::default(),
                terminal_output_cache: None,
                agent_terminal_preview: None,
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
        self.enter_watchdog(&task)?;
        super::super::hard_kill_timer::arm(self, &task);

        drop(_admission);
        if defer_bootstrap {
            // The command itself starts only now.
            if let Some(watch) = &task.settings_watch {
                watch.starts();
            }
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
                super::super::note_command_started();
            }
        }

        secret_launch.commit();
        Ok(task_id)
    }

    fn fail_deferred_pty_start(
        &self,
        runtime: &mut super::super::pty_runtime::PtyRuntime,
        metadata: &mut PersistedTask,
        paths: &TaskPaths,
        error: &str,
        secrets: &crate::log_redact::SecretValues,
    ) -> RegistryError {
        runtime.abort_bootstrap();
        self.inner
            .memory_monitors
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&metadata.task_id);
        crate::gh_shim_ticket::revoke_task(&metadata.task_id);
        let root = canonicalized_path(
            metadata
                .project_root
                .as_deref()
                .unwrap_or(&metadata.workdir),
        );
        metadata.command_not_started = true;
        self.finish_local_launch_failure(metadata, paths, root, error, secrets)
            .into()
    }
}
