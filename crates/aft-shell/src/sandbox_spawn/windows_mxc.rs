use crate::process_spawn::CommandExt as _;
use std::io::{self, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::{AuthenticatedPrincipal, RequestedSandboxTier, SandboxHost, SandboxMode, SpawnPlan};

mod profile;
pub(crate) mod provider;
use crate::windows_shell::mxc as shells;

pub(super) fn host_shell_candidate() -> Option<crate::windows_shell::WindowsShell> {
    shells::probe_shell().ok()
}
mod spawn;
#[doc(hidden)]
pub use spawn::quote as quote_command_arg;
pub(crate) use spawn::{cancel, spawn};

const TASK_TEMP: &str = "mxc-temp";

pub(crate) fn task_temp_path(paths: &crate::bash_background::persistence::TaskPaths) -> PathBuf {
    paths.io_dir.join(TASK_TEMP)
}

const PROTOCOL: u32 = 1;
const NO_WINDOW: u32 = 0x0800_0000;
pub const SHELL_MISSING: &str = "The command didn't run, because AFT needs PowerShell 7 for commands on Windows. Ask the user to install it with `winget install --id Microsoft.PowerShell --source winget`, then run the command again. AFT doesn't need a restart.";
pub const START_FAILED: &str = "AFT couldn't start the Windows sandbox, so the command didn't run.";
pub const STOP_UNCONFIRMED: &str =
    "AFT couldn't confirm that the Windows sandbox stopped the command.";
pub const INTERACTIVE_UNSUPPORTED: &str = "Interactive commands can't run in the Windows sandbox.";
pub const SECRETS_UNSUPPORTED: &str = "Vault secrets in commands aren't supported in the Windows sandbox yet. The command didn't run.";
pub const NETWORK: &str = "On Windows, sandboxed commands can reach the internet and localhost, but not other computers on the local network.";
pub const WRITES: &str = "On Windows, sandboxed commands can write only to the project, approved folders, temp and tool caches.";

/// The sandbox launcher. A release build carries it in itself; any other build
/// looks for it beside AFT's own program.
pub fn launcher_path() -> io::Result<PathBuf> {
    #[cfg(feature = "built-in-windows-launcher")]
    return crate::built_in_launcher::unpack(
        &crate::storage_path::storage_dir(None),
        include_bytes!(env!("AFT_WINDOWS_LAUNCHER")),
    );
    #[cfg(not(feature = "built-in-windows-launcher"))]
    Ok(std::env::current_exe()?.with_file_name("aft-mxc-launch.exe"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Support {
    Available,
    LauncherMissing,
    InvalidLauncher,
    ProcessContainerUnavailable,
    LegacyPowerShellOnly,
    ShellMissing,
}

impl Support {
    pub fn available(self) -> bool {
        self == Self::Available
    }

    pub fn reason(self) -> Option<&'static str> {
        match self {
            Self::Available => None,
            Self::LauncherMissing => Some("mxc_launcher_missing"),
            Self::InvalidLauncher => Some("mxc_launcher_handshake_failed"),
            Self::ProcessContainerUnavailable => Some("mxc_process_container_unavailable"),
            Self::LegacyPowerShellOnly => Some("windows_powershell_51_only"),
            Self::ShellMissing => Some("windows_sandbox_shell_missing"),
        }
    }

    pub fn message(self) -> Option<&'static str> {
        match self {
            Self::Available => None,
            Self::LauncherMissing => Some("The Windows sandbox launcher (aft-mxc-launch.exe) is missing next to aft.exe. Sandboxing is off. Install AFT from a release package to use it."),
            Self::InvalidLauncher => Some("AFT couldn't verify the Windows sandbox launcher. Install a matching AFT release."),
            Self::ProcessContainerUnavailable => Some("The Windows sandbox needs Windows 11 build 26100.9278 or 26200.9278 or later. Sandboxing is off. A sandbox level set in the config refuses commands until Windows is updated."),
            Self::LegacyPowerShellOnly | Self::ShellMissing => Some(SHELL_MISSING),
        }
    }
}

pub fn support() -> Support {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(support) = TEST_SUPPORT.with(std::cell::Cell::get) {
        return support;
    }
    /// The answer, when it was found, and how often the search path had
    /// changed until then.
    static SUPPORT: Mutex<Option<(Support, Instant, u64)>> = Mutex::new(None);
    // Starts comparing the search path, so an installed shell is noticed.
    let _ = crate::effective_path::changed_path();
    let path = crate::effective_path::generation();
    let mut known = SUPPORT.lock().unwrap_or_else(|poison| poison.into_inner());
    if let Some((support, found, seen)) = *known {
        if support.available() || (seen == path && found.elapsed() < RECHECK) {
            return support;
        }
    }
    let support = probe();
    *known = Some((support, Instant::now(), path));
    support
}

/// How long a sandbox that can't be used counts as such, so that commands work
/// without a restart of AFT once the person has installed what is missing.
const RECHECK: Duration = Duration::from_secs(30);

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_SUPPORT: std::cell::Cell<Option<Support>> = const { std::cell::Cell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn with_test_support<R>(support: Support, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<Support>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_SUPPORT.set(self.0);
        }
    }
    let _restore = Restore(TEST_SUPPORT.replace(Some(support)));
    run()
}

pub(super) fn admit(mode: SandboxMode) -> Result<(), SpawnPlan> {
    if mode == SandboxMode::Off {
        Err(SpawnPlan::Unsandboxed)
    } else if let Some(message) = support().message() {
        Err(refusal(message))
    } else {
        Ok(())
    }
}

pub(super) fn resolve(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    session_dir: &Path,
    mode: SandboxMode,
    tier: RequestedSandboxTier,
) -> SpawnPlan {
    if mode != SandboxMode::Off && tier == RequestedSandboxTier::Disabled {
        let reason = if super::worker_jail_active() || !super::principal_is_first_party(principal) {
            "the command asked to leave the sandbox"
        } else {
            "the command asked to disable the configured sandbox profile"
        };
        return super::worker_jail_refusal(reason);
    }
    if let Err(plan) = admit(mode) {
        return plan;
    }
    match profile::build(ctx, principal, session_dir, mode).and_then(|(profile, project_root)| {
        Ok(SpawnPlan::Launcher {
            profile,
            launcher_path: std::env::current_exe().map_err(|error| error.to_string())?,
            task_launcher: None,
            project_root,
        })
    }) {
        Ok(plan) => plan,
        Err(error) => {
            tracing::warn!(error = %error, "could not build the Windows sandbox profile");
            refusal(START_FAILED)
        }
    }
}

fn refusal(message: &str) -> SpawnPlan {
    SpawnPlan::Refused {
        code: "sandbox_unavailable",
        message: message.to_owned(),
        mismatch_class: None,
    }
}

fn probe() -> Support {
    let Ok(path) = launcher_path() else {
        return Support::InvalidLauncher;
    };
    let mut child = match Command::new(path)
        .arg("--support")
        .creation_flags(NO_WINDOW)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn_locked()
    {
        Ok(child) => child,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Support::LauncherMissing,
        Err(_) => return Support::InvalidLauncher,
    };
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return Support::InvalidLauncher,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Support::InvalidLauncher;
            }
        }
    }
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Handshake {
        protocol: u32,
        process_container_deny_paths: bool,
    }
    let Some(reply) = child
        .stdout
        .take()
        .and_then(|stdout| serde_json::from_reader::<_, Handshake>(stdout.take(1024)).ok())
    else {
        return Support::InvalidLauncher;
    };
    match (
        reply.protocol == PROTOCOL,
        reply.process_container_deny_paths,
    ) {
        (false, _) => Support::InvalidLauncher,
        (true, false) => Support::ProcessContainerUnavailable,
        (true, true) => match shells::probe_shell() {
            Ok(_) => Support::Available,
            Err(shells::Unavailable::LegacyPowerShellOnly) => Support::LegacyPowerShellOnly,
            Err(shells::Unavailable::ShellMissing) => Support::ShellMissing,
        },
    }
}
