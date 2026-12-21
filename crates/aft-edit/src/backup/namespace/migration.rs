use super::{
    bound_agent, durable_transaction, is_current, lock, set_alias, string, undo, HeadRoute,
    Namespace,
};
use crate::backup::{create_private_durable_dir, hash_session};
use crate::checkpoint::namespace_migration as checkpoints;
use crate::db::{backups, DbMutex};
use crate::durability::{self, AtomicWriteDurability};
use rusqlite::params;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Instant;

const VERSION: u32 = 2;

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

pub(super) fn bind_before(
    root: &Path,
    db: &DbMutex,
    route: &HeadRoute<'_>,
    project_key: &str,
    deadline: Instant,
    max_depth: usize,
) -> Result<(), String> {
    check_deadline(deadline)?;
    let staging_lock = journal(root, route.agent).with_extension("lock");
    create_private_durable_dir(staging_lock.parent().expect("journal directory"))
        .map_err(string)?;
    let _job = crate::fs_lock::try_acquire_once(&staging_lock).map_err(string)?;
    {
        let _agent = lock(root, route.agent, true, deadline)?;
        check_current(db, route)?;
        recover(root, db, route.agent, deadline)?;
    }
    if let Some(agent) = resolved(db, &route.native)? {
        return check_owner(&agent, route.agent);
    }
    let target = Namespace::agent(route.agent);
    let journal = journal(root, route.agent);
    let target_dir = undo::scoped_dir(root, &target);
    let staged_undo = staging(&target_dir);
    let staged_checkpoints = staging(&checkpoints::session_dir(root, &target));
    with_legacy_stores(root, &route.native, &target, deadline, |source_dir| {
        check_deadline(deadline)?;
        for dir in [
            &source_dir,
            &target_dir,
            &checkpoints::session_dir(root, &route.native),
            &checkpoints::session_dir(root, &target),
        ] {
            if pending(dir).map_err(string)? {
                return Err("another undo migration owns this history directory".into());
            }
        }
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
            let _agent = lock(root, route.agent, true, Instant::now())?;
            let _publish = undo::publish_gate(root)?;
            check_current(db, route)?;
            let conn = db.lock().map_err(string)?;
            return durable_transaction(&conn, |tx| set_alias(tx, &route.native, route.agent));
        }
        create_private_durable_dir(&journal).map_err(string)?;
        // Stage each store beside its final directory so publication is an
        // atomic rename even when the stores live on different filesystems.
        let renamed =
            checkpoints::stage(root, &route.native, &target, &staged_checkpoints, deadline)?;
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
            (deadline, max_depth),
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
        check_deadline(deadline)?;
        let bytes = serde_json::to_vec(&plan).map_err(string)?;
        durability::atomic_write(
            &journal.join("plan.json"),
            &bytes,
            AtomicWriteDurability::FileAndDirectory,
        )
        .map_err(string)?;
        check_deadline(deadline)?;
        let _agent = lock(root, route.agent, true, Instant::now())?;
        let publish = undo::publish_gate(root)?;
        check_current(db, route)?;
        let result = (|| {
            plan.reserve(root)?;
            step("prepared")?;
            durable_marker(&journal.join("publishing"))?;
            publish_and_commit(root, db, &plan)
        })();
        drop(publish);
        if let Err(error) = result {
            #[cfg(test)]
            if error.starts_with("interrupted after ") {
                return Err(error);
            }
            finish_recovery(root, db, &journal, &plan)?;
            return Err(error);
        }
        cleanup_committed(root, db, &journal, &plan)
    })
    .inspect_err(|error| {
        // A stage without a prepared plan never became visible as live data.
        if matches!(journal.join("plan.json").try_exists(), Ok(false)) {
            let _ = remove_tree(&staged_undo);
            let _ = remove_tree(&staged_checkpoints);
            let _ = remove_tree(&journal);
        }
        crate::slog_warn!("could not migrate undo history: {error}");
    })
}

pub(super) fn check_deadline(deadline: Instant) -> Result<(), String> {
    if Instant::now() >= deadline {
        Err("undo migration deadline reached".into())
    } else {
        Ok(())
    }
}

fn check_current(db: &DbMutex, route: &HeadRoute<'_>) -> Result<(), String> {
    let conn = db.lock().map_err(string)?;
    if is_current(&conn, route)? {
        Ok(())
    } else {
        Err("undo migration route is no longer current".into())
    }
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

fn recover(root: &Path, db: &DbMutex, agent: &str, deadline: Instant) -> Result<(), String> {
    let journal = journal(root, agent);
    remove_tree(&journal.with_extension("cleaned"))?;
    let bytes = match fs::read(journal.join("plan.json")) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let target = Namespace::agent(agent);
            remove_tree(&staging(&undo::scoped_dir(root, &target)))?;
            remove_tree(&staging(&checkpoints::session_dir(root, &target)))?;
            return remove_journal(&journal);
        }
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
    with_legacy_stores(root, &plan.native, &target, deadline, |_| {
        finish_recovery(root, db, &journal, &plan)
    })
}

fn with_legacy_stores<T>(
    root: &Path,
    native: &Namespace,
    target: &Namespace,
    deadline: Instant,
    run: impl FnOnce(PathBuf) -> Result<T, String>,
) -> Result<T, String> {
    let _native = super::lock_native(root, native, deadline)?;
    checkpoints::locked(root, native, deadline, || {
        undo::locked(root, native, target, deadline, run)
    })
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

    fn fenced_dirs(&self, root: &Path) -> BTreeSet<PathBuf> {
        let target = Namespace::agent(&self.agent);
        BTreeSet::from([
            self.source_dir(root),
            undo::scoped_dir(root, &self.native),
            undo::scoped_dir(root, &target),
            checkpoints::session_dir(root, &self.native),
            checkpoints::session_dir(root, &target),
        ])
    }

    fn reserve(&self, root: &Path) -> Result<(), String> {
        for dir in self.fenced_dirs(root) {
            create_private_durable_dir(dir.parent().expect("history parent")).map_err(string)?;
            durability::atomic_write(
                &reservation(&dir),
                self.agent.as_bytes(),
                AtomicWriteDurability::FileAndDirectory,
            )
            .map_err(string)?;
        }
        Ok(())
    }

    fn release(&self, root: &Path) -> Result<(), String> {
        for dir in self.fenced_dirs(root) {
            release_dir(&dir)?;
        }
        Ok(())
    }
}

fn release_dir(dir: &Path) -> Result<(), String> {
    let path = reservation(dir);
    match fs::remove_file(&path) {
        Ok(()) => durability::sync_dir(path.parent().expect("reservation parent")).map_err(string),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(string(error)),
    }
}

fn reservation(dir: &Path) -> PathBuf {
    let hash = dir
        .file_name()
        .expect("history session hash")
        .to_string_lossy();
    dir.with_file_name(format!(".history-reserved-{hash}"))
}

pub(in crate::backup) fn pending(dir: &Path) -> std::io::Result<bool> {
    reservation(dir).try_exists()
}

fn publish_and_commit(root: &Path, db: &DbMutex, plan: &Plan) -> Result<(), String> {
    let target = Namespace::agent(&plan.agent);
    let target_undo = undo::scoped_dir(root, &target);
    let target_checkpoints = checkpoints::session_dir(root, &target);
    if resolved(db, &plan.native)?.is_some() {
        return Err("native session became bound during undo migration".into());
    }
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
    durable_transaction(&conn, |tx| {
        if let Some(rows) = &plan.undo {
            tx.execute(
                "DELETE FROM backups WHERE harness = ?1 AND session_id = ?2",
                params![target.segment, target.session],
            )
            .map_err(string)?;
            for row in rows {
                backups::insert_backup(tx, row).map_err(string)?;
            }
        }
        tx.execute(
            "DELETE FROM backups WHERE harness = ?1 AND session_id = ?2",
            params![plan.native.segment, plan.native.session],
        )
        .map_err(string)?;
        set_alias(tx, &plan.native, &plan.agent)?;
        #[cfg(test)]
        tests::observe_commit(tx)?;
        Ok(())
    })?;
    step("committed")?;
    Ok(())
}

fn finish_recovery(root: &Path, db: &DbMutex, journal: &Path, plan: &Plan) -> Result<(), String> {
    if let Some(owner) = resolved(db, &plan.native)? {
        check_owner(&owner, &plan.agent)?;
        return cleanup_committed(root, db, journal, plan);
    }
    let target = Namespace::agent(&plan.agent);
    let undo = undo::scoped_dir(root, &target);
    let checkpoints = checkpoints::session_dir(root, &target);
    let rolled_back = journal.join("rolled-back");
    if journal.join("publishing").try_exists().map_err(string)?
        && !rolled_back.try_exists().map_err(string)?
    {
        let _publish = undo::publish_gate(root)?;
        if plan.undo.is_some() {
            rollback(&undo::stage_dir(&staging(&undo), &target), &undo)?;
        }
        if plan.checkpoints {
            rollback(&staging(&checkpoints), &checkpoints)?;
        }
        durable_marker(&rolled_back)?;
    }
    plan.release(root)?;
    remove_tree(&staging(&undo))?;
    remove_tree(&staging(&checkpoints))?;
    remove_journal(journal)
}

fn rollback(staged: &Path, live: &Path) -> Result<(), String> {
    let previous = previous(live);
    // Move the uncommitted generation back to its staging path first. That
    // path is the replay marker if a crash interrupts restoring the old one.
    if !staged.try_exists().map_err(string)? && live.try_exists().map_err(string)? {
        rename(live, staged)?;
    }
    if previous.try_exists().map_err(string)? {
        rename(&previous, live)?;
    }
    Ok(())
}

fn cleanup_committed(
    root: &Path,
    _db: &DbMutex,
    journal: &Path,
    plan: &Plan,
) -> Result<(), String> {
    let target = Namespace::agent(&plan.agent);
    let target_undo = undo::scoped_dir(root, &target);
    let target_checkpoints = checkpoints::session_dir(root, &target);
    let cleaned = journal.join("cleaned");
    // The target generation is authoritative after commit. A cleanup error
    // in the retired source must not lock the current agent out of it.
    release_dir(&target_undo)?;
    release_dir(&target_checkpoints)?;
    if !cleaned.try_exists().map_err(string)? {
        remove_tree(&plan.source_dir(root))?;
        remove_tree(&checkpoints::session_dir(root, &plan.native))?;
        #[cfg(test)]
        tests::simulate_power_loss_after_source_deletes(_db, plan)?;
        remove_tree(&previous(&target_undo))?;
        remove_tree(&previous(&target_checkpoints))?;
        remove_tree(&staging(&target_undo))?;
        durable_marker(&cleaned)?;
    }
    for (old, new) in &plan.renamed {
        crate::slog_info!(
            "migrated checkpoint {:?} as {:?} from session {:?}",
            old,
            new,
            plan.native.session
        );
    }
    plan.release(root)?;
    remove_journal(journal)
}

fn durable_marker(path: &Path) -> Result<(), String> {
    durability::atomic_write(path, b"", AtomicWriteDurability::FileAndDirectory).map_err(string)
}

fn remove_journal(journal: &Path) -> Result<(), String> {
    if journal.try_exists().map_err(string)? {
        let cleaned = journal.with_extension("cleaned");
        rename(journal, &cleaned)?;
        remove_tree(&cleaned)?;
    }
    Ok(())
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
    } else {
        return Err("prepared history is missing".into());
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
