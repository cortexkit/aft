use super::add_mxc_worker_controls;
use crate::config::SandboxMode;
use crate::sandbox_profile::SandboxProfile;
use std::fs;
use std::path::{Path, PathBuf};

fn profile(
    root: &Path,
    write_roots: &[PathBuf],
    mode: SandboxMode,
    worker: bool,
) -> SandboxProfile {
    let temp = root.join("temp");
    fs::create_dir_all(&temp).unwrap();
    let mut profile = SandboxProfile::build(
        write_roots.to_vec(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        temp,
    )
    .unwrap();
    profile.mode = mode;
    profile.worker_jail = worker;
    profile
}

#[test]
fn mxc_worker_project_controls_protect_existing_and_absent_paths_only_for_workers() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().canonicalize().unwrap();
    let project = base.join("project");
    let approved = base.join("approved");
    let roots = [project.clone(), approved.clone()];
    for root in &roots {
        fs::create_dir(root).unwrap();
        fs::write(root.join(".mcp.json"), "{}").unwrap();
    }
    for mode in [SandboxMode::Standard, SandboxMode::Strict] {
        for worker in [true, false] {
            let mut profile = profile(&base, &roots, mode, worker);
            add_mxc_worker_controls(&mut profile, &roots).unwrap();
            for root in &roots {
                for name in [".mcp.json", ".vscode", ".claude/settings.json"] {
                    let path = root.join(name);
                    assert_eq!(
                        profile.write_deny.contains(&path),
                        worker,
                        "{mode}: {path:?}"
                    );
                    assert!(!profile.read_deny.contains(&path));
                }
                assert!(!profile.write_deny.contains(root));
            }
        }
    }
}

#[test]
fn mxc_worker_project_controls_cover_linked_directories_and_nested_targets() {
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().canonicalize().unwrap();
    let project = base.join("project");
    let approved = base.join("approved");
    let control = project.join(".vscode");
    let settings = approved.join("settings");
    let profiles = approved.join("profiles");
    for dir in [&control, &settings, &profiles] {
        fs::create_dir_all(dir).unwrap();
    }
    link_dir(&profiles, &control.join("profiles"));
    link_dir(&settings, &profiles.join("current"));

    let roots = [project, approved];
    let mut profile = profile(&base, &roots, SandboxMode::Strict, true);
    add_mxc_worker_controls(&mut profile, &roots).unwrap();
    for path in [
        control.join("profiles"),
        profiles.join("current"),
        profiles,
        settings,
    ] {
        assert!(
            profile.write_deny.iter().any(|deny| {
                aft_base::policy_path::contains_resolved(&path, deny)
                    && aft_base::policy_path::contains_resolved(deny, &path)
            }),
            "missing MXC write deny for {path:?}"
        );
    }
}

#[cfg(unix)]
fn link_dir(target: &Path, link: &Path) {
    std::os::unix::fs::symlink(target, link).unwrap();
}

#[cfg(windows)]
fn link_dir(target: &Path, link: &Path) {
    use aft_base::windows_path::normalize_windows_path;
    let output = std::process::Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/j"])
        .arg(normalize_windows_path(link))
        .arg(normalize_windows_path(target))
        .output()
        .unwrap();
    assert!(output.status.success(), "mklink failed: {output:?}");
}
