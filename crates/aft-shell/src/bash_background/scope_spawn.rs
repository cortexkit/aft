use super::*;
#[cfg(unix)]
use crate::bash_background::scope_start::ManagerSession;
#[cfg(windows)]
use crate::process_spawn::CommandExt as _;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
use std::process::{Command, Stdio};

pub(super) fn attach_sandbox_metadata(metadata: &mut PersistedTask, spawn_plan: &SpawnPlan) {
    metadata.sandbox_native = spawn_plan.is_native_launcher();
    metadata.app_launch_denied = spawn_plan.enforced_level().is_some();
    metadata.sandbox_temp_dir = spawn_plan.temp_dir().map(Path::to_path_buf);
    #[cfg(windows)]
    {
        metadata.windows_change_scope = spawn_plan.changed_files_read_profile().and_then(
            crate::bash_background::sandbox_refusal::windows_changes::AtLaunch::from_profile,
        );
    }
    #[cfg(unix)]
    {
        metadata.sandbox_confines_saved_keys = spawn_plan.confines_saved_keys();
        metadata.sandbox_saved_key_raised = spawn_plan.saved_key_raised_sandbox();
    }
}

pub(super) fn write_unenforced_sandbox_warning(
    plan: &SpawnPlan,
    handles: &TaskIoHandles,
    artifact: TaskArtifact,
) -> Result<(), String> {
    let Some(warning) = plan.unenforced_warning() else {
        return Ok(());
    };
    // Write before the child starts, using the same capture handle offset so
    // both pipes and PTYs retain the warning alongside the command's output.
    handles
        .clone_file(artifact)
        .and_then(|mut file| file.write_all(warning.as_bytes()))
        .map_err(|error| format!("failed to report unenforced sandbox denies: {error}"))
}

/// Spawn a detached background bash child process.
///
/// On Unix `/bin/sh` runs the wrapper and invokes the resolved payload shell.
/// On Windows the wrapper uses the shell selected for permission scanning; a
/// retry may drop the job breakaway flag, but never changes the shell.
pub(super) fn spawn_detached_child(
    spawn_plan: &SpawnPlan,
    command: &str,
    shell: super::super::BashShell,
    shell_path: &Path,
    paths: &TaskPaths,
    workdir: &Path,
    env: &HashMap<String, String>,
    io_handles: &mut TaskIoHandles,
    masks: Option<&crate::local_secret::scrub::Sessions>,
    #[cfg(any(target_os = "linux", target_os = "macos"))] wants_handover: bool,
    session_id: &str,
    capture_pipeline_status: bool,
    #[cfg(unix)] guard_empty_paths: bool,
    #[cfg(unix)] memory_gated: bool,
    #[cfg(windows)] suspend: bool,
    #[cfg(windows)] memory_capped: bool,
    #[cfg(windows)] mxc_memory_limit: Option<u64>,
    scope: Option<&super::super::task_scope::ScopeLaunch>,
    #[cfg(unix)] identity_gate: LocalIdentityGate,
    #[cfg(any(target_os = "linux", target_os = "macos"))] door_path: Option<&std::ffi::OsStr>,
    #[cfg(unix)] reader: &mut Option<crate::local_secret::scrub::ReaderProcess>,
    #[cfg(windows)] local_secret_job: Option<&crate::local_secret::windows_job::WindowsJob>,
    #[cfg(windows)] local_proxy: Option<&super::super::secrets::SharedRuntime>,
) -> Result<Child, String> {
    #[cfg(windows)]
    let _ = capture_pipeline_status;
    #[cfg(not(windows))]
    let _ = memory_gated;
    #[cfg(not(windows))]
    {
        use std::os::fd::AsRawFd;

        let stdout = io_handles
            .clone_file(TaskArtifact::Stdout)
            .map_err(|e| format!("failed to clone stdout capture handle: {e}"))?;
        let stderr = io_handles
            .clone_file(TaskArtifact::Stderr)
            .map_err(|e| format!("failed to clone stderr capture handle: {e}"))?;
        *reader = None;
        if crate::local_secret::sudo::pending() {
            use crate::local_secret::refusal::Program;
            // The card can release a password to sudo itself even if no
            // earlier password has been registered for this chat.
            let masks = masks.ok_or("sudo requires local output masking")?;
            let (stdout, stderr) = masks
                .pipe_output(session_id, &paths.task_id, stdout, stderr)
                .map_err(|error| format!("failed to create masked sudo output pipes: {error}"))?;
            crate::local_secret::sudo::name_task(&paths.task_id);
            let give_way = crate::give_way::requested(env);
            return crate::local_secret::sudo::spawn(
                command,
                workdir,
                &paths.session_dir,
                stdout,
                stderr,
                give_way,
            )
            .map_err(|refusal| {
                crate::local_secret::sudo::record_spawn_refusal(refusal);
                format!("{}: {}", refusal.code(), refusal.render_for(Program::Sudo))
            })?
            .ok_or_else(|| "sudo_not_started: sudo handoff disappeared".to_owned());
        }
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(args) = crate::local_secret::program_input::launch_args() {
            return super::super::program_input::spawn_image(
                spawn_plan,
                &args,
                shell_path,
                paths,
                workdir,
                io_handles,
                masks,
                session_id,
                reader,
                [stdout, stderr],
                scope,
            );
        }
        let launch = |mut masks: Option<crate::local_secret::scrub::LaunchMasks<'_>>| {
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            let wants_handover = false;
            let [stdout, stderr] =
                if let Some(masks) = masks.as_mut().filter(|m| m.has_mask() || wants_handover) {
                    let required = masks.has_mask();
                    let mut capture = |outputs| {
                        let (lock, probe) = super::super::detached_output::create(paths)?;
                        masks.capture(&paths.task_id, outputs, lock, probe)
                    };
                    if required {
                        let (writers, process) = capture([stdout, stderr]).map_err(|error| {
                            format!("failed to start masked output reader: {error}")
                        })?;
                        *reader = Some(process);
                        writers
                    } else {
                        // Keep the original handles for the ordinary launch
                        // if the optional reader cannot be started.
                        match (|| capture([stdout.try_clone()?, stderr.try_clone()?]))() {
                            Ok((writers, process)) => {
                                *reader = Some(process);
                                writers
                            }
                            Err(_) => [stdout, stderr],
                        }
                    }
                } else {
                    [stdout, stderr]
                };
            let output_reader = reader.is_some();
            let identity_gate = if output_reader {
                LocalIdentityGate::Required
            } else {
                identity_gate
            };
            let prepared = spawn_plan
                .prepared_task()
                .ok_or_else(|| "background task payload was not prepared".to_string())?;
            let payload = prepared.invocation()?;
            let exit = io_handles
                .inheritable_file(TaskArtifact::Exit)
                .map_err(|e| format!("failed to inherit exit marker handle: {e}"))?;
            let failure = io_handles
                .inheritable_file(TaskArtifact::SandboxUnavailable)
                .map_err(|e| format!("failed to inherit sandbox failure marker handle: {e}"))?;
            let shell_path = spawn_plan.host_shell_path().unwrap_or(shell_path);
            let pipeline_shell =
                super::super::process::pipeline_shell_kind(shell_path).unwrap_or("");
            // Native launchers disable path-based pipeline capture. Ordinary/host
            // children can publish in io after the user's pipeline exits without
            // giving native shells a path grant to their capture files.
            let pipeline_status_path = if capture_pipeline_status {
                paths.pipeline_status.as_os_str().to_owned()
            } else {
                OsString::new()
            };
            let base_executable = PathBuf::from("/bin/sh");
            let payload_command = payload
                .command_text
                .to_str()
                .expect("prepared command is UTF-8");
            let payload_command = if guard_empty_paths && !shell.is_powershell() {
                super::super::process::guard_posix_paths(payload_command, spawn_plan, env)
            } else {
                std::borrow::Cow::Borrowed(payload_command)
            };
            // The wrapper text itself travels in the environment (set below), so
            // the command line stays short in process listings.
            let base_args = super::super::process::payload_wrapper_args(vec![
                shell_path.as_os_str().to_os_string(),
                OsString::from(super::super::process::shell_command_text(
                    shell,
                    &payload_command,
                )),
                OsString::from(crate::sandbox_spawn::CHILD_EXIT_FD.to_string()),
                pipeline_status_path,
                OsString::from(pipeline_shell),
                OsString::from(match identity_gate {
                    LocalIdentityGate::Required => "wait-for-identity",
                    LocalIdentityGate::CommittedFallback => "",
                }),
                #[cfg(target_os = "linux")]
                super::super::process::oom_priority_marker(spawn_plan.temp_dir(), &paths.io_dir)
                    .into_os_string(),
            ]);
            let manager_session = scope.map(|_| ManagerSession::for_plan(spawn_plan, env));
            // `systemd-run` goes around the sandbox launcher: it needs the user's
            // session bus, which a sandboxed command must not reach.
            let (mut child_command, report) = crate::sandbox_spawn::detached_command_for_plan(
                spawn_plan,
                base_executable.as_os_str(),
                &base_args,
                &paths.json,
                crate::sandbox_spawn::CHILD_EXIT_FD,
                crate::sandbox_spawn::CHILD_FAILURE_FD,
                |program, args| match (scope, &manager_session) {
                    (Some(scope), Some(session)) => {
                        let (program, args) = session.with_command_environment(&program, args);
                        scope.argv(&program, &args, output_reader)
                    }
                    _ => (program, args),
                },
            )?;
            io_handles.launch_report = report;
            child_command.current_dir(workdir);
            crate::agent_child_env::apply_to_command(&mut child_command, env);
            crate::sandbox_spawn::apply_sandbox_environment(spawn_plan, &mut child_command, env);
            for (name, value) in manager_session.iter().flat_map(|s| s.launcher_variables()) {
                match value {
                    Some(value) => child_command.env(name, value),
                    None => child_command.env_remove(name),
                };
            }
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(path) = door_path {
                child_command.env("PATH", path);
            }
            // After the plan's environment, which may clear everything set before.
            child_command.env(
                super::super::process::PAYLOAD_WRAPPER_ENV,
                &payload.wrapper_text,
            );
            // Closes here with the end of this function. The runtime keeps its own until
            // the command has started.
            let helper_channel = spawn_plan.helper_channel();
            let child = super::super::start_error::or_injected(|| {
                crate::sandbox_spawn::spawn_detached_for_plan(
                    spawn_plan,
                    &mut child_command,
                    env,
                    &crate::posix_spawn::PipeIo {
                        gated_stdin: matches!(identity_gate, LocalIdentityGate::Required),
                        stdout: &stdout,
                        stderr: &stderr,
                        exit: exit.as_raw_fd(),
                        failure: failure.as_raw_fd(),
                        channel: helper_channel.as_ref().map(AsRawFd::as_raw_fd),
                    },
                )
            })
            .map_err(|error| {
                super::super::format_spawn_failure(
                    "failed to spawn background bash command",
                    Path::new(child_command.get_program()),
                    child_command.get_current_dir().unwrap_or(workdir),
                    error,
                )
            });
            drop((payload, exit, failure));
            child
        };
        if let Some(masks) = masks {
            masks.with_launch_masks(session_id, |masks| launch(Some(masks)))
        } else {
            launch(None)
        }
    }
    #[cfg(windows)]
    {
        let _ = (shell_path, scope);
        match spawn_plan {
            SpawnPlan::Unsandboxed | SpawnPlan::Unenforced { .. } => {}
            SpawnPlan::Host { .. } => {
                return Err(crate::sandbox_spawn::sandbox_escape::UNAVAILABLE.to_owned());
            }
            SpawnPlan::WindowsHost(_) => {
                return crate::sandbox_spawn::windows_host::spawn_supervisor(
                    io_handles,
                    crate::give_way::creation_flags(env),
                )
                .map(Into::into)
                .map_err(|error| {
                    tracing::warn!(error = %error, "could not start the approved host supervisor");
                    crate::sandbox_spawn::sandbox_escape::UNAVAILABLE.to_owned()
                });
            }
            SpawnPlan::Refused { code, .. } => return Err((*code).to_string()),
            SpawnPlan::Launcher {
                profile,
                launcher_path,
                ..
            } => {
                return crate::sandbox_spawn::windows_mxc::spawn(
                    spawn_plan,
                    profile,
                    launcher_path,
                    command,
                    shell,
                    paths,
                    workdir,
                    env,
                    io_handles,
                    mxc_memory_limit,
                    local_secret_job.zip(local_proxy),
                )
                .map(Into::into);
            }
        }
        let candidates = crate::windows_shell::bash_tool_candidates(shell);
        let ssh_client = local_proxy.and_then(|runtime| {
            runtime
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .ssh_client()
        });
        // Win32 process creation flags. We try with CREATE_BREAKAWAY_FROM_JOB
        // first (so the bg child outlives the AFT process when AFT is killed),
        // then fall back without it for environments where the parent is in a
        // Job Object that doesn't grant `JOB_OBJECT_LIMIT_BREAKAWAY_OK`. CI
        // runners (GitHub Actions windows-2022) and some MDM-managed corp
        // environments hit this — `CreateProcess` returns Access Denied (5).
        // Without breakaway, the child still runs detached but will be torn
        // down with the parent if the parent process group is signaled.
        //
        // CREATE_NO_WINDOW avoids a visible console while retaining the
        // hidden console services PowerShell needs for reliable redirected
        // stdout/stderr. DETACHED_PROCESS can drop redirected output.
        const FLAG_CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const FLAG_CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        const FLAG_CREATE_NO_WINDOW: u32 = 0x0800_0000;
        use windows_sys::Win32::System::Threading::CREATE_SUSPENDED;
        let without_breakaway = FLAG_CREATE_NO_WINDOW
            | FLAG_CREATE_NEW_PROCESS_GROUP
            | crate::give_way::creation_flags(env)
            | if suspend { CREATE_SUSPENDED } else { 0 };
        let with_breakaway = without_breakaway | FLAG_CREATE_BREAKAWAY_FROM_JOB;
        use crate::windows_shell::{CandidateFailure, PipedAttemptError};
        let mut warned_about_waiter = false;
        let attempt =
            crate::windows_shell::spawn_piped_candidates(&candidates, |shell, breakaway| {
                let flags = windows_secret_creation_flags(
                    if breakaway {
                        with_breakaway
                    } else {
                        without_breakaway
                    },
                    local_secret_job.is_some(),
                );
                // Each attempt consumes its Stdio wrappers, so clone the retained
                // exclusive capture handles rather than reopening output paths.
                let stdout = io_handles.clone_file(TaskArtifact::Stdout).map_err(|e| {
                    PipedAttemptError::Setup(format!("failed to clone stdout capture handle: {e}"))
                })?;
                let stderr = io_handles.clone_file(TaskArtifact::Stderr).map_err(|e| {
                    PipedAttemptError::Setup(format!("failed to clone stderr capture handle: {e}"))
                })?;
                let (stdout, stderr) = if let Some(masks) = masks {
                    masks
                        .pipe_output(session_id, &paths.task_id, stdout, stderr)
                        .map_err(|error| {
                            PipedAttemptError::Setup(format!(
                                "failed to create masked output pipes: {error}"
                            ))
                        })?
                } else {
                    (stdout, stderr)
                };
                let ssh_folder = ssh_client
                    .as_ref()
                    .filter(|_| matches!(shell, crate::windows_shell::WindowsShell::Posix(_)))
                    .and_then(|client| client.bash_path_entry());
                let with_ssh = ssh_folder
                    .map(|folder| crate::windows_shell::with_first_path_entry(command, &folder));
                let command = with_ssh.as_deref().unwrap_or(command);
                let (mut cmd, waiter_environment) = detached_shell_command_for(
                    shell,
                    command,
                    paths,
                    spawn_plan,
                    workdir,
                    env,
                    memory_capped,
                    &mut warned_about_waiter,
                )
                .map_err(PipedAttemptError::Setup)?;
                let stdin = if matches!(shell, crate::windows_shell::WindowsShell::Posix(_)) {
                    // A native Windows reader started by Git Bash can block on
                    // inherited NUL even when Bash itself sees EOF. Close the
                    // pipe writer before launch so no descendant can inherit it.
                    let (reader, writer) = std::io::pipe().map_err(|e| {
                        PipedAttemptError::Setup(format!("failed to create EOF stdin pipe: {e}"))
                    })?;
                    drop(writer);
                    Stdio::from(reader)
                } else {
                    Stdio::null()
                };
                cmd.current_dir(workdir)
                    .creation_flags(flags)
                    .stdin(stdin)
                    .stdout(Stdio::from(stdout))
                    .stderr(Stdio::from(stderr));
                crate::agent_child_env::apply_to_command(&mut cmd, env);
                crate::sandbox_spawn::apply_sandbox_environment(spawn_plan, &mut cmd, env);
                if let Some(runtime) = local_proxy {
                    crate::sandbox_spawn::proxy_variables::remove_from_command(
                        spawn_plan, &mut cmd, env,
                    );
                    runtime
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .configure_command(&mut cmd, env);
                }
                if let Some((name, value)) = ssh_client.as_ref().and_then(|client| {
                    client.git_variable(|name| {
                        std::env::var_os(name).is_some()
                            || env.keys().any(|key| key.eq_ignore_ascii_case(name))
                    })
                }) {
                    cmd.env(name, value);
                }
                if let Some((key, value)) = waiter_environment {
                    cmd.env(key, value);
                }
                if let Some((key, value)) = shell.wrapper_environment(command) {
                    cmd.env(key, value);
                }
                let mut child = cmd.spawn_locked().map_err(PipedAttemptError::Spawn)?;
                if let Some(job) = local_secret_job {
                    // A memory-limited launch resumes the thread itself after
                    // its own job setup, so only assign the child here.
                    let assigned = if suspend {
                        job.assign_keeping_suspended(&mut child)
                    } else {
                        job.assign_and_resume(&mut child)
                    };
                    assigned.map_err(|error| {
                        PipedAttemptError::Setup(format!(
                            "failed to contain suspended shell in call Job: {error}"
                        ))
                    })?;
                }
                Ok(child)
            });
        match attempt {
            Ok((child, _, without_breakaway)) => {
                if without_breakaway {
                    crate::slog_info!(
                        "background bash spawn: CREATE_BREAKAWAY_FROM_JOB rejected \
                        (likely a restrictive Job Object — CI sandbox or MDM policy). \
                        Spawned without breakaway; the bg task will be torn down if the \
                        AFT process group is killed."
                    );
                }
                Ok(child.into())
            }
            Err(CandidateFailure::Stopped {
                error: PipedAttemptError::Setup(message),
                ..
            }) => Err(message),
            Err(CandidateFailure::Stopped {
                index,
                error: PipedAttemptError::Spawn(error),
            }) => Err(super::super::format_spawn_failure(
                &format!(
                    "failed to spawn background bash command via {}",
                    candidates[index].binary()
                ),
                Path::new(candidates[index].binary().as_ref()),
                workdir,
                error,
            )),
            Err(CandidateFailure::Exhausted { last }) => {
                let names = candidates
                    .iter()
                    .map(|shell| shell.binary())
                    .collect::<Vec<_>>();
                let context = format!("failed to spawn background bash command: no Windows shell could be spawned. PATH-probed candidates: {names:?}");
                match last {
                    Some((index, PipedAttemptError::Spawn(error))) => {
                        Err(super::super::format_spawn_failure(
                            &context,
                            Path::new(candidates[index].binary().as_ref()),
                            workdir,
                            format!("{}: {error}", candidates[index].binary()),
                        ))
                    }
                    _ => Err(format!("{context}: no candidates were attempted")),
                }
            }
        }
    }
}

#[cfg(windows)]
pub(super) fn windows_secret_creation_flags(flags: u32, has_job: bool) -> u32 {
    if has_job {
        flags | windows_sys::Win32::System::Threading::CREATE_SUSPENDED
    } else {
        flags
    }
}

#[cfg(windows)]
fn detached_shell_command_for(
    shell: &crate::windows_shell::WindowsShell,
    command: &str,
    paths: &TaskPaths,
    spawn_plan: &SpawnPlan,
    workdir: &Path,
    env: &HashMap<String, String>,
    memory_capped: bool,
    warned_about_waiter: &mut bool,
) -> Result<(Command, Option<(String, String)>), String> {
    use super::super::windows_waiter;
    use crate::windows_shell::WindowsShell;
    // The command line carries only the private wrapper path and generated
    // loader arguments, not the user command text.
    let wrapper_ext = match shell {
        WindowsShell::Pwsh | WindowsShell::Powershell => "ps1",
        WindowsShell::Cmd => "bat",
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
    let mut cmd = Command::new(shell.launch_program());
    let mut waiter_environment = None;
    match shell {
        WindowsShell::Pwsh | WindowsShell::Powershell => {
            cmd.args(["-NoLogo", "-ExecutionPolicy", "Bypass"]);
            cmd.args(shell.wrapper_file_args(&wrapper_path));
            let args = cmd
                .get_args()
                .map(|arg| arg.to_os_string())
                .collect::<Vec<_>>();
            let overlong_environment = windows_waiter::exceeds_environment_limit(
                spawn_plan,
                cmd.get_program(),
                &args,
                paths,
                workdir,
                env,
            )?;
            let (waiter, fallback, refusal) = if overlong_environment {
                (
                    None,
                    "cmd.exe's starter cannot keep an oversized child environment variable",
                    windows_waiter::STARTER_PATH_REFUSAL,
                )
            } else {
                (
                    windows_waiter::wrap(
                        cmd.get_program(),
                        &args,
                        paths,
                        workdir,
                        env,
                        false,
                        false,
                    )
                    .map_err(|error| format!("failed to prepare PowerShell waiter: {error}"))?,
                    windows_waiter::POWERSHELL_STARTER_UNAVAILABLE,
                    windows_waiter::POWERSHELL_STARTER_REFUSAL,
                )
            };
            if let Some(waiter) = waiter {
                cmd = Command::new(waiter.program);
                cmd.args(waiter.args);
                waiter_environment = Some(waiter.environment);
            } else {
                if memory_capped {
                    return Err(refusal.into());
                }
                if !std::mem::replace(warned_about_waiter, true) {
                    crate::slog_warn!("Windows bash task {} will launch PowerShell directly without a cmd.exe exit-status waiter: {fallback}", paths.task_id);
                }
            }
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
            // POSIX shells read the wrapper as a script file.
            cmd.arg(&wrapper_path);
        }
    }

    let command = if matches!(shell, WindowsShell::Posix(_)) {
        super::super::process::guard_posix_paths(command, spawn_plan, env)
    } else {
        std::borrow::Cow::Borrowed(command)
    };
    let write = if matches!(shell, WindowsShell::Pwsh | WindowsShell::Powershell)
        && waiter_environment.is_none()
    {
        shell.write_direct_wrapper(&command, &paths.exit, &wrapper_path, false)
    } else {
        shell.write_wrapper(&command, &paths.exit, &wrapper_path)
    };
    write.map_err(|e| format!("failed to write background bash wrapper script: {e}"))?;
    Ok((cmd, waiter_environment))
}

#[cfg(windows)]
pub(super) fn reopen_windows_job(
    metadata: &PersistedTask,
) -> Result<Option<Arc<super::super::memory_limit::windows::Job>>, String> {
    metadata
        .windows_job
        .then(|| {
            super::super::memory_limit::windows::Job::open(
                &metadata.task_id,
                metadata.memory_policy.as_ref().map(|policy| policy.mib),
            )
            .map(Arc::new)
        })
        .transpose()
}

#[cfg(windows)]
pub(super) fn legacy_windows_memory_mib(metadata: &PersistedTask) -> Option<u64> {
    // MXC records its cap in the same format, but its owner has a separate job.
    if metadata.windows_job || metadata.sandbox_native {
        return None;
    }
    let policy = metadata.memory_policy.as_ref()?;
    (policy.kind == super::super::memory_limit::WINDOWS_JOB_KIND
        && policy.cgroup.is_none()
        && policy.mib != 0)
        .then_some(policy.mib)
}

#[cfg(windows)]
pub(super) fn reopen_windows_job_on_replay(
    metadata: &PersistedTask,
) -> Option<Arc<super::super::memory_limit::windows::Job>> {
    if metadata.windows_job {
        return reopen_windows_job(metadata).ok().flatten();
    }
    if metadata.is_terminal() {
        return None;
    }
    let mib = legacy_windows_memory_mib(metadata)?;
    let task_id = &metadata.task_id;
    match super::super::memory_limit::windows::Job::open_legacy_memory_job(task_id, mib) {
        Ok(job) => Some(Arc::new(job)),
        Err(error) => {
            // The old launcher did not keep a handle in the child. Losing
            // the name prevents accounting but does not remove the kernel cap.
            crate::slog_info!(
                "Windows task {task_id} will continue without legacy job memory accounting: {error}"
            );
            None
        }
    }
}

#[cfg(windows)]
pub(super) fn windows_memory_monitor(
    mib: Option<u64>,
    job: Option<&Arc<super::super::memory_limit::windows::Job>>,
) -> Option<super::super::memory_limit::Monitor> {
    let mib = mib.filter(|&mib| mib != 0)?;
    Some(super::super::memory_limit::Monitor::for_windows_job(
        mib,
        Arc::clone(job?),
    ))
}

#[cfg(windows)]
impl BgTaskRegistry {
    pub(super) fn persist_windows_launch(
        &self,
        metadata: &mut PersistedTask,
        paths: &TaskPaths,
        assigned: bool,
        pid: u32,
        mib: Option<u64>,
    ) -> Result<(), String> {
        metadata.windows_job = assigned;
        metadata.child_pid = Some(pid);
        metadata.record_child_identity(pid);
        metadata.memory_policy = mib
            .filter(|&mib| assigned && mib != 0)
            .map(super::super::memory_limit::Monitor::windows_policy);
        // A restart needs the job and child identity even if AFT exits just
        // after releasing the command.
        self.persist_task(paths, metadata)
            .map_err(|error| error.to_string())
    }
}
