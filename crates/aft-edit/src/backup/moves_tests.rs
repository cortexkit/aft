//! Undo of a move whose destination is the only place that still has the file.

use super::*;
use std::fs;

const SESSION: &str = "moves";
const MOVE: &str = "move";

struct Fixture {
    storage: tempfile::TempDir,
    _project: tempfile::TempDir,
    source: PathBuf,
    destination: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let project = tempfile::tempdir().unwrap();
        let source = project.path().join("source.txt");
        fs::write(&source, "moved").unwrap();
        Self {
            storage: tempfile::tempdir().unwrap(),
            source,
            destination: project.path().join("destination.txt"),
            _project: project,
        }
    }

    /// A store as a newly started AFT process sees it, with one step per file.
    fn start(&self) -> BackupStore {
        let mut store = BackupStore::new();
        store.set_storage_dir(self.storage.path().to_path_buf());
        store.set_policy(BackupPolicy {
            max_depth: 1,
            ..BackupPolicy::default()
        });
        store
    }

    fn back_up(&self, store: &mut BackupStore, path: &Path, op_id: &str) {
        store
            .snapshot_with_op(SESSION, path, op_id, Some(op_id))
            .unwrap()
            .unwrap();
    }

    /// Remove an older file from the destination and move the source there.
    fn replace_destination(&self) {
        let mut store = self.start();
        fs::write(&self.destination, "older").unwrap();
        self.back_up(&mut store, &self.destination, MOVE);
        fs::remove_file(&self.destination).unwrap();
        self.back_up(&mut store, &self.source, MOVE);
        store
            .mark_move_destination(SESSION, MOVE, &self.destination, &self.source)
            .unwrap();
        fs::rename(&self.source, &self.destination).unwrap();
        store.record_post_mutation_states();
    }

    /// Move the source to a free path, recorded as AFT 0.75.0 did.
    fn move_without_source(&self, description: &str) {
        let mut store = self.start();
        self.back_up(&mut store, &self.source, MOVE);
        store
            .snapshot_op_tombstone(SESSION, MOVE, &self.destination, description)
            .unwrap();
        fs::rename(&self.source, &self.destination).unwrap();
        store.record_post_mutation_states();
    }

    /// A new file at the source's path pushes the source's backup out.
    fn push_the_source_out(&self) {
        let mut store = self.start();
        fs::write(&self.source, "unrelated").unwrap();
        self.back_up(&mut store, &self.source, "later");
        store.record_post_mutation_states();
        // Undo of the newest operation is about the move again.
        store.restore_last_operation(SESSION).unwrap();
        fs::remove_file(&self.source).unwrap();
    }

    /// Undo the move after a restart, and return what was saved before.
    fn undo(&self, per_file: bool) -> Vec<String> {
        let mut saved = Vec::new();
        let mut save = |paths: &[PathBuf]| -> Result<String, AftError> {
            saved.extend(paths.iter().map(|path| fs::read_to_string(path).unwrap()));
            Ok("saved".to_string())
        };
        let mut store = self.start();
        if per_file {
            store
                .restore_latest_detailed(SESSION, &self.destination, &mut save)
                .unwrap();
        } else {
            store
                .restore_last_operation_preserving(SESSION, &mut save)
                .unwrap();
        }
        saved
    }
}

#[test]
fn undo_saves_a_moved_file_before_it_puts_the_older_one_back() {
    for per_file in [false, true] {
        let fixture = Fixture::new();
        fixture.replace_destination();
        fixture.push_the_source_out();
        assert_eq!(fixture.undo(per_file), ["moved"]);
        assert_eq!(fs::read_to_string(&fixture.destination).unwrap(), "older");
    }
}

#[test]
fn undo_saves_nothing_while_the_source_still_has_its_backup() {
    for per_file in [false, true] {
        let fixture = Fixture::new();
        fixture.replace_destination();
        assert!(fixture.undo(per_file).is_empty());
        assert_eq!(fs::read_to_string(&fixture.destination).unwrap(), "older");
    }
}

#[test]
fn undo_saves_a_moved_file_whose_source_was_never_recorded() {
    for description in [
        "move_file: destination created during move",
        "apply_patch: move destination backup",
        "hashline: MV created destination",
        "move_symbol: destination file created during move",
    ] {
        for per_file in [false, true] {
            let fixture = Fixture::new();
            fixture.move_without_source(description);
            fixture.push_the_source_out();
            assert_eq!(fixture.undo(per_file), ["moved"], "{description}");
            assert!(!fixture.destination.exists());
        }
    }
}

#[test]
fn undo_of_a_whole_move_without_a_recorded_source_saves_nothing() {
    let fixture = Fixture::new();
    fixture.move_without_source("move_file: destination created during move");
    assert!(fixture.undo(false).is_empty());
    assert_eq!(fs::read_to_string(&fixture.source).unwrap(), "moved");
    assert!(!fixture.destination.exists());
}

#[test]
fn undo_of_a_created_file_saves_nothing() {
    let fixture = Fixture::new();
    let mut store = fixture.start();
    store
        .snapshot_op_tombstone(SESSION, "create", &fixture.destination, "write: created")
        .unwrap();
    fs::write(&fixture.destination, "created").unwrap();
    store.record_post_mutation_states();
    assert!(fixture.undo(true).is_empty());
    assert!(!fixture.destination.exists());
}
