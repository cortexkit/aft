use super::*;
use crate::harness::Harness;
use std::sync::mpsc;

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

fn mark(dir: &Path, timestamp: u64) {
    fs::create_dir_all(dir).unwrap();
    fs::write(
        dir.join("session.json"),
        format!(r#"{{"last_accessed":{timestamp}}}"#),
    )
    .unwrap();
}

#[test]
fn fresh_missing_and_unreadable_ages_never_open_session_gates_or_leases() {
    let storage = tempfile::tempdir().unwrap();
    let mut store = BackupStore::new();
    store.set_storage_dir(storage.path().into(), 0);
    let backups = store.backups_dir().unwrap();
    for name in ["fresh", "missing", "malformed", "legacy"] {
        let dir = backups.join(name);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(".locks"), "not a directory").unwrap();
        match name {
            "fresh" => mark(&dir, current_timestamp() - 71 * 3600),
            "malformed" => fs::write(dir.join("session.json"), "{").unwrap(),
            "legacy" => {
                mark(&dir, 1);
                fs::write(dir.join("meta.json"), "{}").unwrap();
            }
            _ => {}
        }
    }
    let (_, lines) = crate::logging::capture_log_lines(|| store.gc_stale_sessions(0));
    assert!(lines
        .iter()
        .any(|line| line.contains("removed=0 kept=4 errors=0")));
    assert_eq!(fs::read_dir(&backups).unwrap().count(), 4, "no gate files");
}

#[test]
fn expired_initiator_is_protected_without_a_lease_or_touch() {
    let storage = tempfile::tempdir().unwrap();
    let mut store = BackupStore::new();
    store.set_storage_dir(storage.path().into(), 1);
    let initiator = store.session_dir("initiator").unwrap();
    let control = store.session_dir("control").unwrap();
    mark(&initiator, 1);
    mark(&control, 1);
    store.run_process_maintenance(None).unwrap();
    store.schedule_retention(Some("initiator"));
    store.retention.finish();
    assert_eq!(BackupStore::read_session_last_accessed(&initiator), Some(1));
    assert!(!control.exists());
}

#[test]
fn refresh_after_prefilter_wins_under_namespace_and_session_gates() {
    let storage = tempfile::tempdir().unwrap();
    let mut store = BackupStore::new();
    store.set_storage_dir(storage.path().into(), 1);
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
    store.gc_stale_sessions(1);
    assert!(BackupStore::read_session_last_accessed(&dir).unwrap() > 1);
}

#[test]
fn colliding_edit_records_post_state_while_detached_removal_is_parked() {
    let storage = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let path = project.path().join("edited");
    fs::write(&path, "before").unwrap();
    let mut store = BackupStore::new();
    store.set_storage_dir(storage.path().into(), 1);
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
    let mut reopened = BackupStore::new();
    reopened.set_storage_dir(storage.path().into(), 1);
    assert_eq!(
        reopened.history("live", &path)[0].post_state,
        Some(PathFingerprint::of_path(&path))
    );
    reopened.restore_latest("live", &path).unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "before");
    release.send(()).unwrap();
    store.retention.finish();
    assert!(!retired.exists());
    assert_eq!(fs::read_to_string(stale.join("payload")).unwrap(), "new");
}

#[test]
fn failed_detach_never_copies_or_removes_in_place() {
    let storage = tempfile::tempdir().unwrap();
    let mut store = BackupStore::new();
    store.set_storage_dir(storage.path().into(), 1);
    let stale = store.session_dir("mounted").unwrap();
    mark(&stale, 1);
    let _volume = crate::walk_boundary::simulated_volumes::simulate(&stale, u64::MAX - 22);
    let (_, lines) = crate::logging::capture_log_lines(|| store.gc_stale_sessions(1));
    assert!(lines
        .iter()
        .any(|line| line.contains("removed=0 kept=1 errors=1")));
    assert_eq!(BackupStore::read_session_last_accessed(&stale), Some(1));
}

#[test]
fn cancelled_detachment_survives_repair_and_only_exact_leftovers_are_reaped() {
    let storage = tempfile::tempdir().unwrap();
    let mut store = BackupStore::new();
    store.set_storage_dir(storage.path().into(), 1);
    let stale = store.session_dir("interrupted").unwrap();
    mark(&stale, 1);
    let cancelled = store.retention.cancelled.clone();
    let (send, receive) = mpsc::channel();
    AFTER_DETACH.lock().unwrap().insert(
        stale.clone(),
        Box::new(move |retired| {
            cancelled.store(true, Ordering::Relaxed);
            send.send(retired.to_owned()).unwrap();
        }),
    );
    store.run_process_maintenance_once();
    store.retention.finish();
    let retired = receive.try_recv().unwrap();
    fs::remove_file(retired.join("session.json")).unwrap();
    let mut repair = BackupStore::new();
    repair.set_storage_dir_for_harness(storage.path().into(), Harness::Opencode, 1);
    repair.repair_root_backups_if_needed();
    assert!(retired.is_dir());

    let backups = store.backups_dir().unwrap();
    let unrelated = backups.join(".session-gc-retired-unrelated.lock");
    fs::create_dir(&unrelated).unwrap();
    mark(&stale, current_timestamp());
    #[cfg(unix)]
    let link = backups.join(retired_name().unwrap());
    #[cfg(unix)]
    std::os::unix::fs::symlink(&stale, &link).unwrap();
    let mut next = BackupStore::new();
    next.set_storage_dir(storage.path().into(), 1);
    next.run_process_maintenance_once();
    next.retention.finish();
    assert!(!retired.exists());
    assert!(unrelated.is_dir() && stale.is_dir());
    #[cfg(unix)]
    assert!(link.is_symlink());
}

#[test]
fn namespace_deferral_retries_then_deduplicates_across_stores() {
    let storage = tempfile::tempdir().unwrap();
    let mut store = BackupStore::new();
    store.set_storage_dir(storage.path().into(), 1);
    let dir = store.session_dir("old").unwrap();
    mark(&dir, 1);
    store.run_process_maintenance(None).unwrap();
    let busy = backup_namespace_gate(storage.path(), None)
        .unwrap()
        .unwrap();
    store.run_process_maintenance_once();
    store.retention.finish();
    assert!(dir.exists());
    assert!(!session_gc_lock_path(&dir).exists());
    drop(busy);
    let stripe = session_gc_gate(&dir, false).unwrap().unwrap();
    store.run_process_maintenance_once();
    assert!(store.retention.handle.is_some());
    store.retention.finish();
    assert!(dir.exists());
    drop(stripe);
    store.run_process_maintenance_once();
    store.retention.finish();
    assert!(!dir.exists());

    mark(&dir, 1);
    let mut other = BackupStore::new();
    other.set_storage_dir(storage.path().into(), 1);
    other.run_process_maintenance_once();
    assert!(other.retention.handle.is_none());
    assert!(dir.exists());
}

#[test]
fn malformed_lease_and_persistent_io_error_do_not_reschedule_every_edit() {
    let storage = tempfile::tempdir().unwrap();
    let mut store = BackupStore::new();
    store.set_storage_dir(storage.path().into(), 1);
    let dir = store.session_dir("ambiguous").unwrap();
    mark(&dir, 1);
    fs::create_dir(dir.join(".locks")).unwrap();
    let lease = dir.join(".locks/unfinished.lock");
    fs::write(&lease, "{").unwrap();
    let broken = store.session_dir("broken").unwrap();
    mark(&broken, 1);
    fs::write(broken.join(".locks"), "not a directory").unwrap();
    store.run_process_maintenance_once();
    store.retention.finish();
    assert_eq!(fs::read_to_string(lease).unwrap(), "{");
    assert!(broken.exists());
    store.run_process_maintenance_once();
    assert!(store.retention.handle.is_none());
}

#[test]
fn retention_releases_each_probe_before_the_next_and_keeps_partially_checked_sessions() {
    let storage = tempfile::tempdir().unwrap();
    let mut store = BackupStore::new();
    store.set_storage_dir(storage.path().into(), 1);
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
    assert!(!probe_leases(ordered, &AtomicBool::new(false)).unwrap());
    assert_eq!(checked, 9);
    store.gc_stale_sessions(1);
    assert_eq!(BackupStore::read_session_last_accessed(&dir), Some(1));
    fs::write(uncertain, stale).unwrap();
    store.gc_stale_sessions(1);
    assert!(!dir.exists());
}

#[test]
fn dropping_store_cancels_held_worker_before_deletion_and_releases_reservation() {
    let storage = tempfile::tempdir().unwrap();
    let mut store = BackupStore::new();
    store.set_storage_dir(storage.path().into(), 1);
    let dir = store.session_dir("cancelled").unwrap();
    mark(&dir, 1);
    let (entered, held) = mpsc::channel();
    let (signal, cancelled) = mpsc::channel();
    let (ack, observed) = mpsc::channel();
    store.retention.on_cancel = Some(signal);
    let timeout = Duration::from_secs(15);
    BEFORE_RECHECK.lock().unwrap().insert(
        dir.clone(),
        Box::new(move || {
            entered.send(()).unwrap();
            ack.send(cancelled.recv_timeout(timeout)).unwrap();
        }),
    );
    store.run_process_maintenance_once();
    held.recv_timeout(timeout).unwrap();
    drop(store);
    observed
        .try_recv()
        .unwrap()
        .expect("drop must cancel before joining");
    assert!(dir.exists());
    let mut next = BackupStore::new();
    next.set_storage_dir(storage.path().into(), 1);
    next.run_process_maintenance_once();
    next.retention.finish();
    assert!(!dir.exists());
}

#[cfg(unix)]
#[test]
fn links_cannot_supply_a_session_marker_or_lease_directory() {
    use std::os::unix::fs::symlink;
    let storage = tempfile::tempdir().unwrap();
    let mut store = BackupStore::new();
    store.set_storage_dir(storage.path().into(), 1);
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
    store.gc_stale_sessions(1);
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
    let active = backups.join(hash_session(session));
    let stale = backups.join("stale");
    let other = storage.path().join("runner/backups/stale");
    mark(&other, 1);
    mark(&stale, current_timestamp() - 2 * 3600);
    if undo {
        // Seed durable history in another root so this is the first operation
        // for the destination, including the process-wide retention key.
        let seed = tempfile::tempdir().unwrap();
        let mut writer = BackupStore::new();
        writer.set_storage_dir(seed.path().into(), 1);
        writer.snapshot(session, &path, "prior edit").unwrap();
        fs::write(&path, "changed").unwrap();
        writer.record_post_mutation_states();
        writer.retention.finish();
        let source = writer.session_dir(session).unwrap();
        drop(writer);
        fs::rename(source, &active).unwrap();
    }
    mark(&active, 1);
    let mut store = BackupStore::new();
    store.set_storage_dir_for_harness(storage.path().into(), Harness::Runner, 1);
    let (entered, held) = mpsc::channel();
    let (release, resume) = mpsc::channel();
    let timeout = Duration::from_secs(15);
    BEFORE_RECHECK.lock().unwrap().insert(
        stale.clone(),
        Box::new(move || {
            entered.send(std::thread::current().id()).unwrap();
            resume.recv_timeout(timeout).expect("caller waited for GC");
        }),
    );
    with_request_harness("opencode", || {
        if undo {
            store.restore_latest(session, &path).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), "original");
        } else {
            assert!(store.snapshot(session, &path, "edit").unwrap().is_some());
        }
    });
    assert_ne!(
        held.recv_timeout(timeout).unwrap(),
        std::thread::current().id()
    );
    assert!(stale.is_dir());
    assert!(BackupStore::read_session_last_accessed(&active).unwrap() > 1);
    release.send(()).unwrap();
    store.retention.finish();
    assert!(!stale.exists());
    assert!(other.is_dir());
    store.run_process_maintenance_once();
    store.retention.finish();
    assert!(!other.exists(), "configured harness needs its own sweep");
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
    store.set_storage_dir_for_harness(storage.into(), harness.clone(), 72);
    store.set_db_harness(harness.clone());
    store.set_db_project_key("project".into());
    store.set_db_pool(db.clone());
    store.run_process_maintenance_once();
    store.retention.finish();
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

fn age_marker(dir: &Path, session: &str) {
    fs::write(
        dir.join("session.json"),
        serde_json::to_vec(&serde_json::json!({
            "session_id": session,
            "last_accessed": current_timestamp() - 73 * 3600,
        }))
        .unwrap(),
    )
    .unwrap();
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
        age_marker(&store.session_dir(session).unwrap(), session);
    }
    let lease_dir = store.session_dir("in-use").unwrap().join(".locks");
    fs::create_dir_all(&lease_dir).unwrap();
    let lease = crate::fs_lock::try_acquire_once(&lease_dir.join("stack.lock")).unwrap();

    store.gc_stale_sessions(72);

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
