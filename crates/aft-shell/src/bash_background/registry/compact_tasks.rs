//! Small in-memory entries for finished tasks whose result was delivered.
//!
//! A finished task stays registered for a day so that its session can still
//! read it. Almost nobody does, so once the result was delivered the registry
//! keeps only what its lists and its retention need. A reader that wants more
//! gets the full record back, built from the task's saved files.

use super::session_stop::SessionStopEntry;
use super::*;
use crate::bash_background::persistence::TaskLayout;
use crate::bash_background::TaskCallKey;
use crate::exec_remote::types::Uuid;
use crate::log_redact::SecretValues;
use subc_protocol::scope::ScopeStamp;

/// How long a finished task keeps its full record. The shells list shows ended
/// shells for 60 minutes and samples them from the full record; compacting them
/// earlier would only load them again.
pub(super) const COMPACT_AFTER: Duration = Duration::from_secs(65 * 60);

/// How long a task whose saved record doesn't match memory is left alone. Mostly
/// a write failed, and it stays that way.
pub(super) const RETRY_UNMATCHED_AFTER: Duration = Duration::from_secs(60 * 60);

/// What the tasks of one session normally have in common. Entries share it, so
/// a session's paths, owner and scope are stored once instead of once per task.
#[derive(PartialEq)]
pub(super) struct TaskOrigin {
    pub(super) session_id: String,
    session_dir: PathBuf,
    layout: TaskLayout,
    pub(super) project_root: PathBuf,
    db_harness: Option<String>,
    /// The harness named by the task's record, which can lack one while
    /// `db_harness` names the route that started the task.
    pub(super) harness: Option<String>,
    pub(super) raw_harness: Option<String>,
    pub(super) launching_identity: Option<super::super::TaskIdentity>,
    pub(super) scope_key: Option<task_records::ScopeKey>,
    pub(super) scope: Option<ScopeStamp>,
    lifecycle_scope: Option<ScopeStamp>,
}

impl TaskOrigin {
    fn of(task: &BgTask, metadata: &PersistedTask) -> Self {
        Self {
            session_id: task.session_id.clone(),
            session_dir: task.paths.session_dir.clone(),
            layout: task.paths.layout,
            project_root: task.project_root.clone(),
            db_harness: task.db_harness.clone(),
            harness: metadata.harness.clone(),
            raw_harness: metadata.launching_raw_harness.clone(),
            launching_identity: task.launching_identity.clone(),
            scope_key: task.scope_key.clone(),
            scope: metadata.scope.clone(),
            lifecycle_scope: metadata.lifecycle_scope.clone(),
        }
    }

    /// The scope whose end stops the task, as `PersistedTask::lifecycle_scope`.
    pub(super) fn lifecycle_scope(&self) -> Option<&ScopeStamp> {
        self.lifecycle_scope.as_ref().or(self.scope.as_ref())
    }

    pub(super) fn owner_bytes(&self) -> usize {
        let text = |value: &Option<String>| value.as_ref().map_or(0, String::capacity);
        size_of::<Self>()
            + aft_store::heap::COUNTS
            + self.session_id.capacity()
            + self.session_dir.capacity()
            + self.project_root.capacity()
            + text(&self.db_harness)
            + text(&self.harness)
            + text(&self.raw_harness)
            + self.launching_identity.as_ref().map_or(0, |identity| {
                text(&identity.principal)
                    + identity.harness.capacity()
                    + identity.session.capacity()
            })
            + self
                .scope_key
                .as_ref()
                .map_or(0, |key| key.owner.capacity() + key.scope_ref.capacity())
            + [&self.scope, &self.lifecycle_scope]
                .into_iter()
                .flatten()
                .map(|stamp| {
                    stamp.scope_ref.capacity() + text(&stamp.workdir) + text(&stamp.project_id)
                })
                .sum::<usize>()
    }
}

/// A finished, delivered task in its small form.
pub(super) struct CompactTask {
    pub(super) task_id: String,
    pub(super) origin: Arc<TaskOrigin>,
    /// The canonical output folder captured at registration, when it differs
    /// from the one the task's paths name.
    artifact_root: Option<PathBuf>,
    status: BgTaskStatus,
    exit_code: Option<i64>,
    secret_restart_notice_at: Option<u64>,
    mode: BgMode,
    pub(super) started_at: u64,
    pub(super) finished_at: Option<u64>,
    pub(super) terminal_at: Instant,
    pub(super) child_pid: Option<u32>,
    /// The task ran on a build server.
    pub(super) remote: bool,
    pub(super) remote_job_id: Option<Uuid>,
    pub(super) call_key: Option<Box<TaskCallKey>>,
    /// The masked description a session stop reports for the task.
    stop_description: Option<String>,
    /// Secret values exist only in memory. Without them the full record could
    /// not mask the task's output as it did before.
    secrets: Mutex<Option<SecretValues>>,
    /// See `BgTaskState::removed_temp_dir`.
    pub(super) removed_temp_dir: Option<PathBuf>,
    kept: KeptFlags,
}

/// In-memory facts of the full record that its saved files do not hold.
#[derive(Clone, Copy)]
struct KeptFlags {
    hard_kill_renewable: bool,
    holds_background_slot: bool,
    detached: bool,
    child_exit_observed: bool,
    descendant_sampling_started: bool,
    root_reclaim_group_unowned: bool,
    remote_launch_ready: bool,
    runon_launch_published: bool,
    output_rendered: bool,
}

impl CompactTask {
    fn new(
        task: &mut BgTask,
        origin: Arc<TaskOrigin>,
        terminal_at: Instant,
        stop_description: Option<String>,
    ) -> Self {
        let state = task
            .state
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let metadata = &state.metadata;
        Self {
            task_id: task.task_id.clone(),
            origin,
            artifact_root: (task.artifact_root != task.paths.io_dir)
                .then(|| task.artifact_root.clone()),
            status: metadata.status.clone(),
            exit_code: metadata.exit_code,
            secret_restart_notice_at: metadata.secret_restart_notice_at(),
            mode: metadata.mode.clone(),
            started_at: metadata.started_at,
            finished_at: metadata.finished_at,
            terminal_at,
            child_pid: metadata.child_pid,
            remote: metadata.remote.is_some(),
            remote_job_id: metadata.remote.as_ref().and_then(|remote| remote.job_id),
            call_key: metadata.call_key.clone().map(Box::new),
            stop_description,
            secrets: Mutex::new(
                task.completion_secrets
                    .get_mut()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take(),
            ),
            removed_temp_dir: state.removed_temp_dir.take(),
            kept: KeptFlags {
                hard_kill_renewable: task.hard_kill_renewable,
                holds_background_slot: task.holds_background_slot.load(Ordering::SeqCst),
                detached: state.detached,
                child_exit_observed: state.child_exit_observed,
                descendant_sampling_started: state.descendant_sampling_started,
                root_reclaim_group_unowned: state.root_reclaim_group_unowned,
                remote_launch_ready: task.remote_launch_ready.load(Ordering::Acquire),
                runon_launch_published: task
                    .runon_launch_state
                    .get_mut()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_some(),
                output_rendered: state.terminal_output_cache.is_some(),
            },
        }
    }

    /// Whether `session_id` may read this task, as `task_for_session` decides
    /// for a full record.
    pub(super) fn effective_owner(
        &self,
        registry: &BgTaskRegistry,
    ) -> Option<super::super::TaskIdentity> {
        registry
            .claimed_owner(
                self.origin.launching_identity.as_ref(),
                self.origin.db_harness.as_deref(),
                &self.origin.session_id,
                &self.task_id,
                self.started_at,
            )
            .or_else(|| self.origin.launching_identity.clone())
    }

    pub(super) fn visible_to(&self, registry: &BgTaskRegistry, session_id: &str) -> bool {
        self.origin.session_id == session_id
            && super::super::TaskIdentity::allows_current(self.effective_owner(registry).as_ref())
    }

    /// What a session stop reports for the task, as `SessionStopEntry::for_task`.
    pub(super) fn stop_entry(&self) -> SessionStopEntry {
        SessionStopEntry {
            id: self.task_id.clone(),
            kind: if self.remote {
                SessionStopKind::RemoteBuild
            } else if self.mode == BgMode::Pty {
                SessionStopKind::Pty
            } else {
                SessionStopKind::Shell
            },
            description: self.stop_description.clone(),
            local_fate_unknown: false,
        }
    }

    pub(super) fn paths(&self) -> TaskPaths {
        TaskPaths::for_layout(
            self.origin.layout,
            self.origin.session_dir.clone(),
            &self.task_id,
        )
    }

    /// Which of the task's artifacts `requested`, a canonical path, names.
    pub(super) fn artifact_at(
        &self,
        requested: &Path,
        mut among: impl Iterator<Item = TaskArtifact>,
    ) -> Option<TaskArtifact> {
        let folder = requested.parent()?;
        let in_task_folder = match &self.artifact_root {
            Some(root) => folder == root,
            None => folder == self.paths().io_dir,
        };
        let name = requested.file_name()?;
        among.find(|artifact| {
            in_task_folder
                && self
                    .origin
                    .layout
                    .artifact_name(&self.task_id, *artifact)
                    .as_os_str()
                    == name
        })
    }

    /// Whether the captured output folder is named after the task.
    pub(super) fn output_folder_names_task(&self) -> bool {
        self.artifact_root
            .as_ref()
            .is_none_or(|root| task_records::output_folder_names_task(&self.paths(), root))
    }

    /// Heap bytes of this entry, without the origin it shares with others.
    pub(super) fn owner_bytes(&self) -> usize {
        size_of::<Self>()
            + aft_store::heap::COUNTS
            + self.task_id.capacity()
            + self.artifact_root.as_ref().map_or(0, PathBuf::capacity)
            + self.call_key.as_ref().map_or(0, |key| {
                size_of::<TaskCallKey>() + key.requester.capacity() + key.key.capacity()
            })
            + self.stop_description.as_ref().map_or(0, String::capacity)
            + self.removed_temp_dir.as_ref().map_or(0, PathBuf::capacity)
            + self
                .secrets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .as_ref()
                .map_or(0, SecretValues::heap_bytes)
    }

    /// The task's record as far as this entry knows it, for a task whose saved
    /// files are gone or damaged.
    fn known_metadata(&self) -> PersistedTask {
        let origin = &self.origin;
        let mut metadata = PersistedTask::starting(
            self.task_id.clone(),
            origin.session_id.clone(),
            String::new(),
            origin.project_root.clone(),
            Some(origin.project_root.clone()),
            None,
            false,
            true,
        );
        metadata.launching_identity = origin.launching_identity.clone();
        metadata.harness = origin.harness.clone();
        metadata.scope = origin.scope.clone();
        metadata.mode = self.mode.clone();
        metadata.awaited_work = None;
        metadata.launch_owner = None;
        metadata.started_at = self.started_at;
        metadata.mark_terminal(self.status.clone(), self.exit_code, None);
        metadata.finished_at = self.finished_at;
        metadata.duration_ms = self
            .finished_at
            .map(|finished_at| finished_at.saturating_sub(self.started_at));
        metadata.completion_delivered = true;
        // What the command printed can no longer be shown in full.
        metadata.output_incomplete = true;
        metadata
    }
}

/// A registered task in whichever form the registry holds it.
pub(super) enum Registered {
    Full(Arc<BgTask>),
    Compact(Arc<CompactTask>),
}

#[cfg(test)]
thread_local! {
    /// Runs right before this thread reads a compact task's saved files.
    pub(super) static BEFORE_COMPACT_LOAD: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

impl BgTaskRegistry {
    pub(super) fn registered_task(&self, task_id: &str) -> Option<Registered> {
        let tasks = self.inner.tasks.lock().ok()?;
        tasks
            .get(task_id)
            .cloned()
            .map(Registered::Full)
            .or_else(|| tasks.compact(task_id).cloned().map(Registered::Compact))
    }

    /// Whether this registry holds the task in either form. Reads no files, so
    /// a caller may hold other locks.
    pub(super) fn holds_registered_task(&self, task_id: &str) -> bool {
        self.inner
            .tasks
            .lock()
            .is_ok_and(|tasks| tasks.holds(task_id))
    }

    /// Whether `task_for_session` would find the task, without loading it.
    pub(super) fn holds_task_for_session(&self, task_id: &str, session_id: &str) -> bool {
        match self.registered_task(task_id) {
            Some(Registered::Full(task)) => {
                task.session_id == session_id
                    && super::super::TaskIdentity::allows_current(
                        self.task_effective_owner(&task).as_ref(),
                    )
            }
            Some(Registered::Compact(entry)) => entry.visible_to(self, session_id),
            None => false,
        }
    }

    /// The session a registered task belongs to, in either form.
    pub(super) fn registered_task_session(&self, task_id: &str) -> Option<String> {
        Some(match self.registered_task(task_id)? {
            Registered::Full(task) => task.session_id.clone(),
            Registered::Compact(entry) => entry.origin.session_id.clone(),
        })
    }

    /// The task's entry when it is held in the small form, which only finished
    /// and delivered tasks are.
    pub(super) fn compact_task(&self, task_id: &str) -> Option<Arc<CompactTask>> {
        self.inner.tasks.lock().ok()?.compact(task_id).cloned()
    }

    pub(super) fn compact_task_for_session(
        &self,
        task_id: &str,
        session_id: &str,
    ) -> Option<Arc<CompactTask>> {
        self.compact_task(task_id)
            .filter(|entry| entry.visible_to(self, session_id))
    }

    /// The compact entries `select` keeps, copied out so the registry lock is
    /// not held while the caller works with them.
    pub(super) fn compact_tasks_where(
        &self,
        select: impl Fn(&CompactTask) -> bool,
    ) -> Vec<Arc<CompactTask>> {
        self.inner
            .tasks
            .lock()
            .map(|tasks| {
                tasks
                    .compacted()
                    .filter(|entry| select(entry))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Paths of a task's artifacts, which need no saved record.
    pub(super) fn task_paths_for_session(
        &self,
        task_id: &str,
        session_id: &str,
    ) -> Option<TaskPaths> {
        validate_task_id(task_id).ok()?;
        match self.registered_task(task_id)? {
            Registered::Full(task) => (task.session_id == session_id
                && super::super::TaskIdentity::allows_current(
                    self.task_effective_owner(&task).as_ref(),
                ))
            .then(|| task.paths.clone()),
            Registered::Compact(entry) => entry.visible_to(self, session_id).then(|| entry.paths()),
        }
    }

    /// Replace a finished task's full record with a [`CompactTask`]. Returns
    /// false, leaving the record as it is, for a task that still owes something
    /// or whose saved record would not bring back the same facts.
    pub(super) fn compact_finished_task(
        &self,
        task: Arc<BgTask>,
        now: Instant,
        min_age: Duration,
    ) -> bool {
        let Some(terminal_at) = task.terminal_at.lock().ok().and_then(|at| *at) else {
            return false;
        };
        if now.saturating_duration_since(terminal_at) < min_age {
            return false;
        }
        let Some((saved, stop_description, origin)) = self.compactable_record(&task, now) else {
            return false;
        };
        let task_id = task.task_id.clone();
        drop(task);
        // Work that needs the full record holds a reference to it, so a record
        // only the registry refers to is in no one's hands.
        let compacted = {
            let Ok(mut tasks) = self.inner.tasks.lock() else {
                return false;
            };
            let Some(task) = tasks.take_full(&task_id) else {
                return false;
            };
            match Arc::try_unwrap(task) {
                Ok(mut task) => {
                    let unchanged = !task.terminal_persist_dirty.load(Ordering::SeqCst)
                        && task
                            .state
                            .get_mut()
                            .ok()
                            .and_then(|state| serde_json::to_vec(&state.metadata).ok())
                            .is_some_and(|current| current == saved);
                    if unchanged {
                        let origin = tasks.share_origin(origin);
                        let entry =
                            CompactTask::new(&mut task, origin, terminal_at, stop_description);
                        tasks.put_compact(Arc::new(entry));
                        Some(task)
                    } else {
                        tasks.put_full(Arc::new(task));
                        None
                    }
                }
                Err(task) => {
                    tasks.put_full(task);
                    None
                }
            }
        };
        let Some(task) = compacted else {
            return false;
        };
        let session_id = task.session_id.clone();
        // Dropping the record can close handles; no registry lock is held here.
        drop(task);
        #[cfg(unix)]
        if let Ok(mut jobs) = self.inner.db_hint_jobs.lock() {
            jobs.remove(&task_id);
        }
        DbWriteOrder::forget_if_unused(&session_id, &task_id);
        self.forget_unused_drain_reply_slot(&task_id, &session_id);
        true
    }

    /// The saved record of a task that may be compacted, with what the entry
    /// takes from it. `None` keeps the full record.
    fn compactable_record(
        &self,
        task: &Arc<BgTask>,
        now: Instant,
    ) -> Option<(Vec<u8>, Option<String>, TaskOrigin)> {
        // A changed-files report exists only in memory.
        if task.changed_files.is_some()
            || task.terminal_persist_dirty.load(Ordering::SeqCst)
            || task.timeout_kill_queued.load(Ordering::SeqCst)
            || !task.terminal_image_cleaned.load(Ordering::Acquire)
            || !task.terminal_reader_done.load(Ordering::Acquire)
            || task.has_live_windows_job()
        {
            return None;
        }
        // A call held across a restart keeps the reply cache of its task.
        if Arc::strong_count(&task.drain_reply.0) > 1 {
            return None;
        }
        #[cfg(target_os = "linux")]
        if task.control_rollback.lock().ok()?.is_some() {
            return None;
        }
        {
            let notice = task.terminal_notification.lock().ok()?;
            if notice.inline_watchers > 0 || notice.deferred_notice.is_some() {
                return None;
            }
        }
        if task.remote_worker_running.load(Ordering::SeqCst) {
            return None;
        }
        let (current, stop_description, origin) = {
            let state = task.lock_state().ok()?;
            if !state_is_settled(&state) {
                return None;
            }
            let secrets = task.completion_secrets.try_lock().ok()?;
            (
                serde_json::to_vec(&state.metadata).ok()?,
                SessionStopEntry::for_task(&state.metadata, secrets.as_ref()).description,
                TaskOrigin::of(task, &state.metadata),
            )
        };
        // A schema hint is appended to the task's output from memory.
        #[cfg(unix)]
        if self
            .db_hint_job(&task.task_id)
            .is_some_and(|job| !job.is_finished() || job.hint().is_some())
        {
            return None;
        }
        if task.db_write_order.has_pending_write()
            || task.db_write_order.kill_in_flight()
            || self.active_watch_count(&task.task_id) > 0
            || self
                .inner
                .db_writes_awaiting_pool
                .lock()
                .ok()?
                .contains_key(&task.task_id)
        {
            return None;
        }
        // The saved record must bring back exactly what memory holds now. This
        // also keeps the full record of a task that could not be written.
        let tasks = self.inner.tasks.lock().ok()?;
        if tasks.saved_record_unmatched(&task.task_id, now, RETRY_UNMATCHED_AFTER) {
            return None;
        }
        drop(tasks);
        if saved_record(task).is_none_or(|saved| saved != current) {
            let mut tasks = self.inner.tasks.lock().ok()?;
            tasks.note_unmatched_record(&task.task_id, now);
            return None;
        }
        Some((current, stop_description, origin))
    }

    /// Bring back the full record of a compact task from its saved files.
    /// `None` when they are gone or damaged; the entry then stays, and callers
    /// answer from it (see [`Self::snapshot_without_saved_files`]).
    ///
    /// Reads disk: never call this while holding a registry-wide lock.
    pub(super) fn load_compact_task(&self, entry: &Arc<CompactTask>) -> Option<Arc<BgTask>> {
        #[cfg(test)]
        BEFORE_COMPACT_LOAD.with(|hook| {
            if let Some(hook) = hook.borrow().as_ref() {
                hook();
            }
        });
        let origin = &entry.origin;
        let task_id = &entry.task_id;
        let loaded = resolve_task_layout(&origin.session_dir, task_id)
            .and_then(|resolved| read_task_at(&resolved).map(|metadata| (metadata, resolved)));
        let (metadata, resolved) = match loaded {
            Ok(loaded) => loaded,
            Err(error) => {
                log::debug!("saved record of finished task {task_id} is unavailable: {error}");
                return None;
            }
        };
        // Only a finished task is ever compacted, so any other record is not
        // the one this entry stands for.
        if metadata.task_id != *task_id
            || metadata.session_id != origin.session_id
            || !metadata.is_terminal()
        {
            log::debug!("saved record of finished task {task_id} does not match its entry");
            return None;
        }
        let kept = entry.kept;
        let mut task = self.build_rehydrated_task(
            metadata,
            resolved.paths,
            kept.detached,
            None,
            origin.project_root.clone(),
        );
        if let Some(root) = &entry.artifact_root {
            task.artifact_root = root.clone();
        } else {
            task.artifact_root = task.paths.io_dir.clone();
        }
        task.db_harness = origin.db_harness.clone();
        task.scope_key = origin.scope_key.clone();
        task.hard_kill_renewable = kept.hard_kill_renewable;
        task.holds_background_slot = AtomicBool::new(kept.holds_background_slot);
        task.terminal_at = Mutex::new(Some(entry.terminal_at));
        task.terminal_image_cleaned = AtomicBool::new(true);
        task.remote_launch_ready = AtomicBool::new(kept.remote_launch_ready);
        task.revoke_local_secret_listeners();
        let state = task
            .state
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.child_exit_observed = kept.child_exit_observed;
        state.descendant_sampling_started = kept.descendant_sampling_started;
        state.root_reclaim_group_unowned = kept.root_reclaim_group_unowned;
        state.removed_temp_dir = entry.removed_temp_dir.clone();
        let task = {
            let mut tasks = self.inner.tasks.lock().ok()?;
            // Another reader may have loaded the task first, or cleanup may
            // have removed it. Its record then no longer comes from this entry.
            if !tasks
                .compact(task_id)
                .is_some_and(|current| Arc::ptr_eq(current, entry))
            {
                return tasks.get(task_id).cloned();
            }
            task.completion_secrets = Mutex::new(
                entry
                    .secrets
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take(),
            );
            if let Ok(state) = task.state.get_mut() {
                task.drain_reply
                    .publish_metadata(&state.metadata, kept.hard_kill_renewable);
            }
            let task = Arc::new(task);
            tasks.insert(task_id.clone(), Arc::clone(&task));
            task
        };
        self.inner
            .cleanup_queue
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push_back(task_id.clone());
        // Readers that never render, such as an observation, show the rendered
        // output when there is one.
        if kept.output_rendered {
            self.ensure_terminal_output_cache(&task);
        }
        if let Some(metadata) = task.lock_state().ok().map(|state| {
            if kept.runon_launch_published {
                task.publish_runon_launch_state(&state);
            }
            state.metadata.clone()
        }) {
            self.publish_uncaptured_drain_terminal(&task, &metadata);
        }
        Some(task)
    }

    /// The answer for a finished task whose saved files are gone or damaged:
    /// its database row when there is one, else the outcome the entry kept.
    /// Never reports the task as still running.
    pub(super) fn snapshot_without_saved_files(&self, entry: &CompactTask) -> BgTaskSnapshot {
        let row = self
            .db_harness_and_pool_for_task_id(&entry.origin.session_id, &entry.task_id)
            .and_then(|(harness, pool)| {
                let conn = pool.lock().ok()?;
                crate::db::bash_tasks::get_bash_task(
                    &conn,
                    &harness,
                    &entry.origin.session_id,
                    &entry.task_id,
                )
                .ok()?
            })
            .map(|row| (PersistedTask::from(row.clone()), row))
            .filter(|(metadata, _)| metadata.is_terminal());
        let mut snapshot = match row {
            Some((metadata, row)) => terminal_db_row_snapshot(row, metadata),
            None => terminal_metadata_snapshot(entry.known_metadata()),
        };
        snapshot.secret_restart_notice_at = snapshot
            .secret_restart_notice_at
            .or(entry.secret_restart_notice_at);
        snapshot
    }

    /// The harness and database of a compact task, as
    /// `db_harness_and_pool_for_task` finds them for a full record.
    pub(super) fn db_harness_and_pool_for_compact_task(
        &self,
        entry: &CompactTask,
    ) -> Option<(String, Arc<DbMutex>)> {
        let pool = self.inner.db_pool.read().ok()?.clone()?;
        let harness = entry
            .origin
            .db_harness
            .clone()
            .or_else(|| self.db_harness_for_session(&entry.origin.session_id))?;
        Some((harness, pool))
    }

    /// A record that stands in for an expired compact task while its files are
    /// deleted. It is never registered or saved.
    pub(super) fn deletion_record(&self, entry: &CompactTask) -> Arc<BgTask> {
        let mut task = self.build_rehydrated_task(
            entry.known_metadata(),
            entry.paths(),
            true,
            None,
            entry.origin.project_root.clone(),
        );
        task.db_harness = entry.origin.db_harness.clone();
        Arc::new(task)
    }
}

/// The task's saved record, from the files it was registered with.
fn saved_record(task: &BgTask) -> Option<Vec<u8>> {
    let saved = resolve_task_layout(&task.paths.session_dir, &task.task_id).ok()?;
    if saved.paths.json != task.paths.json || saved.paths.stdout != task.paths.stdout {
        return None;
    }
    serde_json::to_vec(&read_task_at(&saved).ok()?).ok()
}

/// Whether nothing about a finished task can still change or be handed back.
fn state_is_settled(state: &BgTaskState) -> bool {
    let metadata = &state.metadata;
    let runtime_released = match &state.runtime {
        TaskRuntime::Piped(child) => child.is_none(),
        TaskRuntime::Pty(runtime) => runtime.is_none(),
    };
    metadata.is_terminal()
        && metadata.completion_delivered
        // An unknown outcome can still be settled by a later proof.
        && metadata.status != BgTaskStatus::FateUnknown
        && !metadata.cancelled_call_unannounced
        && !metadata.has_unsettled_awaited_work()
        && !metadata.has_pending_fallback_cancel()
        && metadata.live_descendants_omitted == 0
        && metadata.live_descendants.as_ref().is_none_or(Vec::is_empty)
        && !BgTask::state_needs_root_reclaim(state)
        && metadata.sandbox_temp_dir.is_none()
        && state.temp_cleanup.is_none()
        && !state.kill_in_flight
        && !state.descendant_sample_pending
        && state.io_handles.is_none()
        && runtime_released
        // How many bytes the disk cap removed from the output is not saved; only
        // the output rendered when they were removed says so.
        && state
            .terminal_output_cache
            .as_ref()
            .and_then(|cache| cache.recovery.as_ref())
            .is_none_or(|recovery| recovery.disk_truncated_prefix_bytes() == 0)
        && metadata
            .remote
            .as_ref()
            .is_none_or(remote_handed_everything_back)
}

/// Whether a finished remote job owes this task neither files, output nor the
/// confirmation of a cancel.
fn remote_handed_everything_back(remote: &remote::RemoteTask) -> bool {
    !remote.cancel_pending
        && remote.gap_recovery.is_none()
        && remote.return_staging.is_empty()
        && (!remote.accepted || remote.return_paths.is_empty() || remote.returned_files.is_some())
}
