//! Access metadata that a moved file keeps.
//!
//! A move that also changes content writes a new file at the destination and
//! then deletes the source, so nothing of the source survives unless it is
//! copied: a script would stop being executable, and a private file would
//! become readable by other users.

use std::fs::File;
use std::io;

#[cfg(unix)]
use aft_base::held_entry::EntryKind;
use aft_base::held_entry::HeldEntry;

/// Open the file that a move takes its content from. A move can name a link and
/// then takes the content of the link's target, which is judged like a read.
#[cfg(unix)]
pub(super) fn open(source: &HeldEntry) -> io::Result<File> {
    if source.kind()? == Some(EntryKind::Link) {
        return aft_base::call_places::open(source.shown());
    }
    source.open(true, false)
}

/// The permission bits of `source` that a moved copy gets. Set-user-ID and
/// set-group-ID are left off, because the content may have changed and the
/// new file may belong to another user or group.
#[cfg(unix)]
pub(super) fn mode(source: &File) -> io::Result<u32> {
    use std::os::unix::fs::PermissionsExt;
    Ok(source.metadata()?.permissions().mode() & 0o777)
}

/// Give `file`, the still empty temporary for `destination`, the group,
/// extended attributes and access control list (ACL) of `source`. Returns the
/// mode it must end with.
///
/// What cannot be copied does not stop the move; a warning names it instead.
#[cfg(unix)]
pub(super) fn copy(
    source: &HeldEntry,
    destination: &HeldEntry,
    _temporary: &HeldEntry,
    file: &File,
    warnings: &mut Vec<String>,
) -> io::Result<Option<u32>> {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    let source_file = open(source)?;
    let gid = source_file.metadata()?.gid();
    let wanted = mode(&source_file)?;
    let same_group =
        file.metadata()?.gid() == gid || std::os::unix::fs::fchown(file, None, Some(gid)).is_ok();
    // Attributes can only be written while the owner may write the file.
    file.set_permissions(std::fs::Permissions::from_mode(wanted | 0o200))?;
    let attributes_copied = copy_attributes(&source_file, file).is_ok();
    let mode = kept_mode(wanted, same_group, attributes_copied);
    if !attributes_copied || mode != wanted {
        warnings.push(format!(
            "access_not_kept: {} could not get the group, extended attributes or ACL of {}; its mode is {mode:o}",
            destination.shown().display(),
            source.shown().display()
        ));
    }
    Ok(Some(mode))
}

/// The mode a moved file ends with, given the source's mode and what could be
/// copied.
///
/// Without the source's group, its group bits would admit other people.
/// Without its ACL they may be the ACL's upper limit rather than what the group
/// itself was given. In both cases the group gets no more than everyone else.
#[cfg(unix)]
fn kept_mode(wanted: u32, same_group: bool, attributes_copied: bool) -> u32 {
    if same_group && attributes_copied {
        wanted
    } else {
        wanted & (0o707 | (wanted & 0o007) << 3)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn copy_attributes(source: &File, file: &File) -> io::Result<()> {
    super::source_replacement::xattrs::copy_to_moved(source, file)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn copy_attributes(_source: &File, _file: &File) -> io::Result<()> {
    Ok(())
}

/// Windows keeps no mode; the file's discretionary access control list (DACL)
/// decides who may use it.
#[cfg(windows)]
pub(super) fn copy(
    source: &HeldEntry,
    destination: &HeldEntry,
    temporary: &HeldEntry,
    _file: &File,
    warnings: &mut Vec<String>,
) -> io::Result<Option<u32>> {
    if let Err(error) =
        super::windows_dacl::copy_protected(&source.location(), &temporary.location())
    {
        warnings.push(format!(
            "access_not_kept: {} could not get the access list of {}: {error}",
            destination.shown().display(),
            source.shown().display()
        ));
    }
    Ok(None)
}

#[cfg(not(any(unix, windows)))]
pub(super) fn copy(
    _source: &HeldEntry,
    _destination: &HeldEntry,
    _temporary: &HeldEntry,
    _file: &File,
    _warnings: &mut Vec<String>,
) -> io::Result<Option<u32>> {
    Ok(None)
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
mod tests {
    use std::ffi::CString;
    use std::fs::{self, File, Permissions};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    use super::super::atomic_create_source;
    use super::super::source_replacement::xattrs;
    use super::kept_mode;

    fn mode_of(path: &Path) -> u32 {
        fs::metadata(path).unwrap().permissions().mode() & 0o7777
    }

    fn set_attribute(path: &Path, name: &str, value: &[u8]) {
        let path = CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
        let name = CString::new(name).unwrap();
        // SAFETY: valid NUL-terminated strings and a live byte slice.
        let set = unsafe {
            libc::setxattr(
                path.as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                #[cfg(target_os = "macos")]
                0,
                0,
            )
        };
        assert_eq!(
            set,
            0,
            "the test file system must support this attribute: {}",
            std::io::Error::last_os_error()
        );
    }

    fn attribute(path: &Path, name: &str) -> Option<Vec<u8>> {
        xattrs::snapshot(&File::open(path).unwrap())
            .unwrap()
            .get(CString::new(name).unwrap().as_c_str())
            .cloned()
    }

    #[test]
    fn moved_file_keeps_mode_and_attributes_but_not_set_id_bits() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source");
        for (before, after) in [
            (0o755, 0o755),
            (0o600, 0o600),
            (0o400, 0o400),
            (0o6755, 0o755),
        ] {
            fs::write(&source, "old").unwrap();
            set_attribute(&source, "user.note", b"kept");
            fs::set_permissions(&source, Permissions::from_mode(before)).unwrap();
            let moved = dir.path().join(format!("moved-{before:o}"));
            let outcome = atomic_create_source(&moved, b"new", &source).unwrap();
            assert_eq!(outcome.warnings, Vec::<String>::new());
            assert_eq!(fs::read(&moved).unwrap(), b"new");
            assert_eq!(mode_of(&moved), after, "from {before:o}");
            assert_eq!(attribute(&moved, "user.note").unwrap(), b"kept");
            fs::remove_file(&source).unwrap();
        }
    }

    #[test]
    fn group_gets_no_more_than_everyone_when_group_or_attributes_were_not_copied() {
        for (wanted, limited) in [
            (0o660, 0o600),
            (0o750, 0o700),
            (0o664, 0o644),
            (0o755, 0o755),
            (0o604, 0o604),
        ] {
            assert_eq!(kept_mode(wanted, true, true), wanted, "{wanted:o}");
            for (same_group, attributes_copied) in [(false, true), (true, false), (false, false)] {
                let kept = kept_mode(wanted, same_group, attributes_copied);
                assert_eq!(
                    kept, limited,
                    "{wanted:o} became {kept:o}; same group: {same_group}, attributes copied: {attributes_copied}"
                );
            }
        }
    }

    /// POSIX ACL blob with one named user, in the kernel's xattr format.
    #[cfg(target_os = "linux")]
    fn acl(entries: [(u16, u16, u32); 5]) -> Vec<u8> {
        let mut blob = 2u32.to_le_bytes().to_vec();
        for (tag, perm, id) in entries {
            blob.extend_from_slice(&tag.to_le_bytes());
            blob.extend_from_slice(&perm.to_le_bytes());
            blob.extend_from_slice(&id.to_le_bytes());
        }
        blob
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn moved_file_keeps_its_acl_and_does_not_take_the_folders_default_acl() {
        const NONE: u32 = u32::MAX;
        // SAFETY: geteuid has no preconditions.
        let other = unsafe { libc::geteuid() } + 1;
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("inheriting");
        fs::create_dir(&folder).unwrap();
        // user rwx, one other user read, group rwx, mask rwx, everyone read.
        set_attribute(
            &folder,
            "system.posix_acl_default",
            &acl([
                (0x01, 7, NONE),
                (0x02, 4, other),
                (0x04, 7, NONE),
                (0x10, 7, NONE),
                (0x20, 4, NONE),
            ]),
        );
        let source = dir.path().join("source");
        fs::write(&source, "old").unwrap();
        fs::set_permissions(&source, Permissions::from_mode(0o600)).unwrap();
        let plain = folder.join("plain");
        atomic_create_source(&plain, b"new", &source).unwrap();
        assert_eq!(attribute(&plain, "system.posix_acl_access"), None);
        assert_eq!(mode_of(&plain), 0o600);

        // user rw, one other user none, group read, mask read, everyone none.
        set_attribute(
            &source,
            "system.posix_acl_access",
            &acl([
                (0x01, 6, NONE),
                (0x02, 0, other),
                (0x04, 4, NONE),
                (0x10, 4, NONE),
                (0x20, 0, NONE),
            ]),
        );
        let listed = folder.join("listed");
        let outcome = atomic_create_source(&listed, b"new", &source).unwrap();
        assert_eq!(outcome.warnings, Vec::<String>::new());
        assert_eq!(
            attribute(&listed, "system.posix_acl_access"),
            attribute(&source, "system.posix_acl_access")
        );
        assert_eq!(mode_of(&listed), 0o640);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn moved_file_keeps_its_acl_and_does_not_take_the_folders_inherited_acl() {
        let acl_of = |path: &Path| xattrs::extended_acl_text(&File::open(path).unwrap()).unwrap();
        let chmod = |entry: &str, path: &Path| {
            let status = std::process::Command::new("/bin/chmod")
                .args(["+a", entry])
                .arg(path)
                .status()
                .unwrap();
            assert!(status.success());
        };
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("inheriting");
        fs::create_dir(&folder).unwrap();
        chmod("group:everyone allow read,file_inherit", &folder);
        let source = dir.path().join("source");
        fs::write(&source, "old").unwrap();
        fs::set_permissions(&source, Permissions::from_mode(0o600)).unwrap();
        let plain = folder.join("plain");
        let outcome = atomic_create_source(&plain, b"new", &source).unwrap();
        assert_eq!(outcome.warnings, Vec::<String>::new());
        assert_eq!(acl_of(&plain), None);
        assert_eq!(mode_of(&plain), 0o600);

        chmod("user:nobody deny read", &source);
        let listed = folder.join("listed");
        let outcome = atomic_create_source(&listed, b"new", &source).unwrap();
        assert_eq!(outcome.warnings, Vec::<String>::new());
        assert!(acl_of(&listed).is_some());
        assert_eq!(acl_of(&listed), acl_of(&source));
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::super::{atomic_create_source, windows_dacl};

    #[test]
    fn moved_file_keeps_the_sources_own_access_list() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.txt");
        std::fs::write(&source, "old").unwrap();
        let folder_default = dir.path().join("default.txt");
        std::fs::write(&folder_default, "").unwrap();
        // Anonymous logons may not write. No new file gets this entry by
        // default, so the two lists differ whatever the folder hands down.
        let status = std::process::Command::new("icacls")
            .arg(&source)
            .args(["/deny", "*S-1-5-7:(W)"])
            .status()
            .unwrap();
        assert!(status.success());
        let listing = |path: &std::path::Path| {
            let output = std::process::Command::new("icacls").arg(path).output();
            String::from_utf8_lossy(&output.unwrap().stdout).into_owned()
        };
        assert!(
            !windows_dacl::matches(&source, &folder_default).unwrap(),
            "{}{}",
            listing(&source),
            listing(&folder_default)
        );

        let moved = dir.path().join("moved.txt");
        let outcome = atomic_create_source(&moved, b"new", &source).unwrap();
        assert_eq!(outcome.warnings, Vec::<String>::new());
        assert_eq!(std::fs::read(&moved).unwrap(), b"new");
        assert!(windows_dacl::matches(&source, &moved).unwrap());
    }
}
