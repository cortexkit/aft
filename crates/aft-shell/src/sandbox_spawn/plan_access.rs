use super::*;

impl SpawnPlan {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub(crate) fn confines_signals(&self) -> bool {
        self.changed_files_read_profile()
            .is_some_and(super::native_profile::scopes_signals)
            // Both native Linux backends apply the Landlock signal scope,
            // but only kernels with ABI 6 or later implement it.
            && {
                #[cfg(target_os = "linux")]
                { super::level_policy::linux_landlock_abi() >= 6 }
                #[cfg(target_os = "macos")]
                { true }
            }
    }

    /// The level at which the launcher confines this command. At every level
    /// but `off` it closes the person's saved logins and keeps the command
    /// from having the system start a program.
    pub(crate) fn enforced_level(&self) -> Option<SandboxMode> {
        match self.policy() {
            Self::Launcher { profile, .. } if profile.mode != SandboxMode::Off => {
                Some(profile.mode)
            }
            _ => None,
        }
    }

    #[cfg(unix)]
    pub(crate) fn confines_saved_keys(&self) -> bool {
        self.enforced_level() == Some(SandboxMode::Strict)
            && self.prepared_task().is_some_and(|task| {
                task.secret_runtime().is_some_and(|runtime| {
                    !runtime
                        .lock()
                        .unwrap_or_else(|error| error.into_inner())
                        .is_local()
                })
            })
    }

    #[cfg(unix)]
    pub(crate) fn saved_key_raised_sandbox(&self) -> bool {
        self.confines_saved_keys() && self.prepared_task().is_some_and(|task| task.2)
    }

    #[doc(hidden)]
    pub fn changed_files_read_profile(&self) -> Option<&SandboxProfile> {
        match self.policy() {
            Self::Launcher { profile, .. } => Some(profile),
            _ => None,
        }
    }

    pub fn refusal_code(&self) -> Option<&'static str> {
        match self.policy() {
            Self::Refused { code, .. } => Some(code),
            _ => None,
        }
    }

    pub fn refusal_message(&self) -> Option<&str> {
        match self.policy() {
            Self::Refused { message, .. } => Some(message),
            _ => None,
        }
    }
}

#[cfg(any(not(windows), test))]
use super::{worker_jail_active, worker_jail_refusal, RequestedSandboxTier, SandboxMode};

#[cfg(any(not(windows), test))]
pub(super) fn platform_sandbox_plan(
    mode: SandboxMode,
    requested_tier: RequestedSandboxTier,
    native_backend: bool,
) -> Option<SpawnPlan> {
    if native_backend {
        return None;
    }
    match mode {
        SandboxMode::Off => return Some(SpawnPlan::Unsandboxed),
        SandboxMode::Standard | SandboxMode::Credentials => {
            return Some(if requested_tier == RequestedSandboxTier::Native {
                SpawnPlan::Unenforced {
                    mode,
                    worker_gh_fence: worker_jail_active(),
                }
            } else {
                worker_jail_refusal(&format!(
                    "the command asked to leave the configured {mode} profile"
                ))
            });
        }
        SandboxMode::Strict => {}
    }
    Some(SpawnPlan::Refused {
        code: "sandbox_unavailable",
        message: "This sandbox cannot run on Windows. Use a Linux or macOS runner, or ask the person to authorize another environment.".into(),
        mismatch_class: None,
    })
}
