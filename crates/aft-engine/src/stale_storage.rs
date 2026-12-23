//! Removes stored data that nothing can use any more: database rows of backup
//! sessions whose folder is gone, expired downloads, and inspect caches of
//! deleted projects.
//!
//! The daemon's and the standalone process's maintenance ticks call
//! [`maybe_spawn`]. Once a minute it starts a thread that does a small part of
//! each cleanup. A cleanup that went through everything rests for an hour.

use crate::config::Config;
use crate::db::{backup_rows, DbMutex};
use crate::inspect::scope_sweep::InspectScopeSweep;
use crate::url_fetch::cache_cleanup::UrlCacheCleanup;
use aft_base::folder_pass::PassTotals;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// How long a cleanup rests after it went through everything.
const REST: Duration = Duration::from_secs(60 * 60);

struct Schedule {
    /// Unset until the first tick, which only sets it: the first minute of a
    /// process belongs to its start.
    next_run: Option<Instant>,
    /// Taken by the thread while it runs, so only one runs at a time.
    work: Option<Work>,
}

static SCHEDULE: Mutex<Schedule> = Mutex::new(Schedule {
    next_run: None,
    work: Some(Work {
        rows_due: None,
        caches: None,
    }),
});

fn schedule() -> MutexGuard<'static, Schedule> {
    SCHEDULE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The cleanups' positions. A cleanup is due when its time is unset or past.
#[derive(Default)]
struct Work {
    rows_due: Option<Instant>,
    /// By cache folder. `None` stands for an empty map.
    caches: Option<HashMap<PathBuf, CacheWork>>,
}

#[derive(Default)]
struct CacheWork {
    downloads: UrlCacheCleanup,
    downloads_due: Option<Instant>,
    inspect: InspectScopeSweep,
    inspect_due: Option<Instant>,
}

/// Puts the positions back when the thread ends, also after a panic or when
/// the thread could not start. A panic loses the positions, not the schedule.
struct Running(Work);

impl Drop for Running {
    fn drop(&mut self) {
        schedule().work = Some(std::mem::take(&mut self.0));
    }
}

/// Start the next run if it is due. `configs` returns the configurations of
/// the projects in memory, whose caches can be outside AFT's storage folder.
pub fn maybe_spawn(db: Option<Arc<DbMutex>>, configs: impl FnOnce() -> Option<Vec<Arc<Config>>>) {
    let Some(db) = db else {
        return;
    };
    let now = Instant::now();
    let mut running = {
        let mut schedule = schedule();
        let due = schedule.next_run.is_some_and(|at| now >= at);
        if schedule.next_run.is_none() || due {
            schedule.next_run = Some(now + crate::db::maintenance_interval());
        }
        if !due {
            return;
        }
        let Some(work) = schedule.work.take() else {
            return;
        };
        Running(work)
    };
    let configs = configs().unwrap_or_default();
    let spawned = std::thread::Builder::new()
        .name("aft-stale-storage".into())
        .spawn(move || run(&mut running.0, &db, &configs));
    if let Err(error) = spawned {
        crate::slog_warn!("could not start stale storage cleanup: {error}");
    }
}

fn run(work: &mut Work, db: &DbMutex, configs: &[Arc<Config>]) {
    // The database is always directly in the storage folder.
    let storage = db.lock().ok().and_then(|conn| {
        conn.path()
            .filter(|path| !path.is_empty())
            .and_then(|path| Path::new(path).parent().map(Path::to_path_buf))
    });
    let Some(storage) = storage else {
        return;
    };
    let caches: BTreeSet<PathBuf> = configs
        .iter()
        .map(|config| crate::root_cache::cache_root(config))
        .chain([storage.clone()])
        .collect();
    run_at(work, db, &storage, &caches, Instant::now());
}

fn run_at(work: &mut Work, db: &DbMutex, storage: &Path, caches: &BTreeSet<PathBuf>, now: Instant) {
    let due = |at: Option<Instant>| at.is_none_or(|at| now >= at);
    // A development build must not change the account's own storage.
    let allowed = |folder: &Path| !crate::production_storage::protected(folder);
    if due(work.rows_due) && allowed(storage) {
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |now| i64::try_from(now.as_millis()).unwrap_or(i64::MAX));
        work.rows_due = match crate::backup::retention::stale_rows::run(db, storage, now_ms) {
            Ok(backup_rows::Run::Unfinished) => None,
            Ok(backup_rows::Run::Finished(_)) => Some(now + REST),
            Err(error) => {
                crate::slog_warn!("backup history rows cleanup failed: {error}");
                Some(now + REST)
            }
        };
    }
    let positions = work.caches.get_or_insert_default();
    positions.retain(|folder, _| caches.contains(folder));
    for folder in caches.iter().filter(|folder| allowed(folder)) {
        let cache = positions.entry(folder.clone()).or_default();
        // A configured cache folder can be on a disk that isn't connected.
        let connected =
            |part: &str| crate::root_cache::check_cache_access(&folder.join(part)).map(drop);
        if due(cache.downloads_due) {
            let ran = connected("url_cache").and_then(|()| cache.downloads.run(folder));
            cache.downloads_due = after_run("expired downloads", ran, now);
        }
        if due(cache.inspect_due) {
            let ran =
                connected("inspect").and_then(|()| cache.inspect.run(&folder.join("inspect")));
            cache.inspect_due = after_run("inspect caches of deleted projects", ran, now);
        }
    }
}

/// Report a finished pass, and return when the next one is due.
fn after_run(
    what: &str,
    ran: std::io::Result<Option<PassTotals>>,
    now: Instant,
) -> Option<Instant> {
    match ran {
        Ok(None) => None,
        Ok(Some(totals)) => {
            totals.log(what);
            Some(now + REST)
        }
        Err(error) => {
            crate::slog_debug!("{what} pass stopped: {error}");
            Some(now + REST)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_identity::project_scope_key;
    use std::fs;

    const EXPIRED: &str = "url_cache/00000000000000aa.md";

    /// Storage with one stale thing of each kind.
    fn make_stale(storage: &Path, db: &DbMutex) -> PathBuf {
        db.lock()
            .unwrap()
            .execute(
                "INSERT INTO backups(harness,session_id,project_key,order_blob,file_path,path_hash,kind,created_at)
                 VALUES ('opencode','gone','p',x'00','/f','h','write',0)",
                [],
            )
            .unwrap();
        let expired = storage.join(EXPIRED);
        fs::create_dir_all(expired.parent().unwrap()).unwrap();
        fs::File::create(&expired)
            .unwrap()
            .set_modified(SystemTime::now() - Duration::from_secs(48 * 60 * 60))
            .unwrap();
        let project = storage.join("project");
        fs::create_dir_all(&project).unwrap();
        let scope = storage.join("inspect").join(project_scope_key(&project));
        drop(crate::inspect::InspectCache::open(storage.join("inspect"), project.clone()).unwrap());
        assert!(scope.is_dir());
        fs::remove_dir_all(project).unwrap();
        scope
    }

    fn is_stale(storage: &Path, db: &DbMutex, scope: &Path) -> [bool; 3] {
        let rows: i64 = db
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM backups", [], |row| row.get(0))
            .unwrap();
        [rows > 0, storage.join(EXPIRED).exists(), scope.exists()]
    }

    #[test]
    fn a_run_removes_every_kind_of_stale_data_and_then_rests_for_an_hour() {
        let folder = tempfile::tempdir().unwrap();
        let storage = folder.path();
        let db = DbMutex::new(crate::db::open(&storage.join("aft.db")).unwrap());
        let caches = BTreeSet::from([storage.to_path_buf()]);
        let mut work = Work::default();
        let start = Instant::now();

        let scope = make_stale(storage, &db);
        assert_eq!(is_stale(storage, &db, &scope), [true; 3]);
        run_at(&mut work, &db, storage, &caches, start);
        assert_eq!(is_stale(storage, &db, &scope), [false; 3]);

        make_stale(storage, &db);
        run_at(&mut work, &db, storage, &caches, start + REST / 2);
        assert_eq!(is_stale(storage, &db, &scope), [true; 3]);
        run_at(&mut work, &db, storage, &caches, start + REST);
        assert_eq!(is_stale(storage, &db, &scope), [false; 3]);
    }
}
