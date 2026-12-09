use serde_json::Value;
use std::collections::BTreeSet;
use std::io;
use std::path::{Path, PathBuf};

pub(super) fn prepare(filesystem: &mut Value) -> io::Result<()> {
    move_absent_readonly_to_denied(filesystem)?;
    for (field, restrictive) in [
        ("readwritePaths", false),
        ("readonlyPaths", true),
        ("deniedPaths", true),
    ] {
        let paths = filesystem[field]
            .as_array()
            .ok_or_else(|| io::Error::other("invalid MXC filesystem policy"))?;
        let mut prepared = BTreeSet::new();
        for path in paths {
            let path = Path::new(
                path.as_str()
                    .ok_or_else(|| io::Error::other("invalid MXC path"))?,
            );
            let path = if restrictive {
                first_missing_component(path)?
            } else {
                path.to_path_buf()
            };
            let path = if field == "deniedPaths" {
                resolved_deny_spelling(&path)?
            } else {
                path
            };
            prepared.insert(aft_base::windows_path::normalize_windows_path(&path));
        }
        filesystem[field] = serde_json::to_value(prepared)?;
    }
    Ok(())
}

/// ProcessContainer ignores a read-only rule for a path that doesn't exist, so
/// the guest could create it. An absent path in the read-only list is there to
/// stop its creation (an absent control file such as `.envrc`); ordinary read
/// grants for absent paths are dropped earlier, when the profile is
/// canonicalized. Deny the absent name instead, which also stops its creation.
fn move_absent_readonly_to_denied(filesystem: &mut Value) -> io::Result<()> {
    let readonly = filesystem["readonlyPaths"]
        .as_array_mut()
        .ok_or_else(|| io::Error::other("invalid MXC filesystem policy"))?;
    let mut absent = Vec::new();
    let mut kept = Vec::new();
    for entry in readonly.drain(..) {
        let path = entry
            .as_str()
            .ok_or_else(|| io::Error::other("invalid MXC path"))?;
        match std::fs::symlink_metadata(path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => absent.push(entry),
            Err(error) => return Err(error),
            Ok(_) => kept.push(entry),
        }
    }
    *readonly = kept;
    filesystem["deniedPaths"]
        .as_array_mut()
        .ok_or_else(|| io::Error::other("invalid MXC filesystem policy"))?
        .extend(absent);
    Ok(())
}

/// Spell each deny by its resolved path. Policy comparisons match spellings, not
/// 8.3 aliases, so a deny spelled through a short name (`C:\Users\RUNNER~1\...`)
/// would not be recognized as the parent of a long-spelled grant beneath it, and
/// `mxc_policy::open_denied_cwd_ancestors` would leave the working directory's
/// ancestor denied. Both spellings name the same object, which ProcessContainer
/// denies either way. A symbolic link or junction keeps its own spelling: it is a
/// separate object, and its deny stops a worker from replacing it.
fn resolved_deny_spelling(path: &Path) -> io::Result<PathBuf> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_symlink() => Ok(path.to_path_buf()),
        Ok(_) => std::fs::canonicalize(path),
        // `first_missing_component` leaves a missing name whose parent exists.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            match (path.parent(), path.file_name()) {
                (Some(parent), Some(name)) => Ok(std::fs::canonicalize(parent)?.join(name)),
                _ => Ok(path.to_path_buf()),
            }
        }
        Err(error) => Err(error),
    }
}

fn first_missing_component(path: &Path) -> io::Result<PathBuf> {
    let mut entry = path;
    // Keep the protected name's parent resolvable for ProcessContainer. A rule on
    // the first missing component keeps the entire absent subtree protected
    // without replacing the rule with a denial of its existing parent.
    while let Some(parent) = entry.parent() {
        match std::fs::symlink_metadata(parent) {
            Ok(_) => return Ok(entry.to_path_buf()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => entry = parent,
            Err(error) => return Err(error),
        }
    }
    Err(io::Error::other("MXC policy path has no existing parent"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn mxc_filesystem_denies_absent_readonly_names_and_keeps_existing_ones() {
        let root = tempfile::tempdir().unwrap();
        let existing = root.path().join(".mcp.json");
        std::fs::write(&existing, b"{}").unwrap();
        let absent = root.path().join(".envrc");
        let mut filesystem = serde_json::json!({
            "readwritePaths": [root.path()],
            "readonlyPaths": [existing, absent],
            "deniedPaths": [],
        });
        super::prepare(&mut filesystem).unwrap();
        let spelled = |path: &std::path::Path| {
            serde_json::json!([aft_base::windows_path::normalize_windows_path(
                &std::fs::canonicalize(path.parent().unwrap())
                    .unwrap()
                    .join(path.file_name().unwrap())
            )])
        };
        assert_eq!(filesystem["deniedPaths"], spelled(&absent));
        assert_eq!(
            filesystem["readonlyPaths"],
            serde_json::json!([aft_base::windows_path::normalize_windows_path(&existing)])
        );
    }

    #[test]
    fn mxc_filesystem_restriction_keeps_first_missing_name_without_denying_its_parent() {
        let root = tempfile::tempdir().unwrap();
        let existing = root.path().join("existing");
        std::fs::create_dir(&existing).unwrap();
        let missing = existing.join("missing");
        assert_eq!(
            super::first_missing_component(&missing.join("nested/file")).unwrap(),
            missing
        );
        let existing_file = existing.join("credentials");
        std::fs::write(&existing_file, b"fixture").unwrap();
        assert_eq!(
            super::first_missing_component(&existing_file).unwrap(),
            existing_file
        );
    }
}
