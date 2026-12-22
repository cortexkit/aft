use super::*;
use crate::backup::BackupStore;
use crate::checkpoint::CheckpointStore;
use crate::error::AftError;
use std::fs;

thread_local! {
    static CRASH_BEFORE_COMMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static BEFORE_REGISTER: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    static WAITING_FOR_REGISTRAR: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
    static HAS_REGISTRAR: RefCell<Option<Box<dyn FnOnce()>>> = const { RefCell::new(None) };
}

pub(super) fn before_commit() {
    if CRASH_BEFORE_COMMIT.get() {
        std::process::exit(42);
    }
}

pub(super) fn before_register() {
    if let Some(run) = BEFORE_REGISTER.with(|slot| slot.borrow_mut().take()) {
        run();
    }
}

pub(super) fn waiting_for_registrar() {
    if let Some(run) = WAITING_FOR_REGISTRAR.with(|slot| slot.borrow_mut().take()) {
        run();
    }
}

pub(super) fn has_registrar() {
    if let Some(run) = HAS_REGISTRAR.with(|slot| slot.borrow_mut().take()) {
        run();
    }
}

fn route() -> HeadRoute<'static> {
    HeadRoute {
        native: Namespace::native(&Harness::Pi, "chat-pi"),
        agent: "head-id",
        owner: "prefrontal".into(),
        scope_ref: "scope-a",
        epoch: 1,
    }
}

fn db(root: &Path) -> DbMutex {
    DbMutex::new(crate::db::open(&root.join("aft.db")).unwrap())
}

fn store(root: &Path) -> BackupStore {
    let mut store = BackupStore::new();
    store.set_storage_dir_for_harness(root.to_owned(), Harness::Pi, 72);
    store
}

fn edit(store: &mut BackupStore, session: &str, path: &Path, op: &str, next: &str) {
    assert!(store
        .snapshot_with_op(session, path, op, Some(op))
        .unwrap()
        .is_some());
    fs::write(path, next).unwrap();
    store.record_post_mutation_states();
}

#[test]
fn undo_skip_comparison_ignores_newer_steps_from_other_sessions() {
    use crate::backup::BackupSkippedReason;

    let project = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let path = project.path().join("tracked.txt");
    fs::write(&path, "original").unwrap();
    let mut store = store(storage.path());
    store.record_skipped_without_snapshot("skipped", &path, "skip", BackupSkippedReason::Disabled);
    edit(&mut store, "other", &path, "saved", "other session");
    with_request_harness("opencode", || {
        edit(&mut store, "skipped", &path, "saved", "other harness");
    });
    assert_eq!(
        store.latest_skipped_reason_for_undo("skipped", None),
        Some(BackupSkippedReason::Disabled)
    );
    assert_eq!(
        store.take_latest_skipped_reason_for_undo("skipped", None),
        Some(BackupSkippedReason::Disabled)
    );
}

#[test]
fn agent_history_starts_empty_and_follows_a_harness_switch() {
    let fixture = tempfile::tempdir().unwrap();
    let root = fixture.path();
    let storage = root.join("storage");
    fs::create_dir(&storage).unwrap();
    let db = db(&storage);
    let route = route();
    let session = &route.native.session;
    let path = root.join("tracked.txt");
    fs::write(&path, "original").unwrap();
    let mut backups = store(&storage);
    let mut checkpoints = CheckpointStore::for_portable_history(storage.clone(), "pi");
    edit(&mut backups, session, &path, "native", "before upgrade");
    checkpoints
        .create_for_files(session, "saved", vec![path.clone()])
        .unwrap();
    let read = AgentHistory::for_alias(&storage, route.agent, false).unwrap();
    read.run(&route.native, true, || {
        assert!(backups.history(session, &path).is_empty());
        assert!(checkpoints.list(session).unwrap().is_empty());
    });
    drop(read);
    assert!(binding(&db.lock().unwrap(), route.agent).unwrap().is_none());
    let lease = AgentHistory::enter(&storage, &db, &route, Access::Write).unwrap();
    lease.run(&route.native, false, || {
        edit(&mut backups, session, &path, "agent", "after upgrade");
        checkpoints
            .create(session, "saved", Vec::new(), &backups)
            .unwrap();
    });
    drop(lease);
    let next = HeadRoute {
        native: Namespace::native(&Harness::Opencode, "chat-opencode"),
        epoch: 2,
        ..route.clone()
    };
    let lease = AgentHistory::enter(&storage, &db, &next, Access::Write).unwrap();
    lease.run(&next.native, false, || {
        let session = &next.native.session;
        assert_eq!(checkpoints.list(session).unwrap().len(), 1);
        let restored = backups.restore_last_operation(session).unwrap();
        assert_eq!(restored.op_id, "agent");
        assert_eq!(fs::read_to_string(&path).unwrap(), "before upgrade");
        assert!(matches!(
            backups.plan_last_operation(session),
            Err(AftError::NoUndoHistory { .. })
        ));
        checkpoints.restore(session, "saved").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "after upgrade");
    });
    assert_eq!(backups.history(session, &path).len(), 1);
    checkpoints.restore(session, "saved").unwrap();
    assert_eq!(fs::read_to_string(&path).unwrap(), "before upgrade");
}

#[test]
fn agent_history_undo_protects_newer_native_edits_after_downgrade() {
    let fixture = tempfile::tempdir().unwrap();
    let storage = fixture.path().join("storage");
    fs::create_dir(&storage).unwrap();
    let db = db(&storage);
    let route = route();
    let session = &route.native.session;
    let path = fixture.path().join("tracked.txt");
    fs::write(&path, "original").unwrap();
    let lease = AgentHistory::enter(&storage, &db, &route, Access::Write).unwrap();
    lease.run(&route.native, false, || {
        edit(&mut store(&storage), session, &path, "upgraded", "agent");
    });
    drop(lease);

    // Without agent routing, the old binary writes to the native stack.
    edit(&mut store(&storage), session, &path, "downgraded", "native");

    let lease = AgentHistory::enter(&storage, &db, &route, Access::Write).unwrap();
    lease.run(&route.native, false, || {
        let mut store = store(&storage);
        let error = store.restore_latest(session, &path).unwrap_err();
        assert!(error.to_string().contains("changed outside AFT"), "{error}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "native");
        assert_eq!(store.history(session, &path).len(), 1);
    });
}

#[test]
fn agent_history_recognises_the_last_of_two_writes_after_a_crash() {
    let fixture = tempfile::tempdir().unwrap();
    let storage = fixture.path().join("storage");
    fs::create_dir(&storage).unwrap();
    let db = db(&storage);
    let route = route();
    let session = &route.native.session;
    let path = fixture.path().join("tracked.txt");
    fs::write(&path, "original").unwrap();
    let lease = AgentHistory::enter(&storage, &db, &route, Access::Write).unwrap();
    lease.run(&route.native, false, || {
        // One step writes the file twice, then AFT stops before finishing it.
        let mut store = store(&storage);
        crate::backup::with_expected_content(b"first", || {
            store.snapshot_with_op(session, &path, "patch", Some("patch"))
        })
        .unwrap();
        fs::write(&path, "first").unwrap();
        store.expect_content_in_step(session, "patch", &path, b"second");
        fs::write(&path, "second").unwrap();
    });
    lease.run(&route.native, false, || {
        // An outside change would be refused here.
        store(&storage).restore_latest(session, &path).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "original");
    });
}

#[test]
fn agent_history_registration_crash_leaves_native_state() {
    const CHILD_ROOT: &str = "AFT_HISTORY_CRASH_TEST_ROOT";
    if let Some(storage) = std::env::var_os(CHILD_ROOT) {
        let storage = std::path::PathBuf::from(storage);
        CRASH_BEFORE_COMMIT.set(true);
        let _lease = AgentHistory::enter(&storage, &db(&storage), &route(), Access::Write).unwrap();
        panic!("registration did not reach the crash point");
    }

    let fixture = tempfile::tempdir().unwrap();
    let storage = fixture.path().join("storage");
    fs::create_dir(&storage).unwrap();
    let path = fixture.path().join("old.txt");
    fs::write(&path, "zero").unwrap();
    let route = route();
    let mut store = store(&storage);
    edit(&mut store, &route.native.session, &path, "native", "one");
    let (_, module) = module_path!().split_once("::").unwrap();
    let test = format!("{module}::agent_history_registration_crash_leaves_native_state");
    let status = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", &test])
        .env(CHILD_ROOT, &storage)
        .status()
        .unwrap();
    assert_eq!(status.code(), Some(42));

    let db = db(&storage);
    {
        let conn = db.lock().unwrap();
        assert!(binding(&conn, route.agent).unwrap().is_none());
        assert!(bound_agent(&conn, &route.native).unwrap().is_none());
    }
    let read = AgentHistory::for_alias(&storage, route.agent, false).unwrap();
    read.run(&route.native, true, || {
        assert!(store.history(&route.native.session, &path).is_empty());
    });
    drop(read);
    assert_eq!(store.history(&route.native.session, &path).len(), 1);
    assert!(AgentHistory::enter(&storage, &db, &route, Access::Write).is_ok());
}

#[test]
fn agent_history_different_edits_share_the_lease() {
    let fixture = tempfile::tempdir().unwrap();
    let storage = fixture.path().join("storage");
    fs::create_dir(&storage).unwrap();
    let db = db(&storage);
    let route = route();
    let held = AgentHistory::enter(&storage, &db, &route, Access::Write).unwrap();
    std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let other = AgentHistory::enter(&storage, &db, &route, Access::Write).unwrap();
                let path = fixture.path().join("other.txt");
                fs::write(&path, "zero").unwrap();
                other.run(&route.native, false, || {
                    edit(
                        &mut store(&storage),
                        &route.native.session,
                        &path,
                        "other",
                        "one",
                    )
                });
            })
            .join()
            .unwrap();
    });
    let path = fixture.path().join("first.txt");
    fs::write(&path, "zero").unwrap();
    held.run(&route.native, false, || {
        edit(
            &mut store(&storage),
            &route.native.session,
            &path,
            "first",
            "one",
        )
    });
}

#[test]
fn agent_history_parallel_registration_rechecks_the_shared_binding() {
    let root = tempfile::tempdir().unwrap();
    let db = db(root.path());
    let route = route();
    let (observed, waiting) = std::sync::mpsc::channel();
    let (resume, continuation) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let loser = scope.spawn(|| {
            BEFORE_REGISTER.set(Some(Box::new(move || {
                observed.send(()).unwrap();
                continuation.recv_timeout(Duration::from_secs(10)).unwrap();
            })));
            AgentHistory::enter(root.path(), &db, &route, Access::Write).map(drop)
        });
        waiting.recv_timeout(Duration::from_secs(10)).unwrap();
        let _winner = AgentHistory::enter(root.path(), &db, &route, Access::Write).unwrap();
        resume.send(()).unwrap();
        assert!(
            loser.join().unwrap().is_ok(),
            "matching writer must share the lease"
        );
    });
}

#[test]
fn agent_history_one_contender_drains_writes_and_warm_writes_bypass_it() {
    let root = tempfile::tempdir().unwrap();
    let db = db(root.path());
    let old = route();
    let next = HeadRoute {
        native: Namespace::native(&Harness::Opencode, "next"),
        epoch: old.epoch + 1,
        ..old.clone()
    };
    let held = AgentHistory::enter(root.path(), &db, &old, Access::Write).unwrap();
    let (registrar, leader_ready) = std::sync::mpsc::channel();
    let (resume, keep_registering) = std::sync::mpsc::channel();
    let (waiting, follower_ready) = std::sync::mpsc::channel();
    let (admitted, leader_admitted) = std::sync::mpsc::channel();
    let (complete, keep_leader_lease) = std::sync::mpsc::channel();
    let timeout = Duration::from_secs(10);
    std::thread::scope(|scope| {
        let (root_path, db_ref, next_route) = (root.path(), &db, &next);
        let leader = scope.spawn(move || {
            HAS_REGISTRAR.set(Some(Box::new(move || {
                registrar.send(()).unwrap();
                keep_registering.recv_timeout(timeout).unwrap();
            })));
            let _lease = AgentHistory::enter(root_path, db_ref, next_route, Access::Write).unwrap();
            admitted.send(()).unwrap();
            keep_leader_lease.recv_timeout(timeout).unwrap();
        });
        leader_ready.recv_timeout(timeout).unwrap();
        let follower = scope.spawn(|| {
            WAITING_FOR_REGISTRAR.set(Some(Box::new(move || waiting.send(()).unwrap())));
            AgentHistory::enter(root.path(), &db, &next, Access::Write).map(drop)
        });
        follower_ready.recv_timeout(timeout).unwrap();
        drop(AgentHistory::enter(root.path(), &db, &old, Access::Write).unwrap());
        drop(held);
        resume.send(()).unwrap();
        leader_admitted.recv_timeout(timeout).unwrap();
        assert!(follower.join().unwrap().is_ok());
        complete.send(()).unwrap();
        leader.join().unwrap();
    });
}

#[test]
fn agent_history_epoch_bump_shares_the_unchanged_writer_lease() {
    let root = tempfile::tempdir().unwrap();
    let db = db(root.path());
    let old = route();
    let next = HeadRoute {
        epoch: old.epoch + 1,
        ..old.clone()
    };
    let held = AgentHistory::enter(root.path(), &db, &old, Access::Write).unwrap();
    let budget = crate::bounded_io::Budget::after(Duration::from_millis(500));
    crate::bounded_io::with_budget(Some(budget), || {
        let _updated = AgentHistory::enter(root.path(), &db, &next, Access::Write).unwrap();
        assert!(matches!(
            AgentHistory::enter(root.path(), &db, &old, Access::Write),
            Err(EnterError::Stale)
        ));
    });
    assert!(binding(&db.lock().unwrap(), old.agent)
        .unwrap()
        .unwrap()
        .matches(&next));
    drop(held);
}

#[test]
fn detached_history_selection_does_not_hold_the_writer_lease() {
    let root = tempfile::tempdir().unwrap();
    let db = db(root.path());
    let old = route();
    let next = HeadRoute {
        native: Namespace::native(&Harness::Opencode, "next"),
        epoch: old.epoch + 1,
        ..old.clone()
    };
    let held = AgentHistory::enter(root.path(), &db, &old, Access::Write).unwrap();
    let detached = held.run(&old.native, false, RequestNamespace::capture);
    drop(held);
    let budget = crate::bounded_io::Budget::after(Duration::from_millis(500));
    let _next = crate::bounded_io::with_budget(Some(budget), || {
        AgentHistory::enter(root.path(), &db, &next, Access::Write).unwrap()
    });
    RequestNamespace::run(detached, || {
        assert_eq!(request_session(&old.native.session).unwrap(), old.agent);
    });
}

#[test]
fn agent_history_wait_keeps_reply_margin_and_caps_long_requests() {
    for (duration, expected) in [(1, 500), (30, 5000)] {
        let budget = crate::bounded_io::Budget::after(Duration::from_secs(duration));
        let latest = Instant::now() + Duration::from_millis(expected);
        crate::bounded_io::with_budget(Some(budget), || {
            assert!(request_deadline() <= latest + Duration::from_millis(10));
        });
    }
}

#[test]
fn agent_history_switch_waits_for_an_admitted_old_writer_to_drain() {
    let root = tempfile::tempdir().unwrap();
    let db = db(root.path());
    let old = route();
    let next = HeadRoute {
        native: Namespace::native(&Harness::Opencode, "next"),
        epoch: 2,
        ..old.clone()
    };
    let held = AgentHistory::enter(root.path(), &db, &old, Access::Write).unwrap();
    let budget = crate::bounded_io::Budget::after(Duration::from_millis(500));
    let blocked = crate::bounded_io::with_budget(Some(budget), || {
        AgentHistory::enter(root.path(), &db, &next, Access::Write)
    });
    assert!(matches!(blocked, Err(EnterError::Unavailable(_))));
    assert!(binding(&db.lock().unwrap(), old.agent)
        .unwrap()
        .unwrap()
        .matches(&old));
    drop(held);
    assert!(AgentHistory::enter(root.path(), &db, &next, Access::Write).is_ok());
    assert!(matches!(
        AgentHistory::enter(root.path(), &db, &old, Access::Write),
        Err(EnterError::Stale)
    ));
}

#[test]
fn agent_history_purge_registers_without_releasing_its_lease() {
    let root = tempfile::tempdir().unwrap();
    let db = db(root.path());
    let old = route();
    drop(AgentHistory::enter(root.path(), &db, &old, Access::Write).unwrap());
    let next = HeadRoute {
        native: Namespace::native(&Harness::Opencode, "next"),
        epoch: old.epoch + 1,
        ..old.clone()
    };
    BEFORE_REGISTER.set(Some(Box::new(|| {
        panic!("purge released its exclusive lease")
    })));
    let purge = AgentHistory::enter(root.path(), &db, &next, Access::Purge).unwrap();
    BEFORE_REGISTER.set(None);
    assert!(binding(&db.lock().unwrap(), old.agent)
        .unwrap()
        .unwrap()
        .matches(&next));
    let probe = open_agent_lock(root.path(), old.agent).unwrap();
    assert!(!try_lock(&probe, false).unwrap());
    drop(purge);
    assert!(try_lock(&probe, false).unwrap());
}

#[test]
fn agent_history_operator_purge_resolves_session_and_harness_filters() {
    use crate::backup::purge::{purge_backups, PurgeRequest};

    for session in [None, Some("chat-pi".to_owned())] {
        let fixture = tempfile::tempdir().unwrap();
        let storage = fixture.path().join("storage");
        fs::create_dir(&storage).unwrap();
        let db = std::sync::Arc::new(db(&storage));
        let route = route();
        let path = fixture.path().join("tracked.txt");
        fs::write(&path, "original").unwrap();
        let mut store = store(&storage);
        let lease = AgentHistory::enter(&storage, &db, &route, Access::Write).unwrap();
        lease.run(&route.native, false, || {
            edit(&mut store, &route.native.session, &path, "edit", "new")
        });
        drop(lease);
        let report = purge_backups(
            &PurgeRequest {
                storage_dir: storage.clone(),
                path: Some(path.clone()),
                harness: Some("pi".into()),
                session,
                dry_run: false,
            },
            Some(db.clone()),
            &[],
        );
        assert!(report.is_complete(), "{report:?}");
        let read = AgentHistory::for_alias(&storage, route.agent, false).unwrap();
        read.run(&route.native, true, || {
            assert!(store.history(&route.native.session, &path).is_empty())
        });
    }
}

#[test]
fn agent_history_path_purge_only_drains_agents_with_a_match() {
    use crate::backup::purge::{purge_backups, PurgeRequest};

    let fixture = tempfile::tempdir().unwrap();
    let storage_dir = fixture.path().join("storage");
    fs::create_dir(&storage_dir).unwrap();
    let storage = storage_dir.as_path();
    let db = std::sync::Arc::new(db(storage));
    let unrelated = route();
    let matching = HeadRoute {
        agent: "matching-agent",
        native: Namespace::native(&Harness::Pi, "matching-session"),
        scope_ref: "matching-scope",
        ..unrelated.clone()
    };
    let keep = fixture.path().join("keep.txt");
    let purge = fixture.path().join("purge.txt");
    let mut store = store(storage);
    let write = |store: &mut BackupStore, route: &HeadRoute<'_>, path: &Path| {
        fs::write(path, "original").unwrap();
        let lease = AgentHistory::enter(storage, &db, route, Access::Write).unwrap();
        lease.run(&route.native, false, || {
            edit(store, &route.native.session, path, "edit", "new");
        });
        lease
    };
    let _unrelated_lease = write(&mut store, &unrelated, &keep);
    let matching_lease = write(&mut store, &matching, &purge);
    let request = PurgeRequest {
        storage_dir: storage.to_owned(),
        path: Some(purge.clone()),
        harness: None,
        session: None,
        dry_run: false,
    };
    let run = || {
        let budget = crate::bounded_io::Budget::after(Duration::from_millis(500));
        crate::bounded_io::with_budget(Some(budget), || {
            purge_backups(&request, Some(db.clone()), &[])
        })
    };
    let busy_match = run();
    assert_eq!(busy_match.failures.len(), 1, "{busy_match:?}");
    assert_eq!(busy_match.failures[0].session, matching.agent);
    drop(matching_lease);
    let removed = run();
    assert!(removed.is_complete(), "{removed:?}");
    assert_eq!(removed.removed.sessions, [matching.agent]);
}

#[test]
fn agent_history_epoch_fence_accepts_a_return_with_a_new_epoch() {
    let fixture = tempfile::tempdir().unwrap();
    let storage = fixture.path();
    let db = db(storage);
    let first = route();
    let second = HeadRoute {
        native: Namespace::native(&Harness::Opencode, "chat-opencode"),
        scope_ref: "scope-b",
        ..first.clone()
    };
    drop(AgentHistory::enter(storage, &db, &first, Access::Write).unwrap());
    drop(AgentHistory::for_alias(storage, second.agent, false).unwrap());
    drop(AgentHistory::enter(storage, &db, &first, Access::Write).unwrap());
    drop(AgentHistory::enter(storage, &db, &second, Access::Write).unwrap());
    assert!(matches!(
        AgentHistory::enter(storage, &db, &first, Access::Write),
        Err(EnterError::Stale)
    ));
    let returned = HeadRoute { epoch: 2, ..first };
    let lease = AgentHistory::enter(storage, &db, &returned, Access::Write).unwrap();
    drop(lease);
    assert!(matches!(
        AgentHistory::enter(storage, &db, &second, Access::Write),
        Err(EnterError::Stale)
    ));
}

#[test]
fn agent_history_adoption_repoints_only_the_alias() {
    let fixture = tempfile::tempdir().unwrap();
    let storage_dir = fixture.path().join("storage");
    fs::create_dir(&storage_dir).unwrap();
    let storage = storage_dir.as_path();
    let db = db(storage);
    let former = HeadRoute {
        epoch: 100,
        ..route()
    };
    let adopted = HeadRoute {
        agent: "new-agent",
        scope_ref: "new-ref",
        epoch: 1,
        ..former.clone()
    };
    let path = fixture.path().join("adopted.txt");
    fs::write(&path, "original").unwrap();
    let mut store = store(storage);
    let old = AgentHistory::enter(storage, &db, &former, Access::Write).unwrap();
    old.run(&former.native, false, || {
        edit(
            &mut store,
            &former.native.session,
            &path,
            "old edit",
            "pre-adoption",
        );
    });
    drop(old);

    let adopted_lease = AgentHistory::enter(storage, &db, &adopted, Access::Write).unwrap();
    assert_eq!(
        bound_agent(&db.lock().unwrap(), &former.native)
            .unwrap()
            .as_deref(),
        Some(adopted.agent)
    );
    adopted_lease.run(&adopted.native, false, || {
        let session = &adopted.native.session;
        assert!(store.history(session, &path).is_empty());
        edit(&mut store, session, &path, "new edit", "post-adoption");
        assert_eq!(
            store.restore_last_operation(session).unwrap().op_id,
            "new edit"
        );
        assert!(matches!(
            store.restore_last_operation(session),
            Err(AftError::NoUndoHistory { .. })
        ));
        assert_eq!(fs::read_to_string(&path).unwrap(), "pre-adoption");
    });
    assert!(matches!(
        AgentHistory::enter(storage, &db, &former, Access::Write),
        Err(EnterError::Stale)
    ));
    let read = AgentHistory::for_alias(storage, former.agent, false).unwrap();
    read.run(&former.native, true, || {
        assert_eq!(store.history(&former.native.session, &path).len(), 1);
    });
}

#[test]
fn agent_history_opened_for_a_task_leaves_the_binding_alone() {
    let fixture = tempfile::tempdir().unwrap();
    let storage = fixture.path();
    let db = db(storage);
    let old = route();
    let for_task = || AgentHistory::for_task(storage, &db, &old.native, old.agent);
    // A chat that only ran shell commands has no binding, and gets none.
    drop(for_task().unwrap());
    assert!(bound_agent(&db.lock().unwrap(), &old.native)
        .unwrap()
        .is_none());
    drop(AgentHistory::enter(storage, &db, &old, Access::Write).unwrap());
    let moved = HeadRoute {
        native: Namespace::native(&Harness::Opencode, "next"),
        epoch: 2,
        ..old.clone()
    };
    drop(AgentHistory::enter(storage, &db, &moved, Access::Write).unwrap());
    drop(for_task().unwrap());
    assert!(binding(&db.lock().unwrap(), old.agent)
        .unwrap()
        .unwrap()
        .matches(&moved));
    let adopter = HeadRoute {
        agent: "adopter",
        scope_ref: "adopter",
        ..old.clone()
    };
    drop(AgentHistory::enter(storage, &db, &adopter, Access::Write).unwrap());
    assert!(matches!(for_task(), Err(EnterError::Stale)));
}

#[test]
fn agent_history_for_a_task_gives_up_on_a_busy_lease_or_database() {
    let fixture = tempfile::tempdir().unwrap();
    let storage = fixture.path();
    let db = db(storage);
    let route = route();
    let for_task = || {
        let budget = crate::bounded_io::Budget::after(Duration::from_millis(600));
        crate::bounded_io::with_budget(Some(budget), || {
            AgentHistory::for_task(storage, &db, &route.native, route.agent)
        })
    };
    let purge = AgentHistory::enter(storage, &db, &route, Access::Purge).unwrap();
    assert!(matches!(for_task(), Err(EnterError::Unavailable(_))));
    drop(purge);
    let conn = db.lock().unwrap();
    assert!(matches!(for_task(), Err(EnterError::Unavailable(_))));
    drop(conn);
    assert!(for_task().is_ok());
}

/// A foreground command of a head's program is recorded under the program's
/// run, yet it writes into the head's project and is undone from its chat.
#[test]
fn managed_head_of_task_covers_the_heads_own_programs_only() {
    let stamp = |kind: &str, attributes: serde_json::Value| -> ScopeStamp {
        serde_json::from_value(serde_json::json!({
            "owner":{"kind":"reserved", "module_id":"prefrontal"}, "ref":"scope",
            "scope_epoch":1, "kind":kind, "owner_authorized":true, "attributes":attributes,
            "parent":{"owner":{"kind":"reserved", "module_id":"prefrontal"}, "ref":"parent", "scope_epoch":1},
            "parent_state":"linked"
        }))
        .unwrap()
    };
    let agent = serde_json::json!({"agent_id":"head-id"});
    let run = serde_json::json!({"agent_id":"head-id", "run_id":"run"});
    let worker_run = serde_json::json!({"on_behalf_of_agent":"head-id", "run_id":"run"});
    let of_task = |harness, stamp: &ScopeStamp| {
        managed_head_of_task(harness, "chat", stamp).map(|(native, agent)| {
            assert_eq!(native, Namespace::native(&Harness::Pi, "chat"));
            agent.to_owned()
        })
    };
    let head = Some("head-id".to_owned());
    assert_eq!(of_task("pi", &stamp("head", agent.clone())), head);
    assert_eq!(of_task("pi", &stamp("ephemeral", run.clone())), head);
    assert_eq!(of_task("pi", &stamp("ephemeral", agent.clone())), None);
    assert_eq!(of_task("pi", &stamp("ephemeral", worker_run)), None);
    assert_eq!(of_task("pi", &stamp("worker", agent.clone())), None);
    assert_eq!(of_task("mcp:client", &stamp("head", agent)), None);
    let mut foreign = stamp("ephemeral", run.clone());
    foreign.parent.as_mut().unwrap().owner = Principal::Direct;
    assert_eq!(of_task("pi", &foreign), None);
    let mut unauthorized = stamp("ephemeral", run);
    unauthorized.owner_authorized = false;
    assert_eq!(of_task("pi", &unauthorized), None);
}
