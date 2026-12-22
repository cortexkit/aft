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
    /// Unfinished tasks that callers can already find but the watchdog does
    /// not own: a launch between publication and registration, or a restored
    /// task the watchdog never took. Scope discovery reads these ids instead
    /// of checking every finished task kept in `by_id`.
    unwatched: HashSet<String>,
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
    pub(super) fn owner_memory(&self) -> crate::memory::MemoryEstimate {
        let mut bytes = self.by_id.capacity() * size_of::<(String, Arc<BgTask>)>()
            + self.by_scope.capacity() * size_of::<(ScopeKey, HashSet<String>)>()
            + self.unwatched.capacity() * size_of::<String>()
            + self.unwatched.iter().map(String::capacity).sum::<usize>();
        let mut terminal = 0;
        let mut scope_members = 0;
        let mut locked = 0;
        for (id, task) in &self.by_id {
            bytes += id.capacity()
                + size_of::<BgTask>()
                + task.task_id.capacity()
                + task.session_id.capacity()
                + task.project_root.capacity()
                + task.artifact_root.capacity()
                + super::census::path_heap_bytes(&task.paths)
                // A record is one allocation of the task and its counts, and
                // the write order it keeps alive is another.
                + 2 * aft_store::heap::COUNTS
                + size_of::<super::DbWriteOrder>();
            terminal += usize::from(
                task.terminal_published
                    .load(std::sync::atomic::Ordering::Relaxed),
            );
            if let Ok(state) = task.state.try_lock() {
                bytes += super::census::metadata_heap_bytes(&state.metadata)
                    + super::census::buffer_heap_bytes(&state.buffer);
            } else {
                locked += 1;
            }
        }
        for (scope, ids) in &self.by_scope {
            scope_members += ids.len();
            bytes += scope.owner.capacity()
                + scope.scope_ref.capacity()
                + ids.capacity() * size_of::<String>()
                + ids.iter().map(String::capacity).sum::<usize>();
        }
        let mut result = crate::memory::MemoryEstimate::partial(bytes as u64)
            .count("by_id", self.by_id.len())
            .count("by_id_capacity", self.by_id.capacity())
            .count("by_scope", self.by_scope.len())
            .count("by_scope_capacity", self.by_scope.capacity())
            .count("scope_members", scope_members)
            .count("terminal", terminal)
            .count("active", self.by_id.len() - terminal)
            .gap("nested_task_metadata_shared_records_and_io_state");
        if locked > 0 {
            result = result
                .count("locked_task_states", locked)
                .gap("busy_task_states");
        }
        result
    }

    pub(crate) fn insert(&mut self, id: String, task: Arc<BgTask>) {
        self.remove(&id);
        if let Some(key) = &task.scope_key {
            self.by_scope
                .entry(key.clone())
                .or_default()
                .insert(id.clone());
        }
        self.by_id.insert(id.clone(), task);
        self.mark_unwatched(&id);
    }

    /// Record that the watchdog does not own this task. The published flag is
    /// set only after a task finishes and never cleared, so it can only leave
    /// out finished tasks. Reading it needs no task-state lock.
    pub(super) fn mark_unwatched(&mut self, id: &str) {
        if self.by_id.get(id).is_some_and(|task| {
            !task
                .terminal_published
                .load(std::sync::atomic::Ordering::Acquire)
        }) {
            self.unwatched.insert(id.to_owned());
        }
    }

    pub(super) fn clear_unwatched(&mut self, id: &str) {
        self.unwatched.remove(id);
    }

    pub(super) fn unwatched(&self) -> impl Iterator<Item = &Arc<BgTask>> {
        self.unwatched.iter().filter_map(|id| self.by_id.get(id))
    }

    pub(crate) fn remove(&mut self, id: &str) -> Option<Arc<BgTask>> {
        let task = self.by_id.remove(id)?;
        self.unwatched.remove(id);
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
        self.unwatched.clear();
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

    /// A finished `echo` task held 26.6 KB when measured with a heap profiler.
    /// Most of it is fixed: the task, its write order and three copies of its
    /// artifact paths.
    #[test]
    fn owner_census_counts_the_write_order_and_every_copy_of_the_paths() {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let id = "bash-0000000000000003";
        let metadata = PersistedTask::starting(
            id.into(),
            "session".into(),
            "echo".into(),
            dir.path().into(),
            None,
            None,
            false,
            false,
        );
        let paths = task_paths(dir.path(), "session", id).unwrap();
        // The copies hold no spare capacity, unlike the paths they are made from.
        let path_bytes = super::super::census::path_heap_bytes(&paths.clone());
        let before = registry.inner.tasks.lock().unwrap().owner_memory();
        registry
            .insert_rehydrated_task(metadata, paths, true)
            .unwrap();
        let after = registry.inner.tasks.lock().unwrap().owner_memory();
        let grown = after.estimated_bytes.unwrap() - before.estimated_bytes.unwrap();
        let least = size_of::<BgTask>() + size_of::<super::super::DbWriteOrder>() + 3 * path_bytes;
        eprintln!("one task record: {grown} bytes counted");
        assert!(grown as usize >= least, "{grown} < {least}");
    }

    #[test]
    fn owner_census_scope_background_tasks_index_follows_record_membership() {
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
        let populated = registry.inner.tasks.lock().unwrap().owner_memory();
        assert_eq!(populated.counts["by_id"], 2);
        assert_eq!(populated.counts["by_scope"], 2);
        assert_eq!(populated.counts["scope_members"], 2);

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
        let smaller = records.owner_memory();
        assert_eq!(smaller.counts["by_id"], 1);
        assert_eq!(smaller.counts["by_scope"], 1);
        assert_eq!(smaller.counts["scope_members"], 1);
        assert!(smaller.estimated_bytes < populated.estimated_bytes);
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
