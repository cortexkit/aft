//! Standing program grants are separate from scope-bound file permissions.
use super::access_grant_rows::{self, GrantHolder, Revoke};
use super::access_grants::ScopeKey;
use super::grant_ids;
use aft_base::project_permission::{registered_id, ProjectLookup};
use rusqlite::{params, Connection};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

const DDL: &str = "
CREATE TABLE IF NOT EXISTS program_grants (
    id TEXT NOT NULL PRIMARY KEY,
    project_root TEXT NOT NULL,
    worktrees TEXT NOT NULL,
    programs TEXT NOT NULL,
    granted_at_ms INTEGER NOT NULL,
    card_ref TEXT NOT NULL,
    scope_owner TEXT NOT NULL,
    scope_ref TEXT NOT NULL,
    scope_epoch TEXT NOT NULL,
    worker INTEGER NOT NULL CHECK (worker IN (0,1)),
    agent_id TEXT,
    source TEXT NOT NULL DEFAULT 'person' CHECK (source = 'person'),
    project_id TEXT
);";

pub(super) fn install(conn: &Connection) -> rusqlite::Result<()> {
    // Older builds still open schema 29 and use only the original columns.
    conn.execute_batch(DDL)?;
    if !has_project_id(conn)? {
        let tx =
            rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
        if !has_project_id(&tx)? {
            tx.execute_batch("ALTER TABLE program_grants ADD COLUMN project_id TEXT")?;
        }
        tx.commit()?;
    }
    Ok(())
}

fn has_project_id(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('program_grants') WHERE name='project_id')",
        [],
        |r| r.get(0),
    )
}

fn present(conn: &Connection) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='program_grants')",
        [],
        |r| r.get(0),
    )
}

/// Storage prerequisite only; launch and offer also require a drained revoke reader.
pub fn writable_store(conn: &Connection) -> rusqlite::Result<bool> {
    Ok(grant_ids::writable(conn)? && present(conn)?)
}

pub fn exists(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    Ok(present(conn)?
        && conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM program_grants WHERE id=?1)",
            [id],
            |r| r.get(0),
        )?)
}

pub struct NewGrant<'a> {
    /// Canonical paths captured in the approved card; do not resolve them again at save time.
    pub project_root: &'a Path,
    pub project_id: Option<&'a str>,
    pub worktrees: &'a [PathBuf],
    pub programs: &'a [PathBuf],
    pub card_ref: &'a str,
    pub scope: &'a ScopeKey,
    pub holder: &'a GrantHolder,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub id: String,
    pub project_root: PathBuf,
    pub project_id: Option<String>,
    pub worktrees: Vec<PathBuf>,
    pub programs: Vec<PathBuf>,
    pub granted_at_ms: i64,
    pub card_ref: String,
    pub scope: ScopeKey,
    pub holder: GrantHolder,
}

pub(super) fn wire_path(path: &Path) -> rusqlite::Result<&str> {
    path.to_str()
        .filter(|text| path.is_absolute() && text.len() <= 1024 && !text.contains('\0'))
        .ok_or(rusqlite::Error::InvalidQuery)
}

pub(super) fn encode_paths(paths: &[PathBuf]) -> rusqlite::Result<String> {
    if paths.len() > 32 {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let mut paths = paths
        .iter()
        .map(|path| wire_path(path))
        .collect::<rusqlite::Result<Vec<_>>>()?;
    paths.sort_unstable();
    paths.dedup();
    serde_json::to_string(&paths)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

/// Insert one row per approval, even when another row covers exactly the same paths.
pub fn insert(conn: &Connection, grant: &NewGrant<'_>) -> rusqlite::Result<String> {
    let project_root = wire_path(grant.project_root)?;
    let worktrees = encode_paths(grant.worktrees)?;
    let programs = encode_paths(grant.programs)?;
    if grant.programs.is_empty() || grant.card_ref.is_empty() {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let worker = match grant.holder {
        GrantHolder::Agent { .. } => false,
        GrantHolder::Worker { scope_ref, .. } if scope_ref == &grant.scope.scope_ref => true,
        GrantHolder::Worker { .. } => return Err(rusqlite::Error::InvalidQuery),
    };
    grant_ids::write(conn, |conn| {
        let id = grant_ids::local(conn)?;
        conn.execute(
            "INSERT INTO program_grants
             (id, project_root, worktrees, programs, granted_at_ms, card_ref,
              scope_owner, scope_ref, scope_epoch, worker, agent_id, project_id)
             VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
            params![
                id,
                project_root,
                worktrees,
                programs,
                access_grant_rows::now_ms(),
                grant.card_ref,
                grant.scope.owner,
                grant.scope.scope_ref,
                grant.scope.epoch.to_string(),
                worker,
                grant.holder.agent_id(),
                registered_id(grant.project_id)
            ],
        )?;
        Ok(id)
    })
}

pub(super) fn decode_paths(
    row: &rusqlite::Row<'_>,
    index: usize,
) -> rusqlite::Result<Vec<PathBuf>> {
    serde_json::from_str(&row.get::<_, String>(index)?).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            index,
            rusqlite::types::Type::Text,
            Box::new(error),
        )
    })
}

/// List saved grants, including on read-only opens. The holder is provenance,
/// so listing does not join against current scopes or drop ended holders.
pub fn list(conn: &Connection, agent_id: Option<&str>) -> rusqlite::Result<Vec<Row>> {
    if !present(conn)? {
        return Ok(Vec::new());
    }
    let project_id = if has_project_id(conn)? {
        "project_id"
    } else {
        "NULL"
    };
    conn.prepare(&format!(
        "SELECT id, project_root, worktrees, programs, granted_at_ms, card_ref,
                scope_owner, scope_ref, scope_epoch, worker, agent_id, {project_id}
         FROM program_grants WHERE ?1 IS NULL OR agent_id=?1 ORDER BY rowid",
    ))?
    .query_map([agent_id], |r| {
        let scope = ScopeKey {
            owner: r.get(6)?,
            scope_ref: r.get(7)?,
            epoch: r.get::<_, String>(8)?.parse().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    8,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?,
        };
        let agent_id = r.get(10)?;
        let holder = if r.get::<_, bool>(9)? {
            GrantHolder::Worker {
                agent_id,
                scope_ref: scope.scope_ref.clone(),
            }
        } else {
            GrantHolder::Agent { agent_id }
        };
        Ok(Row {
            id: r.get(0)?,
            project_root: PathBuf::from(r.get::<_, String>(1)?),
            project_id: r.get(11)?,
            worktrees: decode_paths(r, 2)?,
            programs: decode_paths(r, 3)?,
            granted_at_ms: r.get(4)?,
            card_ref: r.get(5)?,
            scope,
            holder,
        })
    })?
    .collect()
}

/// Check the union of the saved relations, not a cross-product of programs and folders.
/// For a saved worktree, the caller must verify that `session_root` is still a
/// registered worktree of the supplied grant root. The caller also owns the
/// revoke-reader gate and must keep the database lock through launch binding.
pub fn covers(
    conn: &Connection,
    session_root: &Path,
    project: &ProjectLookup,
    programs: &[PathBuf],
    mut is_registered_worktree_of: impl FnMut(&Path) -> bool,
) -> rusqlite::Result<bool> {
    if programs.is_empty() || !writable_store(conn)? {
        return Ok(false);
    }
    let rows = list(conn, None)?;
    for row in &rows {
        if let Some(id) = project.legacy_binding(&row.project_root, row.project_id.as_deref()) {
            bind_legacy(conn, row, id)?;
        }
    }
    Ok(rows_cover(
        &rows,
        session_root,
        project,
        programs,
        &mut is_registered_worktree_of,
    ))
}

pub fn bind_legacy(conn: &Connection, row: &Row, id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE program_grants SET project_id=?1 WHERE id=?2 AND project_id IS ?3",
        params![id, row.id, row.project_id],
    )?;
    Ok(())
}

/// The relation check of [`covers`] over rows read earlier. It holds only for
/// those rows, so the caller must still call `covers` under the database lock
/// before it binds a launch.
pub fn rows_cover(
    rows: &[Row],
    session_root: &Path,
    project: &ProjectLookup,
    programs: &[PathBuf],
    mut is_registered_worktree_of: impl FnMut(&Path) -> bool,
) -> bool {
    if programs.is_empty() {
        return false;
    }
    let mut remaining: HashSet<&Path> = programs.iter().map(PathBuf::as_path).collect();
    for row in rows {
        if project_covers(
            &row.project_root,
            row.project_id.as_deref(),
            &row.worktrees,
            session_root,
            project,
            &mut is_registered_worktree_of,
        ) {
            for program in &row.programs {
                remaining.remove(program.as_path());
            }
            if remaining.is_empty() {
                return true;
            }
        }
    }
    false
}

pub(super) fn project_covers(
    grant_root: &Path,
    grant_project_id: Option<&str>,
    worktrees: &[PathBuf],
    session_root: &Path,
    project: &ProjectLookup,
    is_registered_worktree_of: impl FnOnce(&Path) -> bool,
) -> bool {
    if !project.permits(grant_root, grant_project_id) {
        return false;
    }
    let source_root = project.worktree_of();
    let registered_root = project.names_root(grant_root);
    grant_root == session_root
        || (source_root.is_none() && registered_root)
        || (worktrees.iter().any(|tree| tree == session_root)
            && (project.id().is_none() || (registered_root && source_root.is_some()))
            && is_registered_worktree_of(source_root.unwrap_or(grant_root)))
}

/// Every project folder this database records: saved program and door grants
/// (root and worktrees), session launch parameters, macOS permission cards, and
/// standing roots. Another project's sandboxed agents can write there, so a
/// program or PATH folder under one of them cannot be trusted for any
/// project. Tables an older schema lacks contribute nothing.
pub fn known_project_roots(conn: &Connection) -> rusqlite::Result<Vec<PathBuf>> {
    let mut roots = Vec::new();
    for row in list(conn, None)? {
        roots.push(row.project_root);
        roots.extend(row.worktrees);
    }
    super::door_grants::append_project_roots(conn, &mut roots)?;
    for (table, query) in [
        (
            "access_launch_params",
            "SELECT DISTINCT project_root FROM access_launch_params",
        ),
        (
            "macos_permission_cards",
            "SELECT DISTINCT project_root FROM macos_permission_cards",
        ),
        (
            "standing_roots",
            "SELECT resolved_target FROM standing_roots
             UNION SELECT resolved_git_toplevel FROM standing_roots
             WHERE resolved_git_toplevel IS NOT NULL",
        ),
    ] {
        let present: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
            [table],
            |r| r.get(0),
        )?;
        if present {
            let paths = conn
                .prepare(query)?
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            roots.extend(paths.into_iter().map(PathBuf::from));
        }
    }
    roots.sort_unstable();
    roots.dedup();
    Ok(roots)
}

/// Revocation ends future coverage only; this store does not track running tasks.
pub fn revoke(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    Ok(matches!(
        revoke_through(conn, id, None)?,
        Revoke::Revoked(())
    ))
}

/// Revokes always delete. Unlike folder grants, a program grant row is never
/// updated: every approval inserts a new id. A revoke of this id therefore
/// always refers to this approval, and a request time earlier than the save
/// time only means the two clocks disagree, so `requested_at_ms` is ignored.
pub fn revoke_through(
    conn: &Connection,
    id: &str,
    _requested_at_ms: Option<i64>,
) -> rusqlite::Result<Revoke<()>> {
    let (result, compaction) = revoke_committed(conn, id)?;
    super::store_journal::finish_revocation(compaction);
    Ok(result)
}

pub fn revoke_committed(
    conn: &Connection,
    id: &str,
) -> rusqlite::Result<super::store_journal::Revocation<()>> {
    if !id.starts_with("aftg_") || !present(conn)? {
        return Ok((Revoke::NotFound, None));
    }
    super::store_journal::revoke_grant(
        conn,
        super::store_journal::GrantTable::Program,
        id,
        |conn| {
            access_grant_rows::revoke_through(None, None, || {
                conn.execute("DELETE FROM program_grants WHERE id=?1", [id])
                    .map(|count| count != 0)
            })
        },
    )
}

#[cfg(test)]
#[path = "program_grants_tests.rs"]
mod tests;
