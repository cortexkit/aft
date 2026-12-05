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
pub const PLACEHOLDER: &str = "Windows sandbox wording pending.";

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
}

pub fn support() -> Support {
    static SUPPORT: OnceLock<Support> = OnceLock::new();
    *SUPPORT.get_or_init(probe)
}

pub(super) fn explicit(sandbox: &crate::config::SandboxConfig) -> bool {
    let defaults = crate::config::SandboxRoles::default();
    if super::worker_jail_active() {
        sandbox.profile_explicit.worker || sandbox.profile.worker != defaults.worker
    } else {
        sandbox.profile_explicit.head || sandbox.profile.head != defaults.head
    }
}

pub(super) fn admit(mode: SandboxMode, tier: RequestedSandboxTier) -> Result<(), SpawnPlan> {
    if mode == SandboxMode::Off {
        return Err(SpawnPlan::Unsandboxed);
    }
    if tier == RequestedSandboxTier::Native && support().available() {
        Ok(())
    } else {
        Err(refusal())
    }
}

pub(super) fn resolve(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    session_dir: &Path,
    mode: SandboxMode,
    tier: RequestedSandboxTier,
) -> SpawnPlan {
    if let Err(plan) = admit(mode, tier) {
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
            refusal()
        }
    }
}

fn refusal() -> SpawnPlan {
    SpawnPlan::Refused {
        code: "sandbox_unavailable",
        message: PLACEHOLDER.to_owned(),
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
