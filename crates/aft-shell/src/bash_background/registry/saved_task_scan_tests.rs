use super::*;
use crate::bash_background::persistence::create_task_layout;
use subc_protocol::scope::ScopeKind;
use subc_protocol::Principal;

/// Long enough for any scan here on a loaded machine.
const PATIENT: Duration = Duration::from_secs(60);

fn scope(name: &str) -> ScopeStamp {
    let owner = Principal::Reserved {
        module_id: "prefrontal-core".into(),
    };
    ScopeStamp::new(owner, name, 1, ScopeKind::Worker)
}

fn task_id(number: u64) -> String {
    format!("bash-{number:016x}")
}

fn record(
    session: &str,
    number: u64,
    scope: Option<&ScopeStamp>,
    status: BgTaskStatus,
) -> PersistedTask {
    let mut metadata = PersistedTask::starting(
        task_id(number),
        session.into(),
        "sleep 30".into(),
        PathBuf::from("/project"),
        None,
        None,
        true,
        false,
    );
    metadata.scope = scope.cloned();
    // No process has this id, so recovering the task finds it gone.
    metadata.child_pid = Some(i32::MAX as u32);
    if status.is_terminal() {
        metadata.mark_terminal(status, Some(0), None);
    } else {
        metadata.status = status;
    }
    metadata
}

/// Save a record as an earlier process left it, without the disk sync of the
/// production writer: some tests save thousands.
fn save(root: &Path, metadata: &PersistedTask) -> TaskPaths {
    let layout = create_task_layout(root, &metadata.session_id, &metadata.task_id).unwrap();
    fs::write(&layout.paths.json, serde_json::to_vec(metadata).unwrap()).unwrap();
    layout.paths
}

fn set_changed(folder: &Path, at: SystemTime) {
    filetime::set_file_mtime(folder, filetime::FileTime::from_system_time(at)).unwrap();
}

fn an_hour_ago() -> SystemTime {
    SystemTime::now() - Duration::from_secs(3600)
}

/// Stop `scope`'s saved tasks as the handler does and return their ids.
fn stop(root: &Path, scope: &ScopeStamp, live: &[BgTaskRegistry]) -> (Vec<String>, Vec<String>) {
    stop_within(root, scope, live, PATIENT)
}

fn stop_within(
    root: &Path,
    scope: &ScopeStamp,
    live: &[BgTaskRegistry],
    limit: Duration,
) -> (Vec<String>, Vec<String>) {
    let (recovered, errors, _) =
        BgTaskRegistry::recover_saved_scope_tasks_within(root, scope, live, limit);
    let mut ids = Vec::new();
    for registry in recovered {
        ids.extend(
            registry
                .task_arcs()
                .into_iter()
                .map(|task| task.task_id.clone()),
        );
        registry.detach();
    }
    ids.sort();
    (ids, errors)
}

fn records_read(root: &Path) -> usize {
    SavedTaskScan::for_storage(root)
        .records_read
        .load(Ordering::SeqCst)
}

/// Save what the scan of `root` knows and forget it, as a restart does.
fn restart(root: &Path) {
    let scan = SavedTaskScan::for_storage(root);
    // The scan's thread saves by itself after the first pass.
    while scan.state().resting || scan.state().hurrying {
        std::thread::sleep(Duration::from_millis(1));
    }
    scan.save();
    forget(root);
}

/// Start the next process without giving this one a chance to save.
fn forget(root: &Path) {
    let key = fs::canonicalize(root).unwrap();
    SCANS.lock().unwrap().as_mut().unwrap().remove(&key);
}

fn scan_file(root: &Path) -> PathBuf {
    root.join("saved-task-scan.bin")
}

#[test]
fn saved_task_scan_reads_finished_records_of_other_sessions_only_once() {
    let dir = tempfile::tempdir().unwrap();
    let harness = dir.path().join("runner");
    let other = scope("other");
    for number in 0..500 {
        let session = format!("session-{}", number / 100);
        let status = BgTaskStatus::Completed;
        save(&harness, &record(&session, number, Some(&other), status));
    }
    let wanted = scope("worker");
    save(
        &harness,
        &record("own", 9001, Some(&wanted), BgTaskStatus::Running),
    );

    assert_eq!(stop(dir.path(), &scope("nobody"), &[]), (vec![], vec![]));
    assert_eq!(records_read(dir.path()), 501, "one scan reads every record");

    let (stopped, errors) = stop(dir.path(), &wanted, &[]);
    assert_eq!((stopped, errors), (vec![task_id(9001)], vec![]));
    assert_eq!(
        records_read(dir.path()),
        502,
        "the call reads the record of its own scope and no other"
    );

    // A record another process adds to a folder of a hundred is the only one
    // read there.
    save(
        &harness,
        &record("session-3", 9002, Some(&wanted), BgTaskStatus::Running),
    );
    let (stopped, errors) = stop(dir.path(), &wanted, &[]);
    assert_eq!((stopped, errors), (vec![task_id(9002)], vec![]));
    // The scan and the call each read the new record, and the call reads the
    // first task's record again, which is finished now.
    assert_eq!(records_read(dir.path()), 505);
}

#[test]
fn saved_task_scan_answers_a_call_before_it_is_complete() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = scope("worker");
    let recent = save(
        dir.path(),
        &record("recent", 1, Some(&wanted), BgTaskStatus::Running),
    );
    let old = save(
        dir.path(),
        &record("old", 2, Some(&wanted), BgTaskStatus::Running),
    );
    set_changed(&old.session_dir, an_hour_ago());
    set_changed(&recent.session_dir, SystemTime::now());

    let (held, release) = test_gate::hold(dir.path(), 1);
    BgTaskRegistry::start_saved_task_scan(dir.path());
    held.recv_timeout(PATIENT).unwrap();
    let (stopped, errors) = stop_within(dir.path(), &wanted, &[], Duration::from_millis(50));
    assert_eq!(
        stopped,
        [task_id(1)],
        "a task already found is stopped at once"
    );
    assert_eq!(
        errors,
        [UNFINISHED_CHECK],
        "an incomplete scan must not count as nothing left"
    );

    release.send(()).unwrap();
    let (stopped, errors) = stop(dir.path(), &wanted, &[]);
    assert_eq!((stopped, errors), (vec![task_id(2)], vec![]));
    assert_eq!(stop(dir.path(), &wanted, &[]), (vec![], vec![]));
}

#[test]
fn saved_task_scan_without_saved_tasks_gives_a_normal_answer() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("never-created");
    for root in [dir.path(), missing.as_path()] {
        assert_eq!(stop(root, &scope("worker"), &[]), (vec![], vec![]));
    }
}

#[test]
fn saved_task_scan_drops_a_task_that_finished_after_it_was_listed() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = scope("worker");
    let running = record("session", 1, Some(&wanted), BgTaskStatus::Running);
    let paths = save(dir.path(), &running);
    let removed = save(
        dir.path(),
        &record("session", 2, Some(&wanted), BgTaskStatus::Running),
    );
    stop(dir.path(), &scope("nobody"), &[]);

    let finished = record("session", 1, Some(&wanted), BgTaskStatus::Completed);
    fs::write(&paths.json, serde_json::to_vec(&finished).unwrap()).unwrap();
    fs::remove_dir_all(&removed.dir).unwrap();
    assert_eq!(stop(dir.path(), &wanted, &[]), (vec![], vec![]));
    let scan = SavedTaskScan::for_storage(dir.path());
    let listed: usize = scan.state().unfinished.values().map(HashMap::len).sum();
    assert_eq!(listed, 0, "finished and deleted tasks leave the list");
}

#[test]
fn saved_task_scan_names_a_listed_task_whose_record_broke() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = scope("worker");
    let running = |number| record("session", number, Some(&wanted), BgTaskStatus::Running);
    // Broken before the scan: nothing says whose task it was, and it must not
    // hide its neighbours or fail the stop of every scope.
    let unknown = save(dir.path(), &running(1));
    fs::write(&unknown.json, "{").unwrap();
    let breaks = save(dir.path(), &running(2));
    save(dir.path(), &running(3));
    assert_eq!(stop(dir.path(), &scope("nobody"), &[]), (vec![], vec![]));

    fs::write(&breaks.json, "{").unwrap();
    let (stopped, errors) = stop(dir.path(), &wanted, &[]);
    assert_eq!(stopped, [task_id(3)]);
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(
        errors[0].starts_with(&format!(
            "{}: saved task could not be recovered: ",
            task_id(2)
        )),
        "{errors:?}"
    );
    assert_eq!(stop(dir.path(), &scope("nobody"), &[]), (vec![], vec![]));
}

#[test]
fn saved_task_scan_reports_a_record_the_disk_could_not_deliver() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = scope("worker");
    save(
        dir.path(),
        &record("session", 1, Some(&wanted), BgTaskStatus::Running),
    );
    let scan = SavedTaskScan::for_storage(dir.path());
    *scan.unreadable.lock().unwrap() = Some(task_id(1));
    let (stopped, errors) = stop(dir.path(), &wanted, &[]);
    assert!(stopped.is_empty());
    assert_eq!(errors.len(), 1, "{errors:?}");
    assert!(errors[0].starts_with(UNFINISHED_CHECK), "{errors:?}");
    assert!(errors[0].contains(&task_id(1)), "{errors:?}");

    *scan.unreadable.lock().unwrap() = None;
    let (stopped, errors) = stop(dir.path(), &wanted, &[]);
    assert_eq!((stopped, errors), (vec![task_id(1)], vec![]));

    for (kind, later) in [
        (std::io::ErrorKind::Interrupted, true),
        (std::io::ErrorKind::PermissionDenied, false),
        (std::io::ErrorKind::InvalidData, false),
        (std::io::ErrorKind::NotFound, false),
    ] {
        assert_eq!(read_may_succeed_later(&kind.into()), later, "{kind:?}");
    }
}

#[test]
fn saved_task_scan_is_shared_by_calls_that_wait_together() {
    let dir = tempfile::tempdir().unwrap();
    for number in 0..40 {
        save(
            dir.path(),
            &record("session", number, None, BgTaskStatus::Completed),
        );
    }
    let (held, release) = test_gate::hold(dir.path(), 0);
    BgTaskRegistry::start_saved_task_scan(dir.path());
    held.recv_timeout(PATIENT).unwrap();
    let scan = SavedTaskScan::for_storage(dir.path());
    std::thread::scope(|threads| {
        let calls = ["a", "b"].map(|name| {
            let root = dir.path();
            threads.spawn(move || stop(root, &scope(name), &[]))
        });
        while scan.state().waiting_calls < 2 {
            std::thread::sleep(Duration::from_millis(1));
        }
        release.send(()).unwrap();
        for call in calls {
            assert_eq!(call.join().unwrap(), (vec![], vec![]));
        }
    });
    assert_eq!(records_read(dir.path()), 40);
    let state = scan.state();
    assert_eq!(
        (state.started, state.wanted),
        (2, 2),
        "both calls share the scan and one pass for what appeared meanwhile"
    );
}

/// The daemon starts the scan while it accepts its first projects, so neither
/// the start nor any work on the same storage may wait for it.
#[test]
fn saved_task_scan_start_waits_for_nothing() {
    let dir = tempfile::tempdir().unwrap();
    save(
        dir.path(),
        &record("session", 1, None, BgTaskStatus::Completed),
    );
    let (held, release) = test_gate::hold(dir.path(), 0);
    let (returned, start) = std::sync::mpsc::channel();
    let root = dir.path().to_path_buf();
    let starter = std::thread::spawn(move || {
        BgTaskRegistry::start_saved_task_scan(&root);
        returned.send(()).unwrap();
    });
    held.recv_timeout(PATIENT).unwrap();
    let returned = start.recv_timeout(Duration::from_secs(20)).is_ok();
    // The scan is in the middle of its file work now.
    let unlocked = SavedTaskScan::for_storage(dir.path())
        .state
        .try_lock()
        .is_ok();
    let registry = BgTaskRegistry::default();
    registry.replay_session(dir.path(), "session").unwrap();
    registry.detach();
    release.send(()).unwrap();
    starter.join().unwrap();
    assert!(returned, "the start waited for the scan");
    assert!(unlocked, "the scan held its lock during file work");
}

#[test]
fn saved_task_scan_leaves_held_tasks_to_their_registry_until_it_lets_go() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = scope("worker");
    let running = record("session", 1, Some(&wanted), BgTaskStatus::Running);
    let paths = save(dir.path(), &running);
    set_changed(&paths.session_dir, an_hour_ago());
    let registry = BgTaskRegistry::default();
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    registry
        .insert_rehydrated_task(running, paths, true)
        .unwrap();
    let live = [registry.clone()];
    assert_eq!(stop(dir.path(), &wanted, &live), (vec![], vec![]));
    assert_eq!(records_read(dir.path()), 0);

    registry.detach();
    let (stopped, errors) = stop(dir.path(), &wanted, &live);
    assert_eq!((stopped, errors), (vec![task_id(1)], vec![]));
}

/// A previous daemon instance can still start commands while this one runs.
#[test]
fn saved_task_scan_finds_a_task_another_process_saves_later() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = scope("worker");
    let first = save(
        dir.path(),
        &record("session", 1, None, BgTaskStatus::Completed),
    );
    set_changed(&first.session_dir, an_hour_ago());
    assert_eq!(stop(dir.path(), &wanted, &[]), (vec![], vec![]));

    save(
        dir.path(),
        &record("session", 2, Some(&wanted), BgTaskStatus::Running),
    );
    save(
        &dir.path().join("runner"),
        &record("new-session", 3, Some(&wanted), BgTaskStatus::Running),
    );
    let (stopped, errors) = stop(dir.path(), &wanted, &[]);
    assert_eq!((stopped, errors), (vec![task_id(2), task_id(3)], vec![]));

    // On a filesystem with coarse times, a second change right after the
    // folder was listed can leave its modification time as it was.
    let folder = first.session_dir;
    let unchanged = fs::metadata(&folder).unwrap().modified().unwrap();
    save(
        dir.path(),
        &record("session", 4, Some(&wanted), BgTaskStatus::Running),
    );
    set_changed(&folder, unchanged);
    let (stopped, errors) = stop(dir.path(), &wanted, &[]);
    assert_eq!((stopped, errors), (vec![task_id(4)], vec![]));
}

/// The launch of another process creates the task folder before its record.
#[test]
fn saved_task_scan_returns_to_a_task_folder_without_a_record() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = scope("worker");
    let layout = create_task_layout(dir.path(), "session", &task_id(1)).unwrap();
    set_changed(&layout.paths.session_dir, an_hour_ago());
    assert_eq!(stop(dir.path(), &wanted, &[]), (vec![], vec![]));

    let running = record("session", 1, Some(&wanted), BgTaskStatus::Running);
    fs::write(&layout.paths.json, serde_json::to_vec(&running).unwrap()).unwrap();
    let (stopped, errors) = stop(dir.path(), &wanted, &[]);
    assert_eq!((stopped, errors), (vec![task_id(1)], vec![]));
}

/// Stopping a command holds its task's state lock until its processes ended.
/// The stop of one scope must not wait for the stop of another.
#[test]
fn saved_task_scan_scope_pause_does_not_wait_for_a_task_of_another_scope() {
    let dir = tempfile::tempdir().unwrap();
    let (busy, wanted) = (scope("busy"), scope("worker"));
    let registry = BgTaskRegistry::default();
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    for (number, own) in [(1, &busy), (2, &wanted)] {
        let metadata = record("session", number, Some(own), BgTaskStatus::Running);
        let paths = save(dir.path(), &metadata);
        registry
            .insert_rehydrated_task(metadata, paths, true)
            .unwrap();
    }
    let being_stopped = registry.task(&task_id(1)).unwrap();
    let stopping = being_stopped.lock_state().unwrap();
    assert!(registry.holds_scope_tasks(&wanted));
    assert!(!registry.holds_scope_tasks(&scope("nobody")));
    let (sent, members) = std::sync::mpsc::channel();
    let pausing = registry.clone();
    let caller = std::thread::spawn(move || {
        let _ = sent.send(pausing.begin_scope_pause(&wanted));
    });
    let members = members.recv_timeout(Duration::from_secs(20));
    drop(stopping);
    caller.join().unwrap();
    assert_eq!(
        members.expect("the pause waited for another scope's task"),
        Ok(HashSet::from([task_id(2)]))
    );
}

/// Ten sessions of ten finished tasks and one running task of `wanted`, all
/// in folders that haven't changed for a while.
fn settled_storage(root: &Path, wanted: &ScopeStamp) -> TaskPaths {
    let harness = root.join("runner");
    let other = scope("other");
    let mut folders = HashSet::new();
    for number in 0..100 {
        let session = format!("session-{}", number / 10);
        let own = (number % 2 == 0).then_some(&other);
        let paths = save(
            &harness,
            &record(&session, number, own, BgTaskStatus::Completed),
        );
        folders.insert(paths.session_dir);
    }
    let running = save(
        root,
        &record("own", 1000, Some(wanted), BgTaskStatus::Running),
    );
    folders.insert(running.session_dir.clone());
    for folder in folders {
        set_changed(&folder, an_hour_ago());
    }
    running
}

#[test]
fn saved_task_scan_after_a_restart_reads_only_new_and_unfinished_records() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = scope("worker");
    settled_storage(dir.path(), &wanted);
    assert_eq!(stop(dir.path(), &scope("nobody"), &[]), (vec![], vec![]));
    assert_eq!(records_read(dir.path()), 101);
    restart(dir.path());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(scan_file(dir.path())).unwrap().permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
    }

    // Another process starts two tasks: one beside finished ones, one in a
    // session of its own.
    for (session, number) in [("session-3", 1001), ("new", 1002)] {
        save(
            &dir.path().join("runner"),
            &record(session, number, Some(&wanted), BgTaskStatus::Running),
        );
    }
    assert_eq!(stop(dir.path(), &scope("nobody"), &[]), (vec![], vec![]));
    assert_eq!(records_read(dir.path()), 3, "two new tasks, one unfinished");
    let (stopped, errors) = stop(dir.path(), &wanted, &[]);
    assert_eq!(
        (stopped, errors),
        (vec![task_id(1000), task_id(1001), task_id(1002)], vec![])
    );

    restart(dir.path());
    assert_eq!(stop(dir.path(), &wanted, &[]), (vec![], vec![]));
    assert!(
        records_read(dir.path()) <= 6,
        "the three ended tasks at most"
    );
}

#[test]
fn saved_task_scan_ignores_a_damaged_or_foreign_file() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = scope("worker");
    settled_storage(dir.path(), &wanted);
    stop(dir.path(), &scope("nobody"), &[]);
    restart(dir.path());
    let file = scan_file(dir.path());
    let good = fs::read(&file).unwrap();
    assert!(good.len() < 101 * 8 + 11 * 100, "{} bytes", good.len());

    let changed = |at: usize| {
        let mut bytes = good.clone();
        bytes[at] ^= 1;
        bytes
    };
    let mut other_version = good[..good.len() - 32].to_vec();
    other_version[15] += 1;
    other_version.extend(blake3::hash(&other_version).as_bytes());
    let cases = [
        ("empty", vec![]),
        ("cut off", good[..good.len() / 2].to_vec()),
        ("one bit in the ids", changed(good.len() / 2)),
        ("one bit in the hash", changed(good.len() - 1)),
        ("other version", other_version),
        ("too large", vec![0; 33 * 1024 * 1024]),
    ];
    for (what, bytes) in cases {
        fs::write(&file, bytes).unwrap();
        assert_eq!(stop(dir.path(), &scope("nobody"), &[]), (vec![], vec![]));
        assert_eq!(records_read(dir.path()), 101, "{what}");
        restart(dir.path());
        assert_eq!(fs::read(&file).unwrap().len(), good.len(), "{what}");
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::{symlink, PermissionsExt};
        fs::set_permissions(&file, fs::Permissions::from_mode(0o666)).unwrap();
        stop(dir.path(), &scope("nobody"), &[]);
        assert_eq!(records_read(dir.path()), 101, "others can write it");
        restart(dir.path());

        let elsewhere = dir.path().join("elsewhere");
        fs::rename(&file, &elsewhere).unwrap();
        symlink(&elsewhere, &file).unwrap();
        stop(dir.path(), &scope("nobody"), &[]);
        assert_eq!(records_read(dir.path()), 101, "a link");
        restart(dir.path());
    }

    fs::remove_file(&file).unwrap();
    let (stopped, errors) = stop(dir.path(), &wanted, &[]);
    assert_eq!((stopped, errors), (vec![task_id(1000)], vec![]));
    assert_eq!(records_read(dir.path()), 102, "a missing file");
}

/// The file is written while a task runs, and the task ends before the next
/// process starts. Its session folder doesn't change.
#[test]
fn saved_task_scan_looks_again_at_tasks_that_ran_when_it_saved() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = scope("worker");
    let ends = settled_storage(dir.path(), &wanted);
    let stays = save(
        dir.path(),
        &record("own", 1001, Some(&wanted), BgTaskStatus::Running),
    );
    set_changed(&stays.session_dir, an_hour_ago());
    stop(dir.path(), &scope("nobody"), &[]);
    restart(dir.path());

    let finished = record("own", 1000, Some(&wanted), BgTaskStatus::Completed);
    fs::write(&ends.json, serde_json::to_vec(&finished).unwrap()).unwrap();
    // Even before the first pass ends, a call finds the tasks saved for its
    // scope.
    let (held, release) = test_gate::hold(dir.path(), 0);
    BgTaskRegistry::start_saved_task_scan(dir.path());
    held.recv_timeout(PATIENT).unwrap();
    let (stopped, errors) = stop_within(dir.path(), &wanted, &[], Duration::from_millis(50));
    assert_eq!(stopped, [task_id(1001)]);
    assert_eq!(errors, [UNFINISHED_CHECK]);
    release.send(()).unwrap();
    assert_eq!(stop(dir.path(), &wanted, &[]), (vec![], vec![]));
}

#[test]
fn saved_task_scan_after_a_restart_trusts_only_a_folder_time_that_settled() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = scope("worker");
    let first = save(
        dir.path(),
        &record("session", 1, None, BgTaskStatus::Completed),
    );
    let folder = first.session_dir;
    // The folder's time is too recent, or in the future because the clock was
    // set back, or it was settled but isn't any more after the restart.
    let now = SystemTime::now();
    let hour = Duration::from_secs(3600);
    for (number, saved_at, later) in [
        (2, now, now),
        (3, now + hour, now + hour),
        (4, now - hour, now - hour + Duration::from_nanos(100)),
    ] {
        set_changed(&folder, saved_at);
        assert_eq!(stop(dir.path(), &wanted, &[]), (vec![], vec![]));
        restart(dir.path());
        save(
            dir.path(),
            &record("session", number, Some(&wanted), BgTaskStatus::Running),
        );
        set_changed(&folder, later);
        let (stopped, errors) = stop(dir.path(), &wanted, &[]);
        assert_eq!((stopped, errors), (vec![task_id(number)], vec![]));
    }

    let visit = |modified| Visit {
        path: folder.clone(),
        modified,
        looked_at: now,
        begun: false,
    };
    let listed = |at| SessionFolder {
        listed: Some(at),
        ..SessionFolder::default()
    };
    assert!(visit(now - hour).is_listed(&listed(now - hour)));
    assert!(!visit(now + hour).is_listed(&listed(now + hour)));
}

/// Only a record that was read as finished may be skipped for good. This
/// build or user may be unable to read one that the next process can read.
#[test]
fn saved_task_scan_after_a_restart_reads_what_did_not_prove_finished() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = scope("worker");
    let paths = settled_storage(dir.path(), &wanted);
    let running = fs::read(&paths.json).unwrap();
    let newer = String::from_utf8(running.clone()).unwrap().replacen(
        "\"schema_version\":",
        "\"schema_version\":9",
        1,
    );
    for unreadable in [newer.as_bytes(), b"{"] {
        fs::write(&paths.json, unreadable).unwrap();
        stop(dir.path(), &scope("nobody"), &[]);
        restart(dir.path());
        fs::write(&paths.json, &running).unwrap();
        set_changed(&paths.session_dir, an_hour_ago());
        stop(dir.path(), &scope("nobody"), &[]);
        let scan = SavedTaskScan::for_storage(dir.path());
        let listed: usize = scan.state().unfinished.values().map(HashMap::len).sum();
        assert_eq!(listed, 1);
        restart(dir.path());
    }
}

/// A task folder deleted by the garbage collection leaves the file, and so
/// does a session folder.
#[test]
fn saved_task_scan_file_forgets_deleted_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let paths = settled_storage(dir.path(), &scope("worker"));
    stop(dir.path(), &scope("nobody"), &[]);
    restart(dir.path());
    let full = fs::metadata(scan_file(dir.path())).unwrap().len();

    let harness = dir.path().join("runner");
    let session = session_tasks_dir(&harness, "session-3");
    fs::remove_dir_all(session.join(task_id(30))).unwrap();
    fs::remove_dir_all(session_tasks_dir(&harness, "session-4")).unwrap();
    fs::remove_dir_all(&paths.session_dir).unwrap();
    stop(dir.path(), &scope("nobody"), &[]);
    restart(dir.path());
    let known = saved_task_file::read(dir.path());
    let tasks: usize = known.iter().map(|folder| folder.finished.len()).sum();
    assert_eq!((known.len(), tasks), (9, 89));
    assert!(fs::metadata(scan_file(dir.path())).unwrap().len() < full);
}

/// The first pass over a large storage folder takes longer than some
/// processes live, so what it settled until the drain must not be lost.
#[test]
fn saved_task_scan_saves_an_unfinished_pass_when_the_daemon_drains() {
    let dir = tempfile::tempdir().unwrap();
    settled_storage(dir.path(), &scope("worker"));
    let (held, release) = test_gate::hold(dir.path(), 6);
    BgTaskRegistry::start_saved_task_scan(dir.path());
    held.recv_timeout(PATIENT).unwrap();
    let read_before = records_read(dir.path());
    BgTaskRegistry::save_saved_task_scan(dir.path());
    let patience = Instant::now() + PATIENT;
    while !scan_file(dir.path()).exists() {
        assert!(Instant::now() < patience, "nothing was saved");
        std::thread::sleep(Duration::from_millis(5));
    }
    forget(dir.path());
    release.send(()).unwrap();

    stop(dir.path(), &scope("nobody"), &[]);
    let read = records_read(dir.path());
    // The running task's record is read by both.
    assert!(
        read <= 102 - read_before,
        "{read} records read after {read_before}"
    );
}

/// A task that ends in this process is never read by its passes. Before it is
/// saved as finished, its record must say so.
#[test]
fn saved_task_scan_saves_an_ended_task_only_if_its_record_ended() {
    let dir = tempfile::tempdir().unwrap();
    let wanted = scope("worker");
    let registry = BgTaskRegistry::default();
    registry.inner.shutdown.store(true, Ordering::SeqCst);
    for number in [1, 2] {
        let running = record("session", number, Some(&wanted), BgTaskStatus::Running);
        let paths = save(dir.path(), &running);
        registry
            .insert_rehydrated_task(running, paths, true)
            .unwrap();
        let task = registry.task(&task_id(number)).unwrap();
        task.mark_terminal_now(&mut task.lock_state().unwrap().metadata);
    }
    let ended = record("session", 1, Some(&wanted), BgTaskStatus::Completed);
    let paths = registry.task(&task_id(1)).unwrap().paths.clone();
    fs::write(&paths.json, serde_json::to_vec(&ended).unwrap()).unwrap();
    set_changed(&paths.session_dir, an_hour_ago());
    stop(dir.path(), &scope("nobody"), &[registry.clone()]);
    restart(dir.path());
    registry.detach();
    let known = saved_task_file::read(dir.path());
    assert_eq!(known.len(), 1);
    assert_eq!(known[0].finished, [1]);
    assert_eq!(known[0].open, [task_id(2)]);
}

/// The priority (Linux nice value) of the calling thread.
#[cfg(target_os = "linux")]
pub(super) fn nice() -> i32 {
    // SAFETY: Reads a value of the calling thread.
    unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) }
}

/// On a busy machine a thread with low priority hardly runs, so a waiting call
/// must not depend on it, not even for the rest of a pass it began.
#[cfg(target_os = "linux")]
#[test]
fn saved_task_scan_continues_at_normal_priority_while_a_call_waits() {
    let dir = tempfile::tempdir().unwrap();
    settled_storage(dir.path(), &scope("worker"));
    let (normal, low) = (nice(), (nice() + 5).min(19));
    // The running task's session comes first, then two with ten tasks each.
    let (held, release) = test_gate::hold(dir.path(), 3);
    BgTaskRegistry::start_saved_task_scan(dir.path());
    held.recv_timeout(PATIENT).unwrap();
    let scan = SavedTaskScan::for_storage(dir.path());
    let before = records_read(dir.path());
    std::thread::scope(|threads| {
        let call = threads.spawn(|| stop(dir.path(), &scope("nobody"), &[]));
        while scan.state().waiting_calls == 0 {
            std::thread::sleep(Duration::from_millis(1));
        }
        release.send(()).unwrap();
        assert_eq!(call.join().unwrap(), (vec![], vec![]));
    });
    let read_at = scan.read_at.lock().unwrap().clone();
    assert_eq!(read_at.len(), 101, "each record is read once");
    assert_eq!(read_at[..before], vec![low; before]);
    assert_eq!(read_at[before..], vec![normal; 101 - before]);
}

#[cfg(target_os = "linux")]
#[test]
fn saved_task_scan_rests_again_when_no_call_waits_any_more() {
    let dir = tempfile::tempdir().unwrap();
    settled_storage(dir.path(), &scope("worker"));
    let low = (nice() + 5).min(19);
    let (held, release) = test_gate::hold(dir.path(), 3);
    BgTaskRegistry::start_saved_task_scan(dir.path());
    held.recv_timeout(PATIENT).unwrap();
    let (_, errors) = stop_within(dir.path(), &scope("nobody"), &[], Duration::from_millis(20));
    assert_eq!(errors, [UNFINISHED_CHECK]);
    release.send(()).unwrap();
    let scan = SavedTaskScan::for_storage(dir.path());
    // The first pass, and the one that the call asked for.
    while scan.state().finished < 2 {
        std::thread::sleep(Duration::from_millis(1));
    }
    let read_at = scan.read_at.lock().unwrap().clone();
    assert_eq!(read_at, vec![low; 101]);
}

/// A session can hold thousands of tasks, so a thread also leaves in the
/// middle of a folder, and the next one goes on where it stopped.
#[test]
fn saved_task_scan_hands_over_the_rest_of_a_folder() {
    let dir = tempfile::tempdir().unwrap();
    for number in 0..10 {
        save(
            dir.path(),
            &record("session", number, None, BgTaskStatus::Completed),
        );
    }
    let scan = SavedTaskScan::for_storage(dir.path());
    let pass = Pass {
        number: 2,
        began: Instant::now(),
        live: Vec::new(),
        work: Mutex::default(),
    };
    scan.state().waiting_calls = 1;
    let mut pace = Pace::new(&scan, false);
    assert!(scan.prepare(&pass, &mut pace).unwrap());
    let mut visit = pass.work().waiting.pop().unwrap();
    let mut folder = SessionFolder::default();
    let mut found = Work::default();
    // As if the call stopped waiting after the folder was listed.
    let ids = discover_task_ids(&visit.path).unwrap().0;
    scan.list(&visit.path, &mut folder, ids);
    visit.begun = true;
    folder.open.truncate(4);
    scan.state().waiting_calls = 0;
    assert!(!scan.examine_folder(&pass, &mut visit, &mut folder, &mut found, &mut pace));
    assert_eq!((folder.open.len(), folder.settled.len()), (4, 0));
    scan.state().waiting_calls = 1;
    assert!(scan.examine_folder(&pass, &mut visit, &mut folder, &mut found, &mut pace));
    assert_eq!((folder.open.len(), folder.settled.len()), (0, 4));
    assert_eq!(found.read, 4, "the folder isn't listed again");
}
