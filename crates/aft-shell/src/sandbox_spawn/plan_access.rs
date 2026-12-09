use super::*;

impl SpawnPlan {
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
        message: format!("sandbox profile {mode} is not enforced on Windows; select sandbox.profile off or run on macOS/Linux"),
        mismatch_class: None,
    })
}
