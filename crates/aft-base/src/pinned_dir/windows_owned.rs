use super::PinnedDir;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    EqualSid, GetTokenInformation, TokenOwner, TokenUser, OWNER_SECURITY_INFORMATION, PSID,
    TOKEN_INFORMATION_CLASS, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

impl PinnedDir {
    /// Create a relative directory tree below an existing parent. Never follow
    /// reparse points, and require the parent and descendants to be owned by
    /// the current user or the process token's default owner.
    pub fn ensure_owned_descendant(parent: &Path, relative: &Path) -> io::Result<()> {
        if !parent.is_absolute()
            || relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|c| matches!(c, Component::Normal(_)))
        {
            return Err(io::Error::other(
                "expected an absolute parent and relative directory",
            ));
        }

        let mut token = null_mut();
        // SAFETY: the current process pseudo-handle is valid; token is writable.
        if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: OpenProcessToken returned an owned handle on success.
        let token = unsafe { OwnedHandle::from_raw_handle(token) };
        let user = token_information(&token, TokenUser)?;
        let owner = token_information(&token, TokenOwner)?;
        // SAFETY: the aligned buffers contain TOKEN_USER and TOKEN_OWNER
        // respectively, including the SIDs referenced by those structures.
        let owners = unsafe {
            [
                (*user.as_ptr().cast::<TOKEN_USER>()).User.Sid,
                (*owner.as_ptr().cast::<TOKEN_OWNER>()).Owner,
            ]
        };

        let mut dir = Self::repair_walk(parent)?;
        check_owner(&dir, &owners)?;
        for component in relative.components() {
            let name = component.as_os_str();
            // Both opens and creates resolve the next name relative to the
            // pinned handle, so moving an ancestor cannot redirect creation.
            dir = match dir.repair_child(name) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    match dir.repair_create_dir(name) {
                        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                            dir.repair_child(name)?
                        }
                        other => other?,
                    }
                }
                other => other?,
            };
            check_owner(&dir, &owners)?;
        }
        if !dir.same_identity(&Self::repair_walk(&parent.join(relative))?)? {
            return Err(io::Error::other("directory moved while being prepared"));
        }
        Ok(())
    }
}

fn token_information(token: &OwnedHandle, kind: TOKEN_INFORMATION_CLASS) -> io::Result<Vec<usize>> {
    let mut size = 0;
    // SAFETY: with no buffer, only the required size is written.
    unsafe { GetTokenInformation(token.as_raw_handle(), kind, null_mut(), 0, &mut size) };
    if size == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    // SAFETY: buffer is aligned and holds at least size bytes.
    if unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            kind,
            buffer.as_mut_ptr().cast(),
            size,
            &mut size,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(buffer)
}

fn check_owner(dir: &PinnedDir, owners: &[PSID]) -> io::Result<()> {
    let mut sid = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: the directory handle and output pointers are valid. The returned
    // SID is part of the allocated descriptor, which is freed below.
    let status = unsafe {
        GetSecurityInfo(
            dir.file.as_raw_handle(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut sid,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        )
    };
    if status != 0 {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    // SAFETY: all non-null SIDs are valid until their buffers are freed.
    let owned = !sid.is_null()
        && owners
            .iter()
            .any(|&owner| !owner.is_null() && unsafe { EqualSid(sid, owner) } != 0);
    // SAFETY: GetSecurityInfo allocated the descriptor with LocalAlloc.
    unsafe { LocalFree(descriptor) };
    if !owned {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "directory owner differs",
        ));
    }
    Ok(())
}
