//! Translate the shell spawn plan into executable trust requirements.

#[cfg(windows)]
pub use aft_net::local_secret::trusted_binary::windows_file_identity;
#[cfg(all(unix, any(test, feature = "test-support")))]
use aft_net::local_secret::trusted_binary::{verify_path_with_test_trust_anchor, TestTrustAnchor};
pub use aft_net::local_secret::trusted_binary::{FileIdentity, TrustedBinary};
use aft_net::local_secret::{
    refusal::{Program, Refusal},
    trusted_binary::{resolve_with, unverified, verify_path_with_policy},
};
use std::ffi::OsStr;
use std::path::Path;
#[cfg(all(unix, any(test, feature = "test-support")))]
use std::path::PathBuf;

pub(crate) fn trust_user_owned_homebrew_without_sandbox() -> bool {
    // No filesystem sandbox can be escaped; a replaced Git/SSH may misuse an approved remote operation, still bound to its host/path or SSH target.
    true
}

fn homebrew_exception(path: &Path, plan: &crate::sandbox_spawn::SpawnPlan, enabled: bool) -> bool {
    enabled
        && plan.local_secret_without_sandbox()
        && (cfg!(target_os = "macos") && path.starts_with("/opt/homebrew")
            || cfg!(target_os = "linux") && path.starts_with("/home/linuxbrew/.linuxbrew"))
}

pub(crate) fn verify_path_for_plan(
    path: &Path,
    invoking_uid: u32,
    plan: &crate::sandbox_spawn::SpawnPlan,
    program: Program,
) -> Result<TrustedBinary, Refusal<'static>> {
    let strict = plan.local_secret_strict_trust();
    let homebrew = matches!(program, Program::Git | Program::Ssh)
        && path.canonicalize().ok().is_some_and(|path| {
            homebrew_exception(&path, plan, trust_user_owned_homebrew_without_sandbox())
        });
    let roots = plan
        .local_secret_strict_write_roots()
        .filter(|_| strict)
        .unwrap_or_default();
    let prefix = if homebrew && !strict {
        Some(Path::new(if cfg!(target_os = "macos") {
            "/opt/homebrew"
        } else {
            "/home/linuxbrew/.linuxbrew"
        }))
    } else {
        None
    };
    #[cfg(all(unix, any(test, feature = "test-support")))]
    if let crate::sandbox_spawn::SpawnPlan::Launcher {
        test_trust_anchor: Some(anchor),
        ..
    } = plan.policy()
    {
        return verify_path_with_test_trust_anchor(
            path,
            invoking_uid,
            &roots,
            program,
            strict || homebrew,
            prefix,
            anchor,
        );
    }
    verify_path_with_policy(
        path,
        invoking_uid,
        &roots,
        program,
        strict || homebrew,
        prefix,
    )
}

pub(crate) fn resolve_for_plan(
    name: &OsStr,
    path: &OsStr,
    cwd: &Path,
    invoking_uid: u32,
    plan: &crate::sandbox_spawn::SpawnPlan,
    program: Program,
) -> Result<TrustedBinary, Refusal<'static>> {
    let path = std::env::join_paths(std::env::split_paths(path).filter(|path| path.is_absolute()))
        .map_err(|_| unverified(program))?;
    // Preserve first-match refusal: admission failure must not select another Git.
    resolve_with(
        name,
        &path,
        cwd,
        |path| verify_path_for_plan(path, invoking_uid, plan, program),
        program,
    )
}

/// Whether AFT trusts this installation for a sandboxed Windows call.
#[cfg(all(windows, any(test, feature = "test-support")))]
#[doc(hidden)]
pub fn verify_path_for_plan_for_test(path: &Path) -> Result<TrustedBinary, Refusal<'static>> {
    verify_path_for_plan(
        path,
        0,
        &crate::sandbox_spawn::SpawnPlan::Unsandboxed,
        Program::Git,
    )
}

#[cfg(all(unix, any(test, feature = "test-support")))]
pub(crate) fn readonly_test_plan(private_directory: &Path) -> crate::sandbox_spawn::SpawnPlan {
    use crate::sandbox_spawn::SpawnPlan;

    let temp =
        aft_base::test_support::manifest_dir().join("../../target/scratch/read-only-trust-writes");
    std::fs::create_dir_all(&temp).unwrap();
    let mut plan = plan_for_test(crate::config::SandboxMode::Strict, &temp);
    if let SpawnPlan::Launcher {
        test_trust_anchor, ..
    } = &mut plan
    {
        *test_trust_anchor = Some(TestTrustAnchor::new(private_directory).unwrap());
    }
    plan
}

/// A sandbox plan of this mode whose only writable folder is `temp`.
#[cfg(all(unix, any(test, feature = "test-support")))]
#[doc(hidden)]
pub fn plan_for_test(
    mode: crate::config::SandboxMode,
    temp: &Path,
) -> crate::sandbox_spawn::SpawnPlan {
    use crate::sandbox_spawn::SpawnPlan;

    let profile = serde_json::from_value(serde_json::json!({
        "v":crate::sandbox_profile::SANDBOX_PROFILE_VERSION,"mode":mode,"worker_jail":false,
        "data_policy":{"deny":[],"read_allow":[],"write_allow":[]},
        "writable_roots":[],"write_deny":[],"write_deny_nested":[],"read_allow":[],"read_deny":[],"socket_deny":[],
        "cache_roots":[],"temp_dir":temp.canonicalize().unwrap(),
    })).unwrap();
    SpawnPlan::Launcher {
        profile,
        launcher_path: PathBuf::from("/aft-test-launcher"),
        task_launcher: None,
        test_trust_anchor: None,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use aft_net::local_secret::trusted_binary::verify_path;
    use std::os::unix::fs::PermissionsExt;
    const PROGRAM: Program = Program::Ssh;

    fn fixture() -> tempfile::TempDir {
        let scratch = crate::test_support::manifest_dir().join("../../target/scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        tempfile::Builder::new()
            .prefix("trusted-binary-")
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in(scratch)
            .unwrap()
    }

    fn binary(root: &Path) -> PathBuf {
        let bin = root.join("homebrew/bin");
        std::fs::create_dir_all(&bin).unwrap();
        for directory in [bin.parent().unwrap(), &bin] {
            std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let path = bin.join("ssh");
        std::fs::write(&path, b"#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.canonicalize().unwrap()
    }

    fn uid() -> u32 {
        unsafe { libc::geteuid() }
    }
    #[test]
    fn local_secret_trust_requires_complete_strict_policy_or_a_protected_installation() {
        use crate::sandbox_spawn::SpawnPlan;
        let directory = fixture();
        let path = binary(directory.path());
        assert!(verify_path(&path, uid(), &[], PROGRAM).is_err());
        let strict = readonly_test_plan(directory.path());
        assert!(verify_path_for_plan(&path, uid(), &strict, PROGRAM).is_ok());
        let mut relaxed = strict.clone();
        let SpawnPlan::Launcher { profile, .. } = &mut relaxed else {
            unreachable!()
        };
        profile.mode = crate::config::SandboxMode::Standard;
        let mut off = relaxed.clone();
        let SpawnPlan::Launcher { profile, .. } = &mut off else {
            unreachable!()
        };
        profile.mode = crate::config::SandboxMode::Off;
        let mut partial = strict.clone();
        let SpawnPlan::Launcher { profile, .. } = &mut partial else {
            unreachable!()
        };
        profile.temp_dir = PathBuf::new();
        let mut writable = strict.clone();
        let SpawnPlan::Launcher { profile, .. } = &mut writable else {
            unreachable!()
        };
        profile
            .writable_roots
            .push(path.parent().unwrap().to_owned());
        for plan in [
            SpawnPlan::Unsandboxed,
            SpawnPlan::Host {
                shell_path: "/bin/sh".into(),
                environment: Default::default(),
            },
            off,
            relaxed,
            partial,
            writable,
        ] {
            assert!(
                verify_path_for_plan(&path, uid(), &plan, PROGRAM).is_err(),
                "{plan:?}"
            );
        }
        assert!(verify_path(Path::new("/bin/sh"), 12345, &[], PROGRAM).is_ok());
    }

    #[test]
    fn homebrew_without_sandbox_decision_tests_both_values_and_exact_prefixes() {
        use crate::sandbox_spawn::SpawnPlan;
        let directory = fixture();
        let prefix = if cfg!(target_os = "macos") {
            "/opt/homebrew/bin/git"
        } else {
            "/home/linuxbrew/.linuxbrew/bin/git"
        };
        for enabled in [false, true] {
            assert_eq!(
                homebrew_exception(Path::new(prefix), &SpawnPlan::Unsandboxed, enabled),
                enabled
            );
            assert_eq!(
                homebrew_exception(
                    Path::new(prefix),
                    &SpawnPlan::Host {
                        shell_path: "/bin/sh".into(),
                        environment: Default::default()
                    },
                    enabled
                ),
                enabled
            );
            let sibling = if cfg!(target_os = "macos") {
                "/opt/homebrew-evil/bin/git"
            } else {
                "/home/linuxbrew/.linuxbrew-evil/bin/git"
            };
            assert!(!homebrew_exception(
                Path::new(sibling),
                &SpawnPlan::Unsandboxed,
                enabled
            ));
            let mut plan = readonly_test_plan(directory.path());
            assert!(!homebrew_exception(Path::new(prefix), &plan, enabled));
            let SpawnPlan::Launcher { profile, .. } = &mut plan else {
                unreachable!()
            };
            profile.mode = crate::config::SandboxMode::Standard;
            assert!(!homebrew_exception(Path::new(prefix), &plan, enabled));
            let SpawnPlan::Launcher { profile, .. } = &mut plan else {
                unreachable!()
            };
            profile.mode = crate::config::SandboxMode::Off;
            assert_eq!(
                homebrew_exception(Path::new(prefix), &plan, enabled),
                enabled
            );
        }
        assert!(trust_user_owned_homebrew_without_sandbox());
    }
}
