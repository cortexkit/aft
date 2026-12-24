//! Linux pieces of AFT's launcher that stay AFT's own: the trusted bubblewrap
//! check behind managed-path analysis, the `--support` Landlock probe, and
//! remote-shell confinement for `runon`. The rules themselves are built and
//! applied by `cortexkit-sandbox`'s public Landlock functions.

use super::SandboxLaunchError;
use aft::process_spawn::CommandExt as _;
use aft::sandbox_profile::SandboxProfile;
use aft::sandbox_spawn::native_profile::{native_profile, NativeBackend};
use cortexkit_sandbox::landlock::{self as native_landlock, AppliedLandlock};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

mod remote_writes;

pub(super) use aft::sandbox_spawn::checkout_controls::REMOTE_PROTECTED_GRANT;

const BWRAP: &str = "/usr/bin/bwrap";

pub(super) fn paths_overlap(left: &Path, right: &Path) -> bool {
    left == right || left.starts_with(right) || right.starts_with(left)
}

/// Whether trusted bubblewrap can create its namespace here. Managed-path
/// analysis asks only this, independently of the Landlock version, exactly as
/// the launcher's own probe does before it chooses bubblewrap.
pub(super) fn bubblewrap_available() -> bool {
    if std::fs::metadata(BWRAP).is_err() {
        return false;
    }
    let mut command = Command::new(BWRAP);
    command
        .args(["--unshare-user", "--disable-userns", "--dev-bind", "/", "/"])
        .current_dir("/")
        .env("LC_ALL", "C")
        .args(["--", "/usr/bin/true"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
        .output_locked()
        .is_ok_and(|output| output.status.success())
}

/// Why the `--support` Landlock probe failed.
pub(super) enum LandlockProbeError {
    /// The kernel cannot enforce Landlock at all: older than 5.13, or Landlock
    /// switched off.
    Unavailable(String),
    /// Landlock exists, but this permissive probe could not apply it.
    Failed(String),
}

impl std::fmt::Display for LandlockProbeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unavailable(detail) | Self::Failed(detail) => f.write_str(detail),
        }
    }
}

/// Apply a permissive ruleset with signal scoping to this process, which
/// then only prints its result. Applying, rather than querying the version,
/// reports what the kernel actually enforces.
pub(super) fn probe_landlock() -> Result<AppliedLandlock, LandlockProbeError> {
    aft::launch_fds::close_inherited()
        .map_err(|error| LandlockProbeError::Failed(error.to_string()))?;
    let root = PathBuf::from("/");
    let mut profile = cortexkit_sandbox::SandboxProfile::build(
        vec![root.clone()],
        Vec::new(),
        Vec::new(),
        vec![root.clone()],
        Vec::new(),
        Vec::new(),
        Vec::new(),
        root,
    )
    .map_err(|error| LandlockProbeError::Failed(error.to_string()))?;
    profile.scope_signals = true;
    native_landlock::apply(&profile, &[]).map_err(|error| {
        if landlock_abi().is_none() {
            LandlockProbeError::Unavailable(error.to_string())
        } else {
            LandlockProbeError::Failed(error.to_string())
        }
    })
}

/// The kernel's Landlock ABI version, or `None` when the syscall itself is
/// missing or Landlock is switched off. Same probe as `native_abi` in
/// `cortexkit-sandbox`, which that crate keeps private.
fn landlock_abi() -> Option<u32> {
    // SAFETY: LANDLOCK_CREATE_RULESET_VERSION takes a null ruleset_attr pointer
    // and zero size and only reads the kernel's Landlock ABI.
    let version = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            1u32,
        )
    };
    (version > 0).then(|| (version as u32).min(native_landlock::TARGET_ABI as u32))
}

pub(super) fn apply_remote_sandbox(profile: &SandboxProfile) -> Result<(), SandboxLaunchError> {
    if profile.mode != aft::config::SandboxMode::Strict {
        return Err(SandboxLaunchError::unavailable(
            "remote shells require a strict Landlock profile",
        ));
    }
    let granted = profile
        .read_allow
        .iter()
        .map(PathBuf::as_path)
        .chain(profile.write_allow_roots());
    for path in granted {
        if profile
            .keychain_deny
            .iter()
            .any(|deny| paths_overlap(path, deny))
            || profile.deny_prefixes.iter().any(|prefix| {
                path.as_os_str()
                    .as_encoded_bytes()
                    .starts_with(prefix.as_os_str().as_encoded_bytes())
                    || prefix.starts_with(path)
            })
        {
            return Err(SandboxLaunchError::unavailable(REMOTE_PROTECTED_GRANT));
        }
    }
    apply_remote(profile).map_err(SandboxLaunchError::unavailable)?;
    // The failure channel closes on exec. Do not delegate the other reserved
    // launcher descriptor or any host service to the untrusted shell.
    unsafe { libc::close(4) };
    aft::sandbox_spawn::remote_shell_guard::apply().map_err(SandboxLaunchError::unavailable)
}

fn apply_remote(profile: &SandboxProfile) -> Result<AppliedLandlock, String> {
    let [folder] = profile.writable_roots.as_slice() else {
        return Err(REMOTE_PROTECTED_GRANT.into());
    };
    if !profile.writable_files.is_empty() || !profile.cache_roots.is_empty() {
        return Err(REMOTE_PROTECTED_GRANT.into());
    }
    let mut restricted = profile.clone();
    restricted.writable_roots.clear();
    let mut translated = native_profile(&restricted, NativeBackend::Linux)?;
    // A remote shell gets only the pinned folder inventory below, never the
    // recursive directory listing a local Strict head may get on its checkout.
    translated.list_directories.clear();
    // Keep only stdio and the reserved marker slots before pinning the
    // folder's entries, so the pinned descriptors are the only new ones.
    aft::launch_fds::close_inherited()?;
    let writes = remote_writes::prepare(&restricted, folder)?;
    native_landlock::apply_with_opened_writes(&translated, &[], false, writes)
        .map_err(|error| error.to_string())
}
