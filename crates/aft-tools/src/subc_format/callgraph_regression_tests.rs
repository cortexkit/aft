use crate::callgraph_store::{CallGraphRead, UNRESOLVED_CALL_SITE_COUNT_LIMIT};
use crate::data_layer::callgraph_store_adapter::*;
use aft_engine::test_bridge::display_data::data_layer::callgraph_store_adapter::{
    empty_receiver_note, test_filter_note_for_count,
};
use std::path::Path;

fn fixture(
    files: &[(&str, &str)],
) -> (tempfile::TempDir, crate::data_layer::checkout::CheckoutView) {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().join("project");
    std::fs::create_dir_all(&root).unwrap();
    let root = std::fs::canonicalize(root).unwrap();
    for (file, source) in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, source).unwrap();
    }
    let checkout = crate::data_layer::runtime::DataCheckout::open_planes(
        &root,
        &temp.path().join("store"),
        None,
        crate::data_layer::checkout::Planes {
            text: false,
            callgraph: true,
        },
    )
    .unwrap();
    let view = match checkout.fresh_view(std::time::Duration::from_secs(60)) {
        crate::data_layer::runtime::Fresh::Ready(view) => view,
        crate::data_layer::runtime::Fresh::Building => panic!("call graph did not publish"),
        crate::data_layer::runtime::Fresh::Failed(reason) => panic!("call graph failed: {reason}"),
    };
    (temp, view)
}

fn callers(
    store: &crate::data_layer::checkout::CheckoutView,
    file: &str,
    symbol: &str,
    tests: bool,
) -> String {
    let result = callers_result(&store.callgraph(), Path::new(file), symbol, 5, tests).unwrap();
    crate::subc_format::format_callgraph("callers", &serde_json::to_value(result).unwrap(), false)
}

fn impact(
    store: &crate::data_layer::checkout::CheckoutView,
    file: &str,
    symbol: &str,
    tests: bool,
) -> String {
    let result = impact_result(&store.callgraph(), Path::new(file), symbol, 5, tests).unwrap();
    crate::subc_format::format_callgraph("impact", &serde_json::to_value(result).unwrap(), false)
}

#[test]
fn callgraph_formats_same_family_coverage_gap_only_for_readable_members() {
    use crate::protocol::Response;
    use serde_json::json;

    let (_temp, view) = fixture(&[
        ("lib.c", "int target(void) { return 1; }\n"),
        ("bridge.m", "int bridge(void) { return 2; }\n"),
    ]);
    let baseline = json!({"file":"lib.c","symbol":"target","callers":[],"total_callers":0});
    let mut redacted = Response::success("cg", baseline.clone());
    coverage::disclose(&mut redacted, &view, &[Path::new("lib.c")], |_| false);
    assert_eq!(redacted.data, baseline);

    let mut admitted = Response::success("cg", baseline);
    coverage::disclose(&mut admitted, &view, &[Path::new("lib.c")], |path| {
        path == "bridge.m"
    });
    let rendered = crate::subc_format::format_callgraph("callers", &admitted.data, false);
    assert_eq!(
        rendered.lines().next(),
        Some("AFT doesn't extract calls from Objective-C files, so their callers are unknown, not zero.")
    );
}

#[test]
fn callgraph_formatter_shows_a_count_without_denied_paths() {
    use crate::protocol::Response;
    use crate::subc_format::{format_response_with_context, FormatContext};
    use serde_json::json;

    let ctx = FormatContext {
        callgraph_op: Some("callers".into()),
        ..FormatContext::default()
    };
    let replies = [
        Response::success(
            "cg",
            json!({"file":"public.rs","symbol":"callee","callers":[],"total_callers":0}),
        ),
        Response::error("cg", "target_symbol_not_found", "target symbol not found"),
    ];
    for mut reply in replies {
        let baseline = format_response_with_context("callgraph", &reply, &ctx);
        reply.data["complete"] = false.into();
        reply.data["skipped_denied"] = 2.into();
        let text = format_response_with_context("callgraph", &reply, &ctx);
        let (notice, body) = text
            .split_once("\n\n")
            .expect("count followed by graph reply");
        assert_eq!(notice, "Incomplete: skipped 2 file(s)");
        assert!(body.starts_with(&baseline), "{text}");
    }
}

#[test]
fn callgraph_building_reply_suggests_unresolved_alternatives() {
    let response = building_response("cold-graph");
    let ctx = super::FormatContext {
        callgraph_op: Some("callers".into()),
        ..Default::default()
    };
    let rendered = super::format_response_with_context("callgraph", &response, &ctx);
    assert_eq!(
        rendered.lines().next(),
        Some("callers: callgraph_building — The call graph for this folder is still being built. Retry in about a minute; meanwhile zoom on the symbol or grep for its name, which don't give resolved callers.")
    );
    assert!(!response.success);
    assert_eq!(
        response.data["index"],
        serde_json::json!({"callgraph":{"status":"building","reason":null}})
    );
    assert_eq!(response.data.get("results"), Some(&serde_json::Value::Null));
}

#[test]
fn rust_smart_pointer_fields_reach_callers_and_impact_without_internal_hints() {
    let (_temp, store) = fixture(&[
        ("Cargo.toml", "[package]\nname = \"pointer-fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
        ("src/lib.rs", "mod inner;\nuse inner::Inner;\nuse std::{sync::Arc, rc::Rc};\nstruct Holder { shared: Arc<Inner>, local: Rc<Inner>, owned: Box<Inner> }\nimpl Holder {\n fn shared(&self) { self.shared.hit(); }\n fn local(&self) { self.local.hit(); }\n fn owned(&self) { self.owned.hit(); }\n}\n"),
        ("src/inner.rs", "pub struct Inner;\nimpl Inner { pub fn hit(&self) {} }\n"),
    ]);
    let found = callers(&store, "src/inner.rs", "Inner::hit", false);
    assert_eq!(found, "3 callers · 1 file group\nsrc/lib.rs\n  ↳ Holder::local:7\n  ↳ Holder::owned:8\n  ↳ Holder::shared:6");
    let affected = impact(&store, "src/inner.rs", "Inner::hit", false);
    assert!(affected.contains("3 affected call sites"), "{affected}");
    for method in ["Holder::shared", "Holder::local", "Holder::owned"] {
        assert!(affected.contains(method), "{affected}");
    }
    for output in [found, affected] {
        assert!(!output.contains("@smart:"), "{output}");
        assert!(!output.contains("@method:"), "{output}");
    }
}

#[test]
fn callgraph_empty_receiver_note_exact_counts_and_test_filtering() {
    let (_temp, store) = fixture(&[("lib.rs", "fn target() {}\n")]);
    let target = store
        .callgraph()
        .node_for(Path::new("lib.rs"), "target")
        .unwrap();
    for include_tests in [false, true] {
        assert!(
            empty_receiver_note(&store.callgraph(), &target, 0, include_tests)
                .unwrap()
                .is_none()
        );
    }

    let (_temp, store) = fixture(&[
        ("lib.rs", "fn target() {}\nfn caller() { unknown(); }\n#[test]\nfn inline_test() { unknown(); }\n"),
        ("tests/integration.rs", "fn test_caller() { unknown(); }\n"),
    ]);
    let target = store
        .callgraph()
        .node_for(Path::new("lib.rs"), "target")
        .unwrap();
    for (include_tests, count, expected) in [
        (false, 1, "Incomplete: 1 call site in the analyzed Rust code could not be resolved, so a dynamic or indirect call may still reach `target`."),
        (true, 3, "Incomplete: 3 call sites in the analyzed Rust code could not be resolved, so a dynamic or indirect call may still reach `target`."),
    ] {
        let note = empty_receiver_note(&store.callgraph(), &target, 0, include_tests).unwrap().unwrap();
        assert_eq!(note.unresolved_call_sites, count);
        assert_eq!(note.incomplete_reason, expected);
        assert!(!note.complete);
        assert!(empty_receiver_note(&store.callgraph(), &target, 1, include_tests).unwrap().is_none());
    }
}

#[test]
fn callgraph_empty_receiver_note_reports_lower_bound_at_cap() {
    let calls = "unknown();\n".repeat(UNRESOLVED_CALL_SITE_COUNT_LIMIT + 17);
    let source = format!("fn target() {{}}\nfn caller() {{\n{calls}}}\n");
    let (_temp, store) = fixture(&[("lib.rs", &source)]);
    for include_tests in [false, true] {
        let result = callers_result(
            &store.callgraph(),
            Path::new("lib.rs"),
            "target",
            1,
            include_tests,
        )
        .unwrap();
        let note = result.incomplete.unwrap();
        assert_eq!(note.unresolved_call_sites, 1_000);
        assert_eq!(note.incomplete_reason, "Incomplete: at least 1000 call sites in the analyzed Rust code could not be resolved, so a dynamic or indirect call may still reach `target`.");
        let result = impact_result(
            &store.callgraph(),
            Path::new("lib.rs"),
            "target",
            1,
            include_tests,
        )
        .unwrap();
        assert_eq!(
            result.incomplete.unwrap().incomplete_reason,
            note.incomplete_reason
        );
    }
}

#[test]
fn callgraph_python_import_reporter_fixture() {
    let (_temp, store) = fixture(&[
        ("mod.py", "def toplevel_target():\n    pass\n\ndef local_target():\n    pass\n\ndef test_target():\n    pass\n\ndef same_file_caller():\n    toplevel_target()\n"),
        ("caller_toplevel.py", "from mod import toplevel_target\n\ndef run_toplevel():\n    toplevel_target()\n"),
        ("caller_local.py", "def run_local():\n    from mod import local_target\n    local_target()\n"),
        ("tests/test_probe.py", "class TestProbe:\n    def test_local(self):\n        from mod import test_target\n        test_target()\n"),
        ("ts_mod.ts", "export function tsTarget(): number {\n  return 7;\n}\n"),
        ("ts_caller.ts", "import { tsTarget } from \"./ts_mod\";\n\nexport function runTsCaller(): number {\n  return tsTarget();\n}\n"),
    ]);
    let results = [
        callers(&store, "mod.py", "toplevel_target", false),
        callers(&store, "mod.py", "local_target", false),
        callers(&store, "mod.py", "test_target", true),
    ];
    assert_eq!(
        callers(&store, "ts_mod.ts", "tsTarget", false),
        "1 caller · 1 file group\nts_caller.ts\n  ↳ runTsCaller:4"
    );
    for (target, result) in ["toplevel_target", "local_target", "test_target"]
        .iter()
        .zip(&results)
    {
        println!("callers {target}:\n{result}");
    }
    for (file, symbol) in [
        ("caller_toplevel.py", "run_toplevel"),
        ("caller_local.py", "run_local"),
    ] {
        let tree = call_tree_result(&store.callgraph(), Path::new(file), symbol, 3, false).unwrap();
        let text = crate::subc_format::format_callgraph(
            "call_tree",
            &serde_json::to_value(tree).unwrap(),
            false,
        );
        println!("call_tree {symbol}:\n{text}");
        assert!(text.contains("[mod.py:"), "{text}");
        assert!(!text.contains("unresolved"), "{text}");
    }
    assert!(results[0].starts_with("2 callers"), "{}", results[0]);
    assert!(results[0].contains("same_file_caller:11"), "{}", results[0]);
    assert!(results[0].contains("run_toplevel:4"), "{}", results[0]);
    assert!(results[1].starts_with("1 caller"), "{}", results[1]);
    assert!(results[1].contains("run_local:3"), "{}", results[1]);
    assert!(results[2].starts_with("1 caller"), "{}", results[2]);
    assert!(
        results[2].contains("TestProbe::test_local:4"),
        "{}",
        results[2]
    );
    assert_eq!(
        callers(&store, "mod.py", "test_target", false),
        "0 callers · 0 file groups\n1 callers in tests hidden — includeTests: true shows them"
    );
}

#[test]
fn callgraph_python_import_forms_and_unrelated_names() {
    let (_temp, store) = fixture(&[
        ("mod.py", "def f():\n    pass\n"),
        ("pkg/__init__.py", ""),
        ("pkg/mod.py", "def f():\n    pass\n"),
        ("pkg/sub/__init__.py", ""),
        ("unrelated.py", "def f():\n    pass\n"),
        ("method_only.py", "class Only:\n    def f(self):\n        pass\n"),
        ("not_importable.py", "from method_only import f\n\ndef not_importable():\n    f()\n"),
        ("root_calls.py", "from mod import f as renamed\nimport mod\n\ndef root_named():\n    renamed()\n\ndef root_module():\n    mod.f()\n\ndef local_module():\n    import mod as m\n    m.f()\n"),
        ("pkg/calls.py", "from pkg.mod import f\nfrom .mod import f as relative_f\nimport pkg.mod\n\ndef absolute():\n    f()\n\ndef relative():\n    relative_f()\n\ndef dotted():\n    pkg.mod.f()\n\ndef local():\n    from .mod import f as local_f\n    local_f()\n\ndef sibling():\n    local_f()\n\ndef shadow(f):\n    f()\n"),
        ("pkg/sub/calls.py", "from ..mod import f\n\ndef parent():\n    f()\n"),
        ("missing.py", "from absent import f\n\ndef missing():\n    f()\n"),
        ("invalid_relative.py", "from .mod import f\n\ndef invalid():\n    f()\n"),
    ]);
    let root = callers(&store, "mod.py", "f", true);
    assert!(root.starts_with("3 resolved callers ·"), "{root}");
    for name in ["root_named", "root_module", "local_module"] {
        assert!(root.contains(name), "{root}");
    }
    let package = callers(&store, "pkg/mod.py", "f", true);
    assert!(package.starts_with("5 resolved callers ·"), "{package}");
    for name in ["absolute", "relative", "dotted", "local", "parent"] {
        assert!(package.contains(&format!("↳ {name}:")), "{package}");
    }
    for name in ["sibling", "shadow", "missing", "invalid", "root_named"] {
        assert!(!package.contains(&format!("↳ {name}:")), "{package}");
    }
    let unrelated = callers(&store, "unrelated.py", "f", true);
    assert!(
        unrelated.starts_with("No resolved callers.\nProject-wide limit:"),
        "{unrelated}"
    );
    assert!(
        unrelated.contains("possible callers, targets not confirmed"),
        "{unrelated}"
    );
    let method = callers(&store, "method_only.py", "Only::f", true);
    assert!(
        method.starts_with("No resolved callers.\nProject-wide limit:"),
        "{method}"
    );
}

#[test]
fn callgraph_nonzero_callers_disclose_only_matching_unresolved_names() {
    let (_temp, store) = fixture(&[
        (
            "mod.py",
            "def target():\n    pass\n\ndef known():\n    target()\n",
        ),
        (
            "unknown.py",
            "from missing import target\n\ndef unknown():\n    target()\n    unrelated()\n",
        ),
        (
            "tests/test_probe.py",
            "def test_unknown():\n    from missing import target\n    target()\n",
        ),
        ("other.ts", "function other() { target(); }\n"),
    ]);
    for (tests, count, expected) in [
        (false, 1, "Incomplete: 1 call site named `target` in the analyzed Python code could not be resolved; additional callers may be missing."),
        (true, 2, "Incomplete: 2 call sites named `target` in the analyzed Python code could not be resolved; additional callers may be missing."),
    ] {
        let result = callers_result(&store.callgraph(), Path::new("mod.py"), "target", 1, tests).unwrap();
        assert_eq!(result.total_callers, 1);
        let note = result.incomplete.unwrap();
        assert!(!note.complete);
        assert_eq!(note.unresolved_call_sites, count);
        assert_eq!(note.incomplete_reason, expected);
        let result = impact_result(&store.callgraph(), Path::new("mod.py"), "target", 1, tests).unwrap();
        assert_eq!(result.incomplete.unwrap().incomplete_reason, expected);
        let rendered = callers(&store, "mod.py", "target", tests);
        assert!(rendered.starts_with(&format!("1 resolved caller · 1 file group\n{expected}")), "{rendered}");
    }
    let (_temp, store) = fixture(&[(
        "mod.py",
        "def target():\n    pass\n\ndef known():\n    target()\n    unrelated()\n",
    )]);
    assert!(
        callers_result(&store.callgraph(), Path::new("mod.py"), "target", 1, false)
            .unwrap()
            .incomplete
            .is_none()
    );
}

#[test]
fn callgraph_nonzero_matching_unresolved_count_is_a_lower_bound_at_cap() {
    let calls = "    target()\n".repeat(UNRESOLVED_CALL_SITE_COUNT_LIMIT + 17);
    let source = format!("from missing import target\n\ndef unknown():\n{calls}");
    let (_temp, store) = fixture(&[
        (
            "mod.py",
            "def target():\n    pass\n\ndef known():\n    target()\n",
        ),
        ("unknown.py", &source),
    ]);
    let result =
        callers_result(&store.callgraph(), Path::new("mod.py"), "target", 1, false).unwrap();
    assert_eq!(result.total_callers, 1);
    let note = result.incomplete.unwrap();
    assert_eq!(note.unresolved_call_sites, 1_000);
    assert_eq!(note.incomplete_reason, "Incomplete: at least 1000 call sites named `target` in the analyzed Python code could not be resolved; additional callers may be missing.");
}

#[test]
fn callgraph_callback_references_are_labelled_in_ts_js_and_rust() {
    for (file, source, entry) in [
        (
            "main.ts",
            "function transform() {}\nfunction process() { items.map(transform); }\n",
            " [root: no caller found]",
        ),
        (
            "main.js",
            "function transform() {}\nfunction process() { items.map(transform); }\n",
            " [root: no caller found]",
        ),
        (
            "lib.rs",
            "fn transform() {}\nfn process() { spawn(transform); }\n",
            " [root: no caller found]",
        ),
    ] {
        let (_temp, store) = fixture(&[(file, source)]);
        assert_eq!(
            callers(&store, file, "transform", false),
            format!(
                "1 caller (1 by callback reference) · 1 file group\n{file}\n  ↳ process:2 (callback reference)"
            )
        );
        // `process` is a root: nothing calls it.
        assert_eq!(impact(&store, file, "transform", false), format!("1 affected site (1 by callback reference) · 1 file\nReaches 1 function with no caller found\n{file}:2\n  ↳ process{entry} (callback reference)\n  {}", source.lines().nth(1).unwrap()));
        let tree =
            call_tree_result(&store.callgraph(), Path::new(file), "process", 3, false).unwrap();
        let text = crate::subc_format::format_callgraph(
            "call_tree",
            &serde_json::to_value(tree).unwrap(),
            true,
        );
        assert!(
            !text.contains("↳ transform"),
            "references must not become invocations: {text}"
        );
        // A callback reference is not a call, so the reverse trace does not
        // follow it: `transform` itself is the root, with no caller found.
        let reverse_trace =
            trace_to_result(&store.callgraph(), Path::new(file), "transform", 5, false).unwrap();
        assert_eq!(reverse_trace.paths.len(), 1);
        assert_eq!(
            reverse_trace.paths[0].root,
            crate::data_layer::callgraph_roots::RootKind::NoCallerFound
        );
        assert_eq!(reverse_trace.paths[0].hops.len(), 1);
        assert_eq!(reverse_trace.paths[0].hops[0].symbol, "transform");
    }
}

#[test]
fn callgraph_callback_import_alias_arrow_and_direct_call_stay_distinct() {
    let (_temp, store) = fixture(&[("helper.ts", "export function transform() {}\n"), ("main.ts", "import { transform as callback } from './helper';\nfunction process() { items.map(callback); callback(); }\n")]);
    assert_eq!(callers(&store, "helper.ts", "transform", false), "2 callers (1 by callback reference) · 1 file group\nmain.ts\n  ↳ process:2\n  ↳ process:2 (callback reference)");
    let (_temp, store) = fixture(&[(
        "main.ts",
        "const transform = () => 1;\nfunction process() { items.map(transform); }\n",
    )]);
    assert_eq!(
        callers(&store, "main.ts", "transform", false),
        "1 caller (1 by callback reference) · 1 file group\nmain.ts\n  ↳ process:2 (callback reference)"
    );
    let (_temp, store) = fixture(&[(
        "main.ts",
        "function transform() {}\nfunction process(transform) { items.map(transform); }\n",
    )]);
    let result = callers_result(
        &store.callgraph(),
        Path::new("main.ts"),
        "transform",
        5,
        false,
    )
    .unwrap();
    assert!(
        result.callers.is_empty(),
        "a parameter must not bind to the same-named function"
    );
}

#[test]
fn callgraph_construction_targets_only_explicit_constructor_and_method_owner() {
    for file in ["main.ts", "main.js"] {
        let source = "function helper() {}\nfunction ctorHelper() {}\nclass Service {\n  constructor() { ctorHelper(); }\n  step() { helper(); }\n}\nclass Empty { step() { helper(); } }\nfunction make() { new Service(); new Empty(); }\n";
        let (_temp, store) = fixture(&[(file, source)]);
        assert_eq!(
            callers(&store, file, "Service::constructor", false),
            format!("1 caller · 1 file group\n{file}\n  ↳ make:8")
        );
        // `make` is a root, the constructor it calls is not.
        assert_eq!(impact(&store, file, "ctorHelper", false), format!("2 affected call sites · 1 file\nReaches 1 function with no caller found\n{file}:4\n  ↳ Service::constructor\n  constructor() {{ ctorHelper(); }}\n{file}:8\n  ↳ make [root: no caller found]\n  function make() {{ new Service(); new Empty(); }}"));
        assert_eq!(
            callers(&store, file, "Empty", false),
            "0 callers · 0 file groups"
        );
        assert_eq!(
            callers(&store, file, "helper", false),
            format!("2 callers · 1 file group\n{file}\n  ↳ Empty::step:7\n  ↳ Service::step:5")
        );
        assert_eq!(impact(&store, file, "helper", false), format!("2 affected call sites · 1 file\nReaches 2 functions with no caller found\n{file}:5\n  ↳ Service::step [root: no caller found]\n  step() {{ helper(); }}\n{file}:7\n  ↳ Empty::step [root: no caller found]\n  class Empty {{ step() {{ helper(); }} }}"));
    }
    let (_temp, store) = fixture(&[("lib.rs", "fn helper() {}\nstruct Service;\nimpl Service {\n fn new() -> Self { Service }\n fn step() { helper(); }\n}\nfn make() { Service::new(); }\n")]);
    assert_eq!(
        callers(&store, "lib.rs", "Service::new", false),
        "1 caller · 1 file group\nlib.rs\n  ↳ make:7"
    );
    assert_eq!(
        impact(&store, "lib.rs", "helper", false),
        "1 affected call site · 1 file\nReaches 1 function with no caller found\nlib.rs:5\n  ↳ Service::step [root: no caller found]\n  fn step() { helper(); }"
    );
}

#[test]
fn callgraph_zero_callers_discloses_unresolved_sites_but_clean_zero_stays_clean() {
    let (_temp, store) = fixture(&[(
        "main.ts",
        "function onlyB() {}\nconst m = { b: onlyB };\nfunction dynamic() { m['b'](); }\n",
    )]);
    assert_eq!(callers(&store, "main.ts", "onlyB", false), "0 resolved callers · 0 file groups\nProject-wide limit: 1 call site in the analyzed TypeScript code could not be resolved, so a dynamic or indirect call may still reach `onlyB`.");
    let (_temp, store) = fixture(&[("main.ts", "function onlyB() {}\nconst m = { b: onlyB, c: onlyB };\nfunction dynamic() { m['b'](); m['c'](); }\n")]);
    assert_eq!(callers(&store, "main.ts", "onlyB", false), "0 resolved callers · 0 file groups\nProject-wide limit: 2 call sites in the analyzed TypeScript code could not be resolved, so a dynamic or indirect call may still reach `onlyB`.");
    let (_temp, store) = fixture(&[("main.ts", "function unused() {}\n")]);
    assert_eq!(
        callers(&store, "main.ts", "unused", false),
        "0 callers · 0 file groups"
    );
}

#[test]
fn callgraph_zero_callers_lists_same_name_candidates_with_exact_text() {
    for (a_calls, z_calls, expected) in [
        (0, 1, "1 unresolved call site names `target` (possible callers, targets not confirmed).\n  z.py:4 — late"),
        (2, 1, "3 unresolved call sites name `target` (possible callers, targets not confirmed).\n  a.py:4 — early\n  a.py:5 — early\n  z.py:4 — late"),
        (4, 3, "7 unresolved call sites name `target` (possible callers, targets not confirmed).\n  a.py:4 — early\n  a.py:5 — early\n  a.py:6 — early\n  a.py:7 — early\n  z.py:4 — late\nshown 5 of 7 sites (cap) · narrow: includeTests"),
    ] {
        let a = format!("from missing import target\n\ndef early():\n{}", "    target()\n".repeat(a_calls));
        let z = format!("from missing import target\n\ndef late():\n{}    unrelated()\n", "    target()\n".repeat(z_calls));
        let (_temp, store) = fixture(&[
            ("target.py", "def target():\n    pass\n"),
            ("z.py", &z),
            ("a.py", &a),
            ("tests/test_calls.py", "from missing import target\n\ndef test_hidden():\n    target()\n"),
            ("other.ts", "function other() { target(); }\n"),
        ]);
        let general = format!("Project-wide limit: {} call sites in the analyzed Python code could not be resolved, so a dynamic or indirect call may still reach `target`.", a_calls + z_calls + 1);
        assert_eq!(callers(&store, "target.py", "target", false), format!("No resolved callers.\n{general}\n{expected}"));
        let with_tests = callers_result(&store.callgraph(), Path::new("target.py"), "target", 1, true).unwrap();
        assert_eq!(with_tests.unresolved_callers.unwrap().total, a_calls + z_calls + 1);
    }
}

#[test]
fn callgraph_zero_callers_named_total_is_not_the_general_warning_cap() {
    let source = format!(
        "from missing import target\n\ndef unknown():\n{}",
        "    target()\n".repeat(1_017)
    );
    let (_temp, store) = fixture(&[
        ("target.py", "def target():\n    pass\n"),
        ("unknown.py", &source),
    ]);
    let result = callers_result(
        &store.callgraph(),
        Path::new("target.py"),
        "target",
        1,
        false,
    )
    .unwrap();
    assert_eq!(
        result.incomplete.as_ref().unwrap().unresolved_call_sites,
        1_000
    );
    let candidates = result.unresolved_callers.unwrap();
    assert_eq!(candidates.total, 1_017);
    assert_eq!(candidates.sites.len(), 5);
    assert_eq!(
        candidates.sites_list_envelope.unwrap().total,
        crate::list_envelope::Total::Exact(1_017)
    );
}

#[test]
fn callgraph_rust_inline_tests_are_hidden_per_item_including_nested_modules() {
    let source = "fn production() {}\nfn live() { production(); }\n#[test]\nfn standalone() { production(); }\n#[cfg(test)]\nmod tests {\n fn support() { super::production(); }\n mod nested { fn check() { crate::production(); } }\n}\n";
    let (_temp, store) = fixture(&[
        ("src/lib.rs", source),
        (
            "Cargo.toml",
            "[package]\nname = \"fixture\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
    ]);
    assert_eq!(callers(&store, "src/lib.rs", "production", false), "1 caller · 1 file group\nsrc/lib.rs\n  ↳ live:2\n3 callers in tests hidden — includeTests: true shows them");
    assert_eq!(callers(&store, "src/lib.rs", "production", true), "4 callers · 1 file group\nsrc/lib.rs\n  ↳ live:2\n  ↳ standalone:4\n  ↳ tests::nested::check:8\n  ↳ tests::support:7");
    // Every caller is a root; the test ones are labelled tests and counted
    // only when tests are included.
    assert_eq!(impact(&store, "src/lib.rs", "production", false), "1 affected call site · 1 file\nReaches 1 function with no caller found\nsrc/lib.rs:2\n  ↳ live [root: no caller found]\n  fn live() { production(); }\n3 callers in tests hidden — includeTests: true shows them");
    assert_eq!(impact(&store, "src/lib.rs", "production", true), "4 affected call sites · 1 file\nReaches 3 tests, 1 function with no caller found\nsrc/lib.rs:2\n  ↳ live [root: no caller found]\n  fn live() { production(); }\nsrc/lib.rs:4\n  ↳ standalone [root: test]\n  fn standalone() { production(); }\nsrc/lib.rs:7\n  ↳ tests::support [root: test]\n  fn support() { super::production(); }\nsrc/lib.rs:8\n  ↳ tests::nested::check [root: test]\n  mod nested { fn check() { crate::production(); } }");
}

#[test]
fn callgraph_unknown_rust_test_status_is_disclosed_not_guessed() {
    let (_temp, store) = fixture(&[(
        "lib.rs",
        "fn target() {}\nfn caller() { target(); }\nfn broken(\n",
    )]);
    assert_eq!(callers(&store, "lib.rs", "target", false), "1 caller · 1 file group\nTest filtering incomplete: AFT could not tell whether 1 caller site is test code, so it is still shown.\nlib.rs\n  ↳ caller:2");
    assert_eq!(impact(&store, "lib.rs", "target", false), "Test filtering incomplete: AFT could not tell whether 1 caller site is test code, so it is still shown.\n1 affected call site · 1 file\nReaches 1 function with no caller found\nlib.rs:2\n  ↳ caller [root: no caller found]\n  fn caller() { target(); }");
}

#[test]
fn callgraph_approved_callback_count_lines_preserve_plain_counts() {
    for (total, references, caller_heading, impact_heading) in [
        (
            1,
            0,
            "1 caller · 1 file group",
            "1 affected call site · 1 file",
        ),
        (
            2,
            0,
            "2 callers · 1 file group",
            "2 affected call sites · 1 file",
        ),
        (
            1,
            1,
            "1 caller (1 by callback reference) · 1 file group",
            "1 affected site (1 by callback reference) · 1 file",
        ),
        (
            2,
            1,
            "2 callers (1 by callback reference) · 1 file group",
            "2 affected sites (1 by callback reference) · 1 file",
        ),
        (
            2,
            2,
            "2 callers (2 by callback reference) · 1 file group",
            "2 affected sites (2 by callback reference) · 1 file",
        ),
    ] {
        let rows = (0..total)
            .map(|index| {
                serde_json::json!({
                    "symbol": format!("process{index}"), "caller_symbol": format!("process{index}"),
                    "caller_file": "main.ts", "line": index + 1,
                    "relation": (index < references).then_some("callback_reference"),
                })
            })
            .collect::<Vec<_>>();
        let callers = serde_json::json!({"total_callers":total, "callback_dependencies":references,
            "callers":[{"file":"main.ts", "callers":rows.clone()}]});
        let impact = serde_json::json!({"total_affected":total, "callback_dependencies":references,
            "affected_files":1, "callers":rows});
        for (operation, result, expected) in [
            ("callers", callers, caller_heading),
            ("impact", impact, impact_heading),
        ] {
            let text = crate::subc_format::format_callgraph(operation, &result, false);
            assert_eq!(text.lines().next().unwrap(), expected);
        }
    }
}

#[test]
fn callgraph_approved_test_status_note_uses_singular_and_plural_wording() {
    assert_eq!(test_filter_note_for_count(1, false).as_deref(), Some("Test filtering incomplete: AFT could not tell whether 1 caller site is test code, so it is still shown."));
    assert_eq!(test_filter_note_for_count(2, false).as_deref(), Some("Test filtering incomplete: AFT could not tell whether 2 caller sites are test code, so they are still shown."));
    assert_eq!(test_filter_note_for_count(0, false), None);
    assert_eq!(test_filter_note_for_count(2, true), None);
}

#[test]
fn callgraph_approved_test_status_note_includes_unknown_macro_callers() {
    for (direct, expected) in [
        ("", "Test filtering incomplete: AFT could not tell whether 2 caller sites are test code, so they are still shown."),
        ("fn direct() { target(); }\n", "Test filtering incomplete: AFT could not tell whether 3 caller sites are test code, so they are still shown."),
    ] {
        let source = format!("fn target() {{}}\nmacro_rules! invoke_target {{ () => {{ target() }} }}\nfn caller() {{ invoke_target!(); }}\n{direct}fn broken(\n");
        let (_temp, store) = fixture(&[("lib.rs", &source)]);
        let result = callers_result(&store.callgraph(), Path::new("lib.rs"), "target", 5, false).unwrap();
        assert_eq!(result.test_filter_note.as_deref(), Some(expected));
    }
}

#[test]
fn callgraph_class_initializer_keeps_its_owner_inside_an_enclosing_function() {
    let source = "function helper() {}\nfunction outer() {\n class Inner {\n  static initial = helper();\n  run() { helper(); }\n }\n}\n";
    let data = crate::callgraph::build_file_data_from_source(Path::new("main.ts"), source).unwrap();
    let (class, _) = data
        .symbol_metadata
        .iter()
        .find(|(_, meta)| meta.kind == crate::symbols::SymbolKind::Class)
        .unwrap();
    assert_eq!(
        data.calls_by_symbol[class]
            .iter()
            .map(|site| site.line)
            .collect::<Vec<_>>(),
        vec![4]
    );
    let (method, _) = data
        .symbol_metadata
        .iter()
        .find(|(_, meta)| meta.kind == crate::symbols::SymbolKind::Method)
        .unwrap();
    assert_eq!(
        data.calls_by_symbol[method]
            .iter()
            .map(|site| site.line)
            .collect::<Vec<_>>(),
        vec![5]
    );
}

#[test]
fn adapter_call_tree_shares_store_node_budget_and_gap() {
    let mut source = String::new();
    for level in 0..14 {
        source.push_str(&format!(
            "function layer{level}() {{\n layer{}();\n layer{}();\n }}\n",
            level + 1,
            level + 1
        ));
    }
    source.push_str("function layer14() {}\n");
    let (dir, store) = fixture(&[("main.ts", &source)]);
    let tree = crate::data_layer::callgraph_store_adapter::call_tree_result(
        &store.callgraph(),
        Path::new("main.ts"),
        "layer0",
        20,
        true,
    )
    .unwrap();
    fn count(node: &crate::data_layer::callgraph_store_adapter::StoreCallTreeNode) -> usize {
        1 + node.children.iter().map(count).sum::<usize>()
    }
    assert!(count(&tree) <= 1000);
    let adapter = serde_json::to_value(tree).unwrap();
    assert_eq!(adapter["complete"], false);
    assert!(!adapter["gap"].is_null(), "{adapter}");
    assert_eq!(adapter["nodes_examined"], 1000);
    let response = crate::protocol::Response::success("budget", adapter);
    let text = crate::subc_format::format_response("call_tree", &response, false);
    assert!(text.contains(crate::callgraph::CALL_TREE_WORK_GAP));
    drop((store, dir));
}

/// The call graph of a Rust crate made of `files`, held in memory.
fn rust_memory_graph(
    files: &[(String, String)],
) -> (
    tempfile::TempDir,
    crate::data_layer::query::SliceReader<impl crate::data_layer::query::SliceSource>,
) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[package]\nname = \"macro-caps\"\n",
    )
    .unwrap();
    for (file, source) in files {
        let path = dir.path().join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, source).unwrap();
    }
    let reader = aft_engine::test_bridge::display_data::callgraph_roots::memory_reader(dir.path());
    (dir, reader)
}

/// A target called from a `macro_rules!` template invoked `invocations`
/// times, each from its own function.
fn template_callers(invocations: usize) -> serde_json::Value {
    let mut source = String::from(
        "pub fn template_target() {}\n\
         macro_rules! run_template {\n    ($x:expr) => {\n        template_target();\n        $x\n    };\n}\n",
    );
    for index in 0..invocations {
        source.push_str(&format!(
            "pub fn caller_{index}() {{ run_template!({index}); }}\n"
        ));
    }
    let (_dir, reader) = rust_memory_graph(&[("src/lib.rs".to_string(), source)]);
    let result =
        callers_result(&reader, Path::new("src/lib.rs"), "template_target", 1, true).unwrap();
    serde_json::to_value(result).unwrap()
}

/// Macro-template callers stop at the entry limit. When more exist,
/// the answer must say its total is a lower bound, not give the listed
/// count as the exact total.
#[test]
fn callgraph_macro_template_callers_past_the_limit_report_a_lower_bound() {
    let (via_limit, _) =
        aft_engine::test_bridge::display_data::callgraph_roots::macro_limits_for_test();
    let value = template_callers(via_limit + 10);
    let envelope = &value["callers_list_envelope"];
    assert_eq!(envelope["shown"], via_limit, "{value}");
    assert_eq!(envelope["total"]["kind"], "at_least", "{value}");
    assert_eq!(envelope["reason"], "budget", "{value}");
    let text = crate::subc_format::format_callgraph("callers", &value, false);
    assert!(
        text.contains(&format!("shown {via_limit} of ≥{via_limit} items (budget)")),
        "{text}"
    );

    // One invocation fewer than fills the limit with the template call is
    // listed in full, and its total stays exact.
    let value = template_callers(via_limit - 1);
    let envelope = &value["callers_list_envelope"];
    assert_eq!(envelope["total"]["kind"], "exact", "{value}");
    assert_eq!(envelope["total"]["value"], via_limit, "{value}");
    assert_eq!(value["total_callers"], via_limit, "{value}");
}

/// The unanalyzed-macro note counts mentions exactly only when the lookup
/// saw all of them. Mentions in test files dropped after the lookup must
/// not turn a cut count into an exact one.
#[test]
fn callgraph_unanalyzed_macro_mentions_past_the_limit_report_a_lower_bound() {
    let (_, mention_limit) =
        aft_engine::test_bridge::display_data::callgraph_roots::macro_limits_for_test();
    let mention = "pub fn f() {\n    my_dsl! { when ready then dsl_target @ 3 }\n}\n";
    let mut files = vec![
        (
            "src/lib.rs".to_string(),
            "pub fn dsl_target() {}\n".to_string(),
        ),
        // Sorts before every other mention, so the lookup's window holds it.
        ("src/a_test.rs".to_string(), mention.to_string()),
    ];
    for index in 0..=mention_limit {
        files.push((format!("src/dsl/m{index:03}.rs"), mention.to_string()));
    }
    let (_dir, reader) = rust_memory_graph(&files);
    let note = callers_result(&reader, Path::new("src/lib.rs"), "dsl_target", 1, false)
        .unwrap()
        .macro_note
        .expect("mentions inside macros are noted");
    assert!(note.mentions_is_lower_bound, "{note:?}");
    assert!(
        note.message
            .starts_with(&format!("{mention_limit}+ mentions of `dsl_target`")),
        "{note:?}"
    );

    // Fewer mentions than the limit are counted exactly, test files left out.
    files.truncate(5);
    let (_dir, reader) = rust_memory_graph(&files);
    let note = callers_result(&reader, Path::new("src/lib.rs"), "dsl_target", 1, false)
        .unwrap()
        .macro_note
        .expect("mentions inside macros are noted");
    assert!(!note.mentions_is_lower_bound, "{note:?}");
    assert!(
        note.message.starts_with("3 mentions of `dsl_target`"),
        "{note:?}"
    );
}

#[test]
fn callgraph_traces_list_unresolved_calls_that_name_the_target() {
    let (_temp, view) = fixture(&[
        (
            "queue.ts",
            "function sink() {}\nexport class Queue {\n  flushAll() { sink(); }\n}\nexport class Other { flushAll() {} }\n",
        ),
        (
            "entry.ts",
            "export function entry(handler: any) {\n  handler.flushAll();\n}\n",
        ),
    ]);
    let format = |op: &str, value: serde_json::Value| {
        crate::subc_format::format_callgraph(op, &value, false)
    };
    let queue = view.root().join("queue.ts");
    let path = trace_to_symbol_result(
        &view.callgraph(),
        Path::new("entry.ts"),
        "entry",
        "flushAll",
        Some(&queue),
        5,
        false,
    )
    .unwrap();
    assert_eq!(
        format("trace_to_symbol", serde_json::to_value(path).unwrap()),
        "No complete path (unresolved_call)\n1 unresolved call site names `flushAll` (possible callers, targets not confirmed).\n  entry.ts:2 — entry"
    );
    let to = |symbol: &str| {
        let result =
            trace_to_result(&view.callgraph(), Path::new("queue.ts"), symbol, 5, false).unwrap();
        format("trace_to", serde_json::to_value(result).unwrap())
    };
    assert_eq!(
        to("Queue::flushAll"),
        "1 path · roots: 1 function with no caller found\n1 unresolved call site names `flushAll` (possible callers, targets not confirmed).\n  entry.ts:2 — entry\nPath 1\n  ↳ Queue::flushAll [root: no caller found] [queue.ts:3]"
    );
    assert_eq!(
        to("sink"),
        "1 path · roots: 1 function with no caller found\nIncomplete: 1 call site named `flushAll` in the analyzed TypeScript code could not be resolved; additional callers may be missing.\nPath 1\n  ↳ Queue::flushAll [root: no caller found] [queue.ts:3]\n    ↳ sink [queue.ts:1]"
    );
}

#[test]
fn callgraph_replies_name_source_files_the_graph_never_parsed() {
    use crate::protocol::Response;

    let large = "// more lines\n".repeat(330_000);
    let (_temp, view) = fixture(&[
        ("lib.ts", "function target() {}\n"),
        ("a.ts", &large),
        ("b.js", &large),
        ("c.tsx", &large),
        ("d.ts", &large),
        ("e.rs", &large),
    ]);
    let callers = callers_result(&view.callgraph(), Path::new("lib.ts"), "target", 1, false);
    let mut reply = Response::success("cg", serde_json::to_value(callers.unwrap()).unwrap());
    coverage::disclose(&mut reply, &view, &[Path::new("lib.ts")], |_| true);
    assert_eq!(reply.data["complete"], false);
    assert_eq!(
        crate::subc_format::format_callgraph("callers", &reply.data, false),
        "Incomplete: skipped 4 file(s)\n  a.ts: over the 4 MiB size limit\n  b.js: over the 4 MiB size limit\n  c.tsx: over the 4 MiB size limit\n  and 1 more\n0 callers · 0 file groups"
    );
}

#[test]
fn impact_shows_the_parameters_of_a_declaration_over_several_lines() {
    let (_temp, view) = fixture(&[(
        "lib.ts",
        "function sink(v: number) {}\nfunction middle(\n  first: number, second: number\n) { sink(first); }\n",
    )]);
    let text = impact(&view, "lib.ts", "sink", false);
    assert!(text.contains("  params: first, second"), "{text}");
}
