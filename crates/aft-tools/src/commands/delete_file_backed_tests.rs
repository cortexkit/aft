use super::*;
#[cfg(unix)]
use crate::durability::EventKind;
use crate::durability::{take, take_full_syncs};
use std::time::Duration;

struct Fixture {
    _project: tempfile::TempDir,
    storage: tempfile::TempDir,
    tree: tempfile::TempDir,
    ctx: AppContext,
}

impl Fixture {
    fn new(files: usize) -> Self {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        for i in 0..files {
            std::fs::write(
                tree.path().join(format!("leaf-{i}")),
                format!("original-{i}"),
            )
            .unwrap();
        }
        let mut config = crate::config::Config::default();
        config.project_root = Some(project.path().to_path_buf());
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        ctx.backup().lock().set_storage_dir(storage.path().into());
        Self {
            _project: project,
            storage,
            tree,
            ctx,
        }
    }

    fn delete(&self) -> Response {
        let req: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "backed-delete", "command": "delete_file",
            "file": self.tree.path(), "recursive": true,
        }))
        .unwrap();
        handle_delete_file(&req, &self.ctx)
    }
}

fn clear_syncs() {
    take();
    take_full_syncs();
}

#[test]
#[cfg(unix)]
fn backed_delete_commits_one_full_sync_before_unlink_and_restores_after_restart() {
    let fixture = Fixture::new(64);
    clear_syncs();
    let _seam = install_unlink_seam_for_test(Box::new(|stage| {
        if stage == UnlinkStage::BeforeUnlink {
            let events = take();
            assert_eq!(
                take_full_syncs().len(),
                1,
                "one device barrier before the first unlink"
            );
            assert!(events.iter().any(|(kind, _)| *kind == EventKind::FileSync));
        }
    }));
    let response = fixture.delete();
    assert!(response.success, "{:?}", response.data);
    assert!(!fixture.tree.path().exists());
    let mut reopened = aft_engine::test_bridge::search_misc::backup::new_for_test();
    reopened.set_storage_dir(fixture.storage.path().into());
    reopened
        .restore_last_operation(crate::protocol::DEFAULT_SESSION_ID)
        .unwrap();
    for i in 0..64 {
        assert_eq!(
            std::fs::read_to_string(fixture.tree.path().join(format!("leaf-{i}"))).unwrap(),
            format!("original-{i}")
        );
    }
}

#[cfg(any(unix, windows))]
fn delete_after_save(tree: bool, history: bool) {
    use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;
    use std::fs;
    let fixture = Fixture::new(1);
    if history {
        fixture
            .ctx
            .backup()
            .lock()
            .permit_temp_path_snapshots_for_test();
    }
    let leaf = fixture.tree.path().join("leaf-0");
    let file = leaf.clone();
    let _seam = install_unlink_seam_for_test(Box::new(move |stage| {
        if stage == UnlinkStage::BeforePin {
            if tree {
                fs::write(&file, "last save").unwrap();
            } else {
                let other = file.with_extension("saving");
                fs::write(&other, "last save").unwrap();
                fs::rename(other, &file).unwrap();
            }
            assert_eq!(fs::read_to_string(&file).unwrap(), "last save");
        }
    }));
    let response = if tree {
        fixture.delete()
    } else {
        let req = serde_json::from_value(serde_json::json!({
            "id": "single", "command": "delete_file", "file": leaf,
        }))
        .unwrap();
        handle_delete_file(&req, &fixture.ctx)
    };
    assert!(!response.success, "{response:?}");
    assert_eq!(response.data["code"], "path_changed");
    assert_eq!(fs::read_to_string(&leaf).unwrap(), "last save");
    if history {
        let mut reopened = aft_engine::test_bridge::search_misc::backup::new_for_test();
        reopened.set_storage_dir(fixture.storage.path().into());
        assert!(reopened
            .restore_last_operation(crate::protocol::DEFAULT_SESSION_ID)
            .is_err());
    }
}

#[cfg(any(unix, windows))]
#[test]
fn single_delete_preserves_editor_rename() {
    for history in [true, false] {
        delete_after_save(false, history);
    }
}

#[cfg(any(unix, windows))]
#[test]
fn tree_delete_preserves_in_place_save() {
    for history in [true, false] {
        delete_after_save(true, history);
    }
}

#[cfg(unix)]
#[test]
fn tree_delete_does_not_confuse_its_own_hard_link_removals_with_saves() {
    use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;
    let fixture = Fixture::new(1);
    fixture
        .ctx
        .backup()
        .lock()
        .permit_temp_path_snapshots_for_test();
    let first = fixture.tree.path().join("leaf-0");
    let second = fixture.tree.path().join("hard-link");
    std::fs::hard_link(&first, &second).unwrap();
    let result = fixture.delete();
    assert!(result.success, "{result:?}");
    let mut reopened = aft_engine::test_bridge::search_misc::backup::new_for_test();
    reopened.set_storage_dir(fixture.storage.path().into());
    reopened
        .restore_last_operation(crate::protocol::DEFAULT_SESSION_ID)
        .unwrap();
    std::fs::write(&first, "still linked").unwrap();
    assert_eq!(std::fs::read_to_string(&second).unwrap(), "still linked");
}

struct ResetClock;
impl Drop for ResetClock {
    fn drop(&mut self) {
        CAPTURE_CLOCK.with(|clock| *clock.borrow_mut() = None);
    }
}

#[test]
fn backed_delete_deadline_stops_before_the_next_snapshot_without_unlink() {
    assert_capture_expires(32);
}

#[test]
fn backed_delete_deadline_after_last_snapshot_still_never_commits_or_unlinks() {
    assert_capture_expires(4);
}

fn assert_capture_expires(files: usize) {
    let fixture = Fixture::new(files);
    let budget = crate::bounded_io::Budget::after(Duration::from_secs(3600));
    let deadline = budget.deadline;
    let _budget = crate::bounded_io::enter(Some(budget));
    let mut checks = 0;
    CAPTURE_CLOCK.with(|clock| {
        *clock.borrow_mut() = Some(Box::new(move || {
            checks += 1;
            if checks <= 5 {
                deadline - Duration::from_secs(1)
            } else {
                deadline
            }
        }));
    });
    let _clock = ResetClock;
    DELETE_OPERATIONS.with(|ops| *ops.borrow_mut() = DeleteOperations::default());
    clear_syncs();
    let response = fixture.delete();
    assert!(!response.success, "{:?}", response.data);
    assert_eq!(response.data["code"], "read_deadline_exceeded");
    drop(_budget);
    DELETE_OPERATIONS.with(|ops| {
        assert_eq!(ops.borrow().snapshots, 5);
        assert_eq!(ops.borrow().unlinks, 0);
    });
    assert_eq!(
        std::fs::read_dir(fixture.tree.path()).unwrap().count(),
        files
    );
    #[cfg(unix)]
    assert_eq!(
        take_full_syncs().len(),
        0,
        "abandoned captures and discard need no device flush"
    );
    assert!(fixture
        .ctx
        .backup()
        .lock()
        .try_history(
            crate::protocol::DEFAULT_SESSION_ID,
            &fixture.tree.path().join("leaf-0")
        )
        .unwrap()
        .is_empty());
    let mut reopened = aft_engine::test_bridge::search_misc::backup::new_for_test();
    reopened.set_storage_dir(fixture.storage.path().into());
    assert!(reopened
        .try_history(crate::protocol::DEFAULT_SESSION_ID, fixture.tree.path())
        .unwrap()
        .is_empty());
}

#[test]
fn backed_delete_expired_capture_starts_no_snapshots() {
    let fixture = Fixture::new(8);
    let budget = crate::bounded_io::Budget::after(Duration::from_secs(3600));
    let deadline = budget.deadline;
    let _budget = crate::bounded_io::enter(Some(budget));
    CAPTURE_CLOCK.with(|clock| *clock.borrow_mut() = Some(Box::new(move || deadline)));
    let _clock = ResetClock;
    DELETE_OPERATIONS.with(|ops| *ops.borrow_mut() = DeleteOperations::default());
    let response = fixture.delete();
    assert_eq!(response.data["code"], "read_deadline_exceeded");
    DELETE_OPERATIONS.with(|ops| assert_eq!(ops.borrow().snapshots, 0));
    assert_eq!(std::fs::read_dir(fixture.tree.path()).unwrap().count(), 8);
}

#[test]
fn backed_delete_discard_does_not_full_sync_each_removed_snapshot() {
    let fixture = Fixture::new(16);
    let paths = (0..16)
        .map(|i| fixture.tree.path().join(format!("leaf-{i}")))
        .collect::<Vec<_>>();
    for path in &paths {
        fixture
            .ctx
            .backup()
            .lock()
            .snapshot_with_op(
                crate::protocol::DEFAULT_SESSION_ID,
                path,
                "pre-delete",
                Some("discard"),
            )
            .unwrap();
    }
    clear_syncs();
    discard_delete_backups(
        &fixture.ctx,
        crate::protocol::DEFAULT_SESSION_ID,
        "discard",
        &paths,
    );
    assert_eq!(take_full_syncs().len(), 0);
    for path in paths {
        assert!(path.exists());
        assert!(fixture
            .ctx
            .backup()
            .lock()
            .try_history(crate::protocol::DEFAULT_SESSION_ID, &path)
            .unwrap()
            .is_empty());
    }
}

#[test]
#[cfg(unix)]
fn backed_delete_failed_group_commit_never_unlinks_and_restores_sync_policy() {
    let fixture = Fixture::new(8);
    DELETE_OPERATIONS.with(|ops| *ops.borrow_mut() = DeleteOperations::default());
    clear_syncs();
    crate::durability::FAIL_GROUP_SYNC.with(|fail| fail.set(true));
    let response = fixture.delete();
    assert!(!response.success, "{:?}", response.data);
    assert_eq!(response.data["code"], "io_error");
    DELETE_OPERATIONS.with(|ops| assert_eq!(ops.borrow().unlinks, 0));
    assert_eq!(std::fs::read_dir(fixture.tree.path()).unwrap().count(), 8);
    assert_eq!(take_full_syncs().len(), 0);
    fixture
        .ctx
        .backup()
        .lock()
        .snapshot(
            "after",
            &fixture.tree.path().join("leaf-0"),
            "unrelated backup",
        )
        .unwrap();
    assert!(
        !take_full_syncs().is_empty(),
        "ordinary snapshots retain full durability"
    );
}

#[test]
fn batch_reason_drops_the_command_name_and_the_repeated_path() {
    use super::batch_reason;
    assert_eq!(
        batch_reason("delete_file: file not found: /tmp/p/missing.txt"),
        "file not found"
    );
    assert_eq!(
        batch_reason("delete_file: '/tmp/p/dir' is a directory. Pass recursive: true to delete it with all contents."),
        "is a directory. Pass recursive: true to delete it with all contents."
    );
    assert_eq!(
        batch_reason("delete_file: failed to inspect '/tmp/p/x': Permission denied (os error 13)"),
        "failed to inspect: Permission denied (os error 13)"
    );
    assert_eq!(
        batch_reason("delete_file: request cancelled before deleting this target"),
        "request cancelled before deleting this target"
    );
    assert_eq!(batch_reason("delete failed"), "delete failed");
}

/// The daemon runs deletes through the deferred entry, not the dispatcher.
#[test]
fn deferred_backed_delete_records_its_result_before_returning() {
    use crate::response_finalize::DispatchOutcome;
    use aft_engine::test_bridge::search_misc::BackupStoreTestExt as _;

    let Fixture {
        _project,
        storage,
        tree,
        ctx,
    } = Fixture::new(1);
    ctx.backup().lock().permit_temp_path_snapshots_for_test();
    let file = tree.path().join("leaf-0");
    let req: RawRequest = serde_json::from_value(serde_json::json!({
        "id": "deferred-delete", "command": "delete_file", "file": file,
    }))
    .unwrap();
    let ctx = std::sync::Arc::new(ctx);
    let outcome = handle_delete_deferred_with_restriction(&req, ctx.clone(), false);
    let DispatchOutcome::Immediate(response) = outcome else {
        panic!("a backed-up delete keeps the writer admission");
    };
    assert!(response.success, "{response:?}");
    // A later request must not find the step unfinished: it would record a
    // file someone recreated by then as what this delete left.
    std::fs::write(&file, "recreated").unwrap();
    ctx.backup().lock().record_post_mutation_states();
    assert_eq!(
        ctx.backup()
            .lock()
            .try_history(req.session(), &file)
            .unwrap()[0]
            .post_state,
        Some(crate::backup::PathFingerprint::Absent)
    );
    drop(storage);
}
