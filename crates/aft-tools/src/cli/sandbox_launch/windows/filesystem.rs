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
    close_absent_names(filesystem)
}

/// Windows creates no sandbox at all when a denied path doesn't exist and its
/// own services can't look into its folder. A sandboxed command reaches no file
/// outside its grants, neither to read nor to write, so a path out there
/// needs no rule. For one inside a grant, let Windows look.
fn close_absent_names(filesystem: &mut Value) -> io::Result<()> {
    let list = |field: &str| -> io::Result<Vec<PathBuf>> {
        serde_json::from_value(filesystem[field].clone()).map_err(io::Error::other)
    };
    // Denied paths are resolved already. A grant can still be spelled with a
    // short name or lead through a link, and would then seem to lie elsewhere.
    let mut grants = Vec::new();
    for grant in list("readwritePaths")?
        .into_iter()
        .chain(list("readonlyPaths")?)
    {
        match grant.canonicalize() {
            Ok(grant) => grants.push(grant),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    let mut kept = Vec::new();
    for path in list("deniedPaths")? {
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                let Some(folder) = path.parent() else {
                    continue;
                };
                if !grants
                    .iter()
                    .any(|grant| aft_base::policy_path::contains_resolved(folder, grant))
                {
                    continue;
                }
                super::system_access::ensure(folder)?;
            }
            // Its own rule decides, also when it can't be looked at.
            _ => {}
        }
        kept.push(path);
    }
    filesystem["deniedPaths"] = serde_json::to_value(kept)?;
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
    fn an_absent_name_is_closed_only_inside_a_grant() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let (project, private) = (root.join("project"), root.join("private"));
        std::fs::create_dir(&project).unwrap();
        std::fs::create_dir(&private).unwrap();
        std::fs::write(private.join("here"), b"x").unwrap();
        let mut filesystem = serde_json::json!({
            "readwritePaths": [project],
            "readonlyPaths": [],
            "deniedPaths": [project.join(".git"), private.join("here"), private.join("absent")],
        });
        super::prepare(&mut filesystem).unwrap();
        let spelled =
            |path: std::path::PathBuf| aft_base::windows_path::normalize_windows_path(&path);
        assert_eq!(
            filesystem["deniedPaths"],
            serde_json::json!([spelled(private.join("here")), spelled(project.join(".git"))])
        );
    }

    #[test]
    fn a_grant_that_leads_through_a_link_still_closes_an_absent_name() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        let (project, link) = (root.join("project"), root.join("link"));
        std::fs::create_dir(&project).unwrap();
        // A junction needs no rights that a test may lack.
        let made = std::process::Command::new("cmd.exe")
            .args(["/d", "/c", "mklink", "/J"])
            .args(
                [&link, &project].map(|path| aft_base::windows_path::normalize_windows_path(path)),
            )
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        let mut filesystem = serde_json::json!({
            "readwritePaths": [link],
            "readonlyPaths": [],
            "deniedPaths": [project.join(".git")],
        });
        super::prepare(&mut filesystem).unwrap();
        assert_eq!(filesystem["deniedPaths"].as_array().unwrap().len(), 1);
    }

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
