use super::*;
use crate::bash_background::task_identity_scope;
use crate::commands::{apply_patch, ast_replace, batch, edit_match, grep, outline, read, zoom};
use crate::edit::mutation::set_before_check;
use crate::protocol::TaskIdentity;
use std::path::PathBuf;
use std::sync::{mpsc, Arc, Mutex};

const NOTE: &str =
    "Another call was still changing this file while it was read. Read it again to see the change.";

struct Fixture {
    dir: tempfile::TempDir,
    ctx: AppContext,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_owned();
        for path in ["first.rs", "second.rs"] {
            std::fs::write(root.join(path), "fn needle() {}\n").unwrap();
        }
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.clone()),
                file_access: aft_base::config::FileAccessConfig {
                    outside_project: aft_base::config::OutsideProject::Refuse,
                },
                storage_dir: Some(root.join("storage")),
                ..Default::default()
            },
        );
        Self { dir, ctx }
    }

    fn call(
        &self,
        name: &str,
        session: &str,
        args: Value,
        before_handler: impl Fn(),
    ) -> ToolCallResult {
        self.call_as(
            name,
            identity("principal", "opencode", session),
            args,
            before_handler,
        )
    }

    fn call_as(
        &self,
        name: &str,
        identity: TaskIdentity,
        args: Value,
        before_handler: impl Fn(),
    ) -> ToolCallResult {
        let result = self.call_as_raw(name, identity, args, before_handler);
        assert!(result.response.success, "{name}: {:?}", result.response);
        result
    }

    fn call_as_raw(
        &self,
        name: &str,
        identity: TaskIdentity,
        args: Value,
        before_handler: impl Fn(),
    ) -> ToolCallResult {
        let root = self.dir.path();
        let session = identity.session.clone();
        let _task_identity = task_identity_scope(Some(identity));
        let context = ToolCallContext {
            project_root: root.to_owned(),
            request_id: format!("{session}-{name}"),
            session_id: Some(session),
            standard_edit_grammar: true,
            ..Default::default()
        };
        let format = crate::subc_format::FormatContext::from_tool_call(name, &args, root);
        let ToolCallOutcome::Unary(result) = run_tool_call(
            name,
            args,
            &format,
            &context,
            &self.ctx,
            &|req, ctx| {
                before_handler();
                match req.command.as_str() {
                    "edit_match" => edit_match::handle_edit_match(&req, ctx),
                    "batch" => batch::handle_batch(&req, ctx),
                    "apply_patch" => apply_patch::handle_apply_patch(&req, ctx),
                    "ast_replace" => ast_replace::handle_ast_replace(&req, ctx),
                    "read" => read::handle_read(&req, ctx),
                    "grep" => grep::handle_grep(&req, ctx),
                    "outline" => outline::handle_outline(&req, ctx),
                    "zoom" => zoom::handle_zoom(&req, ctx),
                    other => panic!("unexpected command: {other}"),
                }
            },
            None,
            None,
        );
        result
    }

    fn hold_write<T>(&self, name: &str, args: Value, during_call: impl FnOnce() -> T) -> T {
        struct ClearHook(PathBuf);
        impl Drop for ClearHook {
            fn drop(&mut self) {
                set_before_check(&self.0, None);
            }
        }
        std::thread::scope(|scope| {
            let (entered_tx, entered_rx) = mpsc::channel();
            let (resume_tx, resume_rx) = mpsc::channel();
            let hook = ClearHook(self.dir.path().join("first.rs"));
            let resume_rx = Mutex::new(Some(resume_rx));
            set_before_check(
                &hook.0,
                Some(Arc::new(move || {
                    if let Some(resume_rx) = resume_rx.lock().unwrap().take() {
                        entered_tx.send(()).unwrap();
                        let _ = resume_rx.recv_timeout(Duration::from_secs(30));
                    }
                })),
            );
            let worker = scope.spawn(move || self.call(name, "session", args, || {}));
            entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            let observed = during_call();
            resume_tx.send(()).unwrap();
            worker.join().unwrap();
            observed
        })
    }
}

fn identity(principal: &str, harness: &str, session: &str) -> TaskIdentity {
    TaskIdentity {
        principal: Some(principal.into()),
        harness: harness.into(),
        session: session.into(),
    }
}

fn assert_note(result: &ToolCallResult, expected: bool) {
    assert_eq!(
        result.text.lines().next() == Some(NOTE),
        expected,
        "{}",
        result.text
    );
    assert_eq!(
        result.response.data.get("concurrent_change"),
        expected.then_some(&Value::Bool(true))
    );
}

fn edit_args() -> Value {
    json!({"path":"first.rs", "oldString":"needle", "newString":"changed"})
}

#[test]
fn concurrent_change_warns_each_file_reader_only_in_the_same_session() {
    let f = Fixture::new();
    let (matching, nonmatching) = f.hold_write("edit", edit_args(), || {
        let matching = [
            ("read", json!({"path":"first.rs"})),
            ("grep", json!({"path":"first.rs","pattern":"needle"})),
            ("outline", json!({"target":"first.rs"})),
            (
                "zoom",
                json!({"batch":[{"target":"first.rs","symbols":"needle"}]}),
            ),
        ]
        .map(|(name, args)| f.call(name, "session", args, || {}));
        let other_file = f.call("read", "session", json!({"path":"second.rs"}), || {});
        let isolated = [
            identity("principal", "opencode", "other"),
            identity("another-principal", "opencode", "session"),
            identity("principal", "pi", "session"),
        ]
        .map(|identity| f.call_as("read", identity, json!({"path":"first.rs"}), || {}));
        let directory = f.call(
            "grep",
            "session",
            json!({"path":".", "pattern":"needle"}),
            || {},
        );
        (
            matching,
            [other_file, directory].into_iter().chain(isolated),
        )
    });
    for read in matching {
        assert!(read.text.contains("needle"), "{}", read.text);
        assert_note(&read, true);
    }
    for read in nonmatching {
        assert_note(&read, false);
    }
    let after = f.call("read", "session", json!({"path":"first.rs"}), || {});
    assert!(after.text.contains("changed"), "{}", after.text);
    assert_note(&after, false);
}

#[test]
fn concurrent_change_warns_for_second_patch_file() {
    let f = Fixture::new();
    let patch = format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-fn needle() {{}}\n+fn first() {{}}\n*** Update File: {}\n@@\n-fn needle() {{}}\n+fn second() {{}}\n*** End Patch",
        f.dir.path().join("first.rs").display(),
        f.dir.path().join("second.rs").display(),
    );
    let observed = f.hold_write("apply_patch", json!({"patchText":patch}), || {
        f.call("read", "session", json!({"path":"second.rs"}), || {})
    });
    assert_note(&observed, true);
}

#[test]
fn concurrent_change_remembers_writer_that_starts_and_finishes_during_read() {
    let f = Fixture::new();
    let result = std::thread::scope(|scope| {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let f = &f;
        let reader = scope.spawn(move || {
            f.call("read", "session", json!({"path":"first.rs"}), || {
                entered_tx.send(()).unwrap();
                let _ = resume_rx.recv_timeout(Duration::from_secs(30));
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        f.call("edit", "session", edit_args(), || {});
        resume_tx.send(()).unwrap();
        reader.join().unwrap()
    });
    assert!(result.text.contains("changed"), "{}", result.text);
    assert_note(&result, true);
}

#[test]
fn concurrent_change_refused_edit_does_not_leave_a_note_on_an_active_read() {
    let f = Fixture::new();
    let result = std::thread::scope(|scope| {
        let (entered_tx, entered_rx) = mpsc::channel();
        let (resume_tx, resume_rx) = mpsc::channel();
        let fixture = &f;
        let reader = scope.spawn(move || {
            fixture.call("read", "session", json!({"path":"first.rs"}), || {
                entered_tx.send(()).unwrap();
                let _ = resume_rx.recv_timeout(Duration::from_secs(30));
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let refused = f.call_as_raw(
            "edit",
            identity("principal", "opencode", "session"),
            json!({"path":"first.rs","oldString":"not in this file","newString":"changed"}),
            || {},
        );
        assert!(!refused.response.success);
        resume_tx.send(()).unwrap();
        reader.join().unwrap()
    });
    assert!(result.text.contains("needle"));
    assert_note(&result, false);
}

#[test]
fn concurrent_change_includes_files_discovered_by_ast_replace() {
    let f = Fixture::new();
    std::fs::write(f.dir.path().join("second.rs"), "fn unmatched() {}\n").unwrap();
    let (matching, unmatched) = f.hold_write(
        "ast_replace",
        json!({"pattern":"fn needle() {}", "rewrite":"fn changed() {}", "lang":"rust", "paths":["."]}),
        || {
            (f.call("read", "session", json!({"path":"first.rs"}), || {}),
             f.call("read", "session", json!({"path":"second.rs"}), || {}))
        },
    );
    assert_note(&matching, true);
    assert_note(&unmatched, false);
}

#[cfg(unix)]
#[test]
fn concurrent_change_matches_a_canonical_file_alias() {
    let f = Fixture::new();
    std::os::unix::fs::symlink("first.rs", f.dir.path().join("alias.rs")).unwrap();
    let observed = f.hold_write("edit", edit_args(), || {
        f.call("read", "session", json!({"path":"alias.rs"}), || {})
    });
    assert_note(&observed, true);
}
