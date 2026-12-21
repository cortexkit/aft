use super::{string, Namespace};
use crate::backup::*;
use std::collections::{BTreeMap, BTreeSet};

pub(crate) fn store(root: &Path, ns: &Namespace) -> BackupStore {
    let mut store = BackupStore::new();
    store.follow_request_harness = false;
    store.set_storage_dir_inner(root.to_owned(), Some(ns.segment.clone()), 0);
    *store.db_harness.get_mut().expect("new backup store") = Some(ns.segment.clone());
    store
}

pub(super) fn scoped_dir(root: &Path, ns: &Namespace) -> PathBuf {
    root.join(&ns.segment)
        .join("backups")
        .join(hash_session(&ns.session))
}

pub(super) fn directory(root: &Path, ns: &Namespace) -> PathBuf {
    store(root, ns)
        .session_dir(&ns.session)
        .expect("storage configured")
}

pub(super) fn locked<T>(
    root: &Path,
    dirs: &[PathBuf],
    run: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let deadline = namespace_wait_deadline();
    let _admission = backup_namespace_gate(root, Some(deadline))
        .map_err(string)?
        .ok_or("backup namespace stayed busy")?;
    let mut held = Vec::new();
    for dir in dirs {
        create_private_durable_dir(dir.parent().expect("session directory parent"))
            .map_err(string)?;
        let gate = session_gc_gate_until(dir, deadline)
            .map_err(string)?
            .ok_or("backup session stayed busy")?;
        let stacks = acquire_inactive_session_leases(dir)
            .map_err(string)?
            .ok_or("backup stacks stayed busy")?;
        // Keep admissions closed with the namespace and session gates, but
        // close the files within the directory before moving it on Windows.
        drop(stacks);
        held.push(gate);
    }
    run()
}

pub(super) fn stage_dir(stage: &Path, target: &Namespace) -> PathBuf {
    stage.join("backups").join(hash_session(&target.session))
}

struct Saved {
    entry: BackupEntry,
    project: String,
}

type History = BTreeMap<PathBuf, Vec<Saved>>;

fn read_history(
    root: &Path,
    ns: &Namespace,
    rows: Vec<BackupRow>,
    fallback_project: &str,
) -> Result<History, String> {
    let store = store(root, ns);
    let disk = store.read_session_disk_index(&ns.session).map_err(string)?;
    let projects = rows
        .iter()
        .map(|row| {
            (
                (PathBuf::from(&row.file_path), row.order),
                row.project_key.as_str(),
            )
        })
        .collect::<BTreeMap<_, _>>();
    let mut history: History = BTreeMap::new();
    for path in disk.keys() {
        let entries = store
            .read_stack_from_disk_unlocked(&ns.session, path)?
            .ok_or("backup stack disappeared during migration")?;
        history.insert(
            path.clone(),
            entries
                .into_iter()
                .map(|entry| Saved {
                    project: projects
                        .get(&(path.clone(), entry.order))
                        .copied()
                        .unwrap_or(fallback_project)
                        .to_owned(),
                    entry,
                })
                .collect(),
        );
    }
    for row in rows {
        let path = PathBuf::from(&row.file_path);
        // A live disk stack is authoritative. A failed mirror update must not
        // bring back an already popped entry from SQLite.
        if !disk.contains_key(&path) {
            let project = row.project_key.clone();
            let entry = store.backup_entry_from_db_row(row).map_err(string)?;
            history
                .entry(path)
                .or_default()
                .push(Saved { entry, project });
        }
    }
    Ok(history)
}

pub(super) fn stage(
    root: &Path,
    namespaces: [&Namespace; 2],
    rows: [Vec<BackupRow>; 2],
    staged: &Path,
    renamed_checkpoints: &BTreeMap<String, String>,
    project_key: &str,
) -> Result<Option<Vec<BackupRow>>, String> {
    let [source, target] = namespaces;
    let [source_rows, target_rows] = rows;
    let incoming = read_history(root, source, source_rows, project_key)?;
    if incoming.is_empty() {
        return Ok(None);
    }
    let mut merged = read_history(root, target, target_rows, project_key)?;
    for (path, entries) in incoming {
        let held = merged.entry(path).or_default();
        for mut saved in entries {
            if let Some(name) = saved.entry.external_change_checkpoint.as_mut() {
                if let Some(new) = renamed_checkpoints.get(name) {
                    *name = new.clone();
                }
            }
            if let Some(position) = copied_entry(held, &saved.entry)? {
                if held[position].entry.imported_guard.is_some()
                    && saved.entry.imported_guard.is_none()
                {
                    held[position] = saved;
                }
                continue;
            }
            held.push(saved);
        }
    }
    let mut store = BackupStore::new();
    store.storage_dir = Some(staged.to_owned());
    store.follow_request_harness = false;
    // Migration preserves the whole merged stack. The usual depth policy
    // applies again only when a later edit appends a snapshot.
    store.policy.max_depth = usize::MAX;
    let mut rows = Vec::new();
    for (path, mut saved) in merged {
        saved.sort_by_key(|item| item.entry.order);
        make_stack_keys_unique(&mut saved)?;
        let (entries, projects): (Vec<_>, Vec<_>) = saved
            .into_iter()
            .map(|saved| (saved.entry, saved.project))
            .unzip();
        store
            .write_snapshot_to_disk_locked_with_db_plan(
                &target.session,
                &path,
                &entries,
                DbMirrorPlan::Full,
                PostStateDurability::Required,
            )
            .map_err(string)?;
        for (entry, project_key) in entries.iter().zip(&projects) {
            let context = DbMirrorContext {
                harness: &target.segment,
                session: &target.session,
                project_key,
                file_path: &path.to_string_lossy(),
                path_hash: &BackupStore::path_hash(&path),
            };
            rows.push(backup_row_for_db(entry, &context));
        }
    }
    Ok(Some(rows))
}

fn copied_entry(held: &[Saved], incoming: &BackupEntry) -> Result<Option<usize>, String> {
    for (position, saved) in held.iter().enumerate() {
        let entry = &saved.entry;
        if (entry.backup_id == incoming.backup_id
            || entry.backup_id == collision_id(&incoming.backup_id, entry.order)
            || incoming.backup_id == collision_id(&entry.backup_id, incoming.order))
            && entry.order == incoming.order
            && entry.kind == incoming.kind
            && (incoming.imported_guard.is_some() || entry.imported_guard.is_some())
            && blake3::hash(&content_bytes_for_disk(entry).map_err(string)?)
                == blake3::hash(&content_bytes_for_disk(incoming).map_err(string)?)
        {
            return Ok(Some(position));
        }
    }
    Ok(None)
}

fn collision_id(id: &str, order: u128) -> String {
    format!("merged-{}-{order}", hash_session(id))
}

fn make_stack_keys_unique(saved: &mut [Saved]) -> Result<(), String> {
    // Orders use nanoseconds followed by a counter. Distinct processes can
    // record in the same nanosecond; only disambiguate equal orders on a stack.
    let mut previous = None;
    let mut ids = BTreeSet::new();
    for item in saved {
        let mut order = item.entry.order;
        if let Some(previous) = previous {
            if order <= previous {
                order = previous.checked_add(1).ok_or("backup order exhausted")?;
            }
        }
        item.entry.order = order;
        // Two harness sessions can both have a backup-0. A stack records what
        // each edit left on disk by backup id; with duplicate ids, undo can
        // mistake an earlier edit's result for a change made outside AFT.
        while !ids.insert(item.entry.backup_id.clone()) {
            item.entry.backup_id = collision_id(&item.entry.backup_id, order);
        }
        previous = Some(order);
    }
    Ok(())
}
