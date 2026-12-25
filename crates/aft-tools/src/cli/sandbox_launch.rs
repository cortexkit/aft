#[cfg(any(target_os = "macos", target_os = "linux"))]
use aft::sandbox_profile::SandboxProfile;
use std::ffi::OsString;
use std::fmt;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::fs::{File, OpenOptions};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::fd::{FromRawFd, RawFd};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::os::unix::process::CommandExt;
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::path::{Path, PathBuf};
#[cfg(any(target_os = "macos", target_os = "linux"))]
use std::process::Command;

#[cfg(target_os = "linux")]
mod bubblewrap_probe;
#[cfg(all(test, target_os = "linux"))]
#[path = "sandbox_launch/tests/bwrap/tests.rs"]
mod bwrap_tests;
#[cfg(target_os = "linux")]
mod linux_host;
#[cfg(any(windows, test))]
mod mxc_policy;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod native;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "sandbox_launch/tests/policy_goldens.rs"]
mod policy_goldens;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod report_sink;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "sandbox_launch/tests/seatbelt_tests.rs"]
mod seatbelt;
#[cfg(windows)]
mod windows;

pub const SANDBOX_UNAVAILABLE_EXIT_CODE: i32 = 78;

#[cfg(unix)]
pub(crate) fn managed_path_backend(
) -> Option<aft::bash_permissions::host_lane_analyzer::ManagedPathBackend> {
    use aft::bash_permissions::host_lane_analyzer::ManagedPathBackend;
    #[cfg(target_os = "macos")]
    // The launcher applies Seatbelt for every non-Off mode and fails closed on error.
    return Some(ManagedPathBackend::Seatbelt);
    #[cfg(target_os = "linux")]
    return linux_host::bubblewrap_available().then_some(ManagedPathBackend::Bubblewrap);
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    return None;
}

#[derive(Debug)]
pub struct SandboxLaunchError {
    message: String,
    exit_code: i32,
}

impl SandboxLaunchError {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    fn usage(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: 2,
        }
    }

    #[cfg(any(target_os = "macos", target_os = "linux", windows))]
    fn runtime(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: 1,
        }
    }

    fn unavailable(message: impl Into<String>) -> Self {
        let message = message.into();
        #[cfg(not(windows))]
        let message = format!("sandbox_unavailable: {message}");
        Self {
            message,
            exit_code: SANDBOX_UNAVAILABLE_EXIT_CODE,
        }
    }

    pub fn exit_code(&self) -> i32 {
        self.exit_code
    }
}

impl fmt::Display for SandboxLaunchError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SandboxLaunchError {}

pub fn run(args: Vec<OsString>) -> Result<(), SandboxLaunchError> {
    #[cfg(windows)]
    return windows::run(args);
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = args;
        return Err(SandboxLaunchError::unavailable(
            "sandbox-launch is supported only on macOS and Linux",
        ));
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        // The re-entered launcher inside bubblewrap hands these arguments,
        // unchanged, to the shared launcher after AFT's own checks.
        #[cfg(target_os = "linux")]
        let raw_args = args.clone();
        let args = LaunchArgs::parse(args)?;
        if args.help {
            super::help::print_usage("sandbox-launch");
            return Ok(());
        }
        if args.support {
            return print_support();
        }

        if args.command.is_empty() {
            return Err(SandboxLaunchError::usage("missing target command after --"));
        }
        #[cfg(target_os = "linux")]
        if args.bwrap_inner {
            return native::run_inner(&args, raw_args);
        }
        #[cfg(target_os = "linux")]
        if let Some(arg) = args.inner_only_argument() {
            return Err(SandboxLaunchError::usage(format!(
                "unknown sandbox-launch argument: {arg}"
            )));
        }

        let mut reports = report_sink::ReportSink::open(args.report_file.as_deref());
        let source_count = usize::from(args.profile_fd.is_some())
            + usize::from(args.profile_file.is_some())
            + usize::from(args.profile_json.is_some());
        if source_count != 1 {
            return Err(SandboxLaunchError::usage(
                "exactly one of --profile-fd, --profile-file, or --profile-json is required",
            ));
        }
        let profile = if let Some(fd) = args.profile_fd {
            read_profile(fd)?
        } else if let Some(path) = args.profile_file.as_deref() {
            read_profile_file(path)?
        } else {
            read_profile_json(args.profile_json.as_deref().expect("source count checked"))?
        };
        #[cfg(feature = "test-timing-hooks")]
        if let Some(gate) = args.start_gate.as_ref() {
            std::fs::write(gate.with_extension("ready"), b"ready")
                .map_err(|error| SandboxLaunchError::runtime(error.to_string()))?;
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
            while !gate.exists() {
                if std::time::Instant::now() >= deadline {
                    return Err(SandboxLaunchError::runtime("sandbox start gate timed out"));
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        let original = args.remote_strict.then(|| profile.clone());
        let profile = profile
            .canonicalize_for_launch()
            .map_err(|error| SandboxLaunchError::unavailable(error.to_string()));
        let applied = profile.and_then(|profile| {
            // Seal while still privileged: confinement must not be able to
            // block descriptor flag changes. CLOEXEC keeps this launcher’s
            // error write available but closes the channel in the target.
            for fd in [args.failure_fd, args.agent_channel_fd]
                .into_iter()
                .flatten()
            {
                seal_channel_fd(fd).map_err(SandboxLaunchError::unavailable)?;
            }
            if let Some(original) = original {
                if profile != original {
                    return Err(SandboxLaunchError::unavailable(
                        "remote shell sandbox paths changed before launch",
                    ));
                }
                return apply_remote_sandbox(&profile).map(|()| true);
            }
            if profile.mode == aft::config::SandboxMode::Off {
                add_off_worker_gh_warning(&profile, &mut reports);
                reports.publish();
                return Ok(true);
            }
            // The shared launcher applies the backend and execs the target
            // itself; it returns only with a refusal or a failed exec.
            native::launch(&args, &profile, reports).map(|()| false)
        });
        if report_failure(&args, applied)? {
            exec_target(&args.command)?;
        }
        Ok(())
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Debug, Default)]
struct LaunchArgs {
    #[cfg(target_os = "linux")]
    bwrap_inner: bool,
    /// Private setup channel of the launcher re-entered inside bubblewrap.
    #[cfg(target_os = "linux")]
    setup_fd: Option<i32>,
    /// Descriptors the re-entered launcher passes on to the target.
    #[cfg(target_os = "linux")]
    keep_fds: Vec<i32>,
    #[cfg(feature = "test-timing-hooks")]
    start_gate: Option<PathBuf>,
    profile_fd: Option<i32>,
    profile_file: Option<PathBuf>,
    profile_json: Option<String>,
    remote_strict: bool,
    failure_marker: Option<PathBuf>,
    /// Inherited descriptor that receives the failure marker when
    /// confinement cannot be applied. A caller supervising the launch uses
    /// it to tell a launcher failure from a target that exits with the same
    /// status after a successful launch.
    failure_fd: Option<i32>,
    /// Inherited channel on which AFT learns who connects to the call's SSH agent
    /// where bubblewrap is missing. The target never gets it.
    agent_channel_fd: Option<i32>,
    /// File for the report of a launch that wasn't refused. The launcher
    /// deletes it by name before the target starts.
    report_file: Option<PathBuf>,
    /// The open report file, for the launcher re-entered inside bubblewrap.
    #[cfg(target_os = "linux")]
    report_fd: Option<i32>,
    command: Vec<OsString>,
    help: bool,
    support: bool,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Clone, Copy)]
enum LaunchOption {
    #[cfg(target_os = "linux")]
    BwrapInner,
    #[cfg(target_os = "linux")]
    SetupFd,
    #[cfg(target_os = "linux")]
    KeepFd,
    #[cfg(target_os = "linux")]
    ReportFd,
    #[cfg(feature = "test-timing-hooks")]
    StartGate,
    Help,
    Support,
    RemoteStrict,
    ProfileFd,
    ProfileFile,
    ProfileJson,
    FailureFd,
    FailureMarker,
    AgentChannelFd,
    ReportFile,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Clone, Copy)]
enum ValueSyntax {
    Flag,
    Separate(&'static str),
    SeparateOrInline(&'static str),
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
const LAUNCH_OPTIONS: &[(LaunchOption, &str, ValueSyntax)] = {
    use LaunchOption::*;
    use ValueSyntax::*;

    &[
        #[cfg(target_os = "linux")]
        (BwrapInner, "--bwrap-inner", Flag),
        #[cfg(target_os = "linux")]
        (SetupFd, "--setup-fd", Separate("an integer value")),
        #[cfg(target_os = "linux")]
        (KeepFd, "--keep-fd", Separate("an integer value")),
        #[cfg(target_os = "linux")]
        (ReportFd, "--report-fd", Separate("an integer value")),
        #[cfg(feature = "test-timing-hooks")]
        (StartGate, "--test-start-gate", Separate("a path")),
        (Help, "--help", Flag),
        (Help, "-h", Flag),
        (Support, "--support", Flag),
        (RemoteStrict, "--remote-strict", Flag),
        (
            ProfileFd,
            "--profile-fd",
            SeparateOrInline("an integer value"),
        ),
        (
            ProfileFile,
            "--profile-file",
            SeparateOrInline("a path value"),
        ),
        (ProfileJson, "--profile-json", Separate("a JSON value")),
        (FailureFd, "--failure-fd", Separate("an integer value")),
        (
            FailureMarker,
            "--failure-marker",
            SeparateOrInline("a path value"),
        ),
        (
            AgentChannelFd,
            "--agent-channel-fd",
            Separate("an integer value"),
        ),
        (ReportFile, "--report-file", Separate("a path")),
    ]
};

#[cfg(any(target_os = "macos", target_os = "linux"))]
impl LaunchArgs {
    fn parse(args: Vec<OsString>) -> Result<Self, SandboxLaunchError> {
        let mut parsed = Self::default();
        let mut args = args.into_iter();
        while let Some(arg) = args.next() {
            if arg == "--" {
                parsed.command.extend(args);
                break;
            }
            let inline = arg.to_str().and_then(|arg| arg.split_once('='));
            let matched = LAUNCH_OPTIONS.iter().find_map(|&(option, name, syntax)| {
                if arg == name {
                    return Some((option, name, syntax, None));
                }
                let (key, value) = inline?;
                (key == name && matches!(syntax, ValueSyntax::SeparateOrInline(_))).then_some((
                    option,
                    name,
                    syntax,
                    Some(value),
                ))
            });
            let Some((option, name, syntax, inline_value)) = matched else {
                return Err(SandboxLaunchError::usage(format!(
                    "unknown sandbox-launch argument: {}",
                    arg.to_string_lossy()
                )));
            };
            let mut value = || {
                let expected = match syntax {
                    ValueSyntax::Separate(expected) | ValueSyntax::SeparateOrInline(expected) => {
                        expected
                    }
                    ValueSyntax::Flag => unreachable!("flag {name} has no value"),
                };
                inline_value
                    .map(OsString::from)
                    .or_else(|| args.next())
                    .ok_or_else(|| SandboxLaunchError::usage(format!("{name} requires {expected}")))
            };

            match option {
                #[cfg(target_os = "linux")]
                LaunchOption::BwrapInner => parsed.bwrap_inner = true,
                #[cfg(target_os = "linux")]
                LaunchOption::SetupFd => parsed.setup_fd = Some(parse_fd(name, &value()?)?),
                #[cfg(target_os = "linux")]
                LaunchOption::KeepFd => parsed.keep_fds.push(parse_fd(name, &value()?)?),
                #[cfg(target_os = "linux")]
                LaunchOption::ReportFd => parsed.report_fd = Some(parse_fd(name, &value()?)?),
                #[cfg(feature = "test-timing-hooks")]
                LaunchOption::StartGate => parsed.start_gate = Some(PathBuf::from(value()?)),
                LaunchOption::Help => parsed.help = true,
                LaunchOption::Support => parsed.support = true,
                LaunchOption::RemoteStrict => parsed.remote_strict = true,
                LaunchOption::ProfileFd => parsed.profile_fd = Some(parse_fd(name, &value()?)?),
                LaunchOption::ProfileFile => parsed.profile_file = Some(PathBuf::from(value()?)),
                LaunchOption::ProfileJson => {
                    parsed.profile_json =
                        Some(value()?.into_string().map_err(|_| {
                            SandboxLaunchError::usage("--profile-json must be UTF-8")
                        })?);
                }
                LaunchOption::FailureFd => parsed.failure_fd = Some(parse_fd(name, &value()?)?),
                LaunchOption::FailureMarker => {
                    parsed.failure_marker = Some(PathBuf::from(value()?))
                }
                LaunchOption::AgentChannelFd => {
                    parsed.agent_channel_fd = Some(parse_fd(name, &value()?)?)
                }
                LaunchOption::ReportFile => parsed.report_file = Some(PathBuf::from(value()?)),
            }
        }
        Ok(parsed)
    }

    /// An option that only the re-entered launcher inside bubblewrap takes.
    #[cfg(target_os = "linux")]
    fn inner_only_argument(&self) -> Option<&'static str> {
        if self.setup_fd.is_some() {
            Some("--setup-fd")
        } else if !self.keep_fds.is_empty() {
            Some("--keep-fd")
        } else if self.report_fd.is_some() {
            Some("--report-fd")
        } else {
            None
        }
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn parse_fd(flag: &str, value: &OsString) -> Result<i32, SandboxLaunchError> {
    let value = value
        .to_str()
        .ok_or_else(|| SandboxLaunchError::usage(format!("{flag} must be valid UTF-8")))?;
    let fd = value
        .parse::<i32>()
        .map_err(|_| SandboxLaunchError::usage(format!("{flag} must be a non-negative integer")))?;
    if fd < 0 {
        return Err(SandboxLaunchError::usage(format!(
            "{flag} must be a non-negative integer"
        )));
    }
    Ok(fd)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn read_profile_json(value: &str) -> Result<SandboxProfile, SandboxLaunchError> {
    serde_json::from_str(value).map_err(|error| {
        SandboxLaunchError::usage(format!("invalid --profile-json value: {error}"))
    })
}

#[cfg(unix)]
fn read_profile<T: serde::de::DeserializeOwned>(fd: RawFd) -> Result<T, SandboxLaunchError> {
    // Validate first because constructing `File` ownership from a closed raw
    // descriptor triggers Rust's IO-safety abort instead of a recoverable error.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Err(SandboxLaunchError::runtime(format!(
            "sandbox profile fd {fd} is not open: {}",
            std::io::Error::last_os_error()
        )));
    }

    // The launcher owns this inherited descriptor. Dropping the File before
    // parsing guarantees the target cannot inherit profile contents.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|error| {
        SandboxLaunchError::runtime(format!("failed to read sandbox profile fd {fd}: {error}"))
    })?;
    drop(file);
    serde_json::from_slice(&bytes).map_err(|error| {
        SandboxLaunchError::usage(format!("invalid sandbox profile JSON: {error}"))
    })
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn read_profile_file(path: &Path) -> Result<SandboxProfile, SandboxLaunchError> {
    let mut file = File::open(path).map_err(|error| {
        SandboxLaunchError::runtime(format!(
            "failed to open sandbox profile file {}: {error}",
            path.display()
        ))
    })?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(|error| {
        SandboxLaunchError::runtime(format!(
            "failed to read sandbox profile file {}: {error}",
            path.display()
        ))
    })?;
    drop(file);
    let _ = std::fs::remove_file(path);
    serde_json::from_slice(&bytes).map_err(|error| {
        SandboxLaunchError::usage(format!("invalid sandbox profile JSON: {error}"))
    })
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn report_failure<T>(
    args: &LaunchArgs,
    setup: Result<T, SandboxLaunchError>,
) -> Result<T, SandboxLaunchError> {
    if setup
        .as_ref()
        .is_err_and(|error| error.exit_code == SANDBOX_UNAVAILABLE_EXIT_CODE)
    {
        if let Some(path) = args.failure_marker.as_deref() {
            let _ = write_failure_marker(path);
        }
        if let Some(fd) = args.failure_fd {
            let _ = write_failure_fd(fd);
        }
    }
    setup
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn write_failure_marker(path: &Path) -> std::io::Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)?;
    file.write_all(b"sandbox_unavailable")?;
    aft_store::sync::sync_all(&file, path)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn write_failure_fd(fd: RawFd) -> std::io::Result<()> {
    write_marker_fd(fd, b"sandbox_unavailable")
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn write_marker_fd(fd: RawFd, marker: &[u8]) -> std::io::Result<()> {
    // Validate first: building a `File` from a closed descriptor aborts
    // under Rust's IO-safety checks instead of returning an error.
    if unsafe { libc::fcntl(fd, libc::F_GETFD) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: the descriptor is open and belongs to the supervising caller;
    // ManuallyDrop leaves it open so this write does not close it.
    let mut file = std::mem::ManuallyDrop::new(unsafe { File::from_raw_fd(fd) });
    file.write_all(marker)
}

#[cfg(unix)]
fn seal_channel_fd(fd: RawFd) -> Result<(), String> {
    // Keep the channel available to the launcher, but never delegate it to the
    // successfully jailed executable, even in reserved marker slots.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    if flags < 0 {
        if std::io::Error::last_os_error().raw_os_error() == Some(libc::EBADF) {
            return Ok(());
        }
        return Err(format!(
            "cannot inspect failure descriptor: {}",
            std::io::Error::last_os_error()
        ));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
        return Err(format!(
            "cannot seal failure descriptor: {}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn apply_remote_sandbox(_: &SandboxProfile) -> Result<(), SandboxLaunchError> {
    Err(SandboxLaunchError::unavailable(
        "remote shell confinement is not enforceable on macOS",
    ))
}

#[cfg(target_os = "linux")]
use linux_host::apply_remote_sandbox;

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn add_off_worker_gh_warning(profile: &SandboxProfile, reports: &mut report_sink::ReportSink) {
    if profile.worker_gh_fence == Some(aft::sandbox_profile::WorkerGhFence::Unenforced) {
        reports.add("sandbox-launch: profile=off unenforced=[operator gh fence: unenforced (no OS sandbox)]".to_string());
    }
}

#[cfg(unix)]
fn exec_target(command: &[OsString]) -> Result<(), SandboxLaunchError> {
    let error = Command::new(&command[0]).args(&command[1..]).exec();
    Err(SandboxLaunchError::runtime(format!(
        "failed to exec target {}: {error}",
        command[0].to_string_lossy()
    )))
}

#[cfg(target_os = "macos")]
fn print_support() -> Result<(), SandboxLaunchError> {
    let support = cortexkit_sandbox::probe_native();
    let backend = match support.backend {
        Ok(cortexkit_sandbox::NativeBackend::Seatbelt) => "seatbelt",
        Ok(other) => {
            return Err(SandboxLaunchError::unavailable(format!(
                "unexpected macOS sandbox backend {other:?}"
            )))
        }
        Err(reason) => return Err(SandboxLaunchError::unavailable(reason.to_string())),
    };
    print_json(serde_json::json!({
        "platform": "macos",
        "supported": true,
        "backend": backend,
        "signal_scope": signal_scope_label(
            support.signal_scope == cortexkit_sandbox::SignalScope::SameCommand
        ),
        "signal_scope_profile": "worker"
    }))
}

#[cfg(target_os = "linux")]
fn print_support() -> Result<(), SandboxLaunchError> {
    // First, because the Landlock probe confines this process.
    let bubblewrap = bubblewrap_probe::probe();
    let applied = match linux_host::probe_landlock() {
        Ok(applied) => Some(applied),
        Err(linux_host::LandlockProbeError::Unavailable(_)) => None,
        Err(error @ linux_host::LandlockProbeError::Failed(_)) => {
            return Err(SandboxLaunchError::unavailable(format!(
                "failed to probe Landlock: {error}"
            )))
        }
    };
    print_json(linux_support_status(&bubblewrap, applied))
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn signal_scope_label(enforced: bool) -> &'static str {
    if enforced {
        "same_command"
    } else {
        "not_enforced"
    }
}

#[cfg(target_os = "linux")]
fn linux_support_status(
    bubblewrap: &bubblewrap_probe::Bubblewrap,
    applied: Option<cortexkit_sandbox::landlock::AppliedLandlock>,
) -> serde_json::Value {
    use cortexkit_sandbox::landlock as landlock_backend;
    // Without Landlock no command runs in any worker backend: the shared
    // launcher applies Landlock inside bubblewrap too.
    let backend = applied.as_ref().and(bubblewrap.backend());
    let signal_scope_enforced = applied
        .as_ref()
        .is_some_and(|applied| applied.signal_scope_enforced);
    let mut unenforced = Vec::new();
    if backend != Some("bwrap") {
        unenforced.push("sccache_server_unblockable_on_landlock");
    }
    if !signal_scope_enforced {
        unenforced.push("signal_scope");
    }
    let landlock_abi = applied.as_ref().map_or_else(
        || "unsupported".to_owned(),
        |applied| landlock_backend::abi_label(applied.effective_abi),
    );
    let partially_enforced = applied
        .as_ref()
        .is_some_and(|applied| applied.partially_enforced);
    let mut status = serde_json::json!({
        "platform": "linux",
        "supported": backend.is_some(),
        "backend": backend,
        "bubblewrap": bubblewrap.label(),
        "landlock_abi": landlock_abi,
        "target_abi": landlock_backend::abi_label(landlock_backend::TARGET_ABI),
        "required_refer_abi": landlock_backend::abi_label(landlock_backend::REQUIRED_REFER_ABI),
        "required_write_abi": landlock_backend::abi_label(landlock_backend::REQUIRED_WRITE_ABI),
        "partially_enforced": partially_enforced,
        "signal_scope": signal_scope_label(signal_scope_enforced),
        "signal_scope_profile": "worker",
        "unenforced": unenforced
    });
    if let bubblewrap_probe::Bubblewrap::Failed(detail) = bubblewrap {
        status["bubblewrap_error"] = detail.as_str().into();
    }
    status
}

#[cfg(any(target_os = "macos", target_os = "linux", windows))]
fn print_json(value: serde_json::Value) -> Result<(), SandboxLaunchError> {
    println!(
        "{}",
        serde_json::to_string(&value).map_err(|error| {
            SandboxLaunchError::runtime(format!("failed to serialize support information: {error}"))
        })?
    );
    Ok(())
}

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod tests {
    use super::*;

    pub(super) fn home_startup_controls(home: &Path) -> [PathBuf; 8] {
        [
            ".zshenv",
            ".zlogin",
            ".bash_profile",
            ".bash_login",
            ".ssh/rc",
            ".config/fish",
            ".config/systemd/user",
            ".config/autostart",
        ]
        .map(|path| home.join(path))
    }

    fn os_args(values: &[&str]) -> Vec<OsString> {
        values.iter().map(OsString::from).collect()
    }

    #[test]
    fn launcher_options_pass_cli_preflight() {
        use super::super::help::Invocation;

        for &(option, name, syntax) in LAUNCH_OPTIONS {
            // --support is registered as a command selector, not a launch option.
            if matches!(option, LaunchOption::Support) {
                continue;
            }
            let check = |args: &[&str]| {
                LaunchArgs::parse(os_args(args)).expect("the launcher must accept the sample");
                let mut argv = os_args(&["sandbox-launch"]);
                argv.extend(os_args(args));
                let expected = matches!(option, LaunchOption::Help).then_some(0);
                assert_eq!(Invocation::parse(&argv).early_exit(), expected, "{argv:?}");
            };

            match syntax {
                ValueSyntax::Flag => check(&[name]),
                ValueSyntax::Separate(_) => check(&[name, "9"]),
                ValueSyntax::SeparateOrInline(_) => {
                    check(&[name, "9"]);
                    check(&[&format!("{name}=9")]);
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn older_landlock_signal_scope_is_reported_not_enforced() {
        for effective_abi in [landlock::ABI::V1, landlock::ABI::V2, landlock::ABI::V5] {
            let status = linux_support_status(
                &bubblewrap_probe::Bubblewrap::Missing,
                Some(cortexkit_sandbox::landlock::AppliedLandlock {
                    effective_abi,
                    partially_enforced: false,
                    yama_same_uid_exposed: false,
                    signal_scope_enforced: false,
                    unenforced_reads: Vec::new(),
                }),
            );
            assert_eq!(status["backend"], "landlock");
            assert_eq!(status["bubblewrap"], "missing");
            assert_eq!(status["signal_scope"], "not_enforced");
            assert_eq!(status["signal_scope_profile"], "worker");
            assert!(status["unenforced"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("signal_scope")));
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn landlock_without_support_reports_no_backend() {
        for bubblewrap in [
            bubblewrap_probe::Bubblewrap::Usable,
            bubblewrap_probe::Bubblewrap::Missing,
        ] {
            let status = linux_support_status(&bubblewrap, None);
            assert_eq!(status["supported"], false);
            assert_eq!(status["backend"], serde_json::Value::Null);
            assert_eq!(status["landlock_abi"], "unsupported");
            assert_eq!(status["bubblewrap"], bubblewrap.label());
            assert_eq!(status["signal_scope"], "not_enforced");
        }
    }

    #[test]
    fn parses_profile_fd_and_command() {
        let args = LaunchArgs::parse(os_args(&[
            "--profile-fd",
            "9",
            "--",
            "/bin/bash",
            "-c",
            "true",
        ]))
        .expect("valid launcher arguments");
        assert_eq!(args.profile_fd, Some(9));
        assert_eq!(args.profile_file, None);
        assert_eq!(args.profile_json, None);
        assert_eq!(args.failure_marker, None);
        assert_eq!(args.command, os_args(&["/bin/bash", "-c", "true"]));
    }

    #[test]
    fn parses_profile_file_and_command() {
        let args = LaunchArgs::parse(os_args(&[
            "--profile-file",
            "/tmp/task.sandbox-profile.json",
            "--failure-marker",
            "/tmp/task.sandbox-unavailable",
            "--",
            "/bin/sh",
            "-c",
            "true",
        ]))
        .expect("valid launcher arguments");
        assert_eq!(
            args.profile_file,
            Some(PathBuf::from("/tmp/task.sandbox-profile.json"))
        );
        assert_eq!(args.profile_fd, None);
        assert_eq!(args.profile_json, None);
        assert_eq!(
            args.failure_marker,
            Some(PathBuf::from("/tmp/task.sandbox-unavailable"))
        );
        assert_eq!(args.command, os_args(&["/bin/sh", "-c", "true"]));
    }

    #[test]
    fn failure_fd_receives_the_marker_and_stays_open() {
        use std::os::fd::AsRawFd;
        let args = LaunchArgs::parse(os_args(&[
            "--profile-json",
            "{}",
            "--failure-fd",
            "4",
            "--",
            "/bin/true",
        ]))
        .expect("valid launcher arguments");
        assert_eq!(args.failure_fd, Some(4));

        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("failure");
        let file = File::create(&path).unwrap();
        write_failure_fd(file.as_raw_fd()).unwrap();
        assert!(unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFD) } >= 0);
        drop(file);
        assert_eq!(std::fs::read(path).unwrap(), b"sandbox_unavailable");
    }

    #[test]
    fn parses_profile_json_as_a_verified_buffer() {
        let args = LaunchArgs::parse(os_args(&[
            "--profile-json",
            r#"{"write_allow":[]}"#,
            "--",
            "/bin/true",
        ]))
        .unwrap();
        assert_eq!(args.profile_json.as_deref(), Some(r#"{"write_allow":[]}"#));
        assert_eq!(args.command, os_args(&["/bin/true"]));
    }

    #[test]
    fn rejects_negative_profile_fd() {
        let error = LaunchArgs::parse(os_args(&["--profile-fd", "-1", "--", "true"]))
            .expect_err("negative descriptor must fail");
        assert_eq!(error.exit_code(), 2);
    }
}
