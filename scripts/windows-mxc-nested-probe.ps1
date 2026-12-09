# Temporary native probe for a checkout granted beneath a denied store.
# Part 1: can PowerShell get a usable location while the store itself stays
# denied? Part 2: under sibling denies, can the guest reach entries created in
# the store after launch?
param([Parameter(Mandatory)] [string] $Launcher)

$ErrorActionPreference = 'Stop'
$pwsh = (Get-Command pwsh).Source
$pwshDir = Split-Path -Parent $pwsh
$base = Join-Path $env:USERPROFILE 'AppData\Local\Temp'
Write-Host "MXC nest probe 2: base=$base"

function Invoke-Probe([string] $name, [string] $root, [hashtable] $filesystem, [string] $commandLine, [string] $cwd, [scriptblock] $whileRunning) {
    $tmp = Join-Path $root 'tmp'
    $filesystem.readwritePaths = @($filesystem.readwritePaths) + $tmp
    $filesystem.readonlyPaths = @($pwshDir)
    $request = @{
        version = '1.0.0'; containment = 'processcontainer'
        process = @{commandLine = $commandLine; cwd = $cwd; inheritDefaultEnv = $true; env = @("TEMP=$tmp", "TMP=$tmp")}
        filesystem = $filesystem
        network = @{egress = @{default = 'allow'}; ingress = @{default = 'deny'; hostLoopback = 'allow'}}
        ui = @{disable = $false}
    }
    $payload = @{
        protocol = 1; memory_mib = $null; capture_pipes = $true
        cancel = Join-Path $root 'cancel'; exit = Join-Path $root 'exit'; failure = Join-Path $root 'failure'
        request = $request
    } | ConvertTo-Json -Compress -Depth 10
    Write-Host "=== MXC nest2 $name cwd=$cwd"
    Write-Host "    filesystem: $($filesystem | ConvertTo-Json -Compress)"
    $job = Start-ThreadJob -ScriptBlock {
        $PSNativeCommandUseErrorActionPreference = $false
        $ErrorActionPreference = 'Continue'
        $out = $using:payload | & $using:Launcher --launch 2>&1
        $out
        "LAUNCHER_EXIT $LASTEXITCODE"
    }
    if ($whileRunning) {
        Start-Sleep -Seconds 3
        & $whileRunning
    }
    $output = Receive-Job -Job $job -Wait -AutoRemoveJob
    foreach ($line in $output) { Write-Host "    | $line" }
}

function New-Store([string] $root) {
    $store = Join-Path $root 'store'
    $checkout = Join-Path $store 'share\worktrees\checkout'
    foreach ($dir in @($checkout, (Join-Path $store 'other'), (Join-Path $store 'share\worktrees\peer'), (Join-Path $root 'tmp'))) {
        $null = New-Item -ItemType Directory -Force $dir
    }
    Set-Content -LiteralPath (Join-Path $store 'secret.txt') 'store secret'
    Set-Content -LiteralPath (Join-Path $checkout 'probe.cmd') '@echo RUN_OK %CD%'
    @{Store = $store; Checkout = $checkout}
}

function Get-GuestScript([string] $prefix, [string[]] $reads, [string[]] $lists, [int] $sleep) {
    $readList = ($reads | ForEach-Object { "'$_'" }) -join ','
    $listList = ($lists | ForEach-Object { "'$_'" }) -join ','
    $script = @"
$prefix
"PWD_IS=<{0}> CD=<{1}>" -f `$PWD.Path, [Environment]::CurrentDirectory
try { Set-Content -LiteralPath probe.txt -Value ok -ErrorAction Stop; 'WRITE=' + (Get-Content -LiteralPath probe.txt -ErrorAction Stop) } catch { 'WRITE_ERR=' + `$_.Exception.Message }
try { & .\probe.cmd } catch { 'RUN_ERR=' + `$_.Exception.Message }
Start-Sleep -Seconds $sleep
foreach (`$p in @($readList)) { try { `$null = Get-Content -LiteralPath `$p -ErrorAction Stop; "LEAK `$p" } catch { "DENIED `$p :: " + `$_.Exception.GetType().Name } }
foreach (`$p in @($listList)) { try { `$names = Get-ChildItem -LiteralPath `$p -Name -Force -ErrorAction Stop; "LISTED `$p :: " + (`$names -join ',') } catch { "LIST_DENIED `$p" } }
"@
    [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($script))
}

# Part 1: the store stays denied as a whole.
$variants = @(
    @{Name = 'set-location in script'; Prefix = 'Set-Location -LiteralPath ([Environment]::CurrentDirectory)'},
    @{Name = 'pwsh -WorkingDirectory'; WorkingDirectory = $true},
    @{Name = 'started from cmd'; ViaCmd = $true},
    @{Name = 'cwd outside store, set-location to checkout'; OutsideCwd = $true}
)
$index = 0
foreach ($variant in $variants) {
    $index += 1
    $root = Join-Path $base "mxc-nest2-a$index"
    $paths = New-Store $root
    $prefix = if ($variant.Prefix) { $variant.Prefix } elseif ($variant.OutsideCwd) { "Set-Location -LiteralPath '$($paths.Checkout)'" } else { '' }
    $encoded = Get-GuestScript $prefix @((Join-Path $paths.Store 'secret.txt')) @($paths.Store) 0
    $pwshLine = "`"$pwsh`" -NoLogo -NoProfile -NonInteractive"
    if ($variant.WorkingDirectory) { $pwshLine += " -WorkingDirectory `"$($paths.Checkout)`"" }
    $pwshLine += " -EncodedCommand $encoded"
    $commandLine = if ($variant.ViaCmd) { "C:\Windows\System32\cmd.exe /d /c `"cd /d `"$($paths.Checkout)`" && $pwshLine`"" } else { $pwshLine }
    $cwd = if ($variant.OutsideCwd) { Join-Path $root 'tmp' } else { $paths.Checkout }
    Invoke-Probe "part1 $($variant.Name)" $root @{readwritePaths = @($paths.Checkout); deniedPaths = @($paths.Store)} $commandLine $cwd $null
}

# Part 2: sibling denies (the candidate fix) and entries created after launch.
foreach ($acl in @('inherited', 'all-application-packages')) {
    $index += 1
    $root = Join-Path $base "mxc-nest2-b$index"
    $paths = New-Store $root
    $store = $paths.Store
    if ($acl -eq 'all-application-packages') {
        $null = icacls $store /grant '*S-1-15-2-1:(OI)(CI)RX'
    }
    $lateFiles = @((Join-Path $store 'late.txt'), (Join-Path $store 'share\worktrees\peer2\secret.txt'), (Join-Path $store 'share\late.txt'))
    $denied = @((Join-Path $store 'other'), (Join-Path $store 'secret.txt'), (Join-Path $store 'share\worktrees\peer'))
    $encoded = Get-GuestScript '' (@((Join-Path $store 'secret.txt')) + $lateFiles) @($store, (Join-Path $store 'share\worktrees')) 6
    $commandLine = "`"$pwsh`" -NoLogo -NoProfile -NonInteractive -EncodedCommand $encoded"
    $create = {
        foreach ($file in $lateFiles) {
            $null = New-Item -ItemType Directory -Force (Split-Path -Parent $file)
            Set-Content -LiteralPath $file 'late secret'
        }
        Write-Host "    (host created late entries)"
    }.GetNewClosure()
    Invoke-Probe "part2 sibling denies, store ACL $acl" $root @{readwritePaths = @($paths.Checkout); deniedPaths = $denied} $commandLine $paths.Checkout $create
}
