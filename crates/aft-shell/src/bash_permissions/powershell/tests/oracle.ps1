# Ported from OpenCode (packages/core/test/shell-scan/powershell-runtime.test.ts, 5b84793fac).
# Copyright (c) 2025 opencode. MIT License; see ../../../../THIRD-PARTY-NOTICES.txt.
$ErrorActionPreference = 'Stop'
[Console]::InputEncoding = [System.Text.UTF8Encoding]::new($false)
[Console]::OutputEncoding = [System.Text.UTF8Encoding]::new($false)
$probe = 'Invoke-ProbeB'
$script:seen = [System.Collections.Generic.List[string]]::new()
function Invoke-ProbeA { [void]$script:seen.Add('Invoke-ProbeA'); 1 }
function Invoke-ProbeB { [void]$script:seen.Add('Invoke-ProbeB'); 1 }
function Invoke-ProbeC { [void]$script:seen.Add('Invoke-ProbeC'); 1 }
function Invoke-ProbeBlock {
  [void]$script:seen.Add('Invoke-ProbeBlock')
  foreach ($argument in $args) {
    if ($argument -is [scriptblock]) { & $argument }
  }
}
$results = foreach ($source in (ConvertFrom-Json -InputObject ([Console]::In.ReadToEnd()))) {
  $tokens = $null
  $errors = $null
  $ast = [System.Management.Automation.Language.Parser]::ParseInput($source, [ref]$tokens, [ref]$errors)
  $nodes = @($ast.FindAll({ param($node) $node -is [System.Management.Automation.Language.CommandAst] }, $true))
  $commands = @($nodes | ForEach-Object {
    @{
      name = $_.GetCommandName()
      text = $_.Extent.Text
      start = $_.Extent.StartOffset
      end = $_.Extent.EndOffset
    }
  })
  $script:seen.Clear()
  $runtimeError = $null
  $unsafe = @($nodes | Where-Object {
    $name = $_.GetCommandName()
    ($name -and $name -notin @('Invoke-ProbeA', 'Invoke-ProbeB', 'Invoke-ProbeC', 'Invoke-ProbeBlock', 'ForEach-Object')) -or
    (!$name -and $_.CommandElements[0] -isnot [System.Management.Automation.Language.ScriptBlockExpressionAst])
  })
  $files = @($ast.FindAll({ param($node)
    $node -is [System.Management.Automation.Language.FileRedirectionAst] -and $node.Location.Extent.Text -ne '$null'
  }, $true))
  $background = @($ast.FindAll({ param($node)
    $node -is [System.Management.Automation.Language.PipelineAst] -and $node.Background
  }, $true))
  if ($errors.Count -eq 0 -and $unsafe.Count -eq 0 -and $files.Count -eq 0 -and $background.Count -eq 0) {
    try { & ([scriptblock]::Create($source)) | Out-Null }
    catch { $runtimeError = $_.Exception.Message }
  }
  @{
    source = $source
    commands = $commands
    errors = @($errors | ForEach-Object { $_.ErrorId })
    executed = @($script:seen.ToArray())
    runtimeError = $runtimeError
  }
}
ConvertTo-Json -InputObject @($results) -Depth 10 -Compress
