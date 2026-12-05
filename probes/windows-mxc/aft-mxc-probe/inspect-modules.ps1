$ErrorActionPreference = 'Stop'
$modulePath = [string]$env:PSModulePath
[Console]::Out.WriteLine('PSModulePath=' + $modulePath)
$moduleName = 'Microsoft.PowerShell.Utility'
foreach ($directory in $modulePath.Split([IO.Path]::PathSeparator)) {
    if (!$directory) { continue }
    $module = [IO.Path]::Combine($directory, $moduleName)
    foreach ($candidate in $directory, $module) {
        try {
            $entries = [IO.Directory]::GetFileSystemEntries($candidate)
            [Console]::Out.WriteLine('Readable: ' + $candidate + ' (entries=' + $entries.Length + ')')
        } catch {
            [Console]::Out.WriteLine('Cannot enumerate: ' + $candidate + ': ' + $_.Exception.Message)
        }
    }
    try {
        foreach ($manifest in [IO.Directory]::GetFiles($module, "$moduleName.psd1", [IO.SearchOption]::AllDirectories)) {
            try {
                $stream = [IO.File]::OpenRead($manifest)
                $stream.Dispose()
                [Console]::Out.WriteLine('Readable manifest: ' + $manifest)
            } catch {
                [Console]::Out.WriteLine('Cannot read manifest: ' + $manifest + ': ' + $_.Exception.Message)
            }
        }
    } catch {
        [Console]::Out.WriteLine('Cannot search for manifests: ' + $module + ': ' + $_.Exception.Message)
    }
}
try {
    $available = @(Get-Module -ListAvailable Microsoft.PowerShell.Utility -ErrorAction Stop)
    [Console]::Out.WriteLine('Get-Module count=' + $available.Length)
    foreach ($item in $available) {
        [Console]::Out.WriteLine($item.Name + ' ' + $item.Version + ' ' + $item.Path)
    }
    exit 0
} catch {
    [Console]::Error.WriteLine($_.Exception.GetType().FullName + ': ' + $_.Exception.Message)
    exit 1
}
