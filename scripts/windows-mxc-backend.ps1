$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$target = 'aarch64-pc-windows-msvc'
$toolchain = "stable-$target"
$os = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
$product = Get-CimInstance Win32_OperatingSystem
$floor = @{26100 = 9278; 26200 = 9278; 26300 = 9550; 28000 = 2804}
$build = [int]$os.CurrentBuildNumber
$ubr = [int]$os.UBR
Write-Host "OS=$($product.Caption) build=$build.$ubr architecture=$env:RUNNER_ARCH"
if ($product.ProductType -ne 1 -or $env:RUNNER_ARCH -ne 'ARM64' -or
    -not $floor.ContainsKey($build) -or $ubr -lt $floor[$build]) {
    throw 'The Windows runner is not an ARM64 client image with native ProcessContainer support.'
}
rustup run $toolchain rustc -vV
git log -1
# Use the same portable Git and checksum as the ProcessContainer probe.
$gitArchive = Join-Path $env:RUNNER_TEMP 'PortableGit-2.98.0-rc0-arm64.7z.exe'
$gitDir = Join-Path $env:RUNNER_TEMP 'mxc-git'
Invoke-WebRequest -Uri 'https://github.com/git-for-windows/git/releases/download/v2.98.0-rc0.windows.1/PortableGit-2.98.0-rc0-arm64.7z.exe' -OutFile $gitArchive -TimeoutSec 120
$gitHash = (Get-FileHash -Algorithm SHA256 $gitArchive).Hash.ToLowerInvariant()
if ($gitHash -ne '9322a267d121d855433e1031a5194afcf327f77cadf53a8faf85ccd5b9e80971') {
    throw "Unexpected portable Git checksum: $gitHash"
}
& (Join-Path $env:ProgramFiles '7-Zip\7z.exe') x -y "-o$gitDir" $gitArchive
Push-Location $gitDir
try {
    # The upstream batch file can exit 1 after successfully removing itself.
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
# Cargo's lock pins the same Microsoft source commit used by the probe. Fetch
# everything while online; both native builds below use only the local cache.
rustup run $toolchain cargo fetch --locked --target $target
rustup run $toolchain cargo build --locked --offline --target $target -p aft-mxc-launch -j 2
$env:AFT_MXC_LAUNCHER_DEBUG = '1'

# Compare native path forms directly before the AFT build, so a failed path
# restriction can be distinguished from shell and daemon setup errors.
$launcher = Join-Path $PWD "target/$target/debug/aft-mxc-launch.exe"
$pathControl = Join-Path $env:RUNNER_TEMP 'mxc-path-control'
$null = New-Item -ItemType Directory -Force $pathControl
$existing = Join-Path $pathControl 'blocked.txt'
Set-Content -LiteralPath $existing 'path control'
foreach ($test in @(
    @{Name = 'existing DOS'; Root = $pathControl; Deny = $existing},
    @{Name = 'existing verbatim'; Root = "\\?\$pathControl"; Deny = "\\?\$existing"},
    @{Name = 'missing leaf'; Root = $pathControl; Deny = (Join-Path $pathControl 'missing')},
    @{Name = 'missing parent'; Root = $pathControl; Deny = (Join-Path $pathControl 'missing/child')},
    @{Name = 'Git Bash with pipes'; Root = $pathControl; Deny = $existing; GitBash = $true}
)) {
    $cancel = Join-Path $pathControl 'cancel'
    $exitFile = Join-Path $pathControl 'exit'
    $failure = Join-Path $pathControl 'failure'
    $payload = @{
        protocol = 1; memory_mib = $null; cancel = $cancel; exit = $exitFile; failure = $failure
        capture_pipes = [bool]$test.GitBash
        request = @{
            version = '1.0.0'; containment = 'processcontainer'
            process = @{commandLine = 'C:\Windows\System32\cmd.exe /d /c echo MXC_PATH_CONTROL'; cwd = $pathControl; inheritDefaultEnv = $true}
            filesystem = @{readwritePaths = @($test.Root); deniedPaths = @($test.Deny)}
            network = @{egress = @{default = 'allow'}; ingress = @{default = 'deny'; hostLoopback = 'allow'}}
            ui = @{disable = $false}
        }
    }
    if ($test.GitBash) {
        $payload.request.process.commandLine = '"' + $env:AFT_TEST_WINDOWS_MXC_BASH + '" --noprofile --norc -c "echo MXC_GIT_BASH_CONTROL $BASH_VERSION"'
        $payload.request.process.env = @("HOME=$pathControl", "TEMP=$pathControl", "TMP=$pathControl")
        $payload.request.filesystem.readonlyPaths = @($gitDir)
    }
    $payload = $payload | ConvertTo-Json -Compress -Depth 10
    $PSNativeCommandUseErrorActionPreference = $false
    $payload | & $launcher --launch
    $result = $LASTEXITCODE
    $PSNativeCommandUseErrorActionPreference = $true
    Write-Host "MXC path control ($($test.Name)): exit $result"
    if ($test.Name -eq 'existing DOS' -and $result -ne 0) {
        throw 'MXC could not start the existing-path baseline.'
    }
}
$guest = Join-Path $PWD "target/$target/debug/mxc-test-guest.exe"
rustup run $toolchain rustc --edition 2021 --target $target crates/aft/tests/fixtures/windows_mxc_guest.rs -o $guest
$env:AFT_TEST_WINDOWS_MXC_GUEST = $guest

# Build AFT as a release does, with the launcher in its own program, and take the
# launcher away from beside it. CortexKit's installer places only AFT's program.
$env:AFT_WINDOWS_LAUNCHER = Join-Path $env:RUNNER_TEMP 'launcher-to-build-in.exe'
Move-Item -LiteralPath $launcher -Destination $env:AFT_WINDOWS_LAUNCHER

# CortexKit's Setup gives its folders to the person alone, without the entry for
# SYSTEM that Windows' own folders have. AFT closes names in them that don't
# exist, and Windows refuses a sandbox with such a name in such a folder.
foreach ($data in $env:LOCALAPPDATA, $env:APPDATA) {
    $private = Join-Path $data 'cortexkit'
    $null = New-Item -ItemType Directory -Force $private
    # Without the reset, entries that the folder didn't inherit would stay.
    icacls $private /reset /Q
    icacls $private /inheritance:r /grant:r "${env:USERNAME}:(OI)(CI)F" /Q
}

function Write-MxcCrashEvents([datetime]$since) {
    $filter = @{LogName = 'Application'; ProviderName = 'Application Error'; Id = 1000; StartTime = $since}
    try {
        $events = Get-WinEvent -FilterHashtable $filter -ErrorAction Stop
    } catch {
        Write-Host "MXC crash event query: $($_.FullyQualifiedErrorId)"
        return
    }
    $found = $false
    foreach ($event in $events) {
        $fields = @{}
        foreach ($field in ([xml]$event.ToXml()).Event.EventData.Data) {
            $fields[$field.Name] = $field.'#text'
        }
        if ($fields.AppName -notin @('bash.exe', 'aft.exe', 'aft-mxc-launch.exe')) {
            continue
        }
        $found = $true
        # Report the faulting binary and offset without printing paths or full event text.
        $module = [IO.Path]::GetFileName($fields.ModuleName)
        Write-Host "MXC crash event: time=$($event.TimeCreated.ToString('o')) application=$($fields.AppName) module=$module version=$($fields.ModuleVersion) exception=$($fields.ExceptionCode) offset=$($fields.FaultingOffset)"
    }
    if (-not $found) {
        Write-Host 'No Windows Application Error events for Git Bash or the MXC launcher.'
    }
}

$testArgs = @('--locked', '--offline', '--target', $target, '--features', 'test-hooks,built-in-windows-launcher', '-p', 'agent-file-tools', '--test', 'integration', '-j', '2', '--')
$since = Get-Date
$PSNativeCommandUseErrorActionPreference = $false
try {
    # The end-to-end secret tests need a standard user; they run further down.
    rustup run $toolchain cargo test @testArgs windows_mxc --skip windows_mxc_secrets_end_to_end --test-threads=1 --show-output
    $suiteExit = $LASTEXITCODE
    $failures = 0
    # Keep every sample even if the integration suite or an earlier sample failed.
    for ($i = 1; $i -le 10; $i++) {
        Write-Host "MXC Git Bash sample $i/10"
        rustup run $toolchain cargo test @testArgs windows_mxc::windows_mxc_git_bash_uses_the_portable_git_installation --exact --test-threads=1
        if ($LASTEXITCODE -ne 0) {
            $failures++
        }
    }
} finally {
    $PSNativeCommandUseErrorActionPreference = $true
}
Write-Host "MXC Git Bash samples failed: $failures/10; integration suite exit: $suiteExit"

# AFT releases credentials only to Git and ssh installations the current user
# can't replace. Hosted runners are elevated and could replace any, so install the
# pinned Git under Program Files and run the end-to-end tests as a standard user.
$proof = 'C:\aft-mxc-proof'
$programGit = Join-Path $env:ProgramFiles 'aft-mxc-git'
$null = New-Item -ItemType Directory -Force (Join-Path $proof 'home')
Copy-Item -Recurse -Force $gitDir $programGit
$build = rustup run $toolchain cargo test --no-run --message-format=json @testArgs
$testBinary = $build | ForEach-Object { $_ | ConvertFrom-Json } |
    Where-Object { $_.reason -eq 'compiler-artifact' -and $_.target.name -eq 'integration' -and $_.executable } |
    Select-Object -Last 1 -ExpandProperty executable
if (-not $testBinary) { throw 'Cargo did not report the integration test binary.' }
# A sandboxed ssh can't read the user's known hosts, and Git gives its ssh no option
# for another file. Let the tests write the machine-wide file, and let sandboxed
# programs read it, on this disposable machine only.
$knownHosts = Join-Path $env:ProgramData 'ssh\ssh_known_hosts'
$null = New-Item -ItemType Directory -Force (Split-Path $knownHosts)
$null = New-Item -ItemType File -Force $knownHosts
$user = 'aftproof'
$password = 'Aa1!' + [guid]::NewGuid().ToString('N').Substring(0, 10)
net user $user $password /add | Out-Null
icacls $proof /grant "${user}:(OI)(CI)M" /Q
icacls $PWD.Path /grant "${user}:(OI)(CI)RX" /Q
# The two groups hold every sandboxed app.
icacls $knownHosts /grant "${user}:M" '*S-1-15-2-1:R' '*S-1-15-2-2:R' /Q
$inner = Join-Path $proof 'run.ps1'
@"
`$PSNativeCommandUseErrorActionPreference = `$false
Set-Location '$proof'
# Start-Process can pass on the runner account's own folders. Use this user's.
`$profileDir = [Environment]::GetFolderPath('UserProfile')
`$env:USERPROFILE = `$profileDir
`$env:APPDATA = "`$profileDir\AppData\Roaming"
`$env:LOCALAPPDATA = "`$profileDir\AppData\Local"
`$env:TEMP = "`$env:LOCALAPPDATA\Temp"
`$env:TMP = `$env:TEMP
`$null = New-Item -ItemType Directory -Force `$env:TEMP
Remove-Item -ErrorAction Ignore Env:CARGO_HOME, Env:RUSTUP_HOME
`$env:PATH = '$programGit\cmd;' + `$env:PATH
`$env:SHELL = '$programGit\bin\bash.exe'
`$env:HOME = '$proof\home'
`$env:AFT_MXC_LAUNCHER_DEBUG = '1'
`$env:AFT_TEST_WINDOWS_MXC_BASH = '$programGit\bin\bash.exe'
`$env:AFT_TEST_WINDOWS_MXC_GUEST = '$guest'
`$env:AFT_TEST_WINDOWS_MXC_KNOWN_HOSTS = '$knownHosts'
`$env:RUST_BACKTRACE = '1'
whoami /groups | Select-String 'Mandatory|S-1-5-32-544' | Out-File -Append '$proof\log.txt'
C:\Windows\System32\OpenSSH\ssh.exe -V *>> '$proof\log.txt'
& '$testBinary' windows_mxc_secrets_end_to_end --test-threads=1 --nocapture *>> '$proof\log.txt'
Set-Content -LiteralPath '$proof\exit.txt' `$LASTEXITCODE
"@ | Set-Content -LiteralPath $inner
$credential = [pscredential]::new($user, (ConvertTo-SecureString $password -AsPlainText -Force))
$child = Start-Process -FilePath (Get-Command pwsh).Source -Credential $credential -LoadUserProfile -WindowStyle Hidden -PassThru `
    -WorkingDirectory $proof -ArgumentList @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', $inner)
$deadline = (Get-Date).AddMinutes(20)
$exitPath = Join-Path $proof 'exit.txt'
while (-not (Test-Path $exitPath) -and (Get-Date) -lt $deadline) {
    Start-Sleep -Seconds 2
    if ($child.HasExited) {
        Start-Sleep -Seconds 1
        break
    }
}
$log = Join-Path $proof 'log.txt'
if (Test-Path $log) { Get-Content $log }
$endToEndExit = if (Test-Path $exitPath) { (Get-Content $exitPath).Trim() } else { 'none' }
Write-Host "MXC end-to-end secret tests as a standard user: exit $endToEndExit"
# Every test must have run; a filter that matches nothing also exits 0. Change
# the number together with the tests.
$endToEndPassed = $endToEndExit -eq '0' -and
    (Select-String -Quiet -LiteralPath $log -Pattern 'test result: ok\. 8 passed')
# Report every group before failing, so one run shows all of them.
if ($suiteExit -ne 0 -or $failures -ne 0 -or -not $endToEndPassed) {
    # Windows may record a process crash shortly after the test runner sees the exit.
    Start-Sleep -Seconds 3
    Write-MxcCrashEvents $since
    throw 'Windows MXC integration verification failed.'
}
Copy-Item -LiteralPath $env:AFT_WINDOWS_LAUNCHER -Destination $launcher
rustup run $toolchain cargo test --locked --offline --target $target -p aft-shell -p aft-tools --lib -j 2 -- mxc_
