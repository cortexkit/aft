//! Durable catalog routing rows. Callers decode them into domain values.

use super::{DbMutex, MaintenanceWriteError};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use std::collections::HashMap;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PolicyKey {
    pub project_root: String,
    pub harness: String,
    pub session: String,
    pub principal: String,
    pub owner: String,
    pub scope_ref: String,
    pub epoch: u64,
    pub preset: String,
}

impl PolicyKey {
    #[rustfmt::skip]
    test_support_visibility! {
pub(crate) fn values(&self) -> [&str; 7] {
        [
            &self.project_root,
            &self.harness,
            &self.session,
            &self.principal,
            &self.owner,
            &self.scope_ref,
            &self.preset,
        ]
    }

}
}

pub struct PolicyRow {
    pub params: String,
}

pub fn prior(conn: &Connection, key: &PolicyKey) -> rusqlite::Result<Option<PolicyRow>> {
    let v = key.values();
    let epoch = key.epoch.to_string();
    let prior = conn
        .query_row(
            "SELECT params FROM remote_exec_policies
             WHERE project_root=?1 AND harness=?2 AND session=?3 AND principal=?4
             AND owner=?5 AND scope_ref=?6 AND preset=?7
             AND (length(epoch)<length(?8) OR (length(epoch)=length(?8) AND epoch<?8))
             ORDER BY length(epoch) DESC,epoch DESC LIMIT 1",
            params![v[0], v[1], v[2], v[3], v[4], v[5], v[6], epoch],
            |row| {
                Ok(PolicyRow {
                    params: row.get(0)?,
                })
            },
        )
        .optional()?;
    match prior {
        Some(row) => Ok(Some(row)),
        None => alias(conn, key),
    }
}

pub fn insert(
    conn: &Connection,
    key: &PolicyKey,
    row: &PolicyRow,
    now: u64,
) -> rusqlite::Result<()> {
    let v = key.values();
    let epoch = key.epoch.to_string();
    conn.execute(
        "INSERT OR IGNORE INTO remote_exec_policies
        (project_root,harness,session,principal,owner,scope_ref,preset,epoch,params,last_used)
        VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)",
        params![v[0], v[1], v[2], v[3], v[4], v[5], v[6], epoch, row.params, now as i64],
    )?;
    Ok(())
}

pub fn confine(conn: &Connection, key: &PolicyKey) -> rusqlite::Result<()> {
    let v = key.values();
    conn.execute(
        "UPDATE remote_exec_policies SET params=json_set(params,'$.confine','root')
             WHERE project_root=?1 AND harness=?2 AND session=?3 AND principal=?4
             AND owner=?5 AND scope_ref=?6 AND preset=?7 AND epoch=?8",
        params![
            v[0],
            v[1],
            v[2],
            v[3],
            v[4],
            v[5],
            v[6],
            key.epoch.to_string()
        ],
    )?;
    Ok(())
}

/// When admitted calls last used each saved policy, until storage maintenance
/// writes the times to `last_used`. A call only notes its use here, in memory,
/// so it never waits for a write to the shared connection.
///
/// `last_used` only orders rows that preserved harness names left for the same
/// worker, scope epoch and preset (see `runner_harness_keys`). Nothing expires
/// by it, so a time that is written a minute late, or lost in a crash, changes
/// neither whether a policy exists nor what it allows.
#[derive(Default)]
pub struct PendingPolicyUses(Mutex<PendingUses>);

#[derive(Default)]
struct PendingUses {
    latest: HashMap<PolicyKey, u64>,
    written: Option<Instant>,
}

impl PendingPolicyUses {
    pub fn note(&self, key: PolicyKey, now_ms: u64) {
        let mut uses = self.0.lock();
        let latest = uses.latest.entry(key).or_insert(now_ms);
        *latest = now_ms.max(*latest);
    }

    /// The noted time that maintenance has not written yet.
    #[cfg(any(test, feature = "test-support"))]
    pub fn noted(&self, key: &PolicyKey) -> Option<u64> {
        self.0.lock().latest.get(key).copied()
    }
}

/// Write the noted uses, unless that was done less than `interval` ago, so
/// each policy row is written at most once per interval. Uses that couldn't be
/// written stay noted for the next run.
pub(crate) fn write_policy_uses(
    db: &DbMutex,
    interval: Duration,
    wait: Duration,
) -> Result<(), MaintenanceWriteError> {
    let uses: Vec<_> = {
        let mut pending = db.policy_uses().0.lock();
        if pending.latest.is_empty() || pending.written.is_some_and(|at| at.elapsed() < interval) {
            return Ok(());
        }
        pending.latest.drain().collect()
    };
    let written = super::patient_maintenance_write(db, wait, |conn| {
        if conn.is_readonly("main")? {
            return Ok(());
        }
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        {
            let mut update = tx.prepare(
                "UPDATE remote_exec_policies SET last_used=?9
                 WHERE project_root=?1 AND harness=?2 AND session=?3 AND principal=?4
                 AND owner=?5 AND scope_ref=?6 AND preset=?7 AND epoch=?8 AND last_used<?9",
            )?;
            for (key, now_ms) in &uses {
                let v = key.values();
                let epoch = key.epoch.to_string();
                update.execute(params![
                    v[0],
                    v[1],
                    v[2],
                    v[3],
                    v[4],
                    v[5],
                    v[6],
                    epoch,
                    *now_ms as i64
                ])?;
            }
        }
        tx.commit()
    });
    match written {
        Ok(()) => db.policy_uses().0.lock().written = Some(Instant::now()),
        Err(_) => {
            for (key, now_ms) in uses {
                db.policy_uses().note(key, now_ms);
            }
        }
    }
    written
}

/// The row saved for exactly this scope epoch.
pub fn exact(conn: &Connection, key: &PolicyKey) -> rusqlite::Result<Option<PolicyRow>> {
    let v = key.values();
    conn.query_row(
        "SELECT params FROM remote_exec_policies
         WHERE project_root=?1 AND harness=?2 AND session=?3 AND principal=?4
         AND owner=?5 AND scope_ref=?6 AND preset=?7 AND epoch=?8",
        params![
            v[0],
            v[1],
            v[2],
            v[3],
            v[4],
            v[5],
            v[6],
            key.epoch.to_string()
        ],
        |row| {
            Ok(PolicyRow {
                params: row.get(0)?,
            })
        },
    )
    .optional()
}

/// Copy the newest older epoch's row to this epoch, and return it. The copy
/// must exist before the older scope's end deletes the row it came from.
pub fn carry_forward(
    tx: &Transaction<'_>,
    key: &PolicyKey,
    now: u64,
) -> rusqlite::Result<Option<PolicyRow>> {
    catalog_params(tx, key, CatalogParams::RemoteExec)?
        .map(|(rowid, json)| {
            tx.execute(
                "UPDATE remote_exec_policies SET last_used=?1 WHERE rowid=?2",
                params![now as i64, rowid],
            )?;
            Ok(PolicyRow { params: json })
        })
        .transpose()
}

pub fn current(conn: &Connection, key: &PolicyKey) -> rusqlite::Result<Option<PolicyRow>> {
    match current_direct(conn, key)? {
        Some(row) => Ok(Some(row)),
        None => alias(conn, key),
    }
}

pub fn alias(conn: &Connection, key: &PolicyKey) -> rusqlite::Result<Option<PolicyRow>> {
    super::runner_harness_keys::lookup_alias::<String>(
        conn,
        key,
        super::runner_harness_keys::AliasTable::RemoteExec,
    )
    .map(|row| row.map(|params| PolicyRow { params }))
}

pub fn current_direct(conn: &Connection, key: &PolicyKey) -> rusqlite::Result<Option<PolicyRow>> {
    let v = key.values();
    let epoch = key.epoch.to_string();
    conn.query_row(
        "SELECT params FROM remote_exec_policies
             WHERE project_root=?1 AND harness=?2 AND session=?3 AND principal=?4
             AND owner=?5 AND scope_ref=?6 AND preset=?7
             AND (epoch=?8 OR length(epoch)<length(?8)
                  OR (length(epoch)=length(?8) AND epoch<?8))
             ORDER BY epoch=?8 DESC, length(epoch) DESC, epoch DESC LIMIT 1",
        params![v[0], v[1], v[2], v[3], v[4], v[5], v[6], epoch],
        |row| {
            Ok(PolicyRow {
                params: row.get(0)?,
            })
        },
    )
    .optional()
}

pub(super) enum CatalogParams {
    RemoteExec,
    AccessLaunch,
}

/// A new epoch of the same scope is a rebound of the same worker. Carry saved
/// catalog inputs forward, but never grant rows or materialization markers.
pub(super) fn catalog_params(
    tx: &Transaction<'_>,
    key: &PolicyKey,
    table: CatalogParams,
) -> rusqlite::Result<Option<(i64, String)>> {
    let (table, extra_column) = match table {
        CatalogParams::RemoteExec => ("remote_exec_policies", ",last_used"),
        CatalogParams::AccessLaunch => ("access_launch_params", ""),
    };
    let v = key.values();
    let epoch = key.epoch.to_string();
    let identity = "project_root=?1 AND harness=?2 AND session=?3 AND principal=?4
        AND owner=?5 AND scope_ref=?6 AND preset=?7";
    let exact_sql = format!("SELECT rowid,params FROM {table} WHERE {identity} AND epoch=?8");
    let exact = || {
        tx.query_row(
            &exact_sql,
            params![v[0], v[1], v[2], v[3], v[4], v[5], v[6], epoch],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
    };
    if let Some(row) = exact()? {
        return Ok(Some(row));
    }
    // Epochs are canonical unsigned decimal text. Length then lexical ordering
    // preserves the full u64 range, unlike SQLite's signed INTEGER cast.
    let older: Option<(i64, String)> = tx
        .query_row(
            &format!(
                "SELECT rowid,epoch FROM {table} WHERE {identity}
            AND (length(epoch)<length(?8) OR (length(epoch)=length(?8) AND epoch<?8))
            ORDER BY length(epoch) DESC,epoch DESC LIMIT 1"
            ),
            params![v[0], v[1], v[2], v[3], v[4], v[5], v[6], epoch],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((rowid, from_epoch)) = older else {
        return Ok(None);
    };
    let inserted = tx.execute(
        &format!("INSERT OR IGNORE INTO {table}
            (project_root,harness,session,principal,owner,scope_ref,preset,epoch,params{extra_column})
            SELECT project_root,harness,session,principal,owner,scope_ref,preset,?1,params{extra_column}
            FROM {table} WHERE rowid=?2"),
        params![epoch, rowid],
    )?;
    if inserted == 1 {
        log::info!(
            "catalog params carried forward: session={} scope_ref={:.12} from_epoch={} to_epoch={} preset={} table={}",
            key.session, key.scope_ref, from_epoch, key.epoch, key.preset, table
        );
    }
    exact()
}

/// Called by scope-end handling once it is available. Ordinary route detach
/// must not forget a policy: catalog and calls use different routes.
pub fn forget_scope(
    conn: &Connection,
    owner: &str,
    scope_ref: &str,
    epoch: u64,
) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM remote_exec_policies WHERE owner=?1 AND scope_ref=?2 AND epoch=?3",
        params![owner, scope_ref, epoch.to_string()],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn policy_uses_are_written_at_most_once_per_interval_with_the_latest_time() {
        const HOUR: Duration = Duration::from_secs(3600);
        const WAIT: Duration = Duration::from_secs(10);
        let dir = tempfile::tempdir().unwrap();
        let db = DbMutex::new(crate::db::open(&dir.path().join("aft.db")).unwrap());
        let key = PolicyKey {
            project_root: "/project".into(),
            harness: "broca".into(),
            session: "one".into(),
            principal: "reserved:broca".into(),
            owner: "owner".into(),
            scope_ref: "work".into(),
            epoch: 7,
            preset: "worker".into(),
        };
        let row = PolicyRow {
            params: "{}".into(),
        };
        let mut other = key.clone();
        other.session = "two".into();
        for key in [&key, &other] {
            insert(&db.lock().unwrap(), key, &row, 100).unwrap();
        }
        let last_used = || -> Vec<i64> {
            let conn = db.lock().unwrap();
            let mut rows = conn
                .prepare("SELECT last_used FROM remote_exec_policies ORDER BY session")
                .unwrap();
            let times = rows
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            times
        };

        {
            // A call notes its use while another thread uses the connection.
            let _held = db.lock().unwrap();
            db.policy_uses().note(key.clone(), 300);
            db.policy_uses().note(key.clone(), 200);
        }
        assert_eq!(last_used(), [100, 100]);
        write_policy_uses(&db, HOUR, WAIT).unwrap();
        assert_eq!(last_used(), [300, 100]);

        db.policy_uses().note(key.clone(), 400);
        write_policy_uses(&db, HOUR, WAIT).unwrap();
        assert_eq!(last_used(), [300, 100], "the interval has not passed");

        // A failed write keeps the use for the next run.
        let foreign = Connection::open(dir.path().join("aft.db")).unwrap();
        foreign.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(write_policy_uses(&db, Duration::ZERO, Duration::ZERO).is_err());
        foreign.execute_batch("ROLLBACK").unwrap();
        write_policy_uses(&db, Duration::ZERO, WAIT).unwrap();
        assert_eq!(last_used(), [400, 100]);
    }
}
