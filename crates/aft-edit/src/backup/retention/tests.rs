use super::*;
use crate::harness::Harness;
use std::sync::mpsc;

const HOUR: u64 = 60 * 60;

type Hook = Box<dyn FnOnce() + Send>;
static BEFORE_RECHECK: LazyLock<Mutex<HashMap<PathBuf, Hook>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
type DetachedHook = Box<dyn FnOnce(&Path) + Send>;
static AFTER_DETACH: LazyLock<Mutex<HashMap<PathBuf, DetachedHook>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(super) fn after_detach(dir: &Path, retired: &Path) {
    let hook = AFTER_DETACH.lock().unwrap().remove(dir);
    if let Some(hook) = hook {
        hook(retired);
    }
}

pub(super) fn before_recheck(dir: &Path) {
    let hook = BEFORE_RECHECK.lock().unwrap().remove(dir);
    if let Some(hook) = hook {
        hook();
    }
}

/// Write a session's marker as a use at `timestamp` left it.
fn write_marker(dir: &Path, content: &str, timestamp: u64) {
    fs::create_dir_all(dir).unwrap();
    let marker = dir.join("session.json");
    fs::write(&marker, content).unwrap();
    fs::File::options()
        .write(true)
        .open(marker)
        .unwrap()
        .set_modified(UNIX_EPOCH + Duration::from_secs(timestamp))
        .unwrap();
}

fn mark(dir: &Path, timestamp: u64) {
    write_marker(
        dir,
        &format!(r#"{{"last_accessed":{timestamp}}}"#),
        timestamp,
    );
}

/// Let the session look unused for `hours`.
fn age(store: &BackupStore, session: &str, hours: u64) {
    let used = current_timestamp() - hours * HOUR;
    let marker = serde_json::json!({"session_id": session, "last_accessed": used});
    let dir = store.session_dir(session).unwrap();
    write_marker(&dir, &marker.to_string(), used);
}

fn open_store(storage: &Path) -> BackupStore {
    let mut store = BackupStore::new();
    store.set_storage_dir_for_harness(storage.into(), Harness::Opencode);
    store
}

fn database(storage: &Path) -> DbMutex {
    DbMutex::new(crate::db::open(&storage.join("aft.db")).unwrap())
}

/// One whole pass, in as many runs as it needs.
fn sweep(storage: &Path) -> PassTotals {
    let db = database(storage);
    let mut sweep = SessionSweep::default();
    (0..100)
        .find_map(|_| sweep.run(&db, storage).unwrap())
        .expect("the pass never ended")
}

fn totals(examined: u64, removed: u64) -> PassTotals {
    PassTotals { examined, removed }
}

#[test]
fn clock_pass_undo_retention_skips_a_large_jump_then_resumes() {
    let storage = tempfile::tempdir().unwrap();
    let store = open_store(storage.path());
    let dir = store.session_dir("recent-before-jump").unwrap();
    let baseline = 90 * 24 * HOUR;
    mark(&dir, baseline);
    let db = database(storage.path());
    let mut sweep = SessionSweep::default();
    let run = |sweep: &mut SessionSweep, secs| {
        sweep
            .run_at(&db, storage.path(), UNIX_EPOCH + Duration::from_secs(secs))
            .unwrap()
    };
    assert_eq!(run(&mut sweep, baseline), Some(totals(1, 0)));
    let future = baseline + 31 * 24 * HOUR;
    assert_eq!(run(&mut sweep, future), None);
    assert!(dir.is_dir());
    assert_eq!(run(&mut sweep, future), Some(totals(1, 1)));
    assert!(!dir.exists());
}

#[test]
fn fresh_missing_and_unreadable_ages_never_open_session_gates_or_leases() {
    let storage = tempfile::tempdir().unwrap();
    let store = open_store(storage.path());
    let backups = store.backups_dir().unwrap();
    for name in ["fresh", "missing", "malformed", "legacy"] {
        let dir = backups.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".locks"), "not a directory").unwrap();
        match name {
            "fresh" => mark(&dir, current_timestamp() - 71 * HOUR),
            "malformed" => write_marker(&dir, "{", 1),
            "legacy" => {
                mark(&dir, 1);
                fs::write(dir.join("meta.json"), "{}").unwrap();
            }
            _ => {}
        }
    }
    assert_eq!(sweep(storage.path()), totals(4, 0));
    assert_eq!(fs::read_dir(&backups).unwrap().count(), 4, "no gate files");
}

#[test]
fn a_recently_written_marker_is_not_even_opened() {
    let storage = tempfile::tempdir().unwrap();
    let store = open_store(storage.path());
    let dir = store.session_dir("recent").unwrap();
    // The old time in the marker would remove the session if it were read.
    write_marker(&dir, r#"{"last_accessed":1}"#, current_timestamp());
    assert_eq!(sweep(storage.path()), totals(1, 0));
    write_marker(&dir, r#"{"last_accessed":1}"#, 1);
    assert_eq!(sweep(storage.path()), totals(1, 1));
}

/// A session with one edit that undo can take back.
fn edited_session(store: &mut BackupStore, session: &str, path: &Path) {
    fs::write(path, "before").unwrap();
    store
        .snapshot_with_op(session, path, "edit", Some("op"))
        .unwrap()
        .unwrap();
    fs::write(path, "after").unwrap();
    store.record_post_mutation_states();
}

#[test]
fn undo_history_stays_for_72_hours() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let path = project.path().join("edited");
    let mut store = open_store(storage.path());
    for hours in [30, 71] {
        edited_session(&mut store, "idle", &path);
        age(&store, "idle", hours);
        assert_eq!(sweep(storage.path()), totals(1, 0), "{hours} hours");
        store.restore_latest("idle", &path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "before");
    }
    age(&store, "idle", 73);
    assert_eq!(sweep(storage.path()), totals(1, 1));

    // The process still knows the removed session, which starts anew.
    edited_session(&mut store, "idle", &path);
    assert_eq!(store.try_history("idle", &path).unwrap().len(), 1);
    assert_eq!(sweep(storage.path()), totals(1, 0));
    store.restore_latest("idle", &path).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "before");
}

#[test]
fn an_undo_that_waits_for_a_decision_keeps_its_history() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let path = project.path().join("edited");
    let mut store = open_store(storage.path());
    edited_session(&mut store, "asked", &path);
    age(&store, "asked", 73);
    store.plan_last_operation("asked").unwrap();
    assert_eq!(sweep(storage.path()), totals(1, 0));
    store.restore_last_operation("asked").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "before");
}

#[test]
fn a_pass_spreads_over_short_runs_and_every_harness() {
    let storage = tempfile::tempdir().unwrap();
    let db = database(storage.path());
    let folder =
        |harness: &str, name: String| storage.path().join(harness).join("backups").join(name);
    let names = ["opencode", "agent", "not a harness"];
    for harness in names {
        for index in 0..12 {
            let used = if index % 2 == 0 {
                1
            } else {
                current_timestamp()
            };
            mark(&folder(harness, format!("session-{index}")), used);
        }
    }
    let left = || {
        let count = |harness: &str| fs::read_dir(folder(harness, String::new())).unwrap();
        names.map(|harness| {
            count(harness)
                .filter(|entry| entry.as_ref().unwrap().file_type().unwrap().is_dir())
                .count()
        })
    };
    let mut sweep = SessionSweep::default();
    let mut run = |limit| {
        let before: usize = left().iter().sum();
        let ran = sweep
            .run_limited(&db, storage.path(), limit, Duration::from_secs(60))
            .unwrap();
        (ran, before - left().iter().sum::<usize>())
    };
    let mut runs = 0;
    let done = loop {
        runs += 1;
        assert!(runs < 100);
        let (ran, removed) = run(5);
        assert!(removed <= 5, "{removed}");
        if let Some(done) = ran {
            break done;
        }
    };
    assert_eq!(done, totals(24, 12));
    assert!(runs >= 5, "{runs}");
    assert_eq!(left(), [6, 6, 12]);
    // The next pass starts over.
    assert_eq!(run(1_000), (Some(totals(12, 0)), 0));
}

#[test]
fn a_session_too_large_for_one_run_is_finished_by_the_next() {
    let storage = tempfile::tempdir().unwrap();
    let store = open_store(storage.path());
    let db = database(storage.path());
    let stale = store.session_dir("large").unwrap();
    mark(&stale, 1);
    fs::create_dir(stale.join("stack")).unwrap();
    let budget = Duration::from_secs(2);
    let (send, receive) = mpsc::channel();
    AFTER_DETACH.lock().unwrap().insert(
        stale.clone(),
        Box::new(move |retired| {
            send.send(retired.to_owned()).unwrap();
            std::thread::sleep(budget);
        }),
    );
    let mut sweep = SessionSweep::default();
    let first = sweep.run_limited(&db, storage.path(), RUN_LIMIT, budget);
    assert_eq!(first.unwrap(), None);
    let retired = receive.try_recv().unwrap();
    assert!(!stale.exists());
    assert!(retired.join("stack").is_dir());
    // A run that may look at no other folder still finishes the removal.
    let mut finish = |limit| {
        let run = sweep.run_limited(&db, storage.path(), limit, Duration::from_secs(60));
        run.unwrap()
    };
    assert_eq!(finish(0), None);
    assert!(!retired.exists());
    assert_eq!(finish(RUN_LIMIT), Some(totals(1, 1)));
}

#[test]
fn an_active_stack_lease_keeps_a_stale_session() {
    let storage = tempfile::tempdir().unwrap();
    let writer = open_store(storage.path());
    let session = "paused-writer";
    let key = storage.path().join("source.txt");
    let lock = writer.acquire_stack_disk_lock(session, &key).unwrap();
    age(&writer, session, 73);
    let session_dir = writer.session_dir(session).unwrap();
    let lock_path = lock.as_ref().unwrap().path().to_path_buf();
    let epoch = lock.as_ref().unwrap().writer_epoch().to_owned();
    assert_eq!(sweep(storage.path()), totals(1, 0));
    assert!(session_dir.exists());
    assert!(matches!(
        crate::fs_lock::try_acquire_once(&lock_path),
        Err(crate::fs_lock::AcquireError::Timeout)
    ));
    let metadata: serde_json::Value =
        serde_json::from_slice(&crate::fs_lock::read_lease_settled(&lock_path).unwrap()).unwrap();
    assert_eq!(metadata["writer_epoch"].as_str(), Some(epoch.as_str()));
    drop(lock);
    assert_eq!(sweep(storage.path()), totals(1, 1));
    assert!(!session_dir.exists());
}

#[test]
fn refresh_after_prefilter_wins_under_namespace_and_session_gates() {
    let storage = tempfile::tempdir().unwrap();
    let store = open_store(storage.path());
    let dir = store.session_dir("refreshed").unwrap();
    mark(&dir, 1);
    let root = storage.path().to_owned();
    let refreshed = dir.clone();
    BEFORE_RECHECK.lock().unwrap().insert(
        dir.clone(),
        Box::new(move || {
            assert!(backup_namespace_gate(&root, None).unwrap().is_none());
            assert!(session_gc_gate(&refreshed, false).unwrap().is_none());
            mark(&refreshed, current_timestamp());
        }),
    );
    sweep(storage.path());
    assert!(BackupStore::read_session_last_accessed(&dir).unwrap() > 1);
}

#[test]
fn colliding_edit_records_post_state_while_detached_removal_is_parked() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let path = project.path().join("edited");
    fs::write(&path, "before").unwrap();
    let mut store = open_store(storage.path());
    let live = store.session_dir("live").unwrap();
    let stripe = session_gc_lock_path(&live);
    let stale = (0..1024)
        .map(|i| store.session_dir(&format!("expired-{i}")).unwrap())
        .find(|dir| *dir != live && session_gc_lock_path(dir) == stripe)
        .expect("a different session hashing to the same stripe");
    mark(&stale, 1);
    fs::write(stale.join("payload"), "old").unwrap();
    let (entered, held) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let timeout = Duration::from_secs(15);
    AFTER_DETACH.lock().unwrap().insert(
        stale.clone(),
        Box::new(move |retired| {
            entered.send(retired.to_owned()).unwrap();
            resume
                .recv_timeout(timeout)
                .expect("edit waited for removal");
        }),
    );
    store.snapshot("live", &path, "edit").unwrap().unwrap();
    let root = storage.path().to_owned();
    let sweeping = std::thread::spawn(move || sweep(&root));
    let retired = held.recv_timeout(timeout).unwrap();
    assert!(!stale.exists());
    assert_eq!(fs::read_to_string(retired.join("payload")).unwrap(), "old");
    assert!(backup_namespace_gate(storage.path(), None)
        .unwrap()
        .is_some());
    assert!(session_gc_gate(&live, false).unwrap().is_some());

    mark(&stale, current_timestamp());
    fs::write(stale.join("payload"), "new").unwrap();
    fs::write(&path, "after").unwrap();
    store.record_post_mutation_states();
    let mut reopened = open_store(storage.path());
    assert_eq!(
        reopened.try_history("live", &path).unwrap()[0].post_state,
        Some(PathFingerprint::of_path(&path))
    );
    reopened.restore_latest("live", &path).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "before");
    release.send(()).unwrap();
    assert_eq!(sweeping.join().unwrap().removed, 1);
    assert!(!retired.exists());
    assert_eq!(fs::read_to_string(stale.join("payload")).unwrap(), "new");
}

#[test]
fn failed_detach_never_copies_or_removes_in_place() {
    let storage = tempfile::tempdir().unwrap();
    let store = open_store(storage.path());
    let stale = store.session_dir("mounted").unwrap();
    mark(&stale, 1);
    let _volume = crate::walk_boundary::simulated_volumes::simulate(&stale, u64::MAX - 22);
    assert_eq!(sweep(storage.path()), totals(1, 0));
    assert_eq!(BackupStore::read_session_last_accessed(&stale), Some(1));
}

#[test]
fn a_stopped_removal_survives_repair_and_only_exact_leftovers_are_reaped() {
    let storage = tempfile::tempdir().unwrap();
    let store = open_store(storage.path());
    let backups = store.backups_dir().unwrap();
    // A process stopped after it had detached a session and deleted its marker.
    let retired = backups.join(retired_name().unwrap());
    fs::create_dir_all(retired.join("stack")).unwrap();
    store.repair_root_backups_if_needed();
    assert!(retired.is_dir());

    let unrelated = backups.join(".session-gc-retired-unrelated.lock");
    fs::create_dir(&unrelated).unwrap();
    let live = store.session_dir("live").unwrap();
    mark(&live, current_timestamp());
    #[cfg(unix)]
    let link = backups.join(retired_name().unwrap());
    #[cfg(unix)]
    std::os::unix::fs::symlink(&live, &link).unwrap();
    assert_eq!(sweep(storage.path()), totals(1, 0));
    assert!(!retired.exists());
    assert!(unrelated.is_dir() && live.is_dir());
    #[cfg(unix)]
    assert!(link.is_symlink());
}

#[test]
fn a_busy_namespace_or_session_gate_defers_removal_to_a_later_pass() {
    let storage = tempfile::tempdir().unwrap();
    let store = open_store(storage.path());
    let dir = store.session_dir("old").unwrap();
    mark(&dir, 1);
    let busy = backup_namespace_gate(storage.path(), None)
        .unwrap()
        .unwrap();
    assert_eq!(sweep(storage.path()), totals(1, 0));
    assert!(!session_gc_lock_path(&dir).exists());
    drop(busy);
    let stripe = session_gc_gate(&dir, false).unwrap().unwrap();
    assert_eq!(sweep(storage.path()), totals(1, 0));
    drop(stripe);
    assert_eq!(sweep(storage.path()), totals(1, 1));
    assert!(!dir.exists());
}

#[test]
fn a_malformed_lease_keeps_its_session_and_a_pass_warns_once_about_io_errors() {
    let storage = tempfile::tempdir().unwrap();
    let store = open_store(storage.path());
    let dir = store.session_dir("ambiguous").unwrap();
    mark(&dir, 1);
    fs::create_dir(dir.join(".locks")).unwrap();
    let lease = dir.join(".locks/unfinished.lock");
    fs::write(&lease, "{").unwrap();
    let broken = ["broken-a", "broken-b"].map(|name| store.session_dir(name).unwrap());
    for broken in &broken {
        mark(broken, 1);
        fs::write(broken.join(".locks"), "not a directory").unwrap();
    }
    // Harness history in a place that isn't a folder.
    fs::create_dir(storage.path().join("pi")).unwrap();
    let misplaced = storage.path().join("pi").join("backups");
    fs::write(&misplaced, "not a directory").unwrap();

    let (done, lines) = crate::logging::capture_log_lines(|| sweep(storage.path()));

    assert_eq!(done, totals(3, 0));
    assert_eq!(fs::read_to_string(lease).unwrap(), "{");
    assert!(broken.iter().all(|dir| dir.is_dir()));
    let warnings: Vec<_> = lines
        .iter()
        .filter(|line| line.starts_with("WARN "))
        .collect();
    assert_eq!(warnings.len(), 1, "{warnings:?}");
    assert!(
        warnings[0].contains("could not be removed: 3 (first: "),
        "{warnings:?}"
    );
    for path in broken.iter().chain([&misplaced]) {
        let path = path.display().to_string();
        assert!(lines.iter().any(|line| line.contains(&path)), "{path}");
    }
}

#[test]
fn retention_releases_each_probe_before_the_next_and_keeps_partially_checked_sessions() {
    let storage = tempfile::tempdir().unwrap();
    let store = open_store(storage.path());
    let dir = store.session_dir("many").unwrap();
    mark(&dir, 1);
    let locks = dir.join(".locks");
    fs::create_dir(&locks).unwrap();
    let stale = r#"{"pid":1,"hostname":"other.invalid","created_at_ms":1,"heartbeat_at_ms":1}"#;
    for index in 0..8 {
        fs::write(locks.join(format!("{index}.lock")), stale).unwrap();
    }
    let uncertain = locks.join("last.lock");
    fs::write(&uncertain, "{").unwrap();
    let mut entries = fs::read_dir(&locks)
        .unwrap()
        .collect::<io::Result<Vec<_>>>()
        .unwrap();
    entries.sort_by_key(|e| e.file_name());
    let mut checked = 0;
    let ordered = entries.into_iter().map(|entry| {
        if checked > 0 {
            assert!(!locks
                .join(format!("{}.lock", checked - 1))
                .try_exists()
                .unwrap());
        }
        checked += 1;
        Ok(entry)
    });
    assert!(!probe_leases(ordered, Instant::now() + Duration::from_secs(60)).unwrap());
    assert_eq!(checked, 9);
    sweep(storage.path());
    assert_eq!(BackupStore::read_session_last_accessed(&dir), Some(1));
    fs::write(uncertain, stale).unwrap();
    sweep(storage.path());
    assert!(!dir.exists());
}

#[cfg(unix)]
#[test]
fn links_cannot_supply_a_session_marker_or_lease_directory() {
    use std::os::unix::fs::symlink;
    let storage = tempfile::tempdir().unwrap();
    let store = open_store(storage.path());
    let outside = storage.path().join("outside");
    mark(&outside, 1);
    let linked = store.session_dir("linked").unwrap();
    let marker = store.session_dir("marker").unwrap();
    let locks = store.session_dir("locks").unwrap();
    fs::create_dir_all(&marker).unwrap();
    symlink(&outside, &linked).unwrap();
    symlink(outside.join("session.json"), marker.join("session.json")).unwrap();
    mark(&locks, 1);
    symlink(&outside, locks.join(".locks")).unwrap();
    sweep(storage.path());
    assert!(linked.is_symlink());
    assert!(marker.is_dir() && locks.is_dir());
    assert!(!session_gc_lock_path(&linked).exists());
    assert_eq!(BackupStore::read_session_last_accessed(&outside), Some(1));
}

#[test]
fn first_snapshot_returns_while_retention_is_held() {
    first_operation(false);
}

#[test]
fn first_undo_returns_while_retention_is_held() {
    first_operation(true);
}

fn first_operation(undo: bool) {
    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let path = project.path().join("edited");
    fs::write(&path, "original").unwrap();
    let backups = storage.path().join("opencode/backups");
    let session = "initiator";
    let stale = backups.join("stale");
    mark(&stale, 1);
    if undo {
        // Undo is the first operation of a new process.
        let mut writer = open_store(storage.path());
        writer.snapshot(session, &path, "prior edit").unwrap();
        fs::write(&path, "changed").unwrap();
        writer.record_post_mutation_states();
    }
    let mut store = BackupStore::new();
    store.set_storage_dir_for_harness(storage.path().into(), Harness::Runner);
    // Moving old layouts needs the namespace alone, and an undo waits for that.
    with_request_harness("opencode", || store.run_process_maintenance(None)).unwrap();
    let (entered, held) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let timeout = Duration::from_secs(15);
    BEFORE_RECHECK.lock().unwrap().insert(
        stale.clone(),
        Box::new(move || {
            entered.send(()).unwrap();
            resume.recv_timeout(timeout).expect("caller waited for GC");
        }),
    );
    let root = storage.path().to_owned();
    let sweeping = std::thread::spawn(move || sweep(&root));
    held.recv_timeout(timeout).unwrap();
    with_request_harness("opencode", || {
        if undo {
            store.restore_latest(session, &path).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        } else {
            assert!(store.snapshot(session, &path, "edit").unwrap().is_some());
        }
    });
    assert!(stale.is_dir());
    release.send(()).unwrap();
    assert_eq!(sweeping.join().unwrap().removed, 1);
    assert!(!stale.exists());
    assert!(backups.join(hash_session(session)).is_dir());
}

/// A store with a database, holding real history for each of `sessions`: one
/// edited file and one file that did not exist before.
fn store_with_rows(
    storage: &Path,
    harness: Harness,
    db: &Arc<DbMutex>,
    sessions: &[&str],
) -> BackupStore {
    let project = tempfile::tempdir().unwrap();
    let edited = project.path().join("edited");
    fs::write(&edited, "before").unwrap();
    let mut store = BackupStore::new();
    store.set_storage_dir_for_harness(storage.into(), harness.clone());
    store.set_db_harness(harness.clone());
    store.set_db_project_key("project".into());
    store.set_db_pool(db.clone());
    for session in sessions {
        store.snapshot(session, &edited, "edit").unwrap().unwrap();
        store
            .snapshot_op_tombstone(session, "op", &project.path().join("new"), "create")
            .unwrap();
        assert_eq!(rows_of(db, &harness.storage_segment(), session), 2);
    }
    store
}

fn rows_of(db: &DbMutex, harness: &str, session: &str) -> i64 {
    db.lock()
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM backups WHERE harness=?1 AND session_id=?2",
            [harness, session],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn the_sweep_removes_the_rows_of_the_sessions_it_removes_and_no_others() {
    let storage = tempfile::tempdir().unwrap();
    let db = Arc::new(DbMutex::new(
        crate::db::open(&storage.path().join("aft.db")).unwrap(),
    ));
    let store = store_with_rows(
        storage.path(),
        Harness::Opencode,
        &db,
        &["stale", "recent", "in-use"],
    );
    // The same session id under another harness is another session.
    let _other = store_with_rows(storage.path(), Harness::Pi, &db, &["stale"]);
    for session in ["stale", "in-use"] {
        age(&store, session, 73);
    }
    let lease_dir = store.session_dir("in-use").unwrap().join(".locks");
    fs::create_dir_all(&lease_dir).unwrap();
    let lease = crate::fs_lock::try_acquire_once(&lease_dir.join("stack.lock")).unwrap();

    let done = SessionSweep::default().run(&db, storage.path()).unwrap();

    assert_eq!(done, Some(totals(4, 1)));

    assert!(!store.session_dir("stale").unwrap().exists());
    assert_eq!(rows_of(&db, "opencode", "stale"), 0);
    assert_eq!(rows_of(&db, "opencode", "recent"), 2);
    assert_eq!(rows_of(&db, "opencode", "in-use"), 2);
    assert_eq!(rows_of(&db, "pi", "stale"), 2);
    drop(lease);
}

#[test]
fn the_catch_up_removes_only_rows_whose_session_folder_is_gone() {
    let storage = tempfile::tempdir().unwrap();
    let db = Arc::new(DbMutex::new(
        crate::db::open(&storage.path().join("aft.db")).unwrap(),
    ));
    let store = store_with_rows(
        storage.path(),
        Harness::Opencode,
        &db,
        &["gone", "there", "unmoved"],
    );
    let other = store_with_rows(storage.path(), Harness::Pi, &db, &["whole-harness-gone"]);
    fs::remove_dir_all(store.session_dir("gone").unwrap()).unwrap();
    fs::remove_dir_all(storage.path().join("pi")).unwrap();
    drop(other);
    // Still in the layout without harnesses.
    fs::create_dir_all(storage.path().join("backups")).unwrap();
    fs::rename(
        store.session_dir("unmoved").unwrap(),
        storage.path().join("backups").join(hash_session("unmoved")),
    )
    .unwrap();

    let now = 1;
    let run = stale_rows::run(&db, storage.path(), now).unwrap();

    assert_eq!(
        run,
        crate::db::backup_rows::Run::Finished(crate::db::backup_rows::Totals {
            sessions_examined: 4,
            sessions_removed: 2,
            rows_removed: 4
        })
    );
    assert_eq!(rows_of(&db, "opencode", "gone"), 0);
    assert_eq!(rows_of(&db, "pi", "whole-harness-gone"), 0);
    assert_eq!(rows_of(&db, "opencode", "there"), 2);
    assert_eq!(rows_of(&db, "opencode", "unmoved"), 2);
}

#[cfg(unix)]
#[test]
fn history_on_a_disconnected_disk_is_not_gone() {
    let storage = tempfile::tempdir().unwrap();
    let disk = tempfile::tempdir().unwrap();
    let elsewhere = disk.path().join("mounted/opencode");
    fs::create_dir_all(elsewhere.join("backups")).unwrap();
    std::os::unix::fs::symlink(&elsewhere, storage.path().join("opencode")).unwrap();
    let gone = || stale_rows::session_folder_is_gone(storage.path(), "opencode", "session");
    assert!(gone(), "the disk is there, without the session");
    fs::remove_dir_all(disk.path().join("mounted")).unwrap();
    assert!(!gone());
    // A name that is no single folder never decides anything.
    for harness in ["", "..", "a/b", "/"] {
        assert!(!stale_rows::session_folder_is_gone(
            storage.path(),
            harness,
            "session"
        ));
    }
}
