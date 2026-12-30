use std::collections::HashMap;
use std::ffi::OsString;
#[cfg(any(windows, test, feature = "test-support"))]
#[cfg(all(test, unix))]
use std::fs;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
#[cfg(any(test, all(unix, feature = "test-support")))]
use std::sync::Mutex;

use portable_pty::PtySize;

use crate::sandbox_spawn::SpawnPlan;

use super::persistence::{ExitMarker, TaskArtifact, TaskIoHandles, TaskPaths};
use super::pty_runtime::{CompletionCoordinator, PtyRuntime};

/// How long PTY setup cleanup waits for a killed child to be reaped. A
/// SIGKILLed child normally exits within milliseconds; the bound only exists so
/// a child that cannot finish exiting turns into a logged error instead of
/// hanging the caller forever.
const PTY_SETUP_REAP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// The error a PTY launch returns when its task scope could not be created
/// before the command was released. The command never ran, so the caller
/// starts it again without a scope.
#[cfg(target_os = "linux")]
pub(crate) const PTY_SCOPE_RETRY: &str =
    "task scope creation failed before the command was released";

/// A PTY child (and, during setup, the PTY master) that setup still owns. If
/// setup fails before handing the child to its waiter thread, dropping this
/// attempts to kill and reap the child within a deadline, logging reap failures.
struct SpawnedPtyChild {
    task_id: String,
    child: Option<Box<dyn portable_pty::Child + Send + Sync>>,
    master: Option<Box<dyn portable_pty::MasterPty + Send>>,
    root: Option<subc_client_rs::AgentCommandRoot>,
}

impl SpawnedPtyChild {
    fn new(
        task_id: String,
        child: Box<dyn portable_pty::Child + Send + Sync>,
        root: Option<subc_client_rs::AgentCommandRoot>,
    ) -> Self {
        Self {
            task_id,
            child: Some(child),
            master: None,
            root,
        }
    }

    /// Signals the child before closing the terminal and reaping it.
    fn kill_and_reap(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        // Dropping a PTY handle is not a termination guarantee: a child can
        // ignore HUP. Setup still owns this child, so kill and reap it here.
        super::registry::log_bash_kill(&self.task_id, child.process_id(), None, "pty_setup_failed");
        #[cfg(unix)]
        kill_group(child.process_id());
        let _ = child.kill();
        // On macOS a session leader's exit waits for its pending terminal
        // output to be read. Closing the master hangs up the terminal and
        // releases that drain before we wait for the child to exit.
        drop(self.master.take());
        if let Err(error) = reap_killed_child(child.as_mut(), PTY_SETUP_REAP_TIMEOUT, self.root) {
            crate::slog_warn!("PTY setup cleanup: {error}");
        }
    }
}

impl Drop for SpawnedPtyChild {
    fn drop(&mut self) {
        drop(self.master.take());
        self.kill_and_reap();
    }
}

#[cfg(unix)]
fn kill_group(pid: Option<u32>) {
    if let Some(pid) = pid {
        unsafe {
            libc::killpg(pid as i32, libc::SIGKILL);
        }
    }
    #[cfg(test)]
    release_write_failure_test::record_signal();
}

/// Reap a child that has already been sent SIGKILL, polling instead of
/// blocking in `wait` so a child that cannot finish exiting surfaces as an
/// error after `timeout` rather than hanging the caller.
fn reap_killed_child(
    child: &mut (dyn portable_pty::Child + Send + Sync),
    timeout: std::time::Duration,
    root: Option<subc_client_rs::AgentCommandRoot>,
) -> Result<(), String> {
    let pid = child.process_id();
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match crate::agent_commands::try_wait_pty(child, root) {
            Ok(Some(_)) => return Ok(()),
            Ok(None) => {}
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(format!("reaping killed PTY child {pid:?} failed: {error}"));
            }
        }
        if std::time::Instant::now() >= deadline {
            return Err(format!(
                "killed PTY child {pid:?} was not reaped within {}ms",
                timeout.as_millis()
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_pty_for_command(
    registry: &super::registry::BgTaskRegistry,
    spawn_plan: &SpawnPlan,
    task_id: &str,
    session_id: &str,
    user_command: &str,
    shell_kind: super::BashShell,
    shell_path: &Path,
    paths: &TaskPaths,
    workdir: &Path,
    env: &HashMap<String, String>,
    rows: u16,
    cols: u16,
    wake_tx: crossbeam_channel::Sender<()>,
    io_handles: &mut TaskIoHandles,
    spawned_pgid: &mut Option<i32>,
    payload_may_have_run: &mut bool,
    #[cfg(unix)] memory_monitor: &mut Option<super::memory_limit::Monitor>,
    #[cfg(unix)] publish_memory_policy: &mut dyn FnMut(
        &super::memory_limit::MemoryPolicy,
    ) -> Result<(), String>,
    #[cfg(windows)] job: &mut Option<Arc<super::memory_limit::windows::Job>>,
    #[cfg(windows)] publish_job: &mut dyn FnMut(bool, u32) -> Result<(), String>,
    defer_bootstrap: bool,
    scope: Option<(&super::task_scope::ScopeLaunch, Option<u64>)>,
) -> Result<PtyRuntime, String> {
    #[cfg(unix)]
    {
        let launch_gated = memory_monitor.is_some() || defer_bootstrap || scope.is_some();
        // A host grant bound the canonical shell as well as its prefixed script.
        // The gate and the direct PTY path must execute that same spelling.
        let shell_path = spawn_plan.host_shell_path().unwrap_or(shell_path);
        let command = if let Some(prepared) = spawn_plan.prepared_task() {
            prepared.command_text()?
        } else {
            user_command
        };
        let command = if shell_kind.is_powershell() {
            std::borrow::Cow::Borrowed(command)
        } else {
            super::process::guard_posix_paths(command, spawn_plan, env)
        };
        let mut args = vec![OsString::from("-c"), OsString::from(command.as_ref())];
        let secret_ready = spawn_plan
            .prepared_task()
            .and_then(|task| task.secret_runtime())
            .is_some();
        // Secret proxy setup and speech sealing may both apply; neither may
        // bypass the shared bootstrap wait before user code runs.
        let launch_token = if launch_gated || secret_ready {
            Some(super::pty_launch_gate::new_token()?)
        } else {
            None
        };
        let program = if launch_token.is_some() {
            let mut gated = vec![
                OsString::from("-c"),
                OsString::from(if secret_ready {
                    super::pty_launch_gate::SECRET_READY_GATE
                } else {
                    super::pty_launch_gate::GATE
                }),
                OsString::from("aft-memory-gate"),
            ];
            if secret_ready {
                // The child can write command scratch, not task-record paths.
                gated.push(
                    spawn_plan
                        .temp_dir()
                        .ok_or(super::secrets::PROXY_UNAVAILABLE)?
                        .join("secret-ready")
                        .into_os_string(),
                );
            }
            gated.push(shell_path.as_os_str().to_owned());
            gated.append(&mut args);
            args = gated;
            std::ffi::OsStr::new("/bin/sh")
        } else {
            shell_path.as_os_str()
        };
        // PTY commands do not use PAYLOAD_WRAPPER. Adjust the outer shell before
        // it execs the existing secret/memory gate or the requested user shell.
        #[cfg(target_os = "linux")]
        let program = {
            let mut wrapped = vec![
                OsString::from("-c"),
                OsString::from(concat!(
                    super::process::shell_oom_priority!("__aft_oom_failure=$1\nshift\n"),
                    "exec \"$@\""
                )),
                OsString::from("aft-oom-priority"),
                super::process::oom_priority_marker(spawn_plan.temp_dir(), &paths.io_dir)
                    .into_os_string(),
                program.to_owned(),
            ];
            wrapped.append(&mut args);
            args = wrapped;
            std::ffi::OsStr::new("/bin/sh")
        };
        // `systemd-run --scope` places itself in the task scope, then runs the
        // command, which waits at the launch gate until placement is confirmed.
        #[cfg(target_os = "linux")]
        let scoped = scope.map(|(scope, _)| {
            let (program, args) = super::scope_start::ManagerSession::for_plan(spawn_plan, env)
                .with_command_environment(Path::new(program), args.clone());
            scope.argv(&program, &args, false)
        });
        #[cfg(target_os = "linux")]
        let (program, args) = match &scoped {
            Some((launcher, wrapped)) => (launcher.as_os_str(), wrapped.clone()),
            None => (program, args),
        };
        try_spawn_pty(
            registry,
            spawn_plan,
            task_id,
            session_id,
            program,
            &args,
            paths,
            workdir,
            env,
            rows,
            cols,
            wake_tx,
            io_handles,
            spawned_pgid,
            payload_may_have_run,
            memory_monitor,
            publish_memory_policy,
            defer_bootstrap,
            scope,
            launch_token.as_deref(),
        )
    }
    #[cfg(windows)]
    {
        let _ = (shell_path, scope);

        let candidates = crate::windows_shell::bash_tool_candidates(shell_kind);
        let attempt = crate::windows_shell::spawn_pty_candidates(&candidates, |shell| {
            use super::memory_limit::windows::without_job;
            use super::windows_waiter;
            use crate::windows_shell::{PtyAttemptError, WindowsShell};
            let wrapper_path = windows_wrapper_path(paths, shell);

            let mut wrapper_env;
            let env = match shell.wrapper_environment(user_command) {
                Some((key, value)) => {
                    wrapper_env = env.clone();
                    // Windows environment names are case-insensitive, but the PTY
                    // builder keeps every spelling, so drop any caller-supplied
                    // variant of the generated key before inserting it.
                    wrapper_env.retain(|name, _| !name.eq_ignore_ascii_case(key));
                    wrapper_env.insert(key.to_string(), value.to_string());
                    &wrapper_env
                }
                None => env,
            };

            let args: Vec<OsString> = shell
                .wrapper_file_args(&wrapper_path)
                .into_iter()
                .map(OsString::from)
                .collect();
            let powershell = matches!(shell, WindowsShell::Pwsh | WindowsShell::Powershell);
            let posix = matches!(shell, WindowsShell::Posix(_));
            let program = shell.launch_program();
            let overlong_environment = if powershell || (posix && job.is_some()) {
                windows_waiter::exceeds_environment_limit(
                    spawn_plan, &program, &args, paths, workdir, env,
                )
                .map_err(PtyAttemptError::Spawn)?
            } else {
                false
            };
            let waiter = if overlong_environment {
                without_job(
                    job,
                    task_id,
                    "cmd.exe's starter cannot keep an oversized child environment variable",
                    windows_waiter::STARTER_PATH_REFUSAL,
                )
                .map_err(PtyAttemptError::Refused)?;
                None
            } else if posix {
                windows_waiter::posix_for_job(
                    &program,
                    &wrapper_path,
                    paths,
                    workdir,
                    env,
                    true,
                    job,
                )
                .map_err(PtyAttemptError::Refused)?
            } else if powershell {
                windows_waiter::wrap(
                    &program,
                    &args,
                    paths,
                    workdir,
                    env,
                    true,
                    job.is_some() || defer_bootstrap,
                )
                .map_err(|error| PtyAttemptError::Wrapper(error.to_string()))?
            } else {
                None
            };
            if powershell && waiter.is_none() {
                without_job(
                    job,
                    task_id,
                    windows_waiter::POWERSHELL_STARTER_UNAVAILABLE,
                    windows_waiter::POWERSHELL_STARTER_REFUSAL,
                )
                .map_err(PtyAttemptError::Refused)?;
            }
            let launch_gated = job.is_some() || defer_bootstrap;
            let memory_file_gate = powershell && waiter.is_none();
            let memory_cmd_waiter = waiter.is_some() || matches!(shell, WindowsShell::Cmd);
            let user_command = if posix {
                super::process::guard_posix_paths(user_command, spawn_plan, env)
            } else {
                std::borrow::Cow::Borrowed(user_command)
            };
            let wrapper = if memory_file_gate {
                shell.write_direct_wrapper(&user_command, &paths.exit, &wrapper_path, launch_gated)
            } else if launch_gated && waiter.is_none() {
                crate::private_storage::write(
                    &wrapper_path,
                    shell.memory_gated_wrapper_bytes(&user_command, &paths.exit),
                )
            } else {
                shell.write_wrapper(&user_command, &paths.exit, &wrapper_path)
            };
            wrapper.map_err(|error| {
                PtyAttemptError::Wrapper(format!("write wrapper {wrapper_path:?}: {error}"))
            })?;
            let (program, args, waiter_environment) = match waiter {
                Some(waiter) => (waiter.program, waiter.args, Some(waiter.environment)),
                None => (program, args, None),
            };
            let mut waiter_env;
            let env = if let Some((key, value)) = waiter_environment {
                waiter_env = env.clone();
                waiter_env.insert(key, value);
                &waiter_env
            } else {
                env
            };

            try_spawn_pty(
                registry,
                spawn_plan,
                task_id,
                session_id,
                &program,
                &args,
                paths,
                workdir,
                env,
                rows,
                cols,
                wake_tx.clone(),
                io_handles,
                spawned_pgid,
                payload_may_have_run,
                job,
                publish_job,
                defer_bootstrap,
                launch_gated,
                memory_file_gate,
                memory_cmd_waiter,
            )
        });
        match attempt {
            Ok((runtime, _)) => Ok(runtime),
            Err(crate::windows_shell::CandidateFailure::Stopped { error, .. }) => Err(error),
            Err(crate::windows_shell::CandidateFailure::Exhausted { last }) => Err(last
                .map(|(_, error)| error)
                .unwrap_or_else(|| "no Windows shell candidates available".into())),
        }
    }
}

#[cfg(windows)]
fn windows_wrapper_path(
    paths: &TaskPaths,
    shell: &crate::windows_shell::WindowsShell,
) -> std::path::PathBuf {
    let extension = match shell {
        crate::windows_shell::WindowsShell::Pwsh
        | crate::windows_shell::WindowsShell::Powershell => "ps1",
        crate::windows_shell::WindowsShell::Cmd => "bat",
        crate::windows_shell::WindowsShell::Posix(_) => "sh",
    };
    let stem = paths
        .json
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("wrapper");
    paths.dir.join(format!("{stem}.{extension}"))
}

#[cfg(windows)]
use crate::windows_shell::PtyAttemptError as PtySpawnError;
#[cfg(unix)]
type PtySpawnError = String;
#[cfg(windows)]
const CMD_PTY_READY_TOKEN: &str = "aft-memory-ready";

#[allow(clippy::too_many_arguments)]
fn try_spawn_pty(
    #[cfg_attr(windows, allow(unused_variables))] registry: &super::registry::BgTaskRegistry,
    spawn_plan: &SpawnPlan,
    task_id: &str,
    session_id: &str,
    program: &std::ffi::OsStr,
    args: &[OsString],
    paths: &TaskPaths,
    workdir: &Path,
    env: &HashMap<String, String>,
    rows: u16,
    cols: u16,
    wake_tx: crossbeam_channel::Sender<()>,
    io_handles: &mut TaskIoHandles,
    spawned_pgid: &mut Option<i32>,
    payload_may_have_run: &mut bool,
    #[cfg(unix)] memory_monitor: &mut Option<super::memory_limit::Monitor>,
    #[cfg(unix)] publish_memory_policy: &mut dyn FnMut(
        &super::memory_limit::MemoryPolicy,
    ) -> Result<(), String>,
    #[cfg(windows)] job: &mut Option<Arc<super::memory_limit::windows::Job>>,
    #[cfg(windows)] publish_job: &mut dyn FnMut(bool, u32) -> Result<(), String>,
    defer_bootstrap: bool,
    #[cfg(unix)] scope: Option<(&super::task_scope::ScopeLaunch, Option<u64>)>,
    #[cfg(unix)] launch_token: Option<&str>,
    #[cfg(windows)] launch_gated: bool,
    #[cfg(windows)] memory_file_gate: bool,
    #[cfg(windows)] memory_cmd_waiter: bool,
) -> Result<PtyRuntime, PtySpawnError> {
    let (mut command, _report) = crate::sandbox_spawn::pty_command_for_plan(
        spawn_plan,
        program,
        args,
        &paths.json,
        workdir,
        env,
    )?;
    crate::agent_child_env::terminal_history::apply(&mut command, env);
    #[cfg(unix)]
    {
        io_handles.launch_report = _report;
    }
    // Set after the plan's environment filtering and credential scrubbing so
    // the gate always receives the token it compares against.
    #[cfg(unix)]
    let command = {
        command.env_remove(super::pty_launch_gate::TOKEN_ENV);
        if let Some(token) = launch_token {
            command.env(super::pty_launch_gate::TOKEN_ENV, token);
        }
        #[cfg(target_os = "linux")]
        if scope.is_some() {
            let session = super::scope_start::ManagerSession::for_plan(spawn_plan, env);
            for (name, value) in session.launcher_variables() {
                match value {
                    Some(value) => command.env(name, value),
                    None => command.env_remove(name),
                }
            }
        }
        command
    };
    let spawn_program = command
        .get_argv()
        .first()
        .cloned()
        .map(std::path::PathBuf::from)
        .unwrap_or_default();
    let spawn_workdir = command
        .get_cwd()
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| workdir.to_path_buf());
    let pty_system = portable_pty::native_pty_system();
    let pair = pty_system
        .openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|error| format!("open PTY failed: {error}"))?;
    #[cfg(target_os = "macos")]
    let child = if crate::privacy_spawn::requested(env) {
        let give_way = crate::give_way::requested(env);
        crate::privacy_spawn::spawn_pty(command, pair.master.as_ref(), true, give_way)?
    } else if let Some(child) = crate::give_way::requested(env)
        .then(|| {
            crate::privacy_spawn::spawn_pty(command.clone(), pair.master.as_ref(), false, true)
        })
        .and_then(Result::ok)
    {
        child
    } else {
        crate::process_spawn::spawn_pty(pair.slave.as_ref(), command).map_err(|error| {
            crate::process_spawn::format_spawn_failure(
                "spawn PTY command failed",
                &spawn_program,
                &spawn_workdir,
                error,
            )
        })?
    };
    #[cfg(not(target_os = "macos"))]
    let slave = pair.slave;
    #[cfg(not(target_os = "macos"))]
    let start = move || {
        let child = crate::process_spawn::spawn_pty(slave.as_ref(), command);
        (child, slave)
    };
    #[cfg(target_os = "linux")]
    let (child, _slave) = if crate::give_way::requested(env) {
        crate::give_way::create_lowered(start)
    } else {
        start()
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let (child, _slave) = start();
    #[cfg(not(target_os = "macos"))]
    let child = child.map_err(|error| {
        crate::process_spawn::format_spawn_failure(
            "spawn PTY command failed",
            &spawn_program,
            &spawn_workdir,
            error,
        )
    })?;
    #[cfg(unix)]
    let launch_gated = launch_token.is_some();
    *payload_may_have_run |= !launch_gated;
    // The PTY library offers no choice of creation flags on Windows, and Linux
    // can weigh a session only once it exists.
    #[cfg(windows)]
    if let Some(process) = child
        .as_raw_handle()
        .filter(|_| crate::give_way::requested(env))
    {
        crate::give_way::lower_process(process);
    }
    #[cfg(target_os = "linux")]
    if let Some(leader) = child
        .process_id()
        .filter(|_| crate::give_way::requested(env))
    {
        crate::give_way::lower_session(leader);
    }
    if crate::privacy_spawn::requested(env) {
        crate::privacy_spawn::note_session(session_id);
    }
    // Own the master in the child guard so every later setup error closes it
    // before cleanup waits for the session leader to exit.
    let mut child = SpawnedPtyChild {
        task_id: task_id.to_owned(),
        child: Some(child),
        master: Some(pair.master),
        root: None,
    };
    let child_pid = child.child.as_ref().unwrap().process_id();
    child.root = child_pid.and_then(crate::agent_commands::started);
    // Placement comes first: a launcher that could not create the scope never
    // ran the command, so nothing after it (the secret proxy included) has
    // started when the caller retries without a scope.
    #[cfg(target_os = "linux")]
    if let Some((scope, memory_mib)) = scope {
        let pid = child_pid.ok_or("task scope launch PID missing")?;
        let root = child.root;
        let reaped = std::cell::Cell::new(false);
        let launcher = child
            .child
            .as_deref_mut()
            .ok_or("task scope launch child missing")?;
        let exited = || {
            let exited = matches!(
                crate::agent_commands::try_wait_pty(launcher, root),
                Ok(Some(_))
            );
            reaped.set(exited);
            exited
        };
        let terminal = child.master.as_ref().and_then(|master| master.as_raw_fd());
        let launcher_output = || {
            terminal
                .map(super::scope_start::unread_terminal_output)
                .unwrap_or_default()
        };
        match registry.place_pty_task_scope(scope, pid, exited, launcher_output, memory_mib) {
            Ok(monitor) => {
                registry.weigh_task_scopes(task_id, env);
                *memory_monitor = monitor;
            }
            Err(error) => {
                if reaped.get() {
                    // Its pid is free now: the cleanup guard must not signal it.
                    child.child = None;
                }
                return Err(error);
            }
        }
        if let Some(monitor) = memory_monitor.as_ref() {
            publish_memory_policy(&monitor.policy)?;
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    let _ = scope;
    // Arming transfers the runtime out of the prepared task. The Unix PTY's
    // proxy gate still needs its release line after that ownership transfer.
    #[cfg(unix)]
    let secret_proxy = spawn_plan
        .prepared_task()
        .and_then(|task| task.secret_runtime())
        .is_some();
    #[cfg(unix)]
    if secret_proxy {
        // PTY setup can close the spawn error pipe before exec finishes. A
        // forked non-dumpable child is not inspectable until exec resets its
        // state. The AFT-supplied shell gate writes readiness before waiting
        // for the release line; user command execution follows that wait.
        let ready = spawn_plan
            .temp_dir()
            .ok_or(super::secrets::PROXY_UNAVAILABLE)?
            .join("secret-ready");
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            if std::fs::read(&ready).ok().as_deref() == Some(b"ready") {
                let _ = std::fs::remove_file(&ready);
                break;
            }
            if std::time::Instant::now() >= until {
                return Err(super::secrets::PROXY_UNAVAILABLE.to_owned());
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    }
    #[cfg(unix)]
    registry.arm_secret_proxy(
        spawn_plan,
        task_id,
        child_pid.ok_or(super::secrets::PROXY_UNAVAILABLE)?,
    )?;
    // Preserve group identity for scratch cleanup even if setup returns no runtime.
    *spawned_pgid = child_pid.map(|pid| pid as i32);
    #[cfg(unix)]
    if let Some(monitor) = memory_monitor.as_mut() {
        monitor.attach(child_pid.ok_or("memory cap launch PID missing")?)?;
        publish_memory_policy(&monitor.policy)?;
    }
    #[cfg(windows)]
    if launch_gated {
        let pid = child_pid.ok_or_else(|| "gated Windows PTY has no PID".to_string())?;
        super::memory_limit::windows::Job::attach_pending(job, task_id, pid)
            .map_err(PtySpawnError::Refused)?;
        publish_job(job.is_some(), pid)?;
    }
    let killer = child.child.as_ref().unwrap().clone_killer();
    #[cfg(test)]
    fail_pty_setup_for_test(child_pid)?;
    #[cfg(test)]
    observe_pty_setup_for_test(child_pid);
    let reader = child
        .master
        .as_ref()
        .unwrap()
        .try_clone_reader()
        .map_err(|error| format!("clone PTY reader failed: {error}"))?;
    let writer = child
        .master
        .as_ref()
        .unwrap()
        .take_writer()
        .map_err(|error| format!("take PTY writer failed: {error}"))?;
    #[cfg(all(test, unix))]
    let writer = release_write_failure_test::wrap_writer(writer);
    #[cfg(unix)]
    let input = Arc::new(super::pty_input::PtyInput::for_master(
        writer,
        child.master.as_ref().unwrap().as_raw_fd(),
    ));
    #[cfg(not(unix))]
    let input = Arc::new(super::pty_input::PtyInput::blocking(writer));
    let writer = Arc::clone(input.writer());
    let mut bootstrap_release: Option<Box<dyn FnOnce() -> Result<(), String> + Send>> = None;
    #[cfg(unix)]
    let launch_gated =
        memory_monitor.is_some() || defer_bootstrap || scope.is_some() || secret_proxy;
    if launch_gated {
        #[cfg(unix)]
        let ready: Vec<u8> = super::pty_launch_gate::release_line(
            launch_token.ok_or("gated PTY launch has no release token")?,
        );
        #[cfg(windows)]
        let ready: Vec<u8> = if memory_file_gate {
            Vec::new()
        } else if memory_cmd_waiter {
            // cmd's console SET /P gate needs an Enter key, not a literal LF.
            format!("{CMD_PTY_READY_TOKEN}\r").into_bytes()
        } else {
            b"aft-memory-ready\n".to_vec()
        };
        let gate_writer = Arc::clone(&writer);
        #[cfg(windows)]
        let gate_exit = paths.exit.clone();
        let release: Box<dyn FnOnce() -> Result<(), String> + Send> = Box::new(move || {
            use std::io::Write;
            // Release the Windows file gate immediately before the stdin
            // payload, inside the callback so speech sealing defers both.
            #[cfg(windows)]
            if memory_file_gate {
                crate::windows_shell::release_memory_file_gate(&gate_exit)?;
            }
            gate_writer
                .lock()
                .map_err(|_| "PTY launch writer lock poisoned".to_string())?
                .write_all(&ready)
                .map_err(|error| format!("memory cap launch gate failed: {error}"))
        });
        bootstrap_release = Some(release);
    }

    let reader_done = Arc::new(AtomicBool::new(false));
    let reader_eof = Arc::new(AtomicBool::new(false));
    let exit_observed = Arc::new(AtomicBool::new(false));
    let was_killed = Arc::new(AtomicBool::new(false));
    let coordinator = Arc::new(CompletionCoordinator::new(
        task_id.to_string(),
        session_id.to_string(),
        wake_tx,
    ));

    let spill = io_handles
        .clone_file(TaskArtifact::Pty)
        .map_err(|error| format!("failed to clone PTY spill handle: {error}"))?;
    let exit = io_handles
        .clone_file(TaskArtifact::Exit)
        .map_err(|error| format!("failed to clone PTY exit handle: {error}"))?;
    // The terminal echoes the gate's release token; the reader drops it.
    #[cfg(unix)]
    let release_echo_token = launch_token.map(str::to_owned);
    #[cfg(windows)]
    let release_echo_token =
        (launch_gated && memory_cmd_waiter).then(|| CMD_PTY_READY_TOKEN.into());
    spawn_reader_masked(
        reader,
        spill,
        Arc::clone(&reader_done),
        Arc::clone(&reader_eof),
        Arc::clone(&coordinator),
        Some(Arc::clone(&input)),
        release_echo_token,
        registry.local_secret_output_sink(session_id, task_id),
    )
    .map_err(|error| format!("failed to start PTY reader: {error}"))?;
    spawn_waiter(
        child.child.take().unwrap(),
        exit,
        Arc::clone(&was_killed),
        Arc::clone(&exit_observed),
        Arc::clone(&coordinator),
        child.root,
    )
    .map_err(|error| format!("failed to start PTY waiter: {error}"))?;

    let mut runtime = PtyRuntime {
        bootstrap_release,
        master: child.master.take(),
        input,
        killer,
        child_pid,
        reader_done,
        reader_eof,
        exit_observed,
        was_killed,
        coordinator,
        #[cfg(any(windows, test, feature = "test-support"))]
        output_drain: cfg!(windows).then(super::pty_runtime::PtyOutputDrain::default),
    };
    // Open the start gate only once nothing else can fail: a command must not
    // run when its launch is then reported as failed.
    if !defer_bootstrap {
        // A release error does not necessarily mean no part of the release
        // reached the gate (some backends release before a later handoff).
        *payload_may_have_run = true;
        if let Err(error) = runtime.release_bootstrap() {
            // The write may have sent the whole token without its newline.
            // Stop the child before the writer closes: its closing newline
            // could otherwise complete the release line.
            #[cfg(unix)]
            if !runtime.exit_observed.load(Ordering::SeqCst) {
                kill_group(runtime.child_pid);
            }
            runtime.abort_bootstrap();
            return Err(error.into());
        }
    }
    Ok(runtime)
}

#[cfg(test)]
thread_local! {
    static SETUP_FAILURE: std::cell::RefCell<Option<(std::path::PathBuf, Arc<std::sync::atomic::AtomicU32>)>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
thread_local! {
    static SETUP_OBSERVATION: std::cell::RefCell<Option<(std::path::PathBuf, Arc<std::sync::atomic::AtomicU32>)>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn observe_pty_setup_for_test(pid: Option<u32>) {
    SETUP_OBSERVATION.with(|observation| {
        if let Some((ready, observed)) = observation.borrow_mut().take() {
            observed.store(pid.unwrap(), Ordering::SeqCst);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !ready.exists() && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
            assert!(ready.exists(), "PTY child never armed its HUP handler");
        }
    });
}

#[cfg(test)]
fn fail_pty_setup_for_test(pid: Option<u32>) -> Result<(), String> {
    SETUP_FAILURE.with(|failure| {
        if let Some((ready, observed)) = failure.borrow_mut().take() {
            observed.store(pid.unwrap(), Ordering::SeqCst);
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !ready.exists() && std::time::Instant::now() < deadline {
                std::thread::yield_now();
            }
            assert!(ready.exists(), "PTY child never armed its HUP handler");
            Err("clone PTY reader failed: injected setup failure".into())
        } else {
            Ok(())
        }
    })
}

#[cfg(all(test, unix))]
mod release_write_failure_test {
    use super::*;
    use std::cell::RefCell;

    type Events = Arc<Mutex<Vec<&'static str>>>;

    thread_local! {
        static EVENTS: RefCell<Option<Events>> = const { RefCell::new(None) };
    }

    struct FailReleaseNewline {
        inner: Box<dyn Write + Send>,
        events: Events,
    }

    impl Write for FailReleaseNewline {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if bytes == b"\n" {
                self.events.lock().unwrap().push("newline failed");
                return Err(io::Error::other("injected release newline failure"));
            }
            let token = bytes.strip_suffix(b"\n").unwrap();
            self.inner.write_all(token)?;
            self.events.lock().unwrap().push("token written");
            Ok(token.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.inner.flush()
        }
    }

    impl Drop for FailReleaseNewline {
        fn drop(&mut self) {
            self.events.lock().unwrap().push("writer closed");
        }
    }

    pub(super) fn wrap_writer(writer: Box<dyn Write + Send>) -> Box<dyn Write + Send> {
        match EVENTS.with_borrow(Clone::clone) {
            Some(events) => Box::new(FailReleaseNewline {
                inner: writer,
                events,
            }),
            None => writer,
        }
    }

    pub(super) fn record_signal() {
        EVENTS.with_borrow(|events| {
            if let Some(events) = events {
                events.lock().unwrap().push("child signalled");
            }
        });
    }

    /// Launches a gated command whose writer fails the release newline, and
    /// returns the launch error with what happened to the terminal and child.
    fn failed_gated_launch(task_id: &str) -> (Option<String>, Vec<&'static str>) {
        use crate::bash_background::memory_limit::{MemoryPolicy, Monitor};
        use crate::bash_background::persistence::{create_task_layout, BgMode};

        let dir = tempfile::tempdir().unwrap();
        let layout = create_task_layout(dir.path(), "session", task_id).unwrap();
        let mut handles = TaskIoHandles::create(&layout, BgMode::Pty, false).unwrap();
        let mut monitor = Monitor::recover(
            MemoryPolicy {
                mib: 64,
                kind: "process-group watcher".into(),
                cgroup: None,
            },
            task_id,
        )
        .unwrap();
        let events = Arc::new(Mutex::new(Vec::new()));
        EVENTS.set(Some(Arc::clone(&events)));
        let result = try_spawn_pty(
            &crate::bash_background::registry::BgTaskRegistry::new(Default::default()),
            &SpawnPlan::Unsandboxed,
            task_id,
            "session",
            std::ffi::OsStr::new("/bin/sh"),
            &[
                "-c".into(),
                crate::bash_background::pty_launch_gate::GATE.into(),
                "aft-memory-gate".into(),
                "/bin/sh".into(),
                "-c".into(),
                ": > ran".into(),
            ],
            &layout.paths,
            dir.path(),
            &HashMap::new(),
            24,
            80,
            crossbeam_channel::unbounded().0,
            &mut handles,
            &mut None,
            &mut false,
            &mut monitor,
            &mut |_| Ok(()),
            false,
            None,
            Some("0123456789abcdef0123456789abcdef"),
        );
        EVENTS.set(None);
        assert!(!dir.path().join("ran").exists(), "the gated command ran");
        let events = events.lock().unwrap().clone();
        (result.err(), events)
    }

    #[test]
    fn pty_launch_gate_signals_before_closing_writer_when_release_newline_fails() {
        let (error, events) = failed_gated_launch("bash-0000000000000a04");
        assert_eq!(
            error.as_deref(),
            Some("memory cap launch gate failed: injected release newline failure")
        );
        // Check the order directly, so this does not depend on whether the
        // shell is scheduled between the writer closing and the signal.
        assert_eq!(
            events,
            [
                "token written",
                "newline failed",
                "child signalled",
                "writer closed",
            ]
        );
    }

    #[test]
    fn pty_launch_gate_stays_closed_when_a_later_setup_step_fails() {
        use crate::bash_background::worker_thread::{with_refusal, Worker};
        for (worker, task_id) in [
            (Worker::PtyReader, "bash-0000000000000a05"),
            (Worker::PtyWaiter, "bash-0000000000000a06"),
        ] {
            let (error, events) = with_refusal(worker, || failed_gated_launch(task_id));
            let error = error.expect("a refused helper thread must fail the launch");
            assert!(
                error.contains("injected worker admission failure"),
                "{error}"
            );
            assert!(events.contains(&"child signalled"), "{events:?}");
            assert!(!events.contains(&"token written"), "{events:?}");
        }
    }
}

/// DSR escape sequence `\x1b[6n` is 4 bytes, so a carry of the last 3 bytes of
/// the running stream is enough to detect a needle straddling any read boundary
/// (see `DsrScanner`).
const DSR_CARRY_OVER: usize = 3;

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn spawn_reader(
    reader: Box<dyn Read + Send>,
    file: std::fs::File,
    reader_done: Arc<AtomicBool>,
    reader_eof: Arc<AtomicBool>,
    coordinator: Arc<CompletionCoordinator>,
    input: Option<Arc<super::pty_input::PtyInput>>,
    release_echo_token: Option<String>,
) -> io::Result<()> {
    spawn_reader_masked(
        reader,
        file,
        reader_done,
        reader_eof,
        coordinator,
        input,
        release_echo_token,
        None,
    )
}

fn spawn_reader_masked(
    mut reader: Box<dyn Read + Send>,
    mut file: std::fs::File,
    reader_done: Arc<AtomicBool>,
    reader_eof: Arc<AtomicBool>,
    coordinator: Arc<CompletionCoordinator>,
    input: Option<Arc<super::pty_input::PtyInput>>,
    // The token written to release the gate on the terminal. The capture
    // omits its echo and, for the Windows cmd gate, its console startup.
    release_echo_token: Option<String>,
    mask: Option<crate::local_secret::scrub::Sink>,
) -> io::Result<()> {
    #[cfg(unix)]
    let mut release_echo =
        release_echo_token.map(|token| super::pty_launch_gate::ReleaseEchoFilter::new(&token));
    #[cfg(windows)]
    let mut release_echo =
        release_echo_token.map(|token| super::windows_pty_startup::StartupFilter::new(&token));
    super::worker_thread::spawn(super::worker_thread::Worker::PtyReader, move || {
        let result = (|| -> io::Result<()> {
            let mut write = |bytes: &[u8]| {
                if let Some(mask) = &mask {
                    mask.write(&mut file, bytes)?;
                } else {
                    file.write_all(bytes)?;
                }
                file.flush()
            };
            let mut buf = [0_u8; 8192];
            let mut dsr = DsrScanner::default();
            // After the capture file fails, the pseudoterminal is still read
            // to the end and the bytes dropped: a reader that stopped would
            // leave the command blocked writing to a full pseudoterminal. The
            // error makes the task's output count as incomplete.
            let mut capture_error = None;
            loop {
                match reader.read(&mut buf) {
                    Ok(0) => {
                        // Bytes held back as a possible release echo are
                        // output after all.
                        if let Some(held) = release_echo.as_mut().map(|echo| echo.finish()) {
                            if capture_error.is_none() && !held.is_empty() {
                                if let Err(error) = write(&held) {
                                    capture_error = Some(error);
                                }
                            }
                        }
                        break;
                    }
                    Ok(n) => {
                        let captured = match release_echo.as_mut() {
                            Some(echo) => echo.filter(&buf[..n]),
                            None => std::borrow::Cow::Borrowed(&buf[..n]),
                        };
                        #[cfg(test)]
                        if capture_error.is_none()
                            && pty_fault_injected_for_test(
                                &coordinator.task_id,
                                PtyFaultForTest::CaptureWrite,
                            )
                        {
                            capture_error = Some(io::Error::other("injected capture failure"));
                        }
                        if capture_error.is_none() && !captured.is_empty() {
                            if let Err(error) = write(&captured) {
                                capture_error = Some(error);
                            }
                        }
                        if dsr.scan(&buf[..n]) {
                            // Some Windows console hosts/apps query the
                            // terminal cursor position with DSR (ESC[6n)
                            // before accepting input. A real terminal answers
                            // with ESC[row;colR; without that response the
                            // process can sit forever after emitting only the
                            // query. We own both ends of the PTY, so provide a
                            // conservative 1;1 response.
                            if let Some(input) = input.as_ref() {
                                input.reply_cursor_position();
                            }
                        } else if let Some(input) = input.as_ref() {
                            input.try_send_replies();
                        }
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    // A non-blocking terminal with no output yet.
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && input.as_ref().is_some_and(|input| input.non_blocking()) =>
                    {
                        if let Some(input) = input.as_ref() {
                            input.wait_for_output();
                        }
                    }
                    Err(error) => return Err(error),
                }
            }
            capture_error.map_or(Ok(()), Err)
        })();
        let tail = mask.as_ref().map_or(Ok(()), |mask| mask.finish(&mut file));
        let result = result.and(tail);
        drop(file);
        if let Err(ref error) = result {
            crate::slog_warn!(
                "PTY reader for {}:{} stopped with error: {error}",
                coordinator.session_id,
                coordinator.task_id
            );
        }
        #[cfg(test)]
        wait_on_pty_reader_gate_for_test(&coordinator.task_id);
        reader_eof.store(result.is_ok(), Ordering::SeqCst);
        reader_done.store(true, Ordering::SeqCst);
        coordinator.signal_one_done();
    })
}

/// Test gates that hold a PTY reader after it reached end-of-file and before
/// it reports itself done (and so before the watchdog wake), keyed by task id
/// so parallel tests do not collide.
#[cfg(test)]
static PTY_READER_GATES: std::sync::OnceLock<
    Mutex<HashMap<String, crossbeam_channel::Receiver<()>>>,
> = std::sync::OnceLock::new();

/// Hold the reader of `task_id` at end-of-file until the returned sender is
/// used (or dropped).
#[cfg(test)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn install_pty_reader_gate_for_test(task_id: &str) -> crossbeam_channel::Sender<()> {
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    PTY_READER_GATES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .insert(task_id.to_string(), release_rx);
    release_tx
}

#[cfg(test)]
fn wait_on_pty_reader_gate_for_test(task_id: &str) {
    let gate = PTY_READER_GATES
        .get()
        .and_then(|gates| gates.lock().unwrap().remove(task_id));
    if let Some(release) = gate {
        let _ = release.recv_timeout(std::time::Duration::from_secs(30));
    }
}

/// Faults a test can inject into one PTY task's reader or waiter, keyed by
/// task id so parallel tests do not collide.
#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PtyFaultForTest {
    /// Every write to the task's output capture fails.
    CaptureWrite,
    /// Writing the task's exit marker fails.
    ExitMarkerWrite,
}

#[cfg(test)]
static PTY_FAULTS: std::sync::OnceLock<
    Mutex<std::collections::HashSet<(String, PtyFaultForTest)>>,
> = std::sync::OnceLock::new();

#[cfg(test)]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn inject_pty_fault_for_test(task_id: &str, fault: PtyFaultForTest) {
    PTY_FAULTS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert((task_id.to_string(), fault));
}

#[cfg(test)]
fn pty_fault_injected_for_test(task_id: &str, fault: PtyFaultForTest) -> bool {
    PTY_FAULTS.get().is_some_and(|faults| {
        faults
            .lock()
            .unwrap()
            .contains(&(task_id.to_string(), fault))
    })
}

/// Senders told when `bash_write` starts writing to a task's terminal, keyed
/// by task id.
#[cfg(any(test, all(unix, feature = "test-support")))]
static PTY_WRITE_STARTS: std::sync::OnceLock<
    Mutex<HashMap<String, crossbeam_channel::Sender<()>>>,
> = std::sync::OnceLock::new();

/// Returns a receiver that gets one message when a write to `task_id`'s
/// terminal starts.
#[cfg(any(test, all(unix, feature = "test-support")))]
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) fn watch_pty_write_start_for_test(task_id: &str) -> crossbeam_channel::Receiver<()> {
    let (started_tx, started_rx) = crossbeam_channel::bounded(1);
    PTY_WRITE_STARTS
        .get_or_init(Default::default)
        .lock()
        .unwrap()
        .insert(task_id.to_string(), started_tx);
    started_rx
}

#[cfg(any(test, all(unix, feature = "test-support")))]
pub(crate) fn note_pty_write_started_for_test(task_id: &str) {
    let started = PTY_WRITE_STARTS
        .get()
        .and_then(|starts| starts.lock().unwrap().remove(task_id));
    if let Some(started) = started {
        let _ = started.try_send(());
    }
}

/// Detects the DSR cursor-position query `\x1b[6n` (4 bytes) in a byte stream
/// delivered in arbitrary chunks. A `read()` may return as little as one byte,
/// so the 4-byte needle can split across ANY number of reads. We keep a rolling
/// carry of the last 3 bytes of the whole stream (not just the last chunk's
/// own tail, which is what lets detection survive more than two reads, e.g.
/// `\x1b`, `[`, `6`, `n` arriving as four reads). Each read is searched in
/// place and only the seam between the carry and the read is copied, into a
/// small stack buffer, so scanning does not allocate.
#[derive(Default)]
struct DsrScanner {
    carry: [u8; DSR_CARRY_OVER],
    carry_len: usize,
}

impl DsrScanner {
    const NEEDLE: &'static [u8; 4] = b"\x1b[6n";

    fn scan(&mut self, chunk: &[u8]) -> bool {
        // A needle that starts in the carry ends within the chunk's first
        // three bytes.
        let mut seam = [0_u8; 2 * DSR_CARRY_OVER];
        let head = chunk.len().min(DSR_CARRY_OVER);
        seam[..self.carry_len].copy_from_slice(&self.carry[..self.carry_len]);
        seam[self.carry_len..self.carry_len + head].copy_from_slice(&chunk[..head]);
        let detected = seam[..self.carry_len + head]
            .windows(Self::NEEDLE.len())
            .any(|window| window == Self::NEEDLE)
            || chunk
                .windows(Self::NEEDLE.len())
                .any(|window| window == Self::NEEDLE);
        // Carry the last 3 bytes of the stream forward: a 4-byte needle
        // straddling this boundary keeps at most 3 bytes on this side.
        if chunk.len() >= DSR_CARRY_OVER {
            self.carry
                .copy_from_slice(&chunk[chunk.len() - DSR_CARRY_OVER..]);
            self.carry_len = DSR_CARRY_OVER;
        } else {
            let total = self.carry_len + chunk.len();
            let keep = total.min(DSR_CARRY_OVER);
            let tail = &seam[total - keep..total];
            self.carry[..keep].copy_from_slice(tail);
            self.carry_len = keep;
        }
        detected
    }
}

pub(crate) fn spawn_waiter(
    child: Box<dyn portable_pty::Child + Send + Sync>,
    mut exit_file: std::fs::File,
    was_killed: Arc<AtomicBool>,
    exit_observed: Arc<AtomicBool>,
    coordinator: Arc<CompletionCoordinator>,
    root: Option<subc_client_rs::AgentCommandRoot>,
) -> io::Result<()> {
    let mut owned_child = SpawnedPtyChild::new(coordinator.task_id.clone(), child, root);
    super::worker_thread::spawn(super::worker_thread::Worker::PtyWaiter, move || {
        let mut child = owned_child.child.take().unwrap();
        let marker = loop {
            match crate::agent_commands::wait_pty(child.as_mut(), root) {
                Ok(status) => {
                    // `was_killed` is set when a kill commits, right before
                    // its first signal; any exit observed after that, even
                    // with a code of the command's own, is the kill's.
                    if was_killed.load(Ordering::SeqCst) {
                        break ExitMarker::Killed;
                    }
                    let code = i32::try_from(status.exit_code()).unwrap_or(i32::MAX);
                    break ExitMarker::Code(code);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => {
                    crate::slog_warn!(
                        "PTY waiter for {}:{} failed: {error}",
                        coordinator.session_id,
                        coordinator.task_id
                    );
                    break if was_killed.load(Ordering::SeqCst) {
                        ExitMarker::Killed
                    } else {
                        ExitMarker::Unknown
                    };
                }
            }
        };

        #[cfg(test)]
        let written = if pty_fault_injected_for_test(
            &coordinator.task_id,
            PtyFaultForTest::ExitMarkerWrite,
        ) {
            Err(io::Error::other("injected exit marker failure"))
        } else {
            write_exit_marker(&mut exit_file, &marker)
        };
        #[cfg(not(test))]
        let written = write_exit_marker(&mut exit_file, &marker);
        if let Err(error) = written {
            crate::slog_warn!(
                "PTY waiter for {}:{} failed to write exit marker: {error}",
                coordinator.session_id,
                coordinator.task_id
            );
        }
        drop(exit_file);
        let _ = coordinator.observed_exit.set(marker);
        exit_observed.store(true, Ordering::SeqCst);
        coordinator.signal_one_done();
    })
}

fn write_exit_marker(file: &mut File, marker: &ExitMarker) -> io::Result<()> {
    if file.metadata()?.len() > 0 {
        return Ok(());
    }
    let content = match marker {
        ExitMarker::Code(code) => code.to_string(),
        ExitMarker::Killed => "killed".to_string(),
        ExitMarker::Unknown => "unknown".to_string(),
    };
    file.set_len(0)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(content.as_bytes())?;
    Ok(())
}

// Every test in this module exercises Unix-only PTY paths (`#[cfg(unix)]`
// shell resolution + the spawn_waiter), so gate the whole module on `unix` to
// avoid unused-import / dead-code warnings when cross-compiling for Windows.
#[cfg(all(test, unix))]
mod tests {
    use std::io;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use portable_pty::{Child, ChildKiller, ExitStatus};

    use super::*;

    #[derive(Debug)]
    struct FakeKiller;

    impl ChildKiller for FakeKiller {
        fn kill(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
            Box::new(FakeKiller)
        }
    }

    #[derive(Debug)]
    struct InterruptedOnceChild {
        waits: usize,
        lost_exit: bool,
    }

    impl ChildKiller for InterruptedOnceChild {
        fn kill(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
            Box::new(FakeKiller)
        }
    }

    impl Child for InterruptedOnceChild {
        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            Ok(None)
        }

        fn wait(&mut self) -> io::Result<ExitStatus> {
            if self.lost_exit {
                return Err(io::Error::from_raw_os_error(libc::ECHILD));
            }
            self.waits += 1;
            if self.waits == 1 {
                Err(io::Error::from(io::ErrorKind::Interrupted))
            } else {
                Ok(ExitStatus::with_exit_code(0))
            }
        }

        fn process_id(&self) -> Option<u32> {
            None
        }

        #[cfg(windows)]
        fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
            None
        }
    }

    #[test]
    fn pty_waiter_retries_wait_on_interrupted() {
        let temp = tempfile::tempdir().unwrap();
        let exit_path = temp.path().join("task.exit");
        let exit_file = File::create(&exit_path).unwrap();
        let (wake_tx, wake_rx) = crossbeam_channel::bounded(1);
        let coordinator = Arc::new(CompletionCoordinator::new(
            "task".to_string(),
            "session".to_string(),
            wake_tx,
        ));
        let was_killed = Arc::new(AtomicBool::new(false));
        let exit_observed = Arc::new(AtomicBool::new(false));

        spawn_waiter(
            Box::new(InterruptedOnceChild {
                waits: 0,
                lost_exit: false,
            }),
            exit_file,
            was_killed,
            Arc::clone(&exit_observed),
            Arc::clone(&coordinator),
            None,
        )
        .unwrap();
        coordinator.signal_one_done();

        let started = Instant::now();
        while !exit_observed.load(Ordering::SeqCst) {
            assert!(started.elapsed() < Duration::from_secs(30));
            std::thread::sleep(Duration::from_millis(10));
        }
        wake_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert_eq!(fs::read_to_string(exit_path).unwrap(), "0");
    }

    #[test]
    fn pty_waiter_lost_exit_is_unknown_but_real_kill_stays_killed() {
        for (killed, expected) in [(false, "unknown"), (true, "killed")] {
            let temp = tempfile::tempdir().unwrap();
            let exit_path = temp.path().join("task.exit");
            let (wake_tx, wake_rx) = crossbeam_channel::bounded(1);
            let coordinator = Arc::new(CompletionCoordinator::new(
                "task".to_string(),
                "session".to_string(),
                wake_tx,
            ));
            let exit_observed = Arc::new(AtomicBool::new(false));
            spawn_waiter(
                Box::new(InterruptedOnceChild {
                    waits: 0,
                    lost_exit: true,
                }),
                File::create(&exit_path).unwrap(),
                Arc::new(AtomicBool::new(killed)),
                Arc::clone(&exit_observed),
                Arc::clone(&coordinator),
                None,
            )
            .unwrap();
            coordinator.signal_one_done();
            wake_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            assert!(exit_observed.load(Ordering::SeqCst));
            assert_eq!(fs::read_to_string(exit_path).unwrap(), expected);
        }
    }

    #[derive(Debug)]
    struct NeverExitsChild;

    #[cfg(unix)]
    #[derive(Debug)]
    struct MasterCloseCheckedChild(std::os::fd::RawFd);

    #[cfg(unix)]
    impl ChildKiller for MasterCloseCheckedChild {
        fn kill(&mut self) -> io::Result<()> {
            Ok(())
        }
        fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
            Box::new(FakeKiller)
        }
    }

    #[cfg(unix)]
    impl Child for MasterCloseCheckedChild {
        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            // No allocation or other descriptor opens occur between closing the
            // master and this check, so its descriptor cannot have been reused.
            assert_eq!(
                unsafe { libc::fcntl(self.0, libc::F_GETFD) },
                -1,
                "PTY master must close before reaping a setup-failure child"
            );
            assert_eq!(io::Error::last_os_error().raw_os_error(), Some(libc::EBADF));
            Ok(Some(ExitStatus::with_exit_code(0)))
        }
        fn wait(&mut self) -> io::Result<ExitStatus> {
            panic!("cleanup must use bounded polling")
        }
        fn process_id(&self) -> Option<u32> {
            None
        }
    }

    #[cfg(unix)]
    #[test]
    fn setup_cleanup_closes_master_before_reaping_child() {
        const CHILD: &str = "AFT_TEST_PTY_MASTER_CLOSE_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // Isolate descriptor allocation from parallel tests: a closed
            // descriptor could otherwise be reused before the child checks it.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "bash_background::pty_process::tests::setup_cleanup_closes_master_before_reaping_child", "--nocapture"])
                .env(CHILD, "1").output().unwrap();
            assert!(
                output.status.success(),
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        let pair = portable_pty::native_pty_system()
            .openpty(PtySize::default())
            .unwrap();
        let fd = pair.master.as_raw_fd().unwrap();
        let guard = SpawnedPtyChild {
            task_id: "pty-setup-test".into(),
            master: Some(pair.master),
            child: Some(Box::new(MasterCloseCheckedChild(fd))),
            root: None,
        };
        drop(guard);
    }

    impl ChildKiller for NeverExitsChild {
        fn kill(&mut self) -> io::Result<()> {
            Ok(())
        }

        fn clone_killer(&self) -> Box<dyn ChildKiller + Send + Sync> {
            Box::new(FakeKiller)
        }
    }

    impl Child for NeverExitsChild {
        fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            Ok(None)
        }

        fn wait(&mut self) -> io::Result<ExitStatus> {
            panic!("setup cleanup must poll with try_wait, never block in wait");
        }

        fn process_id(&self) -> Option<u32> {
            None
        }

        #[cfg(windows)]
        fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
            None
        }
    }

    #[test]
    fn setup_cleanup_reap_gives_up_with_named_error_after_its_bound() {
        let mut child = NeverExitsChild;
        let started = Instant::now();
        let error = reap_killed_child(&mut child, Duration::from_millis(100), None)
            .expect_err("a child that never exits must not count as reaped");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "reap overran its bound: {:?}",
            started.elapsed()
        );
        assert!(
            error.contains("was not reaped within 100ms"),
            "unexpected error: {error}"
        );
    }

    /// Feed `chunks` to a fresh scanner and return how many chunks reported a
    /// detection. The needle appears exactly once across all chunks, so a
    /// correct scanner returns exactly 1 (detect once, never double-fire).
    fn scan_chunks(chunks: &[&[u8]]) -> usize {
        let mut scanner = DsrScanner::default();
        chunks.iter().filter(|chunk| scanner.scan(chunk)).count()
    }

    #[test]
    fn dsr_detected_within_single_read() {
        assert_eq!(scan_chunks(&[b"\x1b[6n"]), 1);
    }

    #[test]
    fn dsr_detected_two_read_splits() {
        assert_eq!(scan_chunks(&[b"\x1b[6", b"n"]), 1); // 3/1
        assert_eq!(scan_chunks(&[b"\x1b[", b"6n"]), 1); // 2/2
        assert_eq!(scan_chunks(&[b"\x1b", b"[6n"]), 1); // 1/3
    }

    #[test]
    fn dsr_detected_across_more_than_two_reads() {
        // The original carry-over (keep only the chunk's own last 3 bytes)
        // missed these because by the time `n` arrives the `\x1b` had aged out.
        assert_eq!(scan_chunks(&[b"\x1b", b"[", b"6", b"n"]), 1); // 1/1/1/1
        assert_eq!(scan_chunks(&[b"\x1b", b"[", b"6n"]), 1); // 1/1/2
        assert_eq!(scan_chunks(&[b"\x1b[", b"6", b"n"]), 1); // 2/1/1
                                                             // With unrelated leading noise that pushes the needle across reads.
        assert_eq!(scan_chunks(&[b"junk\x1b", b"[6", b"n more"]), 1);
    }

    #[test]
    fn dsr_detected_once_with_surrounding_output() {
        // Single sequence embedded in a larger single read fires exactly once.
        assert_eq!(scan_chunks(&[b"hello\x1b[6nworld"]), 1);
    }

    #[test]
    fn dsr_not_detected_no_match() {
        assert_eq!(scan_chunks(&[b"abc", b"def"]), 0);
        assert_eq!(scan_chunks(&[b"hello"]), 0);
        // Partial-but-never-completed sequence must not fire.
        assert_eq!(scan_chunks(&[b"\x1b[6", b"x"]), 0);
    }

    #[test]
    fn dsr_scan_does_not_allocate_per_read() {
        let mut scanner = DsrScanner::default();
        let chunk = vec![b'x'; 8192];
        scanner.scan(&chunk);
        let (_, allocations) = crate::test_allocations::count(|| {
            for _ in 0..16 {
                scanner.scan(&chunk);
            }
        });
        assert_eq!(allocations, 0, "each scanned read allocated");
    }

    #[test]
    fn reader_keeps_draining_the_pty_after_its_capture_fails() {
        use std::io::{Cursor, Read};
        use std::sync::atomic::AtomicUsize;
        struct Counted(Cursor<Vec<u8>>, Arc<AtomicUsize>);
        impl Read for Counted {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let read = self.0.read(buf)?;
                self.1.fetch_add(read, Ordering::SeqCst);
                Ok(read)
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("pty");
        std::fs::write(&path, b"").unwrap();
        // A read-only handle, so every capture write fails.
        let capture = std::fs::File::open(&path).unwrap();
        let output = vec![b'x'; 256 * 1024];
        let consumed = Arc::new(AtomicUsize::new(0));
        let (wake_tx, _wake_rx) = crossbeam_channel::unbounded();
        let coordinator = Arc::new(CompletionCoordinator::new(
            "bash-0000000000000001".into(),
            "session".into(),
            wake_tx,
        ));
        let done = Arc::new(AtomicBool::new(false));
        let eof = Arc::new(AtomicBool::new(true));
        spawn_reader(
            Box::new(Counted(Cursor::new(output.clone()), consumed.clone())),
            capture,
            done.clone(),
            eof.clone(),
            coordinator,
            None,
            None,
        )
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !done.load(Ordering::SeqCst) {
            assert!(Instant::now() < deadline, "the reader never finished");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            consumed.load(Ordering::SeqCst),
            output.len(),
            "the reader stopped reading the pseudoterminal"
        );
        assert!(
            !eof.load(Ordering::SeqCst),
            "a failed capture must not count as complete output"
        );
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    }
}
#[cfg(unix)]
#[test]
fn lifecycle_pty_setup_failure_terminates_and_reaps_child() {
    use super::persistence::{create_task_layout, BgMode};
    let dir = tempfile::tempdir().unwrap();
    let layout = create_task_layout(dir.path(), "session", "bash-0000000000000901").unwrap();
    let mut handles = TaskIoHandles::create(&layout, BgMode::Pty, false).unwrap();
    let pid = Arc::new(std::sync::atomic::AtomicU32::new(0));
    SETUP_FAILURE
        .with(|failure| *failure.borrow_mut() = Some((dir.path().join("ready"), pid.clone())));
    let mut spawned_pgid = None;
    let result = try_spawn_pty(
        &super::registry::BgTaskRegistry::new(Default::default()),
        &SpawnPlan::Unsandboxed,
        "bash-0000000000000901",
        "session",
        std::ffi::OsStr::new("/bin/sh"),
        &["-c".into(), "trap '' HUP; : > ready; sleep 30".into()],
        &layout.paths,
        dir.path(),
        &HashMap::new(),
        24,
        80,
        crossbeam_channel::unbounded().0,
        &mut handles,
        &mut spawned_pgid,
        &mut false,
        &mut None,
        &mut |_| Ok(()),
        false,
        None,
        None,
    );
    let pid = pid.load(Ordering::SeqCst);
    assert_ne!(pid, 0);
    assert_eq!(spawned_pgid, Some(pid as i32));
    let alive = super::process::is_process_alive(pid);
    if alive {
        super::process::terminate_pgid(pid as i32, None);
    }
    assert!(result.is_err());
    assert!(!alive, "fallible PTY setup abandoned a live child");
}

#[cfg(all(test, unix))]
fn approved_pty_worker_admission_failure(worker: super::worker_thread::Worker) {
    use super::persistence::{create_task_layout, BgMode};
    let dir = tempfile::tempdir().unwrap();
    let layout = create_task_layout(dir.path(), "session", "bash-0000000000000010").unwrap();
    let mut handles = TaskIoHandles::create(&layout, BgMode::Pty, false).unwrap();
    let pid = Arc::new(std::sync::atomic::AtomicU32::new(0));
    SETUP_OBSERVATION.with(|observation| {
        *observation.borrow_mut() = Some((dir.path().join("ready"), pid.clone()))
    });
    let mut spawned_pgid = None;
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        super::worker_thread::with_refusal(worker, || {
            try_spawn_pty(
                &super::registry::BgTaskRegistry::new(Default::default()),
                &SpawnPlan::Unsandboxed,
                "bash-0000000000000010",
                "session",
                std::ffi::OsStr::new("/bin/sh"),
                &["-c".into(), "trap '' HUP; : > ready; sleep 30".into()],
                &layout.paths,
                dir.path(),
                &HashMap::new(),
                24,
                80,
                crossbeam_channel::unbounded().0,
                &mut handles,
                &mut spawned_pgid,
                &mut false,
                &mut None,
                &mut |_| Ok(()),
                false,
                None,
                None,
            )
        })
    }));
    let pid = pid.load(Ordering::SeqCst);
    assert_ne!(pid, 0, "refusal did not reach a spawned child");
    let alive = super::process::is_process_alive(pid);
    if alive {
        super::process::terminate_pgid(pid as i32, None);
    }
    assert!(!alive, "worker refusal abandoned a live child");
    assert!(
        result.is_ok(),
        "worker admission panicked instead of returning an error"
    );
    let error = result
        .unwrap()
        .err()
        .expect("worker refusal must reject the spawn");
    assert!(
        error.contains("injected worker admission failure"),
        "admission failure lost its cause: {error}"
    );
}

#[cfg(all(test, unix))]
#[test]
fn approved_pty_reader_admission_failure_returns_error_and_reaps_child() {
    approved_pty_worker_admission_failure(super::worker_thread::Worker::PtyReader);
}

#[cfg(all(test, unix))]
#[test]
fn approved_pty_waiter_admission_failure_returns_error_and_reaps_child() {
    approved_pty_worker_admission_failure(super::worker_thread::Worker::PtyWaiter);
}

#[cfg(test)]
mod local_secret_scrub_tests {
    use super::*;
    struct Chunks(std::collections::VecDeque<Vec<u8>>);
    impl Read for Chunks {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let Some(chunk) = self.0.pop_front() else {
                return Ok(0);
            };
            output[..chunk.len()].copy_from_slice(&chunk);
            Ok(chunk.len())
        }
    }

    #[test]
    fn local_secret_scrub_pty_path_masks_split_reads_and_preserves_off_and_empty_modes() {
        for (enabled, registered) in [(false, false), (true, false), (true, true)] {
            let sessions = crate::local_secret::scrub::Sessions::default();
            let password = b"later-pty-password";
            let id = "0123456789abcdef0123456789abcdef";
            let scope = serde_json::from_value(serde_json::json!({
                "owner":{"kind":"reserved","module_id":"prefrontal-core"},
                "ref":"pty-head", "scope_epoch":1, "kind":"head", "owner_authorized":true
            }))
            .unwrap();
            let mask = enabled.then(|| sessions.sink("agent")).flatten();
            if registered {
                sessions.register("agent", &scope, id, password).unwrap();
            }
            let mut file = tempfile::tempfile().unwrap();
            let done = Arc::new(AtomicBool::new(false));
            let eof = Arc::new(AtomicBool::new(false));
            let (tx, _) = crossbeam_channel::bounded(1);
            spawn_reader_masked(
                Box::new(Chunks(
                    [
                        password[..4].to_vec(),
                        password[4..].to_vec(),
                        b" tail\r\n\0\xff".to_vec(),
                    ]
                    .into(),
                )),
                file.try_clone().unwrap(),
                Arc::clone(&done),
                Arc::clone(&eof),
                Arc::new(CompletionCoordinator::new(
                    "mask-test".into(),
                    "agent".into(),
                    tx,
                )),
                None,
                None,
                mask,
            )
            .unwrap();
            let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !done.load(Ordering::SeqCst) {
                assert!(std::time::Instant::now() < until);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            assert!(eof.load(Ordering::SeqCst));
            file.seek(SeekFrom::Start(0)).unwrap();
            let mut bytes = vec![];
            file.read_to_end(&mut bytes).unwrap();
            let mut expected = if registered {
                secret_rules::scrub::placeholder_for(&format!("local-{id}"))
            } else {
                password.to_vec()
            };
            expected.extend(b" tail\r\n\0\xff");
            assert_eq!(
                bytes, expected,
                "enabled={enabled}, registered={registered}"
            );
        }
    }
}
