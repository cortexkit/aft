use std::ffi::{OsStr, OsString};
use std::io;
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::process::Command;
use std::ptr::NonNull;

use objc2_core_foundation::{CFRetained, CFString, CFType};

use crate::process::wire::ScanRequest;
use crate::readers::pdf::raster;
use crate::{Format, Limits};

use super::pixels::Picture;

/// The app that holds `executable`. Outside an app it's the executable itself,
/// so the profile opens nothing more there.
pub(super) fn app_folder(executable: &Path) -> &Path {
    executable
        .parent()
        .filter(|folder| folder.ends_with("Contents/MacOS"))
        .and_then(|folder| folder.ancestors().nth(2))
        .filter(|app| app.extension().is_some_and(|ending| ending == "app"))
        .unwrap_or(executable)
}

pub(super) fn recogniser_command(root: &Path) -> io::Result<(Command, TcpListener)> {
    let failed = || io::Error::other("scan recogniser home is unavailable");
    let home = root.join("documents/recogniser-home");
    aft_base::cache_location::refuse_durable_cache_write(&home)?;
    aft_base::private_storage::create_dir_all(&home)?;
    // Never turn a symlink at this cache entry into a write grant to its
    // target. Seatbelt needs the canonical name of the pinned directory.
    let _home_dir = aft_base::cache_location::pin_cache_child_directory(&home)?;
    let home = home.canonicalize()?;
    let parent = home.parent().ok_or_else(failed)?;
    let proof = parent.join("recogniser-proof");
    let directory = aft_base::cache_location::pin_cache_child_directory(parent)?;
    match directory.open_new_file(OsStr::new("recogniser-proof")) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            directory.open_file(OsStr::new("recogniser-proof"), false)?;
        }
        Err(error) => return Err(error),
    }
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    let executable = aft_base::pinned_executable::path()?.canonicalize()?;
    let executable_dir = executable.parent().ok_or_else(failed)?;
    let caller_home = aft_base::read_deny::home_folder();
    if !caller_home.is_absolute() {
        return Err(failed());
    }
    // Pass paths as parameters so even a path containing quotes cannot alter
    // the Seatbelt profile source.
    let mut command = Command::new("/usr/bin/sandbox-exec");
    command.arg("-p").arg(include_str!("recogniser.sb"));
    for (name, value) in [
        ("AFT_EXECUTABLE", executable.as_path()),
        ("AFT_EXECUTABLE_DIR", executable_dir),
        ("AFT_APP_FOLDER", app_folder(&executable)),
        ("AFT_HOME", home.as_path()),
        ("AFT_HOME_PARENT", parent),
        ("AFT_CALLER_HOME", caller_home.as_path()),
    ] {
        let mut parameter = OsString::from(format!("{name}="));
        parameter.push(value.as_os_str());
        command.arg("-D").arg(parameter);
    }
    command
        .arg(executable)
        .current_dir("/")
        .env_clear()
        .env("HOME", &home)
        .env("CFFIXED_USER_HOME", &home)
        .env("AFT_SCAN_PROOF", proof)
        .env("AFT_SCAN_PROOF_ADDR", listener.local_addr()?.to_string());
    Ok((command, listener))
}

pub(in crate::process) fn draw_page(
    bytes: Vec<u8>,
    format: Format,
    scan: ScanRequest,
    limits: Limits,
) -> io::Result<Picture> {
    if scan.idle && !background_priority() {
        // Only this reader thread is lowered. The supervisor retires this
        // reader after the response, so a call can't inherit background QoS.
        return Err(io::Error::other(
            "could not give scan recognition background priority",
        ));
    }
    if format.is_picture() {
        Ok(super::picture::raster(&bytes, format, scan.page))
    } else {
        Ok(raster::picture(bytes, scan.page, limits.unpacked_bytes))
    }
}

pub(super) fn background_priority() -> bool {
    unsafe { libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0) == 0 }
}

pub(super) fn version() -> &'static str {
    static VERSION: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    VERSION.get_or_init(|| {
        // A macOS update can replace Vision even if its request revision and
        // AFT's own recogniser version stayed the same.
        let mut build = [0u8; 128];
        let mut size = build.len();
        let status = unsafe {
            libc::sysctlbyname(
                c"kern.osversion".as_ptr(),
                build.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        let build = if status == 0 {
            std::str::from_utf8(&build[..size.min(build.len())])
                .unwrap_or_default()
                .trim_matches('\0')
        } else {
            ""
        };
        let build = if !build.is_empty() && build.bytes().all(|b| b.is_ascii_alphanumeric()) {
            build
        } else {
            "unknown"
        };
        format!("macos-{build}-6")
    })
}

pub fn scans_can_fill() -> bool {
    #[link(name = "IOKit", kind = "framework")]
    extern "C" {
        fn IOPSCopyPowerSourcesInfo() -> *mut CFType;
        fn IOPSGetProvidingPowerSourceType(info: &CFType) -> *const CFString;
    }
    // The Copy result is retained; the type string is borrowed from it.
    // Refuse to start background work if macOS can't tell us about power.
    unsafe {
        let Some(info) =
            NonNull::new(IOPSCopyPowerSourcesInfo()).map(|ptr| CFRetained::from_raw(ptr))
        else {
            return false;
        };
        IOPSGetProvidingPowerSourceType(&info)
            .as_ref()
            .is_some_and(|kind| kind.to_string() == "AC Power")
    }
}
