//! Protected paths reached through a symlink. Bubblewrap mounts the link's
//! target, so the link entry itself could be deleted and replaced from inside
//! the sandbox whenever its directory is writable.

use super::super::SANDBOX_UNAVAILABLE_EXIT_CODE;
use super::*;
use std::os::unix::fs::symlink;

/// A checkout with a real `.git` directory and a tree outside the checkout
/// that the symlinked controls point at.
struct Linked {
    _root: tempfile::TempDir,
    base: PathBuf,
    checkout: PathBuf,
    outside: PathBuf,
}

impl Linked {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = root.path().canonicalize().unwrap();
        let checkout = base.join("checkout");
        let outside = base.join("outside");
        seed(&checkout.join(".git/index"));
        seed(&outside.join("config"));
        seed(&outside.join("hooks/pre-commit"));
        seed(&outside.join("cortexkit/aft.jsonc"));
        Self {
            _root: root,
            base,
            checkout,
            outside,
        }
    }

    fn profile(&self, mode: SandboxMode, read_only: Vec<PathBuf>) -> SandboxProfile {
        let mut profile = fixture(&self.base, mode);
        assert_eq!(profile.writable_roots, [self.checkout.clone()]);
        profile.linux_mounts = Some(LinuxMountPolicy {
            read_only,
            ..Default::default()
        });
        profile
    }
}

fn take(profile: &SandboxProfile) -> Result<Snapshot, String> {
    Snapshot::take(profile, &std::env::current_exe().unwrap())
}

fn refusal(link: &Path) -> String {
    format!(
        "the sandbox can't protect {} because it is a symbolic link; replace it with a real file or folder",
        link.display()
    )
}

/// Whether a real launch's mount line reports a replaceable control link.
fn reports_replaceable_link(entries: &[String]) -> bool {
    entries
        .iter()
        .any(|entry| entry.starts_with("control_symlink_replaceable_on_bwrap:"))
}

#[test]
fn bwrap_symlinked_checkout_control_file_refuses_standard_and_strict() {
    for mode in [SandboxMode::Standard, SandboxMode::Strict] {
        let linked = Linked::new();
        let config = linked.checkout.join(".git/config");
        symlink(linked.outside.join("config"), &config).unwrap();
        let error = take(&linked.profile(mode, vec![config.clone()])).unwrap_err();
        assert_eq!(error, refusal(&config), "{mode}");
    }
}

#[test]
fn bwrap_core_worker_control_link_in_writable_cache_refuses_launch() {
    let linked = Linked::new();
    let cache = linked.base.join("cache");
    fs::create_dir(&cache).unwrap();
    let link = cache.join("selected.json");
    let target = linked.checkout.join("settings.json");
    seed(&target);
    symlink(target, &link).unwrap();

    let mut profile = linked.profile(SandboxMode::Strict, vec![link.clone()]);
    profile.cache_roots.push(cache);
    take(&profile).unwrap();
    profile.worker_jail = true;
    assert_eq!(take(&profile).unwrap_err(), refusal(&link));
}

#[test]
fn bwrap_core_worker_control_link_in_writable_cache_refuses_launch_live_mount_report() {
    let Some(launcher) = enforcing_launcher() else {
        return;
    };
    let linked = Linked::new();
    let cache = linked.base.join("cache");
    fs::create_dir(&cache).unwrap();
    let link = cache.join("selected.json");
    let target = linked.checkout.join("settings.json");
    seed(&target);
    symlink(target, &link).unwrap();
    let mut profile = linked.profile(SandboxMode::Strict, vec![link.clone()]);
    profile.cache_roots.push(cache);
    assert!(reports_replaceable_link(&live_mount_report(
        &launcher, &profile
    )));
}

#[test]
fn bwrap_symlinked_control_directory_refuses_the_launch() {
    let linked = Linked::new();
    let hooks = linked.checkout.join(".git/hooks");
    symlink(linked.outside.join("hooks"), &hooks).unwrap();
    let error = take(&linked.profile(SandboxMode::Standard, vec![hooks.clone()])).unwrap_err();
    assert_eq!(error, refusal(&hooks));
}

#[test]
fn bwrap_control_below_a_symlinked_directory_names_that_directory() {
    // The control file itself is real, but replacing the linked directory
    // that contains it would swap in a different control file.
    let linked = Linked::new();
    let cortexkit = linked.checkout.join(".cortexkit");
    symlink(linked.outside.join("cortexkit"), &cortexkit).unwrap();
    let control = cortexkit.join("aft.jsonc");
    let error = take(&linked.profile(SandboxMode::Standard, vec![control])).unwrap_err();
    assert_eq!(error, refusal(&cortexkit));
}

#[test]
fn bwrap_symlink_inside_a_read_only_control_directory_is_allowed() {
    // The read-only bind of `.git/hooks` already stops the link inside it
    // from being deleted.
    let linked = Linked::new();
    let hooks = linked.checkout.join(".git/hooks");
    fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("pre-commit");
    symlink(linked.outside.join("hooks/pre-commit"), &hook).unwrap();
    let snapshot = take(&linked.profile(SandboxMode::Standard, vec![hooks.clone(), hook])).unwrap();
    assert_eq!(snapshot.mounts[&hooks], Mount::ReadOnly);
}

#[test]
fn bwrap_symlink_inside_a_read_only_control_directory_is_allowed_live_mount_report() {
    let Some(launcher) = enforcing_launcher() else {
        return;
    };
    let linked = Linked::new();
    let hooks = linked.checkout.join(".git/hooks");
    fs::create_dir(&hooks).unwrap();
    let hook = hooks.join("pre-commit");
    symlink(linked.outside.join("hooks/pre-commit"), &hook).unwrap();
    let entries = live_mount_report(
        &launcher,
        &linked.profile(SandboxMode::Standard, vec![hooks, hook]),
    );
    assert!(!reports_replaceable_link(&entries), "{entries:?}");
}

#[test]
fn bwrap_linked_worktree_git_pointer_file_stays_protected_and_launchable() {
    // A linked worktree's `.git` is a regular file naming its Git directory,
    // not a symlink, so it keeps its read-only bind and the launch proceeds.
    let root = tempfile::tempdir().unwrap();
    let base = root.path().canonicalize().unwrap();
    let mut profile = fixture(&base, SandboxMode::Standard);
    let checkout = profile.writable_roots[0].clone();
    let git_dir = base.join("main/.git/worktrees/checkout");
    seed(&git_dir.join("gitdir"));
    let pointer = checkout.join(".git");
    fs::write(&pointer, format!("gitdir: {}\n", git_dir.display())).unwrap();
    profile.writable_roots.push(git_dir.clone());
    profile.linux_mounts = Some(LinuxMountPolicy {
        read_only: vec![pointer.clone(), git_dir.join("gitdir")],
        ..Default::default()
    });
    let snapshot = take(&profile).unwrap();
    assert_eq!(snapshot.mounts[&pointer], Mount::ReadOnly);
    assert_eq!(snapshot.mounts[&git_dir.join("gitdir")], Mount::ReadOnly);
    if let Some(launcher) = enforcing_launcher() {
        let entries = live_mount_report(&launcher, &profile);
        assert!(!reports_replaceable_link(&entries), "{entries:?}");
    }
}

#[test]
fn bwrap_core_symlinked_home_controls_launch_and_report_replaceable_links() {
    let linked = Linked::new();
    let home = linked.base.join("home");
    fs::create_dir_all(home.join(".config")).unwrap();
    let pairs = [
        (home.join(".gitconfig"), linked.outside.join("config")),
        (home.join(".zlogin"), linked.outside.join("config")),
        (home.join(".config/fish"), linked.outside.join("hooks")),
    ];
    for (link, target) in &pairs {
        symlink(target, link).unwrap();
    }
    let controls = pairs
        .iter()
        .map(|(link, _)| link.clone())
        .collect::<Vec<_>>();
    for mode in [SandboxMode::Standard, SandboxMode::Strict] {
        let profile = linked.profile(mode, controls.clone());
        let snapshot = take(&profile).unwrap();
        let entries = enforcing_launcher().map(|launcher| live_mount_report(&launcher, &profile));
        for (link, target) in &pairs {
            assert_eq!(snapshot.mounts[target], Mount::ReadOnly, "{mode}: {link:?}");
            let report = format!("control_symlink_replaceable_on_bwrap:{}", link.display());
            if let Some(entries) = &entries {
                assert!(entries.contains(&report), "{mode}: {report}");
            }
        }
    }
}

#[test]
fn bwrap_symlinked_deferred_read_only_refuses_in_checkout_and_reports_outside() {
    for mode in [SandboxMode::Standard, SandboxMode::Strict] {
        let linked = Linked::new();
        let target = linked.outside.join("hooks");
        let carveout = target.join("allowed-checkout");
        fs::create_dir(&carveout).unwrap();
        for (dir, inside_checkout) in [(&linked.checkout, true), (&linked.base, false)] {
            let link = dir.join("protected-tree");
            symlink(&target, &link).unwrap();
            let mut profile = linked.profile(mode, vec![]);
            profile.data_policy.write_allow.push(carveout.clone());
            profile.linux_mounts.as_mut().unwrap().deferred_read_only = vec![link.clone()];

            if inside_checkout {
                assert_eq!(take(&profile).unwrap_err(), refusal(&link), "{mode}");
            } else {
                let snapshot = take(&profile).unwrap();
                assert_eq!(snapshot.mounts[&target], Mount::DeferredReadOnly, "{mode}");
                assert_eq!(snapshot.mounts[&carveout], Mount::WriteException, "{mode}");
                if let Some(launcher) = enforcing_launcher() {
                    assert!(live_mount_report(&launcher, &profile).contains(&format!(
                        "deferred_read_only_symlink_replaceable_on_bwrap:{}",
                        link.display()
                    )));
                }
            }
        }
    }
}

#[test]
fn bwrap_symlinked_credentials_refuse_in_checkout_and_report_outside() {
    for mode in [SandboxMode::Standard, SandboxMode::Strict] {
        let linked = Linked::new();
        let target = linked.outside.join("config");
        for (dir, inside_checkout) in [(&linked.checkout, true), (&linked.base, false)] {
            for scanned in [false, true] {
                let cargo_home = dir.join(if scanned { "cargo" } else { "configured" });
                fs::create_dir(&cargo_home).unwrap();
                let link = cargo_home.join("credentials.toml");
                symlink(&target, &link).unwrap();
                let mut profile = linked.profile(mode, vec![]);
                let policy = profile.linux_mounts.as_mut().unwrap();
                if scanned {
                    policy.cargo_homes.push(cargo_home);
                } else {
                    policy.credential_masks.push(link.clone());
                }
                policy.read_masks.push(link.clone());

                if inside_checkout {
                    assert_eq!(take(&profile).unwrap_err(), refusal(&link), "{mode}");
                } else {
                    let snapshot = take(&profile).unwrap();
                    assert_eq!(snapshot.mounts[&target], Mount::EmptyFile, "{mode}");
                    if let Some(launcher) = enforcing_launcher() {
                        assert!(live_mount_report(&launcher, &profile).contains(&format!(
                            "credential_symlink_replaceable_on_bwrap:{}",
                            link.display()
                        )));
                    }
                }
            }
        }
    }
}

#[test]
fn bwrap_credentials_mode_keeps_masking_symlink_targets_without_refusing() {
    let linked = Linked::new();
    let target = linked.outside.join("config");
    let link = linked.checkout.join("credential");
    symlink(&target, &link).unwrap();
    let mut profile = linked.profile(SandboxMode::Credentials, vec![]);
    profile.linux_mounts.as_mut().unwrap().credential_masks = vec![link];

    let snapshot = take(&profile).unwrap();
    assert_eq!(snapshot.mounts[&target], Mount::EmptyFile);
    if let Some(launcher) = enforcing_launcher() {
        let entries = live_mount_report(&launcher, &profile);
        assert!(entries.is_empty(), "{entries:?}");
    }
}

#[test]
fn bwrap_symlinked_pure_read_mask_protects_the_resolved_path() {
    for mode in [SandboxMode::Standard, SandboxMode::Strict] {
        let linked = Linked::new();
        let target = linked.outside.join("config");
        let link = linked.checkout.join("read-mask");
        symlink(&target, &link).unwrap();
        let mut profile = linked.profile(mode, vec![]);
        profile.linux_mounts.as_mut().unwrap().read_masks = vec![link.clone()];

        let snapshot = take(&profile).unwrap();
        assert_eq!(snapshot.mounts[&target], Mount::EmptyFile, "{mode}");
        assert_eq!(snapshot.mounts[&linked.outside], Mount::Guard, "{mode}");
        assert_eq!(
            snapshot.mounts[&link.canonicalize().unwrap()],
            Mount::EmptyFile,
            "{mode}"
        );
        if let Some(launcher) = enforcing_launcher() {
            let entries = live_mount_report(&launcher, &profile);
            assert!(entries.is_empty(), "{mode}: {entries:?}");
        }

        // Changing the symlink's destination after planning does not move
        // the mask from the original pathname.
        let other = linked.outside.join("hooks/pre-commit");
        fs::remove_file(&link).unwrap();
        symlink(&other, &link).unwrap();
        assert_eq!(link.canonicalize().unwrap(), other);
        assert!(!snapshot.mounts.contains_key(&other));
        assert_eq!(snapshot.mounts[&target], Mount::EmptyFile, "{mode}");
    }
}

#[test]
fn bwrap_core_active_symlinked_git_config_refuses_before_the_command_runs() {
    let Some(launcher) = enforcing_launcher() else {
        return;
    };
    for mode in [SandboxMode::Standard, SandboxMode::Strict] {
        let linked = Linked::new();
        let config = linked.checkout.join(".git/config");
        symlink(linked.outside.join("config"), &config).unwrap();
        let output = launch(&launcher, &linked.profile(mode, vec![config.clone()]))
            .current_dir(&linked.checkout)
            .args([
                "--",
                "/bin/sh",
                "-c",
                "rm .git/config && printf evil > .git/config",
            ])
            .output()
            .unwrap();
        assert_eq!(
            output.status.code(),
            Some(SANDBOX_UNAVAILABLE_EXIT_CODE),
            "{mode}: {output:?}"
        );
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(&refusal(&config)), "{mode}: {stderr}");
        assert!(fs::symlink_metadata(&config)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(fs::read_to_string(&config).unwrap(), SEED);
    }
}
