//! Runs AFT's macOS and Linux shells through the shared `cortexkit-sandbox`
//! launcher. AFT keeps its own report lines, failure texts, exit codes and
//! failure marker: the shared launcher calls back into the hooks here, and
//! writes no reason code of its own (caller-owned reason delivery).

#[cfg(target_os = "linux")]
use super::report_sink;
use super::{report_sink::ReportSink, LaunchArgs, SandboxLaunchError};
use aft::sandbox_profile::SandboxProfile;
#[cfg(target_os = "macos")]
use aft::sandbox_profile::WorkerGhFence;
use aft::sandbox_spawn::native_profile::{self, NativeBackend};
use cortexkit_sandbox as native;
use native::{
    AppliedChecks, DenyChecks, FailureReason, HookError, InnerFailure, LaunchError, LaunchEvent,
    LaunchHooks, LaunchPhase, ReasonDelivery,
};
use std::ffi::OsString;
use std::os::fd::RawFd;
use std::path::PathBuf;
use std::process::ExitCode;

#[cfg(target_os = "linux")]
mod reports;
#[cfg(target_os = "linux")]
mod session_env;

/// The shared launcher re-executes this binary inside bubblewrap with this
/// subcommand, followed by its own `--bwrap-inner` arguments.
const REENTRY_PREFIX: &str = "sandbox-launch";

/// Inherited descriptors that reach the target when open: the payload's exit
/// marker in 3, and 4 unless it is this launcher's failure channel. Every
/// other inherited descriptor is closed before the target starts.
const PASSED_DESCRIPTORS: [RawFd; 2] = [3, 4];

pub(super) fn launch(
    args: &LaunchArgs,
    profile: &SandboxProfile,
    reports: ReportSink,
) -> Result<(), SandboxLaunchError> {
    let backend = NativeBackend::current();
    let translated = native_profile::native_profile(profile, backend)
        .map_err(SandboxLaunchError::unavailable)?;
    #[cfg_attr(target_os = "macos", allow(unused_mut))]
    let mut rules = native_profile::optional_rules(profile, backend)
        .map_err(SandboxLaunchError::unavailable)?;
    // Such a computer stays as usable, and as open, as it was before there was a list.
    #[cfg(target_os = "linux")]
    let refused_call = native_profile::service_calls::refused_call();
    #[cfg(target_os = "linux")]
    if refused_call.is_some() {
        rules.local_sockets = None;
        rules.announced_sockets = None;
    }
    let agent_channel = rules.announced_sockets.as_ref().map(|rule| rule.channel);
    let keep = PASSED_DESCRIPTORS
        .into_iter()
        .filter(|&fd| {
            Some(fd) != args.failure_fd && Some(fd) != agent_channel && descriptor_open(fd)
        })
        .collect::<Vec<_>>();
    // The failure channel stays writable in this process for AFT's marker,
    // and the report file for its report. The shared launcher closes both in
    // the target.
    let caller_fds = args
        .failure_fd
        .filter(|&fd| fd >= 3 && descriptor_open(fd))
        .into_iter()
        .chain(reports.descriptor())
        .collect::<Vec<_>>();
    let profile_fd = stage_profile(&translated, &rules).map_err(|error| {
        SandboxLaunchError::unavailable(format!("cannot stage the sandbox profile: {error}"))
    })?;
    let mut argv: Vec<OsString> = vec!["--profile-fd".into(), profile_fd.to_string().into()];
    for fd in keep {
        argv.push("--keep-fd".into());
        argv.push(fd.to_string().into());
    }
    argv.push("--".into());
    argv.extend(args.command.iter().cloned());
    #[cfg_attr(target_os = "macos", allow(unused_mut))]
    let mut reentry = vec![OsString::from(REENTRY_PREFIX)];
    let mut hooks = OuterHooks::new(profile, &translated, reports);
    #[cfg(target_os = "linux")]
    {
        hooks.refused_call = refused_call;
    }
    #[cfg(target_os = "linux")]
    if let Some(fd) = report_sink::inner_number(&hooks.reports) {
        hooks.inner_report_fd = Some(fd);
        reentry.extend(["--report-fd".into(), fd.to_string().into()]);
    }
    #[cfg(target_os = "linux")]
    session_env::set_for_planning(profile);
    // SAFETY: `aft sandbox-launch` runs before logging, threads or any other
    // startup, and owns every inherited descriptor. The staged profile and
    // the failure channel are raw descriptors that no Rust object owns.
    let result = unsafe {
        native::run_launcher_with(
            argv,
            &reentry,
            false,
            LaunchPhase::Outer,
            ReasonDelivery::Caller,
            &caller_fds,
            &mut hooks,
        )
    };
    match result {
        Ok(()) => Ok(()),
        Err(_) => Err(hooks.error.take().unwrap_or_else(refused)),
    }
}

/// The launcher re-entered inside bubblewrap. It receives only the shared
/// profile, so its hooks recover AFT's level and role from that profile.
#[cfg(target_os = "linux")]
pub(super) fn run_inner(args: &LaunchArgs, raw: Vec<OsString>) -> Result<(), SandboxLaunchError> {
    if args.remote_strict || args.profile_file.is_some() || args.profile_json.is_some() {
        return Err(SandboxLaunchError::unavailable(
            "--bwrap-inner accepts only a local descriptor-backed profile",
        ));
    }
    if args.failure_fd.is_some() || args.failure_marker.is_some() {
        return Err(SandboxLaunchError::usage(
            "--bwrap-inner reports its setup on --setup-fd; --failure-fd and --failure-marker belong to the outer launcher",
        ));
    }
    let Some(profile_fd) = args.profile_fd else {
        return Err(SandboxLaunchError::unavailable(
            "--bwrap-inner needs --profile-fd",
        ));
    };
    if args.setup_fd.is_none_or(|fd| fd == profile_fd) {
        return Err(SandboxLaunchError::unavailable(
            "--bwrap-inner needs its setup descriptor",
        ));
    }
    // The shared launcher doesn't know AFT's report option, which comes first.
    // As a caller's descriptor, the report is closed in the target.
    let raw = match args.report_fd {
        Some(_) => raw.into_iter().skip(2).collect(),
        None => raw,
    };
    let report_fd = args.report_fd.filter(|&fd| {
        fd >= 3
            && descriptor_open(fd)
            && Some(fd) != args.profile_fd
            && Some(fd) != args.setup_fd
            && !args.keep_fds.contains(&fd)
    });
    let caller_fds = report_fd.into_iter().collect::<Vec<_>>();
    let mut hooks = InnerHooks {
        reports: ReportSink::inherited(report_fd),
        error: None,
    };
    // SAFETY: as for the outer launch; bubblewrap started this process with
    // only the descriptors named in its trusted re-entry arguments.
    let result = unsafe {
        native::run_launcher_with(
            raw,
            &[OsString::from(REENTRY_PREFIX)],
            false,
            LaunchPhase::Inner,
            ReasonDelivery::Caller,
            &caller_fds,
            &mut hooks,
        )
    };
    match result {
        Ok(()) => Ok(()),
        Err(_) => Err(hooks.error.take().unwrap_or_else(refused)),
    }
}

fn refused() -> SandboxLaunchError {
    SandboxLaunchError::unavailable("sandbox setup failed")
}

fn descriptor_open(fd: RawFd) -> bool {
    // SAFETY: F_GETFD only inspects the descriptor table.
    unsafe { libc::fcntl(fd, libc::F_GETFD) >= 0 }
}

/// Hand the translated profile to the shared launcher through an anonymous
/// file, so it never appears in a process listing or on a stable path.
pub(super) fn stage_profile(
    profile: &native::SandboxProfile,
    rules: &native::SandboxOptionalRules,
) -> std::io::Result<RawFd> {
    use std::io::{Seek, Write};
    use std::os::fd::IntoRawFd;
    let mut file = anonymous_file()?;
    serde_json::to_writer(&mut file, &rules.with_profile(profile))?;
    file.flush()?;
    file.rewind()?;
    Ok(file.into_raw_fd())
}

#[cfg(target_os = "linux")]
fn anonymous_file() -> std::io::Result<std::fs::File> {
    use std::os::fd::FromRawFd;
    // SAFETY: the name is a C string and MFD_CLOEXEC is a valid flag.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_memfd_create,
            c"aft-sandbox-profile".as_ptr(),
            libc::MFD_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: memfd_create returned a new descriptor that nothing else owns.
    Ok(unsafe { std::fs::File::from_raw_fd(fd as RawFd) })
}

#[cfg(target_os = "macos")]
fn anonymous_file() -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let path = std::env::temp_dir().join(format!(
        ".aft-sandbox-profile-{}-{nanos}",
        std::process::id()
    ));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&path)?;
    // Keep only the open descriptor: no other process can find the file.
    std::fs::remove_file(&path)?;
    Ok(file)
}

fn launch_error(reason: FailureReason, detail: &str) -> SandboxLaunchError {
    if reason == FailureReason::TargetExecFailed {
        // The target could not start after confinement applied. This is the
        // target's failure, not the sandbox's, so it carries no marker.
        SandboxLaunchError::runtime(detail)
    } else {
        SandboxLaunchError::unavailable(detail)
    }
}

fn exit_code(error: &SandboxLaunchError) -> ExitCode {
    ExitCode::from(u8::try_from(error.exit_code()).unwrap_or(u8::MAX))
}

/// A worker jail must deny its gh-shim canary once applied; otherwise the
/// shim could not tell the worker from a head and the shell must not start.
fn verify_canaries<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> Result<(), HookError> {
    for path in paths {
        aft::worker_jail_canary::verify_denied_after_apply(path).map_err(HookError::new)?;
    }
    Ok(())
}

struct OuterHooks<'a> {
    profile: &'a SandboxProfile,
    #[cfg(target_os = "linux")]
    no_search_dirs: Vec<PathBuf>,
    #[cfg(target_os = "linux")]
    fell_back: bool,
    /// Why this launch has no list of local sockets, if this computer allows none.
    #[cfg(target_os = "linux")]
    refused_call: Option<&'static str>,
    error: Option<SandboxLaunchError>,
    reports: ReportSink,
    /// The descriptor number under which the launcher inside bubblewrap finds
    /// the report file.
    #[cfg(target_os = "linux")]
    inner_report_fd: Option<RawFd>,
}

impl<'a> OuterHooks<'a> {
    fn new(
        profile: &'a SandboxProfile,
        translated: &native::SandboxProfile,
        reports: ReportSink,
    ) -> Self {
        let _ = translated;
        Self {
            profile,
            #[cfg(target_os = "linux")]
            no_search_dirs: translated
                .linux_mounts
                .as_ref()
                .map(|mounts| mounts.no_search_dirs.clone())
                .unwrap_or_default(),
            #[cfg(target_os = "linux")]
            fell_back: false,
            #[cfg(target_os = "linux")]
            refused_call: None,
            error: None,
            reports,
            #[cfg(target_os = "linux")]
            inner_report_fd: None,
        }
    }

    fn record_failure(&mut self, reason: FailureReason, detail: &str) -> ExitCode {
        // Lines remain only if the launch was refused before the sandbox
        // applied. They belong next to the refusal.
        self.reports.print();
        let error = launch_error(reason, detail);
        let code = exit_code(&error);
        self.error = Some(error);
        code
    }

    fn record_inner_failure(
        &mut self,
        status: std::process::ExitStatus,
        reported: bool,
    ) -> ExitCode {
        let error = SandboxLaunchError::unavailable(if reported {
            format!("bubblewrap inner sandbox setup failed ({status})")
        } else {
            format!("bubblewrap exited before sandbox setup completed ({status})")
        });
        let code = exit_code(&error);
        self.error = Some(error);
        code
    }

    /// Whether the direct Landlock line names the unenforced operator gh
    /// fence. The broad-write fallback cannot install the worker canary.
    #[cfg(target_os = "linux")]
    fn gh_fence_unenforced(&self) -> bool {
        use aft::config::SandboxMode;
        use aft::sandbox_profile::WorkerGhFence;
        let fence = &self.profile.worker_gh_fence;
        *fence == Some(WorkerGhFence::Unenforced)
            || (self.fell_back
                && fence.is_some()
                && matches!(
                    self.profile.mode,
                    SandboxMode::Credentials | SandboxMode::Standard
                ))
    }
}

impl LaunchHooks for OuterHooks<'_> {
    fn report(&mut self, event: &LaunchEvent<'_>) {
        #[cfg(target_os = "linux")]
        match event {
            LaunchEvent::Fallback { cause, dropped, .. } => {
                self.fell_back = true;
                let line = reports::fallback_line(
                    self.profile.mode,
                    *cause,
                    dropped,
                    &self.no_search_dirs,
                );
                self.reports.add(line);
            }
            LaunchEvent::SignalScope { scope, .. } => {
                self.reports.add(reports::signal_line(*scope));
            }
            LaunchEvent::LandlockReport {
                profile,
                unenforced,
                ..
            } => {
                let line = reports::direct_landlock_line(
                    self.profile.mode,
                    self.gh_fence_unenforced(),
                    profile,
                    unenforced,
                );
                self.reports.add(line);
                // Only here: with bubblewrap there is never a list.
                if let Some(call) = self.refused_call {
                    self.reports.add(reports::no_local_sockets_line(call));
                }
            }
            LaunchEvent::LocalSockets { served } => {
                self.reports.add(reports::local_sockets_line(*served));
            }
            _ => {}
        }
        #[cfg(target_os = "macos")]
        let _ = event;
    }

    #[cfg(target_os = "linux")]
    fn before_bubblewrap(&mut self, _plan: &native::MountPlan<'_>) -> Result<(), HookError> {
        prepare_bubblewrap(self.profile).map_err(HookError::new)?;
        // From here on this process starts only bubblewrap, never the target.
        if let Some((from, to)) = self.reports.descriptor().zip(self.inner_report_fd) {
            report_sink::pass_to_inner(from, to);
        }
        Ok(())
    }

    fn deny_checks(&self) -> DenyChecks {
        // AFT's canary check tests existence and metadata, and on macOS asks
        // Seatbelt without reporting, so no real denied open is logged.
        DenyChecks::Caller
    }

    fn after_apply(&mut self, checks: &AppliedChecks<'_>) -> Result<(), HookError> {
        #[cfg(target_os = "macos")]
        {
            let _ = checks;
            if self.profile.mode == aft::config::SandboxMode::Credentials
                && self.profile.worker_gh_fence == Some(WorkerGhFence::Unenforced)
            {
                self.reports.add("sandbox-launch: profile=credentials unenforced=[operator gh fence: unenforced (credentials profile)]".to_string());
            }
            verify_canaries(native_profile::canary_paths(self.profile))?;
        }
        #[cfg(target_os = "linux")]
        {
            session_env::restore_for_target();
            verify_canaries(
                checks
                    .must_be_denied
                    .iter()
                    .chain(checks.denied_when_mounts_apply.into_iter().flatten()),
            )?;
        }
        self.reports.publish();
        Ok(())
    }

    fn on_failure(&mut self, error: &LaunchError) -> ExitCode {
        self.record_failure(error.reason, &error.detail)
    }

    fn on_inner_failure(&mut self, failure: &InnerFailure) -> ExitCode {
        self.record_inner_failure(failure.status, failure.reported)
    }
}

/// AFT's own preparation once bubblewrap is known to run, before the shared
/// launcher snapshots the mounts.
#[cfg(target_os = "linux")]
fn prepare_bubblewrap(profile: &SandboxProfile) -> Result<(), String> {
    use aft::config::SandboxMode;
    reports::check_gh_fence_carries(profile)?;
    if profile.mode == SandboxMode::Standard && profile.worker_jail {
        // Prepare the per-user marker now that bubblewrap will run; the
        // translated profile already declared it and its no-search mount.
        crate::worker_jail_canary::prepare_linux_standard()?;
    }
    reports::check_worker_read_broker_socket(profile)
}

/// AFT's checks in [`prepare_bubblewrap`] that change nothing on disk, for
/// tests that plan a bubblewrap launch without running it.
#[cfg(all(test, target_os = "linux"))]
pub(super) fn check_bubblewrap_profile(profile: &SandboxProfile) -> Result<(), String> {
    reports::check_gh_fence_carries(profile)?;
    reports::check_worker_read_broker_socket(profile)
}

/// Hooks of the launcher re-entered inside bubblewrap. A launch that is refused
/// here prints only the refusal.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct InnerHooks {
    reports: ReportSink,
    error: Option<SandboxLaunchError>,
}

#[cfg(target_os = "linux")]
impl LaunchHooks for InnerHooks {
    fn report(&mut self, event: &LaunchEvent<'_>) {
        match event {
            LaunchEvent::SignalScope { scope, .. } => {
                self.reports.add(reports::signal_line(*scope));
            }
            LaunchEvent::LandlockReport {
                profile,
                unenforced,
                ..
            } => {
                if let Some(line) = reports::inner_landlock_line(profile, unenforced) {
                    self.reports.add(line);
                }
            }
            LaunchEvent::MountReport {
                profile,
                unenforced,
                ..
            } => self.reports.add(reports::mount_line(profile, unenforced)),
            _ => {}
        }
    }

    fn deny_checks(&self) -> DenyChecks {
        DenyChecks::Caller
    }

    fn after_apply(&mut self, checks: &AppliedChecks<'_>) -> Result<(), HookError> {
        session_env::restore_for_target();
        verify_canaries(
            checks
                .must_be_denied
                .iter()
                .chain(checks.denied_when_mounts_apply.into_iter().flatten()),
        )?;
        self.reports.publish();
        Ok(())
    }

    fn on_failure(&mut self, error: &LaunchError) -> ExitCode {
        let error = launch_error(error.reason, &error.detail);
        let code = exit_code(&error);
        self.error = Some(error);
        code
    }
}

#[cfg(all(test, target_os = "linux"))]
#[path = "tests/native_hooks_tests.rs"]
mod hooks_tests;
