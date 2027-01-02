use std::ffi::OsStr;
use std::io;
use std::net::TcpListener;
use std::path::Path;
use std::process::{Command, ExitCode};

use super::super::{child, platform, wire::ScanRequest};
use super::paddle::{Models, Paddle};
use super::pixels::Picture;
use super::recogniser::{selection_reply, serve, Reply};
use super::PortablePaths;
use crate::{readers::pdf::raster, scans::ScanDiagnostic, Limits};

const STARTUP: u8 = 4;
const NOT_CONFINED: u8 = 3;
const WARMUP: u8 = 5;
const SESSIONS: u8 = 6;

fn trace_stage(_stage: &'static str) {
    #[cfg(feature = "test-support")]
    if std::env::var_os("AFT_TEST_SCAN_CHILD_TRACE").is_some() {
        eprintln!("scan child {}: {_stage}", std::process::id());
    }
}

#[cfg(feature = "test-support")]
pub(super) fn trace_orientation(angle: u8, confidence: f32) {
    if std::env::var_os("AFT_TEST_SCAN_CHILD_TRACE").is_some() {
        eprintln!(
            "scan child {}: orientation {angle} {confidence:.6}",
            std::process::id()
        );
    }
}

pub(super) fn recogniser_command(
    executable: &Path,
    paths: &PortablePaths,
) -> io::Result<(Command, Option<TcpListener>)> {
    let mut command = Command::new(executable);
    command.env_clear().env("OMP_NUM_THREADS", "1");
    for (name, path) in [
        ("AFT_SCAN_RUNTIME", &paths.runtime),
        ("AFT_SCAN_DETECTION", &paths.detection),
        ("AFT_SCAN_RECOGNITION", &paths.recognition),
        ("AFT_SCAN_DICTIONARY", &paths.dictionary),
        ("AFT_SCAN_ORIENTATION", &paths.orientation),
    ] {
        command.env(name, path);
    }
    #[cfg(target_os = "linux")]
    let listener = {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))?;
        command
            .current_dir("/")
            .env("AFT_SCAN_PROOF", executable)
            .env("AFT_SCAN_PROOF_ADDR", listener.local_addr()?.to_string());
        Some(listener)
    };
    #[cfg(windows)]
    let listener = None;
    Ok((command, listener))
}

fn paths() -> Option<PortablePaths> {
    let absolute = |name| {
        let path = std::path::PathBuf::from(std::env::var_os(name)?);
        path.is_absolute().then_some(path)
    };
    Some(PortablePaths {
        runtime: absolute("AFT_SCAN_RUNTIME")?,
        detection: absolute("AFT_SCAN_DETECTION")?,
        recognition: absolute("AFT_SCAN_RECOGNITION")?,
        dictionary: absolute("AFT_SCAN_DICTIONARY")?,
        orientation: absolute("AFT_SCAN_ORIENTATION")?,
    })
}

/// AFT supplies its existing pinned library loader and verifies the model
/// bytes before we hand them to ONNX Runtime. No document can select these files.
#[doc(hidden)]
pub fn run_entry(
    args: &[impl AsRef<OsStr>],
    open: impl FnOnce(&PortablePaths) -> Option<Models>,
) -> ExitCode {
    let [parent, priority] = args else {
        return ExitCode::FAILURE;
    };
    let Some(parent) = parent.as_ref().to_str().and_then(|v| v.parse::<u32>().ok()) else {
        return ExitCode::FAILURE;
    };
    let idle = match priority.as_ref().to_str() {
        Some("idle") => true,
        Some("open") => false,
        _ => return ExitCode::FAILURE,
    };
    trace_stage("starting");
    std::panic::set_hook(Box::new(|_| std::process::exit(1)));
    if platform::protect_child().is_err()
        || child::close_inherited().is_err()
        || platform::watch_parent(parent).is_err()
    {
        return ExitCode::from(NOT_CONFINED);
    }
    #[cfg(windows)]
    {
        use std::io::Read;
        let mut attached = [0];
        // The supervisor sends this only after assigning the Job Object, so
        // loading and warm-up already have its memory and child-process caps.
        if std::io::stdin().read_exact(&mut attached).is_err() || attached != [1] {
            return ExitCode::from(NOT_CONFINED);
        }
    }
    if idle && background_priority().is_err() {
        return ExitCode::from(NOT_CONFINED);
    }
    trace_stage("opening assets");
    let Some(models) = paths().and_then(|paths| open(&paths)) else {
        return ExitCode::from(STARTUP);
    };
    #[cfg(target_os = "linux")]
    {
        trace_stage("warming one-thread sessions");
        // Initialize CPU feature detection and both graphs with no worker
        // threads. New workers must inherit the same confinement as this one.
        if Paddle::new(&models, 1)
            .and_then(|mut paddle| paddle.warm())
            .is_err()
        {
            return ExitCode::from(WARMUP);
        }
        trace_stage("confining and probing");
        if !single_threaded()
            || cortexkit_sandbox::confine_self_to_open_files().is_err()
            || !super::recogniser::prove_box()
        {
            return ExitCode::from(NOT_CONFINED);
        }
    }
    trace_stage("creating worker sessions");
    let Ok(mut paddle) = Paddle::new(&models, if idle { 2 } else { 4 }) else {
        return ExitCode::from(SESSIONS);
    };
    drop(models);
    trace_stage("warming worker sessions");
    if paddle.warm().is_err() {
        return ExitCode::from(WARMUP);
    }
    trace_stage("ready");
    match serve(|pixels| match paddle.read(pixels) {
        Ok(selection) => selection_reply(selection),
        Err(reason) => Reply::Failed(ScanDiagnostic::Paddle(reason as i64)),
    }) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(target_os = "linux")]
fn single_threaded() -> bool {
    let Ok(mut tasks) = std::fs::read_dir("/proc/self/task") else {
        return false;
    };
    matches!(tasks.next(), Some(Ok(_))) && tasks.next().is_none()
}

pub(in crate::process) fn draw_page(
    bytes: Vec<u8>,
    format: crate::Format,
    scan: ScanRequest,
    limits: Limits,
) -> io::Result<Picture> {
    // On Linux AFT has lowered this reader already (`platform::lower_priority`).
    #[cfg(windows)]
    if scan.idle {
        background_priority()?;
    }
    if format.is_picture() {
        Ok(super::picture::raster(&bytes, format, scan.page))
    } else {
        Ok(raster::picture(bytes, scan.page, limits.unpacked_bytes))
    }
}

#[cfg(target_os = "linux")]
fn background_priority() -> io::Result<()> {
    if unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) } == 0 {
        Ok(())
    } else {
        Err(io::Error::other("could not lower scan priority"))
    }
}

#[cfg(windows)]
fn background_priority() -> io::Result<()> {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, SetPriorityClass, IDLE_PRIORITY_CLASS,
    };
    if unsafe { SetPriorityClass(GetCurrentProcess(), IDLE_PRIORITY_CLASS) } != 0 {
        Ok(())
    } else {
        Err(io::Error::other("could not lower scan priority"))
    }
}

#[cfg(target_os = "linux")]
pub fn scans_can_fill() -> bool {
    on_external_power(Path::new("/sys/class/power_supply"))
}

#[cfg(target_os = "linux")]
fn on_external_power(root: &Path) -> bool {
    let Ok(supplies) = std::fs::read_dir(root) else {
        return false;
    };
    let (mut battery, mut plugged_in) = (false, false);
    for supply in supplies {
        let Ok(supply) = supply else { return false };
        let path = supply.path();
        // A wireless peripheral's battery says nothing about the computer's power.
        if std::fs::read_to_string(path.join("scope")).is_ok_and(|value| value.trim() == "Device") {
            continue;
        }
        let Ok(kind) = std::fs::read_to_string(path.join("type")) else {
            return false;
        };
        if kind.trim() == "Battery" {
            battery = true;
        } else if std::fs::read_to_string(path.join("online"))
            .is_ok_and(|value| value.trim() == "1")
        {
            plugged_in = true;
        }
    }
    !battery || plugged_in
}

#[cfg(all(test, target_os = "linux"))]
#[test]
fn scan_idle_power_depends_on_the_computer_not_its_peripherals() {
    fn supply(root: &Path, name: &str, fields: &[(&str, &str)]) {
        let dir = root.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        for (file, value) in fields {
            std::fs::write(dir.join(file), value).unwrap();
        }
    }

    let dir =
        aft_base::private_storage::create_temp_dir_in(&std::env::temp_dir(), "aft-scan-power")
            .unwrap();
    let root = dir.path();
    assert!(on_external_power(root), "desktop without entries");
    supply(
        root,
        "mouse",
        &[("type", "Battery\n"), ("scope", "Device\n")],
    );
    assert!(on_external_power(root), "desktop with a wireless mouse");
    supply(
        root,
        "BAT0",
        &[("type", "Battery\n"), ("scope", "System\n")],
    );
    supply(root, "AC", &[("type", "Mains\n"), ("online", "1\n")]);
    assert!(on_external_power(root), "laptop on mains");
    supply(root, "AC", &[("online", "0\n")]);
    assert!(!on_external_power(root), "laptop on battery");
    supply(root, "USB-C", &[("type", "USB\n"), ("online", "1\n")]);
    assert!(on_external_power(root), "laptop charging over USB-C");
}

#[cfg(windows)]
pub fn scans_can_fill() -> bool {
    use windows_sys::Win32::System::Power::{GetSystemPowerStatus, SYSTEM_POWER_STATUS};
    let mut status = SYSTEM_POWER_STATUS::default();
    (unsafe { GetSystemPowerStatus(&mut status) }) != 0 && status.ACLineStatus == 1
}
