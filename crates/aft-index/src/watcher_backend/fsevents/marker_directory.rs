use std::ffi::OsStr;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use aft_base::pinned_dir::{os_cstring, random_temp_name, PinnedDir};

pub(super) struct MarkerDirectory {
    parent: PinnedDir,
    dir: PinnedDir,
}

impl MarkerDirectory {
    pub(super) fn create(root: &Path) -> Option<Self> {
        Self::create_in(root, &darwin_user_temp()?)
    }

    fn create_in(root: &Path, temp: &Path) -> Option<Self> {
        // Resolve macOS's system aliases (such as /var) before comparing paths.
        let parent_path = temp.canonicalize().ok()?;
        if parent_path.starts_with(root) {
            return None;
        }
        let parent = PinnedDir::open(&parent_path).ok()?;
        let metadata = fs::symlink_metadata(&parent_path).ok()?;
        let project = fs::symlink_metadata(root).ok()?;
        if !owner_private(&metadata)
            || metadata.dev() != project.dev()
            || parent.directory_identity().ok()? != (metadata.dev(), metadata.ino())
            || parent_path.ancestors().any(|path| {
                fs::symlink_metadata(path).is_ok_and(|ancestor| {
                    (ancestor.dev(), ancestor.ino()) == (project.dev(), project.ino())
                })
            })
        {
            return None;
        }
        let name = random_temp_name().ok()?;
        let name_c = os_cstring(&name).ok()?;
        if unsafe { libc::mkdirat(parent.as_raw_fd(), name_c.as_ptr(), 0o700) } != 0 {
            return None;
        }
        let Ok(dir) = parent.open_dir_at(&name) else {
            let _ = remove_empty_at(&parent, &name);
            return None;
        };
        let directory = Self { parent, dir };
        let metadata = fs::symlink_metadata(directory.path()).ok()?;
        (owner_private(&metadata)
            && directory.dir.directory_identity().ok()? == (metadata.dev(), metadata.ino()))
            .then_some(directory)
    }

    pub(super) fn path(&self) -> &Path {
        self.dir.path()
    }
}

fn owner_private(metadata: &fs::Metadata) -> bool {
    metadata.is_dir()
        && metadata.uid() == unsafe { libc::geteuid() }
        && metadata.mode() & 0o777 == 0o700
}

fn darwin_user_temp() -> Option<PathBuf> {
    // macOS supplies a per-user temp directory independently of inherited TMPDIR.
    let key = libc::_CS_DARWIN_USER_TEMP_DIR;
    let size = unsafe { libc::confstr(key, std::ptr::null_mut(), 0) };
    if size < 2 {
        return None;
    }
    let mut buffer = vec![0u8; size];
    let written = unsafe { libc::confstr(key, buffer.as_mut_ptr().cast(), size) };
    if !(2..=size).contains(&written) {
        return None;
    }
    let path = PathBuf::from(OsStr::from_bytes(&buffer[..written - 1]));
    path.is_absolute().then_some(path)
}

fn remove_empty_at(parent: &PinnedDir, name: &OsStr) -> io::Result<()> {
    let name = os_cstring(name)?;
    if unsafe { libc::unlinkat(parent.as_raw_fd(), name.as_ptr(), libc::AT_REMOVEDIR) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

impl Drop for MarkerDirectory {
    fn drop(&mut self) {
        let Some(name) = self.path().file_name() else {
            return;
        };
        // Do not remove a replacement by name, or follow links while cleaning up.
        let current = self.parent.open_dir_at(name);
        if !current.is_ok_and(|dir| dir.same_identity(&self.dir).unwrap_or(false)) {
            return;
        }
        if remove_empty_at(&self.parent, name).is_ok() {
            return;
        }
        // A stopped stream can leave an outstanding marker. Retire only empty
        // marker folders, never files, symlinks, or the contents of a directory.
        if let Ok(entries) = self.dir.unix_entries() {
            // Bound shutdown even if another program keeps adding files here.
            for (entry, _) in entries.take(1024).map_while(Result::ok) {
                if crate::watcher_markers::is_marker_path(Path::new(&entry)) {
                    let _ = remove_empty_at(&self.dir, &entry);
                }
            }
        }
        let _ = remove_empty_at(&self.parent, name);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{symlink, PermissionsExt};

    #[test]
    fn marker_folder_refuses_in_checkout_or_nonprivate_temp() {
        let fixture = tempfile::tempdir().unwrap();
        let project = fixture.path().canonicalize().unwrap();
        let inside = project.join("scratch");
        fs::create_dir(&inside).unwrap();
        fs::set_permissions(&inside, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(MarkerDirectory::create_in(&project, &inside).is_none());

        let shared = tempfile::tempdir().unwrap();
        fs::set_permissions(shared.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(MarkerDirectory::create_in(&project, shared.path()).is_none());
    }

    #[test]
    fn marker_folder_cleanup_preserves_unknown_contents_and_symlinks() {
        let fixture = tempfile::tempdir().unwrap();
        let parent = fixture.path().canonicalize().unwrap();
        fs::set_permissions(&parent, fs::Permissions::from_mode(0o700)).unwrap();
        let project = parent.join("project");
        fs::create_dir(&project).unwrap();
        let directory = MarkerDirectory::create_in(&project, &parent).unwrap();
        let path = directory.path().to_path_buf();
        fs::create_dir(path.join(".aft-flush-123-45")).unwrap();
        fs::create_dir(path.join(".aft-cookie-123-nonempty")).unwrap();
        fs::write(path.join(".aft-cookie-123-nonempty/unknown"), "keep").unwrap();
        symlink(&project, path.join(".aft-cookie-123-link")).unwrap();
        fs::write(path.join("unknown"), "keep").unwrap();
        drop(directory);
        assert!(!path.join(".aft-flush-123-45").exists());
        assert_eq!(
            fs::read_to_string(path.join(".aft-cookie-123-nonempty/unknown")).unwrap(),
            "keep"
        );
        assert_eq!(
            fs::read_link(path.join(".aft-cookie-123-link")).unwrap(),
            project
        );
        assert_eq!(fs::read_to_string(path.join("unknown")).unwrap(), "keep");
    }
}
