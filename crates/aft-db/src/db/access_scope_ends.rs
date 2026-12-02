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
/// End-time rows one maintenance pass examines for pruning. Most expired
/// tombstones can never be pruned (see [`PRUNABLE`]), so a search that ran
/// until it found a prunable one would read all of them on every pass, while
/// holding the connection mutex. Instead each pass examines the next rows
/// after a saved cursor and the next pass continues from there.
const SCAN: i64 = 2_000;
/// `host_state` key holding the prune scan's position in
/// `idx_access_scope_ends_at`, as `ended_at_ms:rowid` of the last row
/// examined. Absent means the next pass starts from the oldest end.
const PRUNE_CURSOR_KEY: &str = "aft.access_scope_ends.prune_cursor";
/// Tombstones one maintenance pass examines for a missing end time. Every
/// confirmed end records its time, so in steady state no tombstone lacks
/// one, and a search for one would read every tombstone on every pass to
/// prove that. Only tombstones written by a build without this table lack a
/// time, so a slow cycle over them in bounded windows is enough.
const STAMP_SCAN: i64 = 2_000;
/// `host_state` key holding the stamping scan's position in
/// `idx_access_scopes_tombstones`, as the JSON array `[owner, scope_ref,
/// epoch]` of the last tombstone examined. Absent means the next pass starts
/// from the first tombstone.
const STAMP_CURSOR_KEY: &str = "aft.access_scope_ends.stamp_cursor";

pub(super) fn install(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS access_scope_ends (
             owner TEXT NOT NULL, scope_ref TEXT NOT NULL, epoch TEXT NOT NULL,
             ended_at_ms INTEGER NOT NULL,
             PRIMARY KEY (owner, scope_ref, epoch)
         );
         CREATE INDEX IF NOT EXISTS idx_access_scope_ends_at ON access_scope_ends (ended_at_ms);
         CREATE TABLE IF NOT EXISTS access_scope_pruned_through (
             owner TEXT NOT NULL, scope_ref TEXT NOT NULL, epoch TEXT NOT NULL,
             PRIMARY KEY (owner, scope_ref)
         ) WITHOUT ROWID;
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
/// newer epoch of the same scope reference exists. It stays while an older
/// epoch of the reference is still live: without it, `head_policy_scope`
/// could resolve a request between the two epochs to that older live epoch.
/// `s` is the tombstone row.
///
/// The newest epoch's tombstone is kept however old it is. This preserves
/// the ended row for builds that do not read the pruning high-water mark.
const PRUNABLE: &str = "s.ended!=0
    AND EXISTS (SELECT 1 FROM access_scopes AS n WHERE n.owner=s.owner AND n.scope_ref=s.scope_ref
        AND (length(n.epoch)>length(s.epoch) OR (length(n.epoch)=length(s.epoch) AND n.epoch>s.epoch)))
    AND NOT EXISTS (SELECT 1 FROM access_scopes AS o WHERE o.owner=s.owner AND o.scope_ref=s.scope_ref
        AND o.ended=0
        AND (length(o.epoch)<length(s.epoch) OR (length(o.epoch)=length(s.epoch) AND o.epoch<s.epoch)))";

/// One bounded maintenance pass: examine up to [`STAMP_SCAN`] tombstones
/// from where the previous pass stopped and give up to [`BATCH`] of those
/// without an end time the current time as first seen, then examine up to
/// [`SCAN`] expired end times from where the previous pass stopped and
/// delete up to [`BATCH`] of their tombstones that may go, with their
/// end-time rows and any paired tombstones under the retired owner. Returns
/// how many tombstones were deleted. Each step takes the write lock only to
/// write rows or to move its saved position.
pub fn sweep(conn: &Connection, now_ms: i64) -> rusqlite::Result<usize> {
    stamp(conn, now_ms)?;
    Ok(prune(conn, now_ms)?.pruned)
}

/// One tombstone's key, as stored: owner, scope reference, epoch text.
type TombstoneKey = (String, String, String);

/// What one stamping step did. Only the tests read it.
#[derive(Debug, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
struct Stamped {
    /// Tombstones given an end time.
    stamped: usize,
    /// Tombstones read to find them, at most [`STAMP_SCAN`].
    examined: usize,
}

/// Examine the next [`STAMP_SCAN`] tombstones after the saved cursor, in
/// `idx_access_scopes_tombstones` order, give up to [`BATCH`] of those
/// without an end time the current time, and save where to continue. Past
/// the last tombstone, the next pass starts again from the first.
fn stamp(conn: &Connection, now_ms: i64) -> rusqlite::Result<Stamped> {
    let start = stamp_cursor(conn)?;
    // The partial index holds only tombstones and covers this query, so the
    // window reads neither live scopes nor any stored configuration.
    let window_sql = |range: &str, limit: &str| {
        format!(
            "SELECT s.owner, s.scope_ref, s.epoch, NOT EXISTS (
                 SELECT 1 FROM access_scope_ends AS e
                 WHERE e.owner=s.owner AND e.scope_ref=s.scope_ref AND e.epoch=s.epoch)
             FROM access_scopes AS s INDEXED BY idx_access_scopes_tombstones
             WHERE s.ended!=0 {range}
             ORDER BY s.owner, s.scope_ref, s.epoch LIMIT {limit}"
        )
    };
    let row = |row: &rusqlite::Row<'_>| {
        Ok((
            (
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ),
            row.get::<_, bool>(3)?,
        ))
    };
    let window = match &start {
        Some((owner, scope_ref, epoch)) => conn
            .prepare(&window_sql(
                "AND (s.owner, s.scope_ref, s.epoch) > (?1, ?2, ?3)",
                "?4",
            ))?
            .query_map(params![owner, scope_ref, epoch, STAMP_SCAN], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
        None => conn
            .prepare(&window_sql("", "?1"))?
            .query_map(params![STAMP_SCAN], row)?
            .collect::<rusqlite::Result<Vec<_>>>()?,
    };
    let examined = window.len();
    let mut due = Vec::new();
    let mut next = (examined as i64 == STAMP_SCAN)
        .then(|| window.last().map(|(key, _)| key.clone()))
        .flatten();
    for (key, unstamped) in &window {
        if *unstamped {
            due.push(key);
            if due.len() as i64 == BATCH {
                // Continue right after the last tombstone this pass handles.
                next = Some(key.clone());
                break;
            }
        }
    }
    if due.is_empty() && next == start {
        return Ok(Stamped {
            stamped: 0,
            examined,
        });
    }

    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut stamped = 0;
    for (owner, scope_ref, epoch) in due {
        stamped += tx.execute(
            "INSERT OR IGNORE INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms)
             SELECT owner,scope_ref,epoch,?4 FROM access_scopes
             WHERE owner=?1 AND scope_ref=?2 AND epoch=?3 AND ended!=0",
            params![owner, scope_ref, epoch, now_ms],
        )?;
    }
    match &next {
        Some(key) => {
            let value = serde_json::to_string(key)
                .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
            super::state::set_host_state(&tx, STAMP_CURSOR_KEY, &value, now_ms)?;
        }
        None => {
            tx.execute("DELETE FROM host_state WHERE key=?1", [STAMP_CURSOR_KEY])?;
        }
    }
    tx.commit()?;
    Ok(Stamped { stamped, examined })
}

/// The saved stamping scan position, or `None` to start from the first
/// tombstone. An unreadable value also starts over, which is always safe.
fn stamp_cursor(conn: &Connection) -> rusqlite::Result<Option<TombstoneKey>> {
    Ok(super::state::get_host_state(conn, STAMP_CURSOR_KEY)?
        .and_then(|value| serde_json::from_str(&value).ok()))
}

/// What one prune step did.
#[derive(Debug, PartialEq, Eq)]
struct Pruned {
    /// Tombstones deleted.
    pruned: usize,
    /// End-time rows read to find them, at most [`SCAN`].
    examined: usize,
}

/// Examine the next [`SCAN`] expired end-time rows after the saved cursor,
/// delete up to [`BATCH`] of their tombstones that may go, and save where to
/// continue. Past the newest expired end, the next pass starts again from
/// the oldest. Takes the write lock only to delete or to move the cursor.
fn prune(conn: &Connection, now_ms: i64) -> rusqlite::Result<Pruned> {
    let cutoff = now_ms.saturating_sub(RETENTION_MS);
    let start = prune_cursor(conn)?;
    // Continue after the cursor in index order: first the rest of the
    // cursor's own end time, then later end times. Each query's conditions
    // on `e` are an index range, so SQLite reads no end-time row it does not
    // return, and `PRUNABLE` is only selected, never filtered on. A single
    // row-value comparison would be shorter, but SQLite does not always
    // turn one that includes the rowid into an index range.
    let window_sql = |range: &str| {
        format!(
            "SELECT e.ended_at_ms, e.rowid, e.owner, e.scope_ref, e.epoch, EXISTS (
                 SELECT 1 FROM access_scopes AS s
                 WHERE s.owner=e.owner AND s.scope_ref=e.scope_ref AND s.epoch=e.epoch
                 AND {PRUNABLE})
             FROM access_scope_ends AS e INDEXED BY idx_access_scope_ends_at
             WHERE {range} ORDER BY e.ended_at_ms, e.rowid LIMIT ?3"
        )
    };
    let read = |range: &str, from: i64, to: i64, limit: i64| {
        conn.prepare(&window_sql(range))?
            .query_map(params![from, to, limit], |row| {
                Ok((
                    (row.get::<_, i64>(0)?, row.get::<_, i64>(1)?),
                    (
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, String>(4)?,
                    ),
                    row.get::<_, bool>(5)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()
    };
    let mut window = match start {
        Some((at, rowid)) if at <= cutoff => {
            read("e.ended_at_ms=?1 AND e.rowid>?2", at, rowid, SCAN)?
        }
        _ => Vec::new(),
    };
    let after_at = start.map_or(i64::MIN, |(at, _)| at);
    let rest = SCAN - window.len() as i64;
    if rest > 0 {
        window.extend(read(
            "e.ended_at_ms>?1 AND e.ended_at_ms<=?2",
            after_at,
            cutoff,
            rest,
        )?);
    }
    let examined = window.len();
    let mut due = Vec::new();
    let mut next = (examined as i64 == SCAN)
        .then(|| window.last().map(|(at, ..)| *at))
        .flatten();
    for (at, key, prunable) in &window {
        if *prunable {
            due.push(key);
            if due.len() as i64 == BATCH {
                // Continue right after the last tombstone this pass handles.
                next = Some(*at);
                break;
            }
        }
    }
    if due.is_empty() && next == start {
        return Ok(Pruned {
            pruned: 0,
            examined,
        });
    }

    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
    let mut pruned = 0;
    let (retired_owner, current_owner) = super::access_grants::prefrontal_owner_keys();
    for (owner, scope_ref, epoch) in due {
        // Check again under the write lock: a scope registered or ended
        // since the read above can change whether this tombstone may go.
        let deleted = tx.execute(
            &format!(
                "DELETE FROM access_scopes WHERE rowid IN (
                     SELECT s.rowid FROM access_scopes AS s
                     WHERE s.owner=?1 AND s.scope_ref=?2 AND s.epoch=?3 AND {PRUNABLE})"
            ),
            params![owner, scope_ref, epoch],
        )?;
        if deleted == 0 {
            continue;
        }
        finish_prune(&tx, owner, scope_ref, epoch)?;
        pruned += deleted;

        // The owner move kept a retired copy for rollback. Remove that copy
        // too, so the next writable open does not see another tombstone to move.
        if *owner == current_owner {
            let deleted = tx.execute(
                "DELETE FROM access_scopes WHERE owner=?1 AND scope_ref=?2 AND epoch=?3 AND ended!=0",
                params![retired_owner, scope_ref, epoch],
            )?;
            if deleted > 0 {
                finish_prune(&tx, retired_owner, scope_ref, epoch)?;
                pruned += deleted;
            }
        }
    }
    match next {
        Some((at, rowid)) => {
            super::state::set_host_state(&tx, PRUNE_CURSOR_KEY, &format!("{at}:{rowid}"), now_ms)?
        }
        None => {
            tx.execute("DELETE FROM host_state WHERE key=?1", [PRUNE_CURSOR_KEY])?;
        }
    }
    tx.commit()?;
    Ok(Pruned { pruned, examined })
}

fn finish_prune(
    tx: &Transaction<'_>,
    owner: &str,
    scope_ref: &str,
    epoch: &str,
) -> rusqlite::Result<()> {
    // Epochs are canonical decimal u64 strings. Compare length first
    // so ordering is numeric without SQLite's signed integer limit.
    tx.execute(
        "INSERT INTO access_scope_pruned_through(owner,scope_ref,epoch) VALUES (?1,?2,?3)
         ON CONFLICT(owner,scope_ref) DO UPDATE SET epoch=excluded.epoch
         WHERE (length(excluded.epoch),excluded.epoch) >
               (length(access_scope_pruned_through.epoch),access_scope_pruned_through.epoch)",
        params![owner, scope_ref, epoch],
    )?;
    tx.execute(
        "DELETE FROM access_scope_ends WHERE owner=?1 AND scope_ref=?2 AND epoch=?3",
        params![owner, scope_ref, epoch],
    )?;
    Ok(())
}

/// The saved prune scan position, or `None` to start from the oldest end. An
/// unreadable value also starts over, which is always safe.
fn prune_cursor(conn: &Connection) -> rusqlite::Result<Option<(i64, i64)>> {
    Ok(
        super::state::get_host_state(conn, PRUNE_CURSOR_KEY)?.and_then(|value| {
            let (at, rowid) = value.split_once(':')?;
            Some((at.parse().ok()?, rowid.parse().ok()?))
        }),
    )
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
    fn pruned_scope_epochs_cannot_be_registered_again() {
        use crate::db::access_grants::{resolve_scope, scope_config, scope_ended};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = crate::db::open(&path).unwrap();
        let config = Config::default();
        for epoch in [9, 10, 11] {
            register_scope(&conn, &key("w", epoch), None, &config).unwrap();
            end_scope_grants(&conn, &key("w", epoch)).unwrap();
        }
        // Prune 10 before 9: processing the lower epoch must not lower the fence.
        conn.execute(
            "UPDATE access_scope_ends SET ended_at_ms=CASE epoch WHEN '10' THEN 0 ELSE 1 END",
            [],
        )
        .unwrap();
        assert_eq!(sweep(&conn, RETENTION_MS + 2).unwrap(), 2);
        assert_eq!(scopes(&conn), [row("w", "11", true, Some(1))]);
        drop(conn);

        let conn = crate::db::open(&path).unwrap();
        for epoch in [10, 9, 8] {
            let stale = key("w", epoch);
            register_scope(&conn, &stale, None, &config).unwrap();
            assert!(
                scope_config(&conn, &stale).unwrap().is_none(),
                "epoch {epoch}"
            );
            assert!(scope_ended(&conn, &stale).unwrap(), "epoch {epoch}");
        }
        assert_eq!(resolve_scope(&conn, "owner", "w").unwrap(), None);

        for fresh in [key("w", 12), key("other", 8)] {
            register_scope(&conn, &fresh, None, &config).unwrap();
            assert!(scope_config(&conn, &fresh).unwrap().is_some());
        }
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
    fn tombstone_pruning_examines_a_bounded_window_and_wraps_around() {
        use crate::db::bash_tasks::query_plan_tests::{explain, record};
        let dir = tempfile::tempdir().unwrap();
        let mut conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        // Expired tombstones of references with one epoch, which never go,
        // ending in groups of seven that share an end time.
        let rows = 2 * SCAN + 500;
        conn.execute_batch(&format!(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<{rows})
             INSERT INTO access_scopes(owner,scope_ref,epoch,config,ended)
             SELECT 'owner','single'||i,'1','{{}}',1 FROM n;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<{rows})
             INSERT INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms)
             SELECT 'owner','single'||i,'1',i/7 FROM n;
             INSERT INTO access_scopes(owner,scope_ref,epoch,config,ended)
             VALUES ('owner','pair','1','{{}}',1), ('owner','pair','2','{{}}',0);
             INSERT INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms)
             VALUES ('owner','pair','1',{}) ;",
            rows + 1
        ))
        .unwrap();
        // The one tombstone that may go ended after all the others, so only
        // the last window reaches it.
        let now = RETENTION_MS + rows + 2;
        let full = Pruned {
            pruned: 0,
            examined: SCAN as usize,
        };

        let first = prune(&conn, now).unwrap();
        assert_eq!(first, full);
        // The window stopped inside a group of rows sharing one end time.
        assert_eq!(
            prune_cursor(&conn).unwrap().map(|(at, _)| at),
            Some(SCAN / 7)
        );

        // Continuing reads the rest of that end time, then later ones, each
        // as a pure index range: no other filter on the end-time rows and no
        // sort.
        let (second, statements) = record(&mut conn, |conn| prune(conn, now).unwrap());
        assert_eq!(second, full);
        let plans: Vec<String> = statements
            .iter()
            .filter(|s| s.template.contains("INDEXED BY idx_access_scope_ends_at"))
            .map(|s| explain(&conn, &s.sql))
            .collect();
        assert_eq!(plans.len(), 2, "{plans:?}");
        for (plan, range) in plans.iter().zip([
            "(ended_at_ms=? AND rowid>?)",
            "(ended_at_ms>? AND ended_at_ms<?)",
        ]) {
            assert!(
                plan.contains(&format!(
                    "SEARCH e USING INDEX idx_access_scope_ends_at {range}"
                )) && !plan.contains("TEMP B-TREE"),
                "{plan}"
            );
        }

        // Every row was examined exactly once across the three passes.
        assert_eq!(
            prune(&conn, now).unwrap(),
            Pruned {
                pruned: 1,
                examined: 501
            }
        );
        assert_eq!(
            prune_cursor(&conn).unwrap(),
            None,
            "past the newest expired end the scan starts over"
        );
        assert_eq!(prune(&conn, now).unwrap(), full);
        let left: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM access_scopes WHERE scope_ref='pair'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 1);
    }

    #[test]
    fn tombstone_stamping_examines_a_bounded_window_and_wraps_around() {
        use crate::db::bash_tasks::query_plan_tests::{explain, record};
        let dir = tempfile::tempdir().unwrap();
        let mut conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        // Tombstones that already have an end time, each beside a live
        // scope of the same reference, and one tombstone without a time
        // after all of them, as a build without the end-time table leaves it.
        let rows = 2 * STAMP_SCAN + 500;
        conn.execute_batch(&format!(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<{rows})
             INSERT INTO access_scopes(owner,scope_ref,epoch,config,ended)
             SELECT 'owner',printf('t%05d',i),e.epoch,'{{}}',e.ended
             FROM n, (SELECT '1' AS epoch, 1 AS ended UNION ALL SELECT '2', 0) AS e;
             WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<{rows})
             INSERT INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms)
             SELECT 'owner',printf('t%05d',i),'1',5 FROM n WHERE i<{rows};"
        ))
        .unwrap();
        let full = Stamped {
            stamped: 0,
            examined: STAMP_SCAN as usize,
        };
        let now = 1_000;

        assert_eq!(stamp(&conn, now).unwrap(), full);
        assert_eq!(
            stamp_cursor(&conn)
                .unwrap()
                .map(|(_, scope_ref, _)| scope_ref),
            Some(format!("t{STAMP_SCAN:05}"))
        );
        // Continuing is a range on the covering tombstone index: no live
        // scope, no stored configuration and no sort.
        let (second, statements) = record(&mut conn, |conn| stamp(conn, now).unwrap());
        assert_eq!(second, full);
        let window = statements
            .iter()
            .find(|s| {
                s.template
                    .contains("INDEXED BY idx_access_scopes_tombstones")
            })
            .expect("the stamping window ran");
        let plan = explain(&conn, &window.sql);
        assert!(
            plan.contains(
                "SEARCH s USING COVERING INDEX idx_access_scopes_tombstones ((owner,scope_ref,epoch)>(?,?,?))"
            ) && !plan.contains("TEMP B-TREE"),
            "{plan}"
        );

        // The third pass reaches the last tombstone and stamps it.
        assert_eq!(
            stamp(&conn, now).unwrap(),
            Stamped {
                stamped: 1,
                examined: 500
            }
        );
        let at: i64 = conn
            .query_row(
                "SELECT ended_at_ms FROM access_scope_ends WHERE scope_ref=?1",
                [format!("t{rows:05}")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(at, now);
        assert_eq!(
            stamp_cursor(&conn).unwrap(),
            None,
            "past the last tombstone the scan starts over"
        );
        assert_eq!(stamp(&conn, now).unwrap(), full);
    }
}
