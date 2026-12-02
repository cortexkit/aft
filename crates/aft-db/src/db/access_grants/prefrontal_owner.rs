use crate::access_policy::prefrontal::MODULE_ID;
use rusqlite::{params, Connection, TransactionBehavior};

const OLD_OWNER: &str = r#"{"kind":"reserved","module_id":"prefrontal-core"}"#;

/// Move saved grants, their scope registrations, and saved catalog launch
/// parameters, remote-exec policies and edit modes on the owning connection.
/// Roll back by restoring the previous AFT release; no database changes are
/// needed. The previous AFT looks up the old key, so it won't find the
/// moved grants and affected agents get one approval card per folder again;
/// it also finds no saved catalog parameters and fetches them again.
/// Keep tombstones under both keys so neither version can revive an ended scope.
pub(crate) fn migrate_prefrontal_owner(conn: &mut Connection) -> rusqlite::Result<()> {
    let new_owner = super::owner_key(&subc_protocol::Principal::Reserved {
        module_id: MODULE_ID.into(),
    });
    let owners = params![OLD_OWNER, new_owner];

    // After the first successful open, the legacy key is only in already
    // copied tombstones. Don't take the write lock on routine opens.
    let pending: bool = conn.query_row(
        "SELECT EXISTS (
            SELECT 1 FROM access_scopes AS old WHERE old.owner=?1 AND (
                old.ended=0 OR NOT EXISTS (
                    SELECT 1 FROM access_scopes AS new WHERE new.owner=?2
                    AND new.scope_ref=old.scope_ref AND new.epoch=old.epoch AND new.ended!=0
                )
            )
            UNION ALL SELECT 1 FROM access_scopes WHERE parent_owner=?1 AND NOT (owner=?1 AND ended!=0)
            UNION ALL SELECT 1 FROM access_grants WHERE owner=?1
            UNION ALL SELECT 1 FROM access_modes WHERE owner=?1
            UNION ALL SELECT 1 FROM access_scope_agents WHERE owner=?1
            UNION ALL SELECT 1 FROM access_materialized WHERE owner=?1
            UNION ALL SELECT 1 FROM access_launch_params WHERE owner=?1
            UNION ALL SELECT 1 FROM remote_exec_policies WHERE owner=?1
            UNION ALL SELECT 1 FROM catalog_edit_modes WHERE owner=?1
        )",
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
        "INSERT INTO access_scopes(owner,scope_ref,epoch,parent_owner,parent,parent_epoch,config,ended)
         SELECT ?2,scope_ref,epoch,parent_owner,parent,parent_epoch,config,ended
         FROM access_scopes WHERE owner=?1
         ON CONFLICT(owner,scope_ref,epoch) DO UPDATE SET ended=1
         WHERE excluded.ended!=0 AND access_scopes.ended=0",
        owners,
    )?;
    tx.execute(
        "UPDATE access_scopes SET parent_owner=?2 WHERE parent_owner=?1 AND NOT (owner=?1 AND ended!=0)",
        owners,
    )?;

    for table in [
        "access_grants",
        "access_modes",
        "access_scope_agents",
        "access_materialized",
    ] {
        // Don't retain authority from a live row that lost to a tombstone.
        tx.execute(
            &format!(
                "DELETE FROM {table} WHERE owner IN (?1,?2) AND EXISTS (
                SELECT 1 FROM access_scopes AS old WHERE old.owner=?1 AND old.ended!=0
                AND old.scope_ref={table}.scope_ref AND old.epoch={table}.epoch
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
    // ended scope of either key are dropped instead of moved: their scope end
    // already ran and will not run again.
    for table in CATALOG_TABLES {
        tx.execute(
            &format!(
                "DELETE FROM {table} WHERE owner IN (?1,?2) AND EXISTS (
                SELECT 1 FROM access_scopes AS s WHERE s.owner IN (?1,?2) AND s.ended!=0
                AND s.scope_ref={table}.scope_ref AND s.epoch={table}.epoch
            )"
            ),
            owners,
        )?;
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
            row("other", "old-ended", "1", "foreign", "9"),
        ];
        expected.sort();
        for table in CATALOG_TABLES {
            assert_eq!(rows(&conn, table), expected, "{table}");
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
            assert_eq!(rows(&conn, table), expected, "{table} after a second pass");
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
}
