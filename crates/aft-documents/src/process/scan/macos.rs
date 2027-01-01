use std::io;
use std::ptr::NonNull;

use objc2_core_foundation::{CFRetained, CFString, CFType};

use crate::process::wire::ScanRequest;
use crate::readers::pdf::raster;
use crate::Limits;

use super::pixels::Picture;

pub(in crate::process) fn draw_page(
    bytes: Vec<u8>,
    scan: ScanRequest,
    limits: Limits,
) -> io::Result<Picture> {
    if scan.idle {
        // Only this reader thread is lowered. The supervisor retires this
        // reader after the response, so a call can't inherit background QoS.
        let status = unsafe {
            libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_BACKGROUND, 0)
        };
        if status != 0 {
            return Err(io::Error::other(
                "could not give scan recognition background priority",
            ));
        }
    }
    Ok(raster::picture(bytes, scan.page, limits.unpacked_bytes))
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
        format!("macos-{build}-5")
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
