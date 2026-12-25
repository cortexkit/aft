//! Command features may tighten the role's sandbox policy, never relax it.

use super::*;

pub(super) fn worker_jail_refusal(reason: &str) -> SpawnPlan {
    SpawnPlan::Refused {
        code: "sandbox_unavailable",
        message: format!(
            "worker shells must run in the native sandbox, which cannot be enforced here: {reason}"
        ),
        mismatch_class: None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SandboxRequirementReason {
    SecretPlaceholder,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[doc(hidden)]
pub struct SandboxRequirement {
    pub(crate) mode: SandboxMode,
    pub(crate) reason: SandboxRequirementReason,
}

impl SandboxRequirement {
    #[doc(hidden)]
    pub fn for_command(command: &str) -> Option<Self> {
        (!secret_rules::placeholder::scan(command).is_empty()).then_some(Self {
            mode: SandboxMode::Strict,
            reason: SandboxRequirementReason::SecretPlaceholder,
        })
    }

    pub(crate) fn raise(self, mode: SandboxMode) -> SandboxMode {
        mode.max(self.mode)
    }

    #[doc(hidden)]
    pub fn refusal_code(self) -> &'static str {
        match self.reason {
            SandboxRequirementReason::SecretPlaceholder => "secrets_sandbox_required",
        }
    }

    #[cfg(not(windows))]
    pub(crate) fn refusal_message(self, cause: impl std::fmt::Display) -> String {
        match self.reason {
            SandboxRequirementReason::SecretPlaceholder => format!(
                "This command needs the strict sandbox because it uses a vault key, but {cause}. No command was started."
            ),
        }
    }

    #[doc(hidden)]
    pub fn check_request(
        self,
        tier: RequestedSandboxTier,
        supported_platform: bool,
    ) -> Result<(), String> {
        #[cfg(windows)]
        {
            let _ = (tier, supported_platform);
            Err(super::windows_mxc::SECRETS_UNSUPPORTED.to_owned())
        }
        #[cfg(not(windows))]
        {
            if tier == RequestedSandboxTier::Host {
                return Err(self
                    .refusal_message("a host-escalation request would bypass the strict sandbox"));
            }
            if !supported_platform {
                return Err(self.refusal_message(
                    "this platform has no strict native sandbox (Windows is unsupported)",
                ));
            }
            Ok(())
        }
    }

    #[cfg(unix)]
    pub(super) fn refused(self, cause: impl std::fmt::Display) -> SpawnPlan {
        SpawnPlan::Refused {
            code: self.refusal_code(),
            message: self.refusal_message(cause),
            mismatch_class: None,
        }
    }

    #[cfg(unix)]
    fn check_plan(self, plan: SpawnPlan) -> SpawnPlan {
        let cause = match self.reason {
            SandboxRequirementReason::SecretPlaceholder if plan.protects_secret_memory() => None,
            SandboxRequirementReason::SecretPlaceholder => plan.secret_memory_unavailable(),
        };
        let Some(cause) = cause else {
            return plan;
        };
        plan.cleanup_unspawned();
        match cause {
            SecretMemoryRefusal::Cause(cause) => self.refused(cause),
            SecretMemoryRefusal::Message(message) => SpawnPlan::Refused {
                code: self.refusal_code(),
                message,
                mismatch_class: None,
            },
        }
    }
}

/// Why a command with a saved key can't run under a plan.
#[cfg(unix)]
#[derive(Debug)]
pub(super) enum SecretMemoryRefusal {
    /// Completes the sentence about the strict sandbox.
    Cause(String),
    /// Everything that the agent reads.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Message(String),
}

/// What the agent reads when other programs could read a saved key in AFT's
/// memory.
#[cfg(any(target_os = "linux", all(test, unix)))]
pub(super) fn open_memory_refusal(
    memory: aft_base::program_memory::ProgramMemory,
) -> Option<String> {
    use aft_base::program_memory::{ProgramMemory, PROTECT_COMMAND};
    match memory {
        ProgramMemory::Protected => None,
        ProgramMemory::Open => Some(format!("This command uses a saved key, but this computer lets programs read each other's memory, so saved keys stay closed. No command was started. Ask the person to run this once: `{PROTECT_COMMAND}`. After that, try again.")),
        ProgramMemory::NoProtection => Some("This command uses a saved key, but this Linux system can't keep programs from reading each other's memory, so saved keys stay closed. No command was started.".into()),
    }
}

pub(crate) fn resolve_command_sandbox_spawn(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
    requested_tier: RequestedSandboxTier,
    task_kind: SandboxTaskKind,
    task_bundle_dir: &Path,
    host_escalation: Option<&HostEscalationAttempt>,
    requirement: Option<SandboxRequirement>,
) -> SpawnPlan {
    if let Some(requirement) = requirement {
        if let Err(message) = requirement.check_request(
            requested_tier,
            cfg!(any(target_os = "macos", target_os = "linux")),
        ) {
            return SpawnPlan::Refused {
                code: requirement.refusal_code(),
                message,
                mismatch_class: None,
            };
        }
    }
    let mode = effective_sandbox_mode(ctx, principal);
    let mode = requirement.map_or(mode, |requirement| requirement.raise(mode));
    let plan = resolve_sandbox_spawn_with_mode(
        ctx,
        principal,
        requested_tier,
        task_kind,
        task_bundle_dir,
        host_escalation,
        mode,
        requirement,
    );
    #[cfg(unix)]
    if let Some(requirement) = requirement {
        if let Some(message) = plan.refusal_message() {
            if plan.refusal_code() != Some(requirement.refusal_code()) {
                return requirement.refused(format!(
                    "the strict sandbox could not be prepared: {message}"
                ));
            }
        }
        if plan.refusal_code().is_none() {
            return requirement.check_plan(plan);
        }
    }
    plan
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn a_saved_key_stays_closed_where_programs_read_each_others_memory() {
        use aft_base::program_memory::ProgramMemory;
        assert_eq!(open_memory_refusal(ProgramMemory::Protected), None);
        assert_eq!(
            open_memory_refusal(ProgramMemory::Open).unwrap(),
            "This command uses a saved key, but this computer lets programs read each other's memory, so saved keys stay closed. No command was started. Ask the person to run this once: `echo 'kernel.yama.ptrace_scope = 1' | sudo tee /etc/sysctl.d/60-cortexkit.conf && sudo sysctl -p /etc/sysctl.d/60-cortexkit.conf`. After that, try again."
        );
        assert_eq!(
            open_memory_refusal(ProgramMemory::NoProtection).unwrap(),
            "This command uses a saved key, but this Linux system can't keep programs from reading each other's memory, so saved keys stay closed. No command was started."
        );
    }

    #[test]
    fn secret_bash_sandbox_raise_requirement_never_lowers_and_names_request_causes() {
        assert!(SandboxRequirement::for_command("echo ordinary").is_none());
        let requirement = SandboxRequirement::for_command("echo '{{ck-secret:test}}'").unwrap();
        assert_eq!(
            requirement.reason,
            SandboxRequirementReason::SecretPlaceholder
        );
        for mode in [
            SandboxMode::Off,
            SandboxMode::Credentials,
            SandboxMode::Standard,
            SandboxMode::Strict,
        ] {
            assert_eq!(requirement.raise(mode), SandboxMode::Strict);
        }
        #[cfg(not(windows))]
        {
            assert_eq!(requirement.check_request(RequestedSandboxTier::Native, false).unwrap_err(),
                "This command needs the strict sandbox because it uses a vault key, but this platform has no strict native sandbox (Windows is unsupported). No command was started.");
            assert_eq!(requirement.check_request(RequestedSandboxTier::Host, true).unwrap_err(),
                "This command needs the strict sandbox because it uses a vault key, but a host-escalation request would bypass the strict sandbox. No command was started.");
        }
    }
}
