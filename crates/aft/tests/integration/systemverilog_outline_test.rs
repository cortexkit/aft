use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::helpers::{wait_for_published_call_graph, AftProcess};

mod ast_grep;
mod syntax;

fn offline_aft(root: &Path, storage: &Path) -> AftProcess {
    offline_aft_with_callgraph(root, storage, true)
}

fn offline_aft_with_callgraph(root: &Path, storage: &Path, callgraph: bool) -> AftProcess {
    offline_aft_with_env(root, storage, callgraph, &[])
}

fn offline_aft_with_env(
    root: &Path,
    storage: &Path,
    callgraph: bool,
    extra_env: &[(&str, &std::ffi::OsStr)],
) -> AftProcess {
    let transport = storage.join("missing-downloads");
    let mut env = vec![
        ("AFT_TEST_GRAMMAR_STORAGE", storage.as_os_str()),
        ("AFT_TEST_GRAMMAR_TRANSPORT_DIR", transport.as_os_str()),
    ];
    env.extend_from_slice(extra_env);
    let mut aft = AftProcess::spawn_with_env(&env);
    let config = aft.send(&json!({
        "id":"configure", "command":"configure", "harness":"opencode",
        "project_root":root, "storage_dir":storage,
        "config":[{"tier":"user","source":storage.join("aft.jsonc"),
            "doc":json!({"storage":{"cache_dir":null},"indexes":{"semantic":false,"callgraph":callgraph}}).to_string()}],
    }).to_string());
    assert_eq!(config["success"], true, "{config:#}");
    aft
}

fn install_systemverilog_fixture(storage: &Path) {
    let artifact = std::env::var_os("AFT_TEST_SYSTEMVERILOG_WASM").expect("path to test artifact");
    let entry = aft::grammar::manifest("systemverilog").unwrap();
    let cache = storage.join("grammars");
    fs::create_dir(&cache).unwrap();
    fs::copy(artifact, cache.join(format!("{}.wasm", entry.sha256))).unwrap();
}

fn request(aft: &mut AftProcess, name: &str, arguments: Value, retry: bool) -> Value {
    let deadline = Instant::now() + Duration::from_secs(45);
    for id in 0.. {
        let reply = aft.send(
            &json!({"id":id.to_string(), "command":"tool_call", "name":name, "arguments":arguments})
                .to_string(),
        );
        let waiting = grammar_gap(&reply).is_some() || reply["code"] == "callgraph_building";
        if !retry || !waiting || Instant::now() >= deadline {
            return reply;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    unreachable!()
}

fn grammar_gap(reply: &Value) -> Option<&Value> {
    if reply["code"] == "grammar_unavailable" {
        return Some(reply);
    }
    reply["gaps"]
        .as_array()?
        .iter()
        .find(|gap| gap["code"] == "grammar_unavailable")
}

fn refusal(reply: &Value) -> &Value {
    // Zoom's public batch envelope remains successful; each target owns its
    // terminal failure. Outline returns the failure directly.
    let response = reply["targets"]
        .as_array()
        .and_then(|targets| targets.first())
        .map(|target| &target["response"])
        .unwrap_or(reply);
    assert_eq!(response["success"], false, "{reply:#}");
    response
}

#[test]
fn systemverilog_reading_reports_unavailable_grammar() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let source = root.path().join("example.sv");
    fs::write(&source, "module example; endmodule\n").unwrap();
    let mut aft = offline_aft(root.path(), storage.path());
    for (tool, args) in [
        ("outline", json!({"target":source})),
        (
            "zoom",
            json!({"batch":[{"target":source,"symbols":"example"}]}),
        ),
    ] {
        let reply = request(&mut aft, tool, args, false);
        let gap = grammar_gap(&reply).unwrap_or_else(|| panic!("{reply:#}"));
        assert!(
            gap.to_string().contains("SystemVerilog grammar"),
            "{reply:#}"
        );
        assert!(
            reply["success"] == false || reply["complete"] == false,
            "{reply:#}"
        );
    }
    // For ambiguous extensions, report inability to check rather than ruling
    // out SystemVerilog.
    let ambiguous = root.path().join("example.v");
    fs::write(&ambiguous, "module example; endmodule\n").unwrap();
    let reply = request(&mut aft, "outline", json!({"target":ambiguous}), false);
    assert!(grammar_gap(&reply).is_some(), "{reply:#}");
}

#[test]
fn systemverilog_inspect_todos_ignore_unconfirmed_files_until_grammar_is_ready() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    for (name, source) in [
        ("proof.v", "(* TODO not HDL *) Theorem t : True."),
        ("header.vh", "// TODO unconfirmed HDL"),
        ("design.sv", "module design; // TODO skipped HDL\nendmodule"),
        ("header.svh", "// TODO skipped HDL header"),
        ("regular.rs", "// TODO counted Rust marker\n"),
    ] {
        fs::write(root.path().join(name), source).unwrap();
    }
    let mut aft = offline_aft(root.path(), storage.path());
    let deadline = Instant::now() + Duration::from_secs(45);
    let reply = loop {
        let reply = request(&mut aft, "inspect", json!({"sections":["todos"]}), false);
        assert_eq!(reply["success"], true, "{reply:#}");
        if reply["summary"]["todos"]["count"].is_u64() {
            break reply;
        }
        assert!(Instant::now() < deadline, "{reply:#}");
        std::thread::sleep(Duration::from_millis(100));
    };
    let todos = &reply["summary"]["todos"];
    assert_eq!(todos["count"], 1, "{reply:#}");
    assert_eq!(todos["complete"], false, "{reply:#}");
    let mut skipped: Vec<_> = todos["skipped_files"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|gap| gap["file"].as_str())
        .collect();
    skipped.sort_unstable();
    assert_eq!(skipped, ["design.sv", "header.svh"], "{reply:#}");
}

#[test]
fn systemverilog_oversized_sources_are_refused_before_grammar_loading() {
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let limit = 4 * 1024 * 1024;
    assert_eq!(limit, aft::parser::downloaded::MAX_SOURCE_BYTES);
    let mut aft = offline_aft(root.path(), storage.path());
    let boundary = root.path().join("boundary.sv");
    fs::File::create(&boundary)
        .unwrap()
        .set_len(limit as u64)
        .unwrap();
    let reply = request(&mut aft, "outline", json!({"target":boundary}), false);
    assert!(grammar_gap(&reply).is_some(), "{reply:#}");
    // The byte ceiling is separate from the grammar's parsing deadline.
    assert_eq!(aft::parser::read_source(&boundary).unwrap().len(), limit);
    fs::remove_file(boundary).unwrap();
    for extension in ["sv", "svh", "v", "vh"] {
        let source = root.path().join(format!("oversized.{extension}"));
        fs::File::create(&source)
            .unwrap()
            .set_len((limit + 1) as u64)
            .unwrap();
        for (tool, arguments) in [
            ("outline", json!({"target":source})),
            (
                "zoom",
                json!({"batch":[{"target":source,"symbols":"oversized"}]}),
            ),
        ] {
            let start = Instant::now();
            let reply = request(&mut aft, tool, arguments, false);
            let error = refusal(&reply);
            assert_eq!(error["limit_bytes"], limit, "{reply:#}");
            assert!(reply.to_string().contains("file_too_large"), "{reply:#}");
            assert!(
                !reply.to_string().contains("grammar_unavailable"),
                "{reply:#}"
            );
            assert!(start.elapsed() < Duration::from_secs(5), "{reply:#}");
        }
    }
    let oversized = root.path().join("oversized.sv");
    for args in [
        json!({"target":[oversized]}),
        json!({"target":root.path()}),
        json!({"target":root.path(), "files":true}),
    ] {
        let reply = request(&mut aft, "outline", args, false);
        assert_eq!(reply["complete"], false, "{reply:#}");
        assert!(
            reply["skipped_files"]
                .as_array()
                .unwrap()
                .iter()
                .any(|item| {
                    item["file"]
                        .as_str()
                        .is_some_and(|path| path.ends_with("oversized.sv"))
                        && item["reason"] == "file_too_large (over 4 MiB)"
                }),
            "{reply:#}"
        );
        assert!(
            reply["text"].as_str().unwrap().contains("over 4 MiB"),
            "{reply:#}"
        );
        assert!(grammar_gap(&reply).is_none(), "{reply:#}");
    }
}

fn systemverilog_storage() -> tempfile::TempDir {
    let storage = tempfile::tempdir().unwrap();
    install_systemverilog_fixture(storage.path());
    storage
}

#[test]
#[ignore = "requires AFT_TEST_SYSTEMVERILOG_WASM pointing to the built or published artifact"]
fn systemverilog_callgraph_reports_missing_extraction() {
    let root = tempfile::tempdir().unwrap();
    let storage = systemverilog_storage();
    let path = root.path().join("example.sv");
    fs::write(
        &path,
        "package example;\nfunction int increment(input int value);\nreturn value + 1;\nendfunction\nfunction int run();\nreturn increment(10);\nendfunction\nendpackage\n",
    )
    .unwrap();
    let mut aft = offline_aft(root.path(), storage.path());
    // Wait for the cold build to load the cached grammar and publish the graph.
    // A callgraph request waiting on the build can exhaust its filesystem
    // deadline before it checks whether the endpoint is readable.
    wait_for_published_call_graph(&mut aft, &path, "example::increment");
    for op in [
        "callers",
        "impact",
        "trace_to",
        "call_tree",
        "trace_to_symbol",
    ] {
        let reply = request(
            &mut aft,
            "callgraph",
            json!({"op":op, "path":path, "symbol":"example::increment", "toSymbol":"example::run"}),
            true,
        );
        assert_eq!(reply["success"], false, "{reply:#}");
        assert_eq!(
            reply["code"], "call_extraction_unsupported",
            "{op}: {reply:#}"
        );
        assert_eq!(reply["complete"], false, "{reply:#}");
        assert_eq!(reply["language"], "systemverilog", "{reply:#}");
        assert!(reply.get("total_callers").is_none(), "{reply:#}");
        assert!(reply["text"].as_str().unwrap().contains(
            "AFT doesn't extract calls from SystemVerilog files, so their callers are unknown, not zero."
        ), "{reply:#}");
    }
}

#[test]
#[ignore = "requires AFT_TEST_SYSTEMVERILOG_WASM pointing to the built or published artifact"]
fn systemverilog_cached_grammar_outlines_and_zooms_the_design_offline() {
    let root = tempfile::tempdir().unwrap();
    let storage = systemverilog_storage();
    let fixtures = super::test_helpers::manifest_dir().join("tests/fixtures/systemverilog");
    for file in fs::read_dir(fixtures).unwrap() {
        let file = file.unwrap();
        fs::copy(file.path(), root.path().join(file.file_name())).unwrap();
    }
    for (file, text) in [
        (
            "proof.v",
            "Theorem identity : forall P : Prop, P -> P. Proof. intros P H. exact H. Qed.\n",
        ),
        (
            "v_source.v",
            "module main\nfn main() { println('hello') }\n",
        ),
        ("macros.vh", "`define WIDTH 8\n"),
        ("comment.v", "// module fake; endmodule\n"),
        (
            "mixed.v",
            "module real_module; endmodule\nTheorem identity : True.\n",
        ),
    ] {
        fs::write(root.path().join(file), text).unwrap();
    }
    // Check all advertised extensions without treating them as built-in languages.
    for extension in ["svh", "v", "vh"] {
        fs::write(
            root.path().join(format!("example.{extension}")),
            "module example; endmodule\n",
        )
        .unwrap();
    }
    let mut aft = offline_aft(root.path(), storage.path());
    for file in ["proof.v", "v_source.v", "macros.vh", "comment.v", "mixed.v"] {
        for (tool, args) in [
            ("outline", json!({"target":root.path().join(file)})),
            (
                "zoom",
                json!({"batch":[{"target":root.path().join(file),"symbols":"fake"}]}),
            ),
        ] {
            let reply = request(&mut aft, tool, args, true);
            refusal(&reply);
            assert!(
                reply.to_string().contains("unsupported file type"),
                "{reply:#}"
            );
        }
    }
    for (file, expected) in [
        (
            "types_pkg.sv",
            &[
                "package types_pkg",
                "data_t;",
                "function automatic data_t increment",
                "task automatic report",
            ][..],
        ),
        ("stream_if.sv", &["interface stream_if"][..]),
        ("register_slice.sv", &["module register_slice"][..]),
        ("top.sv", &["module top"][..]),
        ("example.svh", &["module example"][..]),
        ("example.v", &["module example"][..]),
        ("example.vh", &["module example"][..]),
    ] {
        let result = request(
            &mut aft,
            "outline",
            json!({"target":root.path().join(file)}),
            true,
        );
        assert_eq!(result["success"], true, "{result:#}");
        let text = result["text"].as_str().unwrap();
        for item in expected {
            assert!(text.lines().any(|line| line.contains(item)), "{text}");
        }
    }
    let listing = request(
        &mut aft,
        "outline",
        json!({"target":root.path(), "files":true}),
        true,
    );
    assert_eq!(listing["complete"], true, "{listing:#}");
    let rows = listing["files"].as_array().unwrap();
    let row = |file: &str| rows.iter().find(|item| item["path"] == file).unwrap();
    for file in ["proof.v", "v_source.v", "macros.vh", "comment.v", "mixed.v"] {
        assert_eq!(row(file)["language"], "unknown", "{listing:#}");
        assert_eq!(row(file)["symbols"], 0, "{listing:#}");
    }
    for file in ["example.v", "example.vh"] {
        assert_eq!(row(file)["language"], "systemverilog", "{listing:#}");
        assert_eq!(row(file)["symbols"], 1, "{listing:#}");
    }

    let broken = root.path().join("broken.v");
    fs::write(&broken, "module broken; wire a; assign a = ; endmodule\n").unwrap();
    let outline = request(&mut aft, "outline", json!({"target":broken}), false);
    assert_eq!(outline["success"], true, "{outline:#}");
    assert!(
        outline["text"].as_str().unwrap().contains("module broken"),
        "{outline:#}"
    );
    drop(aft);
    // The new process has no in-memory grammar and its transport cannot fetch it.
    let mut aft = offline_aft(root.path(), storage.path());
    let reply = request(
        &mut aft,
        "zoom",
        json!({
            "batch":[{"target":root.path().join("types_pkg.sv"),"symbols":"types_pkg::increment"}],
            "contextLines":1,
        }),
        true,
    );
    assert_eq!(reply["success"], true, "{reply:#}");
    let text = reply["text"].as_str().unwrap();
    assert!(text.contains("return value + 1'b1;"), "{text}");
    assert!(!text.contains("$display"), "{text}");

    let methods = root.path().join("methods.sv");
    fs::write(&methods, "package p;\nclass C;\nstatic function int run(); return 1; endfunction\nendclass\nclass D;\nstatic function int run(); return 2; endfunction\nendclass\nendpackage\n").unwrap();
    let zoom_args =
        |name: &str| json!({"batch":[{"target":methods,"symbols":name}],"contextLines":1});
    let menu = request(&mut aft, "zoom", zoom_args("run"), false);
    let selectors: Vec<_> = menu["text"]
        .as_str()
        .unwrap()
        .lines()
        .filter_map(|line| {
            line.split_once("- `")?
                .1
                .split_once('`')
                .map(|(selector, _)| selector)
        })
        .collect();
    assert_eq!(selectors, ["p::C::run", "p::D::run"]);
    for (selector, expected) in selectors.into_iter().zip(["return 1;", "return 2;"]) {
        let body = request(&mut aft, "zoom", zoom_args(selector), false);
        assert_eq!(body["success"], true, "{body:#}");
        assert!(
            body["text"].as_str().unwrap().contains(expected),
            "{body:#}"
        );
    }

    let typedef = root.path().join("typedef.sv");
    fs::write(
        &typedef,
        "package p; typedef struct packed { logic first; logic second; } pair_t; endpackage\n",
    )
    .unwrap();
    let reply = request(&mut aft, "outline", json!({"target": typedef}), false);
    assert_eq!(reply["success"], true, "{reply:#}");
    let text = reply["text"].as_str().unwrap();
    assert!(
        text.contains("typedef struct packed { logic first; logic second; } pair_t;"),
        "{text}"
    );

    let declarations = root.path().join("declarations.sv");
    fs::write(
        &declarations,
        "module params #(parameter string URL = \"https://example.test\", // comment\n\
         parameter int WIDTH = 8) (); endmodule\n\
         interface class Contract; pure virtual function int value(); endclass\n",
    )
    .unwrap();
    let reply = request(&mut aft, "outline", json!({"target":declarations}), false);
    let text = reply["text"].as_str().unwrap();
    assert!(
        text.contains("\"https://example.test\", parameter int WIDTH = 8"),
        "{text}"
    );
    assert!(text.contains("Contract::value"), "{text}");
    let reply = request(
        &mut aft,
        "zoom",
        json!({"batch":[{"target":declarations,"symbols":"Contract::value"}]}),
        false,
    );
    assert_eq!(
        reply["targets"][0]["response"]["kind"], "method",
        "{reply:#}"
    );
}

#[test]
#[ignore = "requires AFT_TEST_SYSTEMVERILOG_WASM pointing to the published artifact"]
fn systemverilog_files_mode_parses_only_rendered_rows_and_names_budget_gaps() {
    let root = tempfile::tempdir().unwrap();
    let storage = systemverilog_storage();
    for (name, source) in [
        ("visible.v", "module visible; endmodule\n"),
        ("header.svh", "module header; endmodule\n"),
        ("plain.rs", "fn plain() {}\n"),
    ] {
        fs::write(root.path().join(name), source).unwrap();
    }
    fs::write(
        root.path().join("invalid.rs"),
        b"fn invalid() {\n //\xff\n}\n",
    )
    .unwrap();
    let hidden = root.path().join("data");
    fs::create_dir(&hidden).unwrap();
    // A data-heavy folder is rolled up. Its large hardware description language
    // (HDL) files still count as files and lines, but have no rendered rows that
    // would need a parse.
    for index in 0..18 {
        fs::write(hidden.join(format!("data-{index}.txt")), "notes\n").unwrap();
    }
    let padding = "x".repeat(512 * 1024);
    for name in ["hidden.v", "hidden.sv"] {
        fs::write(
            hidden.join(name),
            format!("/*{padding}*/\nmodule hidden; endmodule\n"),
        )
        .unwrap();
    }
    let arguments = json!({"target":root.path(), "files":true});
    let mut aft = offline_aft(root.path(), storage.path());
    let warm_grammar = |aft: &mut AftProcess| {
        // A single-file outline can load the grammar before the folder's
        // shared row budget starts. Cold-load speed is not under test here.
        let warm = request(
            aft,
            "outline",
            json!({"target":root.path().join("visible.v")}),
            true,
        );
        assert_eq!(warm["success"], true, "{warm:#}");
    };
    warm_grammar(&mut aft);
    let reply = request(&mut aft, "outline", arguments.clone(), false);
    assert_eq!(reply["complete"], true, "{reply:#}");
    assert_eq!(reply["rollup_count"], 1, "{reply:#}");
    let text = reply["text"].as_str().unwrap();
    assert!(
        text.contains("data/") && !text.contains("hidden.v"),
        "{text}"
    );
    let row = |file: &str| outline_file_row(&reply, file);
    assert_eq!(row("visible.v")["language"], "systemverilog");
    assert_eq!(row("visible.v")["symbols"], 1);
    assert_eq!(row("header.svh")["symbols"], 1);
    assert_eq!(row("invalid.rs")["symbols"], 0);
    for file in ["data/hidden.v", "data/hidden.sv"] {
        assert_eq!(row(file)["lines"], 2);
        assert!(row(file)["symbols"].is_null(), "{reply:#}");
    }
    assert_eq!(row("data/hidden.v")["language"], "unknown");
    drop(aft);

    let mut aft = offline_aft_with_env(
        root.path(),
        storage.path(),
        true,
        &[(
            "AFT_TEST_OUTLINE_HDL_ROW_TIMEOUT",
            std::ffi::OsStr::new("header.svh"),
        )],
    );
    warm_grammar(&mut aft);
    let partial = request(&mut aft, "outline", arguments.clone(), false);
    assert_eq!(partial["success"], true, "{partial:#}");
    assert_eq!(partial["complete"], false, "{partial:#}");
    assert_eq!(
        partial["skipped_files"],
        json!([{"file":"header.svh", "reason":"analysis did not finish"}]),
        "{partial:#}"
    );
    assert!(outline_file_row(&partial, "header.svh")["symbols"].is_null());
    assert_eq!(outline_file_row(&partial, "invalid.rs")["symbols"], 0);
    assert_eq!(outline_file_row(&partial, "plain.rs")["symbols"], 1);
    assert_eq!(outline_file_row(&partial, "visible.v")["symbols"], 1);
    drop(aft);

    let mut aft = offline_aft_with_env(
        root.path(),
        storage.path(),
        true,
        &[("AFT_TEST_OUTLINE_HDL_BUDGET_MS", std::ffi::OsStr::new("0"))],
    );
    let partial = request(&mut aft, "outline", arguments, false);
    assert_eq!(partial["success"], true, "{partial:#}");
    assert_eq!(partial["complete"], false, "{partial:#}");
    let mut gaps = partial["skipped_files"].as_array().unwrap().clone();
    gaps.sort_by_key(|gap| gap["file"].as_str().unwrap().to_string());
    assert_eq!(
        Value::Array(gaps),
        json!([
            {"file":"header.svh", "reason":"analysis did not finish"},
            {"file":"visible.v", "reason":"analysis did not finish"},
        ]),
        "{partial:#}"
    );
    assert_eq!(outline_file_row(&partial, "plain.rs")["symbols"], 1);
    assert!(outline_file_row(&partial, "visible.v")["symbols"].is_null());
}

fn outline_file_row<'a>(reply: &'a Value, file: &str) -> &'a Value {
    reply["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["path"] == file)
        .unwrap_or_else(|| panic!("missing {file}: {reply:#}"))
}

#[test]
#[ignore = "requires AFT_TEST_SYSTEMVERILOG_WASM pointing to the published artifact"]
fn systemverilog_detection_reuses_the_index_tree_and_names_actual_timeouts() {
    use aft::parser::{downloaded, LangId};
    let storage = tempfile::tempdir().unwrap();
    let registry = aft::grammar::registry("systemverilog").unwrap();
    registry.set_storage_root(storage.path().into());
    let metrics_root = tempfile::tempdir().unwrap();
    let metrics = systemverilog_metrics_scan(
        metrics_root.path(),
        &[
            ("metrics_design.v", "module metrics_design; endmodule\n"),
            ("metrics_header.vh", "module metrics_header; endmodule\n"),
            ("proof.v", "Theorem identity : True.\n"),
        ],
    );
    assert!(registry.stored().is_err());
    let attempts = registry.request_count();
    let check =
        aft::edit::check_edited_source_syntax(Path::new("missing.sv"), "module m; endmodule");
    assert_eq!(check.valid, None);
    assert_eq!(check.skipped_reason, Some("grammar_unavailable"));
    assert_eq!(
        registry.request_count(),
        attempts,
        "an edit must not request the grammar"
    );
    let before = metrics();
    assert_eq!(before["complete"], false, "{before:#}");
    assert_eq!(before["files"], 0, "{before:#}");
    assert_eq!(before["by_language"], json!({}), "{before:#}");
    assert_eq!(
        before["skipped_files"],
        json!([
            {"file":"metrics_design.v", "reason":"analysis did not finish"},
            {"file":"metrics_header.vh", "reason":"analysis did not finish"},
            {"file":"proof.v", "reason":"analysis did not finish"},
        ]),
        "{before:#}"
    );
    install_systemverilog_fixture(storage.path());
    registry.stored().unwrap();
    // Same process, same memo, and no edits to the scanned files.
    let after = metrics();
    assert_eq!(
        after["by_language"]["systemverilog"]["file_count"], 2,
        "{after:#}"
    );
    assert_eq!(
        after["by_language"]["unknown"]["file_count"], 1,
        "{after:#}"
    );
    assert!(after["skipped_files"].is_null(), "{after:#}");
    assert_eq!(after["symbols_complete"], true, "{after:#}");
    assert_systemverilog_metrics_timeout_is_partial();
    assert_systemverilog_dense_tree_is_reused();
    assert_systemverilog_rebuild_reuses_stored_record();
    for (path, source, expected) in [
        (
            "actual.v",
            "module actual; endmodule",
            Some("systemverilog"),
        ),
        (
            "proof.v",
            "Theorem identity : True. Proof. exact I. Qed.",
            None,
        ),
        (
            "v_source.v",
            "module main\nfn main() { println('hello') }",
            None,
        ),
        ("macro.vh", "`define WIDTH 8\n", None),
        ("macro.svh", "`define WIDTH 8\n", Some("systemverilog")),
        ("partial.sv", "module partial;", Some("systemverilog")),
    ] {
        let classified = aft::data_layer::content::language_for(path, source.as_bytes());
        assert_eq!(classified.as_deref(), expected, "{path}: {classified:?}");
    }
    let broken = "module broken; wire a; assign a = ; endmodule";
    assert_eq!(
        aft::data_layer::content::language_for("broken.v", broken.as_bytes()).as_deref(),
        Some("systemverilog")
    );
    assert!(downloaded::cached_hdl_tree(broken)
        .unwrap()
        .root_node()
        .has_error());
    let source = "module reuse_tree; function int f(); return 1; endfunction endmodule";
    assert_eq!(
        aft::data_layer::content::language_for("reuse.v", source.as_bytes()).as_deref(),
        Some("systemverilog")
    );
    let detected = downloaded::cached_hdl_tree(source).unwrap();
    // Interleave another file to catch regressions to a one-entry tree cache.
    assert!(
        downloaded::confirm_hdl_source(Path::new("other.v"), "module other; endmodule").unwrap()
    );
    let indexed =
        aft::callgraph_store::join::single_walk::parse_source(source, LangId::SystemVerilog)
            .unwrap();
    assert_eq!(
        detected.root_node().named_child(0).unwrap().id(),
        indexed.root_node().named_child(0).unwrap().id(),
        "index extraction must reuse the detection tree"
    );
    let design = tempfile::tempdir().unwrap();
    fs::write(
        design.path().join("valid.v"),
        "module valid; // TODO HDL\nendmodule",
    )
    .unwrap();
    fs::write(
        design.path().join("proof.v"),
        "Theorem identity : True. Proof. exact I. Qed.",
    )
    .unwrap();
    fs::write(
        design.path().join("macro.vh"),
        "`define WIDTH 8\n// TODO not HDL\n",
    )
    .unwrap();
    let indexed = aft::data_layer::trace_measure::build_for_test(design.path(), 2).unwrap();
    assert!(indexed.resolved.contains_key("valid.v"));
    assert!(!indexed.resolved.contains_key("proof.v"));
    assert!(!indexed.resolved.contains_key("macro.vh"));
    assert_eq!(
        indexed.records.len(),
        1,
        "only valid.v gets a content record"
    );
    let record = indexed.records.values().next().unwrap();
    assert_eq!(record.language, "systemverilog");
    assert_eq!(record.todos.as_ref().unwrap().language, "systemverilog");
    downloaded::check_source_size(
        Path::new("boundary.sv"),
        downloaded::MAX_SOURCE_BYTES as u64,
    )
    .unwrap();
    let source = "module deadline_test;\n".to_owned() + &"wire a;\n".repeat(10000) + "endmodule\n";
    let error = downloaded::with_hdl_parse_deadline_for_test(Duration::from_millis(1), || {
        aft::parser::parse_source_with_cached_parser(
            Path::new("deadline.sv"),
            &source,
            LangId::SystemVerilog,
        )
    })
    .unwrap_err();
    assert_eq!(error.code(), "grammar_parse_timeout");
    assert_eq!(error.to_error_json()["language"], "systemverilog");
    assert!(
        error.to_string().contains("SystemVerilog parsing exceeded"),
        "{error}"
    );
    assert!(!error.to_string().contains("Luau"));
    let check = downloaded::with_hdl_parse_deadline_for_test(Duration::ZERO, || {
        aft::edit::check_edited_source_syntax(Path::new("edit-deadline.sv"), "module m; endmodule")
    });
    assert_eq!(check.valid, None);
    assert_eq!(check.skipped_reason, Some("grammar_parse_timeout"));
    let recovered = aft::parser::parse_source_with_cached_parser(
        Path::new("retry.sv"),
        "module retry; endmodule",
        LangId::SystemVerilog,
    )
    .unwrap();
    assert!(!recovered.root_node().has_error());
    // The grammar registry is process-wide and cannot be unloaded, so this
    // test is the only in-process test that loads it; the reserved-word
    // regression runs here instead of in a test whose order could load the
    // grammar before the empty-registry assertion above.
    assert_reserved_keywords_are_not_identifiers();
}

/// SystemVerilog keywords are reserved words: in a lex state that expects an
/// identifier, Tree-sitter re-lexes `begin` as a keyword because the state's
/// reserved-word set (set id 1 or higher) lists it, and the declaration fails
/// to parse. Tree-sitter 0.26.7 copied only the first reserved-word set out of
/// a Wasm grammar's memory and then read the others past the end of that
/// allocation. The read usually found no match, so `begin` parsed as a
/// variable name, and on Windows ARM64 it sometimes reached unmapped memory
/// and ended the process with an access violation. The caller must have loaded
/// the SystemVerilog grammar into the process-wide registry.
fn assert_reserved_keywords_are_not_identifiers() {
    use aft::parser::{parse_source_with_cached_parser, LangId};
    aft::grammar::registry("systemverilog")
        .unwrap()
        .stored()
        .expect("the caller loads the SystemVerilog grammar first");
    let parse = |source: &str| {
        parse_source_with_cached_parser(Path::new("reserved.sv"), source, LangId::SystemVerilog)
            .unwrap()
    };
    for name in ["data_in", "value"] {
        let source = format!("module m; logic {name}; endmodule\n");
        let tree = parse(&source);
        assert!(
            !tree.root_node().has_error(),
            "{source}{}",
            tree.root_node().to_sexp()
        );
    }
    for keyword in ["begin", "end", "module", "assign", "always", "wire"] {
        let source = format!("module m; logic {keyword}; endmodule\n");
        let tree = parse(&source);
        assert!(
            tree.root_node().has_error(),
            "reserved word `{keyword}` parsed as an identifier: {}",
            tree.root_node().to_sexp()
        );
    }
}

fn systemverilog_metrics_scan(root: &Path, sources: &[(&str, &str)]) -> impl Fn() -> Value {
    use aft::inspect::scanners::metrics::run_metrics_scan;
    use aft::inspect::{InspectCategory, InspectJob, JobKey, JobScope};
    use std::sync::{Arc, RwLock};

    let scope_files = sources
        .iter()
        .map(|(name, source)| {
            let path = root.join(name);
            fs::write(&path, source).unwrap();
            path
        })
        .collect();
    let scope = JobScope::for_project(root.to_path_buf());
    let category = InspectCategory::Metrics;
    let job = InspectJob {
        job_id: 1,
        key: JobKey::for_category_scope(category, &scope),
        category,
        scope_files,
        project_root: root.to_path_buf(),
        inspect_dir: root.join("inspect"),
        config: Arc::new(aft::config::Config::default()),
        symbol_cache: Arc::new(RwLock::new(aft::parser::SymbolCache::new())),
        inspect_writer: true,
        callgraph_writer: true,
        callgraph_snapshot: None,
    };
    move || run_metrics_scan(&job).outcome.unwrap().aggregate
}

fn assert_systemverilog_metrics_timeout_is_partial() {
    use aft::parser::downloaded::with_hdl_parse_deadline_for_test;

    let root = tempfile::tempdir().unwrap();
    let metrics = systemverilog_metrics_scan(
        root.path(),
        &[("timeout.vh", "module metrics_timeout; endmodule\n")],
    );
    // Install the thread-local parse limit on the scanner's only worker.
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(1)
        .build()
        .unwrap();
    let partial = pool.install(|| with_hdl_parse_deadline_for_test(Duration::ZERO, &metrics));
    assert_eq!(partial["complete"], false, "{partial:#}");
    assert_eq!(partial["by_language"], json!({}), "{partial:#}");
    assert_eq!(
        partial["skipped_files"],
        json!([
            {"file":"timeout.vh", "reason":"analysis did not finish"}
        ]),
        "{partial:#}"
    );
    let retried = metrics();
    assert_eq!(
        retried["by_language"]["systemverilog"]["file_count"], 1,
        "{retried:#}"
    );
    assert!(retried["skipped_files"].is_null(), "{retried:#}");
}

fn assert_systemverilog_dense_tree_is_reused() {
    use aft::parser::downloaded::{
        cached_hdl_tree, count_hdl_parses_for_test, with_hdl_tree_retention_limit_for_test,
    };

    let source = "module dense;\nwire signal_a, signal_b, signal_c, signal_d;\nendmodule\n";
    // Exceed the cache's retention limit without making the fixture slow to parse.
    with_hdl_tree_retention_limit_for_test(source, 1024, || {
        let metrics_root = tempfile::tempdir().unwrap();
        let metrics = systemverilog_metrics_scan(metrics_root.path(), &[("dense.v", source)]);
        let (metrics, parses) = count_hdl_parses_for_test(source, metrics);
        assert_eq!(
            metrics["by_language"]["systemverilog"]["symbol_count"], 1,
            "{metrics:#}"
        );
        assert_eq!(
            parses, 1,
            "metrics must count symbols from the classification tree"
        );
        assert!(
            cached_hdl_tree(source).is_none(),
            "fixture tree must exceed the retention limit"
        );

        let index_root = tempfile::tempdir().unwrap();
        fs::write(index_root.path().join("dense.v"), source).unwrap();
        let (indexed, parses) = count_hdl_parses_for_test(source, || {
            aft::data_layer::trace_measure::build_for_test(index_root.path(), 2).unwrap()
        });
        assert!(indexed.resolved.contains_key("dense.v"));
        assert_eq!(
            parses, 1,
            "index extraction must reuse the classification tree"
        );
        assert!(cached_hdl_tree(source).is_none());
    });
}

fn assert_systemverilog_rebuild_reuses_stored_record() {
    use aft::data_layer::checkout::{Checkout, DataLayer};
    use aft::parser::downloaded::{
        cached_hdl_tree, count_hdl_parses_for_test, with_hdl_tree_retention_limit_for_test,
    };
    use aft_store::ids::{Digest128, FamilyId};
    use std::sync::Arc;

    let source = "module rebuild;\nwire signal_a, signal_b, signal_c, signal_d;\nendmodule\n";
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    fs::write(root.path().join("rebuild.v"), source).unwrap();
    let checkout = Checkout::bind(
        Arc::new(DataLayer::new(8 << 20, 2)),
        storage.path(),
        FamilyId::from_digest(Digest128::of(b"SystemVerilog rebuild")),
        root.path(),
    )
    .unwrap();
    with_hdl_tree_retention_limit_for_test(source, 1024, || {
        let (first, parses) = count_hdl_parses_for_test(source, || checkout.build().unwrap());
        assert!(!first.superseded);
        assert_eq!(first.parsed_files, 1, "{first:?}");
        assert_eq!(parses, 1, "the first build needs the classification tree");
        assert!(cached_hdl_tree(source).is_none());
        let (second, parses) = count_hdl_parses_for_test(source, || checkout.build().unwrap());
        assert!(!second.superseded);
        assert_eq!(second.stored_records, 1, "{second:?}");
        assert_eq!(parses, 0, "the unchanged file should not be parsed again");
    });
}
