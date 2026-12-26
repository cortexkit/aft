//! What another program saves while a command changes several files stays, and
//! the command says what it did to the others.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::config::Config;
use crate::context::AppContext;
use crate::edit::mutation::{set_before_check, set_before_last_look};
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

/// The replacement breaks the syntax of all files. Putting them back starts with
/// the last one, and the person saves the first one meanwhile.
#[test]
fn glob_edit_syntax_rollback_keeps_a_save_made_while_it_restores_other_files() {
    let project = Project::new();
    let first = project.file("a.ts", "before(1);\n");
    let second = project.file("b.ts", "before(2);\n");
    let third = project.file("c.ts", "before(3);\n");
    let saved = first.clone();
    set_before_last_look(
        &third,
        Some(Arc::new(move || std::fs::write(&saved, SAVED).unwrap())),
    );
    let response = project.call(
        "edit_match",
        json!({
            "file": "*.ts", "match": "before", "replacement": "const = ;", "replace_all": true,
        }),
        super::edit_match::handle_edit_match,
    );
    set_before_last_look(&third, None);

    assert_eq!(response.data["code"], "syntax_invalid", "{response:?}");
    assert_eq!(text(&first), SAVED);
    assert_eq!(text(&second), "before(2);\n");
    assert_eq!(text(&third), "before(3);\n");
    assert_eq!(response.data["rollback_succeeded"], false);
    let checkpoint = response.data["recovery_checkpoint"].as_str().unwrap();
    assert_eq!(project.checkpoints(), [checkpoint]);
    let message = message(&response);
    assert!(message.contains("3 of 3 file(s) syntax-invalid; rolled back."));
    assert!(
        message.ends_with(
            &format!("/a.ts; recovery checkpoint: {checkpoint}")
                .replace('/', std::path::MAIN_SEPARATOR_STR)
        ),
        "{message}"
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

/// The text that the agent sees, with `/` in paths also on Windows.
fn reply(response: &Response) -> String {
    crate::subc_format::format_response("ast_replace", response, false).replace('\\', "/")
}

#[test]
fn ast_replace_is_not_blocked_by_a_file_that_was_already_broken() {
    let project = Project::new();
    let good = project.file("good.ts", "before(1);\n");
    let broken = project.file("broken.ts", "before(2);\nconst = ;\n");
    let files: [&Path; 2] = [&good, &broken];

    let preview = project.ast_replace(true, &files);
    assert!(preview.success, "{preview:?}");
    assert_eq!(text(&good), "before(1);\n");

    let applied = project.ast_replace(false, &files);
    assert!(applied.success, "{applied:?}");
    assert_eq!(text(&good), "after(1);\n");
    assert_eq!(text(&broken), "after(2);\nconst = ;\n");

    for response in [&preview, &applied] {
        let reply = reply(response);
        let (_, named) = reply
            .split_once("\n\nAlready had invalid syntax before this rewrite:\n")
            .unwrap_or_else(|| panic!("{reply}"));
        assert!(named.ends_with("/broken.ts"), "{reply}");
        assert_eq!(named.lines().count(), 1, "{reply}");
    }
}

#[test]
fn ast_replace_blames_only_the_file_it_would_break() {
    let project = Project::new();
    let good = project.file("good.ts", "before(1);\n");
    let broken = project.file("broken.ts", "before(2);\nconst = ;\n");
    for dry_run in [true, false] {
        let response = project.call(
            "ast_replace",
            json!({
                "pattern": "before($ARG)", "rewrite": "after(($ARG", "lang": "typescript",
                "dry_run": dry_run, "paths": [good, broken],
            }),
            super::ast_replace::handle_ast_replace,
        );
        assert_eq!(response.data["code"], "invalid_rewrite", "{response:?}");
        let invalid = response.data["invalid_files"].as_array().unwrap();
        assert_eq!(invalid.len(), 1, "{response:?}");
        assert!(invalid[0].as_str().unwrap().ends_with("good.ts"));
        assert_eq!(text(&good), "before(1);\n");
        assert_eq!(text(&broken), "before(2);\nconst = ;\n");
    }
    assert!(project.undoable().is_empty());
}

#[test]
fn ast_replace_skips_and_names_a_file_that_is_not_utf8() {
    let project = Project::new();
    let good = project.file("good.ts", "before(1);\n");
    let latin1 = project.file("latin1.ts", b"// caf\xe9\n");
    let files: [&Path; 2] = [&good, &latin1];
    for dry_run in [true, false] {
        let response = project.ast_replace(dry_run, &files);
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["complete"], false);
        let reply = reply(&response);
        let (before, skipped) = reply
            .split_once("\n\nIncomplete: skipped 1 file(s)\n")
            .unwrap_or_else(|| panic!("{reply}"));
        assert!(!before.ends_with('\n'), "{reply}");
        assert!(skipped.ends_with("/latin1.ts: not_utf8"), "{reply}");
    }
    assert_eq!(text(&good), "after(1);\n");
    assert_eq!(std::fs::read(&latin1).unwrap(), b"// caf\xe9\n");
}
