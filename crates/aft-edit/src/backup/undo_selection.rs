//! Select and revalidate the newest operation in the active history namespace.

use super::*;

impl BackupStore {
    /// Restore every top-of-stack backup entry belonging to the most recent
    /// operation in this session.
    pub fn restore_last_operation(&mut self, session: &str) -> Result<RestoredOperation, AftError> {
        self.restore_last_operation_preserving(session, &mut refuse_external_change)
    }

    /// Like [`Self::restore_last_operation`]; files that changed outside AFT
    /// are first handed to `save_external` together, so one checkpoint holds
    /// all of them before any is overwritten.
    pub fn restore_last_operation_preserving(
        &mut self,
        session: &str,
        save_external: &mut ExternalChangeSaver<'_>,
    ) -> Result<RestoredOperation, AftError> {
        match self.restore_last_in_namespace(session, save_external) {
            Err(AftError::NoUndoHistory { .. }) if namespace::request_legacy().is_some() => {
                let legacy = namespace::request_legacy().expect("legacy request");
                namespace::with_legacy_saver(&legacy, save_external, |session, save| {
                    self.restore_last_in_namespace(session, save)
                })
            }
            result => result,
        }
    }

    fn restore_last_in_namespace(
        &mut self,
        session: &str,
        save_external: &mut ExternalChangeSaver<'_>,
    ) -> Result<RestoredOperation, AftError> {
        let session = &*request_session(session)?;
        self.run_restore_maintenance()?;
        let (disk_locks, plan) = self.select_last_operation_locked(session)?;
        let restored = self.apply_planned_operation_locked(session, &plan, save_external);
        drop(disk_locks);
        restored
    }

    /// Choose what an operation undo would restore right now, without
    /// restoring anything. The stack locks are held only while choosing and
    /// are released before this returns, so the caller can authorize the plan
    /// (which may wait for a person) without blocking other edits or undos.
    pub fn plan_last_operation(&mut self, session: &str) -> Result<OperationPlan, AftError> {
        let primary = self.plan_in_namespace(session);
        if matches!(primary, Err(AftError::NoUndoHistory { .. })) {
            if let Some(legacy) = namespace::request_legacy() {
                return namespace::with_legacy(&legacy, |session| self.plan_in_namespace(session));
            }
        }
        primary
    }

    fn plan_in_namespace(&mut self, session: &str) -> Result<OperationPlan, AftError> {
        let session = &*request_session(session)?;
        self.run_restore_maintenance()?;
        let (disk_locks, plan) = self.select_last_operation_locked(session)?;
        drop(disk_locks);
        Ok(plan)
    }

    /// Restore the operation `plan` describes, if it is still exactly what an
    /// operation undo would restore: the same operation, keys, stack tops and
    /// removed directories. Returns `Ok(None)`, having restored nothing, when
    /// anything changed since the plan was made; the caller must authorize
    /// the new plan before trying again.
    pub fn restore_planned_operation(
        &mut self,
        session: &str,
        plan: &OperationPlan,
        save_external: &mut ExternalChangeSaver<'_>,
    ) -> Result<Option<RestoredOperation>, AftError> {
        match self.restore_plan_in_namespace(session, plan, save_external) {
            Err(AftError::NoUndoHistory { .. }) => {
                if let Some(legacy) = namespace::request_legacy() {
                    if plan.namespace.as_deref() != Some(&legacy.segment)
                        || plan.session != legacy.session
                    {
                        return Ok(None);
                    }
                    return namespace::with_legacy_saver(
                        &legacy,
                        save_external,
                        |session, save| self.restore_plan_in_namespace(session, plan, save),
                    );
                }
                Err(AftError::NoUndoHistory {
                    path: "operation".to_string(),
                })
            }
            result => result,
        }
    }

    fn restore_plan_in_namespace(
        &mut self,
        session: &str,
        plan: &OperationPlan,
        save_external: &mut ExternalChangeSaver<'_>,
    ) -> Result<Option<RestoredOperation>, AftError> {
        let session = &*request_session(session)?;
        self.select_resident_namespace();
        let (disk_locks, current) = self.select_last_operation_locked(session)?;
        if current != *plan {
            drop(disk_locks);
            return Ok(None);
        }
        let restored = self.apply_planned_operation_locked(session, &current, save_external);
        drop(disk_locks);
        restored.map(Some)
    }

    /// Lock the stacks of the newest operation and describe what undoing it
    /// would touch. The returned guards keep those stacks locked.
    fn select_last_operation_locked(
        &mut self,
        session: &str,
    ) -> Result<(Vec<crate::fs_lock::LockGuard>, OperationPlan), AftError> {
        let mut candidate_keys = self.restore_operation_candidate_keys(session)?;
        if candidate_keys.is_empty() {
            self.load_latest_operation_from_db_or_log(session);
            candidate_keys = self.restore_operation_candidate_keys(session)?;
        }

        for attempt in 0..MAX_RESTORE_OPERATION_LOCK_RETRIES {
            if candidate_keys.is_empty() {
                return Err(AftError::NoUndoHistory {
                    path: "operation".to_string(),
                });
            }

            run_restore_before_lock_hook_for_tests(session, attempt);

            let disk_locks = self.acquire_stack_disk_locks(session, &candidate_keys)?;
            let locked_keys: HashSet<PathBuf> = candidate_keys.iter().cloned().collect();
            let current_keys = self.restore_operation_candidate_keys(session)?;
            let current_key_set: HashSet<PathBuf> = current_keys.iter().cloned().collect();
            if !current_key_set.is_subset(&locked_keys) {
                drop(disk_locks);
                candidate_keys.extend(current_key_set);
                candidate_keys.sort();
                candidate_keys.dedup();
                continue;
            }

            for key in &current_keys {
                self.load_from_disk_if_needed_locked(session, key)?;
            }

            if !self.has_in_memory_entries(session) {
                self.load_latest_operation_from_db_or_log(session);
            }

            let Some(op_id) = self.latest_operation_id_from_memory(session) else {
                return Err(AftError::NoUndoHistory {
                    path: "operation".to_string(),
                });
            };

            let mut keys = self.operation_keys_for_top_op(session, &op_id);
            if keys.is_empty() {
                return Err(AftError::NoUndoHistory {
                    path: "operation".to_string(),
                });
            }
            if !keys.iter().all(|key| locked_keys.contains(key)) {
                drop(disk_locks);
                candidate_keys.extend(keys);
                candidate_keys.sort();
                candidate_keys.dedup();
                continue;
            }

            keys.sort();
            let mut touched = keys.clone();
            let mut tops = Vec::with_capacity(keys.len());
            for key in &keys {
                if let Some(entry) = self
                    .entries
                    .get(session)
                    .and_then(|files| files.get(key))
                    .and_then(|stack| stack.last())
                {
                    tops.push(entry.backup_id.clone());
                    if entry.kind == BackupEntryKind::Tombstone {
                        touched.extend(entry.created_dirs.iter().cloned());
                    }
                }
            }
            return Ok((
                disk_locks,
                OperationPlan {
                    op_id,
                    keys,
                    tops,
                    touched,
                    namespace: self.effective_storage_harness(),
                    session: session.to_owned(),
                },
            ));
        }

        Err(AftError::IoError {
            path: "operation".to_string(),
            message: "backup stack changing under concurrent activity; retry".to_string(),
        })
    }
}
