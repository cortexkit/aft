use super::{principal_requires_strict, worker_jail_active, AuthenticatedPrincipal, SandboxHost};
use crate::config::{SandboxConfig, SandboxMode, SandboxRoles};

pub fn effective_sandbox_mode(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
) -> SandboxMode {
    if principal_requires_strict(principal) {
        return SandboxMode::Strict;
    }
    effective_profile_mode(&ctx.config().sandbox, worker_jail_active())
}

/// Effective configured mode for a role, before any principal-specific hardening.
pub fn effective_profile_mode(sandbox: &SandboxConfig, worker: bool) -> SandboxMode {
    let defaults = SandboxRoles::default();
    let (mode, explicit, default) = if worker {
        (
            sandbox.profile.worker,
            sandbox.profile_explicit.worker,
            defaults.worker,
        )
    } else {
        (
            sandbox.profile.head,
            sandbox.profile_explicit.head,
            defaults.head,
        )
    };
    // An explicitly configured active profile still refuses commands when
    // sandboxing is unavailable. Only an implicit default can fall back to Off.
    if mode != SandboxMode::Off && mode == default && !explicit && !implicit_profile_available() {
        return SandboxMode::Off;
    }
    mode
}

fn implicit_profile_available() -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(available) = TEST_IMPLICIT_PROFILE_AVAILABILITY.get() {
        return available;
    }
    #[cfg(windows)]
    {
        super::windows_mxc::support().available()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TEST_IMPLICIT_PROFILE_AVAILABILITY: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn with_implicit_profile_availability_for_test<R>(
    available: bool,
    run: impl FnOnce() -> R,
) -> R {
    struct Restore(Option<bool>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_IMPLICIT_PROFILE_AVAILABILITY.set(self.0);
        }
    }
    let _restore = Restore(TEST_IMPLICIT_PROFILE_AVAILABILITY.replace(Some(available)));
    run()
}
