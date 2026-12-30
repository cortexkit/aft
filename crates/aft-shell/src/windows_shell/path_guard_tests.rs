use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use base64::Engine as _;

use super::{powershell_payload, powershell_single_quote};

fn engines() -> Vec<PathBuf> {
    if cfg!(windows) {
        ["powershell.exe", "pwsh.exe"]
            .into_iter()
            .map(|name| which::which(name).unwrap_or_else(|_| panic!("{name} must be installed")))
            .collect()
    } else {
        match which::which("pwsh") {
            Ok(path) => vec![path],
            Err(error) if std::env::var_os("AFT_TEST_REQUIRE_POWERSHELL").is_some() => {
                panic!("pwsh must be installed: {error}");
            }
            Err(_) => {
                eprintln!("skipping PowerShell path tests: pwsh is not installed");
                Vec::new()
            }
        }
    }
}

fn run(engine: &Path, work: &Path, script: &str) -> Output {
    let encoded = base64::engine::general_purpose::STANDARD.encode(
        script
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect::<Vec<_>>(),
    );
    Command::new(engine)
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-EncodedCommand",
            &encoded,
        ])
        .current_dir(work)
        .output()
        .unwrap()
}

fn fixture() -> (tempfile::TempDir, PathBuf, String) {
    let temp = tempfile::tempdir().unwrap();
    let work = temp.path().join("work");
    let home = temp.path().join("home folder");
    for path in [&work, &home, &work.join("leaf")] {
        std::fs::create_dir(path).unwrap();
    }
    let home = powershell_single_quote(&home.display().to_string());
    let preamble = format!(
        "Set-Variable -Name HOME -Value {home} -Force; (Get-PSProvider FileSystem).Home = $HOME; "
    );
    (temp, work, preamble)
}

#[test]
fn powershell_path_guard_refuses_explicit_empty_locations_and_preserves_bare_cd() {
    let (_temp, work, preamble) = fixture();
    for engine in engines() {
        for (command, succeeds) in [
            ("$dir = ''; cd $dir", false),
            ("$dir = $null; Set-Location $dir", false),
            ("sl -Path $null", false),
            ("'' | cd", false),
            ("'leaf' | cd", true),
            ("$dir = ''; chdir $dir", false),
            ("cd .\\leaf", true),
            ("cd .", true),
            ("cd", true),
        ] {
            let script = format!("{preamble}{}", powershell_payload(command, None));
            let output = run(&engine, &work, &script);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(
                output.status.success(),
                succeeds,
                "{engine:?} {command}: {output:?}"
            );
            if !succeeds {
                assert!(
                    stderr.contains("the folder's name is empty"),
                    "{engine:?} {command}: {stderr}"
                );
                // PowerShell names the folder in full, also if the temporary
                // folder was given under a short name.
                let work = crate::policy_path::policy_path(&work);
                assert!(
                    stderr.contains(&*work.to_string_lossy()),
                    "{engine:?} {command}: {stderr}"
                );
            }
        }
        let command = r"
            try { cd $null } catch { if ($PWD.Path -ne $expected) { throw 'moved' }; 'caught' }
            Microsoft.PowerShell.Management\Set-Location
            $nativeBare = (Get-Location).Path
            Microsoft.PowerShell.Management\Set-Location -LiteralPath $expected
            cd
            if ((Get-Location).Path -ne $nativeBare) { throw 'bare cd changed behavior' }
            'bare unchanged'
        ";
        let script = format!(
            "{preamble}$expected = $PWD.Path; {}",
            powershell_payload(command, None)
        );
        let output = run(&engine, &work, &script);
        assert!(output.status.success(), "{engine:?}: {output:?}");
        assert_eq!(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .collect::<Vec<_>>(),
            ["caught", "bare unchanged"],
            "{engine:?}: {output:?}"
        );

        if engine
            .file_stem()
            .is_some_and(|name| name.eq_ignore_ascii_case("pwsh"))
        {
            let script = powershell_payload("'before'; cd $null && 'unexpected'", None);
            let output = run(&engine, &work, &script);
            assert_eq!(output.status.code(), Some(1), "{engine:?}: {output:?}");
            assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "before");
        }
    }
}

fn removal_payload(command: &str, preamble: &str) -> String {
    // Both unguarded resolution and the proxy's wrapped command must lead to
    // a recorder, including when a regression skips the guard altogether.
    let stubs = r#"
        function __AftRemovalStandIn {
            [CmdletBinding(SupportsShouldProcess=$true)]
            param(
                [Parameter(ValueFromPipeline=$true, ValueFromPipelineByPropertyName=$true)][string[]]$Path,
                [Parameter(ValueFromPipelineByPropertyName=$true)][Alias('PSPath')][string[]]$LiteralPath,
                [switch]$Recurse, [switch]$Force)
            process { 'stand-in:' + ((($Path + $LiteralPath) -ne $null) -join '|') }
        }
        function Remove-Item { __AftRemovalStandIn @args }
        foreach ($alias in 'rm', 'del', 'rd', 'ri', 'erase', 'rmdir') {
            Set-Alias $alias Remove-Item -Option AllScope -Force -ErrorAction Stop
        }
    "#;
    let install = "Set-Item -LiteralPath \"Function:script:$name\"";
    let redirect = r#"
        if ($name -eq 'Remove-Item') {
            $proxy = ([regex]'(?m)^\s*\$wrappedCmd = [^\r\n]+').Replace($proxy,
                '$$wrappedCmd = Get-Command __AftRemovalStandIn -CommandType Function', 1)
            if (!$proxy.Contains('Get-Command __AftRemovalStandIn')) { throw 'Test proxy target not replaced' }
        }
    "#;
    let payload = powershell_payload(command, None);
    // Deliberately leave the recorder in place if proxy installation is absent.
    format!(
        "{preamble}{stubs}\n{}",
        payload.replace(install, &format!("{redirect}\n{install}"))
    )
}

#[test]
fn powershell_path_guard_refuses_removal_before_any_operand_reaches_the_stand_in() {
    let (_temp, work, preamble) = fixture();
    let root = [
        (
            r#"$dir = ''; Remove-Item "$dir/*" -Recurse"#,
            "the whole computer",
        ),
        (r"$dir = $null; rm $dir\* -r", "the whole computer"),
        ("del -Path leaf,'/' -Recurse", "the whole computer"),
        ("rd ~", "the home folder or lies above it"),
        ("ri $HOME", "the home folder or lies above it"),
        ("erase ~/.*", "everything in the home folder"),
        (r#"rmdir "$HOME/*""#, "everything in the home folder"),
        (
            "Remove-Item -Path (Split-Path $HOME -Parent)",
            "the home folder or lies above it",
        ),
    ];
    let systems = if cfg!(windows) {
        [
            r"Remove-Item 'X:\'",
            r"Remove-Item 'X:\Windows\*'",
            r"Remove-Item 'x:/Program Files (x86)' -Force",
        ]
    } else {
        [
            "Remove-Item '/usr/..'",
            "Remove-Item '/usr/*'",
            "Remove-Item '/etc' -Force",
        ]
    };
    for engine in engines() {
        for (command, reason) in root.into_iter().chain(systems.into_iter().zip([
            "the whole computer",
            "a system folder of this computer",
            "a system folder of this computer",
        ])) {
            let output = run(&engine, &work, &removal_payload(command, &preamble));
            let stderr = String::from_utf8_lossy(&output.stderr);
            let label = format!("{engine:?} {command}: {output:?}");
            assert_eq!(output.status.code(), Some(1), "{label}");
            assert!(output.stdout.is_empty(), "{label}");
            assert!(
                stderr.contains(reason) && stderr.contains("nothing was deleted"),
                "{label}"
            );
        }
        let system = if cfg!(windows) { r"X:\Windows" } else { "/usr" };
        for (input, earlier) in [
            (format!("'{system}'"), ""),
            (format!("'leaf','{system}','later'"), "stand-in:leaf"),
            (format!("[pscustomobject]@{{ PSPath = '{system}' }}"), ""),
            (
                format!("[pscustomobject]@{{ PSPath = 'Microsoft.PowerShell.Core\\FileSystem::{system}' }}"),
                "",
            ),
        ] {
            let command = format!("{input} | Remove-Item -Recurse -Force");
            let output = run(&engine, &work, &removal_payload(&command, &preamble));
            let stderr = String::from_utf8_lossy(&output.stderr);
            let label = format!("{engine:?} {command}: {output:?}");
            assert_eq!(output.status.code(), Some(1), "{label}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                earlier,
                "{label}"
            );
            assert!(
                stderr.contains("a system folder of this computer, so it was not deleted"),
                "{label}"
            );
        }
        for (command, expected) in [
            (
                "Remove-Item -Path '/workspace/build','/tmp/x' -Force",
                "stand-in:/workspace/build|/tmp/x",
            ),
            ("rm -LiteralPath '/*'", "stand-in:/*"),
            ("'leaf' | rm", "stand-in:leaf"),
            (
                "function Remove-Item { 'custom function' }; Remove-Item /",
                "custom function",
            ),
            (
                "function Other { 'custom alias' }; Set-Alias rm Other -Option AllScope -Force; rm /",
                "custom alias",
            ),
        ] {
            let output = run(&engine, &work, &removal_payload(command, &preamble));
            assert!(output.status.success(), "{engine:?} {command}: {output:?}");
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                expected,
                "{engine:?} {command}: {output:?}"
            );
        }
    }
}

#[test]
fn powershell_path_guard_keeps_invocation_text_and_line_numbers() {
    let command = "# first line\ntry {\n    cd $null\n} catch { $_.InvocationInfo.ScriptLineNumber; $_.InvocationInfo.Line }";
    let script = powershell_payload(command, None);
    assert!(script.contains(&format!(
        "$aftCommand = {};",
        powershell_single_quote(command)
    )));
    assert!(script.contains("Invoke-Expression $aftCommand |"));
    let (_temp, work, _) = fixture();
    for engine in engines() {
        let output = run(&engine, &work, &script);
        assert!(output.status.success(), "{engine:?}: {output:?}");
        let text = String::from_utf8_lossy(&output.stdout);
        let lines: Vec<_> = text
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .collect();
        assert_eq!(lines, ["3", "cd $null"], "{engine:?}: {output:?}");
    }
}
