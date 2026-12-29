//! Removes stored data that nothing uses any more: undo history of sessions
//! unused for 72 hours, database rows of backup sessions whose folder is gone,
//! expired downloads, and inspect caches of deleted projects.
//!
//! The daemon's and the standalone process's maintenance ticks call
//! [`maybe_spawn`]. Once a minute it starts a thread that does a small part of
//! each cleanup. A cleanup that went through everything rests for an hour.

use crate::backup::retention::{self, SessionSweep};
use crate::config::Config;
use crate::db::{backup_rows, DbMutex};
use crate::inspect::scope_sweep::InspectScopeSweep;
use crate::url_fetch::cache_cleanup::UrlCacheCleanup;
use aft_base::clock_pass::Pass;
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
        sessions: None,
        sessions_due: None,
        rows_due: None,
        caches: None,
        #[cfg(target_os = "linux")]
        images_due: None,
    }),
});

fn schedule() -> MutexGuard<'static, Schedule> {
    SCHEDULE.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The cleanups' positions. A cleanup is due when its time is unset or past.
#[derive(Default)]
struct Work {
    /// `None` stands for a sweep at the start of a pass.
    sessions: Option<SessionSweep>,
    sessions_due: Option<Instant>,
    rows_due: Option<Instant>,
    /// By cache folder. `None` stands for an empty map.
    caches: Option<HashMap<PathBuf, CacheWork>>,
    #[cfg(target_os = "linux")]
    images_due: Option<Instant>,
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
    let Some(storage) = db.storage_dir() else {
        return;
    };
    let caches: BTreeSet<PathBuf> = configs
        .iter()
        .map(|config| crate::root_cache::cache_root(config))
        .chain([storage.to_path_buf()])
        .collect();
    run_at(work, db, storage, &caches, Instant::now());
}

fn run_at(work: &mut Work, db: &DbMutex, storage: &Path, caches: &BTreeSet<PathBuf>, now: Instant) {
    let wall = SystemTime::now();
    let due = |at: Option<Instant>| at.is_none_or(|at| now >= at);
    // A development build must not change the account's own storage.
    let allowed = |folder: &Path| !crate::production_storage::protected(folder);
    #[cfg(target_os = "linux")]
    if due(work.images_due) && allowed(storage) {
        if let Err(error) = aft_base::pinned_executable::ImageCleanup::run(storage) {
            tracing::debug!(error = %error, "could not look for unused copies of the AFT program");
        }
        work.images_due = Some(now + REST);
    }
    if due(work.sessions_due) && allowed(storage) {
        let ran = work
            .sessions
            .get_or_insert_default()
            .run_at(db, storage, wall);
        work.sessions_due = match ran {
            Ok(None) => None,
            Ok(Some(totals)) => {
                totals.log("undo history of unused sessions");
                Some(now + REST)
            }
            Err(_) => Some(now + REST),
        };
    }
    if due(work.rows_due) && allowed(storage) {
        let now_ms = wall
            .duration_since(UNIX_EPOCH)
            .map_or(0, |now| i64::try_from(now.as_millis()).unwrap_or(i64::MAX));
        let pass = Pass::UndoRows;
        work.rows_due = match retention::stale_rows::run(db, storage, now_ms) {
            Ok(backup_rows::Run::Unfinished) => None,
            Ok(backup_rows::Run::Finished(_)) => {
                pass.succeeded(wall);
                Some(now + REST)
            }
            Err(error) => {
                pass.failed(error);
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
            cache.downloads_due = after_run(Pass::Downloads, "expired downloads", ran, now, wall);
        }
        if due(cache.inspect_due) {
            let ran =
                connected("inspect").and_then(|()| cache.inspect.run(&folder.join("inspect")));
            cache.inspect_due = after_run(
                Pass::InspectCaches,
                "inspect caches of deleted projects",
                ran,
                now,
                wall,
            );
        }
    }
}

/// Report a finished pass, and return when the next one is due.
fn after_run(
    pass: Pass,
    what: &str,
    ran: std::io::Result<Option<PassTotals>>,
    now: Instant,
    wall: SystemTime,
) -> Option<Instant> {
    match ran {
        Ok(None) => None,
        Ok(Some(totals)) => {
            totals.log(what);
            pass.succeeded(wall);
            Some(now + REST)
        }
        Err(error) => {
            pass.failed(error);
            Some(now + REST)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backup::BackupStore;
    use crate::harness::Harness;
    use crate::path_identity::project_scope_key;
    use std::fs;
    use std::io::Write;

    const EXPIRED: &str = "url_cache/00000000000000aa.md";
    const UNUSED: &str = "opencode/backups/unused";

    /// Write a session's marker as a use `hours` ago left it.
    fn mark_used(session: &Path, hours: u64) {
        let at = SystemTime::now() - Duration::from_secs(hours * 60 * 60);
        let secs = at.duration_since(UNIX_EPOCH).unwrap().as_secs();
        fs::create_dir_all(session).unwrap();
        let mut marker = fs::File::create(session.join("session.json")).unwrap();
        write!(marker, r#"{{"last_accessed":{secs}}}"#).unwrap();
        marker.set_modified(at).unwrap();
    }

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
        mark_used(&storage.join(UNUSED), 73);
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

    fn is_stale(storage: &Path, db: &DbMutex, scope: &Path) -> [bool; 4] {
        let rows: i64 = db
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM backups", [], |row| row.get(0))
            .unwrap();
        [
            rows > 0,
            storage.join(UNUSED).exists(),
            storage.join(EXPIRED).exists(),
            scope.exists(),
        ]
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
        assert_eq!(is_stale(storage, &db, &scope), [true; 4]);
        run_at(&mut work, &db, storage, &caches, start);
        assert_eq!(is_stale(storage, &db, &scope), [false; 4]);

        make_stale(storage, &db);
        run_at(&mut work, &db, storage, &caches, start + REST / 2);
        assert_eq!(is_stale(storage, &db, &scope), [true; 4]);
        run_at(&mut work, &db, storage, &caches, start + REST);
        assert_eq!(is_stale(storage, &db, &scope), [false; 4]);
    }

    #[test]
    fn a_session_that_goes_stale_after_the_first_pass_is_removed_by_a_later_one() {
        let folder = tempfile::tempdir().unwrap();
        let storage = folder.path();
        let db = DbMutex::new(crate::db::open(&storage.join("aft.db")).unwrap());
        let caches = BTreeSet::from([storage.to_path_buf()]);
        let mut work = Work::default();
        let start = Instant::now();
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("file");
        fs::write(&file, "content").unwrap();
        let mut store = BackupStore::new();
        store.set_storage_dir_for_harness(storage.to_path_buf(), Harness::Opencode);
        let backups = storage.join("opencode/backups");
        store.set_temp_path_policy_for_tests(false);
        let session_folder = |store: &mut BackupStore, session: &str| {
            store.snapshot(session, &file, "edit").unwrap().unwrap();
            fs::read_dir(&backups)
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| {
                    fs::read_to_string(path.join("session.json"))
                        .is_ok_and(|marker| marker.contains(session))
                })
                .unwrap()
        };
        let idle = session_folder(&mut store, "idle");
        let used = session_folder(&mut store, "used");

        run_at(&mut work, &db, storage, &caches, start);
        assert!(idle.is_dir() && used.is_dir());

        mark_used(&idle, 73);
        mark_used(&used, 73);
        session_folder(&mut store, "used");
        // Still resting.
        run_at(&mut work, &db, storage, &caches, start + REST / 2);
        assert!(idle.is_dir());
        run_at(&mut work, &db, storage, &caches, start + REST);
        assert!(!idle.exists());
        assert!(used.is_dir());
        assert_eq!(store.try_history("used", &file).unwrap().len(), 2);
    }

    #[cfg(debug_assertions)]
    #[test]
    fn a_development_build_leaves_the_accounts_own_storage_alone() {
        let folder = tempfile::tempdir().unwrap();
        let storage = folder.path();
        let db = DbMutex::new(crate::db::open(&storage.join("aft.db")).unwrap());
        let caches = BTreeSet::from([storage.to_path_buf()]);
        let scope = make_stale(storage, &db);
        crate::production_storage::with_test_account(storage, false, || {
            run_at(&mut Work::default(), &db, storage, &caches, Instant::now());
        });
        assert_eq!(is_stale(storage, &db, &scope), [true; 4]);
    }
}
