use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::thread::ThreadId;

use super::{latency, BackupEntry, BackupEntryKind, BackupStore, DbMirrorPlan, PathFingerprint};
use crate::durability::{atomic_write, AtomicWriteDurability};
use crate::error::AftError;

pub(super) const FILE_NAME: &str = "post-state.json";

pub fn external_change_warning(checkpoint: &str) -> String {
    format!(
        "The file had changed outside AFT; its content was saved as checkpoint '{checkpoint}' \
         ({} restore name={checkpoint}) before undoing.",
        aft_base::host_tool_names::reply_tool_name("aft_safety")
    )
}

#[cfg(test)]
mod reply_tests {
    #[test]
    fn reply_catalog_undo_warning_preserves_the_checkpoint_name() {
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let safety = if bare { "safety" } else { "aft_safety" };
            assert_eq!(super::external_change_warning("aft_safety"), format!("The file had changed outside AFT; its content was saved as checkpoint 'aft_safety' ({safety} restore name=aft_safety) before undoing."), "{catalog}");
        });
    }
}

/// A stack entry whose mutation has not finished, so what it leaves at the
/// path is not recorded yet.
#[derive(Debug)]
pub(super) struct PendingPostState {
    pub(super) namespace: Option<String>,
    pub(super) session: String,
    key: PathBuf,
    backup_id: String,
    pub(super) op_id: Option<String>,
    /// A request takes its snapshots, writes and finishes on one thread. This
    /// keeps a request that finishes meanwhile on another thread from recording
    /// the content from before the write as this mutation's result.
    owner: ThreadId,
}

impl PendingPostState {
    pub(super) fn new(
        namespace: Option<String>,
        session: &str,
        key: &Path,
        backup_id: String,
        op_id: Option<String>,
    ) -> Self {
        Self {
            namespace,
            session: session.to_string(),
            key: key.to_path_buf(),
            backup_id,
            op_id,
            owner: std::thread::current().id(),
        }
    }

    pub(super) fn is_owned_by_current_thread(&self) -> bool {
        self.owner == std::thread::current().id()
    }
}

thread_local! {
    static EXPECTED: RefCell<Option<PathFingerprint>> = const { RefCell::new(None) };
}

/// Take the first undo snapshot inside `run` for a mutation that will write
/// `content`. The entry is saved already naming that content, so if AFT stops
/// before the mutation finishes, undo still recognises what AFT wrote. The
/// finished mutation replaces it with what is really at the path, for example
/// after a formatter ran.
pub fn with_expected_content<R>(content: &[u8], run: impl FnOnce() -> R) -> R {
    struct Clear;
    impl Drop for Clear {
        fn drop(&mut self) {
            take_expected();
        }
    }
    EXPECTED.with(|slot| *slot.borrow_mut() = Some(PathFingerprint::of_bytes(content)));
    let _clear = Clear;
    run()
}

/// The content announced for the snapshot being saved, if any.
pub(super) fn take_expected() -> Option<PathFingerprint> {
    EXPECTED.with(|slot| slot.borrow_mut().take())
}

#[derive(Clone, Copy)]
pub(super) enum PostStateDurability {
    BestEffort,
    Required,
}

impl BackupStore {
    /// True when undoing `top` would overwrite or delete content that is
    /// neither what AFT left at the path nor what the undo puts back. An entry
    /// with no recorded result (AFT stopped before the mutation finished, or an
    /// older version wrote it) says nothing about whose content is there now,
    /// so anything but the restored state itself counts as someone else's.
    /// A missing path has nothing to lose. `restoring` lists the paths this
    /// undo restores together with `path`.
    pub(super) fn needs_capture_before_undo(
        &self,
        session: &str,
        top: &BackupEntry,
        path: &Path,
        restoring: &[PathBuf],
    ) -> bool {
        // A directory entry holds no content that undo overwrites: a real
        // directory at the path already satisfies it, and anything else there is
        // refused rather than replaced.
        if top.kind == BackupEntryKind::Directory {
            return false;
        }
        // Copied history restores only over the exact content it was copied with,
        // which its guard has already compared with the live path.
        if top.imported_guard.is_some() {
            return false;
        }
        let live = PathFingerprint::of_path(path);
        if live == PathFingerprint::Absent {
            return false;
        }
        // `Other` names no particular content, so it never proves a match.
        let known = live != PathFingerprint::Other;
        if known && top.post_state.as_ref() == Some(&live) {
            return false;
        }
        if top.post_state.is_none() {
            crate::slog_info!(
                "undo: backup {} of {} never recorded what AFT left there",
                top.backup_id,
                path.display()
            );
        }
        !known || live != self.restored_state(session, top, restoring)
    }

    /// The state undoing `entry` puts back. A hard link holds no content of its
    /// own: it gets the backed-up content of its target when this undo restores
    /// the target first, and otherwise whatever the target holds right now.
    fn restored_state(
        &self,
        session: &str,
        entry: &BackupEntry,
        restoring: &[PathBuf],
    ) -> PathFingerprint {
        let Some(target) = &entry.link_to else {
            return PathFingerprint::of_entry(entry);
        };
        if !restoring.contains(target) {
            return PathFingerprint::of_path(target);
        }
        self.entries
            .get(session)
            .and_then(|files| files.get(target)?.last())
            .map_or(PathFingerprint::Other, PathFingerprint::of_entry)
    }

    pub(super) fn pending_post_state_index(
        &self,
        session: &str,
        key: &Path,
        backup_id: &str,
    ) -> Option<usize> {
        let namespace = self.effective_storage_harness();
        self.pending_post_states.iter().position(|pending| {
            pending.namespace == namespace
                && pending.session == session
                && pending.key == key
                && pending.backup_id == backup_id
        })
    }

    /// Stamp every entry this thread snapshotted since its last call with what
    /// its mutation left at the path. Call once a request has finished writing,
    /// on the thread that ran it; the next undo compares the live path against
    /// this to notice changes made outside AFT.
    pub fn record_post_mutation_states(&mut self) {
        // A failed request already spent its cleanup time budget and reported
        // any leftovers. Retry before a later snapshot or undo, not here.
        self.select_resident_namespace();
        let namespace = self.effective_storage_harness();
        let session = super::namespace::active_session();
        let matches = |segment: &Option<String>, candidate: &str| {
            *segment == namespace
                && session
                    .as_deref()
                    .is_none_or(|session| session == candidate)
        };
        let finished: Vec<_> = self
            .pending_post_states
            .extract_if(.., |pending| {
                pending.is_owned_by_current_thread()
                    && matches(&pending.namespace, &pending.session)
            })
            .collect();
        let unfinished: HashSet<_> = self
            .pending_post_states
            .iter()
            .filter(|pending| matches(&pending.namespace, &pending.session))
            .filter_map(|pending| Some((pending.session.as_str(), pending.op_id.as_deref()?)))
            .collect();
        self.operation_paths.retain(|operation, _| {
            !matches(&operation.namespace, &operation.session)
                || unfinished.contains(&(operation.session.as_str(), operation.op_id.as_str()))
        });
        for pending in finished {
            if let Err(error) = self.record_post_mutation_state(&pending, None) {
                crate::slog_warn!(
                    "backup post-mutation state not recorded for {} (session {}, backup {}): {}",
                    pending.key.display(),
                    pending.session,
                    pending.backup_id,
                    error
                );
            }
        }
        // A started request may snapshot after its route's close cleanup ran.
        // Durable stacks are only needed until annotation finishes; releasing
        // them here also covers those late snapshots without retaining a set
        // of every session ID the daemon has ever closed.
        // Keep the verified SQLite mirror baseline: dropping resident metadata
        // does not change the persisted stack or require a full mirror rebuild.
        if self.storage_dir.is_some() {
            self.entries = HashMap::new();
            self.disk_index = HashMap::new();
            self.session_meta = HashMap::new();
        }
    }

    /// Announce that the unfinished step `op_id` saved for `path` is about to
    /// write `content`. Use it before every write to the path after the one the
    /// step was saved for, whose content [`with_expected_content`] announced:
    /// otherwise the step keeps naming the earlier content if AFT stops.
    pub fn expect_content_in_step(
        &mut self,
        session: &str,
        op_id: &str,
        path: &Path,
        content: &[u8],
    ) {
        // Without a matching route, the snapshot was refused as well.
        let Ok(session) = super::namespace::request_session(session) else {
            return;
        };
        let session = &*session;
        self.select_resident_namespace();
        let namespace = self.effective_storage_harness();
        let key = super::canonicalize_key(path);
        let Some(index) = self.pending_post_states.iter().position(|pending| {
            pending.namespace == namespace
                && pending.session == session
                && pending.key == key
                && pending.op_id.as_deref() == Some(op_id)
        }) else {
            return; // Policy skipped the snapshot, so there is no step.
        };
        let pending = self.pending_post_states.remove(index);
        let expected = PathFingerprint::of_bytes(content);
        if let Err(error) = self.record_post_mutation_state(&pending, Some(expected)) {
            crate::slog_warn!(
                "backup expected content not recorded for {} (session {session}, backup {}): {error}",
                key.display(),
                pending.backup_id
            );
        }
        self.pending_post_states.push(pending);
    }

    /// Make undo of the step `op_id` saved for `path` preserve what is at the
    /// path first, or refuse. For a step whose path has since received content
    /// that no backup holds, such as a moved file that is too large for one.
    pub fn preserve_before_undo(&mut self, session: &str, op_id: &str, path: &Path) {
        let Ok(session) = super::namespace::request_session(session) else {
            return;
        };
        let session = &*session;
        self.select_resident_namespace();
        let namespace = self.effective_storage_harness();
        let key = super::canonicalize_key(path);
        let Some(index) = self.pending_post_states.iter().position(|pending| {
            pending.namespace == namespace
                && pending.session == session
                && pending.key == key
                && pending.op_id.as_deref() == Some(op_id)
        }) else {
            return;
        };
        // No longer pending, so the end of the request doesn't record the new
        // content as AFT's own. Undo then finds content it doesn't know.
        let pending = self.pending_post_states.remove(index);
        if let Err(error) = self.record_post_mutation_state(&pending, Some(PathFingerprint::Absent))
        {
            crate::slog_warn!(
                "backup step not marked for {} (session {session}, backup {}): {error}",
                key.display(),
                pending.backup_id
            );
        }
    }

    /// Record what `pending` leaves at its path: `announced` before a write, or
    /// what is really there once the mutation has finished.
    fn record_post_mutation_state(
        &mut self,
        pending: &PendingPostState,
        announced: Option<PathFingerprint>,
    ) -> Result<(), AftError> {
        let (session, key) = (pending.session.as_str(), pending.key.as_path());
        let _disk_lock = self.acquire_stack_disk_lock(session, key)?;
        if !self.memory_stack_matches_disk(session, key) {
            self.ensure_stack_hydrated_locked(session, key)?;
        }
        // The step may be gone if its history was deleted before annotation.
        let missing = |what: &str| AftError::IoError {
            path: key.display().to_string(),
            message: format!("{what} is no longer in the undo history"),
        };
        let Some(mut stack) = self
            .entries
            .get_mut(session)
            .and_then(|files| files.remove(key))
        else {
            return Err(missing("the file"));
        };
        let Some(index) = stack
            .iter()
            .position(|entry| entry.backup_id == pending.backup_id)
        else {
            self.restore_in_memory_stack(session, key, Some(stack));
            return Err(missing("the step"));
        };
        // Only the newest entry's mutation can have produced what is on disk
        // now; an older one ended where the snapshot above it began.
        let state = announced.unwrap_or_else(|| match stack.get(index + 1) {
            Some(next) => PathFingerprint::of_entry(next),
            None => PathFingerprint::of_path(key),
        });
        let before = stack[index].post_state.replace(state);
        let result = self.write_post_states(session, key, &stack, PostStateDurability::BestEffort);
        if result.is_ok() {
            self.mirror_stack_to_db(
                session,
                key,
                &stack,
                DbMirrorPlan::Append {
                    evicted_orders: &[],
                    new_entry: None,
                    restamped: Some(&stack[index]),
                },
            );
        } else {
            stack[index].post_state = before;
        }
        self.restore_in_memory_stack(session, key, Some(stack));
        result
    }

    pub(super) fn post_state_file_is_missing(&self, session: &str, key: &Path) -> bool {
        self.session_dir(session).is_some_and(|dir| {
            let path = dir.join(Self::path_hash(key)).join(FILE_NAME);
            // A present but invalid annotation is not an interrupted write.
            matches!(path.symlink_metadata(), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
        })
    }

    pub(super) fn persist_stack_post_states(
        &self,
        session: &str,
        key: &Path,
        retained: &[BackupEntry],
        durability: PostStateDurability,
    ) -> Result<(), AftError> {
        // Rewriting from retained entries prunes stale sidecar rows.
        let _post_state = latency::time(latency::Part::PostState);
        if let Err(error) = self.write_post_states(session, key, retained, durability) {
            if matches!(durability, PostStateDurability::Required) {
                return Err(error);
            }
            crate::slog_warn!(
                "backup fingerprints not recorded for {}: {error}",
                key.display()
            );
        }
        Ok(())
    }

    pub(super) fn write_post_states(
        &self,
        session: &str,
        key: &Path,
        stack: &[BackupEntry],
        durability: PostStateDurability,
    ) -> Result<(), AftError> {
        let Some(session_dir) = self.session_dir(session) else {
            return Ok(());
        };
        let path = session_dir.join(Self::path_hash(key)).join(FILE_NAME);
        let states: HashMap<_, _> = stack
            .iter()
            .filter_map(|entry| {
                entry
                    .post_state
                    .as_ref()
                    .map(|state| (entry.backup_id.clone(), state.to_meta_string()))
            })
            .collect();
        let write_error = |error: &dyn std::fmt::Display| AftError::IoError {
            path: path.display().to_string(),
            message: error.to_string(),
        };
        let bytes = serde_json::to_vec(&states).map_err(|error| write_error(&error))?;
        // Keep ordinary annotations off the durable metadata path; only a
        // copied stack needs its fingerprint durable before the receipt is done.
        let sync = match durability {
            PostStateDurability::BestEffort => AtomicWriteDurability::None,
            PostStateDurability::Required => AtomicWriteDurability::FileAndDirectory,
        };
        crate::production_storage::refuse_write(&path).map_err(|error| write_error(&error))?;
        atomic_write(&path, &bytes, sync).map_err(|error| write_error(&error))?;
        crate::write_ledger::credit(
            crate::write_ledger::Domain::Backups,
            key.display().to_string(),
            bytes.len() as u64,
            0,
        );
        Ok(())
    }

    /// Save the file at `path` before a write that belongs to no request, such
    /// as a finished background job's. No request's end records what that write
    /// leaves, so call [`Self::finish_background_write`] once it has happened.
    pub fn snapshot_for_background_write(
        &mut self,
        session: &str,
        path: &Path,
        description: &str,
        op_id: &str,
    ) -> Result<Option<String>, AftError> {
        let id = self.snapshot_with_op(session, path, description, Some(op_id))?;
        if let Some(id) = &id {
            let session = &*super::namespace::request_session(session)?;
            let key = super::canonicalize_key(path);
            if let Some(index) = self.pending_post_state_index(session, &key, id) {
                self.pending_post_states.remove(index);
            }
        }
        Ok(id)
    }

    /// Record what the write left at `path`, as a request does for its own.
    pub fn finish_background_write(&mut self, session: &str, path: &Path, backup_id: &str) {
        let key = super::canonicalize_key(path);
        let recorded = super::namespace::request_session(session).and_then(|session| {
            self.select_resident_namespace();
            let pending = PendingPostState::new(
                self.effective_storage_harness(),
                &session,
                &key,
                backup_id.to_owned(),
                None,
            );
            self.record_post_mutation_state(&pending, None)
        });
        if let Err(error) = recorded {
            crate::slog_warn!(
                "backup post-mutation state not recorded for {}: {error}",
                key.display()
            );
        }
    }
}
