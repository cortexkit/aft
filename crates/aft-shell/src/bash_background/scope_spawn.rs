use super::*;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
use std::process::{Command, Stdio};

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
    capture_pipeline_status: bool,
    #[cfg(unix)] memory_gated: bool,
    #[cfg(windows)] job: &mut Option<Arc<super::super::memory_limit::windows::Job>>,
    scope: Option<&super::super::task_scope::ScopeLaunch>,
    #[cfg(unix)] identity_gate: LocalIdentityGate,
) -> Result<Child, String> {
    #[cfg(windows)]
    let _ = capture_pipeline_status;
    #[cfg(not(windows))]
    let _ = (command, shell, memory_gated);
    #[cfg(not(windows))]
    {
        use std::os::fd::AsRawFd;

        let stdout = io_handles
            .clone_file(TaskArtifact::Stdout)
            .map_err(|e| format!("failed to clone stdout capture handle: {e}"))?;
        let stderr = io_handles
            .clone_file(TaskArtifact::Stderr)
            .map_err(|e| format!("failed to clone stderr capture handle: {e}"))?;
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
        let pipeline_shell = super::super::process::pipeline_shell_kind(shell_path).unwrap_or("");
        // Native launchers disable path-based pipeline capture. Ordinary/host
        // children can publish in io after the user's pipeline exits without
        // giving native shells a path grant to their capture files.
        let pipeline_status_path = if capture_pipeline_status {
            paths.pipeline_status.as_os_str().to_owned()
        } else {
            OsString::new()
        };
        let base_executable = PathBuf::from("/bin/sh");
        let base_args = vec![
            OsString::from("-c"),
            payload.wrapper_text.clone(),
            OsString::from("aft-payload-wrapper"),
            shell_path.as_os_str().to_os_string(),
            payload.command_text.clone(),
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
        ];
        let (executable, args) = if let Some(scope) = scope {
            scope.argv(&base_executable, &base_args)
        } else {
            (base_executable, base_args)
        };
        let (mut child_command, profile_handle) = crate::sandbox_spawn::detached_command_for_plan(
            spawn_plan,
            executable.as_os_str(),
            &args,
            &paths.json,
            crate::sandbox_spawn::CHILD_EXIT_FD,
            crate::sandbox_spawn::CHILD_FAILURE_FD,
        )?;
        child_command.current_dir(workdir);
        crate::agent_child_env::apply_to_command(&mut child_command, env);
        crate::sandbox_spawn::apply_sandbox_environment(spawn_plan, &mut child_command, env);
        let child = crate::sandbox_spawn::spawn_detached_for_plan(
            spawn_plan,
            &mut child_command,
            env,
            &crate::posix_spawn::PipeIo {
                gated_stdin: matches!(identity_gate, LocalIdentityGate::Required),
                stdout: &stdout,
                stderr: &stderr,
                exit: exit.as_raw_fd(),
                failure: failure.as_raw_fd(),
            },
        )
        .map_err(|error| {
            super::super::format_spawn_failure(
                "failed to spawn background bash command",
                Path::new(child_command.get_program()),
                child_command.get_current_dir().unwrap_or(workdir),
                error,
            )
        });
        drop((payload, exit, failure, profile_handle));
        child
    }
    #[cfg(windows)]
    {
        let _ = (shell_path, scope);
        match spawn_plan {
            SpawnPlan::Unsandboxed | SpawnPlan::RelaxedUnenforced | SpawnPlan::Host { .. } => {}
            SpawnPlan::Refused { code, .. } => return Err((*code).to_string()),
            SpawnPlan::Launcher { .. } => return Err("sandbox_unavailable".to_string()),
        }
        let candidates = crate::windows_shell::bash_tool_candidates(shell);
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
        let with_breakaway =
            FLAG_CREATE_NO_WINDOW | FLAG_CREATE_NEW_PROCESS_GROUP | FLAG_CREATE_BREAKAWAY_FROM_JOB;
        let without_breakaway = FLAG_CREATE_NO_WINDOW | FLAG_CREATE_NEW_PROCESS_GROUP;
        use crate::windows_shell::{CandidateFailure, PipedAttemptError};
        let attempt =
            crate::windows_shell::spawn_piped_candidates(&candidates, |shell, breakaway| {
                let flags = if breakaway {
                    with_breakaway
                } else {
                    without_breakaway
                };
                // Each attempt consumes its Stdio wrappers, so clone the retained
                // exclusive capture handles rather than reopening output paths.
                let stdout = io_handles.clone_file(TaskArtifact::Stdout).map_err(|e| {
                    PipedAttemptError::Setup(format!("failed to clone stdout capture handle: {e}"))
                })?;
                let stderr = io_handles.clone_file(TaskArtifact::Stderr).map_err(|e| {
                    PipedAttemptError::Setup(format!("failed to clone stderr capture handle: {e}"))
                })?;
                let (mut cmd, waiter_environment) = detached_shell_command_for(
                    shell.clone(),
                    command,
                    &paths.exit,
                    paths,
                    flags,
                    job,
                    workdir,
                    env,
                )
                .map_err(PipedAttemptError::Setup)?;
                cmd.current_dir(workdir)
                    .stdin(if job.is_some() {
                        Stdio::piped()
                    } else {
                        Stdio::null()
                    })
                    .stdout(Stdio::from(stdout))
                    .stderr(Stdio::from(stderr));
                crate::agent_child_env::apply_to_command(&mut cmd, env);
                crate::sandbox_spawn::apply_sandbox_environment(spawn_plan, &mut cmd, env);
                if let Some((key, value)) = waiter_environment {
                    cmd.env(key, value);
                }
                if let Some((key, value)) = shell.wrapper_environment(command) {
                    cmd.env(key, value);
                }
                cmd.spawn().map_err(PipedAttemptError::Spawn)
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
fn detached_shell_command_for(
    shell: crate::windows_shell::WindowsShell,
    command: &str,
    exit_path: &Path,
    paths: &TaskPaths,
    creation_flags: u32,
    job: &mut Option<Arc<super::super::memory_limit::windows::Job>>,
    workdir: &Path,
    environment: &HashMap<String, String>,
) -> Result<(Command, Option<(String, String)>), String> {
    use crate::windows_shell::WindowsShell;
    // User command text stays in a private file. Only generated loader text
    // and paths are transported to the shell and its exit-status waiter.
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
    let wrapper_body = if job.is_some() && matches!(shell, WindowsShell::Cmd) {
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
            // POSIX shells read the wrapper as a script file.
            cmd.arg(&wrapper_path);
        }
    }

    let mut waiter_environment = None;
    if job.is_some() && matches!(shell, WindowsShell::Posix(_)) {
        match super::super::windows_waiter::require_gated_posix(
            cmd.get_program(),
            &wrapper_path,
            paths,
            workdir,
            environment,
            false,
        ) {
            Ok(waiter) => {
                cmd = Command::new(waiter.program);
                cmd.args(waiter.args);
                waiter_environment = Some(waiter.environment);
            }
            Err(error) => {
                super::super::memory_limit::windows::without_job(job, &paths.task_id, &error)
            }
        }
    } else if matches!(shell, WindowsShell::Pwsh | WindowsShell::Powershell) {
        let args = cmd.get_args().map(OsString::from).collect::<Vec<_>>();
        if let Some(waiter) = super::super::windows_waiter::wrap(
            cmd.get_program(),
            &args,
            paths,
            workdir,
            environment,
            false,
            job.is_some(),
        )
        .map_err(|error| format!("failed to prepare PowerShell waiter: {error}"))?
        {
            cmd = Command::new(waiter.program);
            cmd.args(waiter.args);
            waiter_environment = Some(waiter.environment);
        } else {
            super::super::memory_limit::windows::without_job(
                job,
                &paths.task_id,
                "PowerShell's cmd.exe starter cannot carry the invocation",
            );
            shell
                .write_direct_wrapper(command, exit_path, &wrapper_path, false)
                .map_err(|error| format!("failed to write direct PowerShell wrapper: {error}"))?;
        }
    }

    // Win32 process creation flags. Caller selects whether to include
    // CREATE_BREAKAWAY_FROM_JOB — see `detached_shell_command_for` callers
    // for the breakaway-fallback strategy.
    cmd.creation_flags(creation_flags);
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
        // after sending the gate token.
        self.persist_task(paths, metadata)
            .map_err(|error| error.to_string())
    }
}
