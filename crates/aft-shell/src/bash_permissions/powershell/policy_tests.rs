use std::path::Path;

use super::{paths, scan};
use crate::{
    bash_permissions::{
        executable_case::ExecutableNames,
        scan::{scan_in_launch_shell, windows_launch_syntax, LaunchSyntax},
        PermissionAsk,
    },
    windows_shell::WindowsShell,
};

fn asks(line: &str, cwd: &Path, shell: WindowsShell) -> Vec<PermissionAsk> {
    let plan = [shell, WindowsShell::Cmd];
    scan_in_launch_shell(
        line,
        cwd,
        cwd,
        None,
        windows_launch_syntax(&plan),
        ExecutableNames::WINDOWS,
        None,
    )
}

#[test]
fn powershell_windows_variants_choose_the_reader_and_keep_cmd_unreadable() {
    let root = tempfile::tempdir().unwrap();
    let source = "wRiTe-OuTpUt 'test string'";
    for (shell, legacy) in [
        (WindowsShell::Pwsh, false),
        (WindowsShell::Powershell, true),
    ] {
        let paths = [shell.clone(), WindowsShell::Cmd];
        assert_eq!(
            windows_launch_syntax(&paths),
            Some(LaunchSyntax::PowerShell { legacy })
        );
        let asks = asks(source, root.path(), shell);
        assert_eq!(asks.len(), 1);
        assert!(!asks[0].unreadable);
        for pattern in [
            source,
            "write-output 'test string'",
            "Write-Output 'test string'",
            "echo 'test string'",
            "write 'test string'",
        ] {
            assert!(
                asks[0].patterns.iter().any(|actual| actual == pattern),
                "missing {pattern}: {asks:?}"
            );
        }
    }
    assert!(asks(source, root.path(), WindowsShell::Cmd)[0].unreadable);
}

#[test]
fn powershell_aliases_expand_in_both_directions() {
    let root = tempfile::tempdir().unwrap();
    let source = "-LiteralPath marker.txt";
    for head in [
        "ReMoVe-ItEm",
        "rI",
        "rm",
        "DeL",
        "Microsoft.PowerShell.Management\\Remove-Item",
    ] {
        let line = format!("{head} {source}");
        let asks = asks(&line, root.path(), WindowsShell::Pwsh);
        assert_eq!(asks.len(), 1, "{line}: {asks:?}");
        assert!(!asks[0].unreadable, "{line}: {asks:?}");
        for candidate in [
            "Remove-Item",
            "remove-item",
            "del",
            "erase",
            "rd",
            "ri",
            "rm",
            "rmdir",
        ] {
            assert!(
                asks[0].patterns.contains(&format!("{candidate} {source}")),
                "{line}: {asks:?}"
            );
        }
    }
    let legacy = asks("sc demo.txt hello", root.path(), WindowsShell::Powershell);
    let modern = asks("sc demo.txt hello", root.path(), WindowsShell::Pwsh);
    assert!(legacy[0]
        .patterns
        .contains(&"Set-Content demo.txt hello".to_owned()));
    assert!(!modern[0]
        .patterns
        .contains(&"Set-Content demo.txt hello".to_owned()));
}

#[test]
fn powershell_dynamic_execution_is_unreadable_at_the_policy_boundary() {
    let root = tempfile::tempdir().unwrap();
    for source in [
        "iEx 'Write-Output fixture'",
        "Invoke-Expression 'Write-Output fixture'",
        "Microsoft.PowerShell.Utility\\Invoke-Expression 'Write-Output fixture'",
        "& $tool fixture",
        ". \"$tool\" fixture",
        "& (Get-Command Find-Item) fixture",
        "[scriptblock]::Create('Write-Output fixture')",
        "$ExecutionContext.InvokeCommand.InvokeScript('Write-Output fixture')",
        "Add-Type -TypeDefinition 'fixture'",
        "pwsh -c 'Write-Output fixture'",
        "powershell.exe -Command $script",
        "pwsh -File fixture.ps1",
        "Write-Output 'Write-Output fixture' | pwsh -NoProfile",
        "Write-Output 'echo fixture' | cmd.exe",
        "icm -f fixture.ps1",
        "Invoke-Command -ScriptBlock $script",
        "Start-Job -FilePath fixture.ps1",
        "Start-ThreadJob $script",
        "start pwsh '-c Write-Output fixture'",
        "Start-Process -FilePath cmd.exe -ArgumentList '/c echo fixture'",
        "sal w Write-Output",
        "New-Alias w Write-Output",
        "si -LiteralPath 'alias:w' Write-Output",
        "Write-Output ok > $file",
        "Set-Content $file fixture",
        "Set-Location $destination",
        "Set-Location -",
        "Push-Location sub; Set-Content rel.txt fixture",
    ] {
        let asks = asks(source, root.path(), WindowsShell::Pwsh);
        assert!(
            matches!(asks.as_slice(), [ask] if ask.unreadable && ask.patterns == ["*"]),
            "{source}: {asks:?}"
        );
    }
    for flag in ["e", "ec", "en", "enc", "enco", "encodedc", "encodedcommand"] {
        let source = format!("pwsh -{flag} Zg==");
        let asks = asks(&source, root.path(), WindowsShell::Pwsh);
        assert!(
            matches!(asks.as_slice(), [ask] if ask.unreadable),
            "{source}: {asks:?}"
        );
    }
    for source in [
        "& 'Write-Output' fixture",
        "& { Write-Output fixture }",
        "pwsh -NoProfile -Command { Write-Output fixture }",
        "Invoke-Command -ScriptBlock { Write-Output fixture }",
        "Start-Job { Write-Output fixture }",
        "Start-ThreadJob -ScriptBlock { Write-Output fixture }",
    ] {
        let asks = asks(source, root.path(), WindowsShell::Pwsh);
        assert!(asks.iter().all(|ask| !ask.unreadable), "{source}: {asks:?}");
        assert!(
            asks.iter()
                .any(|ask| ask.patterns.contains(&"Write-Output fixture".to_owned())),
            "{source}: {asks:?}"
        );
    }
}

#[test]
fn powershell_redirects_and_cmdlet_operands_keep_write_targets() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().canonicalize().unwrap();
    for (source, head, expected) in [
        (
            "Write-Output x 2>> 'two words.txt' > $null",
            "Write-Output",
            vec!["two words.txt"],
        ),
        ("'x' > out.txt", "x", vec!["out.txt"]),
        (
            "Set-Content -LiteralPath '[file].txt' -Value x",
            "Set-Content",
            vec!["[file].txt"],
        ),
        (
            "Move-Item -Path:from.txt -Destination:to.txt",
            "Move-Item",
            vec!["to.txt", "from.txt"],
        ),
        (
            "Rename-Item -Path folder/from.txt -NewName to.txt",
            "Rename-Item",
            vec!["folder/to.txt", "folder/from.txt"],
        ),
        (
            "New-Item folder -Name file.txt -ItemType File",
            "New-Item",
            vec!["folder/file.txt", "folder"],
        ),
        ("Tee-Object -Variable MyOutput", "Tee-Object", vec![]),
        ("Tee-Object -FilePath to.txt", "Tee-Object", vec!["to.txt"]),
        ("Set-Location -LiteralPath sub", "Set-Location", vec!["sub"]),
    ] {
        let parsed = scan(source).unwrap().remove(0).into_text().unwrap();
        let actual = paths::targets(&parsed, head, Some(&cwd), Some(&cwd)).expect(source);
        let expected: Vec<_> = expected.into_iter().map(|name| cwd.join(name)).collect();
        assert_eq!(actual, expected, "{source}");
    }
}

#[cfg(windows)]
#[test]
fn powershell_native_pwsh_runs_only_after_fixture_policy_allows() {
    use crate::{bash_background::BashShell, windows_shell};

    #[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
    enum Decision {
        Allow,
        Ask,
        Deny,
    }

    let pwsh = which::which("pwsh.exe").expect("native gate requires pwsh.exe on PATH");
    let candidates = windows_shell::bash_tool_candidates_with(BashShell::Bash, || {
        vec![WindowsShell::Pwsh, WindowsShell::Cmd]
    });
    let shell = &candidates[0];
    let fixture = tempfile::tempdir().unwrap();
    let cwd = fixture.path();
    let marker = cwd.join("marker.txt");
    std::fs::write(&marker, "fixture").unwrap();
    let mut launches = 0;
    let mut run = |source| {
        let asks = scan_in_launch_shell(
            source,
            cwd,
            cwd,
            None,
            windows_launch_syntax(&candidates),
            ExecutableNames::WINDOWS,
            None,
        );
        let decide = |ask: &PermissionAsk| {
            if ask.unreadable {
                return Decision::Ask;
            }
            ask.patterns
                .iter()
                .map(|pattern| {
                    if pattern.starts_with("ri ") {
                        Decision::Deny
                    } else {
                        Decision::Allow
                    }
                })
                .max()
                .unwrap_or(Decision::Allow)
        };
        let decision = asks.iter().map(decide).max().unwrap_or(Decision::Allow);
        let output = (decision == Decision::Allow).then(|| {
            launches += 1;
            std::process::Command::new(&pwsh)
                .args(shell.args(source))
                .current_dir(cwd)
                .output()
                .unwrap()
        });
        (decision, output)
    };
    let (decision, output) = run("Remove-Item -LiteralPath marker.txt");
    assert_eq!(decision, Decision::Deny);
    assert!(output.is_none() && marker.is_file());

    let (decision, output) = run("wRiTe-OuTpUt 'aft-pwsh-permission-fixture'");
    assert_eq!(decision, Decision::Allow);
    let output = output.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&output.stdout).trim(),
        "aft-pwsh-permission-fixture"
    );

    let (decision, output) = run("iex 'Write-Output fixture'");
    assert_eq!(decision, Decision::Ask);
    assert!(output.is_none());
    assert_eq!(launches, 1);
}
