use super::{asks, assert_unreadable, paths, scan, WindowsShell};

fn assert_readable(sources: &[&str]) {
    let root = tempfile::tempdir().unwrap();
    for &source in sources {
        for shell in [WindowsShell::Pwsh, WindowsShell::Powershell] {
            let actual = asks(source, root.path(), shell.clone());
            assert!(
                !actual.is_empty() && actual.iter().all(|ask| !ask.unreadable),
                "{source} ({shell:?}): {actual:?}"
            );
        }
    }
}

#[test]
fn pipeline_input_cannot_bind_unmodeled_new_item_parameters() {
    // Review 3, R1: an upstream object chose -ItemType (and a hard link's
    // target) while the reader saw a plain New-Item.
    assert_unreadable(&[
        r#"ConvertFrom-Json '{"ItemType":"SymbolicLink"}' | New-Item -Path lnk -Value ../outside; Set-Content lnk/b2v.txt pwned"#,
        r#"ConvertFrom-Json '{"ItemType":"HardLink"}' | New-Item -Path h -Value ../outside/victim.txt; Set-Content h pwned-b4v"#,
        r#"ConvertFrom-Json '{"ItemType":"Junction"}' | New-Item -Path lnk -Value C:/outside; Set-Content lnk/b3v.txt pwned"#,
        // Path parameters that pipeline objects can bind by property name.
        "Get-Item tracked.txt | Set-Content out.txt",
        "Get-ChildItem *.txt | Remove-Item",
        "Get-ChildItem *.txt | Copy-Item -Destination out",
        "Get-Item tracked.txt | New-Item -Path out -ItemType File",
    ]);
    // An explicit -ItemType stops the pipeline from supplying it (pwsh 7.5.2
    // created a plain file), and a quoted string has no properties that
    // could bind a path by name.
    assert_readable(&[
        "'text' | Set-Content -Path out.txt",
        "'text' | Set-Content out.txt",
        "'text' | New-Item -Path out.txt -ItemType File",
        "'text' | Out-File out.txt",
        "Get-Content a.txt | Out-File -FilePath b.txt",
    ]);
}

#[test]
fn unlisted_cmdlets_are_unreadable() {
    // Review 3, R2 and R7: cmdlets that run a named command or write files
    // outside the path model.
    assert_unreadable(&[
        "Trace-Command -Name CommandDiscovery -Command denied-tool -ArgumentList via-trace",
        "Trace-Command -Name ParameterBinding -Command Get-Date -FilePath ../outside/trace.txt",
        "Clear-Item Env:R3_PROBE; Write-Output \"[$env:R3_PROBE]\"",
        "cli Env:R3_PROBE",
        "Unblock-File ../outside/victim.txt",
        "Protect-CmsMessage -To cn=fixture -Content fixture -OutFile ../outside/cms.txt",
        "Install-Module -Name fixture -Scope CurrentUser",
        // Verb-noun names from any module, and unlisted built-ins.
        "Get-FixtureThing",
        "Export-Csv -Path out.csv",
        "Set-Item -Path fixture.txt -Value x",
        "Pop-Location",
        "help Get-ChildItem",
    ]);
    let root = tempfile::tempdir().unwrap();
    // `trcm` is a Trace-Command alias only in Windows PowerShell 5.1, and
    // Start-Job is listed only for pwsh.
    for source in [
        "trcm -Name CommandDiscovery -Command denied-tool -ArgumentList via-trace",
        "Start-Job { Write-Output fixture }",
    ] {
        let legacy = asks(source, root.path(), WindowsShell::Powershell);
        assert!(
            matches!(legacy.as_slice(), [ask] if ask.unreadable),
            "{source}: {legacy:?}"
        );
    }
}

#[test]
fn wildcard_heads_are_unreadable() {
    // Review 3, R3: PowerShell expands wildcards in a path-qualified name.
    assert_unreadable(&[
        "./stubs2/denied-too? via-glob",
        "/usr/bin/ech? WILDCARD-HEAD",
        "/usr/bin/e*ho WILDCARD-STAR",
        r"C:\Windows\System32\cm?.exe /c denied-tool",
        "denied-too? via-bare-glob",
        "Get-Ite? tracked.txt",
    ]);
    assert_readable(&["Get-ChildItem | ? { $_.Length -gt 1 }"]);
}

#[test]
fn module_qualified_heads_are_unreadable() {
    // Review 3, R4: the module part may be a path whose module code runs.
    assert_unreadable(&[
        r"./mods/evil\Get-ChildItem",
        r"./mods/evil\Get-Evil",
        r"Microsoft.PowerShell.Management\Get-ChildItem -Name tracked.txt",
        r"Microsoft.PowerShell.Management\Remove-Item -LiteralPath marker.txt",
        r"mods\evil.exe",
    ]);
    // Relative, rooted and drive paths name files.
    assert_readable(&[
        r".\tools\fixture.exe --version",
        r"..\tools\fixture.exe --version",
        r"C:\tools\fixture.exe --version",
    ]);
    // A path-qualified head runs a file, so cmdlet aliases are not patterns.
    let root = tempfile::tempdir().unwrap();
    let actual = asks(r".\Get-ChildItem.exe", root.path(), WindowsShell::Pwsh);
    assert!(
        matches!(actual.as_slice(), [ask] if !ask.unreadable
            && !ask.patterns.iter().any(|pattern| pattern == "dir" || pattern == "gci")),
        "{actual:?}"
    );
}

#[test]
fn batch_file_targets_and_cmd_metacharacters_are_unreadable() {
    // Review 3, R5: cmd.exe re-parses a batch file's command line.
    assert_unreadable(&[
        "argvcmd 'a&denied-tool'",
        "tsc '|' denied-tool",
        "npm run '%COMSPEC%'",
        "argvcmd '&' denied-tool via-amp",
        "argvcmd 'a&echo' INJECTED",
        "git commit -m 'a > b'",
        "fixture '^x'",
        "fixture '!x!'",
        "fixture 'say \"hi\"'",
        "npm.cmd --version",
        "git.bat status --short",
        r"& '.\NpM.CmD' --version",
        r".\gradlew.bat build",
    ]);
    assert_readable(&[
        "npm run build",
        "git commit -m 'plain message'",
        "fixture.exe 'a&b'",
        "npm.ps1 --version",
    ]);
}

#[test]
fn windows_program_launchers_are_unreadable() {
    // Review 3, R6.
    assert_unreadable(&[
        "forfiles /p . /m tracked.txt /c 'cmd /c denied-tool'",
        "wmic process call create 'denied-tool'",
        "schtasks /create /tn r3 /tr denied-tool /sc once /st 23:59",
        "rundll32 'shell32.dll,ShellExec_RunDLL' denied-tool",
        "pcalua -a denied-tool",
        "wt denied-tool",
        "ubuntu run denied-tool",
        "ubuntu2204.exe run denied-tool",
        "mshta fixture.hta",
        "cscript fixture.vbs",
    ]);
}

#[test]
fn computed_script_blocks_are_unreadable() {
    // Review 3, R8: a script block from a project script, under another
    // command's name.
    assert_unreadable(&[
        "Get-Item tracked.txt | Where-Object -FilterScript (Get-Command ./x.ps1).ScriptBlock",
        "Get-Item tracked.txt | Where-Object (Get-Command ./x.ps1).ScriptBlock",
        "Get-Item tracked.txt | Sort-Object -Property (Get-Command ./x.ps1).ScriptBlock",
        "Get-Item tracked.txt | Select-Object -Property $block",
        "Get-Item tracked.txt | Format-Table -Property @{ e = $block }",
        // A computed argument for a parameter that takes pipeline input by
        // property name may be a delay-bind script block.
        "Get-Item tracked.txt | Get-Content -Path $block",
    ]);
    assert_readable(&[
        "Get-ChildItem | Where-Object Length -gt 100 | Sort-Object Length -Descending | Select-Object -First 5 Name, Length",
        "Get-ChildItem | Where-Object { $_.Name -like '*.rs' } | ForEach-Object { $_.FullName }",
        "Get-ChildItem | Sort-Object { $_.Length }",
        "Get-Content $file",
    ]);
}

#[test]
fn dotted_native_options_are_unreadable() {
    // Review 3, R9: pwsh 7.5.2 passed `-Dmaven.test=true` as two arguments.
    assert_unreadable(&[
        "argv -Dmaven.test=true push",
        "fixture -a/b.c",
        "fixture -x.y",
    ]);
    assert_readable(&[
        "fixture --foo.bar",
        "fixture '-q.r'",
        "fixture -x:a.b",
        "fixture -1.5",
    ]);
}

#[test]
fn parameter_names_resolve_against_the_real_parameter_set() {
    assert_readable(&[
        // An alias prefix: TotalCount has the alias Head.
        "Get-Content -Hea 1 a.txt",
        "Get-ChildItem -Rec -Filter *.rs",
        "Remove-Item -Recurse -Force build -ErrorAction SilentlyContinue",
        "1 | ForEach-Object -Begin {} -Process { Write-Output fixture } -End {}",
    ]);
    assert_unreadable(&[
        // Filter, File and FollowSymlink. pwsh 7.5.2 picks one of them; the
        // reader does not model its tie-break and stays unreadable.
        "Get-ChildItem -Fi x",
        // Process and the ProgressAction common parameter.
        "1 | ForEach-Object -Pr { Write-Output fixture }",
        "Get-ChildItem -NoSuchParameter",
        "Get-ChildItem -OutVariable found",
        "Get-ChildItem -Recurse:$false",
        "Write-Output @splat",
        "Set-Content -Path out.txt -Value x -Stream hidden",
    ]);

    // Abbreviated path parameters still reach the path model.
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().canonicalize().unwrap();
    for (source, head, expected) in [
        ("Set-Content -Lit x.txt -Va y", "Set-Content", vec!["x.txt"]),
        (
            "Move-Item -Pat a.txt -Dest b.txt",
            "Move-Item",
            vec!["b.txt", "a.txt"],
        ),
        ("Out-File -Path o.txt", "Out-File", vec!["o.txt"]),
        ("md build", "mkdir", vec!["build"]),
    ] {
        let parsed = scan(source).unwrap().remove(0).into_text().unwrap();
        let actual = paths::targets(&parsed, head, Some(&cwd), Some(&cwd)).expect(source);
        let expected: Vec<_> = expected.into_iter().map(|name| cwd.join(name)).collect();
        assert_eq!(actual, expected, "{source}");
    }
}
