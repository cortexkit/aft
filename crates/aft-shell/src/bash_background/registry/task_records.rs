//! Registry records and their lifecycle scope index share one lock.

use super::{BgTask, BgTaskRegistry};
use crate::bash_background::scoped_tasks;
use crate::db::access_grants::owner_key;
use std::collections::{HashMap, HashSet};
use std::ops::Deref;
use std::sync::Arc;

pub(crate) use crate::db::access_grants::ScopeKey;

#[derive(Default)]
pub(crate) struct TaskRecords {
    by_id: HashMap<String, Arc<BgTask>>,
    by_scope: HashMap<ScopeKey, HashSet<String>>,
}

// Let callers read by id or enumerate records as before. Route every mutation
// through this type so publication, retry and cleanup keep both maps in sync.
impl Deref for TaskRecords {
    type Target = HashMap<String, Arc<BgTask>>;

    fn deref(&self) -> &Self::Target {
        &self.by_id
    }
}

impl TaskRecords {
    pub(crate) fn insert(&mut self, id: String, task: Arc<BgTask>) {
        self.remove(&id);
        if let Some(key) = &task.scope_key {
            self.by_scope
                .entry(key.clone())
                .or_default()
                .insert(id.clone());
        }
        self.by_id.insert(id, task);
    }

    pub(crate) fn remove(&mut self, id: &str) -> Option<Arc<BgTask>> {
        let task = self.by_id.remove(id)?;
        if let Some(key) = &task.scope_key {
            let ids = self.by_scope.get_mut(key).expect("indexed task scope");
            ids.remove(id);
            if ids.is_empty() {
                self.by_scope.remove(key);
            }
        }
        Some(task)
    }

    pub(super) fn clear(&mut self) {
        self.by_id.clear();
        self.by_scope.clear();
    }
}

impl BgTaskRegistry {
    pub fn try_scope_background_tasks(
        &self,
        scope: &scoped_tasks::Selector,
        remaining: &mut usize,
    ) -> Result<(HashSet<String>, Vec<scoped_tasks::Running>), String> {
        let key = ScopeKey {
            owner: owner_key(&scope.owner),
            scope_ref: scope.scope_ref.clone(),
            epoch: scope.epoch,
        };
        let tasks = self.inner.tasks.try_lock().map_err(|_| "registry_busy")?;
        let mut known = HashSet::new();
        let mut running = Vec::new();
        for id in tasks.by_scope.get(&key).into_iter().flatten() {
            if *remaining == 0 {
                return Err("walk_limit_reached".into());
            }
            *remaining -= 1;
            let state = tasks[id].state.try_lock().map_err(|_| "task_busy")?;
            let metadata = &state.metadata;
            if metadata
                .lifecycle_scope()
                .is_some_and(|stamp| scope.matches(stamp))
            {
                // A terminal record is still authoritative if a saved row
                // or task file has not caught up with its exit yet.
                known.insert(id.clone());
                if !metadata.is_terminal() {
                    running.push(scoped_tasks::running(metadata));
                }
            }
        }
        Ok((known, running))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bash_background::persistence::{task_paths, PersistedTask};
    use subc_protocol::scope::{ScopeKind, ScopeStamp};
    use subc_protocol::Principal;

    #[test]
    fn scope_background_tasks_index_follows_record_membership() {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let selected = scoped_tasks::Selector {
            owner: Principal::Reserved {
                module_id: "prefrontal".into(),
            },
            scope_ref: "worker".into(),
            epoch: 1,
        };
        let insert = |id: &str, owner: Principal| {
            let mut metadata = PersistedTask::starting(
                id.into(),
                "session".into(),
                "true".into(),
                dir.path().into(),
                None,
                None,
                false,
                false,
            );
            metadata.scope = Some(ScopeStamp::new(
                owner,
                selected.scope_ref.clone(),
                selected.epoch,
                ScopeKind::Worker,
            ));
            let paths = task_paths(dir.path(), "session", id).unwrap();
            registry
                .insert_rehydrated_task(metadata, paths, true)
                .unwrap();
        };
        let selected_id = "bash-0000000000000001";
        let other_id = "bash-0000000000000002";
        insert(selected_id, selected.owner.clone());
        insert(other_id, Principal::Direct);

        // A busy task from a different owner must not affect the answer.
        let other = registry.task(other_id).unwrap();
        let state = other.state.lock().unwrap();
        let (known, running) = registry
            .try_scope_background_tasks(&selected, &mut 1)
            .unwrap();
        assert_eq!(known, HashSet::from([selected_id.into()]));
        assert_eq!(running.len(), 1);
        assert_eq!(running[0].task_id, selected_id);
        assert_eq!(
            registry
                .try_scope_background_tasks(&selected, &mut 0)
                .unwrap_err(),
            "walk_limit_reached"
        );
        drop(state);

        // Cleanup removes the key; publishing the same record for a retry
        // restores it. Detaching then clears all scope memberships.
        let mut records = registry.inner.tasks.lock().unwrap();
        let task = records.remove(selected_id).unwrap();
        assert_eq!(records.by_scope.len(), 1);
        drop(records);
        assert!(registry
            .try_scope_background_tasks(&selected, &mut 0)
            .unwrap()
            .0
            .is_empty());
        registry
            .inner
            .tasks
            .lock()
            .unwrap()
            .insert(selected_id.into(), task);
        assert_eq!(
            registry
                .try_scope_background_tasks(&selected, &mut 1)
                .unwrap()
                .0
                .len(),
            1
        );
        registry.detach();
        assert!(registry
            .try_scope_background_tasks(&selected, &mut 0)
            .unwrap()
            .0
            .is_empty());
    }
}
