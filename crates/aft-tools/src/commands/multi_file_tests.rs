//! What another program saves while a command changes several files stays, and
//! the command says what it did to the others.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::config::Config;
use crate::context::AppContext;
use crate::edit::mutation::set_before_check;
use crate::protocol::{RawRequest, Response};

const SESSION: &str = "multi-file";
const SAVED: &str = "// saved in the editor\n";

struct Project {
    root: PathBuf,
    ctx: AppContext,
    _dirs: [tempfile::TempDir; 2],
}

impl Project {
    fn new() -> Self {
        let (dir, storage) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Config {
                project_root: Some(root.clone()),
                format_on_edit: false,
                ..Config::default()
            },
        );
        ctx.backup()
            .lock()
            .set_storage_dir(storage.path().to_path_buf());
        Self {
            root,
            ctx,
            _dirs: [dir, storage],
        }
    }

    fn file(&self, name: &str, content: impl AsRef<[u8]>) -> PathBuf {
        let path = self.root.join(name);
        std::fs::write(&path, content).unwrap();
        path
    }

    fn call(
        &self,
        command: &str,
        params: Value,
        handler: impl Fn(&RawRequest, &AppContext) -> Response,
    ) -> Response {
        let request = RawRequest {
            id: format!("multi-file-{command}"),
            command: command.into(),
            lsp_hints: None,
            session_id: Some(SESSION.into()),
            params,
        };
        let response = handler(&request, &self.ctx);
        self.ctx.backup().lock().finish_undo_steps();
        response
    }

    /// Changes `files` in this order.
    fn ast_replace(&self, dry_run: bool, files: &[&Path]) -> Response {
        self.call(
            "ast_replace",
            json!({
                "pattern": "before($ARG)", "rewrite": "after($ARG)",
                "lang": "typescript", "dry_run": dry_run, "paths": files,
            }),
            super::ast_replace::handle_ast_replace,
        )
    }

    fn glob_edit(&self, pattern: &str) -> Response {
        self.call(
            "edit_match",
            json!({
                "file": pattern, "match": "before", "replacement": "after", "replace_all": true,
            }),
            super::edit_match::handle_edit_match,
        )
    }

    fn checkpoints(&self) -> Vec<String> {
        let mut checkpoints = self.ctx.checkpoint().lock();
        let saved = checkpoints.list(SESSION).unwrap();
        saved.into_iter().map(|saved| saved.name).collect()
    }

    /// The files that the next undo would restore.
    fn undoable(&self) -> Vec<PathBuf> {
        self.ctx
            .backup()
            .lock()
            .preview_last_operation_paths(SESSION)
            .unwrap_or_default()
            .iter()
            .map(|path| std::fs::canonicalize(path).unwrap())
            .collect()
    }
}

fn message(response: &Response) -> &str {
    response.data["message"].as_str().unwrap()
}

fn text(path: &Path) -> String {
    std::fs::read_to_string(path).unwrap()
}

/// Saves `saved` once the command has replaced `first`, right before it would
/// replace `next`.
struct SaveAfter {
    next: PathBuf,
}

impl SaveAfter {
    fn new(first: &Path, next: &Path, saved: &[&Path]) -> Self {
        let first = first.to_path_buf();
        let old = text(&first);
        let saved: Vec<_> = saved.iter().map(|path| path.to_path_buf()).collect();
        set_before_check(
            next,
            Some(Arc::new(move || {
                if text(&first) != old {
                    for path in &saved {
                        std::fs::write(path, SAVED).unwrap();
                    }
                }
            })),
        );
        Self {
            next: next.to_path_buf(),
        }
    }
}

impl Drop for SaveAfter {
    fn drop(&mut self) {
        set_before_check(&self.next, None);
    }
}

#[test]
fn ast_replace_keeps_a_save_made_while_it_wrote_other_files() {
    let project = Project::new();
    let first = project.file("a.ts", "before(1);\n");
    let second = project.file("b.ts", "before(2);\n");
    let _save = SaveAfter::new(&first, &second, &[&second]);

    let response = project.ast_replace(false, &[&first, &second]);

    assert_eq!(text(&second), SAVED);
    assert_eq!(text(&first), "before(1);\n");
    assert_eq!(response.data["code"], "file_changed_since_read");
    assert_eq!(response.data["rolled_back"], true);
    assert!(
        message(&response).ends_with(
            "b.ts': it changed on disk after this call read it, so it was left as it is; rolled_back: true"
        ),
        "{response:?}"
    );
    assert!(project.undoable().is_empty());
}

#[test]
fn ast_replace_rollback_keeps_a_save_of_a_file_it_wrote() {
    let project = Project::new();
    let first = project.file("a.ts", "before(1);\n");
    let second = project.file("b.ts", "before(2);\n");
    let third = project.file("c.ts", "before(3);\n");
    let _save = SaveAfter::new(&second, &third, &[&first, &third]);

    let response = project.ast_replace(false, &[&first, &second, &third]);

    assert_eq!(text(&first), SAVED);
    assert_eq!(text(&second), "before(2);\n");
    assert_eq!(text(&third), SAVED);
    assert_eq!(response.data["rolled_back"], false);
    let left = "a.ts: it no longer holds what AFT wrote, so it was left as it is";
    assert!(response.data["rollback_error"]
        .as_str()
        .unwrap()
        .ends_with(left));
    assert!(
        message(&response).ends_with(&format!("{left})")),
        "{response:?}"
    );
    // The old text of the file that stayed changed can still be restored.
    assert_eq!(project.undoable(), [first]);
}

#[test]
fn glob_edit_keeps_a_save_made_while_it_wrote_other_files() {
    let project = Project::new();
    let first = project.file("a.ts", "before(1);\n");
    let second = project.file("b.ts", "before(2);\n");
    let third = project.file("c.ts", "before(3);\n");
    let _save = SaveAfter::new(&second, &third, &[&third]);

    let response = project.glob_edit("*.ts");

    assert_eq!(text(&third), SAVED);
    assert_eq!(text(&first), "before(1);\n");
    assert_eq!(text(&second), "before(2);\n");
    assert_eq!(response.data["code"], "file_changed_since_read");
    assert_eq!(response.data["rollback_complete"], true);
    assert!(
        message(&response)
            .ends_with("c.ts: it changed on disk after this call read it, so it was left as it is"),
        "{response:?}"
    );
    assert!(project.undoable().is_empty());
    assert!(project.checkpoints().is_empty());
}

#[test]
fn glob_edit_rollback_keeps_a_save_and_names_its_checkpoint() {
    let project = Project::new();
    let first = project.file("a.ts", "before(1);\n");
    let second = project.file("b.ts", "before(2);\n");
    let _save = SaveAfter::new(&first, &second, &[&first, &second]);

    let response = project.glob_edit("*.ts");

    assert_eq!(text(&first), SAVED);
    assert_eq!(text(&second), SAVED);
    assert_eq!(response.data["rollback_complete"], false);
    let checkpoint = response.data["recovery_checkpoint"].as_str().unwrap();
    assert_eq!(project.checkpoints(), [checkpoint]);
    assert!(
        message(&response).ends_with(&format!(
            "a.ts: it no longer holds what AFT wrote, so it was left as it is; recovery checkpoint: {checkpoint}"
        )),
        "{response:?}"
    );
    assert_eq!(project.undoable(), [first]);
}

/// When the undo step of the second file can't be saved, nothing is written,
/// and the next undo still belongs to the last real change.
#[test]
fn a_failed_undo_step_leaves_no_step_for_the_files_before_it() {
    for glob in [false, true] {
        let project = Project::new();
        let first = project.file("a.ts", "before(1);\n");
        let second = project.file("b.ts", "before(2);\nreal(1);\n");
        let real = project.call(
            "edit_match",
            json!({ "file": second, "match": "real(1)", "replacement": "real(2)" }),
            super::edit_match::handle_edit_match,
        );
        assert!(real.success, "{real:?}");
        // No step can be added to a history that a newer version wrote.
        let history = project
            .ctx
            .backup()
            .lock()
            .history_meta_path_for_test(SESSION, &second)
            .unwrap();
        let readable = text(&history);
        let mut newer: Value = serde_json::from_str(&readable).unwrap();
        newer["schema_version"] = json!(99);
        std::fs::write(&history, newer.to_string()).unwrap();

        let response = if glob {
            project.glob_edit("*.ts")
        } else {
            project.ast_replace(false, &[&first, &second])
        };

        assert!(!response.success, "{response:?}");
        assert_eq!(text(&first), "before(1);\n");
        assert_eq!(text(&second), "before(2);\nreal(2);\n");
        let had_a_step = project
            .ctx
            .backup()
            .lock()
            .discard_paths_for_tests()
            .iter()
            .any(|path| path.ends_with("a.ts"));
        assert!(had_a_step, "the first file's step was never saved");
        std::fs::write(&history, readable).unwrap();
        assert_eq!(project.undoable(), [second]);
    }
}
