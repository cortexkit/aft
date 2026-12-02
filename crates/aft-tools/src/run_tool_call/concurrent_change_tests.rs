use super::*;
use crate::commands::{apply_patch, edit_match, grep, outline, read, zoom};
use std::sync::mpsc;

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
                restrict_to_project_root: true,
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
        let root = self.dir.path();
        let context = ToolCallContext {
            project_root: root.to_owned(),
            session_id: Some(session.to_owned()),
            request_id: format!("{session}-{name}"),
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
                    "apply_patch" => apply_patch::handle_apply_patch(&req, ctx),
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
        assert!(result.response.success, "{name}: {:?}", result.response);
        result
    }

    fn hold_call<T>(&self, name: &str, args: Value, during_call: impl FnOnce() -> T) -> T {
        std::thread::scope(|scope| {
            let (entered_tx, entered_rx) = mpsc::channel();
            let (resume_tx, resume_rx) = mpsc::channel();
            let worker = scope.spawn(move || {
                self.call(name, "session", args, || {
                    entered_tx.send(()).unwrap();
                    let _ = resume_rx.recv_timeout(Duration::from_secs(30));
                })
            });
            entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            let observed = during_call();
            resume_tx.send(()).unwrap();
            worker.join().unwrap();
            observed
        })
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
    let (matching, other_file, other_session, directory) = f.hold_call("edit", edit_args(), || {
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
        let other_session = f.call("read", "other", json!({"path":"first.rs"}), || {});
        let directory = f.call(
            "grep",
            "session",
            json!({"path":".", "pattern":"needle"}),
            || {},
        );
        (matching, other_file, other_session, directory)
    });
    for read in matching {
        assert!(read.text.contains("needle"), "{}", read.text);
        assert_note(&read, true);
    }
    for read in [other_file, other_session, directory] {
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
    let observed = f.hold_call("apply_patch", json!({"patchText":patch}), || {
        f.call("read", "session", json!({"path":"second.rs"}), || {})
    });
    assert_note(&observed, true);
}
