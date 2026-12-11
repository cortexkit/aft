use std::ffi::{c_char, c_int, c_void, CStr};
use std::io;
use std::ptr::{self, NonNull};

// Darwin's sys/acl.h uses an extended ACL and a 64-bit permission mask.
const ACL_TYPE_EXTENDED: c_int = 0x100;
const ACL_FIRST_ENTRY: c_int = 0;
const ACL_NEXT_ENTRY: c_int = -1;
const ACL_EXTENDED_ALLOW: c_int = 1;
const ACL_EXTENDED_DENY: c_int = 2;
const READ_ONLY: u64 = (1 << 1) | (1 << 3) | (1 << 7) | (1 << 9) | (1 << 11);
const ID_TYPE_UID: c_int = 0;
const ID_TYPE_GID: c_int = 1;

extern "C" {
    fn acl_get_link_np(path: *const c_char, acl_type: c_int) -> *mut c_void;
    fn acl_free(object: *mut c_void) -> c_int;
    fn acl_get_entry(acl: *mut c_void, id: c_int, entry: *mut *mut c_void) -> c_int;
    fn acl_get_tag_type(entry: *mut c_void, tag: *mut c_int) -> c_int;
    fn acl_get_permset_mask_np(entry: *mut c_void, mask: *mut u64) -> c_int;
    fn acl_get_qualifier(entry: *mut c_void) -> *mut c_void;
    fn mbr_uid_to_uuid(uid: libc::uid_t, uuid: *mut u8) -> c_int;
    fn mbr_uuid_to_id(uuid: *const u8, id: *mut libc::uid_t, kind: *mut c_int) -> c_int;
    fn mbr_check_membership(user: *const u8, group: *const u8, is_member: *mut c_int) -> c_int;
}

struct AclAllocation(NonNull<c_void>);

impl Drop for AclAllocation {
    fn drop(&mut self) {
        // SAFETY: both ACLs and qualifiers obtained from an ACL are owned
        // allocations that Darwin releases with acl_free.
        unsafe { acl_free(self.0.as_ptr()) };
    }
}

pub(super) fn acl_may_change(path: &CStr, uid: libc::uid_t) -> io::Result<bool> {
    // SAFETY: path is a C string. Inspect the link itself if this is a link.
    let acl = unsafe { acl_get_link_np(path.as_ptr(), ACL_TYPE_EXTENDED) };
    let Some(acl) = NonNull::new(acl).map(AclAllocation) else {
        let error = io::Error::last_os_error();
        // Darwin's filesec_get_property reports ENOENT for an absent ACL.
        return if error.raw_os_error() == Some(libc::ENOENT) {
            Ok(false)
        } else {
            Err(error)
        };
    };
    let mut selector = ACL_FIRST_ENTRY;
    loop {
        let mut entry = ptr::null_mut();
        // SAFETY: the ACL is live, the selector is valid, and entry is an
        // out parameter. The resulting entry is borrowed from the ACL.
        if unsafe { acl_get_entry(acl.0.as_ptr(), selector, &mut entry) } != 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(libc::EINVAL) {
                // With a valid selector and ACL, EINVAL marks exhaustion.
                Ok(false)
            } else {
                Err(error)
            };
        }
        selector = ACL_NEXT_ENTRY;
        if entry.is_null() {
            return Err(io::Error::other("ACL entry is missing"));
        }
        let mut tag = 0;
        let mut permissions = 0;
        // SAFETY: entry is live and both out parameters have the Darwin types.
        if unsafe { acl_get_tag_type(entry, &mut tag) } != 0
            || unsafe { acl_get_permset_mask_np(entry, &mut permissions) } != 0
        {
            return Err(io::Error::last_os_error());
        }
        match tag {
            ACL_EXTENDED_ALLOW if permissions & !READ_ONLY != 0 => {
                // SAFETY: Darwin returns an owned 16-byte UUID on success.
                let qualifier = unsafe { acl_get_qualifier(entry) };
                let qualifier = NonNull::new(qualifier)
                    .map(AclAllocation)
                    .ok_or_else(io::Error::last_os_error)?;
                if applies_to_user(qualifier.0.cast(), uid)? {
                    return Ok(true);
                }
            }
            // Denies must not mask additional mutation rights in allow entries.
            ACL_EXTENDED_ALLOW | ACL_EXTENDED_DENY => {}
            _ => return Err(io::Error::other("unrecognized Darwin ACL entry type")),
        }
    }
}

fn applies_to_user(principal: NonNull<u8>, uid: libc::uid_t) -> io::Result<bool> {
    let mut id = 0;
    let mut kind = -1;
    // SAFETY: principal points to a live ACL UUID; the other arguments are
    // writable identifier and type out parameters.
    membership_result(unsafe { mbr_uuid_to_id(principal.as_ptr(), &mut id, &mut kind) })?;
    match kind {
        ID_TYPE_UID => Ok(id == uid),
        ID_TYPE_GID => {
            if has_process_group(id)? {
                return Ok(true);
            }
            let mut user = [0u8; 16];
            let mut member = 0;
            // SAFETY: the UUID buffers are both 16 bytes, and member is a
            // writable c_int. Directory Services handles nested groups.
            membership_result(unsafe { mbr_uid_to_uuid(uid, user.as_mut_ptr()) })?;
            membership_result(unsafe {
                mbr_check_membership(user.as_ptr(), principal.as_ptr(), &mut member)
            })?;
            Ok(member != 0)
        }
        _ => Err(io::Error::other("unrecognized Darwin ACL principal type")),
    }
}

fn has_process_group(group: libc::gid_t) -> io::Result<bool> {
    // Include explicit supplementary groups in the current credentials, even
    // when the directory service has a different group list for the account.
    if unsafe { libc::getgid() } == group {
        return Ok(true);
    }
    // SAFETY: count zero asks the kernel for the size, without an output buffer.
    let count = unsafe { libc::getgroups(0, ptr::null_mut()) };
    if count < 0 {
        return Err(io::Error::last_os_error());
    }
    if count == 0 {
        return Ok(false);
    }
    let mut groups = vec![0; count as usize];
    // SAFETY: groups can receive count elements of gid_t.
    let read = unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
    if read < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(groups[..read as usize].contains(&group))
}

fn membership_result(code: c_int) -> io::Result<()> {
    if code == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(code))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::process::Command;

    fn acl(path: &Path, entry: &str) {
        let output = Command::new("/bin/chmod")
            .args(["+a", entry])
            .arg(path)
            .output()
            .unwrap();
        assert!(output.status.success(), "{entry}: {output:?}");
    }

    fn id(arg: &str) -> String {
        let result = Command::new("/usr/bin/id").arg(arg).output().unwrap();
        assert!(result.status.success());
        String::from_utf8(result.stdout).unwrap().trim().to_owned()
    }

    #[test]
    fn acl_checks_delete_and_security_grants_without_content_write() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("acl-program");
        std::fs::write(&path, "data").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o555)).unwrap();
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        let uid = unsafe { libc::getuid() };
        let user = id("-un");
        let group = id("-gn");
        acl(&path, &format!("user:{user} deny write"));
        acl(&path, &format!("group:{group} allow read,execute,readattr"));
        assert_ne!(unsafe { libc::access(name.as_ptr(), libc::W_OK) }, 0);
        assert!(!acl_may_change(&name, uid).unwrap());
        acl(&path, &format!("group:{group} allow writesecurity"));
        assert_ne!(unsafe { libc::access(name.as_ptr(), libc::W_OK) }, 0);
        assert!(acl_may_change(&name, uid).unwrap());
        let other_path = temp.path().join("delete-grant");
        std::fs::write(&other_path, "data").unwrap();
        acl(&other_path, &format!("user:{user} deny write"));
        acl(&other_path, &format!("user:{user} allow delete"));
        let other_name = CString::new(other_path.as_os_str().as_bytes()).unwrap();
        assert_ne!(unsafe { libc::access(other_name.as_ptr(), libc::W_OK) }, 0);
        assert!(acl_may_change(&other_name, uid).unwrap());
    }
}
