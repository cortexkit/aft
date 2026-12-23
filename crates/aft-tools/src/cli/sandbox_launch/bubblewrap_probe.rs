//! Asks the shared launcher whether bubblewrap works on this computer. It is
//! the launcher's own check at the start of every launch, stopped before
//! anything is launched, so the answer can't differ from a real launch.

use cortexkit_sandbox as native;
use native::{
    FailureReason, HookError, LaunchError, LaunchHooks, LaunchPhase, MountPlan, ReasonDelivery,
};
use std::ffi::OsString;
use std::process::ExitCode;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) enum Bubblewrap {
    Usable,
    Missing,
    /// Linux doesn't let it create a user namespace.
    Blocked,
    /// It lacks an option that the sandbox needs.
    TooOld,
    /// It is there, but failed in another way.
    Failed(String),
}

impl Bubblewrap {
    /// The value in the support JSON, which AFT's doctor reads.
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Usable => "usable",
            Self::Missing => "missing",
            Self::Blocked => "blocked",
            Self::TooOld => "too_old",
            Self::Failed(_) => "failed",
        }
    }

    /// The backend of a launch that may fall back to direct Landlock. `None`
    /// means that the launcher refuses every command.
    pub(super) fn backend(&self) -> Option<&'static str> {
        match self {
            Self::Usable => Some("bwrap"),
            Self::Missing | Self::Blocked => Some("landlock"),
            Self::TooOld | Self::Failed(_) => None,
        }
    }
}

#[derive(Default)]
struct ProbeHooks {
    result: Option<Bubblewrap>,
}

impl LaunchHooks for ProbeHooks {
    fn before_bubblewrap(&mut self, _plan: &MountPlan<'_>) -> Result<(), HookError> {
        // The check passed. Refuse now, so that nothing starts.
        self.result = Some(Bubblewrap::Usable);
        Err(HookError::new("only a check"))
    }

    fn on_failure(&mut self, error: &LaunchError) -> ExitCode {
        self.result
            .get_or_insert_with(|| classify(error.reason, &error.detail));
        ExitCode::FAILURE
    }
}

fn classify(reason: FailureReason, detail: &str) -> Bubblewrap {
    match reason {
        FailureReason::BubblewrapMissing => Bubblewrap::Missing,
        FailureReason::UserNamespacesBlocked => Bubblewrap::Blocked,
        _ if too_old(detail) => Bubblewrap::TooOld,
        _ => Bubblewrap::Failed(detail.to_owned()),
    }
}

/// Bubblewrap before 0.8.0 doesn't know `--disable-userns`. The shared launcher
/// 0.3.5 has no reason of its own for this and gives only bubblewrap's message.
/// Replace this function once the launcher reports the reason.
fn too_old(detail: &str) -> bool {
    detail.contains("Unknown option --disable-userns")
}

/// Run the check. It closes this process's descriptors above stderr.
pub(super) fn probe() -> Bubblewrap {
    let failed = |error: String| Bubblewrap::Failed(error);
    let mut profile = match native::SandboxProfile::build(
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        vec![],
        std::env::temp_dir(),
    ) {
        Ok(profile) => profile,
        Err(error) => return failed(error.to_string()),
    };
    profile.reads = native::ReadPolicy::DenyList;
    profile.linux_mounts = Some(Default::default());
    // Without a fallback, the launcher gives the reason instead of a sandbox.
    profile.landlock_fallback = native::LandlockFallback::Refuse;
    let profile_fd = match super::native::stage_profile(&profile, &Default::default()) {
        Ok(fd) => fd,
        Err(error) => return failed(error.to_string()),
    };
    let args = [
        "--profile-fd".into(),
        OsString::from(profile_fd.to_string()),
        "--".into(),
        "/usr/bin/true".into(),
    ];
    let mut hooks = ProbeHooks::default();
    // SAFETY: `aft sandbox-launch --support` is a process of its own without
    // other threads, and no Rust object owns one of its descriptors.
    let result = unsafe {
        native::run_launcher_with(
            args,
            &[],
            false,
            LaunchPhase::Outer,
            ReasonDelivery::Caller,
            &[],
            &mut hooks,
        )
    };
    let _ = result;
    hooks
        .result
        .unwrap_or_else(|| failed("the check gave no result".to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_launcher_reason_is_one_state() {
        let old = "bubblewrap namespace probe failed: bwrap: Unknown option --disable-userns (exit status: 1)";
        let broken = "bubblewrap namespace probe failed: bwrap: Can't mount proc (exit status: 1)";
        for (reason, detail, state, label, backend) in [
            (
                FailureReason::BubblewrapMissing,
                "",
                Bubblewrap::Missing,
                "missing",
                Some("landlock"),
            ),
            (
                FailureReason::UserNamespacesBlocked,
                "",
                Bubblewrap::Blocked,
                "blocked",
                Some("landlock"),
            ),
            (
                FailureReason::RuleRejected,
                old,
                Bubblewrap::TooOld,
                "too_old",
                None,
            ),
            (
                FailureReason::RuleRejected,
                broken,
                Bubblewrap::Failed(broken.to_owned()),
                "failed",
                None,
            ),
        ] {
            let found = classify(reason, detail);
            assert_eq!(found, state);
            assert_eq!(found.label(), label);
            assert_eq!(found.backend(), backend);
        }
        assert_eq!(Bubblewrap::Usable.backend(), Some("bwrap"));
    }
}
