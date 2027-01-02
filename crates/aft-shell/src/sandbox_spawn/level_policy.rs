use super::{principal_requires_strict, worker_jail_active, AuthenticatedPrincipal, SandboxHost};
use crate::config::{SandboxConfig, SandboxMode, SandboxRoles};
use std::cell::Cell;

thread_local! {
    static HEAD_ESCAPE_AVAILABLE: Cell<bool> = const { Cell::new(false) };
}

/// A daemon route can use the implicit head sandbox only when it can ask for
/// a one-command exception. The scope must not carry over to another call.
#[must_use]
pub struct HeadEscapeScope(bool, std::marker::PhantomData<*mut ()>);

impl Drop for HeadEscapeScope {
    fn drop(&mut self) {
        HEAD_ESCAPE_AVAILABLE.set(self.0);
    }
}

pub fn head_escape_scope(available: bool) -> HeadEscapeScope {
    HeadEscapeScope(
        HEAD_ESCAPE_AVAILABLE.replace(available),
        std::marker::PhantomData,
    )
}

pub fn effective_sandbox_mode(
    ctx: &dyn SandboxHost,
    principal: &AuthenticatedPrincipal,
) -> SandboxMode {
    if principal_requires_strict(principal) {
        return SandboxMode::Strict;
    }
    effective_profile_mode(
        &ctx.config().sandbox,
        worker_jail_active(),
        HEAD_ESCAPE_AVAILABLE.get(),
    )
}

#[cfg(any(test, windows))]
pub(super) fn protects_outside_project_changes(
    mode: SandboxMode,
    outside: &aft_db::access_policy::AccessDecision,
) -> bool {
    mode == SandboxMode::Credentials && *outside != aft_db::access_policy::AccessDecision::Allow
}

/// Effective configured mode for a role, before any principal-specific hardening.
pub fn effective_profile_mode(
    sandbox: &SandboxConfig,
    worker: bool,
    head_can_escape: bool,
) -> SandboxMode {
    let defaults = SandboxRoles::default();
    let (mode, explicit, default) = if worker {
        (
            sandbox.profile.worker,
            sandbox.profile_explicit.worker,
            defaults.worker,
        )
    } else {
        let explicit = sandbox.profile_explicit.head
            && !(head_can_escape && sandbox.profile_explicit.head_off_from_project);
        let configured = sandbox.profile.head;
        let default = if head_can_escape {
            SandboxRoles::SERVICE_HEAD_DEFAULT
        } else {
            defaults.head
        };
        let mode = if !explicit && configured == defaults.head {
            default
        } else {
            configured
        };
        (mode, explicit, default)
    };
    // An explicitly configured active profile still refuses commands when
    // sandboxing is unavailable. Only an implicit default can fall back to Off.
    if mode != SandboxMode::Off
        && mode == default
        && !explicit
        && !implicit_profile_available(worker)
    {
        return SandboxMode::Off;
    }
    mode
}

fn implicit_profile_available(_worker: bool) -> bool {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(available) = TEST_IMPLICIT_PROFILE_AVAILABILITY.get() {
        return available;
    }
    #[cfg(windows)]
    {
        super::windows_mxc::support().available()
    }
    #[cfg(target_os = "linux")]
    {
        // Landlock is needed even inside bubblewrap. Preserve the existing
        // worker launch policy; only the new head default falls back here.
        _worker || linux_landlock_available()
    }
    #[cfg(not(any(windows, target_os = "linux")))]
    {
        true
    }
}

#[cfg(target_os = "linux")]
pub fn linux_landlock_available() -> bool {
    linux_landlock_abi() > 0
}

#[cfg(target_os = "linux")]
pub(super) fn linux_landlock_abi() -> libc::c_long {
    // SAFETY: LANDLOCK_CREATE_RULESET_VERSION with a null attribute and
    // zero size only queries the kernel's Landlock ABI.
    unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            1u32,
        )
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

#[cfg(any(unix, windows))]
/// The ports of compiler caches that a coding worker may not connect to: the
/// default one, and the one that is set in the environment.
pub(super) fn sccache_server_ports(configured: Option<&str>) -> Vec<u16> {
    let mut ports = vec![4226];
    if let Some(port) = configured.and_then(|value| value.parse::<u16>().ok()) {
        if port != 0 && port != 4226 {
            ports.push(port);
        }
    }
    ports
}
