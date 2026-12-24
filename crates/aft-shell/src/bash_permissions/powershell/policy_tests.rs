use std::path::Path;

use super::{aliases, paths, scan};
mod external_paths;
mod review_three;
mod review_two;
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
        false,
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
fn unreadable_lines_of_windows_shells_have_no_directories_field() {
    let root = tempfile::tempdir().unwrap();
    let source = "Get-Content -LiteralPath '/usr/aft-out'; Invoke-Expression 'Write-Output x'";
    for shell in [
        WindowsShell::Pwsh,
        WindowsShell::Powershell,
        WindowsShell::Cmd,
    ] {
        let asks = asks(source, root.path(), shell);
        assert!(asks.iter().any(|ask| ask.unreadable), "{asks:?}");
        for ask in &asks {
            let json = serde_json::to_value(ask).unwrap();
            assert!(json.get("directories").is_none(), "{json}");
        }
    }
}

#[test]
fn powershell_git_status_names_the_command_instead_of_a_wildcard() {
    let root = tempfile::tempdir().unwrap();
    let source = "git --git-dir=missing-repository status";
    for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
        let asks = asks(source, root.path(), shell);
        let [ask] = asks.as_slice() else {
            panic!("expected one Bash ask, got {asks:?}");
        };
        assert_eq!(ask.kind, crate::bash_permissions::PermissionKind::Bash);
        assert!(!ask.unreadable, "{ask:?}");
        assert_eq!(ask.patterns, [source, "git status"]);
        assert_eq!(
            ask.always,
            ["git status *", "git --git-dir=missing-repository status *"]
        );
    }
}

#[test]
fn powershell_git_options_before_the_subcommand_do_not_hide_it() {
    let root = tempfile::tempdir().unwrap();
    let asks = asks(
        "git.exe -C 'sub dir' reset --hard",
        root.path(),
        WindowsShell::Pwsh,
    );
    let [ask] = asks.as_slice() else {
        panic!("expected one Bash ask, got {asks:?}");
    };
    for pattern in ["git reset --hard", "git.exe reset --hard"] {
        assert!(ask.patterns.iter().any(|p| p == pattern), "{ask:?}");
    }
    assert!(ask.always.contains(&"git reset *".to_owned()), "{ask:?}");
    assert!(
        ask.always
            .contains(&"git.exe -C 'sub dir' reset *".to_owned()),
        "{ask:?}"
    );
    // No saved answer covers all subcommands.
    assert!(
        ask.always.iter().all(|always| always.contains(" reset ")),
        "{ask:?}"
    );
}

#[test]
fn powershell_aliases_expand_in_both_directions() {
    let root = tempfile::tempdir().unwrap();
    let source = "-LiteralPath marker.txt";
    for head in ["ReMoVe-ItEm", "rI", "rm", "DeL"] {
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
fn review_five_shipped_module_commands_are_unreadable() {
    let root = tempfile::tempdir().unwrap();
    for (alias, cmdlet) in [
        ("gcim", "Get-CimInstance"),
        ("scim", "Set-CimInstance"),
        ("ncim", "New-CimInstance"),
        ("rcim", "Remove-CimInstance"),
        ("icim", "Invoke-CimMethod"),
        ("gcai", "Get-CimAssociatedInstance"),
        ("rcie", "Register-CimIndicationEvent"),
        ("ncms", "New-CimSession"),
        ("rcms", "Remove-CimSession"),
        ("gcms", "Get-CimSession"),
        ("ncso", "New-CimSessionOption"),
        ("gcls", "Get-CimClass"),
        ("gcb", "Get-Clipboard"),
        ("gin", "Get-ComputerInfo"),
        ("gtz", "Get-TimeZone"),
        ("scb", "Set-Clipboard"),
        ("stz", "Set-TimeZone"),
        ("fhx", "Format-Hex"),
        ("inmo", "Install-Module"),
        ("fimo", "Find-Module"),
        ("upmo", "Update-Module"),
        ("pumo", "Publish-Module"),
        ("fdres", "Find-PSResource"),
        ("gres", "Get-InstalledPSResource"),
        ("isres", "Install-PSResource"),
        ("pbres", "Publish-PSResource"),
        ("svres", "Save-PSResource"),
        ("udres", "Update-PSResource"),
        ("usres", "Uninstall-PSResource"),
        ("Apply-WindowsUnattend", "Apply-WindowsUnattend"),
    ] {
        let source = format!("{alias} fixture");
        for (shell, legacy) in [
            (WindowsShell::Pwsh, false),
            (WindowsShell::Powershell, true),
        ] {
            assert_eq!(aliases::canonical(alias, legacy), cmdlet);
            let actual = asks(&source, root.path(), shell);
            assert!(
                matches!(actual.as_slice(), [ask] if ask.unreadable && ask.patterns == ["*"]),
                "{source}: {actual:?}"
            );
        }
    }

    // Hyphenated native program names must not become cmdlets by shape alone.
    for source in [
        "docker-compose --version",
        "clang-format --version",
        "git-lfs version",
    ] {
        for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
            let actual = asks(source, root.path(), shell);
            assert!(
                matches!(actual.as_slice(), [ask] if !ask.unreadable),
                "{source}: {actual:?}"
            );
        }
    }
}

#[test]
fn review_six_legacy_utility_alias_is_unreadable() {
    let root = tempfile::tempdir().unwrap();
    for (shell, legacy) in [
        (WindowsShell::Pwsh, false),
        (WindowsShell::Powershell, true),
    ] {
        assert_eq!(aliases::canonical("CFS", legacy), "ConvertFrom-String");
        let actual = asks("CFS fixture", root.path(), shell);
        assert!(
            matches!(actual.as_slice(), [ask] if ask.unreadable && ask.patterns == ["*"]),
            "{actual:?}"
        );
    }
}

#[test]
fn review_six_gres_targets_installed_psresource() {
    let root = tempfile::tempdir().unwrap();
    for (shell, legacy) in [
        (WindowsShell::Pwsh, false),
        (WindowsShell::Powershell, true),
    ] {
        for alias in ["gres", "Get-PSResource"] {
            assert_eq!(aliases::canonical(alias, legacy), "Get-InstalledPSResource");
            let actual = asks(&format!("{alias} fixture"), root.path(), shell.clone());
            assert!(
                matches!(actual.as_slice(), [ask] if ask.unreadable && ask.patterns == ["*"]),
                "{alias}: {actual:?}"
            );
        }
    }
}

#[test]
fn powershell_transfers_require_a_standalone_command() {
    let root = tempfile::tempdir().unwrap();
    for transfer in [
        "mv original replacement",
        "Rename-Item original replacement",
        "Copy-Item -Recurse original replacement",
    ] {
        let single = asks(transfer, root.path(), WindowsShell::Pwsh);
        assert!(
            matches!(single.as_slice(), [ask] if !ask.unreadable && ask.patterns[0] == transfer),
            "{transfer}: {single:?}"
        );
        for line in [
            format!("{transfer}; Write-Output fixture"),
            format!("{transfer} > transcript.txt"),
        ] {
            let actual = asks(&line, root.path(), WindowsShell::Pwsh);
            assert!(
                matches!(actual.as_slice(), [ask] if ask.unreadable && ask.patterns == ["*"]),
                "{line}: {actual:?}"
            );
        }
    }
}

#[test]
fn review_regression_child_shells_require_no_profile() {
    let root = tempfile::tempdir().unwrap();
    for (source, shell) in [
        (
            "pwsh -Command { Set-Content victim.txt x }",
            WindowsShell::Pwsh,
        ),
        (
            "pwsh -NoLogo -NonInteractive -Command { Set-Content victim.txt x }",
            WindowsShell::Pwsh,
        ),
        (
            "pwsh.com -c { Set-Content victim.txt x }",
            WindowsShell::Pwsh,
        ),
        (
            "powershell -Command { Set-Content victim.txt x }",
            WindowsShell::Powershell,
        ),
        (
            "powershell.exe -NoLogo -Command { Set-Content victim.txt x }",
            WindowsShell::Powershell,
        ),
    ] {
        let actual = asks(source, root.path(), shell);
        assert!(
            matches!(actual.as_slice(), [ask] if ask.unreadable && ask.patterns == ["*"]),
            "{source}: {actual:?}"
        );
    }

    // Other launch forms and child shells stay unreadable even with NoProfile.
    assert_unreadable(&[
        "pwsh -NoProfile -File fixture.ps1",
        "pwsh -NoProfile -EncodedCommand Zg==",
        "pwsh -NoProfile -Command $script",
        "pwsh -NoProfile -Command { Write-Output fixture } extra",
        "pwsh-preview -NoProfile -Command { Write-Output fixture }",
        "powershell_ise -NoProfile -Command { Write-Output fixture }",
        "cmd.exe /c Write-Output fixture",
        "bash.exe -c 'Write-Output fixture'",
        "wsl.exe -e sh -c 'Write-Output fixture'",
    ]);
}

#[test]
fn powershell_child_command_blocks_require_the_same_edition() {
    let root = tempfile::tempdir().unwrap();
    for (name, same_edition, other_edition) in [
        ("powershell", WindowsShell::Powershell, WindowsShell::Pwsh),
        (
            "PowerShell.exe",
            WindowsShell::Powershell,
            WindowsShell::Pwsh,
        ),
        ("pwsh", WindowsShell::Pwsh, WindowsShell::Powershell),
        ("pwsh.exe", WindowsShell::Pwsh, WindowsShell::Powershell),
    ] {
        let line = format!("{name} -NoProfile -Command {{ Write-Output fixture }}");
        let same = asks(&line, root.path(), same_edition);
        assert!(same.iter().all(|ask| !ask.unreadable), "{line}: {same:?}");
        assert!(
            same.iter()
                .any(|ask| ask.patterns.contains(&"Write-Output fixture".to_owned())),
            "{line}: {same:?}"
        );
        let other = asks(&line, root.path(), other_edition);
        assert!(
            matches!(other.as_slice(), [ask] if ask.unreadable && ask.patterns == ["*"]),
            "{line}: {other:?}"
        );
    }
}

fn assert_unreadable(sources: &[&str]) {
    let root = tempfile::tempdir().unwrap();
    let mut readable = Vec::new();
    for &source in sources {
        for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
            let actual = asks(source, root.path(), shell);
            if !matches!(actual.as_slice(), [ask] if ask.unreadable && ask.patterns == ["*"]) {
                readable.push(source);
                break;
            }
        }
    }
    assert!(
        readable.is_empty(),
        "expected an unreadable ask: {readable:?}"
    );
}

#[test]
fn powershell_foreach_object_only_reads_literal_script_blocks() {
    assert_unreadable(&[
        "'fixture' | % ToUpper",
        "'fixture' | foreach 'ToUpper'",
        "'fixture' | ForEach-Object -MemberName Length",
        "'fixture' | ForEach-Object -Mem Length",
        "'fixture' | ForEach-Object -MemberName:Length",
        "'fixture' | ForEach-Object -ArgumentList 1 -MemberName Substring",
        "'fixture' | ForEach-Object -Process $block",
        "'fixture' | % { Write-Output fixture } ToUpper",
        "'fixture' | % @{ Process = { Write-Output fixture } }",
    ]);

    let root = tempfile::tempdir().unwrap();
    for source in [
        "1 | % { Write-Output fixture }",
        "1 | foreach -Process { Write-Output fixture }",
        "1 | ForEach-Object -B {} -Proc { Write-Output fixture } -En {}",
        "1 | % -Parallel { Write-Output fixture }",
    ] {
        let actual = asks(source, root.path(), WindowsShell::Pwsh);
        assert!(
            actual.iter().all(|ask| !ask.unreadable),
            "{source}: {actual:?}"
        );
        assert!(
            actual
                .iter()
                .any(|ask| ask.patterns.iter().any(|p| p == "Write-Output fixture")),
            "{source}: {actual:?}"
        );
    }
}

#[test]
fn review_five_configuration_definitions_are_unreadable() {
    assert_unreadable(&[
        "configuration git {}; git status",
        "Configuration git { }; git status",
    ]);
}

#[test]
fn powershell_provider_writes_and_command_definitions_are_unreadable() {
    assert_unreadable(&[
        "$Function:ReadFixture = { 'fixture' }",
        "${function:Read-Fixture} = { 'fixture' }",
        "$alias:ReadFixture = 'Write-Output'",
        "${Alias:Read-Fixture} = 'Write-Output'",
        "$variable:fixture = 'fixture'",
        "[string]$variable:fixture += 'fixture'",
        "$local:fixture,${variable:other} = 1,2",
        "Write-Output \"$( $variable:fixture = 1 )\"",
        "Set-Item -Path function:Read-Fixture -Value { 'fixture' }",
        "Set-Item alias:Read-Fixture Write-Output",
        "New-Item -Path function:Read-Fixture -Value { 'fixture' }",
        "New-Item -Path alias:Read-Fixture -Value Write-Output",
        "function Read-Fixture { 'fixture' }; Read-Fixture",
        "filter Format-Fixture { 'fixture' }; Format-Fixture",
    ]);
}

#[test]
fn powershell_only_recognizes_allowlisted_environment_assignments() {
    assert_unreadable(&[
        "$env:PATH = $env:PATH",
        "${eNv:PaTh} = ''",
        "$env:PATHEXT = $env:PATHEXT",
        "$env:GIT_EXTERNAL_DIFF = ''",
        "$env:NODE_OPTIONS = ''",
        "$env:custom_fixture_name = ''",
        "$env:custom_fixture_name ??= ''",
        "$env:custom_fixture_name++",
        "++${env:custom_fixture_name}",
        "Write-Output @\"\n$( $env:custom_fixture_name = '' )\n\"@",
        "[Environment]::SetEnvironmentVariable('TEST_FIXTURE', 'fixture')",
        "Set-Item env:TEST_FIXTURE fixture",
    ]);

    let root = tempfile::tempdir().unwrap();
    for source in [
        "$env:NO_COLOR = '1'; Write-Output fixture",
        "${eNv:No_cOloR} += '1'; Write-Output fixture",
        "$env:FORCE_COLOR = '1'; Write-Output fixture",
        "$fixture = $env:PATH; Write-Output fixture",
        "Write-Output '$env:PATH = example'",
    ] {
        let actual = asks(source, root.path(), WindowsShell::Pwsh);
        assert!(
            actual.iter().all(|ask| !ask.unreadable),
            "{source}: {actual:?}"
        );
    }
}

#[test]
fn powershell_location_changes_never_guess_relative_write_targets() {
    assert_unreadable(&[
        "cd..; Set-Content fixture.txt y",
        r"cd\; Set-Content fixture.txt y",
        "D:; Set-Content fixture.txt y",
        "cd..; Write-Output fixture > fixture.txt",
        "Set-Location child; Set-Content fixture.txt y",
        "cd child; Set-Content fixture.txt y",
        "sl child; Set-Content fixture.txt y",
        "chdir child; Set-Content fixture.txt y",
        "Push-Location child; Set-Content fixture.txt y",
        "pushd child; Set-Content fixture.txt y",
        "[Environment]::CurrentDirectory = '.'; Set-Content fixture.txt y",
    ]);
}

#[test]
fn powershell_association_launchers_are_unreadable() {
    assert_unreadable(&[
        "Invoke-Item ./fixture.txt",
        "ii ./fixture.txt",
        r"Microsoft.PowerShell.Management\Invoke-Item ./fixture.txt",
        "Start-Process ./fixture.txt",
        "Start-Process ./fixture.exe -Verb Open",
    ]);
}

#[test]
fn powershell_module_and_assembly_loads_are_unreadable() {
    assert_unreadable(&[
        "Import-Module ./fixture.psm1",
        "ipmo Fixture",
        r"Microsoft.PowerShell.Core\Import-Module Fixture",
        "using module ./fixture.psm1; Write-Output fixture",
        "Using AsSeMbLy ./fixture.dll; Write-Output fixture",
        "using <# comment #> module ./fixture.psm1; Write-Output fixture",
        "#Requires -Modules Fixture\nWrite-Output fixture",
        "Add-Type -Path ./fixture.dll",
    ]);

    let root = tempfile::tempdir().unwrap();
    let source = "using namespace System; Write-Output fixture";
    let actual = asks(source, root.path(), WindowsShell::Pwsh);
    assert!(
        matches!(actual.as_slice(), [ask] if !ask.unreadable),
        "{source}: {actual:?}"
    );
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
            false,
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
