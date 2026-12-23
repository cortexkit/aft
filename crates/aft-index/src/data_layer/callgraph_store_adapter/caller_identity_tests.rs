//! Callers that share a line, and calls stored for several functions.

use super::answer_fixture::Answers;
use super::*;

const SHARED: &str = "function sink() {}\nexport const handlers = { save() { sink(); }, load() { sink(); } };\nfunction a() { sink(); } function b() { sink(); }\nfunction twice() { sink(); sink(); }\n";

#[test]
fn every_caller_on_a_shared_line_is_listed_once() {
    let answers = Answers::of(&[("lib.ts", SHARED)]);
    let graph = answers.view.callgraph();
    let file = answers.root.join("lib.ts");
    // The calls inside `handlers` are stored for the object too; only the
    // method that makes them is their caller.
    let expected = ["a", "b", "handlers::load", "handlers::save", "twice"];

    let callers = callers_result(&graph, &file, "sink", 1, true).unwrap();
    let mut listed = callers
        .callers
        .iter()
        .flat_map(|group| &group.callers)
        .map(|caller| caller.symbol.as_str())
        .collect::<Vec<_>>();
    listed.sort_unstable();
    assert_eq!(listed, expected);
    assert_eq!(callers.total_callers, expected.len());

    let impact = impact_result(&graph, &file, "sink", 1, true).unwrap();
    let mut affected = impact
        .callers
        .iter()
        .map(|caller| caller.caller_symbol.as_str())
        .collect::<Vec<_>>();
    affected.sort_unstable();
    assert_eq!(affected, expected);

    let trace = trace_to_result(&graph, &file, "sink", 10, true).unwrap();
    let mut roots = trace
        .paths
        .iter()
        .map(|path| path.hops[0].symbol.as_str())
        .collect::<Vec<_>>();
    roots.sort_unstable();
    assert_eq!(roots, expected);
}

#[test]
fn callers_left_out_at_the_depth_limit_count_each_one_on_a_shared_line() {
    let source = "function sink() {}\nfunction middle() { sink(); }\nfunction a() { middle(); } function b() { middle(); }\n";
    let answers = Answers::of(&[("lib.ts", source)]);
    let callers = callers_result(
        &answers.view.callgraph(),
        &answers.root.join("lib.ts"),
        "sink",
        1,
        true,
    )
    .unwrap();
    assert_eq!(callers.truncated, 2);
}

#[test]
fn a_function_is_the_caller_before_the_variable_a_call_initializes() {
    let source = "class Handler {\n    fun handle() {\n        val service = Service()\n    }\n}\nclass Service { fun find() {} }\n";
    let answers = Answers::of(&[("Handler.kt", source)]);
    let file = answers.root.join("Handler.kt");
    let callers = callers_result(&answers.view.callgraph(), &file, "Service", 1, true).unwrap();
    let listed = callers
        .callers
        .iter()
        .flat_map(|group| &group.callers)
        .map(|caller| caller.symbol.as_str())
        .collect::<Vec<_>>();
    assert_eq!(listed, ["Handler::handle"]);
}
