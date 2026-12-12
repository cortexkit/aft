# Print the parameter metadata of the cmdlets named on stdin (a JSON array)
# in the line format the `cmdlet_table_matches_pwsh` test builds from the
# reader's table, then the approved verbs. Only reads Get-Command metadata.
$ErrorActionPreference = 'Stop'
$names = [Console]::In.ReadToEnd() | ConvertFrom-Json
$skip = @('Verbose', 'Debug', 'ErrorAction', 'WarningAction', 'InformationAction', 'ProgressAction',
  'ErrorVariable', 'WarningVariable', 'InformationVariable', 'OutVariable', 'OutBuffer',
  'PipelineVariable', 'WhatIf', 'Confirm', 'UseTransaction')
# Alternate data streams are a Windows FileSystem provider extension. The
# reader tracks these parameters separately from the portable metadata checked
# here. Out-String's static Stream switch still participates in the comparison.
$fileSystemStream = @('Get-Content', 'Get-Item', 'Set-Content', 'Add-Content', 'Clear-Content', 'Remove-Item')
# Use a FileSystem location for the other provider parameters.
$dir = Join-Path ([IO.Path]::GetTempPath()) "aft-cmdlet-oracle-$PID"
New-Item -ItemType Directory -Force -Path $dir | Out-Null
Push-Location -LiteralPath $dir
function Get-TypeKind([type]$type) {
  if ($type -eq [switch]) { 'Flag' }
  elseif ($type -eq [scriptblock] -or $type -eq [scriptblock[]]) { 'Script' }
  elseif ($type -eq [object] -or $type -eq [object[]] -or $type -eq [psobject] -or $type -eq [psobject[]]) { 'Object' }
  else { 'Text' }
}
$lines = foreach ($name in $names) {
  $command = Get-Command -Name $name -CommandType Cmdlet, Function
  $sets = @($command.ParameterSets)
  "$($command.Name)|$(($sets | ForEach-Object Name) -join ',')"
  $order = [Collections.Generic.List[string]]::new()
  $info = @{}
  for ($i = 0; $i -lt $sets.Count; $i++) {
    foreach ($param in $sets[$i].Parameters) {
      if ($skip -contains $param.Name) { continue }
      if ($param.Name -eq 'Stream' -and $fileSystemStream -contains $command.Name) { continue }
      if (-not $info.ContainsKey($param.Name)) {
        $order.Add($param.Name)
        $info[$param.Name] = @{ Param = $param; Slots = [Collections.Generic.List[string]]::new() }
      }
      $position = if ($param.Position -ge 0) { $param.Position } else { -1 }
      $flags = "$(if ($param.IsMandatory) { 'M' })$(if ($param.ValueFromPipeline) { 'V' })$(if ($param.ValueFromPipelineByPropertyName) { 'P' })$(if ($param.ValueFromRemainingArguments) { 'R' })"
      $info[$param.Name].Slots.Add("${i}:${position}:$flags")
    }
  }
  foreach ($paramName in $order) {
    $entry = $info[$paramName]
    "  $paramName|$(@($entry.Param.Aliases) -join ',')|$(Get-TypeKind $entry.Param.ParameterType)|$($entry.Slots -join ';')"
  }
}
Pop-Location
Remove-Item -LiteralPath $dir -Force
$lines
"verbs|$((Get-Verb | ForEach-Object Verb | Sort-Object -Unique) -join ',')"
