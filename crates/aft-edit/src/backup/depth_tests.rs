//! What a refused, a finished and an interrupted change do to a full history.

use super::*;
use std::fs;

const SESSION: &str = "depth";

struct Fixture {
    storage: tempfile::TempDir,
    _project: tempfile::TempDir,
    path: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let project = tempfile::tempdir().unwrap();
        let path = project.path().join("value.txt");
        fs::write(&path, "version 0").unwrap();
        Self {
            storage: tempfile::tempdir().unwrap(),
            _project: project,
            path,
        }
    }

    /// A store as a newly started AFT process sees it.
    fn start(&self, max_depth: usize) -> BackupStore {
        let mut store = BackupStore::new();
        store.set_storage_dir(self.storage.path().to_path_buf());
        store.set_policy(BackupPolicy {
            max_depth,
            ..BackupPolicy::default()
        });
        store
    }

    fn snapshot(&self, store: &mut BackupStore, op_id: &str) {
        store
            .snapshot_with_op(SESSION, &self.path, op_id, Some(op_id))
            .unwrap()
            .unwrap();
    }

    fn edit(&self, store: &mut BackupStore, version: usize) {
        self.snapshot(store, &format!("edit-{version}"));
        fs::write(&self.path, format!("version {version}")).unwrap();
        store.record_post_mutation_states();
    }

    fn steps(&self, store: &BackupStore) -> Vec<(String, Vec<u8>)> {
        store
            .try_history(SESSION, &self.path)
            .unwrap()
            .iter()
            .map(|entry| {
                let bytes = entry.content_bytes().unwrap().to_vec();
                (entry.backup_id.clone(), bytes)
            })
            .collect()
    }
}

#[test]
fn a_refused_change_keeps_the_oldest_step_of_a_full_history() {
    for depth in [1, 20] {
        for whole_operation in [false, true] {
            let fixture = Fixture::new();
            let mut store = fixture.start(depth);
            for version in 1..=depth {
                fixture.edit(&mut store, version);
            }
            let full = fixture.steps(&store);
            assert_eq!(full.len(), depth);
            assert_eq!(full[0].1, b"version 0");

            fixture.snapshot(&mut store, "refused");
            if whole_operation {
                store.discard_operation_entries(SESSION, "refused");
            } else {
                store
                    .try_discard_latest_operation_entry_for_path(SESSION, "refused", &fixture.path)
                    .unwrap();
            }
            store.record_post_mutation_states();
            assert_eq!(fixture.steps(&store), full);
            assert_eq!(fixture.steps(&fixture.start(depth)), full);

            // A change that stays does push the oldest one out.
            fixture.edit(&mut store, depth + 1);
            let after = fixture.steps(&fixture.start(depth));
            assert_eq!(after.len(), depth);
            assert_eq!(after[..depth - 1], full[1..]);
            assert_eq!(after[depth - 1].1, format!("version {depth}").into_bytes());
        }
    }
}

#[test]
fn a_step_left_by_a_stopped_aft_stays_until_the_next_change_ends() {
    let fixture = Fixture::new();
    let mut store = fixture.start(2);
    fixture.edit(&mut store, 1);
    fixture.edit(&mut store, 2);
    let full = fixture.steps(&store);
    fixture.snapshot(&mut store, "interrupted");
    drop(store);

    let mut restarted = fixture.start(2);
    let left = fixture.steps(&restarted);
    assert_eq!(left.len(), 3);
    assert_eq!(left[..2], full[..]);
    fixture.snapshot(&mut restarted, "refused");
    restarted.discard_operation_entries(SESSION, "refused");
    assert_eq!(fixture.steps(&restarted), left);

    fixture.edit(&mut restarted, 3);
    let after = fixture.steps(&restarted);
    assert_eq!(after.len(), 2);
    assert_eq!(after[0], left[2]);
}

/// A request can change one file in several operations, as a batch does. Each
/// one ends where the next one begins.
#[test]
fn operations_of_one_request_push_steps_out_one_after_another() {
    let fixture = Fixture::new();
    let mut store = fixture.start(1);
    fixture.edit(&mut store, 1);
    fixture.snapshot(&mut store, "first");
    fs::write(&fixture.path, "version 2").unwrap();
    fixture.snapshot(&mut store, "second");
    let steps = fixture.steps(&store);
    assert_eq!(steps.len(), 2);
    assert_eq!(steps[0].1, b"version 1");

    store.discard_operation_entries(SESSION, "second");
    store.record_post_mutation_states();
    assert_eq!(fixture.steps(&store), steps[..1]);
}

#[test]
fn a_change_that_still_runs_on_another_thread_keeps_its_step() {
    let fixture = Fixture::new();
    let mut store = fixture.start(1);
    std::thread::scope(|scope| {
        scope
            .spawn(|| fixture.snapshot(&mut store, "running"))
            .join()
            .unwrap();
    });
    fixture.edit(&mut store, 1);
    fixture.edit(&mut store, 2);
    let steps = fixture.steps(&store);
    assert_eq!(steps[0].1, b"version 0", "{steps:?}");
}
