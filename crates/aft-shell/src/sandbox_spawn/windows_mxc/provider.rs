use super::{spawn, SpawnPlan, STOP_UNCONFIRMED};
use crate::bash_background::persistence::TaskPaths;
use crate::format::{FormatError, SubprocessOutcome};
use std::collections::HashMap;
use std::io;
use std::path::Path;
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
    let environment = spawn::environment(plan, &profile.temp_dir, overrides)?;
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
    let executable = crate::windows_path::normalize_windows_path(&executable);
    let mut command_line = spawn::quote(&executable.to_string_lossy());
    for arg in &argv[1..] {
        command_line.push(' ');
        command_line.push_str(&spawn::quote(arg));
    }

    // Keep supervision markers separate from the shell's markers and outside
    // the guest's writable scratch. Only the MXC supervisor writes completion.
    let cancel = paths.control_dir.join("mxc-provider-cancel");
    let exit = paths.control_dir.join("mxc-provider-exit");
    let failure = paths.control_dir.join("mxc-provider-failure");
    let mut profile = profile.clone();
    profile.read_deny.push(paths.control_dir.clone());
    profile.write_deny.push(paths.control_dir.clone());
    let payload = spawn::payload(
        &profile,
        command_line,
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
        &argv[0],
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
