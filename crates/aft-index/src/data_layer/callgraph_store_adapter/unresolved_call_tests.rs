//! Traces that stop before a call nothing could resolve.

use super::answer_fixture::Answers;
use super::*;

const QUEUE: &str = "export class Queue {\n  flushAll() {}\n  size() { return 0; }\n}\nexport class Other { flushAll() {} }\n";

fn trace(answers: &Answers, to_symbol: &str) -> StoreTraceToSymbolResult {
    trace_to_symbol_result(
        &answers.view.callgraph(),
        &answers.root.join("entry.ts"),
        "entry",
        to_symbol,
        Some(&answers.root.join("queue.ts")),
        5,
        true,
    )
    .unwrap()
}

#[test]
fn no_path_is_incomplete_when_an_unresolved_call_names_the_target() {
    let answers = Answers::of(&[
        ("queue.ts", QUEUE),
        (
            "entry.ts",
            "export function entry(handler: any) {\n  middle(handler);\n}\nfunction middle(handler: any) {\n  handler.flushAll();\n  handler.start();\n}\n",
        ),
    ]);
    for name in ["flushAll", "Queue::flushAll"] {
        let missed = trace(&answers, name);
        assert!(missed.path.is_none());
        assert!(!missed.complete);
        assert_eq!(missed.reason.as_deref(), Some("unresolved_call"));
        let unresolved = missed.unresolved_callers.unwrap();
        assert_eq!(
            (unresolved.name.as_str(), unresolved.total),
            ("flushAll", 1)
        );
        assert_eq!(unresolved.sites[0].file, "entry.ts");
        assert_eq!(unresolved.sites[0].line, 5);
        assert_eq!(
            unresolved.sites[0].calling_function.as_deref(),
            Some("middle")
        );
    }

    // Unresolved calls of other names say nothing about this target.
    let none = trace(&answers, "size");
    assert!(none.path.is_none());
    assert!(none.complete);
    assert_eq!(none.reason.as_deref(), Some("no_path_found"));
    assert!(none.unresolved_callers.is_none());
}

#[test]
fn a_root_without_callers_is_incomplete_when_an_unresolved_call_names_it() {
    let answers = Answers::of(&[
        (
            "queue.ts",
            "function sink() {}\nexport class Queue {\n  flushAll() { sink(); }\n  size() { sink(); }\n}\nexport class Other { flushAll() {} }\n",
        ),
        (
            "entry.ts",
            "export function entry(handler: any) {\n  handler.flushAll();\n}\n",
        ),
    ]);
    let file = answers.root.join("queue.ts");
    let trace =
        |symbol: &str| trace_to_result(&answers.view.callgraph(), &file, symbol, 10, true).unwrap();

    let target = trace("Queue::flushAll");
    assert_eq!(target.paths[0].root, RootKind::NoCallerFound);
    assert_eq!(target.complete, Some(false));
    let unresolved = target.unresolved_callers.unwrap();
    assert_eq!(unresolved.total, 1);
    assert_eq!(
        unresolved.sites[0].calling_function.as_deref(),
        Some("entry")
    );
    assert_eq!(target.incomplete_reason, None);

    let above = trace("sink");
    assert_eq!(above.total_paths, 2);
    assert_eq!(above.complete, Some(false));
    assert!(above.unresolved_callers.is_none());
    assert_eq!(above.incomplete_reason.as_deref(), Some("Incomplete: 1 call site named `flushAll` in the analyzed TypeScript code could not be resolved; additional callers may be missing."));

    // Nothing unresolved names `size`, so its root stands.
    let clean = trace("Queue::size");
    assert_eq!(clean.paths[0].root, RootKind::NoCallerFound);
    assert_eq!(clean.complete, None);
    assert!(clean.unresolved_callers.is_none() && clean.incomplete_reason.is_none());
}
