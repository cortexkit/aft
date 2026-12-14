use super::*;
use crate::bash_background::persistence::{TaskArtifact, TaskIoHandles, TaskPaths};
use crate::bash_background::BashShell;
use crate::sandbox_profile::SandboxProfile;
use crate::windows_shell::WindowsShell;
use serde_json::json;
use std::collections::HashMap;
use std::io::Write;

const NEW_PROCESS_GROUP: u32 = 0x0000_0200;
const BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;

pub(crate) fn cancel(paths: &TaskPaths) -> PathBuf {
    paths.control_dir.join("mxc-cancel")
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn(
    plan: &SpawnPlan,
    profile: &SandboxProfile,
    aft: &Path,
    command: &str,
    requested_shell: BashShell,
    paths: &TaskPaths,
    workdir: &Path,
    env: &HashMap<String, String>,
    handles: &TaskIoHandles,
    memory_mib: Option<u64>,
) -> Result<std::process::Child, String> {
    launch(
        plan,
        profile,
        aft,
        command,
        requested_shell,
        paths,
        workdir,
        env,
        handles,
        memory_mib,
    )
    .map_err(|error| {
        crate::slog_warn!("could not start Windows sandbox launcher: {error}");
        START_FAILED.to_owned()
    })
}

#[allow(clippy::too_many_arguments)]
fn launch(
    plan: &SpawnPlan,
    profile: &SandboxProfile,
    aft: &Path,
    command: &str,
    requested_shell: BashShell,
    paths: &TaskPaths,
    workdir: &Path,
    env: &HashMap<String, String>,
    handles: &TaskIoHandles,
    memory_mib: Option<u64>,
) -> Result<std::process::Child, Box<dyn std::error::Error>> {
    let shell = if requested_shell.is_powershell() {
        WindowsShell::Pwsh
    } else {
        super::shells::shell()
            .cloned()
            .map_err(|_| io::Error::other("no compatible shell"))?
    };
    let executable =
        crate::windows_path::normalize_windows_path(&which::which(shell.binary().as_ref())?);
    let temp = paths.io_dir.join("mxc-temp");
    std::fs::create_dir(&temp)?;
    let mut profile = profile.clone();
    profile.temp_dir = temp.canonicalize()?;
    profile
        .data_policy
        .read_allow
        .push(profile.temp_dir.clone());
    profile
        .data_policy
        .write_allow
        .push(profile.temp_dir.clone());
    let script_path =
        crate::windows_path::normalize_windows_path(&paths.command.with_extension(match shell {
            WindowsShell::Cmd => "cmd",
            WindowsShell::Pwsh => "ps1",
            _ => "sh",
        }));
    let mut environment = super::super::isolated_environment_for_plan(plan, env)
        .ok_or_else(|| io::Error::other("missing sandbox environment"))?;
    if let Some(ticket) = super::super::memory_only_ticket(env) {
        environment.insert(
            crate::gh_shim_paths::GH_SHIM_TICKET_ENV.into(),
            ticket.into(),
        );
    }
    for key in super::profile::tool_homes::environment_keys() {
        if let Some(value) = std::env::var_os(key) {
            environment.entry(key.into()).or_insert(value);
        }
    }
    for key in ["TEMP", "TMP", "TMPDIR"] {
        environment.insert(
            key.into(),
            crate::windows_path::normalize_windows_path(&profile.temp_dir).into_os_string(),
        );
    }
    crate::agent_child_env::gradle_home::use_task_gradle_home(&mut environment, &profile.temp_dir);
    let capture_pipes = matches!(shell, WindowsShell::Posix(_));
    if capture_pipes {
        environment.entry("HOME".into()).or_insert_with(|| {
            crate::windows_path::normalize_windows_path(&profile.temp_dir).into_os_string()
        });
    }
    let script = match shell {
        WindowsShell::Cmd => {
            format!("@echo off\r\nsetlocal DisableDelayedExpansion\r\n{command}\r\n")
        }
        WindowsShell::Pwsh => crate::windows_shell::powershell_payload(command, None),
        _ => command.to_owned(),
    };
    std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&script_path)?
        .write_all(script.as_bytes())?;
    profile.data_policy.read_files.push(script_path.clone());
    if let Some(dir) = executable.parent() {
        let install = match shell {
            WindowsShell::Posix(_) => dir.parent().unwrap_or(dir),
            _ => dir,
        };
        profile.read_allow.push(install.to_path_buf());
    }
    let mut command_line = quote(
        executable
            .to_str()
            .ok_or_else(|| io::Error::other("non-Unicode executable path"))?,
    );
    if matches!(shell, WindowsShell::Cmd) {
        // The script path is expanded after cmd reads its command syntax, so
        // metacharacters in a directory name are not interpreted as operators.
        environment.insert("AFT_MXC_SCRIPT".into(), script_path.into_os_string());
        command_line.push_str(" /d /s /v:on /c \"\"!AFT_MXC_SCRIPT!\"\"");
    } else {
        let args = if capture_pipes {
            // Use Git Bash's -c startup, but keep the potentially long command
            // text in a file rather than in the Windows process arguments.
            vec![
                "--noprofile".into(),
                "--norc".into(),
                "-c".into(),
                r#". "$1""#.into(),
                "aft-bash".into(),
                script_path.display().to_string(),
            ]
        } else {
            shell.wrapper_file_args(&script_path)
        };
        for arg in args {
            command_line.push(' ');
            command_line.push_str(&quote(&arg));
        }
    }
    let environment = environment
        .into_iter()
        .map(|(key, value)| {
            let key = key
                .into_string()
                .map_err(|_| io::Error::other("non-Unicode environment key"))?;
            let value = value
                .into_string()
                .map_err(|_| io::Error::other("non-Unicode environment value"))?;
            Ok(format!("{key}={value}"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let payload = serde_json::to_vec(&json!({
        "profile": serde_json::to_value(profile)?,
        "command_line": command_line,
        "capture_pipes": capture_pipes,
        "cwd": crate::windows_path::normalize_windows_path(&workdir.canonicalize()?),
        "environment": environment,
        "memory_mib": memory_mib.filter(|&mib| mib > 0),
        "cancel": cancel(paths),
        "exit": paths.exit,
        "failure": paths.sandbox_unavailable,
    }))?;
    let start = |flags| -> io::Result<std::process::Child> {
        Command::new(aft)
            .args(["sandbox-launch", "--mxc-stdin"])
            .creation_flags(flags)
            .stdin(Stdio::piped())
            .stdout(Stdio::from(handles.clone_file(TaskArtifact::Stdout)?))
            .stderr(Stdio::from(handles.clone_file(TaskArtifact::Stderr)?))
            .spawn()
    };
    let flags = NO_WINDOW | NEW_PROCESS_GROUP;
    let mut child = start(flags | BREAKAWAY_FROM_JOB).or_else(|error| {
        if error.raw_os_error() == Some(5) {
            start(flags)
        } else {
            Err(error)
        }
    })?;
    let wrote = child.stdin.take().expect("piped stdin").write_all(&payload);
    if let Err(error) = wrote {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error.into());
    }
    Ok(child)
}

fn quote(arg: &str) -> String {
    // The Windows C runtime treats backslashes specially only before quotes.
    let mut quoted = String::from("\"");
    let mut slashes = 0;
    for ch in arg.chars() {
        if ch == '\\' {
            slashes += 1;
            continue;
        }
        quoted.extend(std::iter::repeat_n(
            '\\',
            if ch == '"' { slashes * 2 + 1 } else { slashes },
        ));
        quoted.push(ch);
        slashes = 0;
    }
    quoted.extend(std::iter::repeat_n('\\', slashes * 2));
    quoted.push('"');
    quoted
}
