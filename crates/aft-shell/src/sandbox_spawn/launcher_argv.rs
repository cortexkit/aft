use super::{
    command_argv_for_plan, Command, LaunchReport, OsStr, OsString, Path, PathBuf, PreparedTask,
    RawFd, SandboxMode, SandboxProfile, SpawnPlan,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum LauncherWireMode {
    Current,
    /// A saved launch whose launcher may not know `--report-file` yet.
    WithoutReportFile,
    /// A saved launch that is older still and spells a sandbox mode `relaxed`.
    LegacyRelaxed,
}

impl LauncherWireMode {
    fn profile_json(self, profile: &SandboxProfile) -> Result<String, String> {
        match self {
            Self::Current | Self::WithoutReportFile => serde_json::to_string(profile),
            Self::LegacyRelaxed => {
                if profile.mode != SandboxMode::Standard {
                    return Err("saved relaxed launcher profile changed sandbox mode".into());
                }
                serde_json::to_value(profile).and_then(|mut wire| {
                    wire["mode"] = "relaxed".into();
                    serde_json::to_string(&wire)
                })
            }
        }
        .map_err(|error| format!("failed to serialize sandbox profile: {error}"))
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn launcher_argv(
    profile: &SandboxProfile,
    launcher_path: &Path,
    program: &OsStr,
    args: &[OsString],
    _task_marker: &Path,
    marker_fds: Option<(RawFd, RawFd)>,
    prepared: Option<&PreparedTask>,
) -> Result<(OsString, Vec<OsString>, Option<LaunchReport>), String> {
    let wire_mode = prepared.map_or(LauncherWireMode::Current, |task| task.1);
    // Only a launch with marker descriptors also inherits the announcement
    // channel. A terminal gets neither, so its profile must not name one.
    let with_channel = marker_fds
        .and_then(|_| prepared?.helper_channel(profile))
        .map(|_| {
            let mut profile = profile.clone();
            if let Some(door) = &mut profile.program_door {
                door.announced_channel = Some(super::CHILD_CHANNEL_FD);
            } else if let Some(local) = &mut profile.local_secret {
                local.agent_channel = Some(super::CHILD_CHANNEL_FD);
            }
            profile
        });
    #[cfg(target_os = "linux")]
    if profile.program_door.is_some() && with_channel.is_none() {
        return Err(super::sandbox_escape::UNAVAILABLE.to_owned());
    }
    let profile_json = wire_mode.profile_json(with_channel.as_ref().unwrap_or(profile))?;
    // The profile's temporary folder belongs to this task alone.
    let report = (wire_mode == LauncherWireMode::Current)
        .then(|| LaunchReport::create(&profile.temp_dir))
        .flatten();
    let report_option: Vec<OsString> = report
        .iter()
        .flat_map(|report| ["--report-file".into(), report.path().into()])
        .collect();
    // With marker descriptors, a `/bin/sh` supervisor records an exit status
    // when the launcher fails before the target runs. Exit status 78 alone
    // cannot say who failed, because the target may legitimately exit 78
    // after the launcher has exec'd it. The launcher therefore writes the
    // `sandbox_unavailable` failure marker itself, through `--failure-fd`,
    // only when confinement could not be applied; the supervisor reads that
    // marker instead of guessing from the status.
    let Some((exit_fd, failure_fd)) = marker_fds else {
        let mut wrapped = vec![
            OsString::from("sandbox-launch"),
            OsString::from("--profile-json"),
            OsString::from(profile_json),
        ];
        wrapped.extend(report_option);
        wrapped.extend([OsString::from("--"), program.to_os_string()]);
        #[cfg(feature = "test-timing-hooks")]
        if let Some(gate) = std::env::var_os("AFT_TEST_SANDBOX_START_GATE") {
            wrapped.splice(1..1, [OsString::from("--test-start-gate"), gate]);
        }
        wrapped.extend_from_slice(args);
        return Ok((launcher_path.as_os_str().to_os_string(), wrapped, report));
    };

    let mut wrapped = vec![
        OsString::from("-c"),
        OsString::from(
            r#"launcher=$1
profile_json=$2
exit_fd=$3
failure_fd=$4
shift 4
"$launcher" sandbox-launch --profile-json "$profile_json" --failure-fd "$failure_fd" "$@"
code=$?
if [ "$code" -eq 78 ] && [ -s "/dev/fd/$failure_fd" ]; then
  if [ ! -s "/dev/fd/$exit_fd" ]; then
    printf "%s" "$code" >&"$exit_fd"
  fi
fi
exit "$code""#,
        ),
        OsString::from("aft-sandbox-supervisor"),
        launcher_path.as_os_str().to_os_string(),
        OsString::from(profile_json),
        OsString::from(exit_fd.to_string()),
        OsString::from(failure_fd.to_string()),
    ];
    wrapped.extend(report_option);
    #[cfg(feature = "test-timing-hooks")]
    if let Some(gate) = std::env::var_os("AFT_TEST_SANDBOX_START_GATE") {
        wrapped.extend([OsString::from("--test-start-gate"), gate]);
    }
    wrapped.extend([OsString::from("--"), program.to_os_string()]);
    wrapped.extend_from_slice(args);
    Ok((OsString::from("/bin/sh"), wrapped, report))
}

/// Build a detached `Command` while enforcing the required launch plan.
/// `around` may put another program in front of the plan's launcher.
///
/// Windows detached spawns route through the shell-candidate ladder, which
/// enforces the plan inline, so this helper is Unix-only.
pub(crate) fn detached_command_for_plan(
    plan: &SpawnPlan,
    program: &OsStr,
    args: &[OsString],
    task_marker: &Path,
    exit_fd: RawFd,
    failure_fd: RawFd,
    around: impl FnOnce(PathBuf, Vec<OsString>) -> (PathBuf, Vec<OsString>),
) -> Result<(Command, Option<LaunchReport>), String> {
    let (program, args, report) = command_argv_for_plan(
        plan,
        program,
        args,
        task_marker,
        Some((exit_fd, failure_fd)),
    )?;
    let (program, args) = around(program.into(), args);
    // Session setup requires pre_exec, so execvp can resolve the final child PATH.
    let mut command = crate::effective_path::new_command(program).build_unresolved();
    command.args(args);
    Ok((command, report))
}
