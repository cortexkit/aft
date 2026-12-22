//! Source files the call graph has nothing of.

use serde_json::{json, Value};

use super::answer_fixture::Answers;
use super::*;

fn disclosed(answers: &Answers, files: &[&str], value: &impl Serialize) -> Value {
    let paths = files
        .iter()
        .map(|file| answers.root.join(file))
        .collect::<Vec<_>>();
    let paths = paths.iter().map(PathBuf::as_path).collect::<Vec<_>>();
    let mut reply = serialized_response("t", "callgraph", value);
    coverage::disclose(&mut reply, &answers.view, &paths, |_| true);
    reply.data
}

fn callers_of_sink(answers: &Answers, file: &str) -> Value {
    let path = answers.root.join(file);
    let callers = callers_result(&answers.view.callgraph(), &path, "sink", 1, true).unwrap();
    disclosed(answers, &[file], &callers)
}

const MORE_LINES: usize = 330_000;

#[test]
fn a_trace_through_an_oversized_file_is_incomplete_and_names_it() {
    let entry = "import { bridge } from './bridge';\nexport function entry() { bridge(); }\n";
    let bridge = "import { sink } from './sink';\nexport function bridge() { sink(); }\n";
    let sink = "export function sink() {}\n";
    let trace = |bridge: &str| {
        let answers = Answers::of(&[
            ("entry.ts", entry),
            ("bridge.ts", bridge),
            ("sink.ts", sink),
        ]);
        let (from, to) = (answers.root.join("entry.ts"), answers.root.join("sink.ts"));
        let graph = answers.view.callgraph();
        let result =
            trace_to_symbol_result(&graph, &from, "entry", "sink", Some(&to), 5, true).unwrap();
        disclosed(&answers, &["entry.ts", "sink.ts"], &result)
    };
    let found = trace(bridge);
    assert_eq!(found["path"].as_array().map(Vec::len), Some(3), "{found}");
    assert_eq!(found["complete"], true, "{found}");

    let missed = trace(&format!("{bridge}{}", "// more lines\n".repeat(MORE_LINES)));
    assert_eq!(missed["path"], Value::Null, "{missed}");
    assert_eq!(missed["complete"], false, "{missed}");
    assert_eq!(
        missed["skipped_files"],
        json!([{"file": "bridge.ts", "reason": "over the 4 MiB size limit"}]),
        "{missed}"
    );
}

#[test]
fn unread_files_of_other_languages_leave_the_answer_alone() {
    let answers = Answers::prepared(
        &[(
            "sink.ts",
            "function sink() {}\nfunction caller() { sink(); }\n",
        )],
        |root| {
            let large = "# more lines\n".repeat(MORE_LINES);
            std::fs::write(root.join("large.py"), &large).unwrap();
            std::fs::write(root.join("large.txt"), &large).unwrap();
            // A minified bundle is never parsed, whatever its size.
            std::fs::write(root.join("bundle.min.js"), &large).unwrap();
        },
    );
    let reply = callers_of_sink(&answers, "sink.ts");
    assert_eq!(reply["total_callers"], 1);
    assert_eq!(reply["complete"], Value::Null, "{reply}");
    assert_eq!(reply["skipped_files"], Value::Null, "{reply}");
}

#[test]
fn a_file_in_another_encoding_is_named() {
    let answers = Answers::prepared(&[("sink.c", "int sink(int v) { return v; }\n")], |root| {
        std::fs::write(
            root.join("caller.c"),
            b"int sink(int v);\n/* caf\xe9 */\nint entry(void) { return sink(1); }\n",
        )
        .unwrap();
    });
    let reply = callers_of_sink(&answers, "sink.c");
    assert_eq!(reply["complete"], false, "{reply}");
    assert_eq!(
        reply["skipped_files"],
        json!([{"file": "caller.c", "reason": "not valid UTF-8"}])
    );
}

#[cfg(unix)]
#[test]
fn a_file_that_cannot_be_read_is_named() {
    use std::os::unix::fs::PermissionsExt;
    let answers = Answers::prepared(
        &[
            ("sink.c", "int sink(int v) { return v; }\n"),
            (
                "caller.c",
                "int sink(int v);\nint entry(void) { return sink(1); }\n",
            ),
        ],
        |root| {
            let locked = std::fs::Permissions::from_mode(0);
            std::fs::set_permissions(root.join("caller.c"), locked).unwrap();
        },
    );
    if std::fs::read(answers.root.join("caller.c")).is_ok() {
        eprintln!("running as root: every file is readable");
        return;
    }
    let reply = callers_of_sink(&answers, "sink.c");
    assert_eq!(reply["complete"], false, "{reply}");
    assert_eq!(
        reply["skipped_files"],
        json!([{"file": "caller.c", "reason": "could not be read"}])
    );
}
