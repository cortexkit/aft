use super::*;

fn make(
    system: System,
    home: &Path,
    projects: &[PathBuf],
    writable: &[PathBuf],
    personal: &[PathBuf],
    env: impl Fn(&str) -> Option<OsString>,
) -> DeleteRule {
    DeleteRule::for_command(
        SandboxMode::Credentials,
        AccessDecision::Ask,
        system,
        Roots {
            home,
            projects,
            writable,
            personal,
        },
        env,
        |path| Some(path.to_path_buf()),
    )
    .unwrap()
}

#[test]
fn delete_rule_preserves_each_command_write_root_on_every_system() {
    let base = std::env::temp_dir().join("Invented Disks");
    let home = base.join("First Disk/Invented Person");
    let documents = home.join("Documents");
    let deep_project = documents.join("Work/Project With Spaces");
    let direct_project = home.join("Project");
    #[cfg(windows)]
    let other_disk = PathBuf::from(r"Z:\Other Disk\Project");
    #[cfg(not(windows))]
    let other_disk = base.join("Second Disk/Project");
    let checkout = home.join(".local/share/worktrees/checkout");
    let temp = home.join("Scratch/Task");
    let below = documents.join("Write Approved");
    let above = home.join("Change Approved");
    let protected_child = above.join("Pictures");
    let projects = [deep_project.clone(), direct_project, other_disk, checkout];
    let writable = [temp, below, above];
    for system in [System::Macos, System::Linux, System::Windows] {
        let rule = make(system, &home, &projects, &writable, &[], |_| None);
        for root in projects.iter().chain(&writable) {
            assert!(rule.allow.contains(root), "missing {}", root.display());
        }
        assert!(!rule.allow.contains(&documents));
        assert!(!rule.allow.contains(&protected_child));
        assert!(!rule.allow.contains(&home));
        assert_eq!(rule.hidden_in, [home.clone()]);
        assert!(rule.allow.contains(&home.join("Android/Sdk")));
        match system {
            System::Macos => {
                assert_eq!(rule.within, [home.clone(), PathBuf::from("/Volumes")]);
                assert!(rule.allow.contains(&home.join("Library")));
                assert_eq!(
                    rule.deny,
                    [
                        home.join("Library/Mobile Documents"),
                        home.join("Library/CloudStorage")
                    ]
                );
            }
            System::Linux => {
                assert_eq!(
                    rule.within,
                    [
                        home.clone(),
                        PathBuf::from("/media"),
                        PathBuf::from("/mnt"),
                        PathBuf::from("/run/media")
                    ]
                );
                assert!(rule.deny.is_empty());
            }
            System::Windows => {
                assert_eq!(rule.within, [home.clone()]);
                assert!(rule.allow.contains(&home.join("AppData")));
                assert!(rule.deny.is_empty());
            }
        }
    }
}

#[test]
fn delete_rule_allows_only_narrow_operator_tool_overrides() {
    let home = std::env::temp_dir().join("Invented Home");
    let projects = [home.join("Work/project")];
    let personal = [home.join("Redirected/Pictures")];
    let go = home.join("Go Work Area");
    let another_go = home.join("Another Go Work Area");
    let gopath = std::env::join_paths([&home, &go, &another_go, &home.join("Downloads")]).unwrap();
    for system in [System::Macos, System::Linux, System::Windows] {
        let rule = make(
            system,
            &home,
            &projects,
            &[],
            &personal,
            |name| match name {
                "GOPATH" => Some(gopath.clone()),
                "GOMODCACHE" => Some(home.join("Documents/Go").into()),
                "ANDROID_HOME" => Some(home.join("Work").into()),
                "CONDA_PREFIX" => Some(home.join("Redirected").into()),
                _ => None,
            },
        );
        assert!(rule.allow.contains(&go));
        assert!(rule.allow.contains(&another_go));
        assert!(!rule.allow.contains(&home.join("Downloads")));
        assert!(!rule.allow.contains(&home.join("Documents/Go")));
        assert!(!rule.allow.contains(&home.join("Work")));
        assert!(!rule.allow.contains(&home.join("Redirected")));

        let rule = make(system, &home, &projects, &[], &personal, |name| {
            (name == "GOPATH").then(|| home.clone().into())
        });
        assert!(!rule.allow.contains(&home));
    }
}

#[test]
fn delete_rule_checks_the_resolved_tool_folder() {
    let base = std::env::temp_dir().join("Invented Disks");
    let home = base.join("Home");
    let app = home.join("My Go");
    let outside = base.join("Elsewhere");
    let personal = home.join("Pictures");
    let real_app = home.join("Actual Go");
    for (resolved, allowed) in [(&outside, false), (&personal, false), (&real_app, true)] {
        let rule = DeleteRule::for_command(
            SandboxMode::Credentials,
            AccessDecision::Ask,
            System::Linux,
            Roots {
                home: &home,
                projects: &[],
                writable: &[],
                personal: &[],
            },
            |name| (name == "GOPATH").then(|| app.clone().into()),
            |path| {
                assert_eq!(path, app);
                Some(resolved.clone())
            },
        )
        .unwrap();
        assert_eq!(rule.allow.contains(resolved), allowed, "{resolved:?}");
    }
}

#[test]
fn delete_rule_keeps_cloud_paths_closed_to_tool_overrides() {
    let home = std::env::temp_dir().join("Invented Home");
    for (system, cloud) in [
        (System::Macos, home.join("Library/Mobile Documents")),
        (System::Macos, home.join("Library/CloudStorage")),
        (System::Windows, home.join("OneDrive - Invented Person")),
        (System::Windows, home.join("Redirected/Sync")),
    ] {
        let cache = cloud.join("Tool Cache");
        let rule = make(system, &home, &[], &[], &[], |name| match name {
            "CONDA_PREFIX" => Some(cache.clone().into()),
            "OneDriveCommercial" if cloud == home.join("Redirected/Sync") => {
                Some(cloud.clone().into())
            }
            _ => None,
        });
        assert!(!rule.allow.contains(&cache));
    }
}

#[test]
fn delete_rule_only_applies_to_balanced_without_outside_change_permission() {
    let home = std::env::temp_dir().join("Invented Home");
    for (mode, outside, active) in [
        (SandboxMode::Credentials, AccessDecision::Ask, true),
        (
            SandboxMode::Credentials,
            AccessDecision::Deny(aft_db::access_policy::AccessDenial::OutsideRoots),
            true,
        ),
        (SandboxMode::Credentials, AccessDecision::Allow, false),
        (SandboxMode::Strict, AccessDecision::Ask, false),
        (SandboxMode::Standard, AccessDecision::Ask, false),
        (SandboxMode::Off, AccessDecision::Ask, false),
    ] {
        let rule = DeleteRule::for_command(
            mode,
            outside,
            System::Linux,
            Roots {
                home: &home,
                projects: &[],
                writable: &[],
                personal: &[],
            },
            |_| None,
            |_| unreachable!(),
        );
        assert_eq!(rule.is_some(), active);
    }
}
