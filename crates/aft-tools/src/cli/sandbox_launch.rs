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
mod bubblewrap;
#[cfg(target_os = "linux")]
mod landlock_backend;
#[cfg(any(windows, test))]
mod mxc_policy;
#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
#[path = "sandbox_launch/tests/policy_goldens.rs"]
mod policy_goldens;
#[cfg(any(target_os = "macos", test))]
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
    return bubblewrap::available().then_some(ManagedPathBackend::Bubblewrap);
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
            let setup =
                if args.remote_strict || args.profile_file.is_some() || args.profile_json.is_some()
                {
                    Err(SandboxLaunchError::unavailable(
                        "--bwrap-inner accepts only a local descriptor-backed profile",
                    ))
                } else {
                    bubblewrap::apply_inner(&args)
                };
            report_failure(&args, setup)?;
            return exec_target(&args.command);
        }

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
            #[cfg(target_os = "linux")]
            if !args.remote_strict && profile.linux_mounts.is_some() {
                return bubblewrap::launch(&args, profile);
            }
            // Seal while still privileged: confinement must not be able to
            // block descriptor flag changes. CLOEXEC keeps this launcher’s
            // error write available but closes the channel in the target.
            if let Some(fd) = args.failure_fd {
                seal_failure_fd(fd).map_err(SandboxLaunchError::unavailable)?;
            }
            if let Some(original) = original {
                if profile != original {
                    return Err(SandboxLaunchError::unavailable(
                        "remote shell sandbox paths changed before launch",
                    ));
                }
                return apply_remote_sandbox(&profile);
            }
            apply_sandbox(&profile)
        });
        report_failure(&args, applied)?;
        exec_target(&args.command)
    }
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Debug, Default)]
struct LaunchArgs {
    #[cfg(target_os = "linux")]
    bwrap_inner: bool,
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
    command: Vec<OsString>,
    help: bool,
    support: bool,
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
#[derive(Clone, Copy)]
enum LaunchOption {
    #[cfg(target_os = "linux")]
    BwrapInner,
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
            }
        }
        Ok(parsed)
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
fn report_failure(
    args: &LaunchArgs,
    setup: Result<(), SandboxLaunchError>,
) -> Result<(), SandboxLaunchError> {
    if setup
        .as_ref()
        .is_err_and(|error| error.exit_code == SANDBOX_UNAVAILABLE_EXIT_CODE)
    {
        if let Some(path) = args.failure_marker.as_deref() {
            let _ = write_failure_marker(path);
        }
        if let Some(fd) = args.failure_fd {
            #[cfg(target_os = "linux")]
            if args.bwrap_inner {
                let _ = bubblewrap::mark_inner_failure(fd);
                return setup;
            }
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
fn seal_failure_fd(fd: RawFd) -> Result<(), String> {
    // Keep the channel available for launcher failures, but never delegate it
    // to the successfully jailed executable, even in reserved marker slots.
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
fn apply_sandbox(profile: &SandboxProfile) -> Result<(), SandboxLaunchError> {
    if profile.mode == aft::config::SandboxMode::Off {
        emit_off_worker_gh_warning(profile);
        return Ok(());
    }
    aft::launch_fds::close_inherited().map_err(SandboxLaunchError::unavailable)?;
    seatbelt::apply(profile).map_err(|error| {
        SandboxLaunchError::unavailable(format!("failed to apply Seatbelt profile: {error}"))
    })?;
    if profile.mode == aft::config::SandboxMode::Credentials
        && profile.worker_gh_fence == Some(aft::sandbox_profile::WorkerGhFence::Unenforced)
    {
        eprintln!("sandbox-launch: profile=credentials unenforced=[operator gh fence: unenforced (credentials profile)]");
    }
    verify_worker_gh_fence(profile)
}

/// A worker jail must deny its gh-shim canary once applied; otherwise the
/// shim could not tell the worker from a head and the shell must not start.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn verify_worker_gh_fence(profile: &SandboxProfile) -> Result<(), SandboxLaunchError> {
    if let Some(aft::sandbox_profile::WorkerGhFence::Canary { paths }) = &profile.worker_gh_fence {
        for path in paths {
            aft::worker_jail_canary::verify_denied_after_apply(path)
                .map_err(SandboxLaunchError::unavailable)?;
        }
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn apply_sandbox(profile: &SandboxProfile) -> Result<(), SandboxLaunchError> {
    apply_linux_sandbox(profile, &[], &[])
}

#[cfg(target_os = "linux")]
fn apply_linux_sandbox(
    profile: &SandboxProfile,
    listing_dirs: &[PathBuf],
    exact_write_denies: &[PathBuf],
) -> Result<(), SandboxLaunchError> {
    if profile.mode == aft::config::SandboxMode::Off {
        emit_off_worker_gh_warning(profile);
        return Ok(());
    }
    let applied =
        landlock_backend::apply(profile, listing_dirs, exact_write_denies).map_err(|error| {
            SandboxLaunchError::unavailable(format!("failed to apply Landlock ruleset: {error}"))
        })?;
    emit_linux_warning(profile, applied);
    verify_worker_gh_fence(profile)
}

#[cfg(target_os = "macos")]
fn apply_remote_sandbox(_: &SandboxProfile) -> Result<(), SandboxLaunchError> {
    Err(SandboxLaunchError::unavailable(
        "remote shell confinement is not enforceable on macOS",
    ))
}

#[cfg(target_os = "linux")]
use aft::sandbox_spawn::checkout_controls::REMOTE_PROTECTED_GRANT;

#[cfg(target_os = "linux")]
fn apply_remote_sandbox(profile: &SandboxProfile) -> Result<(), SandboxLaunchError> {
    if profile.mode != aft::config::SandboxMode::Strict {
        return Err(SandboxLaunchError::unavailable(
            "remote shells require a strict Landlock profile",
        ));
    }
    let granted = profile
        .read_allow
        .iter()
        .map(PathBuf::as_path)
        .chain(profile.write_allow_roots());
    for path in granted {
        if profile
            .keychain_deny
            .iter()
            .any(|deny| paths_overlap(path, deny))
            || profile.deny_prefixes.iter().any(|prefix| {
                path.as_os_str()
                    .as_encoded_bytes()
                    .starts_with(prefix.as_os_str().as_encoded_bytes())
                    || prefix.starts_with(path)
            })
        {
            return Err(SandboxLaunchError::unavailable(REMOTE_PROTECTED_GRANT));
        }
    }
    landlock_backend::apply_remote(profile).map_err(SandboxLaunchError::unavailable)?;
    // The failure channel closes on exec. Do not delegate the other reserved
    // launcher descriptor or any host service to the untrusted shell.
    unsafe { libc::close(4) };
    aft::sandbox_spawn::remote_shell_guard::apply().map_err(SandboxLaunchError::unavailable)
}

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn emit_off_worker_gh_warning(profile: &SandboxProfile) {
    if profile.worker_gh_fence == Some(aft::sandbox_profile::WorkerGhFence::Unenforced) {
        eprintln!("sandbox-launch: profile=off unenforced=[operator gh fence: unenforced (no OS sandbox)]");
    }
}

#[cfg(target_os = "linux")]
const SESSION_DBUS_KEYRING: &str = "session_dbus_keyring";
#[cfg(target_os = "linux")]
const SESSION_DBUS_KEYRING_REASON: &str =
    " session_dbus_keyring_reason=Landlock_does_not_mediate_AF_UNIX_connect";

#[cfg(target_os = "linux")]
fn emit_linux_warning(profile: &SandboxProfile, applied: landlock_backend::AppliedLandlock) {
    let signal_scope = signal_scope_label(applied.signal_scope_enforced);
    if profile.worker_jail {
        eprintln!("sandbox-launch: signal_scope={signal_scope}");
        // Landlock scopes kill(pid, 0) too and has no per-signal exception, so
        // a worker's existence probe of a process outside its own command
        // fails with EPERM on Linux. docs/config.md states this limit; real
        // signals stay confined.
    }
    // Landlock's filesystem rights do not mediate AF_UNIX connect. Removing the
    // address from the environment does not hide predictable session-bus paths.
    let session_bus_reason = if profile.worker_jail {
        SESSION_DBUS_KEYRING_REASON
    } else {
        ""
    };
    if matches!(
        profile.mode,
        aft::config::SandboxMode::Standard | aft::config::SandboxMode::Credentials
    ) {
        let mut denies = Vec::new();
        if profile.worker_jail {
            denies.push(SESSION_DBUS_KEYRING.to_string());
        }
        for path in applied
            .unenforced_reads
            .iter()
            .chain(&profile.data_policy.deny)
        {
            denies.push(format!("read:{}", path.display()));
        }
        for path in profile
            .write_deny
            .iter()
            .chain(&profile.write_deny_nested)
            .chain(&profile.data_policy.deny)
        {
            denies.push(format!("write:{}", path.display()));
        }
        for path in &profile.deny_prefixes {
            denies.push(format!("read:{}*", path.display()));
            denies.push(format!("write:{}*", path.display()));
        }
        // The direct Landlock policy does not install the gh-shim canary, so
        // the shim cannot recognize this worker shell.
        if profile.worker_gh_fence == Some(aft::sandbox_profile::WorkerGhFence::Unenforced) {
            denies.push(format!(
                "operator gh fence: unenforced ({} profile)",
                profile.mode
            ));
        }
        eprintln!(
            "sandbox-launch: profile={} backend=landlock unenforced=[{}]{session_bus_reason}",
            profile.mode,
            denies.join(",")
        );
        return;
    }
    let write_roots = profile.write_allow_roots();
    let mut unenforced = Vec::new();
    if profile.worker_jail {
        unenforced.push(SESSION_DBUS_KEYRING);
    }
    if !profile.deny_prefixes.is_empty() {
        unenforced.push("credential_filename_prefix_future_entries_unenforced_on_landlock");
    }
    if profile
        .write_deny_nested
        .iter()
        .any(|deny| write_roots.iter().any(|root| paths_overlap(deny, root)))
    {
        unenforced.push("nested_write_deny");
    }
    let nested_paths = profile
        .write_deny_nested
        .iter()
        .filter(|deny| write_roots.iter().any(|root| paths_overlap(deny, root)))
        .map(|path| format!("write:{}", path.display()))
        .collect::<Vec<_>>();
    if profile.read_deny.iter().any(|deny| {
        profile
            .read_allow
            .iter()
            .any(|grant| paths_overlap(deny, grant))
    }) {
        unenforced.push("read_deny");
    }
    if !profile.socket_deny.is_empty() {
        unenforced.push("socket_deny");
    }
    if !profile.loopback_tcp_connect_deny.is_empty() {
        // Handling TCP connect in Landlock would deny every unlisted port;
        // leave networking alone rather than break builds and local test servers.
        unenforced.push("sccache_server_unblockable_on_landlock");
    }
    if profile.write_deny_nested.iter().any(|deny| {
        matches!(
            deny.file_name().and_then(|name| name.to_str()),
            Some("config" | "config.worktree")
        ) && write_roots.iter().any(|root| paths_overlap(deny, root))
    }) {
        // Git metadata must be writable for index updates, but Landlock's
        // additive grants cannot subtract repository configuration.
        unenforced.push("worktree_git_config_mutable_on_landlock");
    }
    if profile.write_deny_nested.iter().any(|deny| {
        matches!(
            deny.file_name().and_then(|name| name.to_str()),
            Some("commondir" | "gitdir")
        ) && write_roots.iter().any(|root| paths_overlap(deny, root))
    }) {
        unenforced.push("worktree_git_binding_mutable_on_landlock");
    }

    eprint!(
        "sandbox-launch: unenforced=[{}] nested_write_deny_paths=[{}]",
        unenforced.join(","),
        nested_paths.join(",")
    );
    if applied.partially_enforced {
        eprint!(
            " landlock_abi={} landlock_required={}",
            landlock_backend::abi_label(applied.effective_abi),
            landlock_backend::abi_label(landlock_backend::REQUIRED_WRITE_ABI)
        );
    }
    if applied.yama_same_uid_exposed {
        eprint!(" proc_same_uid_exposure=[environ,maps,mem] yama_ptrace_scope=zero_or_unknown");
    }
    eprintln!("{session_bus_reason}");
}

#[cfg(target_os = "linux")]
fn paths_overlap(left: &Path, right: &Path) -> bool {
    left == right || left.starts_with(right) || right.starts_with(left)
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
    print_json(serde_json::json!({
        "platform": "macos",
        "supported": true,
        "backend": "seatbelt",
        "signal_scope": "same_command",
        "signal_scope_profile": "worker"
    }))
}

#[cfg(target_os = "linux")]
fn print_support() -> Result<(), SandboxLaunchError> {
    let applied = landlock_backend::probe().map_err(|error| {
        SandboxLaunchError::unavailable(format!("failed to probe Landlock: {error}"))
    })?;
    print_json(landlock_support_status(applied))
}

#[cfg(target_os = "linux")]
fn signal_scope_label(enforced: bool) -> &'static str {
    if enforced {
        "same_command"
    } else {
        "not_enforced"
    }
}

#[cfg(target_os = "linux")]
fn landlock_support_status(applied: landlock_backend::AppliedLandlock) -> serde_json::Value {
    let mut unenforced = vec!["sccache_server_unblockable_on_landlock"];
    if !applied.signal_scope_enforced {
        unenforced.push("signal_scope");
    }
    serde_json::json!({
        "platform": "linux",
        "supported": true,
        "backend": "landlock",
        "landlock_abi": landlock_backend::abi_label(applied.effective_abi),
        "target_abi": landlock_backend::abi_label(landlock_backend::TARGET_ABI),
        "required_refer_abi": landlock_backend::abi_label(landlock_backend::REQUIRED_REFER_ABI),
        "required_write_abi": landlock_backend::abi_label(landlock_backend::REQUIRED_WRITE_ABI),
        "partially_enforced": applied.partially_enforced,
        "signal_scope": signal_scope_label(applied.signal_scope_enforced),
        "signal_scope_profile": "worker",
        "unenforced": unenforced
    })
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
        for effective_abi in [landlock::ABI::V3, landlock::ABI::V4, landlock::ABI::V5] {
            let status = landlock_support_status(landlock_backend::AppliedLandlock {
                effective_abi,
                partially_enforced: false,
                yama_same_uid_exposed: false,
                signal_scope_enforced: false,
                unenforced_reads: Vec::new(),
            });
            assert_eq!(status["signal_scope"], "not_enforced");
            assert_eq!(status["signal_scope_profile"], "worker");
            assert!(status["unenforced"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!("signal_scope")));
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
