use super::add;
use crate::access_policy::AccessPolicy;
use crate::config::{Config, SandboxMode};
use aft_base::policy_path::contains_resolved;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "git {args:?}: {output:?}");
}

fn repository(root: &Path) {
    fs::create_dir(root).unwrap();
    git(root, &["init", "-q"]);
    git(root, &["config", "core.logAllRefUpdates", "true"]);
    git(
        root,
        &[
            "-c",
            "user.name=MXC test",
            "-c",
            "user.email=mxc@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "initial",
            "--allow-empty",
        ],
    );
}

fn compile(
    base: &Path,
    checkout: PathBuf,
    write_allow: Vec<PathBuf>,
) -> crate::sandbox_profile::SandboxProfile {
    let storage = base.join("storage");
    let temp = storage.join("temp");
    fs::create_dir_all(&temp).unwrap();
    let mut config = Config {
        project_root: Some(checkout.clone()),
        ..Config::default()
    };
    config.sandbox.write_allow = write_allow;
    let access = AccessPolicy::from_config(&config, &storage, vec![checkout], base);
    let mut profile = access.compile_shell(temp, Vec::new(), Vec::new()).unwrap();
    profile.worker_jail = true;
    profile.mode = SandboxMode::Standard;
    add(&mut profile, &access).unwrap();
    profile.canonicalize_for_launch().unwrap()
}

#[test]
fn mxc_profile_linked_worktree_keeps_its_git_grants_inside_the_main_checkout_deny() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path();
    let main = base.join("main");
    repository(&main);
    git(
        &main,
        &["worktree", "add", "-qb", "linked-branch", "../linked"],
    );
    git(
        &main,
        &["worktree", "add", "-qb", "other-branch", "../other"],
    );
    let linked = base.join("linked").canonicalize().unwrap();
    let other = base.join("other").canonicalize().unwrap();
    let main = main.canonicalize().unwrap();
    let common = main.join(".git");
    let own = common.join("worktrees/linked");
    let profile = compile(base, linked, Vec::new());

    assert!(profile.data_policy.deny.contains(&main));
    assert!(profile.read_deny.contains(&other));
    assert!(profile.write_deny.contains(&other));
    for path in [
        own.clone(),
        common.join("objects"),
        common.join("refs"),
        common.join("logs"),
    ] {
        assert!(profile.writable_roots.contains(&path), "{path:?}");
        assert!(profile.data_policy.write_allow.contains(&path), "{path:?}");
        assert!(profile.data_policy.read_allow.contains(&path), "{path:?}");
        assert!(
            profile
                .read_deny
                .iter()
                .chain(&profile.write_deny)
                .all(|deny| !contains_resolved(&path, deny)),
            "{path:?}"
        );
    }
    let lock = common.join("packed-refs.lock");
    assert!(!lock.exists());
    assert!(profile.writable_files.contains(&lock));
    assert!(profile.data_policy.write_allow.contains(&lock));
    for path in [
        common.join("config"),
        common.join("hooks"),
        own.join("gitdir"),
    ] {
        assert!(profile.write_deny.contains(&path), "{path:?}");
        assert!(!profile.data_policy.write_allow.contains(&path), "{path:?}");
    }
    for path in [
        main.join("source.txt"),
        common.join("worktrees/other/index"),
    ] {
        assert!(
            profile
                .data_policy
                .write_allow
                .iter()
                .all(|allow| !contains_resolved(&path, allow)),
            "{path:?}"
        );
        assert!(
            profile
                .data_policy
                .read_allow
                .iter()
                .all(|allow| !contains_resolved(&path, allow)),
            "{path:?}"
        );
    }
}

#[test]
fn mxc_profile_protects_absent_git_controls_in_project_and_approved_roots() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path();
    let project = base.join("project");
    let approved = base.join("approved");
    for root in [&project, &approved] {
        fs::create_dir(root).unwrap();
        assert!(!root.join(".git").exists());
    }
    let project = project.canonicalize().unwrap();
    let approved = approved.canonicalize().unwrap();
    let profile = compile(base, project.clone(), vec![approved.clone()]);

    let mut missing = Vec::new();
    for root in [project, approved] {
        assert!(profile.writable_roots.contains(&root), "{root:?}");
        for control in [
            ".git/config",
            ".git/config.worktree",
            ".git/hooks",
            ".git/info",
        ] {
            let path = root.join(control);
            if !profile.write_deny.contains(&path) {
                missing.push(path);
            }
        }
    }
    assert!(
        missing.is_empty(),
        "missing Git control denies: {missing:?}"
    );
}

#[test]
fn mxc_profile_scans_configured_write_folders_for_worker_and_git_controls() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path();
    let checkout = base.join("checkout");
    fs::create_dir(&checkout).unwrap();
    let external = base.join("external");
    repository(&external);
    git(
        &external,
        &[
            "worktree",
            "add",
            "-qb",
            "external-link",
            "../external-link",
        ],
    );
    let allowed = base.join("external-link/allowed");
    let hooks = allowed.join("custom-hooks");
    fs::create_dir_all(&hooks).unwrap();
    git(
        &external,
        &["config", "core.hooksPath", "allowed/custom-hooks"],
    );
    fs::write(allowed.join(".mcp.json"), "{}").unwrap();

    let profile = compile(
        base,
        checkout.canonicalize().unwrap(),
        vec![allowed.clone()],
    );
    let allowed = allowed.canonicalize().unwrap();
    let external = external.canonicalize().unwrap();
    assert!(profile.writable_roots.contains(&allowed));
    for control in [
        allowed.join(".mcp.json"),
        allowed.join(".vscode"),
        allowed.join(".cortexkit/aft.jsonc"),
        allowed.join(".git/config"),
        allowed.join(".git/hooks"),
        allowed.join("custom-hooks"),
        external.join(".git/hooks"),
    ] {
        assert!(profile.write_deny.contains(&control), "{control:?}");
    }
    let ordinary = allowed.join("source.txt");
    assert!(profile
        .read_deny
        .iter()
        .chain(&profile.write_deny)
        .all(|deny| !contains_resolved(&ordinary, deny)));
    assert!(profile
        .data_policy
        .deny
        .iter()
        .all(|deny| !contains_resolved(&ordinary, deny)));
    assert!(profile.data_policy.deny.contains(&external));
    assert!(profile
        .writable_roots
        .iter()
        .all(|root| !contains_resolved(root, &external)));
    assert!(profile.writable_files.is_empty());
}

#[test]
fn mxc_profile_denies_only_unapproved_sibling_worktrees() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path();
    let checkout = base.join("checkout");
    fs::create_dir(&checkout).unwrap();
    let checkout = checkout.canonicalize().unwrap();
    let external = base.join("external");
    repository(&external);
    for (branch, relative) in [("first", "../first"), ("second", "../second")] {
        git(&external, &["worktree", "add", "-qb", branch, relative]);
    }
    let first = base.join("first").canonicalize().unwrap();
    let second = base.join("second").canonicalize().unwrap();
    let external = external.canonicalize().unwrap();
    fs::write(first.join(".mcp.json"), "{}").unwrap();
    fs::write(second.join(".mcp.json"), "{}").unwrap();

    for approved in [vec![first.clone(), second.clone()], vec![first.clone()]] {
        let profile = compile(base, checkout.clone(), approved.clone());
        assert!(profile.data_policy.deny.contains(&external));
        for root in [&first, &second] {
            if approved.contains(root) {
                assert!(profile.writable_roots.contains(root), "{root:?}");
                let ordinary = root.join("source.txt");
                assert!(
                    profile
                        .read_deny
                        .iter()
                        .chain(&profile.write_deny)
                        .chain(&profile.data_policy.deny)
                        .all(|deny| !contains_resolved(&ordinary, deny)),
                    "approved worktree {root:?} is denied"
                );
                for control in [".mcp.json", ".vscode", ".cortexkit/aft.jsonc", ".git"] {
                    let path = root.join(control);
                    assert!(profile.write_deny.contains(&path), "{path:?}");
                }
            } else {
                assert!(!profile.writable_roots.contains(root), "{root:?}");
                assert!(profile.read_deny.contains(root), "{root:?}");
                assert!(profile.write_deny.contains(root), "{root:?}");
            }
        }
        assert!(profile.writable_files.is_empty());
    }
}
