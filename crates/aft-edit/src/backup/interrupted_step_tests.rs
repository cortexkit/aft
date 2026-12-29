//! Undo of a step whose mutation never finished: the step was saved, then AFT
//! stopped before recording what the mutation left at the path.

use super::*;
use std::fs;

const SESSION: &str = "interrupted";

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

    /// A store as a newly started AFT process sees it.
    fn start(&self) -> BackupStore {
        let mut store = BackupStore::new();
        store.set_storage_dir(self.storage.path().to_path_buf());
        store
    }

    fn path(&self, name: &str) -> PathBuf {
        self.project.path().join(name)
    }

    fn file(&self, name: &str, content: &str) -> PathBuf {
        let path = self.path(name);
        fs::write(&path, content).unwrap();
        path
    }
}

fn read(path: &Path) -> String {
    fs::read_to_string(path).unwrap()
}

/// Records what undo asks to have saved, as (file name, content) per path.
type Saved = Vec<Vec<(String, String)>>;

fn saver(saved: &mut Saved) -> impl FnMut(&[PathBuf]) -> Result<String, AftError> + '_ {
    move |paths| {
        saved.push(
            paths
                .iter()
                .map(|path| {
                    let name = path.file_name().unwrap().to_string_lossy().into_owned();
                    (name, read(path))
                })
                .collect(),
        );
        Ok("saved".to_string())
    }
}

fn one(name: &str, content: &str) -> Saved {
    vec![vec![(name.to_string(), content.to_string())]]
}

#[test]
fn undo_of_an_interrupted_create_saves_newer_content_before_deleting_it() {
    for per_file in [false, true] {
        let fixture = Fixture::new();
        let path = fixture.path("created.txt");
        let mut store = fixture.start();
        store
            .snapshot_op_tombstone(SESSION, "create", &path, "create")
            .unwrap();
        fs::write(&path, "created by AFT").unwrap();
        // AFT stops here, before the step records what it left.
        drop(store);
        fs::write(&path, "written later by the user").unwrap();

        let mut restarted = fixture.start();
        let mut saved = Saved::new();
        let checkpoint = if per_file {
            restarted
                .restore_latest_detailed(SESSION, &path, &mut saver(&mut saved))
                .unwrap()
                .external_change_checkpoint
        } else {
            restarted
                .restore_last_operation_preserving(SESSION, &mut saver(&mut saved))
                .unwrap()
                .external_change_checkpoint
        };
        assert_eq!(saved, one("created.txt", "written later by the user"));
        assert_eq!(checkpoint.as_deref(), Some("saved"));
        assert!(!path.exists());
    }
}

#[test]
fn undo_of_an_interrupted_edit_saves_newer_content_before_overwriting_it() {
    let fixture = Fixture::new();
    let path = fixture.file("edited.txt", "original");
    let mut store = fixture.start();
    store
        .snapshot_with_op(SESSION, &path, "edit", Some("edit"))
        .unwrap();
    fs::write(&path, "edited by AFT").unwrap();
    drop(store);
    fs::write(&path, "written later by the user").unwrap();

    let mut saved = Saved::new();
    let restored = fixture
        .start()
        .restore_latest_detailed(SESSION, &path, &mut saver(&mut saved))
        .unwrap();
    assert_eq!(saved, one("edited.txt", "written later by the user"));
    assert_eq!(
        restored.warning,
        Some(external_change_warning("saved")),
        "the reply names the checkpoint exactly as for any other outside change"
    );
    assert_eq!(read(&path), "original");
}

#[test]
fn undo_of_an_interrupted_operation_saves_only_files_with_unknown_content() {
    let fixture = Fixture::new();
    let edited = fixture.file("a-edited.txt", "a original");
    let unwritten = fixture.file("b-unwritten.txt", "b original");
    let created = fixture.path("c-created.txt");
    let missing = fixture.path("d-missing.txt");
    let mut store = fixture.start();
    for path in [&edited, &unwritten] {
        store
            .snapshot_with_op(SESSION, path, "patch", Some("patch"))
            .unwrap();
    }
    for path in [&created, &missing] {
        store
            .snapshot_op_tombstone(SESSION, "patch", path, "patch")
            .unwrap();
    }
    // AFT stops partway: two files were written, two never were.
    fs::write(&edited, "a edited").unwrap();
    fs::write(&created, "c created").unwrap();
    drop(store);
    fs::write(&edited, "a written later").unwrap();
    fs::write(&created, "c written later").unwrap();

    let mut saved = Saved::new();
    let restored = fixture
        .start()
        .restore_last_operation_preserving(SESSION, &mut saver(&mut saved))
        .unwrap();
    assert_eq!(restored.restored.len(), 4);
    assert_eq!(
        saved,
        vec![vec![
            ("a-edited.txt".to_string(), "a written later".to_string()),
            ("c-created.txt".to_string(), "c written later".to_string()),
        ]],
        "one checkpoint, without the file that already holds its restored state"
    );
    assert_eq!(read(&edited), "a original");
    assert_eq!(read(&unwritten), "b original");
    assert!(!created.exists());
}

#[test]
fn undo_of_an_interrupted_step_is_refused_when_newer_content_cannot_be_saved() {
    let fixture = Fixture::new();
    let edited = fixture.file("edited.txt", "original");
    let created = fixture.path("created.txt");
    let mut store = fixture.start();
    store
        .snapshot_with_op(SESSION, &edited, "patch", Some("patch"))
        .unwrap();
    store
        .snapshot_op_tombstone(SESSION, "patch", &created, "patch")
        .unwrap();
    drop(store);
    fs::write(&edited, "newer edit").unwrap();
    fs::write(&created, "newer file").unwrap();

    let mut restarted = fixture.start();
    let mut fail = |_: &[PathBuf]| -> Result<String, AftError> {
        Err(AftError::IoError {
            path: "checkpoint".into(),
            message: "disk full".into(),
        })
    };
    assert!(restarted
        .restore_last_operation_preserving(SESSION, &mut fail)
        .is_err());
    assert!(restarted
        .restore_latest_detailed(SESSION, &created, &mut fail)
        .is_err());
    assert_eq!(read(&edited), "newer edit");
    assert_eq!(read(&created), "newer file");
    for path in [&edited, &created] {
        assert_eq!(restarted.try_history(SESSION, path).unwrap().len(), 1);
    }
}

#[test]
fn undo_of_a_partly_deleted_tree_does_not_save_files_that_were_never_deleted() {
    let fixture = Fixture::new();
    let first = fixture.file("a.txt", "shared");
    let link = fixture.path("b.txt");
    fs::hard_link(&first, &link).unwrap();
    let mut store = fixture.start();
    store
        .snapshot_with_op(SESSION, &first, "delete", Some("delete"))
        .unwrap();
    store
        .snapshot_hard_link_with_op(SESSION, &link, &first, "delete", "delete")
        .unwrap();
    drop(store);

    // Neither file was unlinked, so the refusing saver is never reached.
    fixture.start().restore_last_operation(SESSION).unwrap();
    assert_eq!(
        (read(&first), read(&link)),
        ("shared".into(), "shared".into())
    );
}

/// A directory or an unreadable file has no fingerprint. Finding one both when
/// the step finished and at undo does not prove that it is the same thing.
#[test]
fn undo_does_not_overwrite_a_path_it_cannot_identify() {
    for unreadable in [false, true] {
        let fixture = Fixture::new();
        let path = fixture.file("target.txt", "original");
        let mut store = fixture.start();
        store
            .snapshot_with_op(SESSION, &path, "edit", Some("edit"))
            .unwrap();
        if unreadable {
            fs::write(&path, "not from AFT").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
            }
            if PathFingerprint::of_path(&path) != PathFingerprint::Other {
                // Windows has no such mode and root ignores it; the directory
                // above already covers the comparison there.
                continue;
            }
        } else {
            fs::remove_file(&path).unwrap();
            fs::create_dir(&path).unwrap();
            fs::write(path.join("inside.txt"), "not from AFT").unwrap();
        }
        store.record_post_mutation_states();
        assert_eq!(
            store.try_history(SESSION, &path).unwrap()[0].post_state,
            Some(PathFingerprint::Other)
        );

        let mut asked = 0;
        let mut fail = |_: &[PathBuf]| -> Result<String, AftError> {
            asked += 1;
            Err(AftError::IoError {
                path: "checkpoint".into(),
                message: "cannot be read".into(),
            })
        };
        assert!(store
            .restore_latest_detailed(SESSION, &path, &mut fail)
            .is_err());
        assert_eq!(asked, 1, "undo must try to save what it cannot identify");
        assert!(store.restore_last_operation(SESSION).is_err());

        if unreadable {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            }
            assert_eq!(read(&path), "not from AFT");
        } else {
            assert_eq!(read(&path.join("inside.txt")), "not from AFT");
        }
        assert_eq!(store.try_history(SESSION, &path).unwrap().len(), 1);
    }
}

#[test]
fn undo_of_one_hard_link_compares_with_what_the_target_holds_now() {
    for (target_now, expected) in [
        ("target changed", one("b.txt", "shared")),
        ("shared", Saved::new()),
    ] {
        let fixture = Fixture::new();
        let first = fixture.file("a.txt", "shared");
        let link = fixture.path("b.txt");
        fs::hard_link(&first, &link).unwrap();
        let mut store = fixture.start();
        store
            .snapshot_with_op(SESSION, &first, "delete", Some("delete"))
            .unwrap();
        store
            .snapshot_hard_link_with_op(SESSION, &link, &first, "delete", "delete")
            .unwrap();
        fs::remove_file(&first).unwrap();
        fs::write(&first, target_now).unwrap();

        // Only the link is undone, so it gets the target's current content and
        // not the content the same operation backed up for the target.
        let mut saved = Saved::new();
        store
            .restore_latest_detailed(SESSION, &link, &mut saver(&mut saved))
            .unwrap();
        assert_eq!(saved, expected, "target holds {target_now:?}");
        assert_eq!(read(&link), target_now);
    }
}

#[test]
fn announced_content_lets_undo_recognise_an_interrupted_write() {
    let fixture = Fixture::new();
    let path = fixture.file("edited.txt", "original");
    let later = fixture.file("other.txt", "other");
    let mut store = fixture.start();
    with_expected_content(b"edited by AFT", || {
        store
            .snapshot_with_op(SESSION, &path, "edit", Some("edit"))
            .unwrap();
        store
            .snapshot_with_op(SESSION, &later, "edit", Some("later"))
            .unwrap();
    });
    fs::write(&path, "edited by AFT").unwrap();
    drop(store);

    let restarted = fixture.start();
    assert_eq!(
        restarted.try_history(SESSION, &path).unwrap()[0].post_state,
        Some(PathFingerprint::of_bytes(b"edited by AFT"))
    );
    assert_eq!(
        restarted.try_history(SESSION, &later).unwrap()[0].post_state,
        None,
        "the content was announced for the first snapshot only"
    );
    drop(restarted);

    // Untouched since AFT wrote it: nothing to save.
    fixture.start().restore_latest(SESSION, &path).unwrap();
    assert_eq!(read(&path), "original");
}

#[test]
fn announced_content_does_not_hide_a_later_change_or_a_write_that_never_happened() {
    for (live, expected) in [
        ("written later", one("edited.txt", "written later")),
        ("original", Saved::new()),
    ] {
        let fixture = Fixture::new();
        let path = fixture.file("edited.txt", "original");
        let mut store = fixture.start();
        with_expected_content(b"edited by AFT", || {
            store
                .snapshot_with_op(SESSION, &path, "edit", Some("edit"))
                .unwrap()
        });
        drop(store);
        fs::write(&path, live).unwrap();

        let mut saved = Saved::new();
        fixture
            .start()
            .restore_latest_detailed(SESSION, &path, &mut saver(&mut saved))
            .unwrap();
        assert_eq!(saved, expected);
        assert_eq!(read(&path), "original");
    }
}

#[test]
fn a_finished_step_records_the_real_result_over_the_announced_content() {
    let fixture = Fixture::new();
    let path = fixture.file("edited.txt", "original");
    let mut store = fixture.start();
    with_expected_content(b"a=1", || {
        store
            .snapshot_with_op(SESSION, &path, "edit", Some("edit"))
            .unwrap()
    });
    // A formatter rewrites what was announced before the request ends.
    fs::write(&path, "a = 1\n").unwrap();
    store.record_post_mutation_states();
    store.restore_latest(SESSION, &path).unwrap();
    assert_eq!(read(&path), "original");
}

#[test]
fn a_request_finishing_on_another_thread_leaves_an_unwritten_step_alone() {
    let fixture = Fixture::new();
    let path = fixture.file("edited.txt", "original");
    let mut store = fixture.start();
    store
        .snapshot_with_op(SESSION, &path, "edit", Some("edit"))
        .unwrap();
    std::thread::scope(|scope| {
        scope.spawn(|| store.record_post_mutation_states());
    });
    fs::write(&path, "edited").unwrap();
    store.record_post_mutation_states();
    // Recording "original" as the result would make this undo look like it
    // overwrites an outside change, which the refusing saver rejects.
    store.restore_latest(SESSION, &path).unwrap();
    assert_eq!(read(&path), "original");
}

#[test]
fn finishing_another_namespace_leaves_the_step_for_its_route() {
    let fixture = Fixture::new();
    let path = fixture.file("edited.txt", "original");
    let mut store = BackupStore::new();
    store.set_storage_dir_for_harness(
        fixture.storage.path().join("routed"),
        crate::harness::Harness::Runner,
    );
    with_request_harness("opencode", || store.snapshot(SESSION, &path, "edit")).unwrap();
    store.record_post_mutation_states();
    fs::write(&path, "edited").unwrap();
    with_request_harness("opencode", || {
        store.record_post_mutation_states();
        store.restore_latest(SESSION, &path).unwrap();
    });
    assert_eq!(read(&path), "original");
}

#[test]
fn finishing_a_step_that_is_gone_or_cannot_be_recorded_is_logged() {
    let warnings = |store: &mut BackupStore| {
        let (_, lines) = crate::logging::capture_log_lines(|| store.record_post_mutation_states());
        lines
            .into_iter()
            .filter(|line| line.starts_with("WARN ") && line.contains("state not recorded"))
            .collect::<Vec<_>>()
    };

    let fixture = Fixture::new();
    let path = fixture.file("edited.txt", "original");
    let mut store = fixture.start();
    store.snapshot(SESSION, &path, "edit").unwrap();
    let stack = store
        .session_dir(SESSION)
        .unwrap()
        .join(BackupStore::path_hash(&canonicalize_key(&path)));
    fs::remove_dir_all(&stack).unwrap();
    let logged = warnings(&mut store);
    assert_eq!(logged.len(), 1, "{logged:?}");
    assert!(logged[0].contains("edited.txt") && logged[0].contains("no longer"));

    // The record itself cannot be written: its place is taken by a directory.
    let mut store = fixture.start();
    store.snapshot(SESSION, &path, "edit").unwrap();
    let record = fixture
        .storage
        .path()
        .join("backups")
        .join(hash_session(SESSION))
        .join(BackupStore::path_hash(&canonicalize_key(&path)))
        .join(post_state::FILE_NAME);
    fs::remove_file(&record).unwrap();
    fs::create_dir_all(record.join("occupied")).unwrap();
    let logged = warnings(&mut store);
    assert_eq!(logged.len(), 1, "{logged:?}");

    // A step its own request took back is not an error.
    fs::remove_dir_all(&record).unwrap();
    let mut store = fixture.start();
    store
        .snapshot_with_op(SESSION, &path, "rolled back", Some("bad"))
        .unwrap();
    store.discard_latest_operation_entry_for_path(SESSION, "bad", &path);
    assert_eq!(warnings(&mut store), Vec::<String>::new());
}
