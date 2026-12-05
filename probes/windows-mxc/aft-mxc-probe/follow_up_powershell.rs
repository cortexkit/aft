use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::{env, fs};

use mxc_sdk::v1::{
    self, ContainerRequest, ExecutionResult, NetworkAction, SpawnOptions, WaitResult,
};
use windows::Win32::Foundation::{FILETIME, HANDLE};
use windows::Win32::System::Threading::{
    GetExitCodeProcess, GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};

use crate::{path, print_result, Fixture, Result};

const CONFIG_CONTROL: &str = "\
[Console]::WriteLine('version=' + $PSVersionTable.PSVersion); \
[Console]::WriteLine('PSModulePath=' + $env:PSModulePath); \
[Console]::WriteLine('PSModuleAnalysisCachePath=' + $env:PSModuleAnalysisCachePath); \
$suffix = if ($PSVersionTable.PSEdition -eq 'Desktop') { 'Microsoft\\Windows\\PowerShell' } else { 'Microsoft\\PowerShell' }; \
$cache = [IO.Path]::Combine($env:LOCALAPPDATA, $suffix); \
[Console]::WriteLine('cache=' + $cache); \
$file = [IO.Path]::Combine($cache, ('mxc-probe-cache-' + $PID + '.tmp')); \
try { \
    [IO.File]::Open($file, 'CreateNew').Dispose(); \
    [IO.File]::Delete($file); \
    [Console]::WriteLine('cache write: allowed'); \
} catch { \
    [Console]::Error.WriteLine($_.Exception.ToString()); \
    exit 1; \
}";

const COMMANDS: &[(&str, &str, &str)] = &[
    ("Write-Output", "Write-Output MXC_WRITE_OUTPUT", "MXC_WRITE_OUTPUT"),
    (
        "Get-ChildItem",
        "(Get-ChildItem -LiteralPath 'autoload.txt').Name",
        "autoload.txt",
    ),
    (
        "Select-String",
        "(Select-String -LiteralPath 'autoload.txt' -Pattern 'MXC_SELECT_STRING').Line",
        "MXC_SELECT_STRING",
    ),
    (
        "pipeline",
        "(Get-ChildItem -LiteralPath 'autoload.txt' | Where-Object { !$_.PSIsContainer } | Select-Object -First 1).Name",
        "autoload.txt",
    ),
];

pub(super) fn matrix(f: &Fixture, system: &Path) -> Result<()> {
    let desktop = system.join(r"WindowsPowerShell\v1.0\powershell.exe");
    let desktop_modules = desktop.with_file_name("Modules");
    let modern = env::var_os("MXC_PROBE_PWSH")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("runner pwsh.exe path not set"))?;
    let local = env::var_os("LOCALAPPDATA")
        .map(std::path::PathBuf::from)
        .ok_or_else(|| anyhow::anyhow!("LOCALAPPDATA missing from the runner environment"))?;
    let script = f.rw.join("autoload.ps1");
    fs::write(&script, "Write-Output MXC_PS1\r\n")?;
    fs::write(f.rw.join("autoload.txt"), "MXC_SELECT_STRING\r\n")?;

    for (label, exe, is_modern, cache_suffix) in [
        (
            "PowerShell 5.1",
            &desktop,
            false,
            r"Microsoft\Windows\PowerShell",
        ),
        ("PowerShell 7", &modern, true, r"Microsoft\PowerShell"),
    ] {
        let own_modules = exe.with_file_name("Modules");
        anyhow::ensure!(
            exe.is_file() && own_modules.is_dir(),
            "missing {label} installation: {}",
            exe.display()
        );
        let module_path = if is_modern {
            format!("{};{}", own_modules.display(), desktop_modules.display())
        } else {
            path(&desktop_modules).into()
        };
        let cache = local.join(cache_suffix);
        fs::create_dir_all(&cache)?;
        println!(
            "{label}: cache directory {} starts with {} entries",
            cache.display(),
            fs::read_dir(&cache)?.count()
        );

        // Run both no-grant groups before the writable groups so the probe cannot warm their cache.
        for grant_cache in [false, true] {
            for limited in [false, true] {
                let module_mode = if limited {
                    "installation-only"
                } else {
                    "runner-default"
                };
                let cache_mode = if grant_cache {
                    "read-write"
                } else {
                    "not-granted"
                };
                let group = format!("{label} / {module_mode} / cache {cache_mode}");
                if limited {
                    println!("{group}: requested PSModulePath={module_path}");
                }
                let request = |flag, body| {
                    let mut request = f.request(
                        exe,
                        &["-NoLogo", "-NoProfile", "-NonInteractive", flag, body],
                        NetworkAction::Deny,
                    );
                    let fs = request.filesystem.as_mut().unwrap();
                    fs.readonly_paths.push(path(&desktop_modules).into());
                    if is_modern {
                        // Keep the earlier read-only executable grant, which also covers its Modules folder.
                        fs.readonly_paths.push(path(exe.parent().unwrap()).into());
                    }
                    if grant_cache {
                        fs.readwrite_paths.push(path(&cache).into());
                    }
                    if limited {
                        request
                            .environment
                            .as_mut()
                            .unwrap()
                            .push(("PSModulePath".into(), module_path.clone()));
                    }
                    request
                };

                observe(
                    &group,
                    "environment and cache control",
                    request("-Command", CONFIG_CONTROL),
                    "cache write: allowed",
                );
                for &(name, command, marker) in COMMANDS {
                    observe(&group, name, request("-Command", command), marker);
                }
                observe(
                    &group,
                    "script file",
                    request("-File", path(&script)),
                    "MXC_PS1",
                );
            }
        }
    }
    Ok(())
}

fn observe(group: &str, name: &str, request: ContainerRequest, marker: &str) {
    println!("\n=== {group} / {name} ===");
    match run_timed(request) {
        Ok(report) => {
            let matched = String::from_utf8_lossy(&report.stdout)
                .lines()
                .any(|line| line.trim() == marker);
            println!("Expected stdout line {marker:?}: {matched}");
        }
        Err(e) => println!("SDK error: {e}\n{e:#?}"),
    }
}

fn run_timed(request: ContainerRequest) -> Result<ExecutionResult> {
    println!("MXC command: {}", request.command);
    let mut process = v1::spawn(request, SpawnOptions::default())?;
    drop(process.take_stdin());
    // Keep an OS handle while the SDK waits and tears down the container. OS timestamps
    // measure the shell lifetime, not container setup, output draining, or teardown.
    let retained = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process.id()) }
        .map(|handle| unsafe { OwnedHandle::from_raw_handle(handle.0) });
    let result = process.wait_with_output_detailed();
    match retained {
        Ok(retained) => {
            let handle = HANDLE(retained.as_raw_handle());
            match process_elapsed_ms(handle) {
                Ok(ms) => println!("Process creation to exit: {ms:.3} ms"),
                Err(e) => println!("Process timing unavailable: {e:#}"),
            }
            if matches!(&result, Ok(r) if r.outcome == WaitResult::TimedOut) {
                let mut code = 0;
                if unsafe { GetExitCodeProcess(handle, &mut code) }.is_ok() {
                    println!("Windows exit after SDK timeout: {code} (0x{code:08x})");
                }
            }
        }
        Err(e) => println!("Process timing handle unavailable: {e}"),
    }
    let result = result?;
    print_result(&result);
    Ok(result)
}

fn process_elapsed_ms(handle: HANDLE) -> Result<f64> {
    let [mut start, mut end, mut kernel, mut user] = [FILETIME::default(); 4];
    unsafe { GetProcessTimes(handle, &mut start, &mut end, &mut kernel, &mut user)? };
    let ticks =
        |value: FILETIME| (u64::from(value.dwHighDateTime) << 32) | u64::from(value.dwLowDateTime);
    let elapsed = ticks(end)
        .checked_sub(ticks(start))
        .ok_or_else(|| anyhow::anyhow!("Windows did not report a valid process exit time"))?;
    Ok(elapsed as f64 / 10_000.0)
}
