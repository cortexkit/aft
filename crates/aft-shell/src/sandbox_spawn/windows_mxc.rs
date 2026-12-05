use std::io::{self, Read};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use super::{AuthenticatedPrincipal, RequestedSandboxTier, SandboxHost, SandboxMode, SpawnPlan};

mod profile;
mod shells;
mod spawn;
pub(crate) use spawn::{cancel, spawn};

const PROTOCOL: u32 = 1;
const NO_WINDOW: u32 = 0x0800_0000;
pub const START_FAILED: &str = "AFT couldn't start the Windows sandbox, so the command didn't run.";
pub const STOP_UNCONFIRMED: &str =
    "AFT couldn't confirm that the Windows sandbox stopped the command.";
pub const INTERACTIVE_UNSUPPORTED: &str = "Interactive commands can't run in the Windows sandbox.";
pub const SECRETS_UNSUPPORTED: &str = "Vault secrets in commands aren't supported in the Windows sandbox yet. The command didn't run.";
pub const NETWORK: &str = "On Windows, sandboxed commands can reach the internet and localhost, but not other computers on the local network.";
pub const WRITES: &str = "On Windows, sandboxed commands can write only to the project, approved folders, temp and tool caches.";

pub fn launcher_path() -> io::Result<PathBuf> {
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
            Self::LegacyPowerShellOnly => Some("Sandboxed commands can't run in Windows PowerShell 5.1. Install PowerShell 7, or Git Bash from Git for Windows 2.98 or later."),
            Self::ShellMissing => Some("AFT found no shell that can run in the Windows sandbox. Install PowerShell 7 or Git Bash."),
        }
    }
}

pub fn support() -> Support {
    #[cfg(test)]
    if let Some(support) = TEST_SUPPORT.with(std::cell::Cell::get) {
        return support;
    }
    static SUPPORT: OnceLock<Support> = OnceLock::new();
    *SUPPORT.get_or_init(probe)
}

#[cfg(test)]
thread_local! {
    static TEST_SUPPORT: std::cell::Cell<Option<Support>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(super) fn with_test_support<R>(support: Support, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<Support>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_SUPPORT.set(self.0);
        }
    }
    let _restore = Restore(TEST_SUPPORT.replace(Some(support)));
    run()
}

pub(super) fn explicit(sandbox: &crate::config::SandboxConfig) -> bool {
    let defaults = crate::config::SandboxRoles::default();
    if super::worker_jail_active() {
        sandbox.profile_explicit.worker || sandbox.profile.worker != defaults.worker
    } else {
        sandbox.profile_explicit.head || sandbox.profile.head != defaults.head
    }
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

fn refuse_non_native(principal: &AuthenticatedPrincipal, tier: RequestedSandboxTier) -> SpawnPlan {
    if tier == RequestedSandboxTier::Host && super::principal_requires_strict(principal) {
        return refusal("sandbox host escalation is unavailable to untrusted principals");
    }
    if super::worker_jail_active() || !super::principal_is_first_party(principal) {
        return super::worker_jail_refusal("the command asked to leave the sandbox");
    }
    if tier == RequestedSandboxTier::Disabled {
        return super::worker_jail_refusal(
            "the command asked to disable the configured sandbox profile",
        );
    }
    refusal("Windows doesn't support requests to run outside the sandbox. Run the command without asking to leave it.")
}

pub(super) fn resolve(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    session_dir: &Path,
    mode: SandboxMode,
    tier: RequestedSandboxTier,
) -> SpawnPlan {
    if mode != SandboxMode::Off && tier != RequestedSandboxTier::Native {
        return refuse_non_native(principal, tier);
    }
    if let Err(plan) = admit(mode) {
        return plan;
    }
    match profile::build(ctx, principal, session_dir, mode).and_then(|profile| {
        Ok(SpawnPlan::Launcher {
            profile,
            launcher_path: std::env::current_exe().map_err(|error| error.to_string())?,
            task_launcher: None,
        })
    }) {
        Ok(plan) => plan,
        Err(error) => {
            crate::slog_warn!("could not build Windows sandbox profile: {error}");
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
        .spawn()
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
        (true, true) => match shells::shell() {
            Ok(_) => Support::Available,
            Err(reason) => *reason,
        },
    }
}
