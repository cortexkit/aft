//! When each scope ended, so old scope-end tombstones can be pruned.
//!
//! A tombstone (`access_scopes.ended=1`) keeps a late bind or catalog from
//! reviving an ended epoch, and keeps `head_policy_scope` from falling back
//! to an older live epoch. Both risks last only a short time after the end,
//! but `access_scopes` records no end time, and adding a column would change
//! its table format. This optional side table holds the time instead. Older
//! AFT database readers ignore it, so installing it changes neither the
//! schema version nor the minimum supported reader version; a build without
//! it leaves its new tombstones without an end time, and they get the time
//! this build first sees them.

use super::access_grants::ScopeKey;
use rusqlite::{params, Connection, Transaction, TransactionBehavior};

/// How long a tombstone outlives its end before it may be pruned.
pub const RETENTION_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
/// Tombstones stamped or pruned per maintenance pass, so one pass holds the
/// write lock briefly however large the backlog is.
const BATCH: i64 = 256;

pub(super) fn install(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS access_scope_ends (
             owner TEXT NOT NULL, scope_ref TEXT NOT NULL, epoch TEXT NOT NULL,
             ended_at_ms INTEGER NOT NULL,
             PRIMARY KEY (owner, scope_ref, epoch)
         );
         CREATE INDEX IF NOT EXISTS idx_access_scope_ends_at ON access_scope_ends (ended_at_ms);
         -- Finding tombstones without an end time must not read every live
         -- scope's stored configuration. `ended` is a key column only so
         -- the index covers these lookups.
         CREATE INDEX IF NOT EXISTS idx_access_scopes_tombstones
             ON access_scopes (owner, scope_ref, epoch, ended) WHERE ended!=0;",
    )
}

/// Record when a confirmed scope end happened. A repeated end of the same
/// epoch keeps the first time.
pub(crate) fn record(conn: &Connection, key: &ScopeKey, now_ms: i64) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms) VALUES (?1,?2,?3,?4)",
        params![key.owner, key.scope_ref, key.epoch.to_string(), now_ms],
    )?;
    Ok(())
}

/// A tombstone may go once its end is older than the retention window and a
/// newer epoch of the same scope reference exists, so the newest epoch's
/// tombstone always stays as the revival guard. It also stays while an older
/// epoch of the reference is still live: without it, `head_policy_scope`
/// could resolve a request between the two epochs to that older live epoch.
/// `s` is the tombstone row.
const PRUNABLE: &str = "s.ended!=0
    AND EXISTS (SELECT 1 FROM access_scopes AS n WHERE n.owner=s.owner AND n.scope_ref=s.scope_ref
        AND (length(n.epoch)>length(s.epoch) OR (length(n.epoch)=length(s.epoch) AND n.epoch>s.epoch)))
    AND NOT EXISTS (SELECT 1 FROM access_scopes AS o WHERE o.owner=s.owner AND o.scope_ref=s.scope_ref
        AND o.ended=0
        AND (length(o.epoch)<length(s.epoch) OR (length(o.epoch)=length(s.epoch) AND o.epoch<s.epoch)))";

/// One bounded maintenance pass: give up to [`BATCH`] tombstones without an
/// end time the current time as first seen, then delete up to [`BATCH`]
/// prunable tombstones with their end-time rows. Returns how many tombstones
/// were deleted. Both steps read first and take the write lock only when
/// there is work, because most passes have none.
pub fn sweep(conn: &Connection, now_ms: i64) -> rusqlite::Result<usize> {
    let unstamped: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM access_scopes AS s WHERE s.ended!=0 AND NOT EXISTS (
             SELECT 1 FROM access_scope_ends AS e
             WHERE e.owner=s.owner AND e.scope_ref=s.scope_ref AND e.epoch=s.epoch))",
        [],
        |row| row.get(0),
    )?;
    if unstamped {
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT OR IGNORE INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms)
             SELECT s.owner,s.scope_ref,s.epoch,?1 FROM access_scopes AS s
             WHERE s.ended!=0 AND NOT EXISTS (
                 SELECT 1 FROM access_scope_ends AS e
                 WHERE e.owner=s.owner AND e.scope_ref=s.scope_ref AND e.epoch=s.epoch)
             LIMIT ?2",
            params![now_ms, BATCH],
        )?;
        tx.commit()?;
    }

    let cutoff = now_ms.saturating_sub(RETENTION_MS);
    let candidates = format!(
        "SELECT s.owner,s.scope_ref,s.epoch FROM access_scope_ends AS e
         JOIN access_scopes AS s ON s.owner=e.owner AND s.scope_ref=e.scope_ref AND s.epoch=e.epoch
         WHERE e.ended_at_ms<=?1 AND {PRUNABLE}
         ORDER BY e.ended_at_ms LIMIT ?2"
    );
    let due: bool = conn.query_row(
        &format!("SELECT EXISTS ({candidates})"),
        params![cutoff, 1],
        |row| row.get(0),
    )?;
    if !due {
        return Ok(0);
    }
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    // Choose the batch again under the write lock: a scope registered or
    // ended since the read above can change which tombstones may go.
    let keys = tx
        .prepare(&candidates)?
        .query_map(params![cutoff, BATCH], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (owner, scope_ref, epoch) in &keys {
        tx.execute(
            "DELETE FROM access_scopes WHERE owner=?1 AND scope_ref=?2 AND epoch=?3 AND ended!=0",
            params![owner, scope_ref, epoch],
        )?;
        tx.execute(
            "DELETE FROM access_scope_ends WHERE owner=?1 AND scope_ref=?2 AND epoch=?3",
            params![owner, scope_ref, epoch],
        )?;
    }
    tx.commit()?;
    Ok(keys.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::db::access_grants::{end_scope_grants, register_scope};

    fn key(scope_ref: &str, epoch: u64) -> ScopeKey {
        ScopeKey {
            owner: "owner".into(),
            scope_ref: scope_ref.into(),
            epoch,
        }
    }

    fn scopes(conn: &Connection) -> Vec<(String, String, bool, Option<i64>)> {
        conn.prepare(
            "SELECT s.scope_ref,s.epoch,s.ended!=0,e.ended_at_ms FROM access_scopes AS s
             LEFT JOIN access_scope_ends AS e USING (owner,scope_ref,epoch)
             ORDER BY s.scope_ref,s.epoch",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    fn row(
        scope_ref: &str,
        epoch: &str,
        ended: bool,
        at: Option<i64>,
    ) -> (String, String, bool, Option<i64>) {
        (scope_ref.into(), epoch.into(), ended, at)
    }

    #[test]
    fn scope_end_records_its_time_once() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        register_scope(&conn, &key("w", 1), None, &Config::default()).unwrap();
        end_scope_grants(&conn, &key("w", 1)).unwrap();
        let first: i64 = conn
            .query_row("SELECT ended_at_ms FROM access_scope_ends", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(first > 0);
        // A repeated end of the same epoch (one per actor root) keeps the time.
        conn.execute("UPDATE access_scope_ends SET ended_at_ms=5", [])
            .unwrap();
        end_scope_grants(&conn, &key("w", 1)).unwrap();
        assert_eq!(scopes(&conn), [row("w", "1", true, Some(5))]);
    }

    #[test]
    fn tombstone_pruning_keeps_the_newest_epoch_and_recent_ends() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        let config = Config::default();
        let end_at = |key: &ScopeKey, at: i64| {
            register_scope(&conn, key, None, &config).unwrap();
            end_scope_grants(&conn, key).unwrap();
            conn.execute(
                "UPDATE access_scope_ends SET ended_at_ms=?4 WHERE owner=?1 AND scope_ref=?2 AND epoch=?3",
                params![key.owner, key.scope_ref, key.epoch.to_string(), at],
            )
            .unwrap();
        };
        // Two old ends of one reference: only the older epoch may go.
        end_at(&key("old", 9), 0);
        end_at(&key("old", 10), 0);
        // A recent end below a newer epoch stays for the retention window.
        end_at(&key("recent", 1), RETENTION_MS);
        register_scope(&conn, &key("recent", 2), None, &config).unwrap();
        // An old end above a still-live older epoch stays as that epoch's fence.
        register_scope(&conn, &key("fence", 1), None, &config).unwrap();
        end_at(&key("fence", 2), 0);
        register_scope(&conn, &key("fence", 3), None, &config).unwrap();
        // A tombstone another build wrote without an end time.
        conn.execute(
            "INSERT INTO access_scopes(owner,scope_ref,epoch,config,ended) VALUES ('owner','unstamped','1','{}',1),('owner','unstamped','2','{}',0)",
            [],
        )
        .unwrap();

        let now = RETENTION_MS + 1;
        assert_eq!(sweep(&conn, now).unwrap(), 1);
        assert_eq!(
            scopes(&conn),
            [
                row("fence", "1", false, None),
                row("fence", "2", true, Some(0)),
                row("fence", "3", false, None),
                row("old", "10", true, Some(0)),
                row("recent", "1", true, Some(RETENTION_MS)),
                row("recent", "2", false, None),
                row("unstamped", "1", true, Some(now)),
                row("unstamped", "2", false, None),
            ]
        );
        // The pruned epoch's end-time row went with it.
        let ends: i64 = conn
            .query_row("SELECT COUNT(*) FROM access_scope_ends", [], |r| r.get(0))
            .unwrap();
        assert_eq!(ends, 4);
        // Nothing else is due until the retention window passes again.
        assert_eq!(sweep(&conn, now).unwrap(), 0);
        assert_eq!(sweep(&conn, now + RETENTION_MS).unwrap(), 2);
        let left: Vec<_> = scopes(&conn)
            .into_iter()
            .filter(|(_, _, ended, _)| *ended)
            .map(|(scope_ref, epoch, ..)| format!("{scope_ref}:{epoch}"))
            .collect();
        assert_eq!(left, ["fence:2", "old:10"]);
    }

    #[test]
    fn tombstone_lookups_search_instead_of_reading_scope_configurations() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        let plan = crate::db::bash_tasks::query_plan_tests::explain(
            &conn,
            "SELECT s.owner,s.scope_ref,s.epoch FROM access_scopes AS s WHERE s.ended!=0 AND NOT EXISTS (
                 SELECT 1 FROM access_scope_ends AS e
                 WHERE e.owner=s.owner AND e.scope_ref=s.scope_ref AND e.epoch=s.epoch)",
        );
        assert!(
            plan.contains("USING COVERING INDEX idx_access_scopes_tombstones"),
            "{plan}"
        );
    }
}
