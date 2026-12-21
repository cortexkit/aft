use super::*;
use crate::backup::namespace::{AgentHistory, EnterError};
use crate::checkpoint::CheckpointStore;
use crate::harness::Harness;

thread_local! {
    static DURABLE_COMMIT: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

pub(super) fn observe_commit(tx: &rusqlite::Connection) -> Result<(), String> {
    if DURABLE_COMMIT.get().is_some() {
        let level: i64 = tx
            .pragma_query_value(None, "synchronous", |row| row.get(0))
            .map_err(string)?;
        DURABLE_COMMIT.set(Some(level >= 2));
    }
    Ok(())
}

pub(super) fn simulate_power_loss_after_source_deletes(
    db: &DbMutex,
    plan: &Plan,
) -> Result<(), String> {
    if DURABLE_COMMIT.replace(None) == Some(false) {
        db.lock()
            .map_err(string)?
            .execute(
                "DELETE FROM harness_state WHERE harness = ?1 AND key = ?2",
                params![
                    super::super::AGENT_SEGMENT,
                    super::super::alias_key(&plan.native)
                ],
            )
            .map_err(string)?;
        return Err("lost migration commit after source deletion".into());
    }
    Ok(())
}

fn database(root: &Path) -> DbMutex {
    DbMutex::new(crate::db::open(&root.join("aft.db")).unwrap())
}

fn bind(root: &Path, db: &DbMutex, route: &HeadRoute<'_>, project: &str) -> Result<(), String> {
    AgentHistory::register(root, db, route, || Ok(())).map_err(|error| format!("{error:?}"))?;
    bind_before(
        root,
        db,
        route,
        project,
        Instant::now() + std::time::Duration::from_secs(10),
        20,
    )
}

fn edit(root: &Path, ns: &Namespace, path: &Path, before: &str, after: &str, op: &str) {
    fs::write(path, before).unwrap();
    let mut store = undo::store(root, ns);
    store
        .snapshot_with_op(&ns.session, path, op, Some(op))
        .unwrap()
        .unwrap();
    fs::write(path, after).unwrap();
    store.record_post_mutation_states();
}

fn checkpoint(root: &Path, ns: &Namespace, path: &Path, name: &str) {
    let mut store = CheckpointStore::for_portable_history(root.to_owned(), &ns.segment);
    store
        .create_for_files(&ns.session, name, vec![path.to_owned()])
        .unwrap();
}

#[test]
fn agent_history_source_cleanup_cannot_lose_wal_commit() {
    let t = tempfile::tempdir().unwrap();
    let storage = t.path().join("storage");
    fs::create_dir(&storage).unwrap();
    let root = storage.as_path();
    let db = database(root);
    let route = HeadRoute {
        native: Namespace::native(&Harness::Pi, "native"),
        agent: "head-id",
        owner: "owner".into(),
        scope_ref: "scope",
        epoch: 1,
    };
    let path = t.path().join("edited.txt");
    edit(root, &route.native, &path, "before", "after", "edit");
    checkpoint(root, &route.native, &path, "saved");
    DURABLE_COMMIT.set(Some(false));
    bind(root, &db, &route, "project").unwrap();
    assert_eq!(
        resolved(&db, &route.native).unwrap().as_deref(),
        Some(route.agent)
    );
    assert!(!undo::scoped_dir(root, &route.native).exists());
    assert!(!journal(root, route.agent).exists());
    let level: i64 = db
        .lock()
        .unwrap()
        .pragma_query_value(None, "synchronous", |row| row.get(0))
        .unwrap();
    assert_eq!(level, 1);
}

#[test]
fn agent_history_drops_db_only_rows_and_quarantines_corrupt_checkpoint() {
    let t = tempfile::tempdir().unwrap();
    let storage = t.path().join("storage");
    fs::create_dir(&storage).unwrap();
    let root = storage.as_path();
    let db = database(root);
    let route = HeadRoute {
        native: Namespace::native(&Harness::Pi, "native"),
        agent: "head-id",
        owner: "owner".into(),
        scope_ref: "scope",
        epoch: 1,
    };
    let path = t.path().join("expired.txt");
    let mut store = undo::store(root, &route.native);
    store.set_db_pool(std::sync::Arc::new(database(root)));
    store.set_db_project_key("project".into());
    fs::write(&path, "expired").unwrap();
    store
        .snapshot_with_op(&route.native.session, &path, "edit", Some("edit"))
        .unwrap()
        .unwrap();
    assert_eq!(
        backups::list_session_backups(&db.lock().unwrap(), "pi", "native")
            .unwrap()
            .len(),
        1
    );
    remove_tree(&undo::scoped_dir(root, &route.native)).unwrap();
    checkpoint(root, &route.native, &path, "corrupt");
    checkpoint(root, &route.native, &path, "valid");
    let dir = checkpoints::session_dir(root, &route.native);
    fs::write(dir.join("corrupt/meta.json"), b"not json").unwrap();
    bind(root, &db, &route, "project").unwrap();
    assert!(
        backups::list_session_backups(&db.lock().unwrap(), "pi", "native")
            .unwrap()
            .is_empty()
    );
    assert!(
        backups::list_session_backups(&db.lock().unwrap(), "agent", route.agent)
            .unwrap()
            .is_empty()
    );
    let slot = fs::read_dir(dir.with_file_name(".history-quarantine"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    assert_eq!(
        fs::read(slot.path().join("corrupt/meta.json")).unwrap(),
        b"not json"
    );
    let target = checkpoints::session_dir(root, &Namespace::agent(route.agent));
    assert!(target.join("valid/meta.json").is_file());
}

#[test]
fn agent_history_resumes_every_migration_step_and_keeps_undo_order() {
    for stop in [
        "prepared",
        "previous history parked",
        "undo published",
        "checkpoints published",
        "committed",
    ] {
        let t = tempfile::tempdir().unwrap();
        let storage = t.path().join("storage");
        fs::create_dir(&storage).unwrap();
        let root = storage.as_path();
        let path = t.path().join("edited.txt");
        let first = Namespace::native(&Harness::Pi, "first");
        let second = Namespace::native(&Harness::Opencode, "second");
        let agent = Namespace::agent("agent-id");
        let route = |native, epoch| HeadRoute {
            native,
            agent: &agent.session,
            owner: "owner".into(),
            scope_ref: "scope",
            epoch,
        };
        let old = route(first.clone(), 42);
        let current = route(second.clone(), 43);
        let db = database(root);
        edit(root, &first, &path, "zero", "one", "first-edit");
        checkpoint(root, &first, &path, "saved");
        bind(root, &db, &old, "project").unwrap();
        edit(root, &second, &path, "one", "two", "second-edit");
        checkpoint(root, &second, &path, "saved");
        INTERRUPT.set(Some(stop));
        let result = bind(root, &db, &current, "project");
        assert!(matches!(result, Err(message) if message == format!("interrupted after {stop}")));
        assert!(undo::scoped_dir(root, &second).is_dir());
        assert!(checkpoints::session_dir(root, &second).is_dir());
        let native_writer = undo::store(root, &second).snapshot_with_op(
            &second.session,
            &path,
            "outside binder",
            Some("outside binder"),
        );
        assert!(
            native_writer
                .unwrap_err()
                .to_string()
                .contains("interrupted migration"),
            "{stop}"
        );
        drop(db);

        let db = database(root);
        bind(root, &db, &current, "project").unwrap();
        bind(root, &db, &current, "project").unwrap();
        assert!(matches!(
            AgentHistory::enter(root, &db, &old, true),
            Err(EnterError::Stale)
        ));
        drop(AgentHistory::enter(root, &db, &old, false).unwrap());
        let conn = db.lock().unwrap();
        let ids = backups::list_session_backups(&conn, "agent", "agent-id")
            .unwrap()
            .into_iter()
            .map(|row| row.op_id.unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["first-edit", "second-edit"], "{stop}");
        assert!(!undo::scoped_dir(root, &first).exists());
        assert!(!undo::scoped_dir(root, &second).exists());
        assert!(!checkpoints::session_dir(root, &second).exists());
        assert!(!journal(root, &agent.session).exists());
        drop(conn);

        let mut named = CheckpointStore::for_portable_history(root.to_owned(), "agent");
        let mut names = named
            .list(&agent.session)
            .unwrap()
            .into_iter()
            .map(|info| info.name)
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(names, ["saved", "saved-2"]);
        named.restore(&agent.session, "saved").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "one");
        named.restore(&agent.session, "saved-2").unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "two");

        edit(root, &agent, &path, "two", "three", "third-edit");
        let mut store = undo::store(root, &agent);
        assert_eq!(store.history(&agent.session, &path).len(), 3);
        for expected in ["two", "one", "zero"] {
            store.restore_last_operation(&agent.session).unwrap();
            assert_eq!(fs::read_to_string(&path).unwrap(), expected, "{stop}");
        }
    }
}

#[test]
fn agent_history_switch_uses_bound_agent_not_the_native_session_id() {
    let t = tempfile::tempdir().unwrap();
    let storage = t.path().join("storage");
    fs::create_dir(&storage).unwrap();
    let root = storage.as_path();
    let db = database(root);
    let path = t.path().join("edited.txt");
    fs::write(&path, "before").unwrap();
    let old = HeadRoute {
        native: Namespace::native(&Harness::Pi, "old-native"),
        agent: "head-id",
        owner: "owner".into(),
        scope_ref: "scope",
        epoch: 1,
    };
    let new = HeadRoute {
        native: Namespace::native(&Harness::Opencode, "new-native"),
        agent: "head-id",
        owner: "owner".into(),
        scope_ref: "scope",
        epoch: 2,
    };
    let mut undo = crate::backup::BackupStore::new();
    undo.set_storage_dir_for_harness(root.to_owned(), Harness::Pi, 0);
    let mut named = CheckpointStore::for_portable_history(root.to_owned(), "pi");
    {
        bind(root, &db, &old, "project").unwrap();
        let lease = AgentHistory::enter(root, &db, &old, true).unwrap();
        lease.run(&old.native, false, || {
            undo.snapshot_with_op(&old.native.session, &path, "edit", Some("edit"))
                .unwrap()
                .unwrap();
            named
                .create_for_files(&old.native.session, "saved", vec![path.clone()])
                .unwrap();
            fs::write(&path, "after").unwrap();
            undo.record_post_mutation_states();
        });
    }
    bind(root, &db, &new, "project").unwrap();
    let lease = AgentHistory::enter(root, &db, &new, true).unwrap();
    lease.run(&new.native, false, || {
        assert_eq!(undo.history(&new.native.session, &path).len(), 1);
        assert_eq!(named.list(&new.native.session).unwrap()[0].name, "saved");
        undo.restore_last_operation(&new.native.session).unwrap();
    });
    assert_eq!(fs::read_to_string(path).unwrap(), "before");
}

#[test]
fn agent_history_resident_entries_do_not_leak_to_same_named_worker() {
    let t = tempfile::tempdir().unwrap();
    let storage = t.path().join("storage");
    fs::create_dir(&storage).unwrap();
    let db = database(&storage);
    let route = HeadRoute {
        native: Namespace::native(&Harness::Pi, "chat"),
        agent: "shared-text",
        owner: "owner".into(),
        scope_ref: "scope",
        epoch: 1,
    };
    bind(&storage, &db, &route, "project").unwrap();
    let path = t.path().join("edited.txt");
    fs::write(&path, "before").unwrap();
    let mut store = crate::backup::BackupStore::new();
    store.set_storage_dir_for_harness(storage.clone(), Harness::Pi, 0);
    let lease = AgentHistory::enter(&storage, &db, &route, true).unwrap();
    lease.run(&route.native, false, || {
        store
            .snapshot_with_op("chat", &path, "edit", Some("edit"))
            .unwrap()
            .unwrap();
        assert_eq!(store.history("chat", &path).len(), 1);
        assert!(store.history("not-chat", &path).is_empty());
    });
    crate::backup::with_request_harness("pi", || {
        assert!(store.history(route.agent, &path).is_empty());
        assert!(store.preview_latest_path(route.agent, &path).is_err());
        store.record_post_mutation_states();
    });
    lease.run(&route.native, false, || {
        fs::write(&path, "after").unwrap();
        store.record_post_mutation_states();
        store.restore_last_operation("chat").unwrap();
    });
    assert_eq!(fs::read_to_string(path).unwrap(), "before");
}

#[test]
fn agent_history_failed_migration_records_native_until_next_bind() {
    let t = tempfile::tempdir().unwrap();
    let storage = t.path().join("storage");
    fs::create_dir(&storage).unwrap();
    let root = storage.as_path();
    let db = database(root);
    let route = HeadRoute {
        native: Namespace::native(&Harness::Pi, "chat"),
        agent: "head-id",
        owner: "owner".into(),
        scope_ref: "scope",
        epoch: 1,
    };
    let path = t.path().join("edit.txt");
    fs::write(&path, "original").unwrap();
    checkpoint(root, &route.native, &path, "saved");
    let checkpoint = checkpoints::session_dir(root, &route.native).join("saved");
    let blob = fs::read_dir(checkpoint)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.file_name() != "meta.json")
        .unwrap()
        .path();
    let content = fs::read(&blob).unwrap();
    fs::remove_file(&blob).unwrap();
    assert!(bind(root, &db, &route, "project").is_err());
    fs::write(&blob, content).unwrap();
    let mut store = crate::backup::BackupStore::new();
    store.set_storage_dir_for_harness(root.to_owned(), Harness::Pi, 0);
    let lease = AgentHistory::enter(root, &db, &route, true).unwrap();
    lease.run(&route.native, false, || {
        assert!(store
            .snapshot_with_op("forged", &path, "bad", None)
            .is_err());
        store
            .snapshot_with_op("chat", &path, "native edit", None)
            .unwrap()
            .unwrap();
    });
    drop(lease);
    assert_eq!(resolved(&db, &route.native).unwrap(), None);
    assert_eq!(
        undo::store(root, &route.native)
            .history("chat", &path)
            .len(),
        1
    );
    bind(root, &db, &route, "project").unwrap();
    assert_eq!(
        undo::store(root, &Namespace::agent(route.agent))
            .history(route.agent, &path)
            .len(),
        1
    );
}

#[test]
fn agent_history_fences_equal_epoch_and_does_not_compare_epochs_across_refs() {
    let t = tempfile::tempdir().unwrap();
    let root = t.path();
    let db = database(root);
    let route = |session, scope_ref, epoch| HeadRoute {
        native: Namespace::native(&Harness::Pi, session),
        agent: "head-id",
        owner: "owner".into(),
        scope_ref,
        epoch,
    };
    let old = route("old", "scope", 99);
    let equal = route("equal", "scope", 99);
    let recreated = route("recreated", "new-scope", 1);
    bind(root, &db, &old, "project").unwrap();
    assert!(
        AgentHistory::register(root, &db, &equal, || Err("registration failed".into())).is_err()
    );
    drop(AgentHistory::enter(root, &db, &old, true).unwrap());
    bind(root, &db, &equal, "project").unwrap();
    assert!(matches!(
        AgentHistory::enter(root, &db, &old, true),
        Err(EnterError::Stale)
    ));
    bind(root, &db, &recreated, "project").unwrap();
    drop(db);
    let db = database(root);
    assert!(matches!(
        AgentHistory::enter(root, &db, &equal, true),
        Err(EnterError::Stale)
    ));
    let a = AgentHistory::enter(root, &db, &equal, false).unwrap();
    let b = AgentHistory::enter(root, &db, &recreated, false).unwrap();
    assert!(lock(root, recreated.agent, true, Instant::now()).is_err());
    drop((a, b));
    assert!(AgentHistory::enter(root, &db, &recreated, true).is_ok());
}

#[test]
fn agent_history_merges_by_stack_order_and_enforces_depth_at_publish() {
    let t = tempfile::tempdir().unwrap();
    let storage = t.path().join("storage");
    fs::create_dir(&storage).unwrap();
    let root = storage.as_path();
    let db = database(root);
    let route = HeadRoute {
        native: Namespace::native(&Harness::Pi, "chat"),
        agent: "head-id",
        owner: "owner".into(),
        scope_ref: "scope",
        epoch: 1,
    };
    let path = t.path().join("edit.txt");
    for (before, after) in [("zero", "one"), ("one", "two"), ("two", "three")] {
        edit(root, &route.native, &path, before, after, after);
    }
    let session_dir = undo::scoped_dir(root, &route.native);
    let meta = fs::read_dir(session_dir)
        .unwrap()
        .map(Result::unwrap)
        .map(|d| d.path().join("meta.json"))
        .find(|path| path.is_file())
        .unwrap();
    let mut raw: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    for (entry, order) in raw["entries"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip(["30", "20", "10"])
    {
        entry["order"] = order.into();
    }
    fs::write(meta, serde_json::to_vec(&raw).unwrap()).unwrap();
    AgentHistory::register(root, &db, &route, || Ok(())).unwrap();
    bind_before(
        root,
        &db,
        &route,
        "project",
        Instant::now() + std::time::Duration::from_secs(10),
        2,
    )
    .unwrap();
    let agent = Namespace::agent(route.agent);
    let mut store = undo::store(root, &agent);
    assert_eq!(store.history(route.agent, &path).len(), 2);
    for expected in ["two", "one"] {
        store.restore_last_operation(route.agent).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
    }
    assert!(store.history(route.agent, &path).is_empty());
}

#[test]
fn agent_history_keeps_replaced_checkpoint_and_reclaims_an_orphan_stage() {
    let t = tempfile::tempdir().unwrap();
    let storage = t.path().join("storage");
    fs::create_dir(&storage).unwrap();
    let root = storage.as_path();
    let db = database(root);
    let path = t.path().join("edit.txt");
    fs::write(&path, "saved").unwrap();
    let route = HeadRoute {
        native: Namespace::native(&Harness::Pi, "chat"),
        agent: "head-id",
        owner: "owner".into(),
        scope_ref: "scope",
        epoch: 1,
    };
    checkpoint(root, &route.native, &path, "saved");
    let dir = checkpoints::session_dir(root, &route.native);
    fs::rename(dir.join("saved"), dir.join("saved.aft-replaced")).unwrap();
    fs::create_dir(dir.join("saved")).unwrap();
    fs::write(dir.join("saved/meta.json"), b"corrupt").unwrap();
    bind(root, &db, &route, "project").unwrap();
    let target = Namespace::agent(route.agent);
    let mut store = CheckpointStore::for_portable_history(root.to_owned(), "agent");
    assert_eq!(store.list(route.agent).unwrap()[0].name, "saved");
    let orphan = staging(&checkpoints::session_dir(root, &target));
    fs::create_dir_all(&orphan).unwrap();
    fs::write(orphan.join("partial"), b"interrupted staging").unwrap();
    bind(root, &db, &route, "project").unwrap();
    assert!(!orphan.exists());
}

#[test]
fn agent_history_keeps_checkpoints_over_cap_until_a_create() {
    let t = tempfile::tempdir().unwrap();
    let storage = t.path().join("storage");
    fs::create_dir(&storage).unwrap();
    let root = storage.as_path();
    let db = database(root);
    let path = t.path().join("edit.txt");
    fs::write(&path, "saved").unwrap();
    for (epoch, harness, native) in [(1, Harness::Pi, "first"), (2, Harness::Opencode, "second")] {
        let route = HeadRoute {
            native: Namespace::native(&harness, native),
            agent: "head-id",
            owner: "owner".into(),
            scope_ref: "scope",
            epoch,
        };
        for index in 0..11 {
            checkpoint(root, &route.native, &path, &format!("{native}-{index}"));
        }
        bind(root, &db, &route, "project").unwrap();
    }
    let mut store = CheckpointStore::for_portable_history(root.to_owned(), "agent");
    assert_eq!(store.list("head-id").unwrap().len(), 22);
    assert_eq!(
        store
            .create_for_files("head-id", "next", vec![path])
            .unwrap()
            .evicted
            .len(),
        3
    );
    assert_eq!(store.list("head-id").unwrap().len(), 20);
}
