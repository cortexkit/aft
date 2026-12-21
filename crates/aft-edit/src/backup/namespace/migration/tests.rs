use super::*;
use crate::backup::namespace::{with_agent_request, AgentHistory, EnterError};
use crate::checkpoint::CheckpointStore;
use crate::harness::Harness;

fn database(root: &Path) -> DbMutex {
    DbMutex::new(crate::db::open(&root.join("aft.db")).unwrap())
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
            epoch,
        };
        let old = route(first.clone(), 42);
        let current = route(second.clone(), 43);
        let db = database(root);
        edit(root, &first, &path, "zero", "one", "first-edit");
        checkpoint(root, &first, &path, "saved");
        drop(AgentHistory::enter(root, &db, &old, "project", true).unwrap());
        edit(root, &second, &path, "one", "two", "second-edit");
        checkpoint(root, &second, &path, "saved");
        INTERRUPT.set(Some(stop));
        let result = AgentHistory::enter(root, &db, &current, "project", true);
        assert!(
            matches!(result, Err(EnterError::Unavailable(message)) if message == format!("interrupted after {stop}"))
        );
        assert!(undo::scoped_dir(root, &second).is_dir());
        assert!(checkpoints::session_dir(root, &second).is_dir());
        drop(db);

        let db = database(root);
        drop(AgentHistory::enter(root, &db, &current, "project", true).unwrap());
        drop(AgentHistory::enter(root, &db, &current, "project", true).unwrap());
        assert!(matches!(
            AgentHistory::enter(root, &db, &old, "project", true),
            Err(EnterError::Stale)
        ));
        drop(AgentHistory::enter(root, &db, &old, "project", false).unwrap());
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
        epoch: 1,
    };
    let new = HeadRoute {
        native: Namespace::native(&Harness::Opencode, "new-native"),
        agent: "head-id",
        epoch: 2,
    };
    let mut undo = crate::backup::BackupStore::new();
    undo.set_storage_dir_for_harness(root.to_owned(), Harness::Pi, 0);
    let mut named = CheckpointStore::for_portable_history(root.to_owned(), "pi");
    {
        let _lease = AgentHistory::enter(root, &db, &old, "project", true).unwrap();
        with_agent_request(&old.native.session, old.agent, || {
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
    let _lease = AgentHistory::enter(root, &db, &new, "project", true).unwrap();
    with_agent_request(&new.native.session, new.agent, || {
        assert_eq!(undo.history(&new.native.session, &path).len(), 1);
        assert_eq!(named.list(&new.native.session).unwrap()[0].name, "saved");
        undo.restore_last_operation(&new.native.session).unwrap();
    });
    assert_eq!(fs::read_to_string(path).unwrap(), "before");
}
