use std::ffi::CStr;
use std::fs::Metadata;
use std::io;
use std::os::unix::fs::MetadataExt;

#[cfg(target_os = "macos")]
mod darwin;

pub(super) fn may_change(path: &CStr, metadata: &Metadata) -> io::Result<bool> {
    // access(2) uses the real credentials, as does the ownership check.
    let uid = unsafe { libc::getuid() };
    if metadata.uid() == uid {
        return Ok(true);
    }
    // access follows the final symlink. The walker checks the target
    // separately, under its own bound, and visits the link's parent too.
    if !metadata.is_symlink() {
        // SAFETY: path is a live NUL-terminated string.
        if unsafe { libc::access(path.as_ptr(), libc::W_OK) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if !matches!(
            error.raw_os_error(),
            Some(libc::EACCES | libc::EPERM | libc::EROFS)
        ) {
            return Err(error);
        }
    }
    acl_may_change(path, uid)
}

#[cfg(target_os = "macos")]
use darwin::acl_may_change;

#[cfg(target_os = "linux")]
fn acl_may_change(path: &CStr, _uid: libc::uid_t) -> io::Result<bool> {
    // The kernel has already evaluated the POSIX access ACL in W_OK; POSIX
    // ACLs have no extra mutation rights. Do not assume narrower semantics
    // for other ACL formats exposed by a mounted filesystem.
    // SAFETY: path is a C string; a null output requests the buffer size.
    let len = unsafe { libc::llistxattr(path.as_ptr(), std::ptr::null_mut(), 0) };
    if len < 0 {
        return Err(io::Error::last_os_error());
    }
    if len == 0 {
        return Ok(false);
    }
    let mut names = vec![0u8; len as usize];
    // SAFETY: the buffer is writable for the supplied size.
    let len = unsafe { libc::llistxattr(path.as_ptr(), names.as_mut_ptr().cast(), names.len()) };
    if len < 0 {
        return Err(io::Error::last_os_error());
    }
    let unknown = names[..len as usize].split(|byte| *byte == 0).any(|name| {
        // User xattrs do not confer OS authority. Treat unfamiliar system
        // attributes and ACLs in other namespaces conservatively.
        (name.starts_with(b"system.")
            || name
                .windows(3)
                .any(|part| part.eq_ignore_ascii_case(b"acl")))
            && !name.starts_with(b"user.")
            && !matches!(
                name,
                b"system.posix_acl_access" | b"system.posix_acl_default"
            )
    });
    if unknown {
        return Err(io::Error::other("unrecognized filesystem ACL"));
    }
    Ok(false)
}
