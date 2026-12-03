//! A call written in a readable file whose only resolution lies in a file the
//! request may not read must look exactly like a call nothing defines.
//! Otherwise asking about calls to guessed names reveals which names a denied
//! file defines.

use std::path::Path;

use serde_json::{json, Value};

use super::callgraph_side_copies_tests::{read_deny_graph, request, settled, Fixture, SOURCE};
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

const GUESS: &str = "guessed_hop";
const MACRO_GUESS: &str = "guessed_macro_hop";

/// A readable `probe` that calls `guessed_hop` through a glob import of the
/// denied module.
fn call_probe() -> String {
    format!("use crate::private::*;\n\npub fn probe(x: u32) -> u32 {{\n    {GUESS}(x)\n}}\n")
}

/// A readable macro whose template calls `guessed_macro_hop` through a glob
/// import of the denied module.
fn macro_probe() -> String {
    format!(
        "use crate::private::*;\n\
         macro_rules! probe_macro {{ ($x:expr) => {{ {MACRO_GUESS}($x) }}; }}\n\
         pub fn use_probe(x: u32) -> u32 {{ probe_macro!(x) }}\n"
    )
}

/// Builds the read-deny fixture under `root`, plus `probe` as
/// `src/probe.rs`. When `defined` is set the denied file defines `guess`, so
/// the resolver links the probe's call to it; otherwise nothing resolves it.
fn probe_graph(root: &Path, defined: bool, guess: &str, probe: &str) {
    let (_, private) = read_deny_graph(root);
    if defined {
        let mut text = std::fs::read_to_string(&private).unwrap();
        text.push_str(&format!("pub fn {guess}(value: u32) -> u32 {{ value }}\n"));
        std::fs::write(&private, text).unwrap();
    }
    std::fs::write(root.join("src/probe.rs"), probe).unwrap();
    std::fs::write(
        root.join("src/lonely.rs"),
        "pub fn lonely(value: u32) -> u32 { value }\n",
    )
    .unwrap();
    std::fs::write(
        root.join(SOURCE),
        "mod private;\nmod public;\nmod probe;\nmod lonely;\n\
         fn main() { public::entry(1); public::visible_caller(2); }\n",
    )
    .unwrap();
}

/// The answers a session can use to probe for a name: the call tree and the
/// data flow of `probe`, and the unresolved-call note on a function nothing
/// calls. Paths are replaced by a placeholder so two fixtures compare equal.
fn probes(ctx: &AppContext, root: &Path) -> Vec<(&'static str, Value)> {
    let probe = root.join("src/probe.rs");
    let lonely = root.join("src/lonely.rs");
    let queries = vec![
        (
            "call_tree",
            super::call_tree::handle_call_tree as fn(&RawRequest, &AppContext) -> Response,
            json!({"file": probe, "symbol": "probe"}),
        ),
        (
            "trace_data",
            super::trace_data::handle_trace_data,
            json!({"file": probe, "symbol": "probe", "expression": "x"}),
        ),
        (
            "callers",
            super::callers::handle_callers,
            json!({"file": lonely, "symbol": "lonely"}),
        ),
    ];
    run_queries(ctx, root, queries)
}

/// The call tree of the macro in [`macro_probe`], and the unresolved-call
/// note on a function nothing calls.
fn macro_probes(ctx: &AppContext, root: &Path) -> Vec<(&'static str, Value)> {
    let probe = root.join("src/probe.rs");
    let lonely = root.join("src/lonely.rs");
    let queries = vec![
        (
            "call_tree",
            super::call_tree::handle_call_tree as fn(&RawRequest, &AppContext) -> Response,
            json!({"file": probe, "symbol": "probe_macro!"}),
        ),
        (
            "callers",
            super::callers::handle_callers,
            json!({"file": lonely, "symbol": "lonely"}),
        ),
    ];
    run_queries(ctx, root, queries)
}

type Query = (
    &'static str,
    fn(&RawRequest, &AppContext) -> Response,
    Value,
);

fn run_queries(ctx: &AppContext, root: &Path, queries: Vec<Query>) -> Vec<(&'static str, Value)> {
    let root_text = root.display().to_string();
    queries
        .into_iter()
        .map(|(op, handle, params)| {
            let response = settled(|| handle(&request(op, params.clone()), ctx));
            assert!(response.success, "{op}: {response:?}");
            let text = response.data.to_string().replace(&root_text, "<root>");
            (op, serde_json::from_str(&text).unwrap())
        })
        .collect()
}

type Probes = fn(&AppContext, &Path) -> Vec<(&'static str, Value)>;

fn answers(
    side: bool,
    defined: bool,
    guess: &str,
    probe: &str,
    ask: Probes,
) -> Vec<(&'static str, Value)> {
    let f = Fixture::new();
    let root = if side { &f.side } else { &f.main };
    probe_graph(root, defined, guess, probe);
    let ctx = f.context();
    let private = root.join("src/private.rs");
    ctx.update_config(|config| config.sandbox.read_deny.push(private));
    ask(&ctx, root)
}

fn assert_indistinguishable(side: bool) {
    assert_probe_indistinguishable(side, GUESS, &call_probe(), probes);
}

fn assert_probe_indistinguishable(side: bool, guess: &str, probe: &str, ask: Probes) {
    let hidden = answers(side, true, guess, probe, ask);
    let absent = answers(side, false, guess, probe, ask);
    for ((op, hidden), (_, absent)) in hidden.iter().zip(&absent) {
        assert_eq!(
            hidden, absent,
            "{op}: a denied definition changed the answer"
        );
        assert_eq!(hidden["skipped_denied"], 1, "{op}: {hidden}");
        assert_eq!(hidden["complete"], false, "{op}: {hidden}");
    }
    let tree = hidden[0].1.to_string();
    assert!(
        tree.contains(guess),
        "call_tree shows the call by its written name: {tree}"
    );
}

#[test]
fn session_callgraph_hidden_call_looks_unresolved() {
    assert_indistinguishable(false);
}

#[test]
fn side_copy_callgraph_hidden_call_looks_unresolved() {
    assert_indistinguishable(true);
}

#[test]
fn session_callgraph_hidden_macro_template_call_looks_unresolved() {
    assert_probe_indistinguishable(false, MACRO_GUESS, &macro_probe(), macro_probes);
}

#[test]
fn side_copy_callgraph_hidden_macro_template_call_looks_unresolved() {
    assert_probe_indistinguishable(true, MACRO_GUESS, &macro_probe(), macro_probes);
}
