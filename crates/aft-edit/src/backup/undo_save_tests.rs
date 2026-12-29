use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use super::BackupStore;
use crate::edit::mutation::set_before_last_look;
use crate::protocol::DEFAULT_SESSION_ID;

const OP: &str = "undo-save-test";

struct SaveAtLook(PathBuf);

impl SaveAtLook {
    fn new(path: &Path, skip: usize, save: &'static str) -> Self {
        let saved = path.to_path_buf();
        let count = AtomicUsize::new(0);
        set_before_last_look(
            path,
            Some(Arc::new(move || {
                if count.fetch_add(1, Ordering::SeqCst) == skip {
                    fs::write(&saved, save).unwrap();
                }
            })),
        );
        Self(path.to_path_buf())
    }
}

impl Drop for SaveAtLook {
    fn drop(&mut self) {
        set_before_last_look(&self.0, None);
    }
}

fn fixture() -> (tempfile::TempDir, PathBuf, BackupStore) {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    (dir, root, BackupStore::new())
}

fn snapshot(store: &mut BackupStore, path: &Path) -> String {
    store
        .snapshot_with_op(DEFAULT_SESSION_ID, path, "edit", Some(OP))
        .unwrap()
        .unwrap()
}

fn edited(store: &mut BackupStore, path: &Path) -> String {
    fs::write(path, "before edit").unwrap();
    let id = snapshot(store, path);
    fs::write(path, "after edit").unwrap();
    id
}

fn check_history(store: &BackupStore, path: &Path, id: &str) {
    let history = store.try_history(DEFAULT_SESSION_ID, path).unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].backup_id, id);
    assert!(history[0].external_change_checkpoint.is_none());
}

#[test]
fn undo_rolls_back_only_its_writes_and_keeps_a_second_save() {
    let (_dir, root, mut store) = fixture();
    let [a, b, last] = ["a.txt", "b.txt", "z.txt"].map(|name| root.join(name));
    let a_id = edited(&mut store, &a);
    let b_id = edited(&mut store, &b);
    fs::write(&last, "before edit").unwrap();
    let last_id = snapshot(&mut store, &last);
    fs::write(&last, "after edit").unwrap();
    store.record_post_mutation_states();

    // The conflict at z starts rollback. Let b's forward write pass its check,
    // then save a new version just before rollback would replace b again.
    let _last = SaveAtLook::new(&last, 0, "saved before undo could write");
    let _b = SaveAtLook::new(&b, 1, "saved before rollback could write");
    let error = store
        .restore_last_operation(DEFAULT_SESSION_ID)
        .unwrap_err();
    assert_eq!(error.code(), "file_changed_since_read");
    assert!(error.to_string().contains(&last.display().to_string()));
    assert!(error.to_string().contains("rollback_succeeded: false"));
    assert!(!error.to_string().contains("nothing was written"));
    assert_eq!(fs::read_to_string(&a).unwrap(), "after edit");
    assert_eq!(
        fs::read_to_string(&b).unwrap(),
        "saved before rollback could write"
    );
    assert_eq!(
        fs::read_to_string(&last).unwrap(),
        "saved before undo could write"
    );
    for (path, id) in [(&a, a_id), (&b, b_id), (&last, last_id)] {
        check_history(&store, path, &id);
    }
}

#[test]
fn undo_does_not_remove_a_new_save_at_a_tombstone() {
    let (_dir, root, mut store) = fixture();
    let original = root.join("a.txt");
    let created = root.join("b.txt");
    let original_id = edited(&mut store, &original);
    let created_id = store
        .snapshot_op_tombstone(DEFAULT_SESSION_ID, OP, &created, "create")
        .unwrap()
        .unwrap();
    fs::write(&created, "created by AFT").unwrap();
    store.record_post_mutation_states();

    let _save = SaveAtLook::new(&created, 0, "saved before removal");
    assert_eq!(
        store
            .restore_last_operation(DEFAULT_SESSION_ID)
            .unwrap_err()
            .code(),
        "file_changed_since_read"
    );
    assert_eq!(fs::read_to_string(&original).unwrap(), "after edit");
    assert_eq!(
        fs::read_to_string(&created).unwrap(),
        "saved before removal"
    );
    check_history(&store, &original, &original_id);
    check_history(&store, &created, &created_id);
}

#[test]
fn undo_does_not_replace_a_competing_create() {
    for by_path in [false, true] {
        let (_dir, root, mut store) = fixture();
        let path = root.join("deleted.txt");
        fs::write(&path, "old file").unwrap();
        let id = snapshot(&mut store, &path);
        fs::remove_file(&path).unwrap();
        store.record_post_mutation_states();

        let _save = SaveAtLook::new(&path, 0, "new file");
        let error = if by_path {
            store.restore_latest(DEFAULT_SESSION_ID, &path).unwrap_err()
        } else {
            store
                .restore_last_operation(DEFAULT_SESSION_ID)
                .unwrap_err()
        };
        assert_eq!(error.code(), "file_changed_since_read");
        assert_eq!(fs::read_to_string(&path).unwrap(), "new file");
        check_history(&store, &path, &id);
    }
}

#[cfg(unix)]
#[test]
fn undo_leaves_a_file_created_after_removing_the_link_it_was_replacing() {
    let (_dir, root, mut store) = fixture();
    let path = root.join("file.txt");
    let other = root.join("other.txt");
    fs::write(&path, "original file").unwrap();
    let id = snapshot(&mut store, &path);
    fs::remove_file(&path).unwrap();
    // Register the hook under the vacant name. While a symlink is in place,
    // the hook lookup resolves to its target instead.
    let _save = SaveAtLook::new(&path, 0, "new file");
    fs::write(&other, "link target").unwrap();
    std::os::unix::fs::symlink(&other, &path).unwrap();
    store.record_post_mutation_states();

    let error = store.restore_latest(DEFAULT_SESSION_ID, &path).unwrap_err();
    assert_eq!(error.code(), "file_changed_since_read");
    assert!(error.to_string().contains("partial_rollback: true"));
    assert_eq!(fs::read_to_string(&path).unwrap(), "new file");
    assert_eq!(fs::read_to_string(&other).unwrap(), "link target");
    check_history(&store, &path, &id);
}

#[test]
fn undo_restores_compatible_hard_link_names_and_refuses_incompatible_names() {
    for compatible in [true, false] {
        let (_dir, root, mut store) = fixture();
        let [a, b] = ["a.txt", "b.txt"].map(|name| root.join(name));
        fs::write(&a, "first snapshot").unwrap();
        fs::hard_link(&a, &b).unwrap();
        let a_id = snapshot(&mut store, &a);
        if !compatible {
            fs::write(&b, "different snapshot").unwrap();
        }
        let b_id = snapshot(&mut store, &b);
        fs::write(&b, "after edit").unwrap();
        store.record_post_mutation_states();

        let result = store.restore_last_operation(DEFAULT_SESSION_ID);
        if compatible {
            assert_eq!(result.unwrap().restored.len(), 2);
            for path in [&a, &b] {
                assert_eq!(fs::read_to_string(path).unwrap(), "first snapshot");
                assert!(store
                    .try_history(DEFAULT_SESSION_ID, path)
                    .unwrap()
                    .is_empty());
            }
            fs::write(&a, "still linked").unwrap();
            assert_eq!(fs::read_to_string(&b).unwrap(), "still linked");
        } else {
            let error = result.unwrap_err();
            assert_eq!(error.code(), "file_changed_since_read");
            for (path, id) in [(&a, a_id), (&b, b_id)] {
                assert!(error.to_string().contains(&path.display().to_string()));
                assert_eq!(fs::read_to_string(path).unwrap(), "after edit");
                check_history(&store, path, &id);
            }
        }
    }
}
