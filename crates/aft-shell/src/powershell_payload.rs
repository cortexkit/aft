use std::path::Path;

pub(crate) fn powershell_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

pub(crate) fn powershell_payload(command: &str, fallback_marker: Option<&Path>) -> String {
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
    format!(
        concat!(
            "[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false); ",
            "$OutputEncoding = [Console]::OutputEncoding; ",
            "$global:LASTEXITCODE = $null; $aftError = $null; ",
            "$aftOut = {{ Out-Default }}.GetSteppablePipeline(); $aftOut.Begin($true); ",
            "try {{ Invoke-Expression {command} | & {{ process {{ $aftOut.Process($_) }} }}; ",
            "$success = $?; $nativeCode = $global:LASTEXITCODE; ",
            "if ($null -ne $nativeCode) {{ $code = [int]$nativeCode }} ",
            "elseif ($success) {{ $code = 0 }} else {{ $code = 1 }} ",
            "}} catch {{ $aftError = $_.ToString(); $code = 1 }} ",
            "finally {{ $aftOut.End() }}; ",
            "if ($null -ne $aftError) {{ [Console]::Error.WriteLine($aftError) }}; ",
            "{marker}exit $code"
        ),
        command = powershell_single_quote(command),
        marker = marker
    )
}
