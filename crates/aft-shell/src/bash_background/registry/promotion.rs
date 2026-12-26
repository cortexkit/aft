use super::*;
use crate::db::call_ledger as ledger;

impl BgTaskRegistry {
    /// Transfer delivery from the held call to the task. Real completion and
    /// withdrawal use the same ledger transaction boundary as the release.
    pub fn release_held_bash(
        &self,
        session_id: &str,
        key: &ledger::Key,
        scope: &ledger::ScopeIdentity,
        target: &ledger::HeldReleaseTarget,
        frame: &ledger::RecordedFrame,
        source: Option<&[u8]>,
    ) -> Result<bool, String> {
        let ledger::HeldReleaseTarget::Bash { task_id, .. } = target else {
            return Ok(false);
        };
        let task_id = task_id.as_str();
        let task = self
            .task_for_session(task_id, session_id)
            .ok_or("held bash task is unavailable")?;
        let (harness, pool) = self
            .db_harness_and_pool_for_task(&task)
            .ok_or("held bash task has no durable notice state")?;
        let before_release = {
            let _admission = self
                .inner
                .background_admission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let mut db = DeferredDbWrites::new(self, &task);
            with_task_db_fence(session_id, task_id, || {
                {
                    let conn = pool.lock().map_err(|_| "db mutex poisoned".to_owned())?;
                    let released =
                        ledger::release_held(&conn, key, scope, target, frame, source, |tx| {
                            let changed = crate::db::bash_tasks::record_task_write(
                                tx.execute(
                                    "UPDATE bash_tasks SET completion_delivered = 0,
                                    metadata = json_set(metadata,
                                        '$.notify_on_completion', json('true'),
                                        '$.completion_delivered', json('false'))
                                 WHERE harness = ?1 AND session_id = ?2 AND task_id = ?3",
                                    rusqlite::params![harness, session_id, task_id],
                                ),
                                task_id,
                            )?;
                            if changed == 1 {
                                Ok(())
                            } else {
                                Err(rusqlite::Error::QueryReturnedNoRows)
                            }
                        })
                        .map_err(|e| e.to_string())?;
                    if !released {
                        return Ok(None);
                    }
                }
                #[cfg(feature = "test-hooks")]
                crate::bash_background::held_release_hooks::after_ledger_commit(task_id);
                // The ledger and task row have already committed. Update the
                // runtime and disk while the fence excludes older snapshots.
                let mut state = task
                    .lock_state()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let mut updated = state.metadata.clone();
                updated.notify_on_completion = true;
                updated.completion_delivered = false;
                if let Err(error) = self.persist_task_locked(&task, &updated, &mut db) {
                    crate::slog_warn!(
                        "held bash release task={task_id} metadata checkpoint failed: {error}"
                    );
                    let mut writes = task.db_write_order.lock_json_writes();
                    *writes += 1;
                    db.capture(&updated);
                }
                let before = std::mem::replace(&mut state.metadata, updated);
                task.holds_background_slot.store(true, Ordering::SeqCst);
                task.promote_local_capture_command();
                Ok::<_, String>(Some(before))
            })?
        };
        match before_release {
            Some(before) if before.status.is_terminal() => {
                if let Err(error) = self.publish_promoted_terminal(&task, &before) {
                    crate::slog_warn!(
                        "held bash release task={task_id} completion publication failed: {error}"
                    );
                }
            }
            Some(_) => crate::gh_shim_ticket::promote_speech_task(session_id, task_id),
            None => return Ok(false),
        }
        Ok(true)
    }

    pub fn promote(&self, task_id: &str, session_id: &str) -> Result<bool, String> {
        self.promote_typed(task_id, session_id)
            .map_err(|error| error.to_string())
    }

    /// Hands a foreground task to the background, where it owes its session a
    /// completion notice. A task whose failure was already written as the
    /// launch reply owes none, also when the promotion comes after that write.
    pub fn promote_typed(&self, task_id: &str, session_id: &str) -> Result<bool, RegistryError> {
        let task = self
            .task_for_session(task_id, session_id)
            .ok_or_else(|| RegistryError::TaskNotFound(task_id.into()))?;
        // A promoted foreground command now runs in the background, so it
        // holds a slot from here on, even when every slot was already taken:
        // it is already running, and refusing or killing it would lose its
        // work (see `TaskSlot::Foreground`).
        let before_promote = {
            // Order the slot claim with background admission. A launch that
            // checks capacity after promotion must count this task, even if
            // persisting the promotion temporarily stalls.
            let _admission = self
                .inner
                .background_admission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            #[cfg(test)]
            if let Some((arrived, release)) =
                self.inner.before_promotion_commit.lock().unwrap().take()
            {
                arrived.send(()).unwrap();
                release
                    .recv_timeout(Duration::from_secs(30))
                    .expect("promotion commit test controller");
            }
            let mut db = DeferredDbWrites::new(self, &task);
            with_task_db_fence(session_id, task_id, || {
                // Foreground tasks start delivered because their reply carries
                // the result. Promotion creates a new notification obligation;
                // only this explicit transition may lower the durable bit.
                let failure_written = task
                    .lock_state()
                    .is_ok_and(|state| state.launch_failure_written);
                let row = (!failure_written)
                    .then(|| self.db_harness_and_pool_for_task(&task))
                    .flatten();
                if let Some((harness, pool)) = row {
                    let conn = pool.lock().map_err(|_| "db mutex poisoned".to_string())?;
                    crate::db::bash_tasks::record_task_write(
                        conn.execute(
                            "UPDATE bash_tasks SET completion_delivered = 0
                         WHERE harness = ?1 AND session_id = ?2 AND task_id = ?3",
                            rusqlite::params![harness, session_id, task_id],
                        ),
                        task_id,
                    )
                    .map_err(|e| format!("failed to reset promoted task delivery: {e}"))?;
                }
                // SQLite is unlocked before taking task state. Keep the fence
                // through persistence of the promoted state so an older
                // foreground snapshot queued in the meantime cannot overwrite it.
                let mut state = task
                    .lock_state()
                    .map_err(|_| "background task lock poisoned".to_string())?;
                let mut updated = state.metadata.clone();
                updated.notify_on_completion = true;
                // Read again under the lock that saves the promotion: the
                // reply can be written after the check above.
                updated.completion_delivered =
                    state.launch_failure_written && !updated.has_unsettled_awaited_work();
                self.persist_task_locked(&task, &updated, &mut db)
                    .map_err(|e| format!("failed to promote background task: {e}"))?;
                let before = std::mem::replace(&mut state.metadata, updated);
                task.holds_background_slot.store(true, Ordering::SeqCst);
                task.promote_local_capture_command();
                Ok::<_, String>(before)
            })?
        };
        if before_promote.status.is_terminal() {
            self.publish_promoted_terminal(&task, &before_promote)?;
        } else {
            crate::gh_shim_ticket::promote_speech_task(session_id, task_id);
        }
        Ok(true)
    }
}

pub(super) fn reconcile_completion(metadata: &mut PersistedTask, row: &BashTaskRow) -> bool {
    let snapshot = serde_json::from_str::<serde_json::Value>(&row.metadata).ok();
    if !metadata.notify_on_completion
        && snapshot
            .as_ref()
            .is_some_and(|value| value["notify_on_completion"] == true)
    {
        // A release can commit the new notice obligation before the task's
        // disk checkpoint. The foreground "delivered" bit did not ack it.
        metadata.notify_on_completion = true;
        metadata.completion_delivered = row.completion_delivered;
    } else {
        metadata.completion_delivered |= row.completion_delivered;
    }
    row.completion_delivered && snapshot.is_some_and(|value| value["completion_delivered"] == false)
}
