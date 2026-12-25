//! Ask macOS whether the files of an app folder belong to its signature.

use std::ffi::c_void;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFURLCreateFromFileSystemRepresentation(
        allocator: *const c_void,
        path: *const u8,
        length: isize,
        is_directory: u8,
    ) -> *const c_void;
    fn CFRelease(object: *const c_void);
}

#[link(name = "Security", kind = "framework")]
extern "C" {
    fn SecStaticCodeCreateWithPath(
        path: *const c_void,
        flags: u32,
        code: *mut *const c_void,
    ) -> i32;
    fn SecStaticCodeCheckValidity(
        code: *const c_void,
        flags: u32,
        requirement: *const c_void,
    ) -> i32;
}

/// `kSecCSDoNotValidateExecutable`: skip the hashes of the program's own
/// pages. The program comes from one open file, and the kernel checks them.
const SKIP_PROGRAM_PAGES: u32 = 1 << 1;
/// `kSecCSNoNetworkAccess`: a daemon must start without a network.
const NO_NETWORK: u32 = 1 << 29;

/// The results of `Security/CSCommon.h` that say that files of the folder and
/// the signature don't belong together.
const NOT_ONE_VERSION: [(i32, &str); 9] = [
    (-67061, "errSecCSSignatureFailed"),
    (-67056, "errSecCSResourcesNotFound"),
    (-67055, "errSecCSResourcesInvalid"),
    (-67054, "errSecCSBadResource"),
    (-67030, "errSecCSInfoPlistFailed"),
    (-67029, "errSecCSNoMainExecutable"),
    (-67028, "errSecCSBadBundleFormat"),
    (-67023, "errSecCSResourceDirectoryFailed"),
    (-67021, "errSecCSBadNestedCode"),
];

struct Object(*const c_void);
impl Drop for Object {
    fn drop(&mut self) {
        // SAFETY: only made from a non-null object that this module owns.
        unsafe { CFRelease(self.0) }
    }
}

/// Refuse a folder whose files don't match its signature. Any other result is
/// accepted: an unsigned program names no files, and whether macOS trusts who
/// signed it was settled when the running program was started.
pub(super) fn check(folder: &Path) -> Result<(), String> {
    let status = status(folder)?;
    match NOT_ONE_VERSION.iter().find(|(code, _)| *code == status) {
        Some((code, name)) => Err(format!("{name} ({code})")),
        None => Ok(()),
    }
}

fn status(folder: &Path) -> Result<i32, String> {
    let path = folder.as_os_str().as_bytes();
    // SAFETY: the pointer and the length describe `path`, which outlives the
    // call; the default allocator is null.
    let url = unsafe {
        CFURLCreateFromFileSystemRepresentation(
            std::ptr::null(),
            path.as_ptr(),
            path.len() as isize,
            1,
        )
    };
    if url.is_null() {
        return Err(format!("macOS cannot name {}", folder.display()));
    }
    let url = Object(url);
    let mut code = std::ptr::null();
    // SAFETY: `url` is a live CFURL and `code` receives an object to release.
    let created = unsafe { SecStaticCodeCreateWithPath(url.0, 0, &mut code) };
    if created != 0 || code.is_null() {
        return Ok(created);
    }
    let code = Object(code);
    // SAFETY: `code` is a live SecStaticCode; no requirement is given.
    Ok(unsafe {
        SecStaticCodeCheckValidity(code.0, SKIP_PROGRAM_PAGES | NO_NETWORK, std::ptr::null())
    })
}
