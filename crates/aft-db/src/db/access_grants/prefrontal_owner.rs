use crate::access_policy::prefrontal::MODULE_ID;
use rusqlite::{params, Connection, TransactionBehavior};

/// The legacy owner key as a string literal, so SQL text can spell it out.
macro_rules! old_owner {
    () => {
        r#"{"kind":"reserved","module_id":"prefrontal-core"}"#
    };
}
const OLD_OWNER: &str = old_owner!();

/// Scope rows whose parent is still under the legacy key. After the move only
/// the legacy key's own tombstones keep it, so the index stays a few thousand
/// rows at most, and new rows never enter it. Without it, the pending probe
/// that runs on every writable open reads all of `access_scopes`, stored
/// configurations included. SQLite uses a partial index only when the query
/// text itself implies the index's condition, so the queries below spell the
/// key out instead of binding it.
pub(crate) const LEGACY_PARENT_INDEX: &str = concat!(
    "CREATE INDEX IF NOT EXISTS idx_access_scopes_legacy_parent ON access_scopes(owner, ended) ",
    "WHERE parent_owner='",
    old_owner!(),
    "'"
);

/// Condition matching scope rows whose parent is still under the legacy key,
/// other than the legacy key's own tombstones; its first term is the
/// condition of [`LEGACY_PARENT_INDEX`].
const LEGACY_PARENT_PENDING: &str = concat!(
    "parent_owner='",
    old_owner!(),
    "' AND NOT (owner=?1 AND ended!=0)"
);

pub(in crate::db) fn prefrontal_owner_keys() -> (&'static str, String) {
    let current = super::owner_key(&subc_protocol::Principal::Reserved {
        module_id: MODULE_ID.into(),
    });
    (OLD_OWNER, current)
}

/// A retired-owner row at or below the current owner's pruning mark must
/// not be moved, even if a rolled-back build wrote it back after pruning.
fn covered_by_prune_mark(row: &str) -> String {
    format!(
        "EXISTS (SELECT 1 FROM access_scope_pruned_through AS p
         WHERE p.owner=?2 AND p.scope_ref={row}.scope_ref
         AND (length({row}.epoch),{row}.epoch) <= (length(p.epoch),p.epoch))"
    )
}

/// Move saved grants, their scope registrations, and saved catalog launch
/// parameters, remote-exec policies and edit modes on the owning connection.
/// Roll back by restoring the previous AFT release; no database changes are
/// needed. The previous AFT looks up the old key, so it won't find the
/// moved grants and affected agents get one approval card per folder again;
/// it also finds no saved catalog parameters and fetches them again.
/// Keep unpruned tombstones under both keys so neither version can revive them.
pub(crate) fn migrate_prefrontal_owner(conn: &mut Connection) -> rusqlite::Result<()> {
    let (old_owner, new_owner) = prefrontal_owner_keys();
    let owners = params![old_owner, new_owner];
    let old_scope_pruned = covered_by_prune_mark("old");

    // After the first successful open, the legacy key is only in already
    // copied tombstones. Don't take the write lock on routine opens.
    let pending: bool = conn.query_row(
        &format!(
            "SELECT EXISTS (
            SELECT 1 FROM access_scopes AS old WHERE old.owner=?1 AND (
                old.ended=0 OR (NOT EXISTS (
                    SELECT 1 FROM access_scopes AS new WHERE new.owner=?2
                    AND new.scope_ref=old.scope_ref AND new.epoch=old.epoch AND new.ended!=0
                ) AND NOT {old_scope_pruned})
            )
            UNION ALL SELECT 1 FROM access_scopes WHERE {LEGACY_PARENT_PENDING}
            UNION ALL SELECT 1 FROM access_grants WHERE owner=?1
            UNION ALL SELECT 1 FROM access_modes WHERE owner=?1
            UNION ALL SELECT 1 FROM access_scope_agents WHERE owner=?1
            UNION ALL SELECT 1 FROM access_materialized WHERE owner=?1
            UNION ALL SELECT 1 FROM access_launch_params WHERE owner=?1
            UNION ALL SELECT 1 FROM remote_exec_policies WHERE owner=?1
            UNION ALL SELECT 1 FROM catalog_edit_modes WHERE owner=?1
        )"
        ),
        owners,
        |row| row.get(0),
    )?;
    if !pending {
        return Ok(());
    }

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // In either direction, an existing end takes precedence over a live row.
    tx.execute(
        "UPDATE access_scopes AS old SET ended=1 WHERE old.owner=?1 AND old.ended=0
         AND EXISTS (SELECT 1 FROM access_scopes AS new WHERE new.owner=?2
             AND new.scope_ref=old.scope_ref AND new.epoch=old.epoch AND new.ended!=0)",
        owners,
    )?;
    tx.execute(
        &format!(
            "INSERT INTO access_scopes(owner,scope_ref,epoch,parent_owner,parent,parent_epoch,config,ended)
             SELECT ?2,scope_ref,epoch,parent_owner,parent,parent_epoch,config,ended
             FROM access_scopes AS old WHERE old.owner=?1 AND NOT {old_scope_pruned}
             ON CONFLICT(owner,scope_ref,epoch) DO UPDATE SET ended=1
             WHERE excluded.ended!=0 AND access_scopes.ended=0"
        ),
        owners,
    )?;
    tx.execute(
        &format!("UPDATE access_scopes SET parent_owner=?2 WHERE {LEGACY_PARENT_PENDING}"),
        owners,
    )?;

    for table in [
        "access_grants",
        "access_modes",
        "access_scope_agents",
        "access_materialized",
    ] {
        // Don't retain authority from an ended or pruned scope.
        let pruned = covered_by_prune_mark(table);
        tx.execute(
            &format!(
                "DELETE FROM {table} WHERE owner IN (?1,?2) AND (
                    EXISTS (SELECT 1 FROM access_scopes AS old WHERE old.owner=?1 AND old.ended!=0
                        AND old.scope_ref={table}.scope_ref AND old.epoch={table}.epoch)
                    OR (owner=?1 AND {pruned})
                )"
            ),
            owners,
        )?;
        // Preserve the current key on collision, including the grant's mode and
        // opaque id. Non-duplicates retain every column except their owner.
        tx.execute(
            &format!("UPDATE OR IGNORE {table} SET owner=?2 WHERE owner=?1"),
            owners,
        )?;
        tx.execute(&format!("DELETE FROM {table} WHERE owner=?1"), [OLD_OWNER])?;
    }
    // Saved catalog parameters and edit modes are keyed by bind identity as
    // well as scope. Scope end deletes them by the scope's current owner key,
    // so rows left under the old key would never be deleted. Rows under an
    // ended or pruned scope are dropped instead of moved: their scope end
    // already ran and will not run again.
    for table in CATALOG_TABLES {
        let pruned = covered_by_prune_mark(table);
        tx.execute(
            &format!(
                "DELETE FROM {table} WHERE owner IN (?1,?2) AND (
                    EXISTS (SELECT 1 FROM access_scopes AS s WHERE s.owner IN (?1,?2) AND s.ended!=0
                        AND s.scope_ref={table}.scope_ref AND s.epoch={table}.epoch)
                    OR (owner=?1 AND {pruned})
                )"
            ),
            owners,
        )?;
        if table == "remote_exec_policies" {
            // Old-key policies whose scope has no row under either key were
            // saved before the rename for scopes nothing registers any more.
            // No scope end will ever reach them, so drop them instead of
            // moving them. Only old-key rows: a policy saved under the new key
            // belongs to the running build.
            tx.execute(
                "DELETE FROM remote_exec_policies WHERE owner=?1 AND NOT EXISTS (
                    SELECT 1 FROM access_scopes AS s WHERE s.owner IN (?1,?2)
                    AND s.scope_ref=remote_exec_policies.scope_ref
                    AND s.epoch=remote_exec_policies.epoch
                )",
                owners,
            )?;
        }
        // On a collision the row already under the new key wins.
        tx.execute(
            &format!("UPDATE OR IGNORE {table} SET owner=?2 WHERE owner=?1"),
            owners,
        )?;
        tx.execute(&format!("DELETE FROM {table} WHERE owner=?1"), [OLD_OWNER])?;
    }
    tx.execute(
        "DELETE FROM access_scopes WHERE owner=?1 AND ended=0",
        [OLD_OWNER],
    )?;
    tx.commit()
}

/// Tables keyed by bind identity plus scope. The first version of this move
/// left them out, so their old-key rows also keep the move pending on files
/// that version already migrated.
const CATALOG_TABLES: [&str; 3] = [
    "access_launch_params",
    "remote_exec_policies",
    "catalog_edit_modes",
];

#[cfg(test)]
mod tests {
    use super::*;

    /// One saved row in a catalog table, as (owner, scope_ref, epoch, session,
    /// stored value). The value is the params text, or the edit mode's time.
    type Row = (String, String, String, String, String);

    fn new_owner() -> String {
        super::super::owner_key(&subc_protocol::Principal::Reserved {
            module_id: MODULE_ID.into(),
        })
    }

    fn insert(conn: &Connection, table: &str, row: (&str, &str, &str, &str, i64)) {
        let (owner, scope_ref, epoch, session, value) = row;
        let sql = match table {
            "access_launch_params" => "INSERT INTO access_launch_params(project_root,harness,session,principal,owner,scope_ref,epoch,preset,params) VALUES ('/p','h',?3,'pr',?1,?2,?4,'worker',CAST(?5 AS TEXT))",
            "remote_exec_policies" => "INSERT INTO remote_exec_policies(project_root,harness,session,principal,owner,scope_ref,epoch,preset,params,last_used) VALUES ('/p','h',?3,'pr',?1,?2,?4,'worker',CAST(?5 AS TEXT),?5)",
            _ => "INSERT INTO catalog_edit_modes(project_root,harness,session,principal,owner,scope_ref,epoch,preset,hashline,recorded_at) VALUES ('/p','h',?3,'pr',?1,?2,?4,'worker',0,?5)",
        };
        conn.execute(sql, params![owner, scope_ref, session, epoch, value])
            .unwrap();
    }

    fn rows(conn: &Connection, table: &str) -> Vec<Row> {
        let value = if table == "catalog_edit_modes" {
            "recorded_at"
        } else {
            "params"
        };
        conn.prepare(&format!(
            "SELECT owner,scope_ref,epoch,session,CAST({value} AS TEXT) FROM {table}
             ORDER BY owner,scope_ref,epoch,session"
        ))
        .unwrap()
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    fn scope(conn: &Connection, owner: &str, scope_ref: &str, epoch: &str, ended: bool) {
        conn.execute(
            "INSERT INTO access_scopes(owner,scope_ref,epoch,config,ended) VALUES (?1,?2,?3,'{}',?4)",
            params![owner, scope_ref, epoch, ended],
        )
        .unwrap();
    }

    #[test]
    fn owner_move_does_not_restore_pruned_scope_epochs() {
        use crate::db::access_scope_ends::{sweep_on, RETENTION_MS};

        let new = new_owner();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let has_scope = |conn: &Connection, owner: &str, epoch: &str| {
            conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM access_scopes
                 WHERE owner=?1 AND scope_ref='w' AND epoch=?2)",
                params![owner, epoch],
                |r| r.get::<_, bool>(0),
            )
            .unwrap()
        };

        let conn = crate::db::open(&path).unwrap();
        scope(&conn, OLD_OWNER, "w", "10", true);
        scope(&conn, &new, "w", "10", true);
        scope(&conn, &new, "w", "11", false);
        conn.execute(
            "INSERT INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms)
             VALUES (?1,'w','10',0)",
            [&new],
        )
        .unwrap();
        sweep_on(&conn, RETENTION_MS + 1).unwrap();
        assert!(
            !has_scope(&conn, &new, "10"),
            "the current tombstone was pruned"
        );
        drop(conn);

        let conn = crate::db::open(&path).unwrap();
        assert!(
            !has_scope(&conn, &new, "10"),
            "open restored the pruned tombstone"
        );
        assert!(!has_scope(&conn, OLD_OWNER, "10"));
        let ends: i64 = conn
            .query_row("SELECT count(*) FROM access_scope_ends", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            ends, 0,
            "both copies lost their end time with their tombstone"
        );

        // A rolled-back build can still write under the retired owner. A
        // newer scope makes the move run again, without reviving older rows.
        scope(&conn, OLD_OWNER, "w", "9", false);
        scope(&conn, OLD_OWNER, "w", "10", true);
        scope(&conn, OLD_OWNER, "w", "12", false);
        for table in CATALOG_TABLES {
            insert(&conn, table, (OLD_OWNER, "w", "9", "stale", 1));
        }
        conn.execute(
            "INSERT INTO access_materialized(owner,scope_ref,epoch) VALUES (?1,'w','9')",
            [OLD_OWNER],
        )
        .unwrap();
        drop(conn);

        let conn = crate::db::open(&path).unwrap();
        assert!(!has_scope(&conn, &new, "9"));
        assert!(!has_scope(&conn, &new, "10"));
        assert!(has_scope(&conn, &new, "11"));
        assert!(has_scope(&conn, &new, "12"));
        for table in CATALOG_TABLES {
            assert!(rows(&conn, table).is_empty(), "{table}");
        }
        let materialized: i64 = conn
            .query_row("SELECT count(*) FROM access_materialized", [], |r| r.get(0))
            .unwrap();
        assert_eq!(materialized, 0);
    }

    #[test]
    fn owner_move_does_not_restore_the_pruned_only_epoch() {
        use crate::db::access_scope_ends::{sweep_on, RETENTION_MS};

        let new = new_owner();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("aft.db");
        let conn = crate::db::open(&path).unwrap();
        scope(&conn, OLD_OWNER, "w", "10", true);
        scope(&conn, &new, "w", "10", true);
        conn.execute(
            "INSERT INTO access_scope_ends(owner,scope_ref,epoch,ended_at_ms)
             VALUES (?1,'w','10',0)",
            [&new],
        )
        .unwrap();
        assert_eq!(sweep_on(&conn, RETENTION_MS + 1).unwrap(), 2);

        // A rolled-back build writes the epoch again under the retired owner.
        scope(&conn, OLD_OWNER, "w", "10", false);
        scope(&conn, OLD_OWNER, "w", "11", false);
        for table in CATALOG_TABLES {
            insert(&conn, table, (OLD_OWNER, "w", "10", "stale", 1));
        }
        drop(conn);

        let conn = crate::db::open(&path).unwrap();
        let epochs: Vec<(String, String)> = conn
            .prepare("SELECT owner,epoch FROM access_scopes")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(epochs, [(new, "11".to_string())]);
        for table in CATALOG_TABLES {
            assert!(rows(&conn, table).is_empty(), "{table}");
        }
    }

    #[test]
    fn owner_move_carries_catalog_tables_and_drops_rows_under_tombstones() {
        let new = new_owner();
        let dir = tempfile::tempdir().unwrap();
        let mut conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        // A file the first version of the move already migrated: old-key
        // scopes survive only as tombstones that also exist under the new key.
        scope(&conn, OLD_OWNER, "old-ended", "1", true);
        scope(&conn, &new, "old-ended", "1", true);
        scope(&conn, &new, "new-ended", "3", true);
        scope(&conn, &new, "live", "2", false);
        for table in CATALOG_TABLES {
            for row in [
                (OLD_OWNER, "live", "2", "moved", 1),
                (OLD_OWNER, "old-ended", "1", "ended", 2),
                (OLD_OWNER, "unregistered", "4", "moved", 3),
                (OLD_OWNER, "live", "2", "collision", 4),
                (new.as_str(), "live", "2", "collision", 5),
                (new.as_str(), "live", "2", "kept", 6),
                (new.as_str(), "old-ended", "1", "ended", 7),
                (new.as_str(), "new-ended", "3", "ended", 8),
                (new.as_str(), "unregistered-new", "5", "kept", 10),
                ("other", "old-ended", "1", "foreign", 9),
            ] {
                insert(&conn, table, row);
            }
        }

        migrate_prefrontal_owner(&mut conn).unwrap();

        let row = |owner: &str, scope_ref: &str, epoch: &str, session: &str, value: &str| {
            (
                owner.to_string(),
                scope_ref.to_string(),
                epoch.to_string(),
                session.to_string(),
                value.to_string(),
            )
        };
        let mut expected = vec![
            row(&new, "live", "2", "collision", "5"),
            row(&new, "live", "2", "kept", "6"),
            row(&new, "live", "2", "moved", "1"),
            row(&new, "unregistered", "4", "moved", "3"),
            row(&new, "unregistered-new", "5", "kept", "10"),
            row("other", "old-ended", "1", "foreign", "9"),
        ];
        expected.sort();
        // An old-key policy with no scope row under either key is dropped, not
        // moved; the new key's own unregistered policy stays.
        let expected_for = |table: &str| {
            let mut rows = expected.clone();
            if table == "remote_exec_policies" {
                rows.retain(|r| r.1 != "unregistered");
            }
            rows
        };
        for table in CATALOG_TABLES {
            assert_eq!(rows(&conn, table), expected_for(table), "{table}");
        }
        // The tombstones stay under both keys; only the catalog rows moved.
        let tombstones: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM access_scopes WHERE ended!=0",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tombstones, 3);

        let changes = |c: &Connection| {
            c.query_row("SELECT total_changes()", [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        let before = changes(&conn);
        migrate_prefrontal_owner(&mut conn).unwrap();
        assert_eq!(changes(&conn), before, "a second pass must change nothing");
        for table in CATALOG_TABLES {
            assert_eq!(
                rows(&conn, table),
                expected_for(table),
                "{table} after a second pass"
            );
        }
    }

    #[test]
    fn owner_move_probe_searches_the_catalog_tables_by_owner() {
        let dir = tempfile::tempdir().unwrap();
        let conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        // Every open runs the pending probe, so it must not scan these tables.
        for table in CATALOG_TABLES {
            let plan = crate::db::bash_tasks::query_plan_tests::explain(
                &conn,
                &format!("SELECT 1 FROM {table} WHERE owner='x'"),
            );
            assert!(
                plan.contains(&format!("USING COVERING INDEX idx_{table}_scope"))
                    || plan.contains(&format!("USING INDEX idx_{table}_scope")),
                "{table}: {plan}"
            );
        }
    }

    #[test]
    fn owner_move_probe_reads_only_rows_with_a_legacy_parent() {
        use crate::db::bash_tasks::query_plan_tests::{explain, record};
        let new = new_owner();
        let dir = tempfile::tempdir().unwrap();
        let mut conn = crate::db::open(&dir.path().join("aft.db")).unwrap();
        // A file the move already finished: the old key's tombstone keeps its
        // legacy parent, and every scope registered since has a new-key parent.
        conn.execute(
            "INSERT INTO access_scopes(owner,scope_ref,epoch,parent_owner,config,ended)
             VALUES (?1,'old-ended','1',?1,'{}',1), (?2,'old-ended','1',?2,'{}',1)",
            params![OLD_OWNER, new],
        )
        .unwrap();
        conn.execute(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4000)
             INSERT INTO access_scopes(owner,scope_ref,epoch,parent_owner,config)
             SELECT ?1,'s'||i,'1',?1,'{}' FROM n",
            [&new],
        )
        .unwrap();

        let ((), statements) = record(&mut conn, |c| migrate_prefrontal_owner(c).unwrap());
        let probe = statements
            .iter()
            .find(|s| s.template.trim_start().starts_with("SELECT EXISTS"))
            .expect("the pending probe ran");
        assert_eq!(statements.len(), 1, "nothing was pending: {statements:?}");
        // The recorded text has the owner keys bound in, so it explains as run.
        let plan = explain(&conn, &probe.sql);
        assert!(
            plan.contains("USING COVERING INDEX idx_access_scopes_legacy_parent")
                && !plan.split("; ").any(|step| step == "SCAN access_scopes"),
            "{plan}"
        );
        // A scan of the 4,000 new-parent rows would take several steps each.
        assert!(probe.vm_steps < 500, "{probe:?}");
    }
}
