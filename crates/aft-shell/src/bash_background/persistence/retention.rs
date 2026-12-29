//! Supply live shell and task-layout facts to database retention.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use crate::db::bash_tasks::{self, RetentionHooks, TerminalPruneCandidate, TerminalRowsPrune};
use crate::db::compression_events::{self, RetentionGuard, RetentionSweepOutcome, RetentionTick};
use crate::db::DbMutex;
use crate::db::TrackedConnection;

use super::{resolve_task_layout, session_tasks_dir, uninitialized_layout_is_recent};
use crate::bash_background::BgTaskRegistry;

const LAYOUT_CREATION_GRACE: Duration = Duration::from_secs(5 * 60);

pub(crate) const HOOKS: RetentionHooks = RetentionHooks {
    write_order_is_live: crate::bash_background::registry::task_db_write_order_is_live,
    process_alive: crate::bash_background::process::is_recorded_process_alive,
    layout_is_gone: task_layout_is_gone,
};

fn guard(registries: Option<&[BgTaskRegistry]>) -> RetentionGuard {
    RetentionGuard {
        hooks: HOOKS,
        has_active_watch: registries.map(|registries| {
            let registries = registries.to_vec();
            Arc::new(move |task_id: &str| {
                registries
                    .iter()
                    .any(|registry| registry.active_watch_count(task_id) > 0)
            }) as Arc<dyn Fn(&str) -> bool + Send + Sync>
        }),
    }
}

/// Remove acknowledged terminal rows only after the retention age has passed
/// and the task layout is absent. The filesystem check uses the same lookup and
/// initialization grace as persisted-task garbage collection, so a task being
/// created concurrently is not mistaken for a missing task.
pub fn prune_terminal_rows(
    conn: &rusqlite::Connection,
    now_ms: i64,
    limit: usize,
) -> rusqlite::Result<TerminalRowsPrune> {
    bash_tasks::prune_terminal_rows(conn, now_ms, limit, HOOKS)
}

pub fn prune_retention_tick(
    conn: &mut TrackedConnection,
    now_ms: i64,
) -> rusqlite::Result<RetentionTick> {
    compression_events::prune_retention_tick(conn, now_ms, HOOKS)
}

/// Drain a retention backlog through independently committed, bounded transactions.
/// Contention between batches stops the sweep so interactive work always wins the mutex.
pub fn prune_retention_sweep(
    db: &Arc<DbMutex>,
    now_ms: i64,
    registries: Option<&[BgTaskRegistry]>,
) -> Result<RetentionSweepOutcome, String> {
    compression_events::prune_retention_sweep(db, now_ms, &guard(registries))
}

/// Schedule bounded retention away from the daemon and standalone request loops.
/// A process can have only one sweep in flight and attempts at most once a
/// minute, or a few seconds after a sweep skipped for lack of the mutex.
pub fn maybe_spawn_retention(
    db: Option<Arc<DbMutex>>,
    registries: impl FnOnce() -> Option<Vec<BgTaskRegistry>>,
) {
    compression_events::maybe_spawn_retention(db, || guard(registries().as_deref()));
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn prune_retention_sweep_observed(
    db: &Arc<DbMutex>,
    now_ms: i64,
    registries: Option<&[BgTaskRegistry]>,
    observe: impl FnMut(compression_events::RetentionCountPhase, usize),
) -> Result<RetentionSweepOutcome, String> {
    compression_events::prune_retention_sweep_observed(db, now_ms, &guard(registries), observe)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn prune_retention_once_observed(
    db: &Arc<DbMutex>,
    now_ms: i64,
    registries: Option<&[BgTaskRegistry]>,
    observe: impl FnOnce(),
) -> Result<Option<compression_events::RetentionPass>, String> {
    compression_events::prune_retention_once_observed(db, now_ms, &guard(registries), observe)
}

fn task_layout_is_gone(storage_root: Option<&Path>, candidate: &TerminalPruneCandidate) -> bool {
    let session_dir = candidate_session_dir(candidate).or_else(|| {
        storage_root.map(|storage_root| session_tasks_dir(storage_root, &candidate.session_id))
    });
    let Some(session_dir) = session_dir else {
        return false;
    };
    let task_id = &candidate.task_id;
    let directory_layout = session_dir.join(task_id);
    let flat_layout = session_dir.join(format!("{task_id}.json"));
    match resolve_task_layout(&session_dir, task_id) {
        Ok(_) => false,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if !directory_layout.exists() && !flat_layout.exists() {
                return true;
            }
            !uninitialized_layout_is_recent(&session_dir, task_id, LAYOUT_CREATION_GRACE)
                .unwrap_or(true)
        }
        // Releases before the 64-bit random suffix used eight hexadecimal
        // digits. Current layout validation intentionally rejects those IDs,
        // so retain any surviving legacy artifact and prune only full absence.
        Err(error) if error.kind() == ErrorKind::InvalidInput && is_legacy_task_id(task_id) => {
            !directory_layout.exists()
                && !flat_layout.exists()
                && !candidate
                    .stdout_path
                    .iter()
                    .chain(&candidate.stderr_path)
                    .any(|path| Path::new(path).exists())
        }
        Err(_) => false,
    }
}

fn candidate_session_dir(candidate: &TerminalPruneCandidate) -> Option<PathBuf> {
    candidate
        .stdout_path
        .iter()
        .chain(&candidate.stderr_path)
        .find_map(|path| {
            let path = Path::new(path);
            let parent = path.parent()?;
            let file_name = path.file_name()?.to_str()?;
            if file_name.starts_with(&format!("{}.", candidate.task_id)) {
                return Some(parent.to_path_buf());
            }
            let task_dir = parent.parent()?;
            (task_dir.file_name()?.to_str()? == candidate.task_id)
                .then(|| task_dir.parent().map(Path::to_path_buf))
                .flatten()
        })
}

fn is_legacy_task_id(task_id: &str) -> bool {
    task_id.strip_prefix("bash-").is_some_and(|suffix| {
        suffix.len() == 8 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_retention_advances_past_a_full_batch_of_preserved_layouts_and_wraps() {
        use super::super::{
            create_task_layout, session_tasks_dir, write_task_at, PersistedTask, TaskPaths,
        };
        use crate::bash_background::BgTaskStatus;
        let storage = tempfile::tempdir().unwrap();
        let db = std::sync::Arc::new(DbMutex::new(
            crate::db::open(&storage.path().join("aft.db")).unwrap(),
        ));
        let now = super::super::unix_millis();
        let batch = compression_events::BASH_TASK_STEADY_STATE_ROWS;
        let mut kept = Vec::new();
        for i in 0..batch + 3 {
            let id = format!("bash-{i:016x}");
            let session = if i < batch { "kept" } else { "absent" };
            let paths = TaskPaths::directory(session_tasks_dir(storage.path(), session), &id);
            let mut record = PersistedTask::starting(
                id.clone(),
                session.into(),
                "true".into(),
                storage.path().into(),
                None,
                None,
                false,
                true,
            );
            record.mark_terminal(BgTaskStatus::Completed, Some(0), None);
            record.completion_delivered = true;
            // Every row ties on completion time, so moving to the next page
            // must also use the row's position within that time.
            record.started_at = now - 10 * 86_400_000;
            record.finished_at = Some(record.started_at + 1);
            if i < batch {
                let layout = create_task_layout(storage.path(), session, &id).unwrap();
                write_task_at(&layout, &record).unwrap();
                kept.push(layout.paths.dir);
            }
            let row = record.to_bash_task_row("opencode", &paths).unwrap();
            bash_tasks::upsert_bash_task(&db.lock().unwrap(), &row).unwrap();
        }
        let sweep = |minute| {
            let outcome =
                prune_retention_sweep(&db, now as i64 + minute * 60_000_i64, Some(&[])).unwrap();
            let compression_events::RetentionSweepOutcome::Completed(sweep) = outcome else {
                panic!("skipped sweep")
            };
            sweep
        };
        let first = sweep(0);
        assert_eq!(first.initial_eligible_rows, batch + 3);
        assert_eq!(first.passes, 2);
        assert_eq!(first.bash_tasks_removed, 3);
        assert_eq!(first.remaining_eligible_rows, Some(batch));
        assert!(kept.iter().all(|path| path.is_dir()));

        std::fs::remove_dir_all(&kept[0]).unwrap();
        let second = sweep(1);
        assert_eq!(second.bash_tasks_removed, 1);
        assert_eq!(second.remaining_eligible_rows, Some(batch - 1));
    }
}
