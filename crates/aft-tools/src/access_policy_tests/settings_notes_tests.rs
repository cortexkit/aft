//! What the file tools note down about a CortexKit settings file.

use super::request;
use crate::commands::{
    apply_patch, checkpoint, delete_file, edit_match, move_file, restore_checkpoint, undo, write,
};
use crate::config::Config;
use crate::context::AppContext;
use crate::protocol::Response;
use crate::response_finalize::DispatchOutcome;
use aft_base::settings_notes::{By, Note, Recording, Reporter};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Default)]
struct Notes(Mutex<Vec<Note>>);

impl Reporter for Notes {
    fn report(&self, note: Note) {
        self.0.lock().unwrap().push(note);
    }
}

struct Fixture {
    ctx: Arc<AppContext>,
    notes: Arc<Notes>,
    settings: PathBuf,
    personal_settings: PathBuf,
    _dir: tempfile::TempDir,
}

fn sum(text: &str) -> Option<String> {
    let mut shown = String::from("sha256:");
    for byte in Sha256::digest(text.as_bytes()) {
        shown.push_str(&format!("{byte:02x}"));
    }
    Some(shown)
}

impl Fixture {
    fn new() -> Self {
        Self::with_project_settings(false)
    }

    fn project() -> Self {
        Self::with_project_settings(true)
    }

    fn with_project_settings(project: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(dir.path());
        let personal_settings = root.join("config").join("cortexkit");
        let settings = if project {
            root.join(".cortexkit")
        } else {
            personal_settings.clone()
        };
        std::fs::create_dir_all(&settings).unwrap();
        std::fs::create_dir_all(&personal_settings).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Config {
                storage_dir: Some(root.join("store")),
                project_root: Some(root),
                ..Config::default()
            },
        );
        Self {
            ctx: Arc::new(ctx),
            notes: Arc::default(),
            settings,
            personal_settings,
            _dir: dir,
        }
    }

    fn file(&self, name: &str, text: &str) -> PathBuf {
        let path = self.settings.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn record(&self) -> Recording {
        Recording::start(self.notes.clone(), self.personal_settings.clone())
    }

    fn take(&self) -> Vec<Note> {
        std::mem::take(&mut *self.notes.0.lock().unwrap())
    }

    /// Run one tool call and return its answer with its notes.
    fn call(&self, command: &str, params: Value) -> (Response, Vec<Note>) {
        let recording = self.record();
        let request = request(command, params);
        let steps = crate::run_tool_call::FinishUndoSteps(&self.ctx);
        let ctx = &self.ctx;
        let response = match command {
            "write" => write::handle_write(&request, ctx),
            "edit_match" => edit_match::handle_edit_match(&request, ctx),
            "apply_patch" => apply_patch::handle_apply_patch(&request, ctx),
            "move_file" => move_file::handle_move_file(&request, ctx),
            "delete_file" => delete_file::handle_delete_file(&request, ctx),
            "undo" => undo::handle_undo(&request, ctx),
            "checkpoint" => checkpoint::handle_checkpoint(&request, ctx),
            "restore_checkpoint" => restore_checkpoint::handle_restore_checkpoint(&request, ctx),
            other => panic!("{other}"),
        };
        drop(steps);
        drop(recording);
        (response, self.take())
    }

    fn done(&self, command: &str, params: Value) -> Vec<Note> {
        let (response, notes) = self.call(command, params);
        assert!(response.success, "{command}: {:?}", response.data);
        notes
    }

    fn note(&self, name: &str, before: Option<&str>, after: Option<&str>) -> Note {
        Note {
            path: self.settings.join(name),
            before: before.and_then(sum),
            after: after.and_then(sum),
            by: By::Tool,
            description: None,
        }
    }
}

fn read(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

#[test]
fn settings_notes_of_write_edit_and_undo_chain() {
    assert_write_edit_append_and_undo(Fixture::new());
}

#[test]
fn settings_notes_of_project_write_edit_append_and_undo() {
    assert_write_edit_append_and_undo(Fixture::project());
}

fn assert_write_edit_append_and_undo(f: Fixture) {
    let path = f.settings.join("aft.jsonc");
    let a = "{\"a\": 1}\n";
    let b = "{\"a\": 2}\n";
    let created = f.done("write", json!({"file": path, "content": a}));
    assert_eq!(created, [f.note("aft.jsonc", None, Some(a))]);
    let edited = f.done(
        "edit_match",
        json!({"file": path, "match": "1", "replacement": "2"}),
    );
    assert_eq!(edited, [f.note("aft.jsonc", Some(a), Some(b))]);
    let appended = f.done(
        "edit_match",
        json!({"file": path, "op": "append", "append_content": "// end\n"}),
    );
    let c = "{\"a\": 2}\n// end\n";
    assert_eq!(read(&path), c);
    assert_eq!(appended, [f.note("aft.jsonc", Some(b), Some(c))]);
    let undone = f.done("undo", json!({"file": path}));
    assert_eq!(undone, [f.note("aft.jsonc", Some(c), Some(b))]);
}

#[test]
fn settings_notes_of_an_append_that_creates_the_file_and_its_undo() {
    let f = Fixture::new();
    let path = f.settings.join("new.jsonc");
    let created = f.done(
        "edit_match",
        json!({"file": path, "op": "append", "append_content": "{}\n"}),
    );
    assert_eq!(created, [f.note("new.jsonc", None, Some("{}\n"))]);
    let undone = f.done("undo", json!({}));
    assert!(!path.exists());
    assert_eq!(undone, [f.note("new.jsonc", Some("{}\n"), None)]);
}

#[test]
fn settings_notes_of_a_patch() {
    let f = Fixture::new();
    f.file("changed.jsonc", "{\"a\": 1}\n");
    f.file("deleted.jsonc", "{}\n");
    f.file("old.jsonc", "{\"m\": 1}\n");
    let at = |name: &str| f.settings.join(name).display().to_string();
    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-{{\"a\": 1}}\n+{{\"a\": 2}}\n\
         *** Add File: {}\n+{{\"n\": 1}}\n*** Delete File: {}\n\
         *** Update File: {}\n*** Move to: {}\n@@\n-{{\"m\": 1}}\n+{{\"m\": 2}}\n*** End Patch",
        at("changed.jsonc"),
        at("added.jsonc"),
        at("deleted.jsonc"),
        at("old.jsonc"),
        at("new.jsonc"),
    );
    let mut notes = f.done("apply_patch", json!({"patch_text": patch}));
    notes.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(
        notes,
        [
            f.note(
                "added.jsonc",
                None,
                Some(&read(&f.settings.join("added.jsonc")))
            ),
            f.note("changed.jsonc", Some("{\"a\": 1}\n"), Some("{\"a\": 2}\n")),
            f.note("deleted.jsonc", Some("{}\n"), None),
            f.note("new.jsonc", None, Some("{\"m\": 2}\n")),
            f.note("old.jsonc", Some("{\"m\": 1}\n"), None),
        ]
    );
}

#[test]
fn settings_notes_leave_out_a_write_that_was_taken_back() {
    let f = Fixture::new();
    let path = f.file("aft.jsonc", "{\"a\": 1}\n");
    let (response, notes) = f.call(
        "edit_match",
        json!({"file": path, "match": "}", "replacement": "[[["}),
    );
    assert_eq!(response.data["rolled_back"], true, "{:?}", response.data);
    assert_eq!(read(&path), "{\"a\": 1}\n");
    assert_eq!(notes, []);
}

#[test]
fn settings_notes_of_move_and_delete() {
    let f = Fixture::new();
    let (old, new) = (f.file("old.jsonc", "{}\n"), f.settings.join("new.jsonc"));
    let moved = f.done("move_file", json!({"file": old, "destination": new}));
    assert_eq!(
        moved,
        [
            f.note("old.jsonc", Some("{}\n"), None),
            f.note("new.jsonc", None, Some("{}\n")),
        ]
    );
    let deleted = f.done("delete_file", json!({"file": new}));
    assert_eq!(deleted, [f.note("new.jsonc", Some("{}\n"), None)]);

    f.file("a.jsonc", "a");
    f.file("b.jsonc", "b");
    let mut tree = f.done(
        "delete_file",
        json!({"file": f.settings, "recursive": true}),
    );
    tree.sort_by(|a, b| a.path.cmp(&b.path));
    assert_eq!(
        tree,
        [
            f.note("a.jsonc", Some("a"), None),
            f.note("b.jsonc", Some("b"), None),
        ]
    );
}

#[test]
fn settings_notes_of_project_move_across_folder_boundary_and_delete() {
    let f = Fixture::project();
    let outside = f.settings.parent().unwrap().join("aft.jsonc");
    let inside = f.settings.join("aft.jsonc");
    let bytes = "{}\n";
    std::fs::write(&outside, bytes).unwrap();
    let moved_in = f.done("move_file", json!({"file": outside, "destination": inside}));
    assert_eq!(moved_in, [f.note("aft.jsonc", None, Some(bytes))]);
    assert!(!outside.exists());
    let moved_out = f.done("move_file", json!({"file": inside, "destination": outside}));
    assert_eq!(moved_out, [f.note("aft.jsonc", Some(bytes), None)]);
    assert_eq!(read(&outside), bytes);
    let inside = f.file("aft.jsonc", bytes);
    let deleted = f.done("delete_file", json!({"file": inside}));
    assert_eq!(deleted, [f.note("aft.jsonc", Some(bytes), None)]);
    assert!(!inside.exists());
}

#[test]
fn settings_notes_ignore_other_project_paths() {
    let f = Fixture::project();
    let project = f.settings.parent().unwrap();
    for path in [
        f.settings.join("sub/aft.jsonc"),
        f.settings.join("aft.json"),
        project.join("x.cortexkit/aft.jsonc"),
    ] {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let notes = f.done("write", json!({"file": path, "content": "{}\n"}));
        assert_eq!(read(&path), "{}\n");
        assert!(notes.is_empty(), "{path:?}: {notes:?}");
    }
}

#[test]
fn settings_notes_of_a_restored_checkpoint() {
    assert_checkpoint_restore(Fixture::new());
}

#[test]
fn settings_notes_of_a_project_checkpoint_restore() {
    assert_checkpoint_restore(Fixture::project());
}

fn assert_checkpoint_restore(f: Fixture) {
    let path = f.file("aft.jsonc", "{\"a\": 1}\n");
    let saved = f.done("checkpoint", json!({"name": "before", "files": [path]}));
    assert_eq!(saved, []);
    let person = "{\"a\": 3}\n";
    std::fs::write(&path, person).unwrap();
    let restored = f.done("restore_checkpoint", json!({"name": "before"}));
    assert_eq!(
        restored,
        [f.note("aft.jsonc", Some(person), Some("{\"a\": 1}\n"))]
    );
}

#[test]
fn settings_notes_of_a_delete_that_another_thread_finishes() {
    let f = Fixture::new();
    let project = f.settings.join("project");
    std::fs::create_dir(&project).unwrap();
    let path = f.file("aft.jsonc", "{}\n");
    f.ctx.update_config(|config| {
        config.project_root = Some(project);
    });
    f.ctx
        .backup()
        .lock()
        .set_policy(crate::backup::BackupPolicy {
            enabled: false,
            ..Default::default()
        });
    let recording = f.record();
    let outcome = delete_file::handle_delete_deferred_with_restriction(
        &request("delete", json!({"file": path})),
        f.ctx.clone(),
        false,
    );
    drop(recording);
    let DispatchOutcome::Deferred(mut pending) = outcome else {
        panic!("a delete outside the project without a backup is deferred");
    };
    let until = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let response = loop {
        if let Some(response) = (pending.poll)(&f.ctx) {
            break response;
        }
        assert!(std::time::Instant::now() < until, "the delete ends");
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    assert!(response.success, "{:?}", response.data);
    // The thread lets go of the call right after its answer.
    let notes = loop {
        let notes = f.take();
        if !notes.is_empty() {
            break notes;
        }
        assert!(std::time::Instant::now() < until, "the note arrives");
        std::thread::sleep(std::time::Duration::from_millis(5));
    };
    assert_eq!(notes, [f.note("aft.jsonc", Some("{}\n"), None)]);
}
