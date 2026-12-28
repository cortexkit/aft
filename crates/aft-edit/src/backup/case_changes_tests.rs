//! Undo by path after only the case of a file's name changed. Volumes on which
//! both names are one file, and volumes on which they are two, run the same
//! checks. Only what the folder then holds differs.

use super::*;
use std::fs;

const SESSION: &str = "case";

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

    fn edit(&self, store: &mut BackupStore, name: &str, op_id: &str, content: &str) {
        store
            .snapshot_with_op(SESSION, &self.path(name), op_id, Some(op_id))
            .unwrap()
            .unwrap();
        fs::write(self.path(name), content).unwrap();
        store.record_post_mutation_states();
    }

    fn rename(&self, store: &mut BackupStore, from: &str, to: &str, op_id: &str) {
        store
            .snapshot_with_op(SESSION, &self.path(from), op_id, Some(op_id))
            .unwrap()
            .unwrap();
        store.mark_case_change(SESSION, op_id, &self.path(from), &self.path(to));
        fs::rename(self.path(from), self.path(to)).unwrap();
        store.record_post_mutation_states();
    }

    /// Undo `name` after a restart, and return the operation that was undone.
    fn undo(&self, name: &str) -> Option<String> {
        let store = self.start();
        let shown = store.preview_latest_path(SESSION, &self.path(name));
        drop(store);
        // The undo command asks with the name that the file has on disk.
        let path = keys::path_on_disk(&self.path(name));
        let undone = self.start().restore_latest(SESSION, &path);
        assert_eq!(shown.is_ok(), undone.is_ok(), "{shown:?} {undone:?}");
        undone.ok().and_then(|(entry, _)| entry.op_id)
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<_> = fs::read_dir(self.project.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Whether this volume finds a file by its name in another case.
    fn one_file(&self) -> bool {
        let probe = self.path("probe");
        fs::write(&probe, "").unwrap();
        let one = self.path("PROBE").exists();
        fs::remove_file(probe).unwrap();
        one
    }
}

#[test]
fn undo_by_the_new_name_brings_the_old_one_back() {
    let fixture = Fixture::new();
    let one_file = fixture.one_file();
    fs::write(fixture.path("Name.txt"), "content").unwrap();
    fixture.rename(&mut fixture.start(), "Name.txt", "name.txt", "rename");

    assert_eq!(fixture.undo("name.txt").as_deref(), Some("rename"));
    assert!(fixture.names().contains(&"Name.txt".to_string()));
    if one_file {
        assert_eq!(fixture.names(), ["Name.txt"]);
    }
    assert_eq!(
        fs::read_to_string(fixture.path("Name.txt")).unwrap(),
        "content"
    );
    assert_eq!(fixture.undo("name.txt"), None);
}

#[test]
fn undo_by_name_walks_back_over_edits_and_changes_of_case() {
    let fixture = Fixture::new();
    if !fixture.one_file() {
        return;
    }
    fs::write(fixture.path("Name.txt"), "1").unwrap();
    let mut store = fixture.start();
    fixture.edit(&mut store, "Name.txt", "edit 1", "2");
    fixture.rename(&mut store, "Name.txt", "name.txt", "rename 1");
    fixture.edit(&mut store, "name.txt", "edit 2", "3");
    fixture.rename(&mut store, "name.txt", "Name.txt", "rename 2");
    drop(store);

    // Either spelling finds the file, whatever its name is at the moment.
    for (asked, undone, name, content) in [
        ("name.txt", "rename 2", "name.txt", "3"),
        ("Name.txt", "edit 2", "name.txt", "2"),
        ("name.txt", "rename 1", "Name.txt", "2"),
        ("name.txt", "edit 1", "Name.txt", "1"),
    ] {
        assert_eq!(fixture.undo(asked).as_deref(), Some(undone));
        assert_eq!(fixture.names(), [name], "{undone}");
        assert_eq!(fs::read_to_string(fixture.path(name)).unwrap(), content);
    }
    assert_eq!(fixture.undo("Name.txt"), None);
}

/// The steps of a file whose name changed case twice lie under each older name,
/// and the newest name reaches all of them.
#[test]
fn a_purge_by_the_newest_name_takes_the_steps_under_the_older_ones() {
    for on_disk in [true, false] {
        let fixture = Fixture::new();
        let mut store = if on_disk {
            fixture.start()
        } else {
            BackupStore::new()
        };
        fs::write(fixture.path("Name.txt"), "secret").unwrap();
        fs::write(fixture.path("other.txt"), "1").unwrap();
        fixture.edit(&mut store, "Name.txt", "edit", "2");
        fixture.rename(&mut store, "Name.txt", "name.txt", "rename 1");
        fixture.rename(&mut store, "name.txt", "NAME.txt", "rename 2");
        fixture.edit(&mut store, "other.txt", "edit other", "2");
        let store = parking_lot::Mutex::new(store);
        let target = purge::PurgeTarget::new(&fixture.path("NAME.txt"));

        // The person is asked for the same paths that the purge then removes.
        let asked = purge::session_path_keys(&store, SESSION, &target, |_| None);
        let names: Vec<_> = asked.iter().map(|key| key.file_name().unwrap()).collect();
        assert_eq!(names, ["Name.txt", "name.txt"], "on disk: {on_disk}");
        let report = purge::purge_session_path(&store, SESSION, &target, |_| None).unwrap();
        let removed: Vec<_> = report.removed_paths.iter().map(PathBuf::from).collect();
        assert_eq!(removed, asked, "on disk: {on_disk}");
        assert!(report.is_complete(), "{report:?}");

        let store = store.into_inner();
        for name in ["Name.txt", "name.txt", "NAME.txt"] {
            let left = store.try_history(SESSION, &fixture.path(name)).unwrap();
            assert!(left.is_empty(), "{name}, on disk: {on_disk}");
        }
        assert_eq!(
            store
                .try_history(SESSION, &fixture.path("other.txt"))
                .unwrap()
                .len(),
            1
        );
    }
}

#[cfg(unix)]
#[test]
fn a_link_finds_the_change_of_case_of_its_file() {
    let fixture = Fixture::new();
    fs::write(fixture.path("Name.txt"), "content").unwrap();
    let mut store = fixture.start();
    fixture.rename(&mut store, "Name.txt", "name.txt", "rename");
    std::os::unix::fs::symlink("name.txt", fixture.path("link")).unwrap();

    let named = store
        .newest_step_path(SESSION, &fixture.path("link"))
        .unwrap();

    assert_eq!(named.file_name().unwrap(), "name.txt");
    let steps = store.try_history(SESSION, &named).unwrap();
    assert_eq!(steps.last().unwrap().op_id.as_deref(), Some("rename"));
}

#[test]
fn purge_checks_the_volume_for_an_old_spelling_without_an_aft_rename_step() {
    let fixture = Fixture::new();
    let one_file = fixture.one_file();
    let old = fixture.path("Name.txt");
    let new = fixture.path("name.txt");
    let mut store = fixture.start();
    fs::write(&old, "secret").unwrap();
    fixture.edit(&mut store, "Name.txt", "edit old", "new text");
    if one_file {
        // An editor can change the name without leaving an AFT move record.
        let intermediate = fixture.path("intermediate.txt");
        fs::rename(&old, &intermediate).unwrap();
        fs::rename(intermediate, &new).unwrap();
    } else {
        fs::write(&new, "different file").unwrap();
    }
    fixture.edit(&mut store, "name.txt", "edit new", "updated");
    let store = parking_lot::Mutex::new(store);
    let target = purge::PurgeTarget::new(&new);
    let expected = if one_file {
        vec!["Name.txt", "name.txt"]
    } else {
        vec!["name.txt"]
    };
    let paths = purge::session_path_keys(&store, SESSION, &target, |_| None);
    assert_eq!(
        paths
            .iter()
            .map(|path| path.file_name().unwrap())
            .collect::<Vec<_>>(),
        expected
    );
    let report = purge::purge_session_path(&store, SESSION, &target, |_| None).unwrap();
    assert!(report.is_complete(), "{report:?}");
    assert_eq!(
        report
            .removed_paths
            .iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>(),
        paths
    );
    if !one_file {
        assert_eq!(store.lock().try_history(SESSION, &old).unwrap().len(), 1);
    }
}

/// Names that differ only by case can be two files, which AFT edited both.
#[test]
fn undo_by_name_leaves_a_file_that_was_never_renamed_alone() {
    let fixture = Fixture::new();
    if fixture.one_file() {
        return;
    }
    fs::write(fixture.path("Name.txt"), "1").unwrap();
    fs::write(fixture.path("name.txt"), "other").unwrap();
    fixture.edit(&mut fixture.start(), "Name.txt", "edit", "2");
    assert_eq!(fixture.undo("name.txt"), None);
    assert_eq!(fixture.undo("Name.txt").as_deref(), Some("edit"));
    assert_eq!(
        fs::read_to_string(fixture.path("name.txt")).unwrap(),
        "other"
    );
}
