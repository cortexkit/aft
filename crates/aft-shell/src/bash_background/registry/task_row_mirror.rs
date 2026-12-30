use super::super::store_writes::{self, Ticket};
use super::*;

impl BgTaskRegistry {
    /// Queue the write with the pool's read lock held, so a concurrent attach
    /// either drains this ticket or installs its handle before we look.
    pub(super) fn queue_task_row_until_db_attaches(&self, task_id: &str, mut ticket: Ticket) {
        let Ok(mut awaiting) = self.inner.db_writes_awaiting_pool.lock() else {
            ticket.failed("awaiting_pool_mutex_poisoned");
            return;
        };
        // Release tickets for evicted tasks as the queue grows. A caller may
        // already hold the task map, so don't wait for its lock here.
        if awaiting.len() >= 1024 && awaiting.len().is_power_of_two() {
            if let Ok(tasks) = self.inner.tasks.try_lock() {
                awaiting.retain(|id, ticket| {
                    let held = tasks.holds(id);
                    if !held {
                        ticket.on_drop("evicted_while_awaiting_pool");
                    }
                    held
                });
            }
        }
        ticket.on_drop("registry_dropped_before_pool_attach");
        if let Some(old) = awaiting.insert(task_id.to_string(), ticket) {
            old.superseded();
        }
        if !self.inner.db_detached_logged.swap(true, Ordering::SeqCst) {
            crate::slog_info!(
                "aft.db is not attached to this registry yet; bash_task rows (first: {task_id}) are written when it attaches"
            );
        }
    }

    pub(crate) fn dual_write_task(&self, paths: &TaskPaths, metadata: &PersistedTask) {
        self.dual_write_task_tracked(paths, metadata, self.task_row_ticket(paths, metadata));
    }

    /// Write the row of a task whose process doesn't exist yet. If that meets a
    /// damaged part of aft.db, the command would run without its record there,
    /// so end the task like one whose process couldn't start.
    pub(in crate::bash_background) fn record_start(
        &self,
        metadata: &mut PersistedTask,
        paths: &TaskPaths,
        canonical_project_root: &Path,
    ) -> Result<(), RegistryError> {
        let met = crate::db::damage::met_here();
        self.dual_write_task(paths, metadata);
        if crate::db::damage::met_here() == met {
            return Ok(());
        }
        let error = crate::db::damage::PART_REFUSAL.to_owned();
        if super::super::spawn_receipt_committed() {
            metadata.notify_on_completion = true;
            metadata.mark_terminal(BgTaskStatus::Failed, None, Some(error.clone()));
            let _ = self.persist_task(paths, metadata);
            self.register_failed_local_launch(metadata, paths, canonical_project_root.into());
        } else {
            let _ = delete_task_bundle(paths);
        }
        Err(error.into())
    }

    pub(super) fn task_row_ticket(
        &self,
        paths: &TaskPaths,
        metadata: &PersistedTask,
    ) -> Option<Ticket> {
        let fallback = self.fallback_db_harness();
        if fallback.is_none() && self.inner.db_pool.read().is_ok_and(|pool| pool.is_none()) {
            // A task can name its spawn harness even in a library registry
            // with no database. Only configured registries can wait for attach.
            return None;
        }
        let harness = metadata.harness.as_deref().or(fallback.as_deref());
        let storage = task_row_storage(paths, harness)?;
        Some(Ticket::new(
            storage,
            &metadata.task_id,
            metadata.lifecycle_scope(),
        ))
    }

    pub(super) fn task_row_mirrored(&self, paths: &TaskPaths, harness: &str, task_id: &str) {
        if let Some(storage) = task_row_storage(paths, Some(harness)) {
            store_writes::mirrored(storage, task_id);
        }
    }

    pub(super) fn dual_write_task_tracked(
        &self,
        paths: &TaskPaths,
        metadata: &PersistedTask,
        ticket: Option<Ticket>,
    ) {
        super::super::shell_metadata::facts_changed();
        let failed = |ticket: Option<Ticket>, reason| {
            if let Some(ticket) = ticket {
                ticket.failed(reason);
            }
        };
        let pool = {
            let Ok(slot) = self.inner.db_pool.read() else {
                failed(ticket, "db_pool_lock_poisoned");
                return;
            };
            let Some(pool) = slot.clone() else {
                if let Some(ticket) = ticket {
                    if self.fallback_db_harness().is_some() {
                        self.queue_task_row_until_db_attaches(&metadata.task_id, ticket);
                    } else {
                        // This registry had a pool when the ticket was taken.
                        ticket.failed("db_pool_detached_without_fallback_harness");
                    }
                }
                return;
            };
            pool
        };
        let fallback = self.fallback_db_harness();
        let Some(harness) = metadata.harness.as_deref().or(fallback.as_deref()) else {
            failed(ticket, "db_harness_not_configured");
            return;
        };
        let Ok(row) = metadata.to_bash_task_row(harness, paths) else {
            failed(ticket, "task_row_encoding_failed");
            return;
        };
        let Ok(conn) = pool.lock() else {
            failed(ticket, "db_connection_mutex_poisoned");
            return;
        };
        // The first durable task write and its ledger link must commit
        // together. Recovery must never infer a task from a reusable call key.
        let persisted = (|| -> rusqlite::Result<()> {
            let tx = conn.unchecked_transaction()?;
            crate::db::bash_tasks::upsert_bash_task(&tx, &row)?;
            if let Some(key) = LEDGER_SPAWN.with(|slot| slot.borrow().clone()) {
                if metadata.call_key.as_ref().is_some_and(|task_key| {
                    !task_key.minted
                        && task_key.requester == key.carrier
                        && task_key.key == key.call_key
                }) {
                    crate::db::call_ledger::link_task(&tx, &key, &metadata.task_id)?;
                }
            }
            tx.commit()
        })();
        if persisted.is_err() {
            failed(ticket, "task_row_transaction_failed");
        } else {
            if Self::response_status_is_terminal(Some(&row.status)) {
                if let Err(error) = crate::db::sandbox_escape_records::finish_task(
                    &conn,
                    &metadata.task_id,
                    &row.status,
                    row.exit_code,
                ) {
                    crate::slog_warn!("sandbox escape task outcome recording failed: {error}");
                }
            }
            if let Some(ticket) = ticket {
                ticket.written();
            } else {
                self.task_row_mirrored(paths, harness, &metadata.task_id);
            }
            if let Ok(mut awaiting) = self.inner.db_writes_awaiting_pool.lock() {
                if let Some(ticket) = awaiting.remove(&metadata.task_id) {
                    ticket.superseded();
                }
            }
        }
        drop(conn);
        if persisted.is_ok()
            && metadata.is_terminal()
            && metadata.status != BgTaskStatus::FateUnknown
            && !metadata
                .remote
                .as_ref()
                .is_some_and(|remote| remote.cancel_pending)
        {
            crate::db::gh_speech::revoke_finished_task(&pool, &row);
        }
        self.settle_recovered_call(metadata, paths, row);
    }
}

fn task_row_storage<'a>(paths: &'a TaskPaths, harness: Option<&str>) -> Option<&'a Path> {
    let root = paths.session_dir.parent()?.parent()?;
    let segment = harness
        .and_then(|harness| harness.parse::<Harness>().ok())
        .map(|harness| harness.storage_segment());
    Some(
        if segment.is_some_and(|segment| root.file_name() == Some(std::ffi::OsStr::new(&segment))) {
            root.parent().unwrap_or(root)
        } else {
            root
        },
    )
}
