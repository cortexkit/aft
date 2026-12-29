use super::{PinnedDir, WindowsAdminMembership, WindowsFileOwner};
use std::fs::OpenOptions;
use std::io;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::{Component, Path};
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::Security::Authorization::{GetSecurityInfo, SE_FILE_OBJECT};
use windows_sys::Win32::Security::{
    CheckTokenMembership, CreateWellKnownSid, EqualSid, GetTokenInformation, TokenElevationType,
    TokenElevationTypeLimited, TokenLinkedToken, TokenOwner, TokenUser,
    WinBuiltinAdministratorsSid, OWNER_SECURITY_INFORMATION, PSID, TOKEN_ELEVATION_TYPE,
    TOKEN_INFORMATION_CLASS, TOKEN_LINKED_TOKEN, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    READ_CONTROL,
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

        let token = current_process_token()?;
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

/// The two owner SIDs needed to compare filesystem owners with the current user
/// or the Administrators group. Token default owners are not necessarily either.
pub struct WindowsOwnerContext {
    token: OwnedHandle,
    user: Vec<usize>,
    administrators: [u32; 17],
}

impl WindowsOwnerContext {
    pub fn new() -> io::Result<Self> {
        let token = current_process_token()?;
        let user = token_information(&token, TokenUser)?;
        // A SID occupies at most 68 bytes and must be aligned on a DWORD.
        let mut administrators = [0u32; 17];
        let mut size = size_of_val(&administrators) as u32;
        // SAFETY: the SID buffer is writable for `size` bytes, and size is writable.
        if unsafe {
            CreateWellKnownSid(
                WinBuiltinAdministratorsSid,
                null_mut(),
                administrators.as_mut_ptr().cast(),
                &mut size,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            token,
            user,
            administrators,
        })
    }

    pub fn administrator_membership(&self) -> io::Result<WindowsAdminMembership> {
        let administrators = self.administrators.as_ptr().cast_mut().cast();
        if Self::is_member(null_mut(), administrators)? {
            return Ok(WindowsAdminMembership::Current);
        }
        // Git for Windows' is_path_owned_by_current_sid also checks the linked
        // token, but only when UAC has limited the current process token.
        let elevation = token_information(&self.token, TokenElevationType)?;
        // SAFETY: the aligned buffer holds the requested TOKEN_ELEVATION_TYPE.
        if unsafe { *elevation.as_ptr().cast::<TOKEN_ELEVATION_TYPE>() }
            != TokenElevationTypeLimited
        {
            return Ok(WindowsAdminMembership::Neither);
        }
        let linked = token_information(&self.token, TokenLinkedToken)?;
        // SAFETY: the aligned buffer holds the requested TOKEN_LINKED_TOKEN.
        let linked = unsafe { (*linked.as_ptr().cast::<TOKEN_LINKED_TOKEN>()).LinkedToken };
        if linked.is_null() {
            return Ok(WindowsAdminMembership::Neither);
        }
        // SAFETY: GetTokenInformation returned an owned handle for TokenLinkedToken.
        let linked = unsafe { OwnedHandle::from_raw_handle(linked) };
        Ok(
            if Self::is_member(linked.as_raw_handle(), administrators)? {
                WindowsAdminMembership::Linked
            } else {
                WindowsAdminMembership::Neither
            },
        )
    }

    fn is_member(token: std::os::windows::io::RawHandle, sid: PSID) -> io::Result<bool> {
        let mut member = 0;
        // SAFETY: the token is either NULL (the effective token) or an open
        // linked token, the SID is initialized, and member is writable.
        if unsafe { CheckTokenMembership(token, sid, &mut member) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(member != 0)
    }

    pub fn owner_of(&self, path: &Path) -> io::Result<WindowsFileOwner> {
        let file = OpenOptions::new()
            .access_mode(READ_CONTROL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        if file.metadata()?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(io::Error::other(
                "cannot read the owner through a reparse point",
            ));
        }
        with_owner_sid(file.as_raw_handle(), |sid| {
            if sid.is_null() {
                return Err(io::Error::other("file owner SID is absent"));
            }
            // SAFETY: the aligned buffer holds TOKEN_USER and its live SID.
            let user = unsafe { (*self.user.as_ptr().cast::<TOKEN_USER>()).User.Sid };
            let administrators = self.administrators.as_ptr().cast_mut().cast();
            // SAFETY: the non-null owner SID, well-known SID, and token user
            // SID point to live buffers for both comparisons.
            Ok(unsafe {
                if EqualSid(sid, administrators) != 0 {
                    WindowsFileOwner::Administrators
                } else if EqualSid(sid, user) != 0 {
                    WindowsFileOwner::CurrentUser
                } else {
                    WindowsFileOwner::Other
                }
            })
        })?
    }
}

fn current_process_token() -> io::Result<OwnedHandle> {
    let mut token = null_mut();
    // SAFETY: the current process pseudo-handle is valid; token is writable.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: OpenProcessToken returned an owned handle on success.
    Ok(unsafe { OwnedHandle::from_raw_handle(token) })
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

fn with_owner_sid<T>(
    file: std::os::windows::io::RawHandle,
    compare: impl FnOnce(PSID) -> T,
) -> io::Result<T> {
    let mut sid = null_mut();
    let mut descriptor = null_mut();
    // SAFETY: the file handle and output pointers are valid. The returned
    // SID is part of the allocated descriptor, which is freed below.
    let status = unsafe {
        GetSecurityInfo(
            file,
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
    let result = compare(sid);
    // SAFETY: GetSecurityInfo allocated the descriptor with LocalAlloc.
    unsafe { LocalFree(descriptor) };
    Ok(result)
}

fn check_owner(dir: &PinnedDir, owners: &[PSID]) -> io::Result<()> {
    let owned = with_owner_sid(dir.file.as_raw_handle(), |sid| {
        !sid.is_null()
            && owners.iter().any(|&owner| {
                // SAFETY: both non-null SIDs are valid until their buffers are freed.
                !owner.is_null() && unsafe { EqualSid(sid, owner) } != 0
            })
    })?;
    if !owned {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "directory owner differs",
        ));
    }
    Ok(())
}
