use super::*;
use crate::backup::boundary::{BoundarySetting, HistoryBoundary};
use crate::backup::namespace::{Access, AgentHistory, HeadRoute};

fn set_boundary(boundary: &HistoryBoundary, root: &Path, setting: BoundarySetting) {
    boundary.commit(root, || Some(setting)).unwrap();
}

#[test]
fn running_copy_publishes_all_counted_steps_under_its_pending_generation() {
    let mut f = Fixture::new();
    let boundary = Arc::new(HistoryBoundary::default());
    let root = f.stores.storage_root.clone();
    set_boundary(&boundary, &root, BoundarySetting::Off);
    set_boundary(&boundary, &root, BoundarySetting::On);
    let admitted = boundary.admit(true);
    let generation = admitted.generation();
    let policy = boundary.clone();
    f.stores = NativeStores::new(
        root.clone(),
        f.registry.clone(),
        None,
        boundary.clone(),
        move |_, _| policy.admit(true),
    );

    let mut source = f.undo(Harness::Pi);
    source.use_history_boundary(boundary.clone());
    let files = [f.root.join("a.txt"), f.root.join("b.txt")];
    for path in &files {
        fs::write(path, b"before").unwrap();
        assert!(source
            .snapshot_with_op("source", path, "edit", Some("both"))
            .unwrap()
            .is_some());
        fs::write(path, b"after").unwrap();
    }
    source.record_post_mutation_states();
    let during = boundary.clone();
    AFTER_PENDING.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(move || {
            let receipt = fs::read_dir(root.join("copy-session-receipts"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.extension().is_some_and(|ext| ext == "json"))
                .unwrap();
            let pending: Value = serde_json::from_slice(&fs::read(receipt).unwrap()).unwrap();
            assert_eq!(pending["plan"]["history_generation"], json!(generation));
            assert!(pending["done"].is_null());
            std::thread::spawn(move || set_boundary(&during, &root, BoundarySetting::Off))
                .join()
                .unwrap();
        }));
    });
    let done = f.copy(&f.root).unwrap();
    assert_eq!(
        (done.undo_files, done.undo_entries, done.omitted),
        (2, 2, None)
    );
    set_boundary(&boundary, &f.stores.storage_root, BoundarySetting::On);
    let mut reopened = f.undo(Harness::Runner);
    reopened.use_history_boundary(boundary);
    for path in files {
        assert_eq!(reopened.disk_history_count("target", &path), 1);
        assert!(reopened.try_history("target", &path).unwrap().is_empty());
        assert_eq!(
            with_history_admission(admitted, || reopened.try_history("target", &path))
                .unwrap()
                .len(),
            1
        );
    }
    let replay = f.copy(&f.root).unwrap();
    assert_eq!(
        (replay.undo_files, replay.undo_entries, replay.already_done),
        (2, 2, true)
    );
    assert_eq!(replay.omitted, None);
}

#[test]
fn agent_copy_applies_policy_before_inspecting_unowned_history() {
    for (enabled, saved) in [
        (true, "empty"),
        (true, "db-only"),
        (false, "empty"),
        (false, "poison"),
    ] {
        let mut f = Fixture::new();
        let root = f.stores.storage_root.clone();
        fs::create_dir_all(&root).unwrap();
        let db = Arc::new(crate::db::DbMutex::new(
            crate::db::open(&root.join("aft.db")).unwrap(),
        ));
        let route = HeadRoute {
            native: Namespace::native(&Harness::Runner, "target"),
            agent: "a",
            owner: "owner".into(),
            scope_ref: "scope",
            epoch: 1,
        };
        drop(AgentHistory::enter(&root, &db, &route, Access::Write).unwrap());
        let boundary = Arc::new(HistoryBoundary::default());
        set_boundary(&boundary, &root, BoundarySetting::On);
        let policy = boundary.clone();
        f.stores = NativeStores::new(
            root.clone(),
            f.registry.clone(),
            Some(db.clone()),
            boundary,
            move |_, _| policy.admit(enabled),
        );

        if saved == "poison" {
            // A read of the history folder would fail, not look like an empty session.
            fs::create_dir_all(root.join("pi/backups")).unwrap();
            fs::write(
                root.join("pi/backups")
                    .join(crate::backup::hash_session("source")),
                b"not a folder",
            )
            .unwrap();
        } else if saved == "db-only" {
            let mut undo = f.undo(Harness::Pi);
            undo.set_db_pool(db.clone());
            undo.set_db_harness(Harness::Pi);
            undo.set_db_project_key("synthetic project".into());
            let path = f.seed_tombstone(&mut undo, "only-db.txt");
            drop(undo);
            fs::remove_dir_all(
                root.join("pi/backups")
                    .join(crate::backup::hash_session("source")),
            )
            .unwrap();
            let cold = f.undo(Harness::Pi);
            cold.set_db_pool(db.clone());
            cold.set_db_harness(Harness::Pi);
            assert_eq!(cold.try_history("source", &path).unwrap().len(), 1);
        }

        let result = f.copy(&f.root);
        match (enabled, saved) {
            (true, "db-only") => assert!(matches!(result, Err(Error::AgentBoundary))),
            (true, _) => assert!(result.unwrap().already_done),
            (false, _) => assert_eq!(result.unwrap().omitted, Some(Omission::HistoryOff)),
        }
    }
}
