//! Translate the shell spawn plan into executable trust requirements.

#[cfg(windows)]
pub use aft_net::local_secret::trusted_binary::windows_file_identity;
#[cfg(all(unix, any(test, feature = "test-support")))]
use aft_net::local_secret::trusted_binary::{verify_path_with_test_trust_anchor, TestTrustAnchor};
pub use aft_net::local_secret::trusted_binary::{FileIdentity, TrustedBinary};
use aft_net::local_secret::{
    refusal::{Program, Refusal},
    trusted_binary::{resolve_with_candidate, unverified, verify_path_with_policy},
};
use std::ffi::OsStr;
use std::path::{Path, PathBuf};

pub(crate) fn trust_user_owned_homebrew_without_sandbox() -> bool {
    // Without a filesystem sandbox, a replaced caller may misuse only the
    // approved operation, still bound to its host/path or SSH target.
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
    let protected = verify_path_for_plan_inner(path, invoking_uid, plan, program, true);
    #[cfg(any(target_os = "macos", all(test, unix)))]
    if protected.is_err() && macos_git_caller_exception_enabled(plan, program) {
        use aft_net::local_secret::trusted_binary::GitCallerInstallations;
        #[cfg(any(test, feature = "test-support"))]
        if let Some(result) = MACOS_GIT_FIXTURE.with(|slot| {
            let fixture = slot.borrow();
            let (root, anchor) = fixture.as_ref()?;
            path.starts_with(root).then(|| {
                anchor.verify_git_caller_installation(
                    path,
                    invoking_uid,
                    &GitCallerInstallations {
                        homebrew_cellars: &[
                            &root.join("homebrew/Cellar/git"),
                            &root.join("usr/local/Cellar/git"),
                        ],
                        applications: &root.join("Applications"),
                    },
                )
            })
        }) {
            return result;
        }
        #[cfg(target_os = "macos")]
        return aft_net::local_secret::trusted_binary::verify_git_caller_installation(
            path,
            invoking_uid,
            &GitCallerInstallations {
                homebrew_cellars: &[
                    Path::new("/opt/homebrew/Cellar/git"),
                    Path::new("/usr/local/Cellar/git"),
                ],
                applications: Path::new("/Applications"),
            },
        );
    }
    protected
}

#[cfg(any(all(target_os = "macos", feature = "test-support"), all(test, unix)))]
thread_local! {
    static MACOS_GIT_FIXTURE: std::cell::RefCell<Option<(PathBuf, TestTrustAnchor)>> = const { std::cell::RefCell::new(None) };
}

#[cfg(any(all(target_os = "macos", feature = "test-support"), all(test, unix)))]
#[doc(hidden)]
pub fn with_git_caller_fixture<R>(root: &Path, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<(PathBuf, TestTrustAnchor)>);
    impl Drop for Restore {
        fn drop(&mut self) {
            MACOS_GIT_FIXTURE.with(|slot| slot.replace(self.0.take()));
        }
    }
    let root = root.canonicalize().unwrap();
    let anchor = TestTrustAnchor::new(&root).unwrap();
    let _restore = Restore(MACOS_GIT_FIXTURE.with(|slot| slot.replace(Some((root, anchor)))));
    run()
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn macos_git_caller_exception_enabled(
    plan: &crate::sandbox_spawn::SpawnPlan,
    program: Program,
) -> bool {
    use crate::{config::SandboxMode, sandbox_spawn::SpawnPlan};
    program == Program::Git
        && (plan.local_secret_without_sandbox()
            || matches!(plan.policy(), SpawnPlan::Launcher { profile, .. }
            if matches!(profile.mode, SandboxMode::Credentials | SandboxMode::Standard)))
}

pub(crate) fn verify_source_git(
    path: &Path,
    invoking_uid: u32,
    plan: &crate::sandbox_spawn::SpawnPlan,
) -> Result<TrustedBinary, Refusal<'static>> {
    if plan.local_secret_without_sandbox() {
        return verify_path_for_plan(path, invoking_uid, plan, Program::Git);
    }
    let image = verify_path_for_plan_inner(path, invoking_uid, plan, Program::Git, false)?;
    // The system stub dispatches into the selected developer directory, which
    // need not be protected from the calling command.
    if cfg!(target_os = "macos") && image.path() == Path::new("/usr/bin/git") {
        return Err(unverified(Program::Git));
    }
    Ok(image)
}

fn verify_path_for_plan_inner(
    path: &Path,
    invoking_uid: u32,
    plan: &crate::sandbox_spawn::SpawnPlan,
    program: Program,
    allow_caller_exceptions: bool,
) -> Result<TrustedBinary, Refusal<'static>> {
    let strict = plan.local_secret_strict_trust();
    let homebrew = allow_caller_exceptions
        && (program == Program::Ssh || program == Program::Git && !cfg!(target_os = "macos"))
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

#[cfg(unix)]
pub(crate) fn resolve_for_plan(
    name: &OsStr,
    path: &OsStr,
    cwd: &Path,
    invoking_uid: u32,
    plan: &crate::sandbox_spawn::SpawnPlan,
    program: Program,
) -> Result<TrustedBinary, Refusal<'static>> {
    resolve_for_plan_with_candidate(name, path, cwd, invoking_uid, plan, program)
        .map_err(|(_, refusal)| refusal)
}

pub(crate) fn resolve_for_plan_with_candidate(
    name: &OsStr,
    path: &OsStr,
    cwd: &Path,
    invoking_uid: u32,
    plan: &crate::sandbox_spawn::SpawnPlan,
    program: Program,
) -> Result<TrustedBinary, (Option<PathBuf>, Refusal<'static>)> {
    let path = std::env::join_paths(std::env::split_paths(path).filter(|path| path.is_absolute()))
        .map_err(|_| (None, unverified(program)))?;
    // Preserve first-match refusal: admission failure must not select another Git.
    resolve_with_candidate(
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
    fn macos_git_caller_trust_is_limited_to_the_installations_and_plans() {
        use crate::{config::SandboxMode, sandbox_spawn::SpawnPlan};
        use std::{fs, os::unix::fs::symlink};

        let directory = fixture();
        let root = directory.path().canonicalize().unwrap();
        let mode = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap()
        };
        let executable = |relative: &str| {
            let path = root.join(relative);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "#!/bin/sh\nexit 0\n").unwrap();
            mode(&path, 0o775);
            path
        };
        let cellar = root.join("homebrew/Cellar");
        let git = executable("homebrew/Cellar/git/2.52/bin/git");
        let helper = executable("homebrew/Cellar/git/2.52/libexec/git-core/git-remote-https");
        let intel = executable("usr/local/Cellar/git/2.52/bin/git");
        let xcode = executable("Applications/Xcode_26.1.app/Contents/Developer/usr/bin/git");
        let other_bundle = executable("Applications/NotXcode.app/Contents/Developer/usr/bin/git");
        let other_prefix = executable("homebrew-evil/Cellar/git/2.52/bin/git");
        let other_formula = executable("homebrew/Cellar/git-evil/2.52/bin/git");
        let bin = root.join("homebrew/bin");
        fs::create_dir(&bin).unwrap();
        mode(&bin, 0o775);
        mode(&cellar, 0o775);
        mode(&root.join("Applications"), 0o775);
        let link = bin.join("git");
        let outside = bin.join("outside");
        symlink(&git, &link).unwrap();
        symlink(&xcode, &outside).unwrap();
        let credentials = plan_for_test(SandboxMode::Credentials, &root);
        let standard = plan_for_test(SandboxMode::Standard, &root);
        let off = plan_for_test(SandboxMode::Off, &root);
        let strict = readonly_test_plan(&root);

        with_git_caller_fixture(&root, || {
            for plan in [&credentials, &standard, &off, &SpawnPlan::Unsandboxed] {
                for path in [&link, &helper, &intel, &xcode] {
                    assert!(
                        verify_path_for_plan(path, uid(), plan, Program::Git).is_ok(),
                        "{path:?} {plan:?}"
                    );
                    assert!(
                        verify_path_for_plan(path, uid(), plan, Program::Ssh).is_err(),
                        "{path:?} {plan:?}"
                    );
                }
                for path in [&other_bundle, &other_prefix, &other_formula, &outside] {
                    assert!(
                        verify_path_for_plan(path, uid(), plan, Program::Git).is_err(),
                        "{path:?} {plan:?}"
                    );
                }
            }
            for path in [&git, &cellar, &bin] {
                mode(path, 0o777);
                assert!(
                    verify_path_for_plan(&link, uid(), &standard, Program::Git).is_err(),
                    "world-writable {path:?}"
                );
                mode(path, 0o775);
            }
            if uid() != 0 {
                assert!(verify_path_for_plan(&link, uid() + 1, &standard, Program::Git).is_err());
            }
            assert!(verify_path_for_plan(&link, uid(), &strict, Program::Git).is_err());
            for path in [&git, &cellar, &bin] {
                mode(path, 0o755);
            }
            assert!(verify_path_for_plan(&link, uid(), &strict, Program::Git).is_ok());
            assert!(verify_source_git(&link, uid(), &standard).is_err());
        });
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
