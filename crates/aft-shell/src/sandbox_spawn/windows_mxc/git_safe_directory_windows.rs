use super::{
    append_setting, git_path, gitfile_target, nearest_marker, safe_directory, Membership, Owner,
    Owners,
};
use aft_base::pinned_dir::WindowsOwnerContext;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use windows_sys::Win32::Storage::FileSystem::{
    GetDriveTypeW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

pub(crate) fn add(environment: &mut BTreeMap<OsString, OsString>, project_root: &Path) {
    if let Some(worktree) = accepted_worktree(project_root) {
        append_setting(environment, &worktree);
    }
}

fn accepted_worktree(project_root: &Path) -> Option<String> {
    let context = WindowsOwnerContext::new().ok()?;
    let membership = context.administrator_membership().ok()?;
    if membership == Membership::Neither {
        return None;
    }
    let (worktree, marker_metadata) = nearest_marker(project_root, local_metadata)?;
    let worktree_owner = context.owner_of(worktree).ok()?;
    if worktree_owner != Owner::Administrators {
        return None;
    }
    let marker = worktree.join(".git");
    let (git_dir, git_file) = if marker_metadata.is_dir() {
        (context.owner_of(&marker).ok()?, None)
    } else if marker_metadata.is_file() {
        let file_owner = context.owner_of(&marker).ok()?;
        if file_owner == Owner::Other {
            return None;
        }
        let target = read_gitfile(&marker)?;
        let git_dir = worktree.join(gitfile_target(&target)?);
        if !local_metadata(&git_dir).ok()?.is_dir() {
            return None;
        }
        (context.owner_of(&git_dir).ok()?, Some(file_owner))
    } else {
        return None;
    };
    safe_directory(
        worktree,
        membership,
        Owners {
            worktree: worktree_owner,
            git_dir,
            git_file,
        },
    )
}

fn read_gitfile(path: &Path) -> Option<String> {
    // Git rejects a .git file larger than 1 MiB. Bound the read even if the
    // file grows after discovery.
    const MAX_GITFILE_BYTES: u64 = 1024 * 1024;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
        .ok()?;
    let mut contents = String::new();
    file.take(MAX_GITFILE_BYTES + 1)
        .read_to_string(&mut contents)
        .ok()?;
    (contents.len() as u64 <= MAX_GITFILE_BYTES).then_some(contents)
}

fn local_metadata(path: &Path) -> io::Result<Metadata> {
    let refused = || io::Error::new(io::ErrorKind::PermissionDenied, "expected a local Git path");
    let dos = git_path(path).ok_or_else(refused)?;
    let drive = [u16::from(dos.as_bytes()[0]), b':' as u16, b'\\' as u16, 0];
    // SAFETY: drive holds the NUL-terminated drive root, such as C:\.
    let drive_type = unsafe { GetDriveTypeW(drive.as_ptr()) };
    // Removable, fixed, optical, and RAM drives only. In particular a drive
    // letter can stand for a network share even without a UNC path.
    if !matches!(drive_type, 2 | 3 | 5 | 6) {
        return Err(refused());
    }
    // Don't follow reparse points: a repository-controlled .git path can
    // otherwise lead to a share even though its spelling names a local drive.
    let mut parents: Vec<_> = path.ancestors().skip(1).collect();
    while let Some(parent) = parents.pop() {
        if fs::symlink_metadata(parent)?.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return Err(refused());
        }
    }
    let metadata = fs::symlink_metadata(path)?;
    if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        return Err(refused());
    }
    Ok(metadata)
}
