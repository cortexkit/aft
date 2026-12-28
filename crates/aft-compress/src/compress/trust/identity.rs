use std::collections::BTreeMap;

use aft_base::project_permission::{registered_id, ProjectLookup};

use super::*;

pub const PROJECT_IDS_FILE: &str = "trusted-filter-project-ids.json";

type ProjectIds = BTreeMap<String, String>;

fn bindings(storage: &Path) -> ProjectIds {
    fs::read(storage.join(PROJECT_IDS_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save_bindings(storage: &Path, ids: &ProjectIds) -> io::Result<()> {
    // Older versions drop unknown fields when they rewrite the trust list.
    durability::atomic_write(
        &storage.join(PROJECT_IDS_FILE),
        &serde_json::to_vec_pretty(ids)?,
        AtomicWriteDurability::FileAndDirectory,
    )
}

pub(super) fn save_binding(storage: &Path, path: &str, id: Option<&str>) -> io::Result<()> {
    let mut ids = bindings(storage);
    let changed = match registered_id(id) {
        Some(id) if ids.get(path).is_none_or(|old| old != id) => {
            ids.insert(path.into(), id.into());
            true
        }
        Some(_) => false,
        None => ids.remove(path).is_some(),
    };
    if changed {
        save_bindings(storage, &ids)?;
    }
    Ok(())
}

fn matches_path(project: &ProjectLookup, root: &Path, saved: &Path, id: Option<&str>) -> bool {
    project.permits(saved, id)
        && (saved == root || (project.worktree_of().is_none() && project.names_root(saved)))
}

pub fn is_project_trusted_for(
    storage: Option<&Path>,
    root: &Path,
    project: &ProjectLookup,
) -> bool {
    match project {
        ProjectLookup::Standalone => is_project_trusted(storage, root),
        _ => storage.is_some_and(|storage| check(storage, root, None, project, false)),
    }
}

pub fn is_project_env_trusted_for(
    storage: &Path,
    root: &Path,
    staged: Option<&Path>,
    project: &ProjectLookup,
) -> bool {
    match project {
        ProjectLookup::Standalone => is_project_env_trusted_with_staged(storage, root, staged),
        _ => check(storage, root, staged, project, true),
    }
}

fn check(
    storage: &Path,
    root: &Path,
    staged: Option<&Path>,
    project: &ProjectLookup,
    inherit: bool,
) -> bool {
    if matches!(project, ProjectLookup::Unavailable) {
        return false;
    }
    let Ok(canonical) = root.canonicalize() else {
        return false;
    };
    let main = inherit.then(|| main_checkout_of(root)).flatten();
    with_trust_lock(storage, || {
        let (state, replay) = load_for_decision(storage, staged)?;
        if replay.is_withdrawn(&canonical.to_string_lossy()) {
            return Ok(false);
        }
        let mut ids = bindings(storage);
        for saved in state.trusted_projects {
            if replay.is_withdrawn(&saved) {
                continue;
            }
            let path = Path::new(&saved);
            let id = ids.get(&saved).map(String::as_str);
            let inherited = main.as_ref().is_some_and(|main| {
                !replay.is_withdrawn(&main.to_string_lossy())
                    && if project.id().is_some() {
                        project.worktree_of() == Some(main)
                            && project.names_root(path)
                            && project.permits(path, id)
                    } else {
                        path == main && project.permits(path, id)
                    }
            });
            if matches_path(project, &canonical, path, id) || inherited {
                if let Some(id) = project.legacy_binding(path, id) {
                    ids.insert(saved, id.to_owned());
                    save_bindings(storage, &ids)?;
                }
                return Ok(true);
            }
        }
        Ok(false)
    })
    .unwrap_or(false)
}

pub fn trust_project_for(
    storage: &Path,
    root: &Path,
    project_id: Option<&str>,
) -> Result<(), String> {
    trust_path_with_id(storage, root, project_id)
}

pub fn untrust_project_for(
    storage: &Path,
    root: &Path,
    project: &ProjectLookup,
) -> Result<(), String> {
    let canonical = match root.canonicalize() {
        Ok(path) => path,
        // The saved folder can be gone after a relocation.
        Err(_) if root.is_absolute() => root.to_owned(),
        Err(error) => return Err(format!("canonicalize {}: {error}", root.display())),
    };
    let path = canonical.to_string_lossy();
    with_trust_lock(storage, || {
        let mut replay = Replay::read(storage)?;
        let mut state = load_raw(storage).unwrap_or_default();
        let ids = bindings(storage);
        let mut withdrawals = BTreeSet::from([path.into_owned()]);
        if project.id().is_some() {
            withdrawals.extend(
                state
                    .trusted_projects
                    .iter()
                    .filter(|saved| {
                        matches_path(
                            project,
                            &canonical,
                            Path::new(saved),
                            ids.get(*saved).map(String::as_str),
                        )
                    })
                    .cloned(),
            );
        }
        // Commit withdrawals before publishing the list, so a failed write or
        // an older copy of the list cannot bring back the grant.
        for path in withdrawals {
            replay.record(storage, &path, Decision::Untrust)?;
            state.trusted_projects.remove(&path);
        }
        save(storage, &state)
    })
    .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aft_base::project_permission::ProjectIndex;

    #[test]
    fn project_trust_follows_the_id_and_legacy_withdrawals_take_precedence() {
        let fixture = tempfile::tempdir().unwrap();
        let storage = fixture.path();
        let old = storage.join("old");
        let moved = storage.join("moved");
        fs::create_dir(&old).unwrap();
        fs::create_dir(&moved).unwrap();
        let old = old.canonicalize().unwrap();
        let moved = moved.canonicalize().unwrap();
        trust_project_for(storage, &old, Some("pj-first")).unwrap();
        let old_list = fs::read(trust_path(storage)).unwrap();
        let resolve = |id: &str| {
            let mut index = ProjectIndex::default();
            index.add_root("pj-first", moved.clone(), vec![old.clone()]);
            index.add_root("pj-later", old.clone(), vec![]);
            ProjectLookup::Resolved {
                id: Some(id.into()),
                worktree_of: None,
                index,
            }
        };
        let first = resolve("pj-first");
        let later = resolve("pj-later");
        let trusted = |root, project| is_project_trusted_for(Some(storage), root, project);
        assert!(trusted(&moved, &first));
        assert!(!trusted(&old, &later));
        assert!(!trusted(&moved, &ProjectLookup::Unavailable));
        untrust_project_for(storage, &old, &ProjectLookup::Standalone).unwrap();
        assert!(!trusted(&moved, &first));
        // An older writer can restore the path but cannot change its associated project id.
        with_trust_lock(storage, || {
            fs::write(trust_path(storage), old_list)?;
            Replay::read(storage)?.record(storage, &old.to_string_lossy(), Decision::Trust)
        })
        .unwrap();
        assert!(!trusted(&old, &later));
        assert!(trusted(&moved, &first));

        untrust_project_for(storage, &moved, &first).unwrap();
        assert!(!is_project_trusted(Some(storage), &old));
        assert!(!trusted(&moved, &first));
    }

    #[test]
    fn project_trust_binds_a_legacy_path_only_when_the_owner_is_unique() {
        let fixture = tempfile::tempdir().unwrap();
        let storage = fixture.path();
        let old = storage.join("old");
        let moved = storage.join("moved");
        fs::create_dir(&old).unwrap();
        fs::create_dir(&moved).unwrap();
        let old = old.canonicalize().unwrap();
        let moved = moved.canonicalize().unwrap();
        trust_project_for(storage, &old, Some("pj-implicit1-test")).unwrap();
        fs::write(storage.join(PROJECT_IDS_FILE), b"corrupt").unwrap();
        let project = |ambiguous| {
            let mut index = ProjectIndex::default();
            index.add_root("pj-first", moved.clone(), vec![old.clone()]);
            if ambiguous {
                index.add_root("pj-other", old.clone(), vec![]);
            }
            ProjectLookup::Resolved {
                id: Some("pj-first".into()),
                worktree_of: None,
                index,
            }
        };
        assert!(!is_project_trusted_for(
            Some(storage),
            &moved,
            &project(true)
        ));
        assert!(is_project_trusted_for(
            Some(storage),
            &moved,
            &project(false)
        ));
        let ids = bindings(storage);
        assert_eq!(
            ids.get(old.to_str().unwrap()).map(String::as_str),
            Some("pj-first")
        );
    }
}
