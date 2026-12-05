param([ValidateSet('baseline', 'loopback')][string]$Round = 'baseline')

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false
$results = Join-Path $env:RUNNER_TEMP 'mxc-results'
$scratch = Join-Path $env:RUNNER_TEMP 'mxc-probe'
New-Item -ItemType Directory -Force $results, $scratch | Out-Null

function Download-Checked($Url, $Name, $Sha256) {
    $file = Join-Path $scratch $Name
    Invoke-WebRequest -Uri $Url -OutFile $file -TimeoutSec 120
    $actual = (Get-FileHash -Algorithm SHA256 $file).Hash.ToLowerInvariant()
    if ($actual -ne $Sha256) { throw "SHA256 mismatch for ${Name}: got $actual, expected $Sha256" }
    Write-Host "$Name SHA256 $actual"
    return $file
}

function Require-NativeSuccess($Step) {
    if ($LASTEXITCODE -ne 0) { throw "$Step exited $LASTEXITCODE" }
}

function Initialize-Baseline($gitDir) {
    $git = Download-Checked 'https://github.com/git-for-windows/git/releases/download/v2.98.0-rc0.windows.1/PortableGit-2.98.0-rc0-arm64.7z.exe' `
        'PortableGit-2.98.0-rc0-arm64.7z.exe' '9322a267d121d855433e1031a5194afcf327f77cadf53a8faf85ccd5b9e80971'
    & (Join-Path $env:ProgramFiles '7-Zip\7z.exe') x -y "-o$gitDir" $git
    Require-NativeSuccess 'Git for Windows extraction'
    Push-Location $gitDir
    try {
        .\post-install.bat
        $postInstallExit = $LASTEXITCODE
        Write-Host "PortableGit post-install exit: $postInstallExit"
        # cmd.exe can exit 1 when the batch file deletes itself at completion.
        if ($postInstallExit -ne 0 -and ($postInstallExit -ne 1 -or (Test-Path .\post-install.bat))) {
            throw "PortableGit post-install exited $postInstallExit without completing self-removal"
        }
    } finally {
        Pop-Location
    }
    $gitVersion = & (Join-Path $gitDir 'cmd\git.exe') --version
    Require-NativeSuccess 'Git for Windows host control'
    Write-Host $gitVersion
    if ($gitVersion -notmatch '^git version 2\.98\.0[.-]rc0\.windows\.1$') { throw "Unexpected Git version: $gitVersion" }
    & (Join-Path $gitDir 'bin\bash.exe') --version
    Require-NativeSuccess 'Bash host control'
    & (Join-Path $env:SystemRoot 'System32\WindowsPowerShell\v1.0\powershell.exe') `
        -NoLogo -NoProfile -NonInteractive -Command '$PSVersionTable.PSVersion.ToString()'
    Require-NativeSuccess 'Windows PowerShell host control'
}

Start-Transcript -Path (Join-Path $results 'runner.txt')
try {
    $os = Get-ItemProperty 'HKLM:\SOFTWARE\Microsoft\Windows NT\CurrentVersion'
    $product = (Get-CimInstance Win32_OperatingSystem)
    $build = [int]$os.CurrentBuildNumber
    $ubr = [int]$os.UBR
    Write-Host "ImageOS=$env:ImageOS ImageVersion=$env:ImageVersion architecture=$env:RUNNER_ARCH"
    Write-Host "OS=$($product.Caption) DisplayVersion=$($os.DisplayVersion) Build=$build.$ubr ProductType=$($product.ProductType)"
    Write-Host "Runner process session ID=$([Diagnostics.Process]::GetCurrentProcess().SessionId)"
    $floor = @{26100 = 9278; 26200 = 9278; 26300 = 9550; 28000 = 2804}
    if ($product.ProductType -ne 1 -or $env:RUNNER_ARCH -ne 'ARM64' -or
        -not $floor.ContainsKey($build) -or $ubr -lt $floor[$build]) {
        throw 'This runner does not match an ARM64 Windows 11 build listed in the MXC ProcessContainer support table.'
    }

    # Use the image's existing Rust/MSVC tools, without a rustup download.
    $toolchain = 'stable-aarch64-pc-windows-msvc'
    rustup run $toolchain rustc -vV
    Require-NativeSuccess 'rustc -vV'
    rustup run $toolchain cargo --version
    Require-NativeSuccess 'cargo --version'

    $sdk = Download-Checked 'https://codeload.github.com/microsoft/mxc/zip/refs/tags/v1.2.0' `
        'mxc-v1.2.0.zip' '1390a10090e9eaf974212d493d015a29cd25331fb141398dbc5203a23f2d61f1'
    Expand-Archive -LiteralPath $sdk -DestinationPath $scratch
    $gitDir = Join-Path $scratch 'git'
    New-Item -ItemType Directory $gitDir | Out-Null
    if ($Round -eq 'baseline') {
        Initialize-Baseline $gitDir
    }
    $env:MXC_PROBE_PWSH = Join-Path $PSHOME 'pwsh.exe'
    Write-Host "PowerShell runner shell: $($PSVersionTable.PSVersion); path=$env:MXC_PROBE_PWSH"

    # Compile both examples of the checked source release with its existing lockfile.
    $source = Join-Path $scratch 'mxc-1.2.0\src'
    foreach ($name in 'aft-mxc-probe', 'aft-mxc-guest') {
        Copy-Item -Recurse (Join-Path $PSScriptRoot $name) (Join-Path $source "mxc-sdk\examples\$name")
    }
    Push-Location $source
    try {
        $env:MXC_TELEMETRY_COMPONENT_PATH = ''
        if ([Environment]::GetEnvironmentVariable('MXC_TELEMETRY_COMPONENT_PATH') -cne '') {
            throw 'The build must set the telemetry component path to empty, not leave it unset.'
        }
        Write-Host 'MXC_TELEMETRY_COMPONENT_PATH is set to the empty string.'
        # The hosted compiler deprecates fetch_update. Keep MXC's other flags and unmodified source.
        rustup run $toolchain cargo build --locked -p mxc-sdk --example aft-mxc-probe --example aft-mxc-guest --target aarch64-pc-windows-msvc -j 2 `
            --config 'target.aarch64-pc-windows-msvc.rustflags=["-A","deprecated"]'
        Require-NativeSuccess 'MXC SDK source build'
    } finally {
        Pop-Location
    }

    $binDir = Join-Path $scratch 'bin'
    New-Item -ItemType Directory $binDir | Out-Null
    $probe = Join-Path $binDir 'aft-mxc-probe.exe'
    Copy-Item (Join-Path $source 'target\aarch64-pc-windows-msvc\debug\examples\aft-mxc-probe.exe') $probe
    $guest = Join-Path $binDir 'aft-mxc-guest.exe'
    Copy-Item (Join-Path $source 'target\aarch64-pc-windows-msvc\debug\examples\aft-mxc-guest.exe') $guest
    if (Get-Command llvm-readobj.exe -ErrorAction SilentlyContinue) {
        llvm-readobj.exe --coff-imports $guest
    }
    $failure = $false
    $modes = if ($Round -eq 'loopback') { 'loopback' } else { 'default-ui', 'win32k-diagnostic', 'win32k-follow-up' }
    foreach ($mode in $modes) {
        $fixture = Join-Path $scratch $mode
        New-Item -ItemType Directory $fixture | Out-Null
        $env:MXC_PROBE_WIN32K_DIAGNOSTIC = if ($mode -eq 'default-ui') { '0' } else { '1' }
        $probeLog = Join-Path $results "$mode.txt"
        if ($mode -in 'win32k-follow-up', 'loopback') {
            # Keep completed observations in the job log even if the workflow times out.
            $command = if ($mode -eq 'loopback') { 'loopback' } else { 'follow-up' }
            & $probe $command $fixture $gitDir 2>&1 | Tee-Object -FilePath $probeLog
            $probeExit = $LASTEXITCODE
            Write-Host "=== $mode : exit $probeExit ==="
        } else {
            & $probe run $fixture $gitDir *> $probeLog
            $probeExit = $LASTEXITCODE
            Write-Host "=== $mode : exit $probeExit ==="
            Get-Content $probeLog
        }
        if ($probeExit -ne 0) { $failure = $true }
    }
    if ($failure) { throw 'At least one MXC ProcessContainer probe mode failed; see the per-mode logs.' }
} catch {
    Write-Host ($_ | Out-String)
    throw
} finally {
    Stop-Transcript
}
