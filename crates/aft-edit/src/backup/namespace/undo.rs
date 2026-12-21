use super::{migration::check_deadline, string, Namespace};
use crate::backup::*;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;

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

fn directory(root: &Path, ns: &Namespace) -> Result<PathBuf, String> {
    let scoped = scoped_dir(root, ns);
    if !scoped.try_exists().map_err(string)? && ns.segment != super::AGENT_SEGMENT {
        let legacy = root.join("backups").join(hash_session(&ns.session));
        if legacy.try_exists().map_err(string)? {
            return Ok(legacy);
        }
    }
    Ok(scoped)
}

pub(super) fn locked<T>(
    root: &Path,
    native: &Namespace,
    target: &Namespace,
    deadline: Instant,
    run: impl FnOnce(PathBuf) -> Result<T, String>,
) -> Result<T, String> {
    let admission = backup_namespace_gate(root, Some(deadline))
        .map_err(string)?
        .ok_or("backup namespace stayed busy")?;
    let source = directory(root, native)?;
    let dirs = BTreeSet::from([
        source.clone(),
        scoped_dir(root, native),
        scoped_dir(root, target),
    ]);
    let mut held = Vec::new();
    for dir in &dirs {
        create_private_durable_dir(dir.parent().expect("session directory parent"))
            .map_err(string)?;
        let gate = session_gc_gate(dir, false)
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
    drop(admission);
    run(source)
}

pub(super) fn publish_gate(root: &Path) -> Result<AdvisoryLockGuard, String> {
    // A caller can hold the shared namespace gate while waiting for one of
    // our session gates. Do not wait for that caller while holding its gate.
    backup_namespace_gate(root, None)
        .map_err(string)?
        .ok_or_else(|| "backup namespace stayed busy at publication".into())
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
    deadline: Instant,
) -> Result<History, String> {
    let store = store(root, ns);
    let budget = BackupIoBudget {
        deadline,
        ..BackupIoBudget::request()
    };
    let disk = store
        .read_session_disk_index_with_budget(&ns.session, budget)
        .map_err(string)?;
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
        check_deadline(deadline)?;
        let Some((meta, raw)) = store.read_disk_meta_value(&ns.session, path)? else {
            return Err("backup stack disappeared during migration".into());
        };
        let metadata = raw.get("entries").and_then(|value| value.as_array());
        let mut entries = Vec::new();
        for index in 0..meta.count {
            check_deadline(deadline)?;
            let record = metadata.and_then(|items| items.get(index));
            let kind = entry_kind_from_meta(record);
            if kind.has_content_file() {
                let file = if is_v2_meta(&raw) {
                    meta.dir.join(content_path_from_meta(
                        record.ok_or("missing backup entry metadata")?,
                    )?)
                } else {
                    meta.dir.join(format!("{index}.bak"))
                };
                match fs::symlink_metadata(&file) {
                    Ok(stat) if stat.is_file() => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        crate::slog_warn!("dropping expired undo content at {}", file.display());
                        continue;
                    }
                    Err(error) => return Err(string(error)),
                    Ok(_) => return Err("undo content is not a regular file".into()),
                }
            }
            let entry = if is_v2_meta(&raw) {
                store.entry_from_v2_meta(
                    &meta.dir,
                    record.ok_or("missing backup entry metadata")?,
                    index,
                )?
            } else {
                legacy_entry_from_meta(&meta.dir, record, index)
                    .ok_or("could not read legacy undo content")?
            };
            entries.push(entry);
        }
        if entries.is_empty() {
            continue;
        }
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
    // The mirror can lag behind both undo and disk GC. Rows with no live
    // stack are expired, including metadata-only entries that need no blob.
    Ok(history)
}

pub(super) fn stage(
    root: &Path,
    namespaces: [&Namespace; 2],
    rows: [Vec<BackupRow>; 2],
    staged: &Path,
    renamed_checkpoints: &BTreeMap<String, String>,
    project_key: &str,
    limits: (Instant, usize),
) -> Result<Option<Vec<BackupRow>>, String> {
    let [source, target] = namespaces;
    let [source_rows, target_rows] = rows;
    let (deadline, max_depth) = limits;
    let mut incoming = read_history(root, source, source_rows, project_key, deadline)?;
    incoming.retain(|_, stack| {
        stack.retain(|item| item.entry.copied_from_agent.as_deref() != Some(&target.session));
        !stack.is_empty()
    });
    if incoming.is_empty() {
        return Ok(None);
    }
    let mut merged = read_history(root, target, target_rows, project_key, deadline)?;
    let next_order = order_operations(&mut merged, 0)?;
    let known_ops: BTreeSet<_> = merged
        .values()
        .flatten()
        .filter_map(|item| item.entry.op_id.clone())
        .collect();
    for saved in incoming.values_mut().flatten() {
        if let Some(id) = saved
            .entry
            .op_id
            .as_mut()
            .filter(|id| known_ops.contains(*id))
        {
            *id = format!(
                "merged-op-{}",
                hash_session(&format!("{}:{}:{id}", source.segment, source.session))
            );
        }
    }
    order_operations(&mut incoming, next_order)?;
    for (path, entries) in incoming {
        let held = merged.entry(path).or_default();
        for mut saved in entries {
            if let Some(name) = saved.entry.external_change_checkpoint.as_mut() {
                if let Some(new) = renamed_checkpoints.get(name) {
                    *name = new.clone();
                }
            }
            held.push(saved);
        }
    }
    let mut store = BackupStore::new();
    store.storage_dir = Some(staged.to_owned());
    store.follow_request_harness = false;
    store.policy.max_depth = max_depth;
    create_private_durable_dir(&stage_dir(staged, target)).map_err(string)?;
    let mut rows = Vec::new();
    let mut dropped = 0;
    for (path, mut saved) in merged {
        check_deadline(deadline)?;
        let overflow = saved.len().saturating_sub(max_depth);
        dropped += overflow;
        saved.drain(..overflow);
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
    if dropped != 0 {
        crate::slog_info!(
            "dropped {dropped} expired undo steps at the configured depth during migration"
        );
    }
    Ok(Some(rows))
}

fn order_operations(history: &mut History, mut order: u128) -> Result<u128, String> {
    let mut ids = BTreeMap::new();
    let mut after = Vec::<BTreeSet<usize>>::new();
    let mut indegree = Vec::<usize>::new();
    let mut stacks = Vec::new();
    for stack in history.values() {
        let mut ops = Vec::<usize>::new();
        for item in stack {
            let mut add = || {
                let index = after.len();
                after.push(BTreeSet::new());
                indegree.push(0);
                index
            };
            let op = if let Some(id) = &item.entry.op_id {
                *ids.entry(id).or_insert_with(add)
            } else {
                add()
            };
            if let Some(previous) = ops.last().copied() {
                if previous != op && after[previous].insert(op) {
                    indegree[op] += 1;
                }
            }
            ops.push(op);
        }
        stacks.push(ops);
    }
    let mut ready: BTreeSet<_> = indegree
        .iter()
        .enumerate()
        .filter(|(_, n)| **n == 0)
        .map(|(i, _)| i)
        .collect();
    let mut orders = vec![None; after.len()];
    while let Some(op) = ready.pop_first() {
        order += 1;
        orders[op] = Some(order << 32);
        for &next in &after[op] {
            indegree[next] -= 1;
            if indegree[next] == 0 {
                ready.insert(next);
            }
        }
    }
    for (stack, ops) in history.values_mut().zip(stacks) {
        for (item, op) in stack.iter_mut().zip(ops) {
            item.entry.order =
                orders[op].ok_or("conflicting undo operation order across stacks")?;
        }
    }
    Ok(order)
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

#[cfg(test)]
#[test]
fn agent_history_staging_releases_global_gate_but_pins_legacy_layout() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let native = Namespace::native(&crate::harness::Harness::Pi, "chat");
    let legacy = root.join("backups").join(hash_session(&native.session));
    std::fs::create_dir_all(&legacy).unwrap();
    let target = Namespace::agent("head");
    locked(
        root,
        &native,
        &target,
        Instant::now() + Duration::from_secs(2),
        |source| {
            assert_eq!(source, legacy);
            assert!(backup_namespace_gate(root, None).unwrap().is_some());
            assert!(session_gc_gate(&source, false).unwrap().is_none());
            assert!(session_gc_gate(&scoped_dir(root, &native), false)
                .unwrap()
                .is_none());
            Ok(())
        },
    )
    .unwrap();
}
