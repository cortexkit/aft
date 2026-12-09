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
try {
    $ErrorActionPreference = 'Continue'
    & ./scripts/windows-mxc-nested-probe.ps1 -Launcher $launcher
} catch {
    Write-Host "MXC nest probe failed: $_"
} finally {
    $ErrorActionPreference = 'Stop'
    $PSNativeCommandUseErrorActionPreference = $true
}
$guest = Join-Path $PWD "target/$target/debug/mxc-test-guest.exe"
rustup run $toolchain rustc --edition 2021 --target $target crates/aft/tests/fixtures/windows_mxc_guest.rs -o $guest
$env:AFT_TEST_WINDOWS_MXC_GUEST = $guest
rustup run $toolchain cargo test --locked --offline --target $target --features test-hooks -p agent-file-tools --test integration -j 2 -- windows_mxc --test-threads=1
rustup run $toolchain cargo test --locked --offline --target $target -p aft-shell -p aft-tools --lib -j 2 -- mxc_
