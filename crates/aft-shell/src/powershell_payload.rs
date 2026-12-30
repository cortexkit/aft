use std::path::Path;

pub(crate) fn powershell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

pub(crate) fn powershell_payload(command: &str, fallback_marker: Option<&Path>) -> String {
    let guard = path_guard(command);
    let command = powershell_single_quote(command);
    // PowerShell holds objects back for a moment to work out their columns, and
    // everything after them, too. An `exit` or an error throws away what still
    // waits, so AFT owns the last step of the output and always ends it first.
    // Invoke-Expression can report success after a command-not-found error.
    // Catch invocation errors even if an earlier native command set LASTEXITCODE.
    // When cmd cannot safely host the invocation, preserve the original direct
    // wrapper's normal-return marker instead of starting PowerShell twice.
    let marker = fallback_marker.map(|path| format!(concat!(
        "$exitPath = {path}; $tmpPath = $exitPath + '.tmp.' + $PID; ",
        "[IO.File]::WriteAllText($tmpPath, [string]$code); ",
        "if ([IO.File]::Exists($exitPath)) {{ ",
        "[IO.File]::Replace($tmpPath, $exitPath, [System.Management.Automation.Language.NullString]::Value) ",
        "}} else {{ [IO.File]::Move($tmpPath, $exitPath) }}; ",
    ), path=powershell_single_quote(&path.display().to_string()))).unwrap_or_default();
    let restricted_marker = fallback_marker.map(restricted_marker).unwrap_or_default();
    format!(
        concat!(
            "$aftCommand = {command}; ",
            // Restricted sessions cannot set the host encoding, drive the
            // formatter, or install the path guards. Let the host handle output.
            "if ($ExecutionContext.SessionState.LanguageMode -ne 'FullLanguage') {{ ",
            "$global:LASTEXITCODE = $null; ",
            "try {{ Invoke-Expression $aftCommand; ",
            "$success = $?; $nativeCode = $global:LASTEXITCODE; ",
            "if ($null -ne $nativeCode) {{ $code = [int]$nativeCode }} ",
            "elseif ($success) {{ $code = 0 }} else {{ $code = 1 }} ",
            "}} catch {{ Write-Error -ErrorRecord $_ -ErrorAction Continue; $code = 1 }}; ",
            "{restricted_marker}exit $code }}; ",
            "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); ",
            "$OutputEncoding = [Console]::OutputEncoding; ",
            // Piped output can be returned without ANSI stripping. The variable
            // is not available in Windows PowerShell or early PowerShell 7.
            "if (Test-Path variable:PSStyle) {{ $PSStyle.OutputRendering = 'PlainText' }}; ",
            "$global:LASTEXITCODE = $null; $aftError = $null; ",
            "$aftOut = {{ Out-Default }}.GetSteppablePipeline(); $aftOut.Begin($true); ",
            "try {{ {guard}Invoke-Expression $aftCommand | & {{ process {{ $aftOut.Process($_) }} }}; ",
            "$success = $?; $nativeCode = $global:LASTEXITCODE; ",
            "if ($null -ne $nativeCode) {{ $code = [int]$nativeCode }} ",
            "elseif ($success) {{ $code = 0 }} else {{ $code = 1 }} ",
            "}} catch {{ $aftError = $_.ToString(); $code = 1 }} ",
            "finally {{ $aftOut.End() }}; ",
            "if ($null -ne $aftError) {{ [Console]::Error.WriteLine($aftError) }}; ",
            "{marker}exit $code"
        ),
        command = command,
        guard = guard,
        marker = marker,
        restricted_marker = restricted_marker
    )
}

fn restricted_marker(path: &Path) -> String {
    // The marker may already be open for reading. Write to a sibling first
    // so readers never see a partial status. If the move fails, the process
    // still returns its exit code without publishing a marker.
    format!(
        concat!(
            "$exitPath = {}; $tmpPath = $exitPath + '.tmp.' + $PID; ",
            "try {{ Set-Content -LiteralPath $tmpPath -Value $code -Encoding Ascii -NoNewline -ErrorAction Stop; ",
            "Move-Item -LiteralPath $tmpPath -Destination $exitPath -Force -ErrorAction Stop }} catch {{ }}; "
        ),
        powershell_single_quote(&path.display().to_string())
    )
}

fn path_guard(command: &str) -> String {
    if !command
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_')
        .any(|word| {
            [
                "cd",
                "set-location",
                "sl",
                "chdir",
                "remove-item",
                "rm",
                "del",
                "rd",
                "ri",
                "erase",
                "rmdir",
            ]
            .iter()
            .any(|name| word.eq_ignore_ascii_case(name))
        })
    {
        return String::new();
    }
    // Install functions in the caller's scope without modifying the source
    // Invoke-Expression will execute and show in diagnostics. The checks catch
    // accidents and protect nothing else, so where PowerShell refuses to install
    // them, for example in a restricted language mode, the command runs without.
    format!(
        "try {{ . {{\n{}\n}} {} }} catch {{ }}; ",
        include_str!("windows_shell/path_guards.ps1"),
        powershell_single_quote(command)
    )
}

#[cfg(test)]
#[path = "windows_shell/path_guard_tests.rs"]
mod path_guard_tests;

#[cfg(test)]
#[path = "windows_shell/powershell_restricted_tests.rs"]
mod restricted_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn powershell_piped_payload_sets_plain_text_before_formatting() {
        let payload = powershell_payload("Get-Process", None);
        let settings = payload
            .find("if (Test-Path variable:PSStyle) { $PSStyle.OutputRendering = 'PlainText' }")
            .unwrap();
        assert!(settings < payload.find("Out-Default").unwrap());
    }

    #[test]
    fn powershell_piped_payload_suppresses_table_colors() {
        let binary = if cfg!(windows) { "pwsh.exe" } else { "pwsh" };
        let Ok(pwsh) = which::which(binary) else {
            eprintln!("skipping PowerShell output test: pwsh is not installed");
            return;
        };
        let script = format!(
            "if (Test-Path variable:PSStyle) {{ $PSStyle.OutputRendering = 'ANSI' }}; {}",
            powershell_payload("Get-Item .", None)
        );
        let output = std::process::Command::new(pwsh)
            .args(["-NoProfile", "-NonInteractive", "-Command", &script])
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("Directory:"), "{text:?}");
        assert!(!text.contains('\u{1b}'), "{text:?}");
        assert!(output.stderr.is_empty(), "{:?}", output.stderr);
    }
}
