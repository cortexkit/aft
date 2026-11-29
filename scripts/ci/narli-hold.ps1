[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('acquire', 'release')]
    [string] $Phase,

    [ValidateNotNullOrEmpty()]
    [string] $HoldPath = 'C:\ProgramData\MotorHold\hold\hold.json',

    [ValidateNotNullOrEmpty()]
    [string] $GrantPath = 'C:\ProgramData\MotorHold\grant\granted.json',

    [ValidateRange(1, 3600)]
    [int] $WaitSeconds = 3600
)

$ErrorActionPreference = 'Stop'
if (-not $env:GITHUB_RUN_ID -or -not $env:GITHUB_JOB) {
    throw 'GITHUB_RUN_ID and GITHUB_JOB are required to identify the narli MOTOR hold.'
}
$owner = "aft-release-${env:GITHUB_RUN_ID}-${env:GITHUB_JOB}"

function Read-HoldRecord([string] $Path) {
    try {
        $file = Get-Item -LiteralPath $Path -Force
        if ($file.PSIsContainer -or $file.Attributes.HasFlag([IO.FileAttributes]::ReparsePoint) -or $file.Length -gt 4096) {
            return
        }
        $record = Get-Content -LiteralPath $Path -Raw | ConvertFrom-Json -AsHashtable -NoEnumerate
        if ($record -is [Collections.IDictionary] -and $record.Count -eq 2 -and
            $record.Contains('owner') -and $record.owner -is [string] -and
            $record.Contains('expires_at') -and $null -ne $record.expires_at) {
            return @{ owner = $record.owner; expires_at = [DateTimeOffset] $record.expires_at }
        }
    } catch {
        # A missing, unreadable, or incomplete record cannot grant access or authorize cleanup.
    }
}

if ($Phase -eq 'release') {
    $hold = Read-HoldRecord $HoldPath
    if ($null -ne $hold -and $hold.owner -ceq $owner) {
        Remove-Item -LiteralPath $HoldPath
        Write-Host "Released MOTOR hold for $owner."
    }
    return
}

$expiresAt = [DateTimeOffset]::UtcNow.AddHours(3).ToString("yyyy-MM-dd'T'HH:mm:ss'Z'", [Globalization.CultureInfo]::InvariantCulture)
$hold = @{ owner = $owner; expires_at = $expiresAt } | ConvertTo-Json -Compress

# Publish the complete record in one same-folder rename without replacing an existing hold.
$tempPath = "$HoldPath.$([Guid]::NewGuid().ToString('N')).tmp"
try {
    [IO.File]::WriteAllText($tempPath, $hold)
    [IO.File]::Move($tempPath, $HoldPath)
} finally {
    [IO.File]::Delete($tempPath)
}

$expiry = [DateTimeOffset] $expiresAt
$wait = [Diagnostics.Stopwatch]::StartNew()
$limit = [TimeSpan]::FromSeconds($WaitSeconds)
Write-Host "Waiting up to $limit for MOTOR to grant $owner on narli."
while ($wait.Elapsed -lt $limit) {
    $grant = Read-HoldRecord $GrantPath
    # A grant from an earlier attempt can have the same owner but a different expiry.
    if ($null -ne $grant -and $grant.owner -ceq $owner -and $grant.expires_at -eq $expiry) {
        Write-Host "MOTOR hold granted for $owner after $([int] $wait.Elapsed.TotalSeconds) seconds."
        return
    }
    $remainingMs = ($limit - $wait.Elapsed).TotalMilliseconds
    if ($remainingMs -gt 0) {
        Start-Sleep -Milliseconds ([int] [Math]::Min(15000, $remainingMs))
    }
}
throw "Timed out waiting for MOTOR grant at $GrantPath for the hold at $HoldPath (limit: $limit). Refusing to run without exclusive access."
