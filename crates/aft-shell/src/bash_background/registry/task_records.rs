//! Registry records and their lifecycle scope index share one lock.

use super::compact_tasks::{CompactTask, TaskOrigin};
use super::{BgTask, BgTaskRegistry, TaskPaths};
use crate::bash_background::persistence::TaskArtifact;
use crate::bash_background::scoped_tasks;
use crate::db::access_grants::owner_key;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::ffi::OsStr;
use std::ops::Deref;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

pub(crate) use crate::db::access_grants::ScopeKey;

#[derive(Default)]
pub(crate) struct TaskRecords {
    /// Tasks held with their full record.
    by_id: HashMap<String, Arc<BgTask>>,
    /// Finished, delivered tasks held as small entries. An id is in this map
    /// or in `by_id`, never in both.
    compacted: HashMap<String, Arc<CompactTask>>,
    /// The compact tasks by the time they finished, oldest first, so cleanup
    /// finds the expired ones without looking at the others.
    compacted_by_age: BTreeSet<(Instant, String)>,
    /// The origin last used by each session's compact tasks.
    origins: HashMap<String, Arc<TaskOrigin>>,
    /// Members in either form.
    by_scope: HashMap<ScopeKey, HashSet<String>>,
    /// Unfinished tasks that callers can already find but the watchdog does
    /// not own: a launch between publication and registration, or a restored
    /// task the watchdog never took. Scope discovery reads these ids instead
    /// of checking every finished task kept in `by_id`.
    unwatched: HashSet<String>,
    /// Finished tasks whose saved record didn't match memory, and when that was
    /// seen. Reading it again on every cleanup pass would cost a file each.
    unmatched: HashMap<String, Instant>,
    /// Tasks whose captured output folder isn't named after them, because the
    /// folder in their paths was a link. Usually empty.
    unusual_output_folders: HashSet<String>,
}

#[cfg(test)]
thread_local! {
    /// Task records this thread compared with an output path.
    pub(super) static OUTPUT_OWNERS_COMPARED: std::cell::Cell<usize> =
        const { std::cell::Cell::new(0) };
}

/// Whether the canonical output folder `captured` ends as the task's paths say,
/// so that the path of an output file names the task.
pub(super) fn output_folder_names_task(paths: &TaskPaths, captured: &Path) -> bool {
    paths
        .io_dir
        .strip_prefix(&paths.session_dir)
        .is_ok_and(|own| captured.ends_with(own))
}

// Let callers read by id or enumerate the full records. Compact entries have
// their own accessors, so a caller has to decide what they mean for it. Route
// every mutation through this type so publication, retry and cleanup keep all
// maps in sync.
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
            + self.unwatched.iter().map(String::capacity).sum::<usize>()
            + self.unusual_output_folders.capacity() * size_of::<String>()
            + self
                .unusual_output_folders
                .iter()
                .map(String::capacity)
                .sum::<usize>()
            + self.compacted_bytes();
        let mut terminal = self.compacted.len();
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
            .count("by_id", self.total())
            .count("compacted", self.compacted.len())
            .count("by_id_capacity", self.by_id.capacity())
            .count("by_scope", self.by_scope.len())
            .count("by_scope_capacity", self.by_scope.capacity())
            .count("scope_members", scope_members)
            .count("terminal", terminal)
            .count("active", self.total() - terminal)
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
        if !output_folder_names_task(&task.paths, &task.artifact_root) {
            self.unusual_output_folders.insert(id.clone());
        }
        self.by_id.insert(id.clone(), task);
        self.mark_unwatched(&id);
    }

    /// How many tasks are registered, in either form.
    pub(super) fn total(&self) -> usize {
        self.by_id.len() + self.compacted.len()
    }

    /// Whether the task is registered, in either form.
    pub(super) fn holds(&self, id: &str) -> bool {
        self.by_id.contains_key(id) || self.compacted.contains_key(id)
    }

    /// Whether any registered task started under `key`.
    pub(super) fn holds_scope(&self, key: &ScopeKey) -> bool {
        self.by_scope.contains_key(key)
    }

    pub(super) fn ids(&self) -> impl Iterator<Item = &String> {
        self.by_id.keys().chain(self.compacted.keys())
    }

    pub(super) fn compact(&self, id: &str) -> Option<&Arc<CompactTask>> {
        self.compacted.get(id)
    }

    pub(super) fn compacted(&self) -> impl Iterator<Item = &Arc<CompactTask>> {
        self.compacted.values()
    }

    /// The task of `session_id` that owns `requested`, a canonical path, and
    /// which of the artifacts in `among` it is.
    ///
    /// The path only says which records to look at. Ownership comes from the
    /// record: its session and the exact path of the artifact.
    pub(super) fn artifact_owner(
        &self,
        session_id: &str,
        requested: &Path,
        among: &[TaskArtifact],
    ) -> Option<(String, TaskArtifact)> {
        self.ids_named_by(requested).find_map(|id| {
            let artifact = if let Some(entry) = self.compacted.get(id) {
                (entry.origin.session_id == session_id)
                    .then(|| entry.artifact_at(requested, among.iter().copied()))
                    .flatten()
            } else {
                let task = self.by_id.get(id)?;
                (task.session_id == session_id)
                    .then(|| {
                        among.iter().copied().find(|artifact| {
                            task.paths
                                .artifact_path(*artifact)
                                .file_name()
                                .is_some_and(|name| task.artifact_root.join(name) == requested)
                        })
                    })
                    .flatten()
            };
            #[cfg(test)]
            OUTPUT_OWNERS_COMPARED.with(|count| count.set(count.get() + 1));
            Some((id.to_owned(), artifact?))
        })
    }

    /// The task ids an output file at `requested` can belong to: the folder
    /// above its `io` folder, the file name before the extension for a task
    /// saved without a folder of its own, and every task whose captured folder
    /// doesn't tell. An id says nothing about who may read the file.
    fn ids_named_by<'a>(&'a self, requested: &'a Path) -> impl Iterator<Item = &'a str> {
        let folder = requested
            .parent()
            .filter(|io| io.file_name() == Some(OsStr::new("io")))
            .and_then(Path::parent)
            .and_then(Path::file_name)
            .and_then(OsStr::to_str);
        let name = requested
            .file_name()
            .and_then(OsStr::to_str)
            .and_then(|name| name.rsplit_once('.'))
            .map(|(id, _)| id);
        folder
            .into_iter()
            .chain(name)
            .chain(self.unusual_output_folders.iter().map(String::as_str))
    }

    /// Take a full record out to replace it. The caller puts the task back in
    /// one of its two forms before releasing the lock, so the scope index and
    /// the unusual output folders are left alone.
    pub(super) fn take_full(&mut self, id: &str) -> Option<Arc<BgTask>> {
        self.by_id.remove(id)
    }

    pub(super) fn put_full(&mut self, task: Arc<BgTask>) {
        self.by_id.insert(task.task_id.clone(), task);
    }

    /// Whether the task's saved record didn't match memory less than `pause`
    /// before `now`.
    pub(super) fn saved_record_unmatched(&self, id: &str, now: Instant, pause: Duration) -> bool {
        self.unmatched
            .get(id)
            .is_some_and(|seen| now.saturating_duration_since(*seen) < pause)
    }

    pub(super) fn note_unmatched_record(&mut self, id: &str, now: Instant) {
        if self.by_id.contains_key(id) {
            self.unmatched.insert(id.to_owned(), now);
        }
    }

    /// Register an entry whose task was taken out with [`Self::take_full`] or
    /// [`Self::take_compact`].
    pub(super) fn put_compact(&mut self, entry: Arc<CompactTask>) {
        self.unwatched.remove(&entry.task_id);
        self.unmatched.remove(&entry.task_id);
        self.compacted_by_age
            .insert((entry.terminal_at, entry.task_id.clone()));
        self.compacted.insert(entry.task_id.clone(), entry);
    }

    fn take_compact(&mut self, id: &str) -> Option<Arc<CompactTask>> {
        let entry = self.compacted.remove(id)?;
        self.compacted_by_age
            .remove(&(entry.terminal_at, entry.task_id.clone()));
        Some(entry)
    }

    /// The session's current origin when it equals this one, else this one.
    pub(super) fn share_origin(&mut self, origin: TaskOrigin) -> Arc<TaskOrigin> {
        if let Some(shared) = self.origins.get(&origin.session_id) {
            if **shared == origin {
                return Arc::clone(shared);
            }
        }
        let origin = Arc::new(origin);
        self.origins
            .insert(origin.session_id.clone(), Arc::clone(&origin));
        origin
    }

    /// Up to `limit` compact tasks that finished at or before `cutoff`, oldest
    /// first. Also drops the origins no entry uses any more.
    pub(super) fn expired_compacted(
        &mut self,
        cutoff: Instant,
        limit: usize,
    ) -> Vec<Arc<CompactTask>> {
        self.origins
            .retain(|_, origin| Arc::strong_count(origin) > 1);
        self.compacted_by_age
            .iter()
            .take_while(|(terminal_at, _)| *terminal_at <= cutoff)
            .take(limit)
            .filter_map(|(_, id)| self.compacted.get(id).cloned())
            .collect()
    }

    /// Heap bytes of the compact entries, their indexes and their origins.
    fn compacted_bytes(&self) -> usize {
        let mut origins = HashSet::new();
        self.compacted.capacity() * size_of::<(String, Arc<CompactTask>)>()
            + self.compacted_by_age.len() * size_of::<(Instant, String)>()
            + self.origins.capacity() * size_of::<(String, Arc<TaskOrigin>)>()
            + self.origins.keys().map(String::capacity).sum::<usize>()
            + self
                .compacted
                .iter()
                .map(|(id, entry)| {
                    let origin = if origins.insert(Arc::as_ptr(&entry.origin)) {
                        entry.origin.owner_bytes()
                    } else {
                        0
                    };
                    // The map and the age index each name the task.
                    2 * id.capacity() + entry.owner_bytes() + origin
                })
                .sum::<usize>()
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

    /// Remove a task held in either form; returns its full record if it had one.
    pub(crate) fn remove(&mut self, id: &str) -> Option<Arc<BgTask>> {
        self.unusual_output_folders.remove(id);
        if let Some(entry) = self.take_compact(id) {
            self.remove_from_scope(entry.origin.scope_key.as_ref(), id);
            return None;
        }
        let task = self.by_id.remove(id)?;
        self.unwatched.remove(id);
        self.unmatched.remove(id);
        self.remove_from_scope(task.scope_key.as_ref(), id);
        Some(task)
    }

    fn remove_from_scope(&mut self, key: Option<&ScopeKey>, id: &str) {
        if let Some(key) = key {
            let ids = self.by_scope.get_mut(key).expect("indexed task scope");
            ids.remove(id);
            if ids.is_empty() {
                self.by_scope.remove(key);
            }
        }
    }

    /// Register a compact task again after its cleanup failed.
    pub(super) fn insert_compact(&mut self, entry: Arc<CompactTask>) {
        self.remove(&entry.task_id);
        if let Some(key) = &entry.origin.scope_key {
            self.by_scope
                .entry(key.clone())
                .or_default()
                .insert(entry.task_id.clone());
        }
        if !entry.output_folder_names_task() {
            self.unusual_output_folders.insert(entry.task_id.clone());
        }
        self.put_compact(entry);
    }

    pub(super) fn clear(&mut self) {
        self.by_id.clear();
        self.compacted.clear();
        self.compacted_by_age.clear();
        self.origins.clear();
        self.by_scope.clear();
        self.unwatched.clear();
        self.unmatched.clear();
        self.unusual_output_folders.clear();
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
            if let Some(entry) = tasks.compact(id) {
                if entry
                    .origin
                    .lifecycle_scope()
                    .is_some_and(|stamp| scope.matches(stamp))
                {
                    known.insert(id.clone());
                }
                continue;
            }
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
    /// Most of it is fixed: the task, its write order and its copies of its
    /// artifact paths, one of its own and one its output streams share.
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
        let least = size_of::<BgTask>() + size_of::<super::super::DbWriteOrder>() + 2 * path_bytes;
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
