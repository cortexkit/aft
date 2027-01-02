use super::*;

fn find(lines: &[&str], can_ask: bool) -> Option<WindowsChangeRefusal> {
    WindowsChangeRefusal::find(
        &lines
            .iter()
            .map(|line| (*line).to_owned())
            .collect::<Vec<_>>(),
        can_ask,
        |path| {
            let home = "C:/Users/Example Person";
            path.get(..home.len())?
                .eq_ignore_ascii_case(home)
                .then_some(())?;
            let relative = path.get(home.len()..)?.strip_prefix('/')?;
            relative
                .to_ascii_lowercase()
                .starts_with("documents/")
                .then(|| format!("~/{relative}"))
        },
    )
}

#[test]
fn windows_changes_notice_names_distinct_protected_paths_and_uses_escape_only_if_offered() {
    let lines = [
        r"Remove-Item: Access to the path 'C:\Users\Example Person\Documents\a file.txt' is denied.",
        r"rm: cannot remove 'c:/users/example person/DOCUMENTS/A FILE.TXT': Permission denied",
        r"overwrite C:\Users\Example Person\Documents\second.txt: Access is denied. (os error 5)",
        r"Error: EPERM: operation not permitted, unlink 'C:\Users\Example Person\Project\ignored.txt'",
        r"PermissionError: [WinError 5] Access is denied: 'D:\Project\ignored.txt' -> 'c:\users\example person\Documents\third.txt'",
    ];
    let expected = "AFT's sandbox keeps commands from changing files outside the project: ~/Documents/a file.txt (and 2 more).";
    assert_eq!(find(&lines, false).unwrap().notice(), expected);
    assert_eq!(
        find(&lines, true).unwrap().notice(),
        format!("{expected} The delete and move tools ask the person, or run the command with escape_sandbox."),
    );
}

#[test]
fn windows_changes_needs_both_a_denial_diagnostic_and_a_protected_path() {
    for line in [
        "Access is denied.",
        r"Cannot find path 'C:\Users\Example Person\Documents\a.txt' because it does not exist.",
        r"Access to the path 'C:\Users\Example Person\Project\a.txt' is denied.",
        r"Access to the path 'C:\Users\Example Person\Documents2\a.txt' is denied.",
        r"Access to the path 'C:\Users\Example Person\Documents\..\Project\a.txt' is denied.",
        r"Writing to C:\Users\Example Person\Documents\a.txt succeeded.",
    ] {
        assert!(find(&[line], true).is_none(), "{line}");
    }
    assert!(find(&[], true).is_none());
}

#[test]
fn windows_changes_accepts_paths_as_printed_by_runtime_errors() {
    let lines = [
        r"PermissionError: [Errno 13] Permission denied: 'C:\\Users\\Example Person\\Documents\\a file.txt'",
    ];
    assert_eq!(find(&lines, false).unwrap().first, "~/Documents/a file.txt");
    assert_eq!(
        windows_path(r"\\?\UNC\server\share\folder\file"),
        Some("//server/share/folder/file".to_owned())
    );
    assert_eq!(
        windows_path(r"\\?\C:\Users\Pat\a file"),
        Some("C:/Users/Pat/a file".to_owned())
    );
    assert_eq!(windows_path(r"Documents\relative.txt"), None);
}

#[cfg(windows)]
#[test]
fn windows_changes_uses_the_mxc_profiles_explicit_writable_paths() {
    use crate::sandbox_profile::SandboxProfile;
    let fixture = tempfile::tempdir().unwrap();
    let home = fixture.path().canonicalize().unwrap();
    let project = home.join("Project");
    let cache = home.join(".tool/cache");
    let approved = home.join("Documents/Approved");
    for path in [&project, &cache, &approved] {
        std::fs::create_dir_all(path).unwrap();
    }
    let mut profile = SandboxProfile::build(
        vec![project.clone(), approved.clone()],
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        Vec::new(),
        vec![cache.clone()],
        fixture.path().to_path_buf(),
    )
    .unwrap();
    assert!(AtLaunch::from_profile(&profile).is_none());
    profile.windows_change_homes.push(home.clone());
    let scope = AtLaunch::from_profile(&profile).unwrap();
    let evidence =
        |path: &std::path::Path| format!("Access to the path '{}' is denied.", path.display());
    for path in [&project, &cache, &approved] {
        assert!(scope.find(&[evidence(&path.join("a.txt"))], true).is_none());
    }
    let refusal = scope
        .find(&[evidence(&home.join("Documents/a.txt"))], false)
        .unwrap();
    assert_eq!(refusal.first, "~/Documents/a.txt");
    let launch = serde_json::to_value(profile).unwrap();
    assert!(launch.get("windows_change_homes").is_none());
}
