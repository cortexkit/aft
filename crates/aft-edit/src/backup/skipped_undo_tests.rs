//! Undo after a restart when the newest change had no backup.

use super::*;
use crate::backup::BackupPolicy;
use std::fs;

const SESSION: &str = "skipped";

struct Fixture {
    storage: tempfile::TempDir,
    project: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        Self {
            storage: tempfile::tempdir().unwrap(),
            project: tempfile::tempdir().unwrap(),
        }
    }

    /// A store as a newly started AFT process sees it. It backs up files of up
    /// to ten bytes.
    fn start(&self) -> BackupStore {
        let mut store = BackupStore::new();
        store.set_storage_dir(self.storage.path().to_path_buf());
        store.set_policy(BackupPolicy {
            max_file_size: Some(10),
            ..BackupPolicy::default()
        });
        store
    }

    fn file(&self, name: &str, content: &str) -> PathBuf {
        let path = self.project.path().join(name);
        fs::write(&path, content).unwrap();
        path
    }

    /// Change `path`, and return whether it was backed up before.
    fn change(&self, store: &mut BackupStore, path: &Path, op_id: &str) -> bool {
        let saved = store
            .snapshot_with_op(SESSION, path, op_id, Some(op_id))
            .unwrap();
        fs::write(path, op_id).unwrap();
        saved.is_some()
    }

    fn record(&self) -> PathBuf {
        self.start().session_dir(SESSION).unwrap().join(FILE_NAME)
    }
}

#[test]
fn undo_still_refuses_after_a_restart_when_the_last_change_had_no_backup() {
    let too_large = Some(BackupSkippedReason::TooLarge);
    for asked_by_path in [false, true] {
        let fixture = Fixture::new();
        let source = fixture.file("source.txt", "before");
        let large = fixture.file("large.txt", "more than ten bytes");
        let mut store = fixture.start();
        assert!(fixture.change(&mut store, &source, "edit"));
        store.record_post_mutation_states();
        assert!(!fixture.change(&mut store, &large, "large"));
        store.record_post_mutation_states();
        drop(store);

        let asked = asked_by_path.then_some(large.as_path());
        let mut store = fixture.start();
        assert_eq!(
            store.latest_skipped_reason_for_undo(SESSION, asked),
            too_large
        );
        // The preview leaves the answer in place, and undo gives it once.
        assert_eq!(
            store.take_latest_skipped_reason_for_undo(SESSION, asked),
            too_large
        );
        assert!(!fixture.record().exists());
        let mut store = fixture.start();
        assert_eq!(
            store.take_latest_skipped_reason_for_undo(SESSION, asked),
            None
        );
        assert_eq!(store.restore_last_operation(SESSION).unwrap().op_id, "edit");
        assert_eq!(fs::read_to_string(&source).unwrap(), "before");
    }
}

#[test]
fn a_later_backed_up_change_comes_first_after_a_restart() {
    let fixture = Fixture::new();
    let source = fixture.file("source.txt", "before");
    let large = fixture.file("large.txt", "more than ten bytes");
    let mut store = fixture.start();
    fixture.change(&mut store, &source, "first");
    store.record_post_mutation_states();
    fixture.change(&mut store, &large, "large");
    store.record_post_mutation_states();
    fixture.change(&mut store, &source, "second");
    store.record_post_mutation_states();
    drop(store);

    let mut store = fixture.start();
    assert_eq!(store.latest_skipped_reason_for_undo(SESSION, None), None);
    store.restore_last_operation(SESSION).unwrap();
    assert_eq!(
        fixture
            .start()
            .latest_skipped_reason_for_undo(SESSION, None),
        Some(BackupSkippedReason::TooLarge)
    );
}

#[test]
fn a_change_that_was_rolled_back_is_not_recorded() {
    let fixture = Fixture::new();
    let source = fixture.file("source.txt", "before");
    let large = fixture.file("large.txt", "more than ten bytes");
    let mut store = fixture.start();
    fixture.change(&mut store, &source, "edit");
    store.record_post_mutation_states();
    fixture.change(&mut store, &large, "refused");
    store.discard_operation_entries(SESSION, "refused");
    store.record_post_mutation_states();
    assert!(!fixture.record().exists());
}

/// An operation can change some files with a backup and others without one.
/// Undo of it says so after a restart too, and is then done with it.
#[test]
fn undo_of_a_partly_backed_up_operation_warns_after_a_restart() {
    let fixture = Fixture::new();
    let source = fixture.file("source.txt", "before");
    let large = fixture.file("large.txt", "more than ten bytes");
    let mut store = fixture.start();
    fixture.change(&mut store, &source, "both");
    fixture.change(&mut store, &large, "both");
    store.record_post_mutation_states();
    drop(store);

    let mut store = fixture.start();
    assert_eq!(store.latest_skipped_reason_for_undo(SESSION, None), None);
    let undone = store.restore_last_operation(SESSION).unwrap();
    assert_eq!(undone.warnings.len(), 1, "{:?}", undone.warnings);
    assert!(undone.warnings[0].contains("large.txt"));
    assert!(!fixture.record().exists());
}

#[test]
fn the_record_keeps_the_newest_changes() {
    let fixture = Fixture::new();
    let source = fixture.file("source.txt", "before");
    let mut store = fixture.start();
    fixture.change(&mut store, &source, "edit");
    store.record_post_mutation_states();
    for index in 0..SAVED_LIMIT + 5 {
        store.record_skipped_without_snapshot(
            SESSION,
            &source,
            &format!("skipped-{index}"),
            BackupSkippedReason::TempPath,
        );
        if index % 10 == 0 {
            store.record_post_mutation_states();
        }
    }
    store.record_post_mutation_states();
    let saved = fixture.start().saved_skips(SESSION);
    assert_eq!(saved.len(), SAVED_LIMIT);
    assert_eq!(saved[0].op_id.as_deref(), Some("skipped-5"));
    assert_eq!(
        saved.last().unwrap().op_id.as_deref(),
        Some(format!("skipped-{}", SAVED_LIMIT + 4).as_str())
    );
}
