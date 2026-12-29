use super::*;
use crate::backup::{canonicalize_key, BackupPolicy, BackupStore};
use crate::checkpoint::CheckpointStore;
use std::path::PathBuf;
use std::sync::Arc;

const SESSION: &str = "boundary-fixture";

struct Fixture {
    root: tempfile::TempDir,
    storage: PathBuf,
    boundary: Arc<HistoryBoundary>,
    backup: BackupStore,
    checkpoints: CheckpointStore,
}

impl Fixture {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let storage = root.path().join("storage");
        let boundary = Arc::new(HistoryBoundary::default());
        let (backup, checkpoints) = Self::stores(&storage, &boundary);
        Self {
            root,
            storage,
            boundary,
            backup,
            checkpoints,
        }
    }

    fn stores(storage: &Path, boundary: &Arc<HistoryBoundary>) -> (BackupStore, CheckpointStore) {
        let mut backup = BackupStore::new();
        backup.set_storage_dir_for_harness(storage.into(), crate::harness::Harness::Pi);
        backup.use_history_boundary(boundary.clone());
        let mut checkpoints = CheckpointStore::for_storage(storage.into());
        checkpoints.set_storage_dir_for_harness(storage.into(), crate::harness::Harness::Pi);
        checkpoints.use_history_boundary(boundary.clone());
        (backup, checkpoints)
    }

    fn commit(&self, setting: BoundarySetting) {
        self.boundary
            .commit(&self.storage, || Some(setting))
            .unwrap();
    }

    fn reboot(&mut self, setting: BoundarySetting) {
        self.boundary = Arc::new(HistoryBoundary::default());
        self.commit(setting);
        (self.backup, self.checkpoints) = Self::stores(&self.storage, &self.boundary);
    }

    fn file(&self, name: &str) -> PathBuf {
        let path = self.root.path().join(name);
        fs::write(&path, "original").unwrap();
        path
    }

    fn edit(&mut self, path: &Path, after: &str) -> Option<String> {
        let id = self
            .backup
            .snapshot_with_op(SESSION, path, after, Some(after))
            .unwrap();
        fs::write(path, after).unwrap();
        self.backup.record_post_mutation_states();
        id
    }

    fn stack(&self, path: &Path) -> PathBuf {
        self.backup
            .session_dir(SESSION)
            .unwrap()
            .join(BackupStore::path_hash(&canonicalize_key(path)))
    }
}

#[test]
fn never_toggled_does_not_create_record_lock_or_tag_and_reopens_untagged_history() {
    let mut f = Fixture::new();
    f.commit(BoundarySetting::On);
    let file = f.file("a");
    assert!(f.edit(&file, "edited").is_some());
    assert!(!f.storage.join(RECORD).exists());
    assert!(!f.storage.join(LOCK).exists());
    let meta = fs::read_to_string(f.stack(&file).join("meta.json")).unwrap();
    assert!(!meta.contains("history_generation"));
    f.reboot(BoundarySetting::Keep);
    f.backup.restore_last_operation(SESSION).unwrap();
    assert_eq!(fs::read_to_string(file).unwrap(), "original");
}

#[test]
fn reboot_while_off_keeps_checkpoint_and_fences_old_steps_after_reenable() {
    let mut f = Fixture::new();
    let a = f.file("a");
    let b = f.file("b");
    let c = f.file("c");
    f.commit(BoundarySetting::On);
    let old_id = f.edit(&a, "before off").unwrap();
    f.checkpoints
        .create_for_files(SESSION, "named", vec![a.clone()])
        .unwrap();
    let old_stack = fs::read(f.stack(&a).join("meta.json")).unwrap();
    f.commit(BoundarySetting::Off);
    let off_token = f.boundary.admit(true).generation();
    f.reboot(BoundarySetting::Keep);
    assert_eq!(f.boundary.admit(true).generation(), off_token);
    assert_eq!(f.edit(&a, "while off"), None);
    assert_eq!(f.edit(&b, "only off"), None);
    assert!(!f.stack(&b).exists());
    assert_eq!(fs::read(f.stack(&a).join("meta.json")).unwrap(), old_stack);
    assert!(matches!(
        f.backup.try_history(SESSION, &a),
        Err(AftError::BackupsDisabled)
    ));
    assert!(matches!(
        f.checkpoints.list(SESSION),
        Err(AftError::BackupsDisabled)
    ));

    f.reboot(BoundarySetting::On);
    assert_ne!(f.boundary.admit(true).generation(), off_token);
    assert!(f.backup.try_history(SESSION, &a).unwrap().is_empty());
    assert!(f.backup.preview_latest_path(SESSION, &a).is_err());
    assert!(f.edit(&c, "after on").is_some());
    let implicit = f
        .checkpoints
        .create(SESSION, "implicit", vec![], &f.backup)
        .unwrap();
    assert_eq!(implicit.file_count, 1);
    let saved = f.checkpoints.file_paths(SESSION, "implicit").unwrap();
    assert_eq!(saved.len(), 1);
    // Windows can spell the temporary folder in several ways.
    assert_eq!(
        fs::canonicalize(&saved[0]).unwrap(),
        fs::canonicalize(&c).unwrap()
    );

    let id = f.edit(&a, "new sequence").unwrap();
    assert_ne!(id, old_id);
    let history = f.backup.try_history(SESSION, &a).unwrap();
    assert_eq!(history.len(), 1);
    assert!(!history[0].external_change_before);
    f.backup.restore_latest(SESSION, &a).unwrap();
    assert_eq!(fs::read_to_string(&a).unwrap(), "while off");
    assert!(matches!(
        f.backup.restore_latest(SESSION, &a),
        Err(AftError::NoUndoHistory { .. })
    ));
    f.checkpoints.restore(SESSION, "named").unwrap();
    assert_eq!(fs::read_to_string(&a).unwrap(), "before off");
}

#[test]
fn stale_append_at_depth_one_does_not_capture_or_evict() {
    let mut f = Fixture::new();
    f.commit(BoundarySetting::On);
    f.backup.set_policy(BackupPolicy {
        max_depth: 1,
        ..BackupPolicy::default()
    });
    let file = f.file("a");
    f.edit(&file, "previous").unwrap();
    let admitted = f.boundary.admit(true);
    f.commit(BoundarySetting::Off);
    f.commit(BoundarySetting::On);
    with_history_admission(admitted, || {
        assert_eq!(f.backup.snapshot(SESSION, &file, "stale").unwrap(), None);
        assert!(history_append_refused());
    });
    assert_eq!(f.backup.disk_history_count(SESSION, &file), 1);
    assert!(f.backup.try_history(SESSION, &file).unwrap().is_empty());
    assert!(!history_append_refused());
}

#[test]
fn pinned_host_policy_wins_over_the_last_store_bind() {
    let mut f = Fixture::new();
    f.commit(BoundarySetting::On);
    let enabled = f.boundary.admit(true);
    let disabled = f.boundary.admit(false);
    f.backup.set_policy(BackupPolicy {
        enabled: false,
        ..BackupPolicy::default()
    });
    let file = f.file("a");
    let before = unscoped_history_accesses_for_test();
    with_history_admission(enabled, || assert!(f.edit(&file, "on host").is_some()));
    assert_eq!(unscoped_history_accesses_for_test(), before);
    assert!(matches!(
        f.backup.try_history(SESSION, &file),
        Err(AftError::BackupsDisabled)
    ));
    f.backup.set_policy(BackupPolicy::default());
    with_history_admission(disabled, || {
        assert_eq!(f.edit(&file, "off host"), None);
        assert!(matches!(
            f.backup.preview_last_operation_paths(SESSION),
            Err(AftError::BackupsDisabled)
        ));
    });
    assert_eq!(f.backup.try_history(SESSION, &file).unwrap().len(), 1);
}

#[test]
fn off_still_refuses_live_sqlite_files_without_opening_history() {
    let mut f = Fixture::new();
    f.commit(BoundarySetting::Off);
    let file = f.root.path().join("live.db");
    let _open = crate::db::open(&file).unwrap();
    assert!(matches!(
        f.backup.snapshot(SESSION, &file, "sqlite"),
        Err(AftError::DeniedFloor { .. })
    ));
    assert!(!f.backup.session_dir(SESSION).unwrap().exists());
}

#[test]
fn zero_size_limit_keeps_the_skip_without_toggling_or_disabling_named_checkpoints() {
    let mut f = Fixture::new();
    f.commit(BoundarySetting::On);
    let file = f.file("a");
    f.edit(&file, "previous").unwrap();
    f.backup.set_policy(BackupPolicy {
        max_file_size: Some(0),
        ..BackupPolicy::default()
    });
    assert_eq!(f.edit(&file, "without a snapshot"), None);
    assert_eq!(
        f.backup
            .latest_skipped_reason_for_undo(SESSION, Some(&file)),
        Some(crate::backup::BackupSkippedReason::Disabled)
    );
    f.checkpoints
        .create_for_files(SESSION, "named", vec![file])
        .unwrap();
    assert!(!f.storage.join(RECORD).exists());
}

fn io_failure() -> io::Error {
    io::Error::other("injected boundary IO failure")
}

#[test]
fn read_failure_changes_no_token_and_leaves_known_named_checkpoints_available() {
    let mut f = Fixture::new();
    f.commit(BoundarySetting::Off);
    f.commit(BoundarySetting::On);
    let file = f.file("a");
    f.edit(&file, "edited").unwrap();
    f.checkpoints
        .create_for_files(SESSION, "named", vec![file.clone()])
        .unwrap();
    let path = f.storage.join(RECORD);
    let record = fs::read(&path).unwrap();
    let fail = |boundary: &HistoryBoundary| {
        assert!(boundary
            .commit_using(
                &f.storage,
                &mut || Some(BoundarySetting::On),
                |_| Err(io_failure()),
                |_, _| panic!("a read failure must not write")
            )
            .is_err());
        assert!(boundary.needs_read_retry());
        assert_eq!(fs::read(&path).unwrap(), record);
    };
    let first = Arc::new(HistoryBoundary::default());
    fail(&first);
    let (_, mut unopened) = Fixture::stores(&f.storage, &first);
    assert!(matches!(
        unopened.list(SESSION),
        Err(AftError::UndoHistoryUnavailable)
    ));

    fail(&f.boundary);
    assert_eq!(f.checkpoints.list(SESSION).unwrap().len(), 1);
    assert!(matches!(
        f.checkpoints.create(SESSION, "named", vec![], &f.backup),
        Err(AftError::UndoHistoryUnavailable)
    ));
    assert!(matches!(
        f.backup.snapshot(SESSION, &file, "can't save"),
        Err(AftError::UndoHistoryUnavailable)
    ));
    assert!(matches!(
        f.backup.preview_latest_path(SESSION, &file),
        Err(AftError::UndoHistoryUnavailable)
    ));
    assert!(matches!(
        f.backup.restore_last_operation(SESSION),
        Err(AftError::UndoHistoryUnavailable)
    ));
    f.commit(BoundarySetting::On);
    assert!(!f.boundary.needs_read_retry());
    assert_eq!(fs::read(path).unwrap(), record);
    f.backup.restore_latest(SESSION, &file).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "original");
}

#[test]
fn named_checkpoints_are_unavailable_while_enable_is_waiting_on_a_record_read() {
    let f = Fixture::new();
    f.commit(BoundarySetting::Off);
    assert!(matches!(
        f.boundary.admit(true).require_named(),
        Err(AftError::BackupsDisabled)
    ));
    assert!(f
        .boundary
        .commit_using(
            &f.storage,
            &mut || Some(BoundarySetting::On),
            |_| Err(io_failure()),
            |_, _| panic!("a read failure must not write"),
        )
        .is_err());
    assert!(matches!(
        f.boundary.admit(true).require_named(),
        Err(AftError::UndoHistoryUnavailable)
    ));
    assert!(matches!(
        f.boundary.admit(false).require_named(),
        Err(AftError::BackupsDisabled)
    ));
}

#[test]
fn malformed_record_is_replaced_without_consulting_history_order() {
    let mut f = Fixture::new();
    f.commit(BoundarySetting::On);
    let file = f.file("a");
    f.edit(&file, "old").unwrap();
    fs::write(f.storage.join(RECORD), b"not a record").unwrap();
    f.commit(BoundarySetting::On);
    assert!(!f.boundary.admit(true).generation().is_initial());
    assert!(f.backup.try_history(SESSION, &file).unwrap().is_empty());
}

#[test]
fn failed_writes_stop_history_and_next_commit_uses_a_fresh_token() {
    let mut f = Fixture::new();
    f.commit(BoundarySetting::On);
    let file = f.file("a");
    f.edit(&file, "old").unwrap();
    for setting in [BoundarySetting::Off, BoundarySetting::On] {
        assert!(f
            .boundary
            .commit_using(&f.storage, &mut || Some(setting), read_record, |_, _| {
                assert!(matches!(
                    f.boundary.admit(true).require_named(),
                    Err(AftError::BackupsDisabled)
                ));
                Err(io_failure())
            })
            .is_err());
        assert!(matches!(
            f.backup.try_history(SESSION, &file),
            Err(AftError::BackupsDisabled)
        ));
    }
    assert_eq!(f.edit(&file, "unsaved"), None);
    assert!(!f.storage.join(RECORD).exists());
    f.commit(BoundarySetting::On);
    assert!(!f.boundary.admit(true).generation().is_initial());
    assert!(f.backup.try_history(SESSION, &file).unwrap().is_empty());
}

#[test]
fn restart_after_failed_off_write_preserves_the_unrecorded_content_on_undo() {
    let mut f = Fixture::new();
    f.commit(BoundarySetting::On);
    let file = f.file("a");
    f.edit(&file, "while on").unwrap();
    assert!(f
        .boundary
        .commit_using(
            &f.storage,
            &mut || Some(BoundarySetting::Off),
            read_record,
            |_, _| Err(io_failure())
        )
        .is_err());
    assert_eq!(f.edit(&file, "while off"), None);
    f.reboot(BoundarySetting::On);
    let restored = f
        .backup
        .restore_latest_detailed(SESSION, &file, &mut |paths| {
            f.checkpoints
                .create_before_undo(SESSION, "outside", paths.to_vec())?;
            Ok("outside".to_owned())
        })
        .unwrap();
    assert_eq!(
        restored.external_change_checkpoint.as_deref(),
        Some("outside")
    );
    assert_eq!(fs::read_to_string(&file).unwrap(), "original");
    f.checkpoints.restore(SESSION, "outside").unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "while off");
}

#[test]
fn restart_between_durable_write_and_publication_uses_written_boundary() {
    let f = Fixture::new();
    f.commit(BoundarySetting::Off);
    let off = f.boundary.admit(true).generation();
    let crash = std::panic::catch_unwind(|| {
        f.boundary
            .commit_using(
                &f.storage,
                &mut || Some(BoundarySetting::On),
                read_record,
                |path, record| {
                    write_record(path, record).unwrap();
                    panic!("interrupted before publication");
                },
            )
            .unwrap();
    });
    assert!(crash.is_err());
    assert!(f.boundary.admit(true).require_named().is_err());
    let next = HistoryBoundary::default();
    next.commit(&f.storage, || Some(BoundarySetting::On))
        .unwrap();
    let written =
        serde_json::from_slice::<Record>(&fs::read(f.storage.join(RECORD)).unwrap()).unwrap();
    assert_ne!(written.generation, off);
    assert_eq!(
        next.admit(true).require_generation().unwrap(),
        written.generation
    );
}

#[test]
fn losing_candidate_and_unwinding_scope_leave_publication_and_request_state_alone() {
    let f = Fixture::new();
    f.commit(BoundarySetting::Off);
    let off = f.boundary.admit(true);
    let original = fs::read(f.storage.join(RECORD)).unwrap();
    let mut candidates = [Some(BoundarySetting::On), None].into_iter();
    f.boundary
        .commit(&f.storage, || candidates.next().unwrap())
        .unwrap();
    assert_eq!(fs::read(f.storage.join(RECORD)).unwrap(), original);
    assert!(matches!(
        f.boundary.admit(true).require_named(),
        Err(AftError::BackupsDisabled)
    ));

    let panic = std::panic::catch_unwind(|| {
        with_history_admission(off, || {
            assert!(current_history_admission().is_some());
            mark_append_refused();
            panic!("test nested scope");
        })
    });
    assert!(panic.is_err());
    assert!(current_history_admission().is_none());
    assert!(!history_append_refused());
}

#[test]
fn sqlite_fallback_filters_generations_before_preview_and_undo() {
    let mut f = Fixture::new();
    f.commit(BoundarySetting::On);
    let file = f.file("a");
    let conn = Arc::new(crate::db::DbMutex::new(
        crate::db::open(&f.storage.join("aft.db")).unwrap(),
    ));
    let wire_db = |backup: &mut BackupStore| {
        backup.set_db_pool(conn.clone());
        backup.set_db_harness(crate::harness::Harness::Pi);
        backup.set_db_project_key("boundary-project".into());
    };
    wire_db(&mut f.backup);
    let old = f.edit(&file, "old").unwrap();
    f.commit(BoundarySetting::Off);
    f.edit(&file, "while off");
    f.commit(BoundarySetting::On);
    let eligible = f.edit(&file, "new").unwrap();
    fs::remove_file(f.stack(&file).join("meta.json")).unwrap();
    f.reboot(BoundarySetting::On);
    wire_db(&mut f.backup);
    let entries = f.backup.try_history(SESSION, &file).unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].backup_id, eligible);
    assert_ne!(entries[0].backup_id, old);
    assert_eq!(
        f.backup.preview_last_operation_paths(SESSION).unwrap(),
        vec![canonicalize_key(&file)]
    );
    f.backup.restore_last_operation(SESSION).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "while off");
    assert!(matches!(
        f.backup.restore_latest(SESSION, &file),
        Err(AftError::NoUndoHistory { .. })
    ));
}

#[test]
fn backward_clock_does_not_change_the_boundary_or_reuse_a_fenced_steps_order() {
    use crate::backup::session_order::with_clock_for_test;

    let mut f = Fixture::new();
    f.commit(BoundarySetting::On);
    let file = f.file("a");
    with_clock_for_test(900, || f.edit(&file, "old")).unwrap();
    let old = f.backup.try_history(SESSION, &file).unwrap().pop().unwrap();
    with_clock_for_test(100, || {
        f.commit(BoundarySetting::Off);
        f.reboot(BoundarySetting::On);
        f.edit(&file, "new").unwrap();
    });
    let new = f.backup.try_history(SESSION, &file).unwrap().pop().unwrap();
    assert!(new.order > old.order);
    assert_ne!(new.backup_id, old.backup_id);
    assert_ne!(new.history_generation, old.history_generation);
}

#[test]
fn unreadable_database_rows_do_not_refuse_an_edit_after_a_toggle() {
    let mut f = Fixture::new();
    f.commit(BoundarySetting::Off);
    f.commit(BoundarySetting::On);
    let file = f.file("a");
    let conn = Arc::new(crate::db::DbMutex::new(
        crate::db::open(&f.storage.join("aft.db")).unwrap(),
    ));
    f.backup.set_db_pool(conn.clone());
    f.backup.set_db_harness(crate::harness::Harness::Pi);
    f.backup.set_db_project_key("boundary-project".into());
    conn.lock()
        .unwrap()
        .execute_batch("ALTER TABLE backups RENAME TO unreadable_backups")
        .unwrap();
    assert!(f.edit(&file, "edited").is_some());
    f.backup.restore_latest(SESSION, &file).unwrap();
    assert_eq!(fs::read_to_string(&file).unwrap(), "original");
}
