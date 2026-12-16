$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

$test = 'windows_mxc::windows_mxc_git_bash_uses_the_portable_git_installation'
$target = 'aarch64-pc-windows-msvc'
$toolchain = "stable-$target"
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

function Build-ProbeFixture {
    $os = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
    $product = Get-CimInstance Win32_OperatingSystem
    $floor = @{26100 = 9278; 26200 = 9278; 26300 = 9550; 28000 = 2804}
    $build = [int]$os.CurrentBuildNumber
    $ubr = [int]$os.UBR
    Write-ProbeSummary "OS=$($product.Caption) build=$build.$ubr architecture=$env:RUNNER_ARCH"
    if ($product.ProductType -ne 1 -or $env:RUNNER_ARCH -ne 'ARM64' -or
        -not $floor.ContainsKey($build) -or $ubr -lt $floor[$build]) {
        throw 'The runner is not an ARM64 Windows client with native ProcessContainer support.'
    }
    rustup run $toolchain rustc -vV

    # Match the archive and checksum in the Windows MXC backend gate.
    $gitArchive = Join-Path $env:RUNNER_TEMP 'PortableGit-2.98.0-rc0-arm64.7z.exe'
    $gitDir = Join-Path $env:RUNNER_TEMP 'mxc-git'
    $uri = 'https://github.com/git-for-windows/git/releases/download/v2.98.0-rc0.windows.1/PortableGit-2.98.0-rc0-arm64.7z.exe'
    Invoke-WebRequest -Uri $uri -OutFile $gitArchive -TimeoutSec 120
    $gitHash = (Get-FileHash -Algorithm SHA256 $gitArchive).Hash.ToLowerInvariant()
    if ($gitHash -ne '9322a267d121d855433e1031a5194afcf327f77cadf53a8faf85ccd5b9e80971') {
        throw "Unexpected portable Git checksum: $gitHash"
    }
    & (Join-Path $env:ProgramFiles '7-Zip\7z.exe') x -y "-o$gitDir" $gitArchive
    Push-Location $gitDir
    try {
        # Upstream post-install can exit 1 after successfully deleting itself.
        $PSNativeCommandUseErrorActionPreference = $false
        .\post-install.bat
        if ($LASTEXITCODE -ne 0 -and ($LASTEXITCODE -ne 1 -or (Test-Path .\post-install.bat))) {
            throw "Portable Git post-install exited $LASTEXITCODE"
        }
    } finally {
        $PSNativeCommandUseErrorActionPreference = $true
        Pop-Location
    }
    $env:PATH = (Join-Path $gitDir 'cmd') + ';' + $env:PATH
    $env:AFT_TEST_WINDOWS_MXC_BASH = Join-Path $gitDir 'bin\bash.exe'
    & (Join-Path $gitDir 'cmd\git.exe') --version
    & $env:AFT_TEST_WINDOWS_MXC_BASH --version

    rustup run $toolchain cargo fetch --locked --target $target
    rustup run $toolchain cargo build --locked --offline --target $target -p aft-mxc-launch -j 2
    $guest = Join-Path $PWD "target/$target/debug/mxc-test-guest.exe"
    rustup run $toolchain rustc --edition 2021 --target $target crates/aft/tests/fixtures/windows_mxc_guest.rs -o $guest
    $env:AFT_TEST_WINDOWS_MXC_GUEST = $guest
    $env:AFT_MXC_LAUNCHER_DEBUG = '1'

    # Build the integration test binary once and run it directly, so each sample
    # measures the test itself rather than Cargo's freshness check.
    $json = rustup run $toolchain cargo test --locked --offline --target $target --features test-hooks `
        -p agent-file-tools --test integration -j 2 --no-run --message-format=json
    $exe = $json | ForEach-Object {
        try { $_ | ConvertFrom-Json -ErrorAction Stop } catch { $null }
    } | Where-Object {
        $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'integration' -and $_.executable
    } | Select-Object -Last 1 -ExpandProperty executable
    if (-not $exe -or -not (Test-Path -LiteralPath $exe)) {
        throw 'Cargo did not report the integration test executable.'
    }
    Write-ProbeSummary "integration test binary: $exe"
    return $exe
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

# Native PowerShell output in the build function would otherwise become part of
# its return value; show it and keep only the final line, the test executable.
$null = New-Item -ItemType Directory -Force $artifactDir, $dumpDir
$testExe = $null
Build-ProbeFixture | ForEach-Object { Write-Host $_; $testExe = $_ }
$logDir = Join-Path $artifactDir 'logs'
$stackdumpDir = Join-Path $artifactDir 'stackdumps'
$werReportDir = Join-Path $artifactDir 'wer-reports'
$null = New-Item -ItemType Directory -Force $logDir, $stackdumpDir, $werReportDir
$werRoot = 'HKLM:\SOFTWARE\Microsoft\Windows\Windows Error Reporting'
$werReportStores = @(
    (Join-Path $env:ProgramData 'Microsoft\Windows\WER\ReportArchive'),
    (Join-Path $env:ProgramData 'Microsoft\Windows\WER\ReportQueue'),
    (Join-Path $env:LOCALAPPDATA 'Microsoft\Windows\WER\ReportArchive'),
    (Join-Path $env:LOCALAPPDATA 'Microsoft\Windows\WER\ReportQueue')
)
$werService = Get-Service WerSvc -ErrorAction SilentlyContinue
Write-ProbeSummary "WER before probe: service=$($werService.Status)/$($werService.StartType) settings=$((Get-ItemProperty $werRoot -ErrorAction SilentlyContinue | Select-Object Disabled, DontShowUI | ConvertTo-Json -Compress))"

$maxRuns = 100
$maxFailures = 5
$runTimeoutMs = 300000
$failures = 0
$runs = 0
$werState = Save-RegistryState $werRoot @('Disabled', 'DontShowUI')
$dumpState = Save-RegistryState $werKey @($dumpSettings.Keys)
$serviceStartType = $werService.StartType
try {
    # Enable local dumps only for the sampling loop; the finally block restores
    # every value, the key itself and the service start type.
    New-ItemProperty -Path $werRoot -Name Disabled -Value 0 -PropertyType DWord -Force | Out-Null
    New-ItemProperty -Path $werRoot -Name DontShowUI -Value 1 -PropertyType DWord -Force | Out-Null
    $null = New-Item -Path $werKey -Force
    foreach ($name in $dumpSettings.Keys) {
        New-ItemProperty -Path $werKey -Name $name -Value $dumpSettings[$name].Value -PropertyType $dumpSettings[$name].Type -Force | Out-Null
    }
    if ($werService -and $werService.StartType -eq 'Disabled') { Set-Service WerSvc -StartupType Manual }
    [MxcStackdumpCollector]::Start([IO.Path]::GetTempPath(), $stackdumpDir)
    # The test binary runs outside cargo, so give it the variable cargo would set.
    $env:CARGO_MANIFEST_DIR = (Resolve-Path 'crates/aft').Path
    Push-Location (Join-Path $PWD 'crates/aft')
    try {
        while ($runs -lt $maxRuns -and $failures -lt $maxFailures) {
            $runs++
            $since = Get-Date
            $knownDumps = @(Get-ChildItem -LiteralPath $dumpDir -File | ForEach-Object Name)
            $knownStackdumps = @(Get-ChildItem -LiteralPath $stackdumpDir -File | ForEach-Object Name)
            $stdout = Join-Path $logDir ('run-{0:d3}.stdout.log' -f $runs)
            $stderr = Join-Path $logDir ('run-{0:d3}.stderr.log' -f $runs)
            $process = Start-Process -FilePath $testExe -NoNewWindow -PassThru `
                -RedirectStandardOutput $stdout -RedirectStandardError $stderr `
                -ArgumentList @($test, '--exact', '--test-threads=1', '--nocapture')
            $null = $process.Handle  # keeps the exit code readable after exit
            if (-not $process.WaitForExit($runTimeoutMs)) {
                & taskkill.exe /T /F /PID $process.Id | Out-Null
                $process.WaitForExit()
                $exit = 'timeout'
            } else {
                $exit = $process.ExitCode
            }
            Write-Host ('run {0}/{1}: test exit {2}; failures so far {3}' -f $runs, $maxRuns, $exit, ($failures + [int]($exit -ne 0)))
            if ($exit -eq 0) { continue }
            $failures++
            # WER and Cygwin can finish writing shortly after the test observes the exit.
            Start-Sleep -Seconds 5
            $output = (Get-Content -Raw -LiteralPath $stdout, $stderr -ErrorAction SilentlyContinue) -join "`n"
            $commandExit = [regex]::Matches($output, '"exit(?:_c|C)ode":\s*(-?\d+)') | ForEach-Object { [int64]$_.Groups[1].Value } | Select-Object -Unique
            $commandExit = @($commandExit | ForEach-Object { '{0} (0x{1:x8})' -f $_, ([int64]$_ -band 0xffffffffL) }) -join ', '
            $newDumps = @(Get-ChildItem -LiteralPath $dumpDir -File | Where-Object { $_.Name -notin $knownDumps } | ForEach-Object Name)
            $newStackdumps = @(Get-ChildItem -LiteralPath $stackdumpDir -File | Where-Object { $_.Name -notin $knownStackdumps } | ForEach-Object Name)
            $reports = foreach ($store in $werReportStores) {
                Get-ChildItem -LiteralPath $store -Directory -ErrorAction SilentlyContinue | Where-Object { $_.LastWriteTime -ge $since }
            }
            foreach ($report in $reports) {
                try {
                    Copy-Item -LiteralPath $report.FullName -Destination (Join-Path $werReportDir $report.Name) -Recurse -Force
                } catch {
                    Write-ProbeSummary "  could not copy WER report $($report.Name): $($_.Exception.Message)"
                }
            }
            Write-ProbeSummary ''
            Write-ProbeSummary ('FAILURE {0} at run {1}: test exit {2}; command exit {3}' -f $failures, $runs, $exit, $(if ($commandExit) { $commandExit } else { 'not in output' }))
            Write-ProbeSummary "  logs: $(Split-Path -Leaf $stdout), $(Split-Path -Leaf $stderr)"
            Write-ProbeSummary "  WER dumps (process.pid.dmp): $(if ($newDumps) { $newDumps -join ', ' } else { 'none' })"
            Write-ProbeSummary "  Cygwin stack dumps: $(if ($newStackdumps) { $newStackdumps -join ', ' } else { 'none' })"
            Write-ProbeSummary "  WER report folders: $(if ($reports) { ($reports | ForEach-Object Name) -join ', ' } else { 'none' })"
            foreach ($line in @(Get-CrashEvents $since)) { Write-ProbeSummary "  event: $line" }
            foreach ($name in $newDumps) {
                Write-ProbeSummary "  dump $name : $(Read-MinidumpFault (Join-Path $dumpDir $name))"
            }
        }
    } finally {
        Pop-Location
    }
} finally {
    [MxcStackdumpCollector]::Stop()
    Restore-RegistryState $dumpState
    Restore-RegistryState $werState
    if ($werService -and $serviceStartType -eq 'Disabled') { Set-Service WerSvc -StartupType Disabled }
    Write-ProbeSummary "WER settings restored: $((Get-ItemProperty $werRoot -ErrorAction SilentlyContinue | Select-Object Disabled, DontShowUI | ConvertTo-Json -Compress)); LocalDumps key present=$(Test-Path $werKey)"
}

Write-ProbeSummary ''
Write-ProbeSummary "MXC Git Bash samples: $failures failed of $runs run (limit $maxRuns runs or $maxFailures failures)"

# A debugger stack names the faulting function as well as the module. The
# image may not include one; the minidump summary above still names the module.
$debugger = Find-Debugger
$allDumps = @(Get-ChildItem -LiteralPath $dumpDir -Filter *.dmp -File)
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
if ($env:GITHUB_STEP_SUMMARY) {
    Add-Content -LiteralPath $env:GITHUB_STEP_SUMMARY -Value ("``````text`n" + (Get-Content -Raw -LiteralPath $summary) + "``````") -Encoding utf8
}
if ($failures -gt 0) {
    throw "Reproduced $failures Git Bash failure(s) in $runs runs; see the uploaded summary and dumps."
}
