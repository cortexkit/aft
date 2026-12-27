use super::saved_task_scan::saved_storage_dirs;
use crate::bash_background::persistence::{
    discover_task_ids, read_task_at, resolve_uninitialized_task_layout,
};
use crate::db::{
    access_grants::ScopeKey, bash_tasks::BashTaskRow, call_ledger, store_journal::LostCall,
};
use std::{
    collections::{hash_map::Entry, HashMap},
    fs,
    path::Path,
};

/// Backfill only task records that prove an otherwise lost call ran. A task
/// from an earlier use of a key, or an ambiguous match, is not that proof.
pub fn find_journal_tasks(
    storage: &Path,
    lost: &HashMap<call_ledger::Key, LostCall>,
) -> HashMap<call_ledger::Key, BashTaskRow> {
    let mut matches = HashMap::<_, Option<BashTaskRow>>::new();
    for dir in saved_storage_dirs(storage).0 {
        let Ok(sessions) = fs::read_dir(dir.join("bash-tasks")) else {
            continue;
        };
        for session in sessions.flatten() {
            let session = session.path();
            let Ok((ids, _)) = discover_task_ids(&session) else {
                continue;
            };
            for id in ids {
                let Ok(task) = resolve_uninitialized_task_layout(&session, &id) else {
                    continue;
                };
                let Ok(metadata) = read_task_at(&task) else {
                    continue;
                };
                let Some(call) = metadata.call_key.as_ref().filter(|key| !key.minted) else {
                    continue;
                };
                let key = call_ledger::Key {
                    carrier: call.requester.clone(),
                    call_key: call.key.clone(),
                };
                let Some(lost_call) = lost.get(&key) else {
                    continue;
                };
                let scope = metadata
                    .scope
                    .as_ref()
                    .and_then(|stamp| call_ledger::ledger_scope(&ScopeKey::from_stamp(stamp)));
                if metadata.task_id != id
                    || (metadata.started_at as i64) < lost_call.admitted_at_ms
                    || scope != lost_call.scope
                {
                    continue;
                }
                let Some(harness) = metadata.harness.as_deref().or_else(|| {
                    dir.file_name()
                        .and_then(|name| name.to_str())
                        .filter(|_| dir != storage)
                }) else {
                    continue;
                };
                if let Ok(row) = metadata.to_bash_task_row(harness, &task.paths) {
                    match matches.entry(key) {
                        Entry::Vacant(entry) => {
                            entry.insert(Some(row));
                        }
                        Entry::Occupied(mut entry) => {
                            entry.insert(None);
                        }
                    }
                }
            }
        }
    }
    matches
        .into_iter()
        .filter_map(|(key, row)| Some((key, row?)))
        .collect()
}
