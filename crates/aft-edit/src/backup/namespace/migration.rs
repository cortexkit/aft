use super::{bound_agent, set_alias, string, undo, HeadRoute, Namespace};
use crate::backup::{create_private_durable_dir, hash_session};
use crate::checkpoint::namespace_migration as checkpoints;
use crate::db::{backups, DbMutex};
use crate::durability::{self, AtomicWriteDurability};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const VERSION: u32 = 1;

#[cfg(test)]
mod tests;

#[derive(Serialize, Deserialize)]
struct Plan {
    version: u32,
    native: Namespace,
    agent: String,
    unscoped: bool,
    undo: Option<Vec<backups::BackupRow>>,
    checkpoints: bool,
    renamed: BTreeMap<String, String>,
}

fn journal(root: &Path, agent: &str) -> PathBuf {
    root.join(super::AGENT_SEGMENT)
        .join(".history-migrations")
        .join(hash_session(agent))
}

fn staging(live: &Path) -> PathBuf {
    let hash = live
        .file_name()
        .expect("history session hash")
        .to_string_lossy();
    live.with_file_name(".migration")
        .join(format!("stage-{hash}"))
}

fn previous(live: &Path) -> PathBuf {
    let hash = live
        .file_name()
        .expect("history session hash")
        .to_string_lossy();
    live.with_file_name(".migration")
        .join(format!("previous-{hash}"))
}

pub(super) fn bind(
    root: &Path,
    db: &DbMutex,
    route: &HeadRoute<'_>,
    project_key: &str,
) -> Result<(), String> {
    resume(root, db, route.agent)?;
    if let Some(agent) = resolved(db, &route.native)? {
        return check_owner(&agent, route.agent);
    }
    let target = Namespace::agent(route.agent);
    let journal = journal(root, route.agent);
    let source_dir = undo::directory(root, &route.native);
    let target_dir = undo::scoped_dir(root, &target);
    with_legacy_stores(
        root,
        &route.native,
        source_dir.clone(),
        target_dir.clone(),
        || {
            if let Some(agent) = resolved(db, &route.native)? {
                return check_owner(&agent, route.agent);
            }
            let rows = {
                let conn = db.lock().map_err(string)?;
                backups::list_session_backups(&conn, &route.native.segment, &route.native.session)
                    .map_err(string)?
            };
            if rows.is_empty()
                && !source_dir.try_exists().map_err(string)?
                && !checkpoints::session_dir(root, &route.native)
                    .try_exists()
                    .map_err(string)?
            {
                let conn = db.lock().map_err(string)?;
                return set_alias(&conn, &route.native, route.agent);
            }
            remove_tree(&journal)?;
            create_private_durable_dir(&journal).map_err(string)?;
            // Stage each store beside its final directory so publication is an
            // atomic rename even when the stores live on different filesystems.
            let staged_undo = staging(&target_dir);
            let staged_checkpoints = staging(&checkpoints::session_dir(root, &target));
            remove_tree(&staged_undo)?;
            remove_tree(&staged_checkpoints)?;
            let renamed = checkpoints::stage(root, &route.native, &target, &staged_checkpoints)?;
            let target_rows = {
                let conn = db.lock().map_err(string)?;
                backups::list_session_backups(&conn, &target.segment, &target.session)
                    .map_err(string)?
            };
            let undo = undo::stage(
                root,
                [&route.native, &target],
                [rows, target_rows],
                &staged_undo,
                &renamed,
                project_key,
            )?;
            let plan = Plan {
                version: VERSION,
                native: route.native.clone(),
                agent: route.agent.to_owned(),
                unscoped: source_dir != undo::scoped_dir(root, &route.native),
                undo,
                checkpoints: staged_checkpoints.is_dir(),
                renamed,
            };
            let bytes = serde_json::to_vec(&plan).map_err(string)?;
            durability::atomic_write(
                &journal.join("plan.json"),
                &bytes,
                AtomicWriteDurability::FileAndDirectory,
            )
            .map_err(string)?;
            step("prepared")?;
            finish(root, db, &journal, &plan)
        },
    )
}

fn check_owner(bound: &str, agent: &str) -> Result<(), String> {
    if bound == agent {
        Ok(())
    } else {
        Err("native session is already bound to another agent".into())
    }
}

fn resolved(db: &DbMutex, native: &Namespace) -> Result<Option<String>, String> {
    let conn = db.lock().map_err(string)?;
    bound_agent(&conn, native)
}

pub(super) fn resume(root: &Path, db: &DbMutex, agent: &str) -> Result<(), String> {
    let journal = journal(root, agent);
    let bytes = match fs::read(journal.join("plan.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(string(error)),
    };
    let plan: Plan = serde_json::from_slice(&bytes).map_err(string)?;
    if plan.version != VERSION
        || plan.agent != agent
        || !crate::harness::is_safe_name_part(&plan.native.segment)
        || plan.native.segment == super::AGENT_SEGMENT
    {
        return Err("unrecognized undo migration journal".into());
    }
    let target = Namespace::agent(agent);
    with_legacy_stores(
        root,
        &plan.native,
        plan.source_dir(root),
        undo::scoped_dir(root, &target),
        || finish(root, db, &journal, &plan),
    )
}

fn with_legacy_stores<T>(
    root: &Path,
    native: &Namespace,
    source: PathBuf,
    target: PathBuf,
    run: impl FnOnce() -> Result<T, String>,
) -> Result<T, String> {
    let dir = root.join(super::AGENT_SEGMENT).join(".history-locks");
    let key = hash_session(&format!("{}:{}", native.segment, native.session));
    let _native =
        crate::fs_lock::try_acquire(&dir.join(format!("native-{key}")), Duration::from_secs(5))
            .map_err(string)?;
    checkpoints::locked(root, native, || undo::locked(root, &[source, target], run))
}

impl Plan {
    fn source_dir(&self, root: &Path) -> PathBuf {
        if self.unscoped {
            root.join("backups")
                .join(hash_session(&self.native.session))
        } else {
            undo::scoped_dir(root, &self.native)
        }
    }
}

fn finish(root: &Path, db: &DbMutex, journal: &Path, plan: &Plan) -> Result<(), String> {
    let target = Namespace::agent(&plan.agent);
    let target_undo = undo::scoped_dir(root, &target);
    let target_checkpoints = checkpoints::session_dir(root, &target);
    let bound = resolved(db, &plan.native)?;
    if let Some(bound) = bound {
        check_owner(&bound, &plan.agent)?;
    } else {
        if plan.undo.is_some() {
            publish(
                &undo::stage_dir(&staging(&target_undo), &target),
                &target_undo,
                &previous(&target_undo),
            )?;
        }
        step("undo published")?;
        if plan.checkpoints {
            publish(
                &staging(&target_checkpoints),
                &target_checkpoints,
                &previous(&target_checkpoints),
            )?;
        }
        step("checkpoints published")?;
        let conn = db.lock().map_err(string)?;
        let tx = conn.unchecked_transaction().map_err(string)?;
        if let Some(rows) = &plan.undo {
            tx.execute(
                "DELETE FROM backups WHERE harness = ?1 AND session_id = ?2",
                params![target.segment, target.session],
            )
            .map_err(string)?;
            for row in rows {
                backups::insert_backup(&tx, row).map_err(string)?;
            }
        }
        tx.execute(
            "DELETE FROM backups WHERE harness = ?1 AND session_id = ?2",
            params![plan.native.segment, plan.native.session],
        )
        .map_err(string)?;
        set_alias(&tx, &plan.native, &plan.agent)?;
        tx.commit().map_err(string)?;
        step("committed")?;
    }
    // The alias is the commit marker. If cleanup was interrupted, only unlink
    // the superseded source and staging trees; never publish the plan again.
    remove_tree(&plan.source_dir(root))?;
    remove_tree(&checkpoints::session_dir(root, &plan.native))?;
    remove_tree(&previous(&target_undo))?;
    remove_tree(&previous(&target_checkpoints))?;
    remove_tree(&staging(&target_undo))?;
    for (old, new) in &plan.renamed {
        crate::slog_info!(
            "migrated checkpoint {:?} as {:?} from session {:?}",
            old,
            new,
            plan.native.session
        );
    }
    remove_tree(journal)
}

fn publish(staged: &Path, live: &Path, previous: &Path) -> Result<(), String> {
    let parent = live.parent().expect("history parent");
    create_private_durable_dir(parent).map_err(string)?;
    if staged.try_exists().map_err(string)? {
        if live.try_exists().map_err(string)? {
            if previous.try_exists().map_err(string)? {
                return Err("both live and previous history exist before publication".into());
            }
            create_private_durable_dir(previous.parent().expect("migration parent"))
                .map_err(string)?;
            rename(live, previous)?;
            step("previous history parked")?;
        }
        rename(staged, live)?;
    } else if !live.is_dir() {
        return Err("prepared and published history both missing".into());
    }
    // A restart can observe a rename whose directory sync did not finish.
    durability::sync_dir(parent).map_err(string)?;
    durability::sync_dir(staged.parent().expect("stage parent")).map_err(string)
}

fn rename(from: &Path, to: &Path) -> Result<(), String> {
    fs::rename(from, to).map_err(string)?;
    durability::sync_dir(from.parent().expect("source parent")).map_err(string)?;
    durability::sync_dir(to.parent().expect("target parent")).map_err(string)
}

fn remove_tree(path: &Path) -> Result<(), String> {
    match fs::remove_dir_all(path) {
        Ok(()) => durability::sync_dir(path.parent().expect("tree parent")).map_err(string),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(string(error)),
    }
}

#[cfg(test)]
thread_local! {
    static INTERRUPT: std::cell::Cell<Option<&'static str>> = const { std::cell::Cell::new(None) };
}

fn step(_step: &'static str) -> Result<(), String> {
    #[cfg(test)]
    if INTERRUPT.get() == Some(_step) {
        INTERRUPT.set(None);
        return Err(format!("interrupted after {_step}"));
    }
    Ok(())
}
