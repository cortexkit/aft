param([string]$__aftText)

function __AftAbsolutePath([string]$path) {
    $windows = [IO.Path]::DirectorySeparatorChar -eq [char]92
    $path = $path.Replace('\', '/')
    if ($path -match '^(Microsoft.PowerShell.Core[\\/])?FileSystem::') {
        $path = $path.Substring($Matches[0].Length)
    }
    if ($path -eq '~' -or $path.StartsWith('~/')) {
        if ([string]::IsNullOrEmpty($HOME)) { return }
        $path = $HOME.Replace('\', '/') + $path.Substring(1)
    }
    $drive = ''
    if ($windows -and $path -match '^[a-z]:/') {
        $drive = $path.Substring(0, 2)
        $path = $path.Substring(2)
    } elseif (!$path.StartsWith('/')) {
        return
    } elseif ($windows) {
        if ($path -match '^//[^/]') { return } # Network share, not the current drive
        if ($PWD.Provider.Name -ne 'FileSystem') { return }
        $drive = $PWD.Drive.Name + ':'
    }

    # This is lexical; checking a path must not read or resolve anything on disk.
    $parts = [System.Collections.Generic.List[string]]::new()
    foreach ($part in $path.Split('/')) {
        if ($part -eq '..') {
            if ($parts.Count) { $parts.RemoveAt($parts.Count - 1) }
        } elseif ($part -ne '' -and $part -ne '.') {
            $parts.Add($part)
        }
    }
    @{ Drive = $drive; Parts = $parts }
}

function __AftRemovalReason([string]$path, [bool]$wildcards) {
    $target = __AftAbsolutePath $path
    if (!$target) { return }
    $parts = $target.Parts
    $last = if ($parts.Count) { $parts[$parts.Count - 1] }
    $contents = $wildcards -and ($last -eq '*' -or $last -eq '.*')
    if ($contents) { $parts.RemoveAt($parts.Count - 1) }
    $count = $parts.Count
    $windows = [IO.Path]::DirectorySeparatorChar -eq [char]92
    if (!$count -and !($contents -and $last -eq '.*')) { return 'the whole computer' }
    if ($count -eq 1 -and !($contents -and $last -eq '.*')) {
        if ($windows) {
            if ($parts[0] -in 'Windows', 'Program Files', 'Program Files (x86)', 'ProgramData', 'Users') {
                return 'a system folder of this computer'
            }
        } elseif ($parts[0] -cin 'bin', 'boot', 'dev', 'etc', 'home', 'lib', 'lib32', 'lib64', 'libx32', 'opt', 'proc', 'root', 'run', 'sbin', 'srv', 'sys', 'usr', 'var' -or
                  ((Test-Path variable:IsMacOS) -and $IsMacOS -and $parts[0] -cin 'Applications', 'Library', 'System', 'Users', 'Volumes', 'cores', 'private')) {
            return 'a system folder of this computer'
        }
    }

    $homePath = __AftAbsolutePath $HOME
    if (!$homePath -or $target.Drive -ne $homePath.Drive -or $count -gt $homePath.Parts.Count) { return }
    $comparison = if ($windows) { [StringComparison]::OrdinalIgnoreCase } else { [StringComparison]::Ordinal }
    for ($i = 0; $i -lt $count; $i++) {
        if (![string]::Equals($parts[$i], $homePath.Parts[$i], $comparison)) { return }
    }
    if ($contents -and $count -eq $homePath.Parts.Count) { return 'everything in the home folder' }
    'the home folder or lies above it'
}

$__aftLocationCheck = @'
    foreach ($__aftName in 'Path', 'LiteralPath') {
        if ($PSBoundParameters.ContainsKey($__aftName) -and [string]::IsNullOrEmpty($PSBoundParameters[$__aftName])) {
            $message = "cd: the folder's name is empty, so this command stays in $PWD. (AFT keeps a cd without a name from going to the home folder.)"
            $PSCmdlet.ThrowTerminatingError([System.Management.Automation.ErrorRecord]::new(
                [System.ArgumentException]::new($message), 'AftEmptyLocation', 'InvalidArgument', $null))
        }
    }
'@

$__aftRemovalCheck = @'
    foreach ($__aftName in 'Path', 'LiteralPath') {
        foreach ($__aftCandidate in $PSBoundParameters[$__aftName]) {
            $__aftReason = __AftRemovalReason $__aftCandidate ($__aftName -eq 'Path')
            if ($__aftReason) {
                $label = $__aftCandidate -replace '[\p{Cc}]', '?'
                # Items that came through the pipe earlier are gone already.
                $what = if ($PSCmdlet.MyInvocation.ExpectingInput) { 'it was not' } else { 'nothing was' }
                $message = 'Remove-Item: "{0}" is {1}, so {2} deleted.' -f $label, $__aftReason, $what
                $PSCmdlet.ThrowTerminatingError([System.Management.Automation.ErrorRecord]::new(
                    [System.ArgumentException]::new($message), 'AftProtectedRemoval', 'InvalidArgument', $null))
            }
        }
    }
'@

function __AftInstallPathProxy([string]$name, [string]$check) {
    $native = $ExecutionContext.InvokeCommand.GetCommand(
        "Microsoft.PowerShell.Management\$name", [System.Management.Automation.CommandTypes]::Cmdlet)
    $metadata = [System.Management.Automation.CommandMetadata]::new($native)
    $proxy = [System.Management.Automation.ProxyCommand]::Create($metadata)
    # Paths from a pipe are bound for each item in `process`, not yet in `begin`.
    # Named paths are bound there too, and the real cmdlet hasn't acted on any.
    $process = [regex]::Match($proxy, '(?m)^process\s*\{')
    if (!$process.Success) { throw "Could not install the AFT path check for $name." }
    $proxy = $proxy.Insert($process.Index + $process.Length, "`n$check`n")
    Set-Item -LiteralPath "Function:script:$name" -Value ([scriptblock]::Create($proxy)) -ErrorAction Stop
}

$__aftTree = [System.Management.Automation.Language.Parser]::ParseInput($__aftText, [ref]$null, [ref]$null)
if ($__aftTree.Find({ param($ast) $ast -is [System.Management.Automation.Language.CommandAst] -and $ast.CommandElements.Count -gt 1 -and
        $ast.GetCommandName() -in 'cd', 'Set-Location', 'sl', 'chdir' }, $true)) {
    __AftInstallPathProxy Set-Location $__aftLocationCheck
}
if ($__aftTree.Find({ param($ast) $ast -is [System.Management.Automation.Language.CommandAst] -and
        $ast.GetCommandName() -in 'Remove-Item', 'rm', 'del', 'rd', 'ri', 'erase', 'rmdir' }, $true)) {
    __AftInstallPathProxy Remove-Item $__aftRemovalCheck
}
