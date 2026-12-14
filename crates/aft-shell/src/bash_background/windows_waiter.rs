//! Windows parent that can gate shell creation and record PowerShell's exit code.

#![cfg_attr(not(windows), allow(dead_code))]

use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;

use super::persistence::TaskPaths;

const POSIX_STARTER_REFUSAL: &str = "The command did not run: AFT can't start Git Bash with a memory limit here, because its cmd.exe starter is missing or can't keep the working folder or the arguments.";
#[cfg(windows)]
pub(super) const POWERSHELL_STARTER_REFUSAL: &str = "The command did not run: AFT can't start PowerShell with a memory limit here, because its cmd.exe starter is missing or can't keep the working folder or the arguments.";
#[cfg(windows)]
pub(super) const POWERSHELL_STARTER_UNAVAILABLE: &str =
    "PowerShell's cmd.exe starter cannot carry the invocation";
#[cfg(windows)]
pub(super) const STARTER_PATH_REFUSAL: &str = "The command did not run: AFT can't apply the memory limit here, because its cmd.exe starter can't keep the command's PATH.";

const CMD_MAX_STRING: usize = 8_191;

#[cfg(windows)]
pub(super) fn exceeds_environment_limit(
    plan: &crate::sandbox_spawn::SpawnPlan,
    program: &OsStr,
    args: &[OsString],
    paths: &TaskPaths,
    workdir: &Path,
    environment: &HashMap<String, String>,
) -> Result<bool, String> {
    // Inspect the scrubbed environment before choosing a launcher. This
    // builder is never spawned; cmd would drop oversized inherited entries.
    let (command, _) = crate::sandbox_spawn::pty_command_for_plan(
        plan,
        program,
        args,
        &paths.json,
        workdir,
        environment,
    )?;
    let oversized = command.iter_full_env_as_str().any(|(key, value)| {
        key.encode_utf16().count() + 1 + value.encode_utf16().count() > CMD_MAX_STRING
    });
    Ok(oversized)
}

pub(crate) struct Launch {
    pub program: OsString,
    pub args: Vec<OsString>,
    pub environment: (String, String),
}

pub(crate) fn available() -> bool {
    cfg!(windows) && which::which("cmd.exe").is_ok()
}

fn quote(value: &str) -> String {
    format!("\"{value}\"")
}

struct Options {
    pty: bool,
    memory_gated: bool,
    record_exit: bool,
}

fn script(key: &str, absent_defaults: &[&str], options: &Options) -> String {
    // This file is ASCII even when every path contains Unicode. Paths arrive
    // as batch arguments through a late-expanded environment value, avoiding
    // percent expansion and cmd's batch-file text encoding altogether.
    let clear = absent_defaults
        .iter()
        .map(|name| format!("set \"{name}=\"\r\n"))
        .collect::<String>();
    // A piped cmd has no console. START /B prevents the shell it launches from
    // allocating a new console host; ConPTY children instead inherit the PTY.
    let launch = if options.pty {
        ""
    } else {
        "start \"\" /B /WAIT "
    };
    // This barrier runs in cmd itself: a shell created before Job
    // Object assignment would not retroactively join its parent's job.
    let gate = if options.memory_gated {
        format!("set /p {key}=\r\nif not \"%{key}%\"==\"aft-memory-ready\" exit /B 125\r\nset \"{key}=\"\r\n")
    } else {
        String::new()
    };
    let marker = if options.record_exit {
        concat!(
            "> \"%~5\" echo %CODE%\r\n",
            // cmd's MOVE cannot replace the daemon's open empty placeholder.
            // Move only that empty file aside, then publish the complete result.
            "for %%F in (\"%~6\") do if %%~zF==0 move /Y \"%~6\" \"%~6.waiter.empty\" >nul\r\n",
            "move /Y \"%~5\" \"%~6\" >nul\r\n",
            "del /F /Q \"%~6.waiter.empty\" >nul 2>nul\r\n",
        )
    } else {
        // The POSIX payload wrapper publishes the command's status, which may
        // differ from the exit status of the wrapper process itself.
        ""
    };
    format!(
        concat!(
            "@echo off\r\n",
            "setlocal EnableExtensions DisableDelayedExpansion\r\n",
            "set \"{key}=\"\r\n",
            "{clear}",
            "{gate}",
            "{launch}\"%~1\" %~2 %~3 \"%~4\"\r\n",
            // A user-supplied ERRORLEVEL variable hides cmd's dynamic value. Delete
            // it only after the shell exits; successful SET preserves the real code.
            "set \"ERRORLEVEL=\"\r\n",
            "set \"CODE=%ERRORLEVEL%\"\r\n",
            "{marker}",
            "exit /B %CODE%\r\n",
        ),
        key = key,
        clear = clear,
        launch = launch,
        gate = gate,
        marker = marker,
    )
}

/// Wrap only the generated shell invocation, never user command text. The
/// temporary environment key is removed before PowerShell starts.
pub(crate) fn wrap(
    program: &OsStr,
    args: &[OsString],
    paths: &TaskPaths,
    workdir: &Path,
    environment: &HashMap<String, String>,
    pty: bool,
    memory_gated: bool,
) -> std::io::Result<Option<Launch>> {
    let Some(split) = args.len().checked_sub(2) else {
        return Ok(None);
    };
    let mode = args[split].to_string_lossy();
    if !matches!(mode.as_ref(), "-Command" | "-File") {
        return Ok(None);
    }
    let flags = args[..split]
        .iter()
        .map(|s| s.to_string_lossy())
        .collect::<Vec<_>>();
    if flags
        .iter()
        .any(|s| !s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'))
    {
        return Ok(None);
    }
    wrap_invocation(
        program,
        [
            flags.join(" "),
            mode.into_owned(),
            args[split + 1].to_string_lossy().into_owned(),
        ],
        paths,
        workdir,
        environment,
        Options {
            pty,
            memory_gated,
            record_exit: true,
        },
    )
}

#[derive(Debug)]
struct PosixStarterError(Option<std::io::Error>);

impl PosixStarterError {
    fn refusal(&self) -> String {
        self.message(POSIX_STARTER_REFUSAL)
    }

    fn message(&self, prefix: &str) -> String {
        match &self.0 {
            Some(error) => format!("{prefix} {error}"),
            None => prefix.into(),
        }
    }
}

/// A contained POSIX shell cannot start directly: a Git Bash redirector can
/// create the real shell before AFT attaches the redirector to the job.
fn require_gated_posix(
    program: &OsStr,
    wrapper: &Path,
    paths: &TaskPaths,
    workdir: &Path,
    environment: &HashMap<String, String>,
    pty: bool,
) -> Result<Launch, PosixStarterError> {
    wrap_invocation(
        program,
        [String::new(), String::new(), wrapper.display().to_string()],
        paths,
        workdir,
        environment,
        Options {
            pty,
            memory_gated: true,
            record_exit: false,
        },
    )
    .map_err(|error| PosixStarterError(Some(error)))?
    .ok_or(PosixStarterError(None))
}

#[cfg(windows)]
pub(super) fn posix_for_job(
    program: &OsStr,
    wrapper: &Path,
    paths: &TaskPaths,
    workdir: &Path,
    environment: &HashMap<String, String>,
    pty: bool,
    job: &mut Option<std::sync::Arc<super::memory_limit::windows::Job>>,
) -> Result<Option<Launch>, String> {
    if job.is_none() {
        return Ok(None);
    }
    match require_gated_posix(program, wrapper, paths, workdir, environment, pty) {
        Ok(waiter) => Ok(Some(waiter)),
        Err(error) => {
            super::memory_limit::windows::without_job(
                job,
                &paths.task_id,
                &error.message("Git Bash's cmd.exe starter is missing or cannot carry the working folder or arguments"),
                &error.refusal(),
            )?;
            Ok(None)
        }
    }
}

fn wrap_invocation(
    program: &OsStr,
    args: [String; 3],
    paths: &TaskPaths,
    workdir: &Path,
    environment: &HashMap<String, String>,
    options: Options,
) -> std::io::Result<Option<Launch>> {
    let Ok(cmd) = which::which("cmd.exe") else {
        return Ok(None);
    };
    // cmd searches its working folder before PATH. Resolve the selected shell
    // here so a project-local executable cannot replace the daemon's shell.
    let Ok(program) = which::which(program) else {
        return Ok(None);
    };
    // cmd cannot reliably retain UNC working folders or paths of 248 characters or more.
    let cwd = workdir.to_string_lossy();
    if cwd.starts_with("\\\\") || cwd.starts_with("//") || cwd.encode_utf16().count() >= 248 {
        return Ok(None);
    }
    let mut key = format!(
        "__AFT_WAITER_{}",
        paths.task_id.replace('-', "_").to_ascii_uppercase()
    );
    while std::env::var_os(&key).is_some()
        || environment.keys().any(|k| k.eq_ignore_ascii_case(&key))
    {
        key.push('_');
    }
    let waiter = paths.dir.join(if options.record_exit {
        "powershell-waiter.bat"
    } else {
        "posix-memory-waiter.bat"
    });
    // cmd supplies defaults of its own. Remove only variables absent from the
    // original environment, so the shell sees no helper additions.
    let mut absent_defaults = Vec::new();
    for name in ["PROMPT", "COMSPEC", "PATHEXT"] {
        let original = environment
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| OsString::from(value))
            .or_else(|| std::env::var_os(name));
        match original {
            Some(value) if value.is_empty() => return Ok(None),
            None => absent_defaults.push(name),
            _ => {}
        }
    }
    crate::private_storage::write(&waiter, script(&key, &absent_defaults, &options))?;
    let [flags, mode, payload] = args;
    let mut parts = vec![
        waiter.display().to_string(),
        program.to_string_lossy().into_owned(),
        flags,
        mode,
        payload,
    ];
    if options.record_exit {
        parts.push(
            paths
                .exit
                .with_extension("waiter.tmp")
                .display()
                .to_string(),
        );
        parts.push(paths.exit.display().to_string());
    }
    if parts.iter().any(|part| part.contains(['\"', '\r', '\n'])) {
        return Ok(None);
    }
    let line = parts.iter().map(|s| quote(s)).collect::<Vec<_>>().join(" ");
    // A required POSIX gate must refuse before cmd can truncate its command line.
    // Leave the PowerShell waiter's existing transport and fallback unchanged.
    let limit = if options.record_exit {
        32_760
    } else {
        CMD_MAX_STRING
    };
    if line.encode_utf16().count() + key.len() >= limit {
        return Ok(None);
    }
    Ok(Some(Launch {
        program: cmd.into_os_string(),
        args: ["/D", "/E:ON", "/V:ON", "/C"]
            .into_iter()
            .map(OsString::from)
            .chain(std::iter::once(format!("!{key}!").into()))
            .collect(),
        environment: (key, line),
    }))
}

#[cfg(test)]
pub(crate) fn test_task_layout(
    root: &Path,
    session: &str,
    command: &str,
) -> super::persistence::ResolvedTask {
    use super::persistence::{allocate_task_layout, write_task, PersistedTask};
    let layout = allocate_task_layout(root, session).unwrap();
    let metadata = PersistedTask::starting(
        layout.paths.task_id.clone(),
        session.into(),
        command.into(),
        root.into(),
        Some(root.into()),
        Some(30_000),
        true,
        false,
    );
    write_task(&layout.paths.json, &metadata).unwrap();
    layout
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiter_script_is_ascii_and_clears_transport_before_shell() {
        let text = script(
            "__AFT_WAITER_TEST",
            &[],
            &Options {
                pty: false,
                memory_gated: false,
                record_exit: true,
            },
        );
        assert!(text.is_ascii());
        assert!(text.find("set \"__AFT_WAITER_TEST=\"").unwrap() < text.find("\"%~1\"").unwrap());
        assert!(text.find("set \"ERRORLEVEL=\"").unwrap() > text.find("\"%~1\"").unwrap());
        assert!(text.contains("move /Y \"%~5\" \"%~6\" >nul"));
    }

    #[test]
    fn memory_gate_precedes_powershell_creation() {
        let text = script(
            "__AFT_WAITER_TEST",
            &[],
            &Options {
                pty: false,
                memory_gated: true,
                record_exit: true,
            },
        );
        assert!(
            text.find("set /p __AFT_WAITER_TEST=").unwrap()
                < text.find("start \"\" /B /WAIT").unwrap()
        );
        assert!(text.contains("if not \"%__AFT_WAITER_TEST%\"==\"aft-memory-ready\" exit /B 125"));
    }

    #[test]
    fn posix_memory_waiter_gates_shell_without_rewriting_exit_marker() {
        let text = script(
            "__AFT_WAITER_TEST",
            &[],
            &Options {
                pty: false,
                memory_gated: true,
                record_exit: false,
            },
        );
        assert!(
            text.find("set /p __AFT_WAITER_TEST=").unwrap()
                < text.find("start \"\" /B /WAIT").unwrap()
        );
        assert!(!text.contains("%~5"));
        assert!(!text.contains("%~6"));
    }

    #[cfg(windows)]
    #[test]
    fn required_posix_memory_waiter_refuses_unc_workdir() {
        let temp = tempfile::tempdir().unwrap();
        let layout = test_task_layout(temp.path(), "unc-waiter", "exit 42");
        let result = require_gated_posix(
            std::env::current_exe().unwrap().as_os_str(),
            &layout.paths.dir.join("wrapper.sh"),
            &layout.paths,
            Path::new(r"\\example\share"),
            &HashMap::new(),
            false,
        );
        let refusal = result.err().expect("capped launch must fail closed");
        assert_eq!(
            refusal.refusal(),
            "The command did not run: AFT can't start Git Bash with a memory limit here, because its cmd.exe starter is missing or can't keep the working folder or the arguments."
        );
    }

    #[cfg(windows)]
    #[test]
    fn gated_posix_shell_keeps_its_command_exit_marker() {
        use crate::windows_shell::{shell_candidates_with, WindowsShell};
        use std::io::Write;
        use std::process::{Command, Stdio};

        let host_shells = shell_candidates_with(|name| which::which(name).ok(), || None);
        let Some(shell @ WindowsShell::Posix(binary)) = host_shells.first() else {
            panic!("the Windows waiter test requires Git Bash: {host_shells:?}");
        };
        let workdir = tempfile::Builder::new()
            .prefix("aft ! space ")
            .tempdir()
            .unwrap();
        let layout = test_task_layout(workdir.path(), "posix-exit", "exit 42");
        let paths = &layout.paths;
        let wrapper = paths.dir.join("wrapper.sh");
        shell
            .write_wrapper("exit 42", &paths.exit, &wrapper)
            .unwrap();
        let launch = require_gated_posix(
            binary.as_os_str(),
            &wrapper,
            paths,
            workdir.path(),
            &HashMap::new(),
            false,
        )
        .unwrap();
        let mut child = Command::new(launch.program)
            .args(launch.args)
            .env(launch.environment.0, launch.environment.1)
            .current_dir(workdir.path())
            .stdin(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(b"aft-memory-ready\n")
            .unwrap();
        assert!(child.wait().unwrap().success());
        assert_eq!(std::fs::read_to_string(&paths.exit).unwrap().trim(), "42");
    }
}
