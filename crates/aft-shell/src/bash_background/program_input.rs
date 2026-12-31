use super::persistence::{
    allocate_task_layout, delete_resolved_task, TaskArtifact, TaskIoHandles, TaskPaths,
};
use super::task_scope::ScopeLaunch;
use super::{BashShell, HardKill, SpawnHost, TaskSlot};
use crate::config::SandboxMode;
use crate::local_secret::program_input as input;
use crate::local_secret::scrub::{ReaderProcess, Sessions};
use crate::protocol::Response;
use crate::sandbox_spawn::{self, RequestedSandboxTier, SandboxTaskKind, SpawnPlan};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub struct Launch<'a> {
    pub request_id: &'a str,
    pub session: &'a str,
    pub command: &'a str,
    pub workdir: PathBuf,
    pub hard_kill: HardKill,
    pub background: bool,
    pub notify: bool,
    pub compressed: bool,
}

pub fn spawn(ctx: &dyn SpawnHost, request: Launch<'_>) -> Response {
    let Launch {
        request_id,
        session,
        command,
        workdir,
        hard_kill,
        background,
        notify,
        compressed,
    } = request;
    let config = ctx.config();
    if background && !config.experimental_bash_background {
        return Response::error(request_id, "feature_disabled", "Background commands are unavailable. Run in the foreground, or ask the person to enable background commands.");
    }
    let storage = super::task_storage_dir(ctx);
    let unavailable = |message| Response::error(request_id, "sandbox_unavailable", message);
    let task = match allocate_task_layout(&storage, session) {
        Ok(task) => task,
        Err(_) => {
            return unavailable(
                "The sandbox could not prepare the task, so the command did not run.",
            )
        }
    };
    let principal = sandbox_spawn::current_authenticated_principal();
    let mode = sandbox_spawn::effective_sandbox_mode(ctx, &principal);
    let tier = if mode == SandboxMode::Off {
        RequestedSandboxTier::Disabled
    } else {
        RequestedSandboxTier::Native
    };
    let kind = if background {
        SandboxTaskKind::BashBackground
    } else {
        SandboxTaskKind::BashForeground
    };
    let mut plan = sandbox_spawn::resolve_command_sandbox_spawn(
        ctx,
        &principal,
        tier,
        kind,
        &task.paths.io_dir,
        None,
        None,
    );
    if plan.refusal_code().is_some() || (!plan.is_native_launcher() && mode != SandboxMode::Off) {
        let response = unavailable(
            plan.refusal_message()
                .unwrap_or("The sandbox could not start the program, so the command did not run."),
        );
        plan.cleanup_unspawned();
        let _ = delete_resolved_task(&task);
        return response;
    }
    let root = config.project_root.as_deref().unwrap_or(&workdir);
    let image = match sandbox_spawn::native_launcher_path(ctx) {
        Ok(image) => image,
        Err(_) => {
            plan.cleanup_unspawned();
            let _ = delete_resolved_task(&task);
            return unavailable("The launcher could not be found, so the command did not run.");
        }
    };
    if retain_image(&mut plan, &task.paths.io_dir).is_err() {
        plan.cleanup_unspawned();
        let _ = delete_resolved_task(&task);
        return unavailable(
            "The sandbox could not prepare the launcher, so the command did not run.",
        );
    }
    let env = HashMap::new();
    let prepared = match sandbox_spawn::prepare_task_payload(
        &task,
        command.as_bytes(),
        root,
        &workdir,
        &principal,
        &image,
        &Default::default(),
    ) {
        Ok(prepared) => prepared,
        Err(_) => {
            plan.cleanup_unspawned();
            let _ = delete_resolved_task(&task);
            return unavailable(
                "The sandbox could not prepare the task, so the command did not run.",
            );
        }
    };
    let plan = plan.with_prepared_task(prepared);
    let registry = ctx.bash_background();
    registry.configure_task_scope_runtime(
        ctx.is_daemon_mode(),
        Duration::from_secs(config.bash.linux_scope_max_runtime_secs),
    );
    let slot = if background {
        TaskSlot::Background {
            max: config.max_background_bash_tasks,
        }
    } else {
        TaskSlot::Foreground
    };
    match registry.spawn_with_shell_and_door(
        plan.clone(),
        command,
        BashShell::Bash,
        image,
        session.to_owned(),
        workdir,
        env,
        hard_kill,
        config.bash.memory_limit_mib,
        storage,
        slot,
        notify,
        compressed,
        config.project_root.clone(),
        config.bash.linux_scope,
        None,
        None,
    ) {
        Ok(task_id) => super::successful_spawn_response(request_id, session, &task_id, false, ctx),
        Err(super::registry::RegistryError::TaskLimit(message)) => {
            plan.cleanup_unspawned();
            let _ = delete_resolved_task(&task);
            Response::error(request_id, "background_task_limit_exceeded", message)
        }
        Err(_) => Response::error(
            request_id,
            "program_input_unverified",
            "The program could not be verified.",
        ),
    }
}

fn retain_image(plan: &mut SpawnPlan, task_io: &Path) -> std::io::Result<()> {
    let SpawnPlan::Launcher {
        launcher_path,
        task_launcher,
        ..
    } = plan
    else {
        return Ok(());
    };
    let image = task_launcher
        .get_or_insert_with(|| crate::pinned_executable::task_executable(task_io))
        .clone();
    let image_dir = image.parent().ok_or(std::io::ErrorKind::InvalidInput)?;
    // A daemon normally retained the image while building the profile. A
    // standalone unpinned process still needs its own protected exec stage.
    match image.symlink_metadata() {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            aft_base::private_storage::create_dir_all(image_dir)?;
            let source = launcher_path.canonicalize()?;
            crate::pinned_executable::link_or_copy(&source, &image)?;
        }
        Err(error) => return Err(error),
    }
    plan.grant_task_image(image_dir, std::slice::from_ref(&image))
}

#[allow(clippy::too_many_arguments)]
pub(super) fn spawn_image(
    plan: &SpawnPlan,
    args: &[OsString],
    seed_launcher: &Path,
    paths: &TaskPaths,
    workdir: &Path,
    io: &mut TaskIoHandles,
    masks: Option<&Sessions>,
    session: &str,
    reader: &mut Option<ReaderProcess>,
    output: [File; 2],
    scope: Option<&ScopeLaunch>,
) -> Result<crate::posix_spawn::Child, String> {
    let masks = masks.ok_or("program input requires output masking")?;
    let image = match plan.policy() {
        SpawnPlan::Launcher {
            launcher_path,
            task_launcher,
            ..
        } => task_launcher.as_ref().unwrap_or(launcher_path).clone(),
        SpawnPlan::Unsandboxed => seed_launcher.to_path_buf(),
        _ => return Err("no direct launcher for this sandbox policy".into()),
    };
    let (program, args, report) =
        sandbox_spawn::command_argv_for_plan(plan, image.as_os_str(), args, &paths.json, None)?;
    io.launch_report = report;
    let mut env = HashMap::from([
        (
            "PATH".to_owned(),
            crate::local_secret::sudo::SUDO_COMMAND_PATH.to_owned(),
        ),
        ("LC_ALL".to_owned(), "C".to_owned()),
    ]);
    // The account's own values, never the command's: a program that gets a
    // password must not take its configuration from a place the command named.
    for name in input::ACCOUNT_NAMES {
        if let Ok(value) = std::env::var(name) {
            env.insert(name.to_owned(), value);
        }
    }
    let manager = scope.map(|_| super::scope_start::ManagerSession::for_plan(plan, &env));
    let program = PathBuf::from(program);
    // The target cannot also be a launcher image: its pre-exec process would
    // otherwise have the same executable identity as the approved program.
    if input::is_opened_image(&image) || input::is_opened_image(&program) {
        return Err("the approved target is an AFT launcher image".into());
    }
    let (program, args) = if let Some((scope, manager)) = scope.zip(manager.as_ref()) {
        let (program, args) = manager.with_command_environment(&program, args);
        scope.argv(&program, &args, true)
    } else {
        (program, args)
    };
    let mut command = Command::new(program);
    command
        .args(args)
        .current_dir(workdir)
        .env_clear()
        .envs(&env);
    if let Some(temp) = plan.temp_dir() {
        for key in ["TMPDIR", "TMP", "TEMP"] {
            command.env(key, temp);
        }
    }
    // The manager's own environment is not forwarded by the inner exec stage.
    for (name, value) in manager
        .iter()
        .flat_map(|session| session.launcher_variables())
    {
        if let Some(value) = value {
            command.env(name, value);
        } else {
            command.env_remove(name);
        }
    }
    let exit = io
        .inheritable_file(TaskArtifact::Exit)
        .map_err(|error| error.to_string())?;
    let failure = io
        .inheritable_file(TaskArtifact::SandboxUnavailable)
        .map_err(|error| error.to_string())?;
    masks.with_launch_masks(session, |mut masks| {
        let (lock, probe) =
            super::detached_output::create(paths).map_err(|error| error.to_string())?;
        let ([stdout, stderr], process) = masks
            .capture(&paths.task_id, output, lock, probe)
            .map_err(|error| error.to_string())?;
        input::notice_pipe(stderr.try_clone().map_err(|error| error.to_string())?);
        *reader = Some(process);
        sandbox_spawn::spawn_detached_for_plan(
            plan,
            &mut command,
            &env,
            &crate::posix_spawn::PipeIo {
                gated_stdin: true,
                stdout: &stdout,
                stderr: &stderr,
                exit: exit.as_raw_fd(),
                failure: failure.as_raw_fd(),
                channel: None,
            },
        )
        .map_err(|error| error.to_string())
    })
}
