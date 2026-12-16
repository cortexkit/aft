$ErrorActionPreference = 'Stop'
# Every sample is expected to return its child's status, including crash statuses.
$PSNativeCommandUseErrorActionPreference = $false

$cell = if ($env:PROBE_CELL) { $env:PROBE_CELL } else { 'unknown' }
$iterations = if ($env:PROBE_ITERATIONS) { [int]$env:PROBE_ITERATIONS } else { 300 }
if ($iterations -lt 1) { throw 'PROBE_ITERATIONS must be positive.' }
$accessViolation = [int32]-1073741819
$perLaunchTimeoutMs = 20000
$target = 'aarch64-pc-windows-msvc'
$toolchain = "stable-$target"
$armMarkers = [ordered]@{
    direct = 'bash_builtin_printf'
    production_mxc = 'bash_builtin_printf'
    lowlevel_mxc = 'bash_builtin_printf'
    lowlevel_cmd_mxc = 'cmd_builtin_echo'
    lowlevel_native_mxc = 'native_main_stdout'
    lowlevel_sh_mxc = 'bash_builtin_printf'
    lowlevel_msys_echo_mxc = 'msys_echo_stdout'
}
$armNames = @($armMarkers.Keys)
$earlyMarker = 'MXC_PROBE_STARTED'
$artifactDir = Join-Path $env:RUNNER_TEMP 'mxc-git-bash-av-probe'
$werDumpDir = Join-Path $artifactDir 'dumps\wer'
$procDumpDir = Join-Path $artifactDir 'dumps\procdump'
$stackdumpDir = Join-Path $artifactDir 'stackdumps'
$werReportDir = Join-Path $artifactDir 'wer-reports'
$logDir = Join-Path $artifactDir 'logs'
$supportDir = Join-Path $env:RUNNER_TEMP "mxc-git-bash-av-host-tools-$cell"
$runRoot = Join-Path $env:RUNNER_TEMP "mxc-git-bash-av-run-cell-$cell"
$workDir = Join-Path $runRoot 'cwd'
# The production task child restores TEMP and TMP from TMPDIR only for a directory
# named mxc-temp. This keeps Bash's temporary files in the writable probe directory.
$tempDir = Join-Path $runRoot 'mxc-temp'
$summary = Join-Path $artifactDir 'summary.txt'
$launchLog = Join-Path $artifactDir 'launches.jsonl'
$captureLog = Join-Path $artifactDir 'capture-launches.jsonl'
$jobResult = Join-Path $artifactDir 'job-result.txt'
$null = New-Item -ItemType Directory -Force $werDumpDir, $procDumpDir, $stackdumpDir, $werReportDir, $logDir, $supportDir, $workDir, $tempDir
$stats = @{}
foreach ($arm in $armNames) {
    $stats[$arm] = [pscustomobject]@{
        Launches = 0; Crashes = 0; Failures = 0; Timeouts = 0; Nonzero = 0
        MissingMarker = 0; CrashesWithoutMarker = 0; TotalMs = 0.0; CrashTimings = @()
    }
}

function Write-ProbeLog([string]$message) {
    Write-Host $message
    Add-Content -LiteralPath $summary -Value $message -Encoding utf8
}

# Match the quoting used by AFT when it constructs the container command line.
function Quote-WindowsArg([string]$value) {
    $quoted = [Text.StringBuilder]::new()
    $null = $quoted.Append('"')
    $slashes = 0
    foreach ($character in $value.ToCharArray()) {
        if ($character -eq [char]92) {
            $slashes++
            continue
        }
        $count = if ($character -eq '"') { 2 * $slashes + 1 } else { $slashes }
        if ($count -gt 0) { $null = $quoted.Append([char]92, $count) }
        $null = $quoted.Append($character)
        $slashes = 0
    }
    if ($slashes -gt 0) { $null = $quoted.Append([char]92, 2 * $slashes) }
    $null = $quoted.Append('"')
    return $quoted.ToString()
}

# Preserve the exact pre-probe registry values so this diagnostic has no lasting
# effect when it is run on a developer machine instead of a disposable VM.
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
    if ($null -eq $state) { return }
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

function Invoke-Sample([string]$arm, [int]$ordinal, [int]$sequence, [string]$payload, [switch]$capturePass) {
    foreach ($path in @($cancelFile, $exitFile, $failureFile)) {
        Remove-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue
    }
    $psi = [Diagnostics.ProcessStartInfo]::new()
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.WorkingDirectory = $workDir
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.RedirectStandardInput = $arm -ne 'direct'
    switch ($arm) {
        'direct' {
            $psi.FileName = $bash
            foreach ($argument in @('--noprofile', '--norc', '-c', $bashCommand)) {
                $psi.ArgumentList.Add($argument)
            }
        }
        'production_mxc' {
            $psi.FileName = $aft
            foreach ($argument in @('sandbox-launch', '--mxc-stdin')) { $psi.ArgumentList.Add($argument) }
        }
        'lowlevel_*' {
            $psi.FileName = $launcher
            $psi.ArgumentList.Add('--launch')
        }
        default { throw "Unknown probe arm: $arm" }
    }
    foreach ($name in $environment.Keys) { $psi.Environment[$name] = $environment[$name] }

    $process = [Diagnostics.Process]::new()
    $process.StartInfo = $psi
    $watch = [Diagnostics.Stopwatch]::new()
    $stdoutTask = $null
    $stderrTask = $null
    $stdout = ''
    $stderr = ''
    $exitCode = $null
    $hostPid = $null
    $timedOut = $false
    $launchError = ''
    $startedAt = [DateTimeOffset]::UtcNow
    $watch.Start()
    try {
        $null = $process.Start()
        $hostPid = $process.Id
        $stdoutTask = $process.StandardOutput.ReadToEndAsync()
        $stderrTask = $process.StandardError.ReadToEndAsync()
        if ($arm -ne 'direct') {
            $process.StandardInput.Write($payload)
            $process.StandardInput.Close()
        }
        if (-not $process.WaitForExit($perLaunchTimeoutMs)) {
            $timedOut = $true
            if ($arm -ne 'direct') {
                Set-Content -LiteralPath $cancelFile -Value 'timeout' -Encoding ascii
                # Let the MXC launcher kill its container before escalating.
                $null = $process.WaitForExit(3000)
            }
            if (-not $process.HasExited) {
                & taskkill.exe /T /F /PID $process.Id *> $null
            }
            if (-not $process.WaitForExit(5000)) { $process.Kill() }
        }
        $process.WaitForExit()
        $exitCode = $process.ExitCode
    } catch {
        $launchError = $_.Exception.Message
    } finally {
        $watch.Stop()
        try { if ($stdoutTask) { $stdout = $stdoutTask.Result } } catch { $launchError += " stdout=$($_.Exception.Message)" }
        try { if ($stderrTask) { $stderr = $stderrTask.Result } } catch { $launchError += " stderr=$($_.Exception.Message)" }
        $process.Dispose()
    }

    $durationMs = [math]::Round($watch.Elapsed.TotalMilliseconds, 3)
    $crash = -not $timedOut -and $null -ne $exitCode -and $exitCode -eq $accessViolation
    $markerKind = $armMarkers[$arm]
    $marker = if ($markerKind -eq 'bash_builtin_printf') {
        $stdout -match '(?m)^MXC_GIT_BASH 5\.'
    } else {
        $stdout -match "(?m)^$earlyMarker\r?$"
    }
    $crashProgress = if (-not $crash) { $null } elseif ($marker) { 'marker_observed' } else { 'no_marker_observed' }
    $failed = $timedOut -or $crash -or $launchError -or $null -eq $exitCode -or $exitCode -ne 0 -or -not $marker
    $exitHex = if ($null -ne $exitCode) { '0x{0:x8}' -f ([uint32]([int64]$exitCode -band 0xffffffffL)) } else { 'not-available' }
    $record = [ordered]@{
        cell = $cell; sequence = $sequence; arm = $arm; ordinal = $ordinal; image_path = $armImages[$arm]
        started_utc = $startedAt.ToString('o'); completed_utc = [DateTimeOffset]::UtcNow.ToString('o')
        host_process_id = $hostPid; exit_code = $exitCode; exit_hex = $exitHex
        duration_ms = $durationMs; timed_out = $timedOut; access_violation = $crash
        marker_kind = $markerKind; marker_found = [bool]$marker; crash_progress = $crashProgress
        failed = [bool]$failed; launch_error = $launchError
        stdout = $stdout; stderr = $stderr; stackdumps = @()
    }
    $stackdumps = @(Get-ChildItem -LiteralPath $workDir -Filter '*.stackdump' -File -ErrorAction SilentlyContinue)
    foreach ($stackdump in $stackdumps) {
        $name = '{0}{1:d4}-{2}-{3}' -f $(if ($capturePass) { 'capture-' }), $sequence, $arm, $stackdump.Name
        Copy-Item -LiteralPath $stackdump.FullName -Destination (Join-Path $stackdumpDir $name) -Force
        Remove-Item -LiteralPath $stackdump.FullName -Force -ErrorAction SilentlyContinue
        $record.stackdumps += $name
    }
    $sampleLog = if ($capturePass) { $captureLog } else { $launchLog }
    Add-Content -LiteralPath $sampleLog -Value ($record | ConvertTo-Json -Compress -Depth 6) -Encoding utf8
    if ($capturePass) { return $record }

    $stats[$arm].Launches++
    $stats[$arm].TotalMs += $durationMs
    if ($crash) {
        $stats[$arm].Crashes++
        $stats[$arm].CrashTimings += [pscustomobject]@{
            Arm = $arm; Ordinal = $ordinal; Sequence = $sequence; DurationMs = $durationMs; Progress = $crashProgress
        }
        if (-not $marker) { $stats[$arm].CrashesWithoutMarker++ }
    }
    if ($failed) { $stats[$arm].Failures++ }
    if ($timedOut) { $stats[$arm].Timeouts++ }
    if ($null -ne $exitCode -and $exitCode -ne 0) { $stats[$arm].Nonzero++ }
    if (-not $marker) { $stats[$arm].MissingMarker++ }
    if ($crash) {
        Write-ProbeLog "ACCESS_VIOLATION cell=$cell arm=$arm ordinal=$ordinal sequence=$sequence duration_ms=$durationMs exit=$exitCode hex=$exitHex progress=$crashProgress"
    }
}

$dumpWriterSource = Join-Path $supportDir 'msys_dump_writer.rs'
$dumpWriter = Join-Path $supportDir 'msys-dump-writer.exe'
# error_start supplies the executable name and PID. Attaching lets the MSYS
# runtime finish its fault path after the dump; detaching preserves its real exit
# status instead of relabelling every fatal error as this probe's access violation.
@'
use std::fs::OpenOptions;
use std::os::windows::io::AsRawHandle;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

type Handle = *mut core::ffi::c_void;
#[link(name = "dbghelp")]
extern "system" {
    fn MiniDumpWriteDump(
        process: Handle,
        process_id: u32,
        file: Handle,
        dump_type: u32,
        exception: *const core::ffi::c_void,
        user_streams: *const core::ffi::c_void,
        callback: *const core::ffi::c_void,
    ) -> i32;
}
#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, process_id: u32) -> Handle;
    fn TerminateProcess(process: Handle, exit_code: u32) -> i32;
    fn DebugActiveProcess(process_id: u32) -> i32;
    fn DebugActiveProcessStop(process_id: u32) -> i32;
    fn CloseHandle(handle: Handle) -> i32;
}

fn main() {
    let mut args = std::env::args().skip(1);
    let program = args.next().unwrap_or_else(|| "unknown".to_string());
    let pid = args.next().and_then(|value| value.parse::<u32>().ok())
        .unwrap_or_else(|| { eprintln!("usage: msys-dump-writer <program> <pid>"); std::process::exit(2) });
    // QUERY_INFORMATION | VM_READ | DUP_HANDLE | TERMINATE
    let process = unsafe { OpenProcess(0x0400 | 0x0010 | 0x0040 | 0x0001, 0, pid) };
    if process.is_null() {
        eprintln!("OpenProcess({pid}) failed: {}", std::io::Error::last_os_error());
        std::process::exit(1);
    }
    if unsafe { DebugActiveProcess(pid) } == 0 {
        eprintln!("DebugActiveProcess({pid}) failed: {}", std::io::Error::last_os_error());
        unsafe {
            // Do not manufacture an access-violation status if collection fails.
            TerminateProcess(process, 1);
            CloseHandle(process);
        }
        std::process::exit(1);
    }
    let outcome = (|| -> Result<(), String> {
        let dump_count = std::fs::read_dir(env!("MXC_PROBE_DUMP_DIR"))
            .map_err(|error| error.to_string())?
            .filter_map(Result::ok)
            .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "dmp"))
            .count();
        if dump_count >= 20 {
            return Err("dump limit reached; skipping an additional full dump".to_string());
        }
        let millis = SystemTime::now().duration_since(UNIX_EPOCH)
            .map_err(|error| error.to_string())?.as_millis();
        let path = PathBuf::from(env!("MXC_PROBE_DUMP_DIR"))
            .join(format!("bash.exe.{pid}.msys-{millis}.dmp"));
        let file = OpenOptions::new().write(true).create_new(true).open(&path)
            .map_err(|error| format!("create {}: {error}", path.display()))?;
        // DumpType 2 is MiniDumpWithFullMemory, matching WER LocalDumps below.
        let ok = unsafe {
            MiniDumpWriteDump(process, pid, file.as_raw_handle(), 2,
                std::ptr::null(), std::ptr::null(), std::ptr::null())
        };
        if ok == 0 {
            return Err(format!("MiniDumpWriteDump failed: {}", std::io::Error::last_os_error()));
        }
        println!("dumped {program} pid {pid} to {}", path.display());
        Ok(())
    })();
    let detached = unsafe { DebugActiveProcessStop(pid) };
    if detached == 0 {
        eprintln!("DebugActiveProcessStop({pid}) failed: {}", std::io::Error::last_os_error());
        unsafe { TerminateProcess(process, 1); }
    }
    unsafe { CloseHandle(process); }
    if let Err(error) = outcome {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
'@ | Set-Content -LiteralPath $dumpWriterSource -Encoding utf8

$probeError = $null
$samplingCompleted = $false
$since = Get-Date
$werRoot = 'HKLM:\SOFTWARE\Microsoft\Windows\Windows Error Reporting'
$werKey = Join-Path $werRoot 'LocalDumps\bash.exe'
$dumpSettings = @{
    DumpFolder = @{ Value = $dumpDir; Type = 'ExpandString' }
    DumpType = @{ Value = 2; Type = 'DWord' }
    DumpCount = @{ Value = 20; Type = 'DWord' }
}
$werState = $null
$dumpState = $null
$werService = Get-Service WerSvc -ErrorAction SilentlyContinue
$serviceStartType = if ($werService) { [string]$werService.StartType } else { 'missing' }
$serviceWasRunning = $werService -and $werService.Status -eq 'Running'
$cancelFile = Join-Path $runRoot 'cancel'
$exitFile = Join-Path $runRoot 'exit'
$failureFile = Join-Path $runRoot 'failure'

try {
    $os = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
    Write-ProbeLog "MXC Git Bash access violation probe v3 cell=$cell iterations_per_arm=$iterations"
    Write-ProbeLog "OS build=$($os.CurrentBuildNumber).$($os.UBR) runner_arch=$env:RUNNER_ARCH"
    Write-ProbeLog 'arms: direct=portable bin/bash.exe; production_mxc=aft sandbox-launch --mxc-stdin (task child starts bash.exe); lowlevel_mxc=aft-mxc-launch --launch (bash.exe is the container process)'
    Write-ProbeLog "WER before probe: service=$($werService.Status)/$($werService.StartType)"
    git log -1
    if ($LASTEXITCODE -ne 0) { throw "git log exited $LASTEXITCODE" }

    # Match scripts/windows-mxc-backend.ps1 so these arms use the same Git build
    # and installation steps as the run that originally reproduced the crash.
    $gitArchive = Join-Path $env:RUNNER_TEMP 'PortableGit-2.98.0-rc0-arm64.7z.exe'
    $gitDir = Join-Path $env:RUNNER_TEMP 'mxc-git'
    Invoke-WebRequest -Uri 'https://github.com/git-for-windows/git/releases/download/v2.98.0-rc0.windows.1/PortableGit-2.98.0-rc0-arm64.7z.exe' -OutFile $gitArchive -TimeoutSec 120
    $gitHash = (Get-FileHash -Algorithm SHA256 $gitArchive).Hash.ToLowerInvariant()
    if ($gitHash -ne '9322a267d121d855433e1031a5194afcf327f77cadf53a8faf85ccd5b9e80971') {
        throw "Unexpected portable Git checksum: $gitHash"
    }
    & (Join-Path $env:ProgramFiles '7-Zip\7z.exe') x -y "-o$gitDir" $gitArchive
    if ($LASTEXITCODE -ne 0) { throw "Portable Git extraction exited $LASTEXITCODE" }
    Push-Location $gitDir
    try {
        .\post-install.bat
        if ($LASTEXITCODE -ne 0 -and ($LASTEXITCODE -ne 1 -or (Test-Path .\post-install.bat))) {
            throw "Portable Git post-install exited $LASTEXITCODE"
        }
    } finally {
        Pop-Location
    }
    $bash = Join-Path $gitDir 'bin\bash.exe'
    $bashCommand = 'printf ''MXC_GIT_BASH %s\n'' "$BASH_VERSION"'
    & (Join-Path $gitDir 'cmd\git.exe') --version
    if ($LASTEXITCODE -ne 0) { throw "Portable git --version exited $LASTEXITCODE" }

    $env:MXC_PROBE_DUMP_DIR = $dumpDir
    rustup run $toolchain rustc --edition 2021 --target $target $dumpWriterSource -o $dumpWriter
    $writerBuildExit = $LASTEXITCODE
    Remove-Item Env:MXC_PROBE_DUMP_DIR -ErrorAction SilentlyContinue
    if ($writerBuildExit -ne 0) { throw "MSYS dump writer build exited $writerBuildExit" }
    rustup run $toolchain cargo fetch --locked --target $target
    if ($LASTEXITCODE -ne 0) { throw "cargo fetch exited $LASTEXITCODE" }
    # Production binaries intentionally omit test-hooks and use only the fetched cache.
    rustup run $toolchain cargo build --locked --offline --target $target -p aft-mxc-launch -j 2
    if ($LASTEXITCODE -ne 0) { throw "aft-mxc-launch build exited $LASTEXITCODE" }
    rustup run $toolchain cargo build --locked --offline --target $target -p agent-file-tools --bin aft -j 2
    if ($LASTEXITCODE -ne 0) { throw "aft build exited $LASTEXITCODE" }
    $launcher = Join-Path $PWD "target/$target/debug/aft-mxc-launch.exe"
    $aft = Join-Path $PWD "target/$target/debug/aft.exe"
    $support = & $aft sandbox-launch --support
    if ($LASTEXITCODE -ne 0) { throw "aft sandbox-launch --support exited $LASTEXITCODE" }
    Write-ProbeLog "sandbox support: $($support -join ' ')"
    $supportStatus = ($support -join "`n") | ConvertFrom-Json
    if (-not $supportStatus.supported) { throw "MXC is unsupported: $($supportStatus.reason)" }

    $environment = [ordered]@{
        SystemRoot = $env:SystemRoot
        WINDIR = $env:SystemRoot
        COMSPEC = $env:ComSpec
        PATH = (Join-Path $gitDir 'cmd') + ';' + (Join-Path $gitDir 'bin') + ';' + (Join-Path $env:SystemRoot 'System32') + ';' + $env:SystemRoot
        HOME = $workDir
        # MXC refuses a container whose explicit environment lacks LOCALAPPDATA;
        # AFT's own launches pass these through from the host environment.
        LOCALAPPDATA = $env:LOCALAPPDATA
        APPDATA = $env:APPDATA
        USERPROFILE = $env:USERPROFILE
        TEMP = $tempDir
        TMP = $tempDir
        TMPDIR = $tempDir
        MSYS = "error_start:$dumpWriter"
        LC_ALL = 'C'
    }
    $environmentArray = @(foreach ($name in $environment.Keys) { "$name=$($environment[$name])" })
    $commandLine = (@($bash, '--noprofile', '--norc', '-c', $bashCommand) | ForEach-Object { Quote-WindowsArg $_ }) -join ' '
    $profile = [ordered]@{
        v = 7; mode = 'strict'; worker_jail = $false; keychain_deny = @(); deny_prefixes = @()
        data_policy = @{ deny = @(); read_allow = @(); read_files = @($dumpWriter); write_allow = @(); read_metadata_allow = @() }
        writable_roots = @($workDir, $tempDir, $dumpDir); writable_files = @()
        write_deny = @(); write_deny_nested = @(); read_allow = @($gitDir); read_allow_listed = @()
        read_deny = @(); socket_deny = @(); loopback_tcp_connect_deny = @(); cache_roots = @(); temp_dir = $tempDir
    }
    $productionPayload = [ordered]@{
        profile = $profile; command_line = $commandLine; capture_pipes = $true; cwd = $workDir
        environment = $environmentArray; memory_mib = $null
        cancel = $cancelFile; exit = $exitFile; failure = $failureFile
    } | ConvertTo-Json -Compress -Depth 12
    $lowlevelPayload = [ordered]@{
        protocol = 1; capture_pipes = $true; memory_mib = $null
        cancel = $cancelFile; exit = $exitFile; failure = $failureFile
        request = [ordered]@{
            version = '1.0.0'; containment = 'processcontainer'
            process = [ordered]@{ commandLine = $commandLine; cwd = $workDir; env = $environmentArray; inheritDefaultEnv = $false }
            filesystem = @{ readwritePaths = @($workDir, $tempDir, $dumpDir); readonlyPaths = @($gitDir, $dumpWriter); deniedPaths = @() }
            network = @{ egress = @{ default = 'allow' }; ingress = @{ default = 'deny'; hostLoopback = 'allow' } }
            ui = @{ disable = $false }
        }
    } | ConvertTo-Json -Compress -Depth 12
    Set-Content -LiteralPath (Join-Path $logDir 'production-payload.json') -Value $productionPayload -Encoding utf8
    Set-Content -LiteralPath (Join-Path $logDir 'lowlevel-payload.json') -Value $lowlevelPayload -Encoding utf8

    if (-not $werService) { throw 'WerSvc is missing; crash collection cannot be configured.' }
    $werState = Save-RegistryState $werRoot @('Disabled', 'DontShowUI')
    $dumpState = Save-RegistryState $werKey @($dumpSettings.Keys)
    New-ItemProperty -Path $werRoot -Name Disabled -Value 0 -PropertyType DWord -Force | Out-Null
    New-ItemProperty -Path $werRoot -Name DontShowUI -Value 1 -PropertyType DWord -Force | Out-Null
    $null = New-Item -Path $werKey -Force
    foreach ($name in $dumpSettings.Keys) {
        New-ItemProperty -Path $werKey -Name $name -Value $dumpSettings[$name].Value -PropertyType $dumpSettings[$name].Type -Force | Out-Null
    }
    if ($werService.StartType -eq 'Disabled') { Set-Service WerSvc -StartupType Manual }
    Start-Service WerSvc -ErrorAction Stop
    $werService.WaitForStatus('Running', [timespan]::FromSeconds(30))
    Write-ProbeLog "WER configured: service=Running LocalDumps_bash.exe DumpType=2 DumpCount=20 folder=$dumpDir"
    Write-ProbeLog "MSYS error_start=$dumpWriter; both settings are active before sample 1"
    $since = Get-Date

    $sequence = 0
    for ($iteration = 1; $iteration -le $iterations; $iteration++) {
        foreach ($arm in $armNames) {
            $sequence++
            $payload = switch ($arm) {
                'production_mxc' { $productionPayload }
                'lowlevel_mxc' { $lowlevelPayload }
                default { '' }
            }
            Invoke-Sample $arm $iteration $sequence $payload
        }
        if ($iteration % 25 -eq 0 -or $iteration -eq 1) {
            Write-Host "cell=$cell completed $iteration/$iterations interleaved rounds ($sequence launches)"
        }
    }
    $samplingCompleted = $true
} catch {
    $probeError = $_
    Write-ProbeLog "probe error: $($_.Exception.Message)"
}
finally {
    # WER can finish its write just after the launcher observes the child exit.
    Start-Sleep -Seconds 3
    try {
        Restore-RegistryState $dumpState
        Restore-RegistryState $werState
        if ($werService) {
            if ($serviceStartType -eq 'Disabled') { Set-Service WerSvc -StartupType Disabled }
            if (-not $serviceWasRunning) { Stop-Service WerSvc -ErrorAction SilentlyContinue }
        }
    } catch {
        Write-ProbeLog "WER restore error: $($_.Exception.Message)"
        if (-not $probeError) { $probeError = $_ }
    }

    $werReportStores = @(
        (Join-Path $env:ProgramData 'Microsoft\Windows\WER\ReportArchive'),
        (Join-Path $env:ProgramData 'Microsoft\Windows\WER\ReportQueue'),
        (Join-Path $env:LOCALAPPDATA 'Microsoft\Windows\WER\ReportArchive'),
        (Join-Path $env:LOCALAPPDATA 'Microsoft\Windows\WER\ReportQueue')
    )
    $reports = @(foreach ($store in $werReportStores) {
        Get-ChildItem -LiteralPath $store -Directory -ErrorAction SilentlyContinue | Where-Object { $_.LastWriteTime -ge $since }
    })
    foreach ($report in $reports) {
        try {
            $destination = Join-Path $werReportDir "$($report.Parent.Name)-$($report.Name)"
            Copy-Item -LiteralPath $report.FullName -Destination $destination -Recurse -Force
        } catch {
            Write-ProbeLog "could not copy WER report $($report.Name): $($_.Exception.Message)"
        }
    }

    $eventLines = @()
    try {
        $filter = @{ LogName = 'Application'; ProviderName = @('Application Error', 'Windows Error Reporting'); StartTime = $since }
        $events = @(Get-WinEvent -FilterHashtable $filter -ErrorAction Stop)
        foreach ($event in $events) {
            if ($event.ProviderName -eq 'Application Error') {
                $fields = @{}
                foreach ($field in ([xml]$event.ToXml()).Event.EventData.Data) { $fields[$field.Name] = $field.'#text' }
                if ($fields.AppName -notin @('bash.exe', 'aft.exe', 'aft-mxc-launch.exe')) { continue }
                $module = [IO.Path]::GetFileName($fields.ModuleName)
                $eventLines += "time=$($event.TimeCreated.ToString('o')) application=$($fields.AppName) module=$module exception=$($fields.ExceptionCode) offset=$($fields.FaultingOffset)"
            } elseif ($event.Message -match 'bash\.exe|aft-mxc-launch\.exe|aft\.exe') {
                $eventLines += "time=$($event.TimeCreated.ToString('o')) provider=WindowsErrorReporting id=$($event.Id) message=$($event.Message -replace '\r?\n', ' | ')"
            }
        }
    } catch {
        $eventLines += "event query: $($_.FullyQualifiedErrorId)"
    }
    if ($eventLines.Count -eq 0) { $eventLines = @('no matching Application Error or WER events') }
    Set-Content -LiteralPath (Join-Path $artifactDir 'crash-events.txt') -Value $eventLines -Encoding utf8

    $allDumps = @(Get-ChildItem -LiteralPath $dumpDir -Filter '*.dmp' -File -ErrorAction SilentlyContinue)
    $msysDumps = @($allDumps | Where-Object { $_.Name -like '*.msys-*.dmp' })
    $allStackdumps = @(Get-ChildItem -LiteralPath $stackdumpDir -File -ErrorAction SilentlyContinue)
    Write-ProbeLog "crash artifacts: dumps=$($allDumps.Count) msys_error_start_dumps=$($msysDumps.Count) stackdumps=$($allStackdumps.Count) wer_report_folders=$($reports.Count)"
    foreach ($line in $eventLines) { Write-ProbeLog "event: $line" }
    # Upload raw dumps only; CI does not inspect them, resolve addresses to function
    # names, or attach a debugger.

    $result = if ($probeError) { 'failed' } elseif ($samplingCompleted) { 'completed' } else { 'failed' }
    $resultLines = @("cell=$cell result=$result sampling_completed=$samplingCompleted iterations_per_arm=$iterations total_launches=$($stats.direct.Launches + $stats.production_mxc.Launches + $stats.lowlevel_mxc.Launches)")
    foreach ($arm in $armNames) {
        $mean = if ($stats[$arm].Launches -gt 0) { [math]::Round($stats[$arm].TotalMs / $stats[$arm].Launches, 3) } else { 0 }
        $resultLines += "cell=$cell arm=$arm launches=$($stats[$arm].Launches) crashes=$($stats[$arm].Crashes) failures=$($stats[$arm].Failures) timeouts=$($stats[$arm].Timeouts) nonzero_exits=$($stats[$arm].Nonzero) missing_marker=$($stats[$arm].MissingMarker) mean_duration_ms=$mean"
    }
    $crashTimings = @($stats.Values | ForEach-Object { $_.CrashTimings } | Sort-Object Sequence)
    if ($crashTimings.Count -eq 0) {
        $resultLines += "cell=$cell crash_timings=none"
    } else {
        foreach ($crash in $crashTimings) {
            $resultLines += "cell=$cell crash=0xC0000005 arm=$($crash.Arm) ordinal=$($crash.Ordinal) sequence=$($crash.Sequence) duration_ms=$($crash.DurationMs)"
        }
    }
    $resultLines += "cell=$cell artifacts=dumps:$($allDumps.Count),msys_dumps:$($msysDumps.Count),stackdumps:$($allStackdumps.Count),wer_reports:$($reports.Count) samples=launches.jsonl"
    Set-Content -LiteralPath $jobResult -Value $resultLines -Encoding utf8
    foreach ($line in $resultLines) {
        Write-Host $line
        Add-Content -LiteralPath $summary -Value "job result: $line" -Encoding utf8
    }
}

if ($probeError) {
    throw "The probe wrapper failed: $($probeError.Exception.Message)"
}
