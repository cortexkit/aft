use std::env;
use std::path::{Path, PathBuf};

use base64::{engine::general_purpose::STANDARD, Engine};
use mxc_sdk::v1::NetworkAction;

use crate::{check, expect, path, run, Fixture};

const PRIMITIVE: &str = "[Console]::Out.WriteLine('ok'); exit 0";
const INSPECT_MODULES: &str = include_str!("inspect-modules.ps1");
const EXPLICIT_IMPORT: &str = r#"
$ErrorActionPreference = 'Stop'
try {
    Import-Module Microsoft.PowerShell.Utility -ErrorAction Stop
    [Console]::Out.WriteLine('Import-Module succeeded')
    Write-Output MXC_POWERSHELL_IMPORT
    exit 0
} catch {
    [Console]::Error.WriteLine($_.Exception.GetType().FullName + ': ' + $_.Exception.Message)
    exit 1
}
"#;

fn checks(f: &Fixture, exe: &Path, label: &str, grant_installation: bool) -> bool {
    let mut passed = true;
    for (name, script, marker) in [
        ("primitive-only", PRIMITIVE, "ok"),
        (
            "module discovery and readability",
            INSPECT_MODULES,
            "Get-Module count=",
        ),
        (
            "explicit Utility import and Write-Output",
            EXPLICIT_IMPORT,
            "MXC_POWERSHELL_IMPORT",
        ),
    ] {
        // EncodedCommand preserves quotes and newlines through CreateProcessW.
        let encoded = STANDARD.encode(
            script
                .encode_utf16()
                .flat_map(u16::to_le_bytes)
                .collect::<Vec<_>>(),
        );
        let mut request = f.request(
            exe,
            &[
                "-NoLogo",
                "-NoProfile",
                "-NonInteractive",
                "-EncodedCommand",
                &encoded,
            ],
            NetworkAction::Deny,
        );
        if grant_installation {
            let installation = path(
                exe.parent()
                    .expect("PowerShell executable must have a parent"),
            );
            request
                .filesystem
                .as_mut()
                .unwrap()
                .readonly_paths
                .push(installation.into());
            println!("Additional PowerShell 7 read-only tool path: {installation}");
        }
        passed &= check(&format!("{label}: {name}"), || {
            expect(run(request)?, 0, marker)
        });
    }
    passed
}

pub(crate) fn diagnose(f: &Fixture, windows_powershell: &Path) -> bool {
    let desktop = checks(
        f,
        windows_powershell,
        "Windows PowerShell diagnostic",
        false,
    );
    let modern = env::var_os("MXC_PROBE_PWSH").map(PathBuf::from);
    let modern = match modern.as_deref().filter(|p| p.is_file()) {
        Some(exe) => checks(f, exe, "PowerShell 7 diagnostic", true),
        None => {
            println!("NOT RUN PowerShell 7 diagnostic: runner pwsh.exe not found");
            true
        }
    };
    desktop && modern
}
