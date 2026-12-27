//! Which checkpoints go when there are too many of them.

use super::*;
use std::collections::BTreeSet;

const SESSION: &str = "limits";

struct Fixture {
    storage: tempfile::TempDir,
    _project: tempfile::TempDir,
    file: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let project = tempfile::tempdir().unwrap();
        let file = project.path().join("file.txt");
        fs::write(&file, "content").unwrap();
        Self {
            storage: tempfile::tempdir().unwrap(),
            _project: project,
            file,
        }
    }

    /// A store as a newly started AFT process sees it.
    fn start(&self) -> CheckpointStore {
        let mut store = CheckpointStore::new();
        store.set_storage_dir_for_harness(
            self.storage.path().to_path_buf(),
            crate::harness::Harness::Opencode,
        );
        store
    }

    fn named(&self, store: &mut CheckpointStore, name: &str) -> Vec<String> {
        store
            .create_for_files(SESSION, name, vec![self.file.clone()])
            .unwrap()
            .evicted
    }

    fn before_undo(&self, store: &mut CheckpointStore, index: usize) -> Vec<String> {
        store
            .create_before_undo(SESSION, &saved_change(index), vec![self.file.clone()])
            .unwrap()
            .evicted
    }

    fn names(&self) -> BTreeSet<String> {
        let checkpoints = self.start().list(SESSION).unwrap();
        checkpoints.into_iter().map(|info| info.name).collect()
    }
}

fn saved_change(index: usize) -> String {
    format!(
        "external-change-file.txt-{}",
        1_700_000_000_000_000_000 + index
    )
}

fn numbered(name: impl Fn(usize) -> String, range: std::ops::Range<usize>) -> BTreeSet<String> {
    range.map(name).collect()
}

#[test]
fn automatic_and_named_checkpoints_do_not_push_each_other_out() {
    let fixture = Fixture::new();
    let mut store = fixture.start();
    let name = |index: usize| format!("mine-{index:02}");
    for index in 0..20 {
        assert!(fixture.named(&mut store, &name(index)).is_empty());
    }
    for index in 0..20 {
        assert!(fixture.before_undo(&mut store, index).is_empty());
    }
    assert_eq!(fixture.before_undo(&mut store, 20), [saved_change(0)]);
    let mut expected = numbered(name, 0..20);
    expected.extend(numbered(saved_change, 1..21));
    assert_eq!(fixture.names(), expected);

    // The kind is kept on disk.
    let mut store = fixture.start();
    assert_eq!(fixture.named(&mut store, "mine-20"), ["mine-00"]);
    assert_eq!(fixture.before_undo(&mut store, 21), [saved_change(1)]);
}

#[test]
fn a_downgrade_does_not_count_new_automatic_checkpoints_against_named_ones() {
    let fixture = Fixture::new();
    let mut store = fixture.start();
    let name = |index: usize| format!("mine-{index:02}");
    for index in 0..20 {
        fixture.named(&mut store, &name(index));
    }
    fixture.before_undo(&mut store, 0);

    // 0.75.0 loads and trims only the direct entries of this session folder.
    let legacy_dir = fixture
        .storage
        .path()
        .join("opencode/checkpoints")
        .join(hash_session(SESSION));
    let visible_to_old_aft = fs::read_dir(legacy_dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect::<BTreeSet<_>>();
    assert_eq!(visible_to_old_aft, numbered(name, 0..20));

    let mut restarted = fixture.start();
    fs::write(&fixture.file, "changed").unwrap();
    let restored = restarted.restore(SESSION, &saved_change(0)).unwrap();
    let automatic_dir = fixture
        .storage
        .path()
        .join("opencode/automatic-checkpoints")
        .join(hash_session(SESSION));
    assert_eq!(
        restored.storage_path,
        Some(automatic_dir.join(saved_change(0)))
    );
    assert_eq!(fs::read_to_string(&fixture.file).unwrap(), "content");
    assert!(restarted.delete(SESSION, &saved_change(0)));
    assert!(restarted.delete(SESSION, &restored.pre_restore_checkpoint.unwrap()));
    assert!(!automatic_dir.exists());
}

#[test]
fn restore_keeps_its_source_and_named_checkpoints_at_the_retention_limit() {
    let fixture = Fixture::new();
    let mut store = fixture.start();
    let name = |index: usize| format!("mine-{index:02}");
    for index in 0..MAX_NAMED_CHECKPOINTS_PER_SESSION {
        fixture.named(&mut store, &name(index));
    }
    for index in 0..MAX_AUTOMATIC_CHECKPOINTS_PER_SESSION {
        fixture.before_undo(&mut store, index);
    }
    fs::write(&fixture.file, "changed").unwrap();

    let source = saved_change(0);
    let restored = store.restore(SESSION, &source).unwrap();
    let saved = restored.pre_restore_checkpoint.unwrap();
    let mut expected = numbered(name, 0..MAX_NAMED_CHECKPOINTS_PER_SESSION);
    expected.extend(numbered(
        saved_change,
        2..MAX_AUTOMATIC_CHECKPOINTS_PER_SESSION,
    ));
    expected.extend([source, saved]);
    assert_eq!(fixture.names(), expected);
    assert_eq!(fs::read_to_string(&fixture.file).unwrap(), "content");
}

#[test]
fn the_sweep_expires_unused_automatic_checkpoints_without_removing_fresh_ones() {
    let fixture = Fixture::new();
    let mut store = fixture.start();
    for index in 0..2 {
        fixture.before_undo(&mut store, index);
    }
    let first = store
        .durable_checkpoint_dir(SESSION, &saved_change(0))
        .unwrap();
    let second = store
        .durable_checkpoint_dir(SESSION, &saved_change(1))
        .unwrap();
    let path = first.join("meta.json");
    let mut meta: DiskCheckpointMeta = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    meta.created_at = current_timestamp() - NAMED_CHECKPOINT_RETENTION_SECS;
    fs::write(&path, serde_json::to_vec(&meta).unwrap()).unwrap();

    fixture.start().cleanup();
    assert!(!first.exists());
    assert!(second.exists());
}

/// Both kinds at their limit are a normal state, not one that needs a cleanup.
#[test]
fn the_status_counts_both_kinds_up_to_their_limits() {
    let fixture = Fixture::new();
    let mut store = fixture.start();
    for index in 0..20 {
        fixture.named(&mut store, &format!("mine-{index:02}"));
        fixture.before_undo(&mut store, index);
    }
    let source = store.status_count_source(SESSION).unwrap();
    assert_eq!(source.count_for_push().unwrap().session, 40);
    assert_eq!(source.count_for_request().unwrap().session, 40);
}

#[test]
fn a_checkpoint_for_a_rollback_counts_as_automatic() {
    let fixture = Fixture::new();
    let mut store = fixture.start();
    for index in 0..20 {
        fixture.named(&mut store, &format!("mine-{index:02}"));
    }
    let info = store
        .create_from_captures(
            SESSION,
            "lsp_rename-operation",
            vec![fixture.file.clone()],
            &BackupStore::new(),
            &mut HashMap::new(),
        )
        .unwrap();
    assert!(info.evicted.is_empty(), "{:?}", info.evicted);
    assert_eq!(fixture.names().len(), 21);
}

#[test]
fn a_file_that_cannot_be_saved_before_an_undo_costs_no_checkpoint() {
    let fixture = Fixture::new();
    let mut store = fixture.start();
    for index in 0..20 {
        fixture.before_undo(&mut store, index);
    }
    let before = fixture.names();
    let missing = fixture.file.with_file_name("missing.txt");
    let info = store
        .create_before_undo(
            SESSION,
            &saved_change(20),
            vec![fixture.file.clone(), missing.clone()],
        )
        .unwrap();
    assert_eq!(info.skipped.len(), 1);
    assert_eq!(info.skipped[0].0, missing);
    assert!(info.evicted.is_empty());
    assert_eq!(fixture.names(), before);
}

/// AFT 0.75.0 left only the name to tell that it had made a checkpoint itself.
#[test]
fn a_saved_change_of_an_older_version_counts_as_automatic() {
    let fixture = Fixture::new();
    let mut store = fixture.start();
    fixture.before_undo(&mut store, 0);
    let modern = store
        .durable_checkpoint_dir(SESSION, &saved_change(0))
        .unwrap();
    let legacy_session = store.durable_session_dir(SESSION).unwrap();
    fs::create_dir_all(&legacy_session).unwrap();
    let legacy = legacy_session.join(saved_change(0));
    fs::rename(modern, &legacy).unwrap();
    let meta = legacy.join("meta.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&meta).unwrap()).unwrap();
    assert_eq!(
        json.as_object_mut().unwrap().remove("automatic"),
        Some(true.into())
    );
    fs::write(&meta, json.to_string()).unwrap();

    let mut store = fixture.start();
    for index in 0..20 {
        assert!(fixture
            .named(&mut store, &format!("mine-{index:02}"))
            .is_empty());
    }
    assert_eq!(
        store
            .restore(SESSION, &saved_change(0))
            .unwrap()
            .storage_path,
        Some(legacy)
    );
    assert!(!is_name_of_saved_change("external-change-notes"));
    assert!(!is_name_of_saved_change("external-change-notes-2"));
}
