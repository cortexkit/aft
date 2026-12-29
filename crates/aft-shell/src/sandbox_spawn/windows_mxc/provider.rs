use super::{spawn, SpawnPlan, STOP_UNCONFIRMED};
use crate::bash_background::persistence::TaskPaths;
use crate::format::{FormatError, SubprocessOutcome};
use crate::sandbox_profile::SandboxProfile;
use std::collections::{BTreeMap, HashMap};
use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub(crate) enum CaptureOutcome {
    Completed(SubprocessOutcome),
    TimedOut,
    ProviderStartFailed(String),
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn capture(
    plan: &mut SpawnPlan,
    paths: &TaskPaths,
    argv: &[String],
    cwd: &Path,
    overrides: &HashMap<String, String>,
    memory_mib: Option<u64>,
    deadline: Instant,
    capture_bytes: usize,
) -> Result<CaptureOutcome, Box<dyn std::error::Error>> {
    let SpawnPlan::Launcher { profile, .. } = plan else {
        return Err(io::Error::other("provider requires an MXC launch plan").into());
    };
    spawn::prepare_temp(profile, paths)?;
    let SpawnPlan::Launcher {
        profile,
        launcher_path,
        ..
    } = &*plan
    else {
        unreachable!("only the launcher profile's scratch was updated");
    };
    let environment = spawn::environment(plan, &profile.temp_dir, overrides, |_| {})?;
    let path = environment
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case("PATH"));
    let executable = match which::which_in(&argv[0], path.map(|(_, path)| path), cwd) {
        Ok(executable) => executable,
        Err(error) => return Ok(CaptureOutcome::ProviderStartFailed(error.to_string())),
    };
    // Path normalization is lossy for non-Unicode names. Do not let it
    // turn the configured executable into a different name.
    if executable.to_str().is_none() {
        return Ok(CaptureOutcome::ProviderStartFailed(
            "non-Unicode provider executable path".into(),
        ));
    }
    supervise(
        profile,
        launcher_path,
        &executable,
        &argv[1..],
        cwd,
        environment,
        memory_mib,
        deadline,
        capture_bytes,
        paths,
        "mxc-provider",
    )
}

/// Ask the user's ssh about itself or its configuration inside the call's sandbox
/// rules. `ssh -G` can run `Match exec` commands from a file the command wrote, so
/// running it outside would let the command leave the sandbox. The probe runs in a
/// new container that isn't part of the call, so a program it starts can't use the
/// call's agent pipe or proxy.
#[allow(clippy::too_many_arguments)]
pub(crate) fn probe(
    plan: &SpawnPlan,
    paths: &TaskPaths,
    program: &Path,
    args: &[String],
    cwd: &Path,
    overrides: &HashMap<String, String>,
    withheld: impl Fn(&str) -> bool,
    deadline: Instant,
    capture_bytes: usize,
) -> Result<SubprocessOutcome, Box<dyn std::error::Error>> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let SpawnPlan::Launcher {
        profile,
        launcher_path,
        ..
    } = plan
    else {
        return Err(io::Error::other("the probe requires an MXC launch plan").into());
    };
    if program.to_str().is_none() {
        return Err(io::Error::other("non-Unicode probe program").into());
    }
    let name = format!("mxc-probe-{}", NEXT.fetch_add(1, Ordering::Relaxed));
    // The running command owns the task's scratch, so the probe gets its own.
    let parent = paths.io_dir.join(&name);
    std::fs::create_dir(&parent)?;
    let result = (|| {
        let mut profile = profile.clone();
        spawn::prepare_temp_in(&mut profile, &parent)?;
        let mut environment = spawn::environment(plan, &profile.temp_dir, overrides, |_| {})?;
        environment.retain(|name, _| name.to_str().is_some_and(|name| !withheld(name)));
        supervise(
            &profile,
            launcher_path,
            program,
            args,
            cwd,
            environment,
            None,
            deadline,
            capture_bytes,
            paths,
            &name,
        )
    })();
    let _ = std::fs::remove_dir_all(&parent);
    match result? {
        CaptureOutcome::Completed(output) => Ok(output),
        CaptureOutcome::TimedOut => Err(io::Error::from(io::ErrorKind::TimedOut).into()),
        CaptureOutcome::ProviderStartFailed(error) => Err(io::Error::other(error).into()),
    }
}

/// Run one program in its own container and wait for it. `name` keeps its
/// supervision files apart from the shell's and from other programs'.
#[allow(clippy::too_many_arguments)]
fn supervise(
    profile: &SandboxProfile,
    launcher_path: &Path,
    executable: &Path,
    args: &[String],
    cwd: &Path,
    environment: BTreeMap<OsString, OsString>,
    memory_mib: Option<u64>,
    deadline: Instant,
    capture_bytes: usize,
    paths: &TaskPaths,
    name: &str,
) -> Result<CaptureOutcome, Box<dyn std::error::Error>> {
    let program = executable.to_string_lossy();
    let executable = crate::windows_path::normalize_windows_path(executable);
    let mut command_line = spawn::quote(&executable.to_string_lossy());
    for arg in args {
        command_line.push(' ');
        command_line.push_str(&spawn::quote(arg));
    }

    // Keep supervision markers separate from the shell's markers and outside
    // the guest's writable scratch. Only the MXC supervisor writes completion.
    let cancel = paths.control_dir.join(format!("{name}-cancel"));
    let exit = paths.control_dir.join(format!("{name}-exit"));
    let failure = paths.control_dir.join(format!("{name}-failure"));
    let mut profile = profile.clone();
    profile.read_deny.push(paths.control_dir.clone());
    profile.write_deny.push(paths.control_dir.clone());
    let payload = spawn::payload(
        &profile,
        command_line,
        false,
        true,
        None,
        cwd,
        environment,
        memory_mib,
        None,
        &cancel,
        &exit,
        &failure,
    )?;
    if Instant::now() >= deadline {
        return Ok(CaptureOutcome::TimedOut);
    }
    let child = spawn::start_provider(launcher_path, payload)?;
    let completed = || {
        (!failure.try_exists().unwrap_or(true)).then_some(())?;
        std::fs::read_to_string(&exit).ok()?.parse::<i32>().ok()
    };
    let result = crate::format::wait_with_deadline_with_limit(
        child,
        &program,
        deadline,
        || false,
        capture_bytes,
        |child| {
            let pid = child.id();
            let confirmed = crate::bash_background::registry::mxc_stop_confirmed(
                Duration::from_secs(3),
                || std::fs::File::create_new(&cancel).is_ok(),
                || matches!(child.try_wait(), Ok(None)),
                || completed().is_some(),
                || crate::bash_background::process::terminate_pid(pid),
            );
            confirmed
                .then_some(())
                .ok_or_else(|| STOP_UNCONFIRMED.into())
        },
    );
    match result {
        Ok(output)
            if output
                .status
                .code()
                .is_some_and(|code| completed() == Some(code)) =>
        {
            Ok(CaptureOutcome::Completed(output))
        }
        // MXC cannot reliably distinguish a found-but-invalid executable from
        // a sandbox setup failure. Without confirmed completion, refuse.
        Ok(_) => Err(io::Error::other("MXC provider completion was not confirmed").into()),
        Err(FormatError::Timeout { .. }) => Ok(CaptureOutcome::TimedOut),
        Err(error) => Err(io::Error::other(error.to_string()).into()),
    }
}
