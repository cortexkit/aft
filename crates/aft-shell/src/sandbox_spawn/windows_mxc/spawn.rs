use super::*;
use crate::bash_background::persistence::{TaskArtifact, TaskIoHandles, TaskPaths};
use crate::bash_background::BashShell;
use crate::sandbox_profile::SandboxProfile;
use crate::store_shell;
use crate::windows_shell::WindowsShell;
use base64::Engine as _;
use serde_json::json;
use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::io::Write;

/// The call Job and routes of a local-secret call.
type LocalCall<'a> = (
    &'a crate::local_secret::windows_job::WindowsJob,
    &'a crate::bash_background::secrets::SharedRuntime,
);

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
    local_call: Option<LocalCall<'_>>,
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
        local_call,
    )
    .map_err(|error| {
        tracing::warn!(error = %error, "could not start Windows sandbox launcher");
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
    local_call: Option<LocalCall<'_>>,
) -> Result<std::process::Child, Box<dyn std::error::Error>> {
    let shell = super::shells::shell_for_launch(requested_shell)
        .map_err(|_| io::Error::other("no compatible shell"))?;
    let executable = crate::windows_path::normalize_windows_path(
        &crate::effective_path::which_installed(shell.binary().as_ref())?,
    );
    let mut profile = profile.clone();
    let mut copied_shell = None;
    let executable = if store_shell::is_store_program(&executable) {
        match store_shell::plain_copy(&crate::storage_path::storage_dir(None), &executable) {
            Ok(copy) => {
                let copy = crate::windows_path::normalize_windows_path(&copy);
                if let Some(folder) = copy.parent() {
                    profile.data_policy.read_allow.push(folder.to_path_buf());
                    profile.write_deny.push(folder.to_path_buf());
                    copied_shell = Some(folder.to_path_buf());
                }
                copy
            }
            Err(error) => {
                tracing::warn!(error = %error, "could not copy PowerShell's Store package");
                executable
            }
        }
    } else {
        executable
    };
    // From inside a sandbox no program can start a Store package's one, so it has
    // to be the sandbox's first program instead of a child of AFT's launcher there.
    let first_program = store_shell::is_store_program(&executable);
    prepare_temp(&mut profile, paths)?;
    let script_path =
        crate::windows_path::normalize_windows_path(&paths.command.with_extension(match shell {
            WindowsShell::Cmd => "cmd",
            WindowsShell::Pwsh => "ps1",
            _ => "sh",
        }));
    let mut capability = None;
    let mut ssh_folder = None;
    let mut environment = environment(plan, &profile.temp_dir, env, |environment| {
        if let Some((_, runtime)) = local_call {
            let runtime = runtime.lock().unwrap_or_else(|poison| poison.into_inner());
            capability = runtime.capability();
            let routes = runtime.exec_environment_with(env);
            let ssh_client = runtime.ssh_client();
            drop(runtime);
            super::super::proxy_variables::remove(environment, env);
            // Windows names ignore case, so drop any other spelling AFT replaces.
            environment.retain(|key, _| {
                !["GIT_ASKPASS", "SSH_ASKPASS"]
                    .into_iter()
                    .chain(routes.iter().map(|(name, _)| name.as_str()))
                    .any(|name| key.eq_ignore_ascii_case(name))
            });
            environment.extend(
                routes
                    .into_iter()
                    .map(|(name, value)| (name.into(), value.into())),
            );
            if let Some(client) = ssh_client {
                ssh_folder = client.bash_path_entry();
                if let Some((_, path)) = environment
                    .iter_mut()
                    .find(|(name, _)| name.eq_ignore_ascii_case("PATH"))
                {
                    client.prepend_to(path);
                }
                if let Some((name, value)) = client.git_variable(|name| {
                    environment.keys().any(|key| key.eq_ignore_ascii_case(name))
                }) {
                    environment.insert(name.into(), value.into());
                    if let Some((name, value)) = client.git_variant() {
                        environment.retain(|key, _| !key.eq_ignore_ascii_case(name));
                        environment.insert(name.into(), value.into());
                    }
                }
            }
        }
    })?;
    for (name, value) in crate::agent_child_env::NO_SSH_QUESTIONS {
        if environment
            .get(OsStr::new(name))
            .is_none_or(|set| set.is_empty())
        {
            environment.insert(name.into(), value.into());
        }
    }
    if let Some(folder) = copied_shell {
        // A script that starts `pwsh` must not find the Store's alias first.
        let path = environment
            .iter_mut()
            .find(|(name, _)| name.eq_ignore_ascii_case("PATH"));
        if let Some((_, path)) = path {
            let folders = std::iter::once(folder).chain(std::env::split_paths(&path));
            if let Ok(joined) = std::env::join_paths(folders) {
                *path = joined;
            }
        }
    }
    let capture_pipes = matches!(shell, WindowsShell::Posix(_));
    let bash_start_marker = capture_pipes.then(bash_start_marker).transpose()?;
    if capture_pipes {
        set_bash_home(&mut environment, &profile.temp_dir);
    }
    let script = match shell {
        WindowsShell::Cmd => {
            format!("@echo off\r\nsetlocal DisableDelayedExpansion\r\n{command}\r\n")
        }
        WindowsShell::Pwsh => {
            let script = crate::windows_shell::powershell_payload(command, None);
            if first_program {
                format!("{RESTORE_TEMP}{script}")
            } else {
                script
            }
        }
        WindowsShell::Posix(_) => crate::bash_permissions::guard_empty_paths(command).into_owned(),
        WindowsShell::Powershell => command.to_owned(),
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
        let args = if let Some(marker) = &bash_start_marker {
            bash_args(&script_path, marker, ssh_folder.as_deref())
        } else {
            shell.wrapper_file_args(&script_path)
        };
        for arg in args {
            command_line.push(' ');
            command_line.push_str(&quote(&arg));
        }
    }
    let payload = payload(
        &profile,
        command_line,
        first_program,
        capture_pipes,
        bash_start_marker.as_deref(),
        workdir,
        environment,
        memory_mib,
        capability.as_ref().map(|capability| capability.name()),
        &cancel(paths),
        &paths.exit,
        &paths.sandbox_unavailable,
    )?;
    let output = || {
        Ok((
            Stdio::from(handles.clone_file(TaskArtifact::Stdout)?),
            Stdio::from(handles.clone_file(TaskArtifact::Stderr)?),
        ))
    };
    let priority = crate::give_way::creation_flags(env);
    Ok(match local_call {
        Some((job, _)) => start_suspended_in_job(aft, payload, job, priority, output)?,
        None => start(aft, &payload, priority, output)?,
    })
}

/// Windows gives the sandbox's first program its own `TEMP` and `TMP`. The task
/// child restores them for every shell that it starts; a shell that is the first
/// program does it itself.
const RESTORE_TEMP: &str = "$env:TEMP = $env:TMP = $env:TMPDIR; ";

fn bash_start_marker() -> io::Result<String> {
    let mut nonce = [0; 16];
    getrandom::fill(&mut nonce).map_err(io::Error::other)?;
    Ok(format!(
        "[AFT MXC start {}]",
        base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(nonce)
    ))
}

/// `first_path` goes in front of the folders Git Bash puts first in `PATH`.
fn bash_args(script_path: &Path, marker: &str, first_path: Option<&str>) -> Vec<String> {
    // The isolated environment drops Bash startup hooks. Require the builtin
    // to write the marker before the user script can run, then restore its argv.
    let mut args = vec![
        "--noprofile".into(),
        "--norc".into(),
        "-c".into(),
        r#"builtin printf '%s' "$2" || exit $?; [ -z "$3" ] || PATH="$3:$PATH"; set -- "$1"; . "$1""#.into(),
        "aft-bash".into(),
        script_path.display().to_string(),
        marker.into(),
    ];
    args.extend(first_path.map(str::to_owned));
    args
}

pub(super) fn prepare_temp(profile: &mut SandboxProfile, paths: &TaskPaths) -> io::Result<()> {
    prepare_temp_in(profile, &paths.io_dir)
}

pub(super) fn prepare_temp_in(profile: &mut SandboxProfile, parent: &Path) -> io::Result<()> {
    let temp = parent.canonicalize()?.join(TASK_TEMP);
    if profile.temp_dir != temp {
        std::fs::create_dir(&temp)?;
        profile.temp_dir = temp.clone();
        profile.data_policy.read_allow.push(temp.clone());
        profile.data_policy.write_allow.push(temp.clone());
    }
    // The provider can write inside scratch, but it must not redirect the
    // shell's scratch grant by replacing the directory with a junction.
    use std::os::windows::fs::MetadataExt;
    if std::fs::symlink_metadata(&temp)?.file_attributes() & 0x400 != 0
        || !std::fs::metadata(&temp)?.is_dir()
    {
        return Err(io::Error::other("invalid MXC scratch directory"));
    }
    Ok(())
}

/// Windows sets no `HOME`, and Git Bash looks there for `~/.gitconfig`, which
/// has the name for commits. Take the folder that `git.exe` takes without it.
fn set_bash_home(environment: &mut BTreeMap<OsString, OsString>, temp: &Path) {
    if environment.contains_key(OsStr::new("HOME")) {
        return;
    }
    let value = |wanted: &str| {
        environment
            .iter()
            .find(|(name, value)| name.eq_ignore_ascii_case(wanted) && !value.is_empty())
            .map(|(_, value)| value.clone())
    };
    let home = value("HOMEDRIVE")
        .zip(value("HOMEPATH"))
        .map(|(mut drive, path)| {
            drive.push(path);
            drive
        })
        .filter(|home| Path::new(home).is_dir())
        .or_else(|| value("USERPROFILE"))
        .unwrap_or_else(|| crate::windows_path::normalize_windows_path(temp).into_os_string());
    environment.insert("HOME".into(), home);
}

pub(super) fn environment(
    plan: &SpawnPlan,
    temp: &Path,
    env: &HashMap<String, String>,
    add_local_routes: impl FnOnce(&mut BTreeMap<OsString, OsString>),
) -> io::Result<BTreeMap<OsString, OsString>> {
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
    let dos_temp = crate::windows_path::normalize_windows_path(temp);
    environment.retain(|key, _| {
        !["TEMP", "TMP", "TMPDIR"]
            .iter()
            .any(|name| key.eq_ignore_ascii_case(name))
    });
    for key in ["TEMP", "TMP", "TMPDIR"] {
        environment.insert(key.into(), dos_temp.as_os_str().to_owned());
    }
    crate::agent_child_env::gradle_home::use_task_gradle_home(&mut environment, temp);
    // The local proxy also appends numbered Git configuration. Give the
    // worktree setting the next index only after the proxy entries are in place.
    add_local_routes(&mut environment);
    if let SpawnPlan::Launcher { project_root, .. } = plan {
        crate::windows_git_safe_directory::add(&mut environment, project_root);
    }
    Ok(environment)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn payload(
    profile: &SandboxProfile,
    command_line: String,
    first_program: bool,
    capture_pipes: bool,
    bash_start_marker: Option<&str>,
    workdir: &Path,
    environment: BTreeMap<OsString, OsString>,
    memory_mib: Option<u64>,
    call_capability: Option<&str>,
    cancel: &Path,
    exit: &Path,
    failure: &Path,
) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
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
    let mut payload = json!({
        "profile": serde_json::to_value(profile)?,
        "command_line": command_line,
        "first_program": first_program,
        "capture_pipes": capture_pipes,
        "cwd": crate::windows_path::normalize_windows_path(&workdir.canonicalize()?),
        "environment": environment,
        "memory_mib": memory_mib.filter(|&mib| mib > 0),
        "cancel": cancel,
        "exit": exit,
        "failure": failure,
    });
    if let Some(marker) = bash_start_marker {
        payload["bash_start_marker"] = json!(marker);
    }
    if let Some(name) = call_capability {
        payload["call_capability"] = json!(name);
    }
    Ok(serde_json::to_vec(&payload)?)
}

fn start(
    aft: &Path,
    payload: &[u8],
    priority: u32,
    output: impl Fn() -> io::Result<(Stdio, Stdio)>,
) -> io::Result<std::process::Child> {
    let mut child = start_process(aft, priority, output)?;
    let wrote = child.stdin.take().expect("piped stdin").write_all(payload);
    if let Err(error) = wrote {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok(child)
}

pub(super) fn start_provider(aft: &Path, payload: Vec<u8>) -> io::Result<std::process::Child> {
    let child = start_process(aft, 0, || Ok((Stdio::piped(), Stdio::piped())))?;
    // Begin supervision even if the launcher stalls before reading its request.
    send_in_background(child, payload)
}

/// Create the launcher inside the call Job without letting it run. MXC starts the
/// guest from this process, so the whole sandbox inherits the Job. The registry
/// resumes the launcher once the call's proxy and agent accept that Job.
fn start_suspended_in_job(
    aft: &Path,
    payload: Vec<u8>,
    job: &crate::local_secret::windows_job::WindowsJob,
    priority: u32,
    output: impl Fn() -> io::Result<(Stdio, Stdio)>,
) -> io::Result<std::process::Child> {
    let mut child = start_process(
        aft,
        windows_sys::Win32::System::Threading::CREATE_SUSPENDED | priority,
        output,
    )?;
    job.assign_keeping_suspended(&mut child)?;
    // A suspended launcher reads nothing, so writing here could block forever.
    send_in_background(child, payload)
}

fn send_in_background(
    mut child: std::process::Child,
    payload: Vec<u8>,
) -> io::Result<std::process::Child> {
    let mut stdin = child.stdin.take().expect("piped stdin");
    if let Err(error) = std::thread::Builder::new().spawn(move || stdin.write_all(&payload)) {
        let _ = child.kill();
        let _ = child.wait();
        return Err(error);
    }
    Ok(child)
}

fn start_process(
    aft: &Path,
    extra_flags: u32,
    output: impl Fn() -> io::Result<(Stdio, Stdio)>,
) -> io::Result<std::process::Child> {
    let start = |flags| -> io::Result<std::process::Child> {
        let (stdout, stderr) = output()?;
        Command::new(aft)
            .args(["sandbox-launch", "--mxc-stdin"])
            .creation_flags(flags)
            .stdin(Stdio::piped())
            .stdout(stdout)
            .stderr(stderr)
            .spawn_locked()
    };
    let flags = NO_WINDOW | NEW_PROCESS_GROUP | extra_flags;
    start(flags | BREAKAWAY_FROM_JOB).or_else(|error| {
        if error.raw_os_error() == Some(5) {
            start(flags)
        } else {
            Err(error)
        }
    })
}

pub fn quote(arg: &str) -> String {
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

#[cfg(test)]
#[test]
fn mxc_payload_names_a_capability_only_for_a_local_secret_call() {
    let temp = tempfile::tempdir().unwrap();
    let profile = SandboxProfile::build(
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        temp.path().to_path_buf(),
    )
    .unwrap();
    let build = |capability: Option<&str>| {
        let path = Path::new(r"C:\control\file");
        let environment = BTreeMap::new();
        serde_json::from_slice::<serde_json::Value>(
            &payload(
                &profile,
                "guest.exe".into(),
                false,
                true,
                None,
                temp.path(),
                environment,
                None,
                capability,
                path,
                path,
                path,
            )
            .unwrap(),
        )
        .unwrap()
    };
    let ordinary = build(None);
    assert!(ordinary.get("call_capability").is_none(), "{ordinary}");
    let mut local = build(Some("aftSecretTest"));
    let added = local.as_object_mut().unwrap().remove("call_capability");
    assert_eq!(added, Some(json!("aftSecretTest")));
    assert_eq!(
        local, ordinary,
        "local secrets changed another request field"
    );
}

#[cfg(test)]
#[test]
fn windows_mxc_git_bash_marks_before_sourcing_the_script() {
    let bash = std::env::var_os("AFT_TEST_GIT_BASH")
        .map(PathBuf::from)
        .or_else(|| {
            // A Git wrapper earlier on PATH may not live next to Git Bash.
            which::which_all("git.exe").ok()?.find_map(|git| {
                let bash = git.parent()?.parent()?.join("bin/bash.exe");
                bash.is_file().then_some(bash)
            })
        })
        .expect("Git Bash is required; set AFT_TEST_GIT_BASH if Git is not on PATH");
    let temp = tempfile::tempdir().unwrap();
    let script = crate::windows_path::normalize_windows_path(&temp.path().join("user script.sh"));
    std::fs::write(
        &script,
        b"printf '<%s|%s|%s|%s>' \"$0\" \"$#\" \"$1\" \"$PATH\"\n",
    )
    .unwrap();
    let marker = bash_start_marker().unwrap();
    let run = |first_path: Option<&str>| {
        let output = Command::new(&bash)
            .env_clear()
            .args(bash_args(&script, &marker, first_path))
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let output = String::from_utf8(output.stdout).unwrap();
        let start = format!("{marker}<aft-bash|1|{}|", script.display());
        let path = output
            .strip_prefix(&start)
            .and_then(|rest| rest.strip_suffix('>'));
        path.unwrap_or_else(|| panic!("{start} is missing from {output}"))
            .to_owned()
    };
    let ordinary = run(None);
    assert!(!ordinary.is_empty() && !ordinary.starts_with(':'));
    assert_eq!(
        run(Some("/c/Windows/System32/OpenSSH")),
        format!("/c/Windows/System32/OpenSSH:{ordinary}")
    );
}

#[cfg(test)]
#[test]
fn mxc_git_bash_gets_the_persons_home_folder() {
    let temp = Path::new(r"C:\task\temp");
    let home = |set: &[(&str, &str)]| {
        let mut environment = set
            .iter()
            .map(|(name, value)| (OsString::from(name), OsString::from(value)))
            .collect();
        set_bash_home(&mut environment, temp);
        environment[OsStr::new("HOME")].clone()
    };
    let person = r"C:\Users\Jörg Müller";
    assert_eq!(home(&[("UserProfile", person)]), person);
    assert_eq!(
        home(&[("USERPROFILE", person), ("HOME", r"D:\home")]),
        r"D:\home"
    );
    assert_eq!(home(&[]), temp.as_os_str());
}
