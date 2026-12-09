# Temporary native probe: which ProcessContainer policy lets a shell use a
# checkout granted read/write beneath a denied parent directory?
param([Parameter(Mandatory)] [string] $Launcher)

$ErrorActionPreference = 'Stop'
Add-Type -Namespace MxcProbe -Name Native -MemberDefinition @'
[DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
public static extern uint GetLongPathNameW(string shortPath, System.Text.StringBuilder longPath, uint size);
[DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
public static extern uint GetShortPathNameW(string longPath, System.Text.StringBuilder shortPath, uint size);
'@
function Get-LongPath([string] $path) {
    $buffer = [Text.StringBuilder]::new(1024)
    $null = [MxcProbe.Native]::GetLongPathNameW($path, $buffer, 1024)
    $buffer.ToString()
}
function Get-ShortPath([string] $path) {
    $buffer = [Text.StringBuilder]::new(1024)
    $null = [MxcProbe.Native]::GetShortPathNameW($path, $buffer, 1024)
    $buffer.ToString()
}

$longTemp = Get-LongPath $env:TEMP
$shortTemp = Get-ShortPath $longTemp
Write-Host "MXC nest probe: TEMP=$env:TEMP long=$longTemp short=$shortTemp"
$pwsh = (Get-Command pwsh).Source
$pwshDir = Split-Path -Parent $pwsh

$cases = @(
    @{Name = 'repro: short+long store deny, short cwd'; Deny = @('S:store', 'L:store'); Cwd = 'S:co'},
    @{Name = 'short+long store deny, long cwd'; Deny = @('S:store', 'L:store'); Cwd = 'L:co'},
    @{Name = 'long store deny, short cwd'; Deny = @('L:store'); Cwd = 'S:co'},
    @{Name = 'long store deny, long cwd'; Deny = @('L:store'); Cwd = 'L:co'},
    @{Name = 'long store deny, deep checkout, long cwd'; Deny = @('L:store'); Cwd = 'L:deep'; Grant = 'L:deep'},
    @{Name = 'short store deny, short grant, short cwd'; Deny = @('S:store'); Cwd = 'S:co'; Grant = 'S:co'},
    @{Name = 'sibling denies only, long cwd'; Deny = @('L:other', 'L:secret'); Cwd = 'L:co'},
    @{Name = 'no deny control, long cwd'; Deny = @(); Cwd = 'L:co'},
    @{Name = 'long store deny + enumeratePaths store, long cwd'; Deny = @('L:store'); Cwd = 'L:co'; Enumerate = $true}
)
$index = 0
foreach ($case in $cases) {
    $index += 1
    $long = Join-Path $longTemp "mxc-nest-$index"
    $short = Join-Path $shortTemp "mxc-nest-$index"
    $rel = @{
        store = 'store'; co = 'store\checkout'; deep = 'store\share\cortexkit\worktrees\checkout'
        other = 'store\other'; secret = 'store\secret.txt'; tmp = 'tmp'
    }
    function Resolve-Spec([string] $spec) {
        $form, $key = $spec -split ':', 2
        $base = if ($form -eq 'S') { $short } else { $long }
        Join-Path $base $rel[$key]
    }
    foreach ($dir in @('co', 'deep', 'other', 'tmp')) {
        $null = New-Item -ItemType Directory -Force (Resolve-Spec "L:$dir")
    }
    Set-Content -LiteralPath (Resolve-Spec 'L:secret') 'store secret'
    Set-Content -LiteralPath (Join-Path (Resolve-Spec 'L:other') 'secret.txt') 'sibling secret'
    foreach ($dir in @('co', 'deep')) {
        Set-Content -LiteralPath (Join-Path (Resolve-Spec "L:$dir") 'probe.cmd') '@echo RUN_OK %CD%'
    }
    $grant = if ($case.Grant) { $case.Grant } else { 'L:co' }
    $cwd = Resolve-Spec $case.Cwd
    $tmp = Resolve-Spec 'L:tmp'
    $checks = @(
        (Resolve-Spec 'L:secret'), (Resolve-Spec 'S:secret'),
        (Join-Path (Resolve-Spec 'L:other') 'secret.txt'), (Join-Path (Resolve-Spec 'S:other') 'secret.txt')
    ) | ForEach-Object { "'$_'" }
    $guest = @"
"PWD=[{0}] CD=[{1}]" -f `$PWD.Path, [Environment]::CurrentDirectory
try { Set-Content -LiteralPath probe.txt -Value ok -ErrorAction Stop; 'WRITE=' + (Get-Content -LiteralPath probe.txt -ErrorAction Stop) } catch { 'WRITE_ERR=' + `$_.Exception.Message }
try { & .\probe.cmd } catch { 'RUN_ERR=' + `$_.Exception.Message }
foreach (`$p in @($($checks -join ','))) { try { `$null = Get-Content -LiteralPath `$p -ErrorAction Stop; "LEAK `$p" } catch { "DENIED `$p" } }
try { Get-ChildItem -LiteralPath '$(Resolve-Spec 'L:store')' -Name -ErrorAction Stop | ForEach-Object { "LISTED `$_" } } catch { 'LIST_DENIED store' }
"@
    $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($guest))
    $filesystem = @{
        readwritePaths = @((Resolve-Spec $grant), $tmp)
        readonlyPaths = @($pwshDir)
        deniedPaths = @($case.Deny | ForEach-Object { Resolve-Spec $_ })
    }
    foreach ($shell in @('pwsh', 'cmd')) {
        $commandLine = if ($shell -eq 'pwsh') {
            "`"$pwsh`" -NoLogo -NoProfile -NonInteractive -EncodedCommand $encoded"
        } else {
            'C:\Windows\System32\cmd.exe /d /c "cd & probe.cmd"'
        }
        $request = @{
            version = '1.0.0'; containment = 'processcontainer'
            process = @{commandLine = $commandLine; cwd = $cwd; inheritDefaultEnv = $true; env = @("TEMP=$tmp", "TMP=$tmp")}
            filesystem = $filesystem
            network = @{egress = @{default = 'allow'}; ingress = @{default = 'deny'; hostLoopback = 'allow'}}
            ui = @{disable = $false}
        }
        if ($case.Enumerate) {
            $request.processContainer = @{filesystem = @{enumeratePaths = @((Resolve-Spec 'L:store'))}}
        }
        $payload = @{
            protocol = 1; memory_mib = $null; capture_pipes = $true
            cancel = Join-Path $long 'cancel'; exit = Join-Path $long 'exit'; failure = Join-Path $long 'failure'
            request = $request
        } | ConvertTo-Json -Compress -Depth 10
        Write-Host "=== MXC nest case $index ($($case.Name)) [$shell] cwd=$cwd"
        Write-Host "    filesystem: $($filesystem | ConvertTo-Json -Compress)"
        $PSNativeCommandUseErrorActionPreference = $false
        $ErrorActionPreference = 'Continue'
        $output = $payload | & $Launcher --launch 2>&1
        $result = $LASTEXITCODE
        $ErrorActionPreference = 'Stop'
        $PSNativeCommandUseErrorActionPreference = $true
        foreach ($line in $output) { Write-Host "    | $line" }
        Write-Host "    exit $result"
    }
}
