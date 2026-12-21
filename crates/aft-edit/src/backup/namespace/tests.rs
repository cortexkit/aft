use super::*;
use crate::backup::BackupStore;
use crate::checkpoint::CheckpointStore;
use crate::error::AftError;
use std::fs;

thread_local! {
    static CRASH_BEFORE_COMMIT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(super) fn before_commit() {
    if CRASH_BEFORE_COMMIT.get() {
        std::process::exit(42);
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
    let read = AgentHistory::enter(&storage, &db, &route, Access::Read).unwrap();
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
    let read = AgentHistory::enter(&storage, &db, &route, Access::Read).unwrap();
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
    drop(AgentHistory::enter(storage, &db, &second, Access::Read).unwrap());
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
