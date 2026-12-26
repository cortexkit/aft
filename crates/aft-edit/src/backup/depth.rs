//! How many undo steps are kept for a file, and when the oldest ones go.
//!
//! A step is saved before its operation writes, and the operation can still be
//! refused or rolled back. Until it has ended, its step pushes nothing out, so
//! a refused change costs no older step. The stack is then longer than the
//! limit for that time. A step whose operation never ended, because AFT
//! stopped, stays until the next operation on that file ends.

use super::*;

#[cfg(test)]
#[path = "depth_tests.rs"]
mod tests;

impl BackupStore {
    /// How many of the oldest steps in `stack` are over the limit. Steps whose
    /// operation is still running don't count, and one of them at the bottom
    /// keeps what is above it. `ended` names a step whose operation has ended
    /// although it is still listed as running.
    pub(super) fn steps_over_limit(
        &self,
        session: &str,
        key: &Path,
        stack: &[BackupEntry],
        ended: Option<&str>,
    ) -> usize {
        let limit = self.policy.max_depth;
        if limit == 0 {
            return stack.len();
        }
        let running = |entry: &BackupEntry| {
            ended != Some(entry.backup_id.as_str())
                && self
                    .pending_post_state_index(session, key, &entry.backup_id)
                    .is_some()
        };
        let done = stack.iter().filter(|entry| !running(entry)).count();
        let oldest_running = stack.iter().position(running).unwrap_or(stack.len());
        done.saturating_sub(limit).min(oldest_running)
    }

    /// How many of the oldest steps go when `entry` is added to `stack`. The new
    /// step itself pushes nothing out, because its operation can still be
    /// refused. But if the step below it belongs to another operation of the
    /// same request (`same_request`), that operation ends here.
    pub(super) fn steps_over_limit_before(
        &self,
        session: &str,
        key: &Path,
        stack: &[BackupEntry],
        entry: &BackupEntry,
        same_request: bool,
    ) -> usize {
        let ended = stack
            .last()
            .filter(|last| same_request && (last.op_id.is_none() || last.op_id != entry.op_id))
            .map(|last| last.backup_id.as_str());
        if ended.is_none() && self.policy.max_depth > 0 {
            return 0;
        }
        self.steps_over_limit(session, key, stack, ended)
    }

    /// Drop the `over` oldest steps of `stack`, from disk too, now that the
    /// operation of the step `finished` has ended. The caller holds the stack's
    /// disk lock. If the disk refuses, the steps stay until a later operation.
    pub(super) fn drop_oldest_steps_locked(
        &mut self,
        session: &str,
        key: &Path,
        mut stack: Vec<BackupEntry>,
        over: usize,
        finished: &str,
    ) -> Result<(), AftError> {
        let mut dropped = stack.drain(..over).collect::<Vec<_>>();
        let orders = dropped.iter().map(|entry| entry.order).collect::<Vec<_>>();
        let result = self.write_appended_snapshot_to_disk_locked(
            session,
            key,
            &stack,
            &orders,
            None,
            stack.iter().find(|entry| entry.backup_id == finished),
        );
        if result.is_err() {
            // The database didn't learn the result of `finished` either.
            self.set_db_mirror_synced(session, key, false);
            dropped.append(&mut stack);
            stack = dropped;
        }
        self.restore_in_memory_stack(session, key, Some(stack));
        result
    }
}

pub(super) fn trim_stack_to_depth(stack: &mut Vec<BackupEntry>, max_depth: usize) {
    let overflow = stack.len().saturating_sub(max_depth);
    drop(stack.drain(..overflow));
}
