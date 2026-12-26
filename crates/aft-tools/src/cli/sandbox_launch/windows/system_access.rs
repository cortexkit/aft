//! Lets Windows itself look into a folder that belongs to the person alone.

use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use windows_sys::Win32::Foundation::{LocalFree, ERROR_SUCCESS};
use windows_sys::Win32::Security::Authorization::{
    GetNamedSecurityInfoW, SetEntriesInAclW, EXPLICIT_ACCESS_W, GRANT_ACCESS, NO_MULTIPLE_TRUSTEE,
    SE_FILE_OBJECT, TRUSTEE_IS_SID, TRUSTEE_IS_USER, TRUSTEE_W,
};
use windows_sys::Win32::Security::{
    AclSizeInformation, CreateWellKnownSid, EqualSid, GetAce, GetAclInformation,
    GetSecurityDescriptorControl, InitializeSecurityDescriptor, SetFileSecurityW,
    SetSecurityDescriptorControl, SetSecurityDescriptorDacl, WinBuiltinAdministratorsSid,
    WinLocalSystemSid, ACCESS_ALLOWED_ACE, ACL, ACL_SIZE_INFORMATION, DACL_SECURITY_INFORMATION,
    INHERIT_ONLY_ACE, NO_INHERITANCE, PSID, SECURITY_DESCRIPTOR, SE_DACL_AUTO_INHERITED,
    SE_DACL_PROTECTED, WELL_KNOWN_SID_TYPE,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_GENERIC_EXECUTE, FILE_GENERIC_READ};

const LOOK: u32 = FILE_GENERIC_READ | FILE_GENERIC_EXECUTE;

/// `ACCESS_ALLOWED_ACE_TYPE` and `SECURITY_DESCRIPTOR_REVISION`; the headers'
/// values, which windows-sys keeps in modules that AFT doesn't use.
const ALLOWED: u8 = 0;
const REVISION: u32 = 1;

/// Give `SYSTEM` the right to list `folder`, if neither it nor the
/// administrators have one. Windows creates a sandbox with its own services,
/// and refuses to when they can't look into the folder of a closed name that
/// doesn't exist. Ordinary folders of a person have such an entry; those that
/// CortexKit makes private don't. Nothing below the folder changes, and
/// `SYSTEM` can take this right by itself anyway.
pub(super) fn ensure(folder: &Path) -> io::Result<()> {
    let name: Vec<u16> = folder.as_os_str().encode_wide().chain([0]).collect();
    let mut acl: *mut ACL = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: `name` ends with a zero, the outputs are valid, and `descriptor`,
    // which owns what `acl` points to, is freed at the end by `Owned`.
    let status = unsafe {
        GetNamedSecurityInfoW(
            name.as_ptr(),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut acl,
            std::ptr::null_mut(),
            &mut descriptor,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let _descriptor = Owned(descriptor);
    // Without a list, everybody has access.
    if acl.is_null() {
        return Ok(());
    }
    let system = well_known(WinLocalSystemSid)?;
    let administrators = well_known(WinBuiltinAdministratorsSid)?;
    for known in [&system, &administrators] {
        // SAFETY: `acl` stays valid as long as `_descriptor`.
        if unsafe { allows(acl, known) }? {
            return Ok(());
        }
    }
    let entry = EXPLICIT_ACCESS_W {
        grfAccessPermissions: LOOK,
        grfAccessMode: GRANT_ACCESS,
        grfInheritance: NO_INHERITANCE,
        Trustee: TRUSTEE_W {
            pMultipleTrustee: std::ptr::null_mut(),
            MultipleTrusteeOperation: NO_MULTIPLE_TRUSTEE,
            TrusteeForm: TRUSTEE_IS_SID,
            TrusteeType: TRUSTEE_IS_USER,
            ptstrName: system.as_ptr().cast_mut().cast(),
        },
    };
    let mut merged: *mut ACL = std::ptr::null_mut();
    // SAFETY: one entry whose SID outlives the call; `merged` is freed below.
    let status = unsafe { SetEntriesInAclW(1, &entry, acl, &mut merged) };
    if status != ERROR_SUCCESS {
        return Err(io::Error::from_raw_os_error(status as i32));
    }
    let _merged = Owned(merged.cast());
    // SAFETY: every pointer names a live value of the type that the call takes.
    // SetFileSecurityW changes this folder only; the newer call would write the
    // inherited entries of everything below it again.
    unsafe {
        let mut control = 0;
        let mut revision = 0;
        check(GetSecurityDescriptorControl(
            descriptor,
            &mut control,
            &mut revision,
        ))?;
        let kept = SE_DACL_PROTECTED | SE_DACL_AUTO_INHERITED;
        let mut new = std::mem::zeroed::<SECURITY_DESCRIPTOR>();
        let new = (&raw mut new).cast();
        check(InitializeSecurityDescriptor(new, REVISION))?;
        check(SetSecurityDescriptorDacl(new, 1, merged, 0))?;
        check(SetSecurityDescriptorControl(new, kept, control & kept))?;
        check(SetFileSecurityW(
            name.as_ptr(),
            DACL_SECURITY_INFORMATION,
            new,
        ))
    }
}

/// Whether an entry of `acl` for `sid` allows reading and entering the folder.
///
/// # Safety
///
/// `acl` must point to a valid access control list.
unsafe fn allows(acl: *const ACL, sid: &[u8]) -> io::Result<bool> {
    let mut size = ACL_SIZE_INFORMATION::default();
    check(GetAclInformation(
        acl,
        (&raw mut size).cast(),
        size_of::<ACL_SIZE_INFORMATION>() as u32,
        AclSizeInformation,
    ))?;
    for index in 0..size.AceCount {
        let mut entry = std::ptr::null_mut();
        check(GetAce(acl, index, &mut entry))?;
        let entry = entry.cast::<ACCESS_ALLOWED_ACE>();
        if (*entry).Header.AceType == ALLOWED
            && u32::from((*entry).Header.AceFlags) & INHERIT_ONLY_ACE == 0
            && (*entry).Mask & LOOK == LOOK
            && EqualSid(
                (&raw const (*entry).SidStart).cast_mut().cast(),
                sid.as_ptr().cast_mut().cast(),
            ) != 0
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn well_known(kind: WELL_KNOWN_SID_TYPE) -> io::Result<Vec<u8>> {
    // The largest that a SID can be.
    let mut sid = vec![0u8; 68];
    let mut size = sid.len() as u32;
    // SAFETY: `sid` is writable for `size` bytes.
    check(unsafe {
        CreateWellKnownSid(
            kind,
            std::ptr::null_mut(),
            sid.as_mut_ptr() as PSID,
            &mut size,
        )
    })?;
    Ok(sid)
}

fn check(result: i32) -> io::Result<()> {
    if result == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Memory that Windows allocated for its caller.
struct Owned(*mut core::ffi::c_void);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: only results that Windows documents for LocalFree get here.
        unsafe { LocalFree(self.0) };
    }
}

#[cfg(test)]
mod tests {
    use std::process::Command;

    fn icacls(folder: &std::path::Path, args: &[&str]) -> String {
        let output = Command::new("icacls.exe")
            .arg(folder)
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[test]
    fn only_a_folder_without_the_entry_gets_one_and_nothing_below_it_changes() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("private");
        let below = folder.join("below");
        std::fs::create_dir_all(&below).unwrap();
        let user = std::env::var("USERNAME").unwrap();
        // Where the parent folder passes nothing on, Windows gives a new folder
        // entries of its own, which `/inheritance:r` would leave in place.
        icacls(&folder, &["/reset"]);
        icacls(
            &folder,
            &["/inheritance:r", "/grant:r", &format!("{user}:(OI)(CI)F")],
        );
        let untouched = icacls(&below, &[]);

        super::ensure(&folder).unwrap();
        let first = icacls(&folder, &[]);
        assert!(first.contains("SYSTEM:(RX)"), "{first}");
        assert!(first.contains(&format!("{user}:(OI)(CI)(F)")), "{first}");
        assert!(!first.contains("(I)"), "stays cut off from above: {first}");
        assert_eq!(icacls(&below, &[]), untouched);

        super::ensure(&folder).unwrap();
        assert_eq!(icacls(&folder, &[]), first, "a second call changes nothing");
        std::fs::write(folder.join("still-writable"), "").unwrap();
    }
}
