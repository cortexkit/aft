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
}
