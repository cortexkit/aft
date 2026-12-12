// PowerShell 7.5.2 on Windows: InitialSessionState.BuiltInAliases.
// https://github.com/PowerShell/PowerShell/blob/v7.5.2/src/System.Management.Automation/engine/InitialSessionState.cs#L4691-L4874
const WIN7_ALIASES: &[(&str, &[&str])] = &[
    ("Add-Content", &["ac"]),
    ("Clear-Content", &["clc"]),
    ("Clear-History", &["clhy"]),
    ("Clear-Host", &["clear", "cls"]),
    ("Clear-Item", &["cli"]),
    ("Clear-ItemProperty", &["clp"]),
    ("Clear-Variable", &["clv"]),
    ("Compare-Object", &["compare", "diff"]),
    ("Connect-PSSession", &["cnsn"]),
    ("Convert-Path", &["cvpa"]),
    ("Copy-Item", &["copy", "cp", "cpi"]),
    ("Copy-ItemProperty", &["cpp"]),
    ("Disable-PSBreakpoint", &["dbp"]),
    ("Disconnect-PSSession", &["dnsn"]),
    ("Enable-PSBreakpoint", &["ebp"]),
    ("Enter-PSSession", &["etsn"]),
    ("Exit-PSSession", &["exsn"]),
    ("Export-Alias", &["epal"]),
    ("Export-Csv", &["epcsv"]),
    ("ForEach-Object", &["%", "foreach"]),
    ("Format-Custom", &["fc"]),
    ("Format-List", &["fl"]),
    ("Format-Table", &["ft"]),
    ("Format-Wide", &["fw"]),
    ("Get-Alias", &["gal"]),
    ("Get-ChildItem", &["dir", "gci", "ls"]),
    ("Get-Command", &["gcm"]),
    ("Get-Content", &["cat", "gc", "type"]),
    ("Get-Error", &["gerr"]),
    ("Get-History", &["ghy", "h", "history"]),
    ("Get-Item", &["gi"]),
    ("Get-ItemProperty", &["gp"]),
    ("Get-ItemPropertyValue", &["gpv"]),
    ("Get-Job", &["gjb"]),
    ("Get-Location", &["gl", "pwd"]),
    ("Get-Member", &["gm"]),
    ("Get-Module", &["gmo"]),
    ("Get-Process", &["gps", "ps"]),
    ("Get-PSBreakpoint", &["gbp"]),
    ("Get-PSCallStack", &["gcs"]),
    ("Get-PSDrive", &["gdr"]),
    ("Get-PSSession", &["gsn"]),
    ("Get-Service", &["gsv"]),
    ("Get-Unique", &["gu"]),
    ("Get-Variable", &["gv"]),
    ("Group-Object", &["group"]),
    ("help", &["man"]),
    ("Import-Alias", &["ipal"]),
    ("Import-Csv", &["ipcsv"]),
    ("Import-Module", &["ipmo"]),
    ("Invoke-CimMethod", &["icim"]),
    ("Invoke-Command", &["icm"]),
    ("Invoke-Expression", &["iex"]),
    ("Invoke-History", &["ihy", "r"]),
    ("Invoke-Item", &["ii"]),
    ("Invoke-RestMethod", &["irm"]),
    ("Invoke-WebRequest", &["iwr"]),
    ("Measure-Object", &["measure"]),
    ("mkdir", &["md"]),
    ("Move-Item", &["mi", "move", "mv"]),
    ("Move-ItemProperty", &["mp"]),
    ("New-Alias", &["nal"]),
    ("New-Item", &["ni"]),
    ("New-Module", &["nmo"]),
    ("New-PSDrive", &["mount", "ndr"]),
    ("New-PSSession", &["nsn"]),
    ("New-Variable", &["nv"]),
    ("Out-GridView", &["ogv"]),
    ("Out-Host", &["oh"]),
    ("Pop-Location", &["popd"]),
    ("Push-Location", &["pushd"]),
    ("Receive-Job", &["rcjb"]),
    ("Receive-PSSession", &["rcsn"]),
    ("Remove-Item", &["del", "erase", "rd", "ri", "rm", "rmdir"]),
    ("Remove-ItemProperty", &["rp"]),
    ("Remove-Job", &["rjb"]),
    ("Remove-Module", &["rmo"]),
    ("Remove-PSBreakpoint", &["rbp"]),
    ("Remove-PSDrive", &["rdr"]),
    ("Remove-PSSession", &["rsn"]),
    ("Remove-Variable", &["rv"]),
    ("Rename-Item", &["ren", "rni"]),
    ("Rename-ItemProperty", &["rnp"]),
    ("Resolve-Path", &["rvpa"]),
    ("Select-Object", &["select"]),
    ("Select-String", &["sls"]),
    ("Set-Alias", &["sal"]),
    ("Set-Item", &["si"]),
    ("Set-ItemProperty", &["sp"]),
    ("Set-Location", &["cd", "chdir", "sl"]),
    ("Set-PSBreakpoint", &["sbp"]),
    ("Set-Variable", &["set", "sv"]),
    ("Show-Command", &["shcm"]),
    ("Sort-Object", &["sort"]),
    ("Start-Job", &["sajb"]),
    ("Start-Process", &["saps", "start"]),
    ("Start-Service", &["sasv"]),
    ("Start-Sleep", &["sleep"]),
    ("Stop-Job", &["spjb"]),
    ("Stop-Process", &["kill", "spps"]),
    ("Stop-Service", &["spsv"]),
    ("Tee-Object", &["tee"]),
    ("Wait-Job", &["wjb"]),
    ("Where-Object", &["?", "where"]),
    ("Write-Output", &["echo", "write"]),
];

// Windows PowerShell also defines these legacy aliases. Its WebRequest
// aliases are documented at https://learn.microsoft.com/powershell/module/microsoft.powershell.utility/invoke-webrequest?view=powershell-5.1#aliases.
const LEGACY_ALIASES: &[(&str, &[&str])] = &[
    ("Add-PSSnapin", &["asnp"]),
    ("Export-PSSession", &["epsn"]),
    ("Get-PSSnapin", &["gsnp"]),
    ("Get-WmiObject", &["gwmi"]),
    ("Import-PSSession", &["ipsn"]),
    ("Invoke-WebRequest", &["curl", "wget"]),
    ("Invoke-WmiMethod", &["iwmi"]),
    ("New-PSSessionConfigurationFile", &["npssc"]),
    ("powershell_ise.exe", &["ise"]),
    ("Remove-PSSnapin", &["rsnp"]),
    ("Remove-WmiObject", &["rwmi"]),
    ("Resume-Job", &["rujb"]),
    ("Set-Content", &["sc"]),
    ("Set-WmiInstance", &["swmi"]),
    ("Suspend-Job", &["sujb"]),
    ("Trace-Command", &["trcm"]),
];

// Aliases exported by module manifests shipped with Windows PowerShell 5.1 and
// pwsh: CimCmdlets.psd1 (both editions), Microsoft.PowerShell.Management.psd1,
// Microsoft.PowerShell.Utility.psd1, PowerShellGet.psd1 2.x and
// Microsoft.PowerShell.PSResourceGet.psd1 (pwsh 7.4+). `icim` is already in
// WIN7_ALIASES. DISM.psd1 also exports Apply-WindowsUnattend, whose verb is not
// in PowerShell's approved-verb list and therefore needs an explicit entry.
// Keep bare names unreadable: a shipped alias may shadow a same-named native program.
const SHIPPED_MODULE_COMMANDS: &[(&str, &[&str])] = &[
    ("Get-CimInstance", &["gcim"]),
    ("Set-CimInstance", &["scim"]),
    ("New-CimInstance", &["ncim"]),
    ("Remove-CimInstance", &["rcim"]),
    ("Get-CimAssociatedInstance", &["gcai"]),
    ("Register-CimIndicationEvent", &["rcie"]),
    ("New-CimSession", &["ncms"]),
    ("Remove-CimSession", &["rcms"]),
    ("Get-CimSession", &["gcms"]),
    ("New-CimSessionOption", &["ncso"]),
    ("Get-CimClass", &["gcls"]),
    ("Get-Clipboard", &["gcb"]),
    ("Get-ComputerInfo", &["gin"]),
    ("Get-TimeZone", &["gtz"]),
    ("Set-Clipboard", &["scb"]),
    ("Set-TimeZone", &["stz"]),
    ("Format-Hex", &["fhx"]),
    ("ConvertFrom-String", &["cfs"]),
    ("Install-Module", &["inmo"]),
    ("Find-Module", &["fimo"]),
    ("Update-Module", &["upmo"]),
    ("Publish-Module", &["pumo"]),
    ("Find-PSResource", &["fdres"]),
    ("Get-InstalledPSResource", &["Get-PSResource", "gres"]),
    ("Install-PSResource", &["isres"]),
    ("Publish-PSResource", &["pbres"]),
    ("Save-PSResource", &["svres"]),
    ("Update-PSResource", &["udres"]),
    ("Uninstall-PSResource", &["usres"]),
    ("Apply-WindowsUnattend", &[]),
];

fn groups(legacy: bool) -> impl Iterator<Item = &'static (&'static str, &'static [&'static str])> {
    WIN7_ALIASES
        .iter()
        .chain(legacy.then_some(LEGACY_ALIASES).into_iter().flatten())
        .chain(SHIPPED_MODULE_COMMANDS)
}

pub(super) fn canonical(head: &str, legacy: bool) -> &str {
    groups(legacy)
        .find(|(cmdlet, aliases)| {
            cmdlet.eq_ignore_ascii_case(head)
                || aliases.iter().any(|alias| alias.eq_ignore_ascii_case(head))
        })
        .map_or(head, |(cmdlet, _)| cmdlet)
}

/// Whether the name is a command or alias in the default session's alias table.
pub(super) fn known(name: &str, legacy: bool) -> bool {
    groups(legacy).any(|(cmdlet, aliases)| {
        cmdlet.eq_ignore_ascii_case(name)
            || aliases.iter().any(|alias| alias.eq_ignore_ascii_case(name))
    })
}

pub(super) fn alternates<'a>(
    canonical: &'a str,
    legacy: bool,
) -> impl Iterator<Item = &'a str> + 'a {
    groups(legacy)
        .filter(move |(cmdlet, _)| cmdlet.eq_ignore_ascii_case(canonical))
        .flat_map(|(_, aliases)| aliases.iter().map(|&alias| -> &'a str { alias }))
}
