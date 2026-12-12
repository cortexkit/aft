use super::{asks, assert_unreadable, WindowsShell};

#[test]
fn stop_parsing_region_is_unreadable() {
    assert_unreadable(&[
        "git --% status --short",
        "git --%",
        "argvcmd --% first second",
        "git --% status; git status",
        "git status --% | git status",
    ]);
}

#[test]
fn native_launcher_options_and_dynamic_arguments_are_unreadable() {
    assert_unreadable(&[
        "git -c 'fixture.unknown=value' status",
        "git -c 'alias.fixture=!<invalid-fixture>' status",
        "git -c core.fsmonitor=fixture-nonexistent status",
        "git -c core.pager=fixture-nonexistent -p log",
        "$a = 'status'; git $a --short",
        "'status' | ForEach-Object { git $_ --short }",
        "git @fixture",
        "git @('status', '--short')",
        "git (Write-Output status)",
        "tar -I fixture-nonexistent -xf a.tar",
        "rg --pre fixture-nonexistent pattern",
        "npx fixture-nonexistent",
        "env git status",
        "xargs git status",
        "nix-shell --version",
        "fixture-native $variable",
    ]);
}

#[test]
fn literal_argv_and_modeled_cmdlet_arguments_remain_readable() {
    let root = tempfile::tempdir().unwrap();
    for source in [
        "git -c 'color.ui=never' status",
        "git.exe status --short",
        "Get-Content $file",
        "Write-Output '--%' '' '$Host'",
    ] {
        let actual = asks(source, root.path(), WindowsShell::Pwsh);
        assert!(
            matches!(actual.as_slice(), [ask] if !ask.unreadable),
            "{source}: {actual:?}"
        );
    }
}

#[test]
fn engine_objects_and_member_or_index_writes_are_unreadable() {
    assert_unreadable(&[
        "$ExecutionContext.InvokeCommand.PreCommandLookupAction = $null; git status",
        "$ExecutionContext.InvokeCommand.PostCommandLookupAction = $null; git status",
        "$ExecutionContext.InvokeCommand.CommandNotFoundAction = $null; git status",
        "$ExecutionContext.SessionState.InvokeCommand.PreCommandLookupAction = $null; git status",
        "$ic = $ExecutionContext.InvokeCommand; git status",
        "Write-Output ${global:exECUTionContext}",
        "Write-Output \"$Host\"",
        "Write-Output @\"\n$Host\n\"@",
        "$obj.Thing = 1; git status",
        "$obj.'Thing' += 1; git status",
        "$obj.$name = 1; git status",
        "$obj.Thing++; git status",
        "$obj[0] = 1; git status",
        "(Get-Item './fixture.txt').IsReadOnly = $true; git status",
    ]);
}

#[test]
fn unmodeled_preference_and_variable_cmdlet_writes_are_unreadable() {
    assert_unreadable(&[
        "$PSDefaultParameterValues['New-Item:ItemType'] = 'File'; New-Item fixture.txt",
        "$PSDefaultParameterValues.'New-Item:ItemType' = 'File'; New-Item fixture.txt",
        "$PSDefaultParameterValues = @{'New-Item:ItemType'='File'}; New-Item fixture.txt",
        "${global:PSDefaultParameterValues} = @{}; git status",
        "Set-Variable PSDefaultParameterValues @{}; git status",
        "New-Variable -Name PSDefaultParameterValues -Value @{}; git status",
        "Clear-Variable PSDefaultParameterValues; git status",
        "Remove-Variable PSDefaultParameterValues; git status",
        "sv PSDefaultParameterValues @{}; git status",
        "nv PSDefaultParameterValues @{}; git status",
        "set PSDefaultParameterValues @{}; git status",
        "@{} | Tee-Object -Variable PSDefaultParameterValues; git status",
        "$PSModuleAutoloadingPreference = 'None'; git status",
    ]);
}

#[test]
fn literal_block_invocation_does_not_discard_arguments() {
    assert_unreadable(&[
        "& { git @args } status --short",
        ". { git @args } status --short",
        "& { git $args } status --short",
        "& { param($a, $b) git $a $b } status --short",
        "& { Write-Output fixture } extra-argument",
    ]);
}

#[test]
fn review_regression_native_embedded_quotes_are_unreadable() {
    assert_unreadable(&[
        r#"rg.exe '"--pre=x.exe"' pattern"#,
        r#"rg.com '"--pre=x.exe"' pattern"#,
        r#"& '.\rg.exe' '"--pre=x.exe"' pattern"#,
        r#"fixture.exe 'say "hi"'"#,
        r#"fixture.exe 'backslash\"--pre=x.exe"'"#,
    ]);

    // The surrounding quotes are PowerShell syntax, not embedded argv quotes.
    let root = tempfile::tempdir().unwrap();
    for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
        let actual = asks(r#"fixture.exe "plain value""#, root.path(), shell);
        assert!(
            matches!(actual.as_slice(), [ask] if !ask.unreadable),
            "{actual:?}"
        );
    }
}

#[test]
fn review_five_native_trailing_backslashes_are_unreadable() {
    assert_unreadable(&[
        r"rg 'a b\' 'c --pre=calc.exe'",
        r"git log --grep 'a b\' 'c --output=../x'",
        "fixture.exe 'a\tb\\'",
    ]);

    // Without whitespace, Windows PowerShell 5.1 does not add a closing quote for the slash to escape.
    let root = tempfile::tempdir().unwrap();
    for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
        let actual = asks(r"fixture.exe 'plain\'", root.path(), shell);
        assert!(
            matches!(actual.as_slice(), [ask] if !ask.unreadable),
            "{actual:?}"
        );
    }
}

#[test]
fn review_five_native_parameter_token_splits_are_unreadable() {
    assert_unreadable(&[
        "fixture -a[0]",
        "git log -S[x]",
        "fixture -a,b",
        "rg -e,x .",
    ]);

    let root = tempfile::tempdir().unwrap();
    for source in ["fixture '-a[0]'", "fixture '-a,b'", "fixture -x:a[0]"] {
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
fn review_six_unicode_native_parameters_are_unreadable() {
    assert_unreadable(&[
        "fixture -é[0]",
        "fixture -É,rest",
        "fixture -λ.value",
        "fixture –p[0]",
        "fixture —p,rest",
        "fixture ―p.value",
    ]);
}

#[test]
fn native_empty_arguments_and_argument_mode_changes_are_unreadable() {
    assert_unreadable(&[
        "git '' status --short",
        "git.exe '' status --short",
        "argvcmd '' first second",
        "npm.cmd \"\" --version",
        "git.exe --% status --short",
        "$PSNativeCommandArgumentPassing = 'Legacy'; git status",
        "$PSNativeCommandArgumentPassing = 'Legacy'; git '' status --short",
    ]);
}

#[test]
fn unmodeled_type_conversions_and_constructors_are_unreadable() {
    assert_unreadable(&[
        "[IO.StreamWriter]'./fixture.txt' | Out-Null; git status",
        "$w = [IO.StreamWriter]'./fixture.txt'; git status",
        "'./fixture.txt' -as [IO.StreamWriter] | Out-Null; git status",
        "'fixture' -as $type | Out-Null; git status",
        "Write-Output ([IO.StreamWriter]'./fixture.txt').BaseStream.Length",
        "New-Object IO.StreamWriter './fixture.txt' | Out-Null",
        "new-object -TypeName IO.StreamWriter './fixture.txt'",
        "[IO.StreamWriter] $w",
    ]);
}

#[test]
fn home_location_function_invalidates_relative_write_targets() {
    assert_unreadable(&[
        "cd~; Set-Content f.txt x",
        "cd~; Set-Content fixture-cdtilde.txt x; Get-ChildItem -Name $HOME",
        "& 'CD~'; Write-Output fixture > f.txt",
    ]);
}

#[test]
fn commands_with_unmodeled_write_targets_are_unreadable() {
    assert_unreadable(&[
        "Start-Transcript -Path './transcript.txt'; git status; Stop-Transcript",
        "Compress-Archive -Path ./tracked.txt -DestinationPath './a.zip'",
        "Export-Alias -Path './alias.txt'",
        "epal './alias.txt'",
        "Set-ItemProperty -Path './fixture.txt' -Name IsReadOnly -Value $true",
        "Expand-Archive x.zip -DestinationPath './fixture-dir'",
        "Invoke-WebRequest https://example.invalid -OutFile './fixture.txt'",
    ]);
}

#[test]
fn explicit_executable_extensions_keep_both_name_candidates() {
    // `.cmd` and `.bat` targets are unreadable since cmd.exe re-parses their
    // arguments; other explicit extensions still report the bare name.
    let root = tempfile::tempdir().unwrap();
    for (spelled, bare) in [
        ("npm.ps1 --version", "npm --version"),
        ("git.exe status --short", "git status --short"),
        (r"& '.\NpM.ExE' --version", "npm --version"),
    ] {
        for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
            let actual = asks(spelled, root.path(), shell);
            assert!(
                matches!(actual.as_slice(), [ask] if !ask.unreadable
                    && ask.patterns.iter().any(|pattern| pattern == spelled)
                    && ask.patterns.iter().any(|pattern| pattern == bare)),
                "{spelled} should also report {bare}: {actual:?}"
            );
        }
    }
}

#[test]
fn unmodeled_loaders_and_process_launchers_are_unreadable() {
    assert_unreadable(&[
        "Invoke-CimMethod -ClassName FixtureClass -MethodName FixtureMethod",
        "Invoke-WmiMethod -Class FixtureClass -Name FixtureMethod",
        "icim -ClassName FixtureClass -MethodName FixtureMethod",
        "Add-PSSnapin x",
        "Update-TypeData -AppendPath ./t.ps1xml",
        "Update-FormatData -AppendPath ./t.ps1xml",
        "pwsh-preview -c {}",
        "dotnet './fixture.dll' -c {}",
        "conhost.exe cmd /c rem fixture",
    ]);
    let root = tempfile::tempdir().unwrap();
    let actual = asks("asnp x", root.path(), WindowsShell::Powershell);
    assert!(matches!(actual.as_slice(), [ask] if ask.unreadable && ask.patterns == ["*"]));
}
