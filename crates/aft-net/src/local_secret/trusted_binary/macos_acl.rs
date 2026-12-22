//! POSIX modes do not describe all mutation authority in Darwin extended ACLs.

use std::ffi::{c_char, c_int, c_void, CString};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const ALLOW: c_int = 1;
const DENY: c_int = 2;
// Darwin Libc include/sys/acl.h:33-53 (write, delete, append, delete-child,
// write-attributes, write-extended-attributes, write-security, change-owner).
const MUTATION: [u32; 8] = [
    1 << 2,
    1 << 4,
    1 << 5,
    1 << 6,
    1 << 8,
    1 << 10,
    1 << 12,
    1 << 13,
];

unsafe extern "C" {
    fn acl_get_file(path: *const c_char, kind: c_int) -> *mut c_void;
    fn acl_free(pointer: *mut c_void) -> c_int;
    fn acl_get_entry(acl: *mut c_void, id: c_int, entry: *mut *mut c_void) -> c_int;
    fn acl_get_tag_type(entry: *mut c_void, tag: *mut c_int) -> c_int;
    fn acl_get_permset(entry: *mut c_void, permissions: *mut *mut c_void) -> c_int;
    fn acl_get_perm_np(permissions: *mut c_void, permission: u32) -> c_int;
    fn acl_get_qualifier(entry: *mut c_void) -> *mut c_void;
    fn mbr_uuid_to_id(uuid: *const u8, id: *mut u32, kind: *mut c_int) -> c_int;
}

struct Allocation(*mut c_void);
impl Drop for Allocation {
    fn drop(&mut self) {
        unsafe {
            acl_free(self.0);
        }
    }
}

fn ace_safe(tag: c_int, permissions: u32, root: bool) -> bool {
    tag == DENY
        || tag == ALLOW
            && (root
                || MUTATION
                    .iter()
                    .all(|permission| permissions & permission == 0))
}

pub(super) fn is_safe(path: &Path) -> bool {
    let Ok(name) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    unsafe {
        *libc::__error() = 0;
    }
    let acl = unsafe { acl_get_file(name.as_ptr(), 0x100) }; // ACL_TYPE_EXTENDED
    if acl.is_null() {
        // Darwin reports an absent extended ACL as NULL/ENOENT. Other failures
        // are not proof that an existing file has no mutating grants.
        return std::io::Error::last_os_error().raw_os_error() == Some(libc::ENOENT)
            && std::fs::symlink_metadata(path).is_ok();
    }
    let acl = Allocation(acl);
    let mut next = 0; // ACL_FIRST_ENTRY; ACL_NEXT_ENTRY is -1 on Darwin.
    loop {
        let mut entry = std::ptr::null_mut();
        if unsafe { acl_get_entry(acl.0, next, &mut entry) } != 0 {
            // Libc acl_entry.c:126-144 uses -1/EINVAL for end of enumeration.
            return std::io::Error::last_os_error().raw_os_error() == Some(libc::EINVAL);
        }
        next = -1;
        if entry.is_null() {
            return false;
        }
        let mut tag = 0;
        if unsafe { acl_get_tag_type(entry, &mut tag) } != 0 {
            return false;
        }
        if tag == DENY {
            continue;
        }
        if tag != ALLOW {
            return false;
        }
        let mut permissions = std::ptr::null_mut();
        if unsafe { acl_get_permset(entry, &mut permissions) } != 0 || permissions.is_null() {
            return false;
        }
        let mut mask = 0;
        for permission in MUTATION {
            match unsafe { acl_get_perm_np(permissions, permission) } {
                0 => {}
                1 => mask |= permission,
                _ => return false,
            }
        }
        if mask == 0 {
            continue;
        }
        let qualifier = unsafe { acl_get_qualifier(entry) };
        if qualifier.is_null() {
            return false;
        }
        let qualifier = Allocation(qualifier);
        let (mut id, mut kind) = (u32::MAX, -1);
        if unsafe { mbr_uuid_to_id(qualifier.0.cast(), &mut id, &mut kind) } != 0 {
            return false;
        }
        // ID_TYPE_UID is zero. A group, including group zero, is not proof
        // that every member is the platform's root account.
        if !ace_safe(tag, mask, kind == 0 && id == 0) {
            return false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn macos_extended_acl_mutation_masks_are_refused_except_root() {
        for permission in MUTATION {
            assert!(!ace_safe(ALLOW, permission, false), "{permission:#x}");
            assert!(
                ace_safe(ALLOW, permission, true),
                "root-only {permission:#x}"
            );
            assert!(ace_safe(DENY, permission, false), "deny {permission:#x}");
        }
        assert!(ace_safe(ALLOW, 1 << 1, false), "read-only allow");
        assert!(
            !ace_safe(ALLOW, (1 << 1) | (1 << 12), false),
            "read plus DACL control"
        );
    }

    #[test]
    fn macos_extended_acl_rejects_a_real_mutating_allow_without_posix_write_bits() {
        use std::os::unix::fs::PermissionsExt;
        let directory =
            tempfile::tempdir_in(std::env::current_exe().unwrap().parent().unwrap()).unwrap();
        let file = directory.path().join("acl-fixture");
        std::fs::write(&file, b"public fixture").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        let cleared = std::process::Command::new("/bin/chmod")
            .arg("-N")
            .arg(&file)
            .output()
            .unwrap();
        assert!(cleared.status.success(), "{cleared:?}");
        assert!(
            is_safe(&file),
            "new fixture must have no mutating extended grant"
        );
        let output = std::process::Command::new("/bin/chmod")
            .args([
                "+a",
                "everyone allow write,append,delete,writeattr,writeextattr,writesecurity,chown",
            ])
            .arg(&file)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(
            std::fs::metadata(&file).unwrap().permissions().mode() & 0o022,
            0
        );
        assert!(
            !is_safe(&file),
            "the extended allow was mistaken for POSIX-only read protection"
        );
    }
}
