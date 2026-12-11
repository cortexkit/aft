use std::ffi::OsStr;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use super::{existing_dir, WriteBounds};

/// Read Git's registration files without running Git or importing its config.
/// Stale registrations are fine for a write bound: include the recorded root,
/// even if it is missing. This roster is not an authority to offer worktrees.
pub(super) fn checkout_roots(root: &Path, bounds: &mut WriteBounds) -> io::Result<Vec<PathBuf>> {
    let mut roots = vec![root.to_path_buf()];
    let Some((checkout, git_dir)) = find_checkout(root)? else {
        return Ok(roots);
    };
    roots.push(checkout);
    let common = match metadata_if_present(&git_dir.join("commondir"))? {
        Some(_) => existing_dir(&git_dir.join(pointer(&git_dir.join("commondir"), b"")?))?,
        None => git_dir.clone(),
    };
    if common != git_dir {
        if common.file_name() != Some(OsStr::new(".git")) {
            return Err(io::Error::other("cannot identify the Git main checkout"));
        }
        roots.push(
            common
                .parent()
                .ok_or_else(|| io::Error::other("Git directory has no parent"))?
                .to_path_buf(),
        );
        bounds.trees.push(git_dir);
    }
    let registry = common.join("worktrees");
    if metadata_if_present(&registry)?.is_some() {
        for entry in fs::read_dir(registry)? {
            let entry = entry?.path();
            if !entry.symlink_metadata()?.is_dir() {
                return Err(io::Error::other("unreadable Git worktree registration"));
            }
            let dot_git = entry.join(pointer(&entry.join("gitdir"), b"")?);
            if dot_git.file_name() != Some(OsStr::new(".git")) {
                return Err(io::Error::other("unrecognized Git worktree pointer"));
            }
            let folder = dot_git
                .parent()
                .ok_or_else(|| io::Error::other("worktree pointer has no parent"))?;
            roots.push(
                aft_base::policy_path::canonicalize_lenient(folder)
                    .ok_or_else(|| io::Error::other("unreadable worktree root"))?,
            );
            bounds.trees.push(entry);
        }
        // Jailed linked-worktree sessions write their own registration plus
        // the shared Git object/ref/log stores and packed-ref lock files.
        bounds
            .trees
            .extend(["objects", "refs", "logs"].map(|name| common.join(name)));
        bounds.files.extend(
            ["packed-refs", "packed-refs.lock", "packed-refs.new"].map(|name| common.join(name)),
        );
    }
    roots.sort_unstable();
    roots.dedup();
    Ok(roots)
}

fn find_checkout(root: &Path) -> io::Result<Option<(PathBuf, PathBuf)>> {
    for folder in root.ancestors() {
        let dot_git = folder.join(".git");
        if let Some(metadata) = metadata_if_present(&dot_git)? {
            let directory = if metadata.is_dir() {
                dot_git
            } else if metadata.is_file() {
                folder.join(pointer(&dot_git, b"gitdir: ")?)
            } else {
                return Err(io::Error::other("unreadable .git entry"));
            };
            return Ok(Some((folder.to_path_buf(), existing_dir(&directory)?)));
        }
    }
    Ok(None)
}

fn metadata_if_present(path: &Path) -> io::Result<Option<Metadata>> {
    match path.symlink_metadata() {
        Ok(metadata) => Ok(Some(metadata)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

fn pointer(path: &Path, prefix: &[u8]) -> io::Result<PathBuf> {
    const POINTER_BYTES: u64 = 64 * 1024;
    let read = || -> io::Result<File> {
        let file = OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.len() >= POINTER_BYTES {
            return Err(io::Error::other("invalid Git pointer file"));
        }
        Ok(file)
    };
    let mut bytes = vec![0; POINTER_BYTES as usize];
    let mut file = read()?;
    let mut used = 0;
    loop {
        let count = file.read(&mut bytes[used..])?;
        if count == 0 {
            break;
        }
        used += count;
        if used == bytes.len() {
            return Err(io::Error::other("Git pointer file grew while reading"));
        }
    }
    let value = &bytes[..used];
    let value = value.strip_suffix(b"\n").unwrap_or(value);
    let value = value.strip_suffix(b"\r").unwrap_or(value);
    let value = value
        .strip_prefix(prefix)
        .filter(|path| !path.is_empty() && !path.contains(&0))
        .ok_or_else(|| io::Error::other("malformed Git pointer"))?;
    Ok(PathBuf::from(OsStr::from_bytes(value)))
}
