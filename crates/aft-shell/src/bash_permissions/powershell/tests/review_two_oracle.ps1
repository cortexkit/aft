$ErrorActionPreference = 'Stop'

function Assert-Observation($expected, $actual, $label) {
    if ($expected -cne $actual) { throw "$label expected [$expected], saw [$actual]" }
}

function Read-CommandName($source) {
    $tokens = $null
    $errors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseInput($source, [ref]$tokens, [ref]$errors)
    if ($errors.Count -ne 0) { throw "Invalid fixture: $source" }
    $ast.Find({ param($node) $node -is [System.Management.Automation.Language.CommandAst] }, $true).GetCommandName()
}

# Use printf as an argv observer; do not invoke the launchers with code-bearing arguments.
$PSNativeCommandArgumentPassing = 'Standard'
$stopped = /usr/bin/printf '[%s]' --% first second
Assert-Observation '[first][second]' $stopped 'stop parsing'
$value = 'status'
Assert-Observation '[color.ui=never][status]' (/usr/bin/printf '[%s]' 'color.ui=never' $value) 'native argv'

$property = $ExecutionContext.InvokeCommand.GetType().GetProperty('PreCommandLookupAction')
Assert-Observation $true $property.CanWrite 'lookup hook property'

function Get-FixtureValue {
    [CmdletBinding()] param([string]$Label)
    $Label
}
$PSDefaultParameterValues['Get-FixtureValue:Label'] = 'default label'
Assert-Observation 'default label' (Get-FixtureValue) 'default parameter binding'
$PSDefaultParameterValues.Clear()

Assert-Observation 'first,second' (& { $args -join ',' } first second) 'block arguments'

Assert-Observation '[][first][second]' (/usr/bin/printf '[%s]' '' first second) 'standard empty argument'
$PSNativeCommandArgumentPassing = 'Legacy'
Assert-Observation '[first][second]' (/usr/bin/printf '[%s]' '' first second) 'legacy empty argument'

$converted = '1.2' -as [version]
Assert-Observation 'System.Version' $converted.GetType().FullName 'type conversion'

Push-Location
try {
    cd~
    Assert-Observation $HOME (Get-Location).Path 'home location function'
} finally {
    Pop-Location
}

Assert-Observation $true (Get-Command Compress-Archive).Parameters.ContainsKey('DestinationPath') 'archive write target'
Assert-Observation 'npm.cmd' (Read-CommandName 'npm.cmd --version') 'explicit command extension'
Assert-Observation $true (Get-Command Update-TypeData).Parameters.ContainsKey('AppendPath') 'type loader path'

"11 PowerShell permission observations (pwsh $($PSVersionTable.PSVersion))"
