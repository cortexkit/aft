$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$cell = if ($env:PROBE_CELL) { $env:PROBE_CELL } else { 'unknown' }
$test = 'windows_mxc::windows_mxc_git_bash_uses_the_portable_git_installation'
$artifactDir = Join-Path $env:RUNNER_TEMP 'mxc-git-bash-av-probe'
$dumpDir = Join-Path $artifactDir 'dumps'
$summary = Join-Path $artifactDir 'summary.txt'
$werKey = 'HKLM:\SOFTWARE\Microsoft\Windows\Windows Error Reporting\LocalDumps'
$dumpSettings = @{
    DumpFolder = @{ Value = $dumpDir; Type = 'ExpandString' }
    DumpType = @{ Value = 2; Type = 'DWord' }
    DumpCount = @{ Value = 20; Type = 'DWord' }
}

function Write-ProbeSummary([string]$message) {
    Write-Host $message
    Add-Content -LiteralPath $summary -Value $message -Encoding utf8
}

# Saves the named registry values so they can be put back exactly, including
# values and keys that did not exist before the probe.
function Save-RegistryState([string]$path, [string[]]$names) {
    $state = @{ Path = $path; KeyExisted = (Test-Path $path); Values = @{} }
    foreach ($name in $names) {
        $item = if ($state.KeyExisted) { Get-ItemProperty -Path $path -Name $name -ErrorAction SilentlyContinue }
        if ($null -ne $item) {
            $kind = (Get-Item $path).GetValueKind($name)
            $state.Values[$name] = @{ Existed = $true; Value = $item.$name; Type = $kind }
        } else {
            $state.Values[$name] = @{ Existed = $false }
        }
    }
    return $state
}

function Restore-RegistryState($state) {
    if (-not $state.KeyExisted) {
        Remove-Item -Path $state.Path -Recurse -Force -ErrorAction SilentlyContinue
        return
    }
    foreach ($name in $state.Values.Keys) {
        $saved = $state.Values[$name]
        if ($saved.Existed) {
            New-ItemProperty -Path $state.Path -Name $name -Value $saved.Value -PropertyType $saved.Type -Force | Out-Null
        } else {
            Remove-ItemProperty -Path $state.Path -Name $name -ErrorAction SilentlyContinue
        }
    }
}

# Cygwin writes <program>.stackdump into the faulting process's working
# directory, which is the test's temporary project and is deleted when the test
# fails. Copy each stack dump on a thread-pool thread as soon as it appears.
Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Threading;
public static class MxcStackdumpCollector {
    static FileSystemWatcher watcher;
    static string destination;
    public static void Start(string root, string target) {
        destination = target;
        watcher = new FileSystemWatcher(root, "*.stackdump");
        watcher.IncludeSubdirectories = true;
        watcher.InternalBufferSize = 65536;
        watcher.NotifyFilter = NotifyFilters.FileName | NotifyFilters.LastWrite | NotifyFilters.Size;
        watcher.Created += Copy;
        watcher.Changed += Copy;
        watcher.EnableRaisingEvents = true;
    }
    static void Copy(object sender, FileSystemEventArgs e) {
        string name = Path.GetFileName(e.FullPath) + "." + ((uint)e.FullPath.GetHashCode()).ToString("x8");
        for (int attempt = 0; attempt < 40; attempt++) {
            try { File.Copy(e.FullPath, Path.Combine(destination, name), true); return; }
            catch (FileNotFoundException) { return; }
            catch (DirectoryNotFoundException) { return; }
            catch (IOException) { Thread.Sleep(25); }
            catch (UnauthorizedAccessException) { Thread.Sleep(25); }
        }
    }
    public static void Stop() {
        if (watcher != null) { watcher.EnableRaisingEvents = false; watcher.Dispose(); }
    }
}
'@

# Reads the exception, processor and module streams of a minidump so the
# faulting module is known even when the image has no debugger.
function Read-MinidumpFault([string]$path) {
    $bytes = [IO.File]::ReadAllBytes($path)
    if ($bytes.Length -lt 32 -or [BitConverter]::ToUInt32($bytes, 0) -ne 0x504D444D) {
        return 'not a minidump'
    }
    $count = [BitConverter]::ToUInt32($bytes, 8)
    $directory = [BitConverter]::ToUInt32($bytes, 12)
    $streams = @{}
    for ($i = 0; $i -lt $count; $i++) {
        $entry = $directory + 12 * $i
        $streams[[int][BitConverter]::ToUInt32($bytes, $entry)] = [BitConverter]::ToUInt32($bytes, $entry + 8)
    }
    $architecture = if ($streams.ContainsKey(7)) {
        switch ([BitConverter]::ToUInt16($bytes, $streams[7])) { 9 { 'x64' } 12 { 'ARM64' } default { "arch$_" } }
    } else { 'unknown' }
    if (-not $streams.ContainsKey(6)) {
        return "architecture=$architecture; no exception stream"
    }
    $exception = $streams[6]
    $code = [BitConverter]::ToUInt32($bytes, $exception + 8)
    $address = [BitConverter]::ToUInt64($bytes, $exception + 24)
    $parameters = [BitConverter]::ToUInt32($bytes, $exception + 32)
    $detail = ''
    # Hex literals above 0x7fffffff are negative Int32 in PowerShell; L keeps them unsigned.
    if ($code -eq 0xC0000005L -and $parameters -ge 2) {
        $operation = switch ([BitConverter]::ToUInt64($bytes, $exception + 40)) { 0 { 'read' } 1 { 'write' } 8 { 'execute' } default { "op$_" } }
        $detail = " access=$operation target=0x{0:x}" -f [BitConverter]::ToUInt64($bytes, $exception + 48)
    }
    $module = 'no module contains the address'
    if ($streams.ContainsKey(4)) {
        $list = $streams[4]
        $modules = [BitConverter]::ToUInt32($bytes, $list)
        for ($i = 0; $i -lt $modules; $i++) {
            $record = $list + 4 + 108 * $i
            $base = [BitConverter]::ToUInt64($bytes, $record)
            $size = [BitConverter]::ToUInt32($bytes, $record + 8)
            if ($address -ge $base -and $address -lt $base + $size) {
                $nameRva = [BitConverter]::ToUInt32($bytes, $record + 20)
                $name = [Text.Encoding]::Unicode.GetString($bytes, $nameRva + 4, [BitConverter]::ToUInt32($bytes, $nameRva))
                $module = '{0}+0x{1:x}' -f $name, ($address - $base)
                break
            }
        }
    }
    return ('architecture={0} exception=0x{1:x8} address=0x{2:x} module={3}{4}' -f $architecture, $code, $address, $module, $detail)
}

function Find-Debugger {
    $kits = Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\Debuggers'
    foreach ($candidate in @((Join-Path $kits 'arm64\cdb.exe'), (Join-Path $kits 'x64\cdb.exe'))) {
        if (Test-Path -LiteralPath $candidate) { return $candidate }
    }
    $onPath = Get-Command cdb.exe -ErrorAction SilentlyContinue
    if ($onPath) { return $onPath.Source }
    return $null
}

function Get-CrashEvents([datetime]$since) {
    $filter = @{ LogName = 'Application'; ProviderName = @('Application Error', 'Windows Error Reporting'); StartTime = $since }
    try {
        $events = Get-WinEvent -FilterHashtable $filter -ErrorAction Stop
    } catch {
        return @("event query: $($_.FullyQualifiedErrorId)")
    }
    foreach ($event in $events) {
        if ($event.ProviderName -eq 'Application Error') {
            $fields = @{}
            foreach ($field in ([xml]$event.ToXml()).Event.EventData.Data) { $fields[$field.Name] = $field.'#text' }
            "Application Error: process=$($fields.AppName) module=$([IO.Path]::GetFileName($fields.ModuleName)) version=$($fields.ModuleVersion) exception=$($fields.ExceptionCode) offset=$($fields.FaultingOffset)"
        } else {
            $lines = @("$($event.Message)" -split '\r?\n' | Where-Object { $_ } | Select-Object -First 12)
            "Windows Error Reporting $($event.Id): $($lines -join ' | ')"
        }
    }
}

function Read-GateResults([string]$path) {
    $phase = 'setup'
    $sample = 0
    $lastTest = 'none'
    $gitBashRuns = 0
    $pathControlExit = 'not-reached'
    $suiteExit = 'not-reported'
    $declaredSampleFailures = 'not-reported'
    $failures = @()
    foreach ($line in @(Get-Content -LiteralPath $path -ErrorAction SilentlyContinue)) {
        if ($line -match '^MXC path control \(Git Bash with pipes\): exit (?<exit>-?\d+)') {
            $pathControlExit = [int]$Matches.exit
        }
        if ($line -match '^MXC Git Bash sample (?<sample>\d+)/10') {
            $sample = [int]$Matches.sample
            $phase = "extra-serial-sample-$sample"
            continue
        }
        if ($line -match '^MXC Git Bash samples failed: (?<failures>\d+)/10; integration suite exit: (?<exit>-?\d+)') {
            $declaredSampleFailures = [int]$Matches.failures
            $suiteExit = [int]$Matches.exit
            $phase = 'post-samples'
            continue
        }
        if ($line -notmatch '^test\s+(?<name>\S+)\s+\.\.\.\s+(?<status>ok|FAILED|ignored)\b') {
            continue
        }
        $name = $Matches.name
        $status = $Matches.status
        if ($sample -eq 0 -and $name -like 'windows_mxc::*') {
            $phase = 'whole-module'
        } elseif ($phase -eq 'post-samples') {
            $phase = 'library-mxc'
        }
        $ordinal = $null
        if ($name -eq $test) {
            $gitBashRuns++
            $ordinal = $gitBashRuns
        }
        if ($status -eq 'FAILED') {
            $failures += [pscustomobject]@{
                Test = $name
                Phase = $phase
                PreviousTest = $lastTest
                GitBashTestOrdinal = $ordinal
            }
        }
        if ($status -ne 'ignored') {
            $lastTest = $name
        }
    }
    return [pscustomobject]@{
        Failures = @($failures)
        LastPhase = $phase
        GitBashTestRuns = $gitBashRuns
        GitBashPathControlExit = $pathControlExit
        SuiteExit = $suiteExit
        DeclaredSampleFailures = $declaredSampleFailures
    }
}

$null = New-Item -ItemType Directory -Force $artifactDir, $dumpDir
$logDir = Join-Path $artifactDir 'logs'
$stackdumpDir = Join-Path $artifactDir 'stackdumps'
$werReportDir = Join-Path $artifactDir 'wer-reports'
$null = New-Item -ItemType Directory -Force $logDir, $stackdumpDir, $werReportDir
$gateStdout = Join-Path $logDir 'gate.stdout.log'
$gateStderr = Join-Path $logDir 'gate.stderr.log'
$launcherDebug = Join-Path $artifactDir 'launcher-debug.log'
$gateScript = (Resolve-Path 'scripts/windows-mxc-backend.ps1').Path
$gateHash = (Get-FileHash -Algorithm SHA256 $gateScript).Hash.ToLowerInvariant()
Write-ProbeSummary "MXC Git Bash access violation probe v2 cell=$cell"
Write-ProbeSummary "gate: scripts/windows-mxc-backend.ps1 sha256=$gateHash"
Write-ProbeSummary 'test mode: unchanged gate defaults; whole windows_mxc module and 10 exact Git Bash samples all run with --test-threads=1'

$werRoot = 'HKLM:\SOFTWARE\Microsoft\Windows\Windows Error Reporting'
$werReportStores = @(
    (Join-Path $env:ProgramData 'Microsoft\Windows\WER\ReportArchive'),
    (Join-Path $env:ProgramData 'Microsoft\Windows\WER\ReportQueue'),
    (Join-Path $env:LOCALAPPDATA 'Microsoft\Windows\WER\ReportArchive'),
    (Join-Path $env:LOCALAPPDATA 'Microsoft\Windows\WER\ReportQueue')
)
$werService = Get-Service WerSvc -ErrorAction SilentlyContinue
Write-ProbeSummary "WER before probe: service=$($werService.Status)/$($werService.StartType) settings=$((Get-ItemProperty $werRoot -ErrorAction SilentlyContinue | Select-Object Disabled, DontShowUI | ConvertTo-Json -Compress))"

# Match the backend gate's 55-minute job budget, then leave time to upload dumps.
$runTimeoutMs = 3300000
$gateExit = 'not-run'
$probeError = $null
$since = Get-Date
$werState = Save-RegistryState $werRoot @('Disabled', 'DontShowUI')
$dumpState = Save-RegistryState $werKey @($dumpSettings.Keys)
$serviceStartType = $werService.StartType
try {
    # Keep LocalDumps and the stackdump watcher active for setup, builds and all tests.
    New-ItemProperty -Path $werRoot -Name Disabled -Value 0 -PropertyType DWord -Force | Out-Null
    New-ItemProperty -Path $werRoot -Name DontShowUI -Value 1 -PropertyType DWord -Force | Out-Null
    $null = New-Item -Path $werKey -Force
    foreach ($name in $dumpSettings.Keys) {
        New-ItemProperty -Path $werKey -Name $name -Value $dumpSettings[$name].Value -PropertyType $dumpSettings[$name].Type -Force | Out-Null
    }
    if ($werService -and $werService.StartType -eq 'Disabled') { Set-Service WerSvc -StartupType Manual }
    [MxcStackdumpCollector]::Start([IO.Path]::GetTempPath(), $stackdumpDir)
    $since = Get-Date
    $pwsh = (Get-Command pwsh.exe -ErrorAction Stop).Source
    $process = Start-Process -FilePath $pwsh -NoNewWindow -PassThru -WorkingDirectory $PWD `
        -RedirectStandardOutput $gateStdout -RedirectStandardError $gateStderr `
        -ArgumentList @('-NoLogo', '-NoProfile', '-NonInteractive', '-File', "`"$gateScript`"")
    $null = $process.Handle  # keeps the exit code readable after exit
    if (-not $process.WaitForExit($runTimeoutMs)) {
        & taskkill.exe /T /F /PID $process.Id | Out-Null
        $process.WaitForExit()
        $gateExit = 'timeout'
    } else {
        $gateExit = $process.ExitCode
    }
    Write-ProbeSummary "gate completed: exit=$gateExit"
    # WER and Cygwin can finish writing shortly after the test process exits.
    Start-Sleep -Seconds 5
} catch {
    $probeError = $_
    $gateExit = 'probe-error'
    Write-ProbeSummary "probe error: $($_.Exception.Message)"
} finally {
    [MxcStackdumpCollector]::Stop()
    Restore-RegistryState $dumpState
    Restore-RegistryState $werState
    if ($werService -and $serviceStartType -eq 'Disabled') { Set-Service WerSvc -StartupType Disabled }
    Write-ProbeSummary "WER settings restored: $((Get-ItemProperty $werRoot -ErrorAction SilentlyContinue | Select-Object Disabled, DontShowUI | ConvertTo-Json -Compress)); LocalDumps key present=$(Test-Path $werKey)"
}

$reports = @(foreach ($store in $werReportStores) {
    Get-ChildItem -LiteralPath $store -Directory -ErrorAction SilentlyContinue | Where-Object { $_.LastWriteTime -ge $since }
})
foreach ($report in $reports) {
    try {
        Copy-Item -LiteralPath $report.FullName -Destination (Join-Path $werReportDir $report.Name) -Recurse -Force
    } catch {
        Write-ProbeSummary "could not copy WER report $($report.Name): $($_.Exception.Message)"
    }
}
$allDumps = @(Get-ChildItem -LiteralPath $dumpDir -Filter *.dmp -File)
$allStackdumps = @(Get-ChildItem -LiteralPath $stackdumpDir -File)
Write-ProbeSummary "gate stdout: logs/gate.stdout.log; launcher debug output: launcher-debug.log"
Write-ProbeSummary "WER dumps (process.pid.dmp): $(if ($allDumps) { $allDumps.Name -join ', ' } else { 'none' })"
Write-ProbeSummary "Cygwin stack dumps: $(if ($allStackdumps) { $allStackdumps.Name -join ', ' } else { 'none' })"
Write-ProbeSummary "WER report folders: $(if ($reports) { ($reports | ForEach-Object Name) -join ', ' } else { 'none' })"
foreach ($line in @(Get-CrashEvents $since)) { Write-ProbeSummary "event: $line" }
foreach ($dump in $allDumps) {
    try {
        $fault = Read-MinidumpFault $dump.FullName
    } catch {
        $fault = "could not read dump: $($_.Exception.Message)"
    }
    Write-ProbeSummary "dump $($dump.Name): $fault"
}
if (Test-Path -LiteralPath $gateStderr) {
    Copy-Item -LiteralPath $gateStderr -Destination $launcherDebug -Force
    $launcherDebugLines = @(Get-Content -LiteralPath $gateStderr).Count
} else {
    $null = New-Item -ItemType File -Path $launcherDebug -Force
    $launcherDebugLines = 0
}
Write-ProbeSummary "launcher debug stderr lines: $launcherDebugLines"

$observation = Read-GateResults $gateStdout
$failureList = @($observation.Failures | Where-Object { $null -ne $_ })
if ($observation.SuiteExit -is [int] -and $observation.SuiteExit -ne 0 -and
    -not ($failureList | Where-Object { $_.Phase -eq 'whole-module' })) {
    $failureList = @([pscustomobject]@{
        Test = 'not-reported'
        Phase = 'whole-module'
        PreviousTest = 'see-gate.stdout.log'
        GitBashTestOrdinal = $null
    }) + $failureList
}
$recordedSampleFailures = @($failureList | Where-Object { $_.Phase -like 'extra-serial-sample-*' }).Count
if ($observation.DeclaredSampleFailures -is [int] -and $observation.DeclaredSampleFailures -gt $recordedSampleFailures) {
    $failureList += [pscustomobject]@{
        Test = 'not-reported'
        Phase = 'extra-serial-sample-unresolved'
        PreviousTest = 'see-gate.stdout.log'
        GitBashTestOrdinal = $null
    }
}
if ($failureList.Count -eq 0 -and $gateExit -ne 0) {
    $failureList = @([pscustomobject]@{
        Test = 'not-reported'
        Phase = $observation.LastPhase
        PreviousTest = 'see-gate.stdout.log'
        GitBashTestOrdinal = $null
    })
}
Write-ProbeSummary "module exit=$($observation.SuiteExit); declared extra-sample failures=$($observation.DeclaredSampleFailures); Git Bash test results observed=$($observation.GitBashTestRuns)"
Write-ProbeSummary "pre-module Git Bash path control exit=$($observation.GitBashPathControlExit); this is the only gate run on this fresh VM"
Write-ProbeSummary 'the gate runs bash --version and its Git Bash path control before the integration tests, so first-Git-Bash-test below does not mean the first bash.exe process'
foreach ($failure in $failureList) {
    $ordinalText = if ($null -ne $failure.GitBashTestOrdinal) { "$($failure.GitBashTestOrdinal)" } else { 'not-applicable' }
    $firstText = if ($null -ne $failure.GitBashTestOrdinal) { "$($failure.GitBashTestOrdinal -eq 1)" } else { 'not-applicable' }
    Write-ProbeSummary "failure: phase=$($failure.Phase) test=$($failure.Test) previous_test=$($failure.PreviousTest) git_bash_test_ordinal=$ordinalText first_git_bash_test_on_vm=$firstText"
}

$result = if ($gateExit -eq 0) { 'passed' } else { 'failed' }
$firstFailure = if ($failureList.Count -gt 0) { $failureList[0] } else { $null }
$failurePhase = if ($firstFailure) { $firstFailure.Phase } else { 'none' }
$failedTest = if ($firstFailure) { $firstFailure.Test } else { 'none' }
$previousTest = if ($firstFailure) { $firstFailure.PreviousTest } else { 'none' }
$failedOrdinal = if ($firstFailure -and $null -ne $firstFailure.GitBashTestOrdinal) { "$($firstFailure.GitBashTestOrdinal)" } else { 'not-applicable' }
$firstGitBashTest = if ($firstFailure -and $null -ne $firstFailure.GitBashTestOrdinal) { "$($firstFailure.GitBashTestOrdinal -eq 1)" } else { 'not-applicable' }
$resultLine = "cell=$cell fresh_vm=true result=$result gate_exit=$gateExit failure_phase=$failurePhase failed_test=$failedTest previous_test=$previousTest failure_count=$($failureList.Count) git_bash_test_ordinal=$failedOrdinal first_git_bash_test_on_vm=$firstGitBashTest module_exit=$($observation.SuiteExit) extra_sample_failures=$($observation.DeclaredSampleFailures) dumps=$($allDumps.Count) stackdumps=$($allStackdumps.Count) launcher_debug=launcher-debug.log"
Set-Content -LiteralPath (Join-Path $artifactDir 'job-result.txt') -Value $resultLine -Encoding utf8
Write-ProbeSummary "job result: $resultLine"

# A debugger stack names the faulting function as well as the module. The
# image may not include one; the minidump summary above still names the module.
$debugger = Find-Debugger
if ($allDumps) {
    if ($debugger) {
        Write-ProbeSummary "debugger: $debugger"
        $symbols = 'srv*' + (Join-Path $env:RUNNER_TEMP 'symbols') + '*https://msdl.microsoft.com/download/symbols'
        foreach ($dump in $allDumps) {
            $analysis = Join-Path $artifactDir "$($dump.Name).cdb.txt"
            $cdb = Start-Process -FilePath $debugger -NoNewWindow -PassThru -RedirectStandardOutput $analysis `
                -ArgumentList @('-z', "`"$($dump.FullName)`"", '-y', "`"$symbols`"", '-c', '".ecxr; kn 40; lm; q"')
            if (-not $cdb.WaitForExit(300000)) {
                & taskkill.exe /T /F /PID $cdb.Id | Out-Null
                Write-ProbeSummary "debugger timed out on $($dump.Name)"
            }
            Write-ProbeSummary "debugger stack for $($dump.Name): $(Split-Path -Leaf $analysis)"
        }
    } else {
        Write-ProbeSummary 'debugger: no cdb.exe on the image; see the minidump summaries above.'
    }
}
if ($probeError) {
    throw "The probe wrapper failed: $($probeError.Exception.Message)"
}
if ($gateExit -ne 0) {
    throw "Windows MXC backend gate exited $gateExit; see the uploaded summary, logs and dumps."
}
