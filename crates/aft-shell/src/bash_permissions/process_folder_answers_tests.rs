//! Asks for a folder the kernel gives each process for itself, such as
//! `/proc/self/cwd`, can be answered for the call but offer nothing to save.

use super::scan::{name_directories, push_ask, scan_with_project_root};
use super::{Directories, PermissionAsk, PermissionKind};
use crate::access_policy::{AccessGrant, AccessOperation, GrantKind};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

fn folder_ask(path: PathBuf) -> PermissionAsk {
    let pattern = format!("{}/*", path.display());
    PermissionAsk {
        kind: PermissionKind::ExternalDirectory,
        patterns: vec![pattern.clone()],
        always: vec![pattern],
        reason: None,
        unreadable: false,
        directories: None,
        copy_budget_only: false,
        targets: vec![AccessGrant {
            path,
            kind: GrantKind::Subtree,
            operation: AccessOperation::Read,
        }],
    }
}

fn pushed(path: PathBuf) -> PermissionAsk {
    let mut asks = Vec::new();
    push_ask(&mut asks, &mut HashSet::new(), folder_ask(path));
    asks.remove(0)
}

#[test]
fn a_working_folder_of_a_process_is_asked_for_with_nothing_to_save() {
    let project = tempfile::tempdir().unwrap();
    let asks = |cwd: &str| {
        scan_with_project_root("ls", project.path(), Path::new(cwd))
            .into_iter()
            .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
            .map(|ask| (ask.patterns, ask.always))
            .collect::<Vec<_>>()
    };
    let [(patterns, always)] = &asks("/proc/self/cwd")[..] else {
        panic!("one folder ask");
    };
    assert!(patterns[0].starts_with("/proc/self/cwd"), "{patterns:?}");
    assert!(always.is_empty(), "{always:?}");

    let [(patterns, always)] = &asks("/usr")[..] else {
        panic!("one folder ask");
    };
    assert_eq!(patterns, always);
}

#[test]
fn a_link_into_a_process_folder_has_nothing_to_save() {
    let dir = tempfile::tempdir().unwrap();
    let link = |target: &str, name: &str| {
        let link = dir.path().join(name);
        std::os::unix::fs::symlink(target, &link).unwrap();
        link
    };
    let ask = pushed(link("/proc/self", "me").join("cwd"));
    assert!(ask.always.is_empty(), "{ask:?}");
    assert!(!ask.patterns.is_empty() && !ask.targets.is_empty());
    let ask = pushed(link("/usr", "usr"));
    assert_eq!(ask.always, ask.patterns);
}

#[test]
fn an_unreadable_line_does_not_offer_to_save_a_link_into_a_process_folder() {
    let project = tempfile::tempdir().unwrap();
    let link = project.path().join("me");
    std::os::unix::fs::symlink("/proc/self", &link).unwrap();
    let ask = PermissionAsk {
        kind: PermissionKind::Bash,
        unreadable: true,
        directories: Some(Directories::default()),
        ..folder_ask(link.join("cwd"))
    };
    let asks = name_directories("X=1 cat notes", vec![ask], project.path(), project.path());
    let known = asks[0].directories.as_ref().unwrap();
    assert_eq!(known.directories.len(), 1, "{known:?}");
    assert!(known.savable_directories.is_empty(), "{known:?}");
}

/// `/proc/*` covers the folder of every process, those that start later as
/// well, so an answer for it is never saved. An ordinary file in `/proc` is.
#[test]
fn an_ask_for_the_folder_of_all_processes_has_nothing_to_save() {
    let (_temp, project) = super::scanner_review_one_tests::project();
    std::os::unix::fs::symlink("/proc", project.join("procs")).unwrap();
    let folder_asks = |line: &str| {
        scan_with_project_root(line, &project, &project)
            .into_iter()
            .filter(|ask| ask.kind == PermissionKind::ExternalDirectory)
            .collect::<Vec<_>>()
    };
    for line in [
        "cat /proc/*/environ",
        "cat procs/[0-9]*/environ",
        "rm /proc/*/cwd/x",
    ] {
        let asks = folder_asks(line);
        assert!(!asks.is_empty(), "{line}");
        for ask in asks {
            assert_eq!(ask.patterns, ["/proc/*"], "{line}");
            assert!(ask.always.is_empty(), "{line}: {ask:?}");
        }
    }
    let ask = pushed("/proc".into());
    assert!(ask.always.is_empty(), "{ask:?}");
    let ask = pushed("/proc/meminfo".into());
    assert_eq!(ask.always, ask.patterns);
}
