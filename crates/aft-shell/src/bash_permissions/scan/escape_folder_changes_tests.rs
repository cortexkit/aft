//! A relative argument after a folder change names a path in the folder the
//! command reaches, not the one the line started in.

use super::*;
use crate::bash_permissions::path_resolution::same_path;
use crate::bash_permissions::scan::collect_powershell_escape_arguments;

struct Fixture {
    _dir: tempfile::TempDir,
    root: PathBuf,
    key: PathBuf,
}

fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    #[cfg(windows)]
    let root = crate::windows_path::normalize_windows_path(&root);
    std::fs::create_dir_all(root.join("sub/deeper")).unwrap();
    let key = root.join("sub").join("key");
    std::fs::write(&key, "fixture").unwrap();
    std::fs::write(root.join("README.md"), "fixture").unwrap();
    Fixture {
        _dir: dir,
        root,
        key,
    }
}

fn names(targets: &[AccessGrant], path: &Path) -> bool {
    // Windows resolution may return the `\\?\` spelling of a path.
    #[cfg(windows)]
    let spelled = |target: &AccessGrant| crate::windows_path::normalize_windows_path(&target.path);
    #[cfg(not(windows))]
    let spelled = |target: &AccessGrant| target.path.clone();
    targets
        .iter()
        .any(|target| same_path(&spelled(target), path))
}

#[cfg(unix)]
fn bash_targets(f: &Fixture, command: &str) -> Vec<AccessGrant> {
    use super::super::{scan_with_syntax, ShellSyntax};
    let (_, mut targets, written) = capture_escape_argument_check(|| {
        scan_with_syntax(command, &f.root, &f.root, None, ShellSyntax::Bash)
    });
    targets.extend(written);
    targets
}

fn powershell_targets(f: &Fixture, command: &str) -> Vec<AccessGrant> {
    let (_, mut targets, written) = capture_escape_argument_check(|| {
        collect_powershell_escape_arguments(command, &f.root, Some(&f.root))
    });
    targets.extend(written);
    targets
}

#[cfg(unix)]
#[test]
fn bash_escape_resolves_relative_arguments_after_a_folder_change() {
    let f = fixture();
    let mut missed = Vec::new();
    for command in [
        "cd sub; cat key",
        "cd sub && head key",
        "(cd sub; cat key)",
        "pushd sub; cat key",
        "cd sub/deeper; cd ..; cat key",
        "cd sub || exit 1; cat key",
        // After a change the check cannot follow, the folder before it is
        // still a place the next command may run in.
        "cd sub; cd \"$NEXT\"; cat key",
    ] {
        if !names(&bash_targets(&f, command), &f.key) {
            missed.push(command);
        }
    }
    assert!(
        missed.is_empty(),
        "the protected file was not checked: {missed:?}"
    );
}

#[test]
fn powershell_escape_resolves_relative_arguments_after_a_folder_change() {
    let f = fixture();
    let mut missed = Vec::new();
    for command in [
        "Set-Location sub; Get-Content key",
        "cd sub; gc key",
        "sl sub; Get-Content -Path key",
        "chdir sub; Get-Content key",
        "Set-Location -Path sub; Get-Content key",
        "Set-Location -LiteralPath sub; Get-Content -LiteralPath key",
        "Push-Location sub; Get-Content key",
        "pushd sub; Get-Content key",
        "Set-Location sub/deeper; Set-Location ..; Get-Content key",
        "Set-Location sub; Get-Content README.md, key",
        "Set-Location sub; head.exe key",
        // After a change the check cannot follow, the folder before it is
        // still a place the next command may run in.
        "Set-Location sub; Set-Location $next; Get-Content key",
        "Set-Location sub; Pop-Location; Get-Content key",
    ] {
        let targets = powershell_targets(&f, command);
        if !names(&targets, &f.key) {
            missed.push(format!("{command}: {targets:?}"));
        }
    }
    assert!(
        missed.is_empty(),
        "the protected file was not checked: {missed:?}"
    );
}

/// A folder the line may only guess at never contributes a path that does
/// not exist there, and a relative argument before any change stays in the
/// starting folder.
#[test]
fn powershell_escape_guessed_folders_add_only_existing_paths() {
    let f = fixture();
    let missing = f.root.join("sub").join("README.md");
    for command in [
        "Set-Location $next; Get-Content README.md",
        "Set-Location sub; Set-Location $next; Get-Content README.md",
        "Get-Content key; Set-Location sub",
    ] {
        let targets = powershell_targets(&f, command);
        assert!(!names(&targets, &missing), "{command}: {targets:?}");
        if command.starts_with("Get-Content key") {
            assert!(!names(&targets, &f.key), "{command}: {targets:?}");
        }
    }
}

/// Bash keeps every folder a shell may be in after a change, including the
/// one before a change that may fail, so only the ordering is checked here.
#[cfg(unix)]
#[test]
fn bash_escape_keeps_arguments_before_a_folder_change_in_the_starting_folder() {
    let f = fixture();
    let targets = bash_targets(&f, "cat key; cd sub");
    assert!(!names(&targets, &f.key), "{targets:?}");
}
