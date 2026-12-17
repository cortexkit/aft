use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{scan_in_launch_shell, windows_launch_syntax, ExecutableNames, WindowsShell};
use crate::{
    access_policy::{
        directory_scope::with_directory_scope_probe_answer, AccessOperation, GrantKind,
    },
    bash_permissions::{
        indirect::ShellSyntax, scan::scan_with_syntax, PermissionAsk, PermissionKind,
    },
};

const PROBE_TIMEOUT: Result<bool, &'static str> = Err("directory probe timed out");

fn fixture() -> (tempfile::TempDir, PathBuf) {
    let scratch = std::env::current_dir().unwrap().join("target");
    fs::create_dir_all(&scratch).unwrap();
    let fixture = tempfile::tempdir_in(scratch).unwrap();
    let project = fixture.path().canonicalize().unwrap().join("project");
    fs::create_dir(&project).unwrap();
    fs::create_dir(project.join("../outside")).unwrap();
    (fixture, project)
}

fn powershell_asks(
    source: &str,
    project: &Path,
    shell: WindowsShell,
    exempt: Option<&dyn Fn(&Path) -> bool>,
) -> Vec<PermissionAsk> {
    scan_in_launch_shell(
        source,
        project,
        project,
        exempt,
        windows_launch_syntax(&[shell]),
        ExecutableNames::WINDOWS,
        None,
        false,
    )
}

fn bash_path_ask(source: &str, project: &Path) -> PermissionAsk {
    scan_with_syntax(source, project, project, None, ShellSyntax::Bash)
        .into_iter()
        .find(|ask| ask.kind == PermissionKind::ExternalDirectory)
        .unwrap_or_else(|| panic!("Bash fixture should name an external path: {source}"))
}

fn assert_parity(project: &Path, cases: &[(&str, &str)], answer: Result<bool, &'static str>) {
    for (source, bash) in cases {
        let expected = with_directory_scope_probe_answer(answer, || bash_path_ask(bash, project));
        for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
            let actual = with_directory_scope_probe_answer(answer, || {
                powershell_asks(source, project, shell, None)
            });
            let [path, command] = actual.as_slice() else {
                panic!("{source}: expected an external ask and a command ask, got {actual:?}");
            };
            assert_eq!(path.kind, PermissionKind::ExternalDirectory, "{source}");
            assert_eq!(path.targets, expected.targets, "{source}");
            assert_eq!(path.patterns, expected.patterns, "{source}");
            assert_eq!(path.always, expected.always, "{source}");
            assert_eq!(command.kind, PermissionKind::Bash, "{source}");
            assert!(!command.unreadable, "{source}: {actual:?}");
            assert_eq!(&command.patterns[0], source);
        }
    }
}

#[test]
fn native_file_operands_ask_like_bash() {
    let (_fixture, project) = fixture();
    assert_parity(
        &project,
        &[
            ("touch ../outside/x.txt", "touch ../outside/x.txt"),
            ("chmod 777 ../outside/x.txt", "chmod 777 ../outside/x.txt"),
            (
                "./RM.exe -f '-option/../../outside/skip.txt' ../outside/x.txt",
                "rm -f -option/../../outside/skip.txt ../outside/x.txt",
            ),
        ],
        Ok(true),
    );
}

#[test]
fn missing_windows_drive_target_has_plain_spelling() {
    assert_eq!(
        crate::windows_path::non_verbatim_path_text(r"\\?\D:\a\fixture\outside\missing.txt")
            .as_deref(),
        Some(r"D:\a\fixture\outside\missing.txt")
    );
}

#[test]
fn reader_cmdlet_operands_ask_like_bash_cat() {
    let (_fixture, project) = fixture();
    assert_parity(
        &project,
        &[
            (
                "Get-Content ../outside/secret.txt",
                "cat ../outside/secret.txt",
            ),
            (
                "Select-String -Path ../outside/secret.txt SECRET",
                "cat ../outside/secret.txt",
            ),
            (
                "Get-Item ../outside/secret.txt",
                "cat ../outside/secret.txt",
            ),
            ("Get-ChildItem ../outside", "cat ../outside"),
            (
                "Test-Path ../outside/secret.txt",
                "cat ../outside/secret.txt",
            ),
            (
                "Resolve-Path ../outside/secret.txt",
                "cat ../outside/secret.txt",
            ),
            (
                "Select-String -LiteralPath ../outside/secret.txt SECRET",
                "cat ../outside/secret.txt",
            ),
            ("cat ../outside/secret.txt", "cat ../outside/secret.txt"),
            (
                "./cat.exe ../outside/secret.txt",
                "cat ../outside/secret.txt",
            ),
            ("type ../outside/secret.txt", "cat ../outside/secret.txt"),
            ("gc ../outside/secret.txt", "cat ../outside/secret.txt"),
            ("ls ../outside", "cat ../outside"),
            ("dir ../outside", "cat ../outside"),
            ("gci ../outside", "cat ../outside"),
        ],
        Ok(true),
    );
}

#[test]
fn existing_targets_and_new_write_paths_ask_like_bash() {
    let cases = [
        (
            "touch ../outside/existing.txt",
            "touch ../outside/existing.txt",
        ),
        (
            "Get-Content ../outside/existing.txt",
            "cat ../outside/existing.txt",
        ),
        (
            "Set-Content ../outside/new.txt fixture",
            "touch ../outside/new.txt",
        ),
        (
            "Write-Output fixture > ../outside/redirect.txt",
            "echo fixture > ../outside/redirect.txt",
        ),
    ];
    for answer in [PROBE_TIMEOUT, Ok(true)] {
        // Use a fresh directory so a cached answer cannot hide the other case.
        let (_fixture, project) = fixture();
        fs::write(project.join("../outside/existing.txt"), b"fixture").unwrap();
        assert_parity(&project, &cases, answer);
    }
}

#[test]
fn directory_probe_timeout_then_success_changes_offer_not_target() {
    let (_fixture, project) = fixture();
    fs::write(project.join("../outside/existing.txt"), b"fixture").unwrap();
    let source = "touch ../outside/existing.txt";

    let bash = with_directory_scope_probe_answer(PROBE_TIMEOUT, || bash_path_ask(source, &project));
    let powershell = with_directory_scope_probe_answer(Ok(true), || {
        powershell_asks(source, &project, WindowsShell::Pwsh, None)
    });
    let [path, _] = powershell.as_slice() else {
        panic!("expected a PowerShell path ask and command ask: {powershell:?}");
    };
    assert_eq!(path.kind, PermissionKind::ExternalDirectory);
    assert_eq!(path.targets, bash.targets);
    let [target] = bash.targets.as_slice() else {
        panic!("expected one Bash target: {bash:?}");
    };
    assert!(target.path.ends_with("outside/existing.txt"));
    assert_eq!(target.kind, GrantKind::File);
    assert_eq!(target.operation, AccessOperation::Write);
    assert_eq!(bash.patterns, [target.path.to_string_lossy().into_owned()]);
    assert_eq!(
        path.patterns,
        [format!("{}/*", target.path.parent().unwrap().display())]
    );
    assert_eq!(bash.always, bash.patterns);
    assert_eq!(path.always, path.patterns);
}

#[test]
fn read_exemption_does_not_cover_writes_or_other_files() {
    let (_fixture, project) = fixture();
    let outside = project.parent().unwrap().join("outside");
    let owned = outside.join("owned.txt");
    let other = outside.join("other.txt");
    let literal = outside.join("[item].txt");
    for path in [&owned, &other, &literal] {
        fs::write(path, b"fixture").unwrap();
    }
    let exempt = |path: &Path| path == owned;
    let cases = [
        ("Get-Content ../outside/owned.txt", None),
        ("./cat.exe ../outside/owned.txt", None),
        ("Get-Item ../outside/other.txt", Some(&other)),
        (
            "Get-Content -Path ../outside/owned.txt,../outside/other.txt",
            Some(&other),
        ),
        (
            "Select-String -InputObject ../outside/other.txt -Pattern fixture",
            None,
        ),
        (
            "Select-String -LiteralPath '../outside/[item].txt' SECRET",
            Some(&literal),
        ),
        ("touch ../outside/owned.txt", Some(&owned)),
        (
            "Get-Content ../outside/owned.txt > ../outside/owned.txt",
            Some(&owned),
        ),
    ];
    for (source, expected) in cases {
        let asks = powershell_asks(source, &project, WindowsShell::Pwsh, Some(&exempt));
        let paths: Vec<_> = asks
            .iter()
            .flat_map(|ask| &ask.targets)
            .map(|grant| &grant.path)
            .collect();
        assert_eq!(
            paths,
            expected.into_iter().collect::<Vec<_>>(),
            "{source}: {asks:?}"
        );
        assert!(
            asks.iter()
                .any(|ask| ask.kind == PermissionKind::Bash && !ask.unreadable),
            "{source}: {asks:?}"
        );
    }
}

#[test]
fn resolve_path_uses_its_explicit_base_for_relative_operands() {
    let (_fixture, project) = fixture();
    let outside = project.parent().unwrap().join("outside");
    let other = outside.join("other.txt");
    fs::write(&other, b"fixture").unwrap();
    let asks = powershell_asks(
        "Resolve-Path -RelativeBasePath ../outside -LiteralPath other.txt",
        &project,
        WindowsShell::Pwsh,
        None,
    );
    let paths: Vec<_> = asks
        .iter()
        .flat_map(|ask| &ask.targets)
        .map(|grant| &grant.path)
        .collect();
    assert_eq!(paths, [&other, &outside], "{asks:?}");
}
