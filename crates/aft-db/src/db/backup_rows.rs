//! Removes `backups` rows of sessions whose backup folder is gone.
//!
//! A session's rows only mirror its folder, so they are useless once the
//! folder is gone. Whether it is gone is decided per session by the caller,
//! never per row: a row without a `backup_path` (the file did not exist before
//! the edit) is valid while the folder is there.
//!
//! A row's id is never used again, and a row is only written once its
//! session's folder exists. So the ids are read first and the folder is
//! checked after that: if the folder is gone, those rows are of the folder
//! that went, even when the session starts again right then and writes new
//! ones.
//!
//! Rows are found on a separate read-only connection. The shared connection is
//! held only to delete a few rows at a time, because every tool call needs it.

use super::{DbMutex, MaintenanceWriteError, TrackedConnection};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::time::{Duration, Instant};

/// Rows read ahead for deletion.
const PAGE: i64 = 500;
/// Rows deleted in one hold of the shared connection, which also ends after
/// [`STEP_TIME`]: each row leaves the table and five indexes, whose pages may
/// have to come from the disk first.
const STEP: usize = 50;
const STEP_TIME: Duration = Duration::from_millis(10);
/// How long one step waits for the shared connection and the write lock.
const STEP_WAIT: Duration = Duration::from_secs(1);
/// `host_state` key holding the position and counts of an unfinished pass.
/// Absent means the next run starts a new pass.
const PROGRESS_KEY: &str = "aft.backup_rows.stale_sessions";

/// What one run may do before it leaves the rest to the next run.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    pub sessions: usize,
    pub rows: usize,
    pub time: Duration,
}

/// How one session's removal ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Removal {
    /// The session has no rows left.
    Done { rows: usize },
    /// The folder is there again (or nobody can tell): the other rows stay.
    Kept { rows: usize },
    /// Out of time, or the database was busy. The other rows can go later.
    Unfinished { rows: usize },
}

/// How a run over all sessions ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Run {
    Unfinished,
    Finished(Totals),
}

/// What one whole pass over all sessions with rows did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Totals {
    pub sessions_examined: u64,
    pub sessions_removed: u64,
    pub rows_removed: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Progress {
    /// Harness and session id of the last session handled.
    after: Option<(String, String)>,
    totals: Totals,
}

/// Delete the rows of one session whose folder is gone. `is_gone` is asked
/// again before every step.
pub fn remove_session(
    db: &DbMutex,
    harness: &str,
    session: &str,
    time: Duration,
    is_gone: impl Fn() -> bool,
) -> Result<Removal, String> {
    let Some(reader) = open_reader(db)? else {
        return Ok(Removal::Unfinished { rows: 0 });
    };
    let deadline = Instant::now() + time;
    remove_rows(
        db,
        &reader,
        harness,
        session,
        usize::MAX,
        deadline,
        &is_gone,
    )
}

/// Go on with the pass over all sessions that have rows, and delete the rows
/// of those whose folder `is_gone(harness, session)`. The position and counts
/// are saved, so a pass goes on after a restart. A finished pass is logged in
/// one line.
pub fn sweep(
    db: &DbMutex,
    now_ms: i64,
    limits: Limits,
    is_gone: impl Fn(&str, &str) -> bool,
) -> Result<Run, String> {
    let deadline = Instant::now() + limits.time;
    let Some(reader) = open_reader(db)? else {
        return Ok(Run::Unfinished);
    };
    let saved = progress(&reader).map_err(|error| error.to_string())?;
    let mut now = saved.clone();
    let mut rows_left = limits.rows;
    let mut finished = false;
    for _ in 0..limits.sessions {
        if Instant::now() >= deadline || rows_left == 0 {
            break;
        }
        let next = next_session(&reader, now.after.as_ref()).map_err(|error| error.to_string())?;
        let Some((harness, session)) = next else {
            finished = true;
            break;
        };
        if is_gone(&harness, &session) {
            let removal = remove_rows(
                db,
                &reader,
                &harness,
                &session,
                rows_left,
                deadline,
                &|| is_gone(&harness, &session),
            )?;
            let (Removal::Done { rows } | Removal::Kept { rows } | Removal::Unfinished { rows }) =
                removal;
            rows_left -= rows.min(rows_left);
            now.totals.rows_removed += rows as u64;
            match removal {
                Removal::Done { .. } => now.totals.sessions_removed += 1,
                Removal::Kept { .. } => {}
                // The next run finds the session's other rows again.
                Removal::Unfinished { .. } => break,
            }
        }
        now.totals.sessions_examined += 1;
        now.after = Some((harness, session));
    }
    drop(reader);
    let next = if finished {
        Progress::default()
    } else {
        now.clone()
    };
    if next != saved {
        // Losing the position only repeats work, so a busy database is no
        // failure. A finished pass must be recorded, or it would run again.
        if step(db, |conn| save_progress(conn, &next, now_ms))?.is_none() {
            return Ok(Run::Unfinished);
        }
    }
    if !finished {
        return Ok(Run::Unfinished);
    }
    let totals = now.totals;
    let line = format!(
        "backup history rows pass: sessions examined={} removed={} remaining={} rows_removed={}",
        totals.sessions_examined,
        totals.sessions_removed,
        totals
            .sessions_examined
            .saturating_sub(totals.sessions_removed),
        totals.rows_removed
    );
    if totals.rows_removed > 0 {
        crate::slog_info!("{line}");
    } else {
        crate::slog_debug!("{line}");
    }
    Ok(Run::Finished(totals))
}

/// `None` when the database is busy or has no file to open again.
fn open_reader(db: &DbMutex) -> Result<Option<TrackedConnection>, String> {
    let path = step(db, |conn| {
        Ok(conn
            .path()
            .filter(|path| !path.is_empty())
            .map(std::path::PathBuf::from))
    })?
    .flatten();
    path.map(|path| super::open_readonly(&path).map_err(|error| error.to_string()))
        .transpose()
}

/// One hold of the shared connection; `None` when it was busy too long.
fn step<T>(
    db: &DbMutex,
    work: impl FnMut(&mut TrackedConnection) -> rusqlite::Result<T>,
) -> Result<Option<T>, String> {
    let wait = super::maintenance_busy_budget(STEP_WAIT);
    let result = match super::patient_maintenance_write(db, wait, work) {
        Ok(value) => Ok(Some(value)),
        Err(MaintenanceWriteError::MutexHeld | MaintenanceWriteError::Busy(_)) => Ok(None),
        Err(MaintenanceWriteError::Poisoned) => Err("database mutex poisoned".to_string()),
        Err(MaintenanceWriteError::Failed(error)) => Err(error.to_string()),
    };
    // The mutex isn't fair: without a pause this thread could take it again
    // before a waiting tool call wakes up.
    std::thread::sleep(super::MAINTENANCE_STEP_PAUSE);
    result
}

fn remove_rows(
    db: &DbMutex,
    reader: &Connection,
    harness: &str,
    session: &str,
    limit: usize,
    deadline: Instant,
    is_gone: &dyn Fn() -> bool,
) -> Result<Removal, String> {
    let mut rows = 0;
    loop {
        let ids = row_ids(reader, harness, session).map_err(|error| error.to_string())?;
        if ids.is_empty() {
            return Ok(Removal::Done { rows });
        }
        let mut left = ids.as_slice();
        while !left.is_empty() {
            if rows >= limit || Instant::now() >= deadline {
                return Ok(Removal::Unfinished { rows });
            }
            if !is_gone() {
                return Ok(Removal::Kept { rows });
            }
            let chunk = &left[..left.len().min(STEP)];
            let Some(deleted) = step(db, |conn| delete_step(conn, harness, session, chunk))? else {
                return Ok(Removal::Unfinished { rows });
            };
            rows += deleted;
            left = &left[deleted..];
        }
    }
}

/// Delete rows from the start of `ids` until [`STEP_TIME`] is over, at least
/// one. Returns how many of them are gone.
fn delete_step(
    conn: &Connection,
    harness: &str,
    session: &str,
    ids: &[i64],
) -> rusqlite::Result<usize> {
    let started = Instant::now();
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut handled = 0;
    {
        let mut delete = tx.prepare_cached(
            "DELETE FROM backups WHERE id = ?1 AND harness = ?2 AND session_id = ?3",
        )?;
        for id in ids {
            delete.execute(params![id, harness, session])?;
            handled += 1;
            if started.elapsed() >= STEP_TIME {
                break;
            }
        }
    }
    tx.commit()?;
    Ok(handled)
}

fn row_ids(conn: &Connection, harness: &str, session: &str) -> rusqlite::Result<Vec<i64>> {
    conn.prepare_cached(
        "SELECT id FROM backups INDEXED BY idx_backups_session_path
         WHERE harness = ?1 AND session_id = ?2 LIMIT ?3",
    )?
    .query_map(params![harness, session, PAGE], |row| row.get(0))?
    .collect()
}

/// The first session after `after` in index order. Each call is one index
/// seek, however many rows the skipped session has.
fn next_session(
    conn: &Connection,
    after: Option<&(String, String)>,
) -> rusqlite::Result<Option<(String, String)>> {
    let (harness, session) =
        after.map_or(("", ""), |(harness, session)| (harness.as_str(), session));
    conn.prepare_cached(
        "SELECT harness, session_id FROM backups INDEXED BY idx_backups_session_path
         WHERE (harness, session_id) > (?1, ?2)
         ORDER BY harness, session_id LIMIT 1",
    )?
    .query_row(params![harness, session], |row| {
        Ok((row.get(0)?, row.get(1)?))
    })
    .optional()
}

/// An unreadable value starts a new pass, which is always safe.
fn progress(conn: &Connection) -> rusqlite::Result<Progress> {
    Ok(super::state::get_host_state(conn, PROGRESS_KEY)?
        .and_then(|value| serde_json::from_str(&value).ok())
        .unwrap_or_default())
}

fn save_progress(conn: &Connection, progress: &Progress, now_ms: i64) -> rusqlite::Result<()> {
    if *progress == Progress::default() {
        conn.execute("DELETE FROM host_state WHERE key = ?1", [PROGRESS_KEY])?;
        return Ok(());
    }
    let value = serde_json::to_string(progress)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    super::state::set_host_state(conn, PROGRESS_KEY, &value, now_ms)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::backups::{insert_backup, BackupRow};
    use std::path::Path;

    const LIMITS: Limits = Limits {
        sessions: 1_000,
        rows: 100_000,
        time: Duration::from_secs(60),
    };

    fn database(dir: &Path) -> DbMutex {
        DbMutex::new(crate::db::open(&dir.join("aft.db")).unwrap())
    }

    fn add(db: &DbMutex, harness: &str, session: &str, rows: u128) {
        let conn = db.lock().unwrap();
        let tx = conn.unchecked_transaction().unwrap();
        for order in 0..rows {
            insert_backup(
                &tx,
                &BackupRow {
                    backup_id: format!("backup-{order}"),
                    harness: harness.into(),
                    session_id: session.into(),
                    project_key: "project".into(),
                    op_id: Some("op".into()),
                    order,
                    file_path: "/project/file".into(),
                    path_hash: "hash".into(),
                    // Every other row is of a file that did not exist before.
                    backup_path: (order % 2 == 0).then(|| "bak".into()),
                    kind: "write".into(),
                    description: String::new(),
                    created_at: 0,
                    is_tombstone: order % 2 == 1,
                    restore_meta: None,
                },
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    fn rows(db: &DbMutex) -> Vec<(String, String, i64)> {
        db.lock()
            .unwrap()
            .prepare(
                "SELECT harness, session_id, COUNT(*) FROM backups
                 GROUP BY harness, session_id ORDER BY harness, session_id",
            )
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap()
    }

    fn row(harness: &str, session: &str, count: i64) -> (String, String, i64) {
        (harness.into(), session.into(), count)
    }

    #[test]
    fn a_pass_spreads_over_runs_survives_a_restart_and_reports_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut db = database(dir.path());
        add(&db, "opencode", "gone-a", 120);
        add(&db, "opencode", "gone-b", 30);
        add(&db, "opencode", "kept", 7);
        add(&db, "pi", "gone-a", 5);
        let is_gone = |_: &str, session: &str| session.starts_with("gone");
        let limits = Limits {
            sessions: 2,
            rows: 60,
            ..LIMITS
        };
        let mut runs = 0;
        let (totals, lines) = crate::logging::capture_log_lines(|| loop {
            runs += 1;
            assert!(runs < 20);
            if let Run::Finished(totals) = sweep(&db, 1, limits, is_gone).unwrap() {
                break totals;
            }
            // Every run is a new process.
            db = database(dir.path());
        });
        assert!(runs > 3, "{runs}");
        assert_eq!(
            totals,
            Totals {
                sessions_examined: 4,
                sessions_removed: 3,
                rows_removed: 155
            }
        );
        assert_eq!(rows(&db), [row("opencode", "kept", 7)]);
        let reports: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("backup history rows pass"))
            .collect();
        assert_eq!(reports.len(), 1, "{lines:?}");
        assert!(
            reports[0].contains("examined=4 removed=3 remaining=1 rows_removed=155"),
            "{reports:?}"
        );
        // The next pass starts over and has nothing left to do.
        assert_eq!(
            sweep(&db, 1, LIMITS, is_gone).unwrap(),
            Run::Finished(Totals {
                sessions_examined: 1,
                ..Totals::default()
            })
        );
    }

    #[test]
    fn a_session_that_starts_again_keeps_its_new_rows() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        add(&db, "opencode", "back", 3);
        let asked = std::cell::Cell::new(0);
        let removal = remove_session(&db, "opencode", "back", LIMITS.time, || {
            asked.set(asked.get() + 1);
            if asked.get() == 1 {
                // The check found the folder gone; the session starts again
                // before the old rows are deleted.
                add(&db, "opencode", "back", 4);
                return true;
            }
            false
        })
        .unwrap();
        assert_eq!(removal, Removal::Kept { rows: 3 });
        assert_eq!(rows(&db), [row("opencode", "back", 4)]);
    }

    #[test]
    fn rows_are_found_beside_the_shared_connection_and_deleted_in_short_holds() {
        use crate::db::connection_mutex::test_support::record_holds;
        let dir = tempfile::tempdir().unwrap();
        let db = database(dir.path());
        add(&db, "opencode", "gone", 2 * STEP as u128 + 1);
        let (run, holds) = record_holds(|| {
            sweep(&db, 1, LIMITS, |_, _| {
                assert!(!db.is_held(), "the folder was checked with the lock held");
                true
            })
            .unwrap()
        });
        assert!(matches!(run, Run::Finished(_)));
        assert!(rows(&db).is_empty());
        // One hold for the path and at least one per step. A slow disk can end
        // a step early, which only adds holds.
        assert!(holds.len() >= 4, "{holds:?}");
        for hold in &holds {
            // Begin, commit, two busy-wait settings and one delete per row.
            assert!(hold.sql.statements <= STEP as u64 + 4, "{hold:?}");
        }
    }

    #[test]
    fn finding_sessions_and_rows_uses_only_the_session_index() {
        use crate::db::bash_tasks::query_plan_tests::{explain, record};
        let dir = tempfile::tempdir().unwrap();
        let mut conn = database(dir.path()).into_inner().unwrap();
        let after = Some(("opencode".to_string(), "session".to_string()));
        let ((), statements) = record(&mut conn, |conn| {
            next_session(conn, after.as_ref()).unwrap();
            row_ids(conn, "opencode", "session").unwrap();
        });
        assert_eq!(statements.len(), 2);
        for statement in &statements {
            let plan = explain(&conn, &statement.sql);
            assert!(
                plan.contains("SEARCH backups USING COVERING INDEX idx_backups_session_path")
                    && !plan.contains("TEMP B-TREE"),
                "{plan}"
            );
        }
    }
}
