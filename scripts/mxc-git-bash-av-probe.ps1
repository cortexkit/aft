$ErrorActionPreference = 'Stop'
# Every sample is expected to return its child's status, including crash statuses.
$PSNativeCommandUseErrorActionPreference = $false

$cell = if ($env:PROBE_CELL) { $env:PROBE_CELL } else { 'unknown' }
$iterations = if ($env:PROBE_ITERATIONS) { [int]$env:PROBE_ITERATIONS } else { 300 }
if ($iterations -lt 1) { throw 'PROBE_ITERATIONS must be positive.' }
# The ProcDump pass runs after sampling and stops at whichever limit comes first.
$captureLaunchLimit = if ($env:PROBE_CAPTURE_LAUNCHES) { [int]$env:PROBE_CAPTURE_LAUNCHES } else { 300 }
$captureMinutes = if ($env:PROBE_CAPTURE_MINUTES) { [double]$env:PROBE_CAPTURE_MINUTES } else { 10 }
$captureArmSetting = if ($env:PROBE_CAPTURE_ARM) { $env:PROBE_CAPTURE_ARM } else { 'auto' }
$accessViolation = [int32]-1073741819
$perLaunchTimeoutMs = 20000
$target = 'aarch64-pc-windows-msvc'
$toolchain = "stable-$target"
# Which output proves the launched program got far enough to write to its stdout pipe:
# - bash_builtin_printf: Bash's printf builtin ran after shell start-up and option parsing.
# - cmd_builtin_echo / native_main_stdout: the program's own code wrote the early marker.
# - msys_echo_stdout: coreutils echo.exe wrote the early marker. stdout is a pipe, so the
#   MSYS C library buffers it until exit; a missing marker means the crash came before
#   echo's exit-time flush, which includes but does not strictly prove a pre-main crash.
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
$nativeProbeName = 'mxc-native-probe.exe'
# WER LocalDumps is keyed by image file name. These are every image the arms start,
# including the launchers, so a crash in any process of a sample is dumped.
$werImages = @('bash.exe', 'sh.exe', 'echo.exe', 'cmd.exe', $nativeProbeName, 'aft.exe', 'aft-mxc-launch.exe')
$artifactDir = Join-Path $env:RUNNER_TEMP 'mxc-git-bash-av-probe'
# WER and ProcDump write from outside the container, so their folders are never
# granted to the container. Only the MSYS error_start writer runs inside it.
$werDumpDir = Join-Path $artifactDir 'dumps\wer'
$procDumpDir = Join-Path $artifactDir 'dumps\procdump'
$msysDumpDir = Join-Path $artifactDir 'dumps\msys'
$stackdumpDir = Join-Path $artifactDir 'stackdumps'
$werReportDir = Join-Path $artifactDir 'wer-reports'
$symbolizedDir = Join-Path $artifactDir 'symbolized'
$logDir = Join-Path $artifactDir 'logs'
$supportDir = Join-Path $env:RUNNER_TEMP "mxc-git-bash-av-host-tools-$cell"
$runRoot = Join-Path $env:RUNNER_TEMP "mxc-git-bash-av-run-cell-$cell"
$workDir = Join-Path $runRoot 'cwd'
# The production task child restores TEMP and TMP from TMPDIR only for a directory
# named mxc-temp. This keeps Bash's temporary files in the writable probe directory.
$tempDir = Join-Path $runRoot 'mxc-temp'
$captureScratch = Join-Path $runRoot 'procdump-output'
$summary = Join-Path $artifactDir 'summary.txt'
$launchLog = Join-Path $artifactDir 'launches.jsonl'
$captureLog = Join-Path $artifactDir 'capture-launches.jsonl'
$jobResult = Join-Path $artifactDir 'job-result.txt'
$null = New-Item -ItemType Directory -Force $werDumpDir, $procDumpDir, $msysDumpDir, $stackdumpDir, $werReportDir, $symbolizedDir, $logDir, $supportDir, $workDir, $tempDir, $captureScratch
$stats = @{}
foreach ($arm in $armNames) {
    $stats[$arm] = [pscustomobject]@{
        Launches = 0; Crashes = 0; Failures = 0; Timeouts = 0; Nonzero = 0
        MissingMarker = 0; CrashesWithoutMarker = 0; TotalMs = 0.0; CrashTimings = @()
    }
}
$captureStats = $null
$symbolizedLines = @()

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

function Join-CommandLine([string[]]$parts) {
    return ($parts | ForEach-Object { Quote-WindowsArg $_ }) -join ' '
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
    switch -Wildcard ($arm) {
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
    # The ProcDump pass adds its own fields before writing the record.
    if ($capturePass) { return $record }
    Add-Content -LiteralPath $launchLog -Value ($record | ConvertTo-Json -Compress -Depth 6) -Encoding utf8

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
        let image = std::path::Path::new(&program).file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".to_string());
        let path = PathBuf::from(env!("MXC_PROBE_DUMP_DIR"))
            .join(format!("{image}.{pid}.msys-{millis}.dmp"));
        let file = OpenOptions::new().write(true).create_new(true).open(&path)
            .map_err(|error| format!("create {}: {error}", path.display()))?;
        // DumpType 2 is MiniDumpWithFullMemory, matching WER LocalDumps and ProcDump -ma.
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

$nativeProbeSource = Join-Path $supportDir 'mxc_native_probe.rs'
$nativeProbe = Join-Path $supportDir $nativeProbeName
# A console program with no MSYS runtime: it writes the early marker as its first
# action in main. The C runtime is linked statically so the image loads no CRT DLL.
@'
use std::io::Write;

fn main() {
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(b"MXC_PROBE_STARTED\n");
    let _ = stdout.flush();
}
'@ | Set-Content -LiteralPath $nativeProbeSource -Encoding utf8

# ProcDump runs on the host, outside the container. It attaches as a debugger to the
# next process with the arm's image name, then that arm is launched once. ProcDump -w
# polls for the process, so a process that crashes before ProcDump attaches is missed;
# procdump_attached in each capture record shows how often the attach happened.
function Invoke-CapturePass([string]$arm, [string]$payload) {
    $imageName = [IO.Path]::GetFileName($armImages[$arm])
    $script:captureStats = [ordered]@{
        Arm = $arm; Image = $imageName; Launches = 0; Crashes = 0; Attached = 0; MonitorNotReady = 0
        CrashesWithDump = 0; CrashDumps = 0; CleanLaunchesWithDump = 0; KeptCleanLaunches = 0; Stopped = 'launch_limit'
    }
    $deadline = (Get-Date).AddMinutes($captureMinutes)
    $consecutiveMonitorFailures = 0
    for ($ordinal = 1; $ordinal -le $captureLaunchLimit; $ordinal++) {
        if ((Get-Date) -ge $deadline) { $script:captureStats.Stopped = 'time_limit'; break }
        $script:sequence++
        $launchDumpDir = Join-Path $procDumpDir ('capture-{0:d4}' -f $ordinal)
        $null = New-Item -ItemType Directory -Force $launchDumpDir
        $stdoutPath = Join-Path $captureScratch "procdump-$ordinal.out"
        $stderrPath = Join-Path $captureScratch "procdump-$ordinal.err"
        # -e 1 dumps on first-chance exceptions, so an access violation that the MSYS
        # runtime catches and turns into exit status 0xC0000005 is still dumped. -f keeps
        # only access violations; -n 3 leaves room for one the program recovers from.
        $procDumpArgs = @('-accepteula', '-ma', '-e', '1', '-f', 'C0000005', '-n', '3', '-w', $imageName, $launchDumpDir)
        $monitor = Start-Process -FilePath $procDump -ArgumentList $procDumpArgs -RedirectStandardOutput $stdoutPath -RedirectStandardError $stderrPath -NoNewWindow -PassThru
        $null = $monitor.Handle
        # Give ProcDump time to start waiting before the target exists. Its output may be
        # buffered, so a missing "Waiting" line only delays the launch by the time limit.
        $readyWatch = [Diagnostics.Stopwatch]::StartNew()
        $ready = $false
        while ($readyWatch.ElapsedMilliseconds -lt 1500 -and -not $monitor.HasExited) {
            if ((Get-Content -Raw -LiteralPath $stdoutPath -ErrorAction SilentlyContinue) -match '(?i)waiting') { $ready = $true; break }
            Start-Sleep -Milliseconds 50
        }
        $monitorExitedEarly = $monitor.HasExited
        if (-not $ready) { $script:captureStats.MonitorNotReady++ }
        $record = Invoke-Sample $arm $ordinal $script:sequence $payload -capturePass
        # An attached ProcDump exits soon after its target does. One that never attached
        # keeps waiting for a later process, so it is stopped after a short grace period.
        $graceMs = if ($record.access_violation) { 60000 } else { 1000 }
        $monitorKilled = $false
        if (-not $monitor.WaitForExit($graceMs)) {
            $monitorKilled = $true
            Stop-Process -Id $monitor.Id -Force -ErrorAction SilentlyContinue
            $null = $monitor.WaitForExit(5000)
        }
        $monitorExit = if ($monitor.HasExited) { $monitor.ExitCode } else { $null }
        $monitorOutput = [string](Get-Content -Raw -LiteralPath $stdoutPath -ErrorAction SilentlyContinue) +
            [string](Get-Content -Raw -LiteralPath $stderrPath -ErrorAction SilentlyContinue)
        # ProcDump prints "Process: <image> (<pid>)" once it has attached.
        $attached = $monitorOutput -match ('(?i)' + [regex]::Escape($imageName) + '\s*\(\d+\)')
        $dumps = @(Get-ChildItem -LiteralPath $launchDumpDir -Filter '*.dmp' -File -ErrorAction SilentlyContinue)
        $kept = @()
        if ($record.access_violation) {
            $script:captureStats.Crashes++
            if ($dumps.Count -gt 0) { $script:captureStats.CrashesWithDump++ }
            $script:captureStats.CrashDumps += $dumps.Count
            $kept = $dumps
        } elseif ($dumps.Count -gt 0) {
            # The program survived this access violation, so it handled it itself. Keep a
            # few such dumps to compare with the fatal ones, and count the rest.
            $script:captureStats.CleanLaunchesWithDump++
            if ($script:captureStats.KeptCleanLaunches -lt 3) {
                $script:captureStats.KeptCleanLaunches++
                $kept = $dumps
            } else {
                $dumps | Remove-Item -Force -ErrorAction SilentlyContinue
            }
        }
        if (@(Get-ChildItem -LiteralPath $launchDumpDir -Force).Count -eq 0) {
            Remove-Item -LiteralPath $launchDumpDir -Force
        }
        $script:captureStats.Launches++
        if ($attached) { $script:captureStats.Attached++ }
        $record['procdump_ready'] = $ready
        $record['procdump_attached'] = [bool]$attached
        $record['procdump_killed'] = $monitorKilled
        $record['procdump_exit_code'] = $monitorExit
        $record['procdump_dumps'] = @($kept | ForEach-Object { [IO.Path]::GetRelativePath($artifactDir, $_.FullName) })
        $record['procdump_dumps_discarded'] = $dumps.Count - @($kept).Count
        $record['procdump_output'] = if ($monitorOutput.Length -gt 4000) { $monitorOutput.Substring($monitorOutput.Length - 4000) } else { $monitorOutput }
        Add-Content -LiteralPath $captureLog -Value ($record | ConvertTo-Json -Compress -Depth 6) -Encoding utf8
        if ($record.access_violation) {
            Write-ProbeLog "CAPTURE_ACCESS_VIOLATION cell=$cell arm=$arm ordinal=$ordinal duration_ms=$($record.duration_ms) progress=$($record.crash_progress) procdump_attached=$([bool]$attached) dumps=$($dumps.Count)"
        }
        # Stop early when ProcDump itself cannot run, instead of launching blind.
        $consecutiveMonitorFailures = if ($monitorExitedEarly -and -not $attached) { $consecutiveMonitorFailures + 1 } else { 0 }
        if ($consecutiveMonitorFailures -ge 5) {
            $script:captureStats.Stopped = 'procdump_exits_before_launch'
            Write-ProbeLog "capture pass stopped: ProcDump exited before 5 consecutive launches; last output: $($monitorOutput -replace '\r?\n', ' | ')"
            break
        }
        if ($ordinal % 25 -eq 0 -or $ordinal -eq 1) {
            Write-Host "cell=$cell capture pass $ordinal/$captureLaunchLimit launches attached=$($script:captureStats.Attached)"
        }
    }
}

# Symbolize with the Windows SDK console debugger when the runner image has it.
# msys-2.0.dll ships without a PDB; cdb then uses its export table, so a frame in it
# resolves to the nearest exported function plus an offset. Windows modules use the
# Microsoft symbol server.
function Invoke-Symbolization {
    $candidates = @(
        (Join-Path ${env:ProgramFiles(x86)} 'Windows Kits\10\Debuggers\arm64\cdb.exe'),
        (Join-Path $env:ProgramFiles 'Windows Kits\10\Debuggers\arm64\cdb.exe')
    )
    $cdb = $candidates | Where-Object { Test-Path -LiteralPath $_ } | Select-Object -First 1
    if (-not $cdb) {
        $command = Get-Command cdb.exe -ErrorAction SilentlyContinue
        if ($command) { $cdb = $command.Source }
    }
    $dumps = @(Get-ChildItem -LiteralPath (Join-Path $artifactDir 'dumps') -Filter '*.dmp' -File -Recurse -ErrorAction SilentlyContinue | Sort-Object FullName)
    if ($dumps.Count -eq 0) { return @("cell=$cell symbolized=none reason=no_dumps") }
    if (-not $cdb) { return @("cell=$cell symbolized=none reason=cdb_not_found raw_dumps=$($dumps.Count)") }
    $lines = @("cell=$cell cdb=$cdb dumps=$($dumps.Count)")
    $symbolPath = 'srv*' + (Join-Path $supportDir 'symbols') + '*https://msdl.microsoft.com/download/symbols'
    $commands = '.lastevent; .exr -1; .ecxr; kn 40; ~*kn 30; lm; q'
    $deadline = (Get-Date).AddMinutes(10)
    foreach ($dump in ($dumps | Select-Object -First 12)) {
        if ((Get-Date) -ge $deadline) { $lines += "cell=$cell symbolize_stopped=time_limit"; break }
        $relative = [IO.Path]::GetRelativePath($artifactDir, $dump.FullName)
        $output = Join-Path $symbolizedDir (($relative -replace '[\\/]', '_') + '.cdb.txt')
        $psi = [Diagnostics.ProcessStartInfo]::new()
        $psi.FileName = $cdb
        foreach ($argument in @('-z', $dump.FullName, '-y', $symbolPath, '-logo', $output, '-c', $commands)) {
            $psi.ArgumentList.Add($argument)
        }
        $psi.UseShellExecute = $false
        $psi.RedirectStandardOutput = $true
        $psi.RedirectStandardError = $true
        $debugger = [Diagnostics.Process]::Start($psi)
        # The log file holds the transcript; drain the pipes so cdb never blocks on them.
        $null = $debugger.StandardOutput.ReadToEndAsync()
        $null = $debugger.StandardError.ReadToEndAsync()
        if (-not $debugger.WaitForExit(180000)) {
            $debugger.Kill($true)
            $lines += "cell=$cell symbolized=$relative result=cdb_timeout"
            continue
        }
        $text = [string](Get-Content -Raw -LiteralPath $output -ErrorAction SilentlyContinue)
        $textLines = $text -split "`r?`n"
        $lastEvent = [string]($textLines | Where-Object { $_ -match '^Last event:' } | Select-Object -First 1)
        $frame = [string]($textLines | Where-Object { $_ -match '^\s*00\s+[0-9a-f`]+\s+[0-9a-f`]+\s+\S' } | Select-Object -First 1)
        $lines += "cell=$cell symbolized=$relative last_event=$($lastEvent.Trim()) frame0=$($frame.Trim())"
    }
    return $lines
}

$probeError = $null
$captureError = $null
$samplingCompleted = $false
$since = Get-Date
$werRoot = 'HKLM:\SOFTWARE\Microsoft\Windows\Windows Error Reporting'
# An earlier run of this probe pointed LocalDumps at a folder the container could
# write and got no dumps. WER writes from outside the container, so this folder is
# deliberately host-only.
$dumpSettings = @{
    DumpFolder = @{ Value = $werDumpDir; Type = 'ExpandString' }
    DumpType = @{ Value = 2; Type = 'DWord' }
    DumpCount = @{ Value = 20; Type = 'DWord' }
}
$werState = $null
$dumpStates = @()
$werService = Get-Service WerSvc -ErrorAction SilentlyContinue
$serviceStartType = if ($werService) { [string]$werService.StartType } else { 'missing' }
$serviceWasRunning = $werService -and $werService.Status -eq 'Running'
$cancelFile = Join-Path $runRoot 'cancel'
$exitFile = Join-Path $runRoot 'exit'
$failureFile = Join-Path $runRoot 'failure'
$procDump = Join-Path $supportDir 'procdump64a.exe'

try {
    $os = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
    Write-ProbeLog "MXC Git Bash access violation probe v4 cell=$cell iterations_per_arm=$iterations capture_launches=$captureLaunchLimit capture_minutes=$captureMinutes capture_arm=$captureArmSetting"
    Write-ProbeLog "OS build=$($os.CurrentBuildNumber).$($os.UBR) runner_arch=$env:RUNNER_ARCH"
    Write-ProbeLog 'arms: direct=bin/bash.exe on the host; production_mxc=aft sandbox-launch --mxc-stdin starting bin/bash.exe; lowlevel_mxc=aft-mxc-launch --launch with bin/bash.exe as the container process'
    Write-ProbeLog 'arms: lowlevel_cmd_mxc=cmd.exe /d /c echo; lowlevel_native_mxc=static-CRT Rust console exe; lowlevel_sh_mxc=usr/bin/sh.exe; lowlevel_msys_echo_mxc=usr/bin/echo.exe (all aft-mxc-launch --launch)'
    Write-ProbeLog 'note: Git for Windows bin/bash.exe is a native redirector that starts usr/bin/bash.exe as a child; usr/bin/sh.exe and usr/bin/echo.exe are MSYS programs started directly'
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
    $shExe = Join-Path $gitDir 'usr\bin\sh.exe'
    $msysEcho = Join-Path $gitDir 'usr\bin\echo.exe'
    $cmdExe = Join-Path $env:SystemRoot 'System32\cmd.exe'
    foreach ($image in @($bash, $shExe, $msysEcho, $cmdExe)) {
        if (-not (Test-Path -LiteralPath $image)) { throw "Probe image is missing: $image" }
    }
    $bashCommand = 'printf ''MXC_GIT_BASH %s\n'' "$BASH_VERSION"'
    & (Join-Path $gitDir 'cmd\git.exe') --version
    if ($LASTEXITCODE -ne 0) { throw "Portable git --version exited $LASTEXITCODE" }

    # ProcDump is optional: without it the sampling arms still run and only the
    # capture pass is skipped.
    try {
        Invoke-WebRequest -Uri 'https://live.sysinternals.com/procdump64a.exe' -OutFile $procDump -TimeoutSec 120
        $procDumpHash = (Get-FileHash -Algorithm SHA256 $procDump).Hash.ToLowerInvariant()
        $procDumpVersion = (Get-Item -LiteralPath $procDump).VersionInfo.FileVersion
        Write-ProbeLog "procdump url=https://live.sysinternals.com/procdump64a.exe sha256=$procDumpHash version=$procDumpVersion"
    } catch {
        Write-ProbeLog "procdump download failed: $($_.Exception.Message); the capture pass will be skipped"
        $procDump = $null
    }

    $env:MXC_PROBE_DUMP_DIR = $msysDumpDir
    rustup run $toolchain rustc --edition 2021 --target $target $dumpWriterSource -o $dumpWriter
    $writerBuildExit = $LASTEXITCODE
    Remove-Item Env:MXC_PROBE_DUMP_DIR -ErrorAction SilentlyContinue
    if ($writerBuildExit -ne 0) { throw "MSYS dump writer build exited $writerBuildExit" }
    rustup run $toolchain rustc --edition 2021 --target $target -C target-feature=+crt-static $nativeProbeSource -o $nativeProbe
    if ($LASTEXITCODE -ne 0) { throw "native probe build exited $LASTEXITCODE" }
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

    $armImages = [ordered]@{
        direct = $bash
        production_mxc = $bash
        lowlevel_mxc = $bash
        lowlevel_cmd_mxc = $cmdExe
        lowlevel_native_mxc = $nativeProbe
        lowlevel_sh_mxc = $shExe
        lowlevel_msys_echo_mxc = $msysEcho
    }
    $bashArguments = @('--noprofile', '--norc', '-c', $bashCommand)
    $armCommandLines = [ordered]@{
        lowlevel_mxc = Join-CommandLine (@($bash) + $bashArguments)
        # cmd.exe does not recognise a quoted "/c", so only its path is quoted.
        lowlevel_cmd_mxc = "$(Quote-WindowsArg $cmdExe) /d /c echo $earlyMarker"
        lowlevel_native_mxc = Join-CommandLine @($nativeProbe)
        lowlevel_sh_mxc = Join-CommandLine (@($shExe) + $bashArguments)
        lowlevel_msys_echo_mxc = Join-CommandLine @($msysEcho, $earlyMarker)
    }
    $commandLine = $armCommandLines.lowlevel_mxc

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
    # The capture pass leaves out error_start: its writer attaches as a debugger, which
    # fails while ProcDump is attached and would then end the process with status 1.
    $captureEnvironmentArray = @($environmentArray | Where-Object { $_ -notlike 'MSYS=*' })
    $profile = [ordered]@{
        v = 7; mode = 'strict'; worker_jail = $false; keychain_deny = @(); deny_prefixes = @()
        data_policy = @{ deny = @(); read_allow = @(); read_files = @($dumpWriter); write_allow = @(); read_metadata_allow = @() }
        writable_roots = @($workDir, $tempDir, $msysDumpDir); writable_files = @()
        write_deny = @(); write_deny_nested = @(); read_allow = @($gitDir); read_allow_listed = @()
        read_deny = @(); socket_deny = @(); loopback_tcp_connect_deny = @(); cache_roots = @(); temp_dir = $tempDir
    }
    $productionPayload = [ordered]@{
        profile = $profile; command_line = $commandLine; capture_pipes = $true; cwd = $workDir
        environment = $environmentArray; memory_mib = $null
        cancel = $cancelFile; exit = $exitFile; failure = $failureFile
    } | ConvertTo-Json -Compress -Depth 12
    # Every low-level arm gets the same container request; only the command line differs.
    function New-LowlevelPayload([string]$armCommandLine, [string[]]$armEnvironment) {
        return [ordered]@{
            protocol = 1; capture_pipes = $true; memory_mib = $null
            cancel = $cancelFile; exit = $exitFile; failure = $failureFile
            request = [ordered]@{
                version = '1.0.0'; containment = 'processcontainer'
                process = [ordered]@{ commandLine = $armCommandLine; cwd = $workDir; env = $armEnvironment; inheritDefaultEnv = $false }
                filesystem = @{ readwritePaths = @($workDir, $tempDir, $msysDumpDir); readonlyPaths = @($gitDir, $dumpWriter, $nativeProbe); deniedPaths = @() }
                network = @{ egress = @{ default = 'allow' }; ingress = @{ default = 'deny'; hostLoopback = 'allow' } }
                ui = @{ disable = $false }
            }
        } | ConvertTo-Json -Compress -Depth 12
    }
    $payloads = @{ direct = ''; production_mxc = $productionPayload }
    $capturePayloads = @{}
    foreach ($arm in $armCommandLines.Keys) {
        $payloads[$arm] = New-LowlevelPayload $armCommandLines[$arm] $environmentArray
        $capturePayloads[$arm] = New-LowlevelPayload $armCommandLines[$arm] $captureEnvironmentArray
        Set-Content -LiteralPath (Join-Path $logDir "$arm-payload.json") -Value $payloads[$arm] -Encoding utf8
    }
    Set-Content -LiteralPath (Join-Path $logDir 'production_mxc-payload.json') -Value $productionPayload -Encoding utf8

    if (-not $werService) { throw 'WerSvc is missing; crash collection cannot be configured.' }
    $werState = Save-RegistryState $werRoot @('Disabled', 'DontShowUI')
    New-ItemProperty -Path $werRoot -Name Disabled -Value 0 -PropertyType DWord -Force | Out-Null
    New-ItemProperty -Path $werRoot -Name DontShowUI -Value 1 -PropertyType DWord -Force | Out-Null
    foreach ($image in $werImages) {
        $werKey = Join-Path $werRoot "LocalDumps\$image"
        $dumpStates += Save-RegistryState $werKey @($dumpSettings.Keys)
        $null = New-Item -Path $werKey -Force
        foreach ($name in $dumpSettings.Keys) {
            New-ItemProperty -Path $werKey -Name $name -Value $dumpSettings[$name].Value -PropertyType $dumpSettings[$name].Type -Force | Out-Null
        }
    }
    if ($werService.StartType -eq 'Disabled') { Set-Service WerSvc -StartupType Manual }
    Start-Service WerSvc -ErrorAction Stop
    $werService.WaitForStatus('Running', [timespan]::FromSeconds(30))
    Write-ProbeLog "WER configured: service=Running LocalDumps=$($werImages -join ',') DumpType=2 DumpCount=20 host_only_folder=$werDumpDir"
    Write-ProbeLog "MSYS error_start=$dumpWriter folder=$msysDumpDir (inside the container); both settings are active before sample 1"
    $since = Get-Date

    $sequence = 0
    for ($iteration = 1; $iteration -le $iterations; $iteration++) {
        foreach ($arm in $armNames) {
            $sequence++
            Invoke-Sample $arm $iteration $sequence $payloads[$arm]
        }
        if ($iteration % 25 -eq 0 -or $iteration -eq 1) {
            Write-Host "cell=$cell completed $iteration/$iterations interleaved rounds ($sequence launches)"
        }
    }
    $samplingCompleted = $true

    # The capture pass runs after sampling so that a debugger attached from the host
    # cannot change the sampled crash rates. A failure here is reported, not fatal.
    try {
        $lowlevelArms = @('lowlevel_sh_mxc', 'lowlevel_msys_echo_mxc', 'lowlevel_mxc', 'lowlevel_native_mxc', 'lowlevel_cmd_mxc')
        $captureArm = $captureArmSetting
        if ($captureArm -eq 'auto') {
            # The arm that crashed most here; ties go to the earlier, unwrapped MSYS arm.
            $captureArm = 'lowlevel_sh_mxc'
            foreach ($arm in $lowlevelArms) {
                if ($stats[$arm].Crashes -gt $stats[$captureArm].Crashes) { $captureArm = $arm }
            }
        }
        if ($captureArm -notin $lowlevelArms) { throw "PROBE_CAPTURE_ARM must be auto or one of: $($lowlevelArms -join ', ')" }
        if (-not $procDump) {
            Write-ProbeLog 'capture pass skipped: ProcDump is unavailable'
        } elseif ($captureLaunchLimit -lt 1) {
            Write-ProbeLog 'capture pass skipped: PROBE_CAPTURE_LAUNCHES is 0'
        } else {
            Write-ProbeLog "capture pass: arm=$captureArm image=$([IO.Path]::GetFileName($armImages[$captureArm])) launches<=$captureLaunchLimit minutes<=$captureMinutes"
            if ($captureArm -eq 'lowlevel_mxc') {
                Write-ProbeLog 'capture caveat: bin/bash.exe and its usr/bin/bash.exe child share an image name; ProcDump attaches to the first one it sees'
            }
            Invoke-CapturePass $captureArm $capturePayloads[$captureArm]
        }
    } catch {
        $captureError = $_.Exception.Message
        Write-ProbeLog "capture pass error: $captureError"
    }
} catch {
    $probeError = $_
    Write-ProbeLog "probe error: $($_.Exception.Message)"
}
finally {
    # WER can finish its write just after the launcher observes the child exit.
    Start-Sleep -Seconds 3
    try {
        foreach ($dumpState in $dumpStates) { Restore-RegistryState $dumpState }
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
    $imagePattern = ($werImages | ForEach-Object { [regex]::Escape($_) }) -join '|'
    try {
        $filter = @{ LogName = 'Application'; ProviderName = @('Application Error', 'Windows Error Reporting'); StartTime = $since }
        $events = @(Get-WinEvent -FilterHashtable $filter -ErrorAction Stop)
        foreach ($event in $events) {
            if ($event.ProviderName -eq 'Application Error') {
                $fields = @{}
                foreach ($field in ([xml]$event.ToXml()).Event.EventData.Data) { $fields[$field.Name] = $field.'#text' }
                if ($fields.AppName -notin $werImages) { continue }
                $module = [IO.Path]::GetFileName($fields.ModuleName)
                $eventLines += "time=$($event.TimeCreated.ToString('o')) application=$($fields.AppName) module=$module exception=$($fields.ExceptionCode) offset=$($fields.FaultingOffset)"
            } elseif ($event.Message -match $imagePattern) {
                $eventLines += "time=$($event.TimeCreated.ToString('o')) provider=WindowsErrorReporting id=$($event.Id) message=$($event.Message -replace '\r?\n', ' | ')"
            }
        }
    } catch {
        $eventLines += "event query: $($_.FullyQualifiedErrorId)"
    }
    if ($eventLines.Count -eq 0) { $eventLines = @('no matching Application Error or WER events') }
    Set-Content -LiteralPath (Join-Path $artifactDir 'crash-events.txt') -Value $eventLines -Encoding utf8

    $werDumps = @(Get-ChildItem -LiteralPath $werDumpDir -Filter '*.dmp' -File -ErrorAction SilentlyContinue)
    $procDumps = @(Get-ChildItem -LiteralPath $procDumpDir -Filter '*.dmp' -File -Recurse -ErrorAction SilentlyContinue)
    $msysDumps = @(Get-ChildItem -LiteralPath $msysDumpDir -Filter '*.dmp' -File -ErrorAction SilentlyContinue)
    $allStackdumps = @(Get-ChildItem -LiteralPath $stackdumpDir -File -ErrorAction SilentlyContinue)
    Write-ProbeLog "crash artifacts: wer_dumps=$($werDumps.Count) procdump_dumps=$($procDumps.Count) msys_error_start_dumps=$($msysDumps.Count) stackdumps=$($allStackdumps.Count) wer_report_folders=$($reports.Count)"
    foreach ($line in $eventLines) { Write-ProbeLog "event: $line" }
    try {
        $symbolizedLines = @(Invoke-Symbolization)
    } catch {
        $symbolizedLines = @("cell=$cell symbolized=none reason=error message=$($_.Exception.Message)")
    }

    $result = if ($probeError) { 'failed' } elseif ($samplingCompleted) { 'completed' } else { 'failed' }
    $totalLaunches = ($stats.Values | Measure-Object -Property Launches -Sum).Sum
    $resultLines = @("cell=$cell result=$result sampling_completed=$samplingCompleted iterations_per_arm=$iterations total_launches=$totalLaunches")
    foreach ($arm in $armNames) {
        $mean = if ($stats[$arm].Launches -gt 0) { [math]::Round($stats[$arm].TotalMs / $stats[$arm].Launches, 3) } else { 0 }
        $resultLines += "cell=$cell arm=$arm marker=$($armMarkers[$arm]) launches=$($stats[$arm].Launches) crashes=$($stats[$arm].Crashes) crashes_without_marker=$($stats[$arm].CrashesWithoutMarker) failures=$($stats[$arm].Failures) timeouts=$($stats[$arm].Timeouts) nonzero_exits=$($stats[$arm].Nonzero) missing_marker=$($stats[$arm].MissingMarker) mean_duration_ms=$mean"
    }
    $crashTimings = @($stats.Values | ForEach-Object { $_.CrashTimings } | Sort-Object Sequence)
    if ($crashTimings.Count -eq 0) {
        $resultLines += "cell=$cell crash_timings=none"
    } else {
        foreach ($crash in $crashTimings) {
            $resultLines += "cell=$cell crash=0xC0000005 arm=$($crash.Arm) ordinal=$($crash.Ordinal) sequence=$($crash.Sequence) duration_ms=$($crash.DurationMs) progress=$($crash.Progress)"
        }
    }
    if ($captureStats) {
        $resultLines += "cell=$cell capture arm=$($captureStats.Arm) image=$($captureStats.Image) launches=$($captureStats.Launches) stopped=$($captureStats.Stopped) procdump_attached=$($captureStats.Attached) procdump_not_ready=$($captureStats.MonitorNotReady) crashes=$($captureStats.Crashes) crashes_with_dump=$($captureStats.CrashesWithDump) crash_dumps=$($captureStats.CrashDumps) clean_launches_with_dump=$($captureStats.CleanLaunchesWithDump) samples=capture-launches.jsonl"
    } else {
        $resultLines += "cell=$cell capture=not_run error=$captureError"
    }
    if ($captureError -and $captureStats) { $resultLines += "cell=$cell capture_error=$captureError" }
    $resultLines += "cell=$cell artifacts=wer_dumps:$($werDumps.Count),procdump_dumps:$($procDumps.Count),msys_dumps:$($msysDumps.Count),stackdumps:$($allStackdumps.Count),wer_reports:$($reports.Count) samples=launches.jsonl"
    $resultLines += $symbolizedLines
    Set-Content -LiteralPath $jobResult -Value $resultLines -Encoding utf8
    foreach ($line in $resultLines) {
        Write-Host $line
        Add-Content -LiteralPath $summary -Value "job result: $line" -Encoding utf8
    }
}

if ($probeError) {
    throw "The probe wrapper failed: $($probeError.Exception.Message)"
}
