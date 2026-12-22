//! Main-pinned, whole-response compatibility recording for non-Luau checkouts.
//!
//! Regeneration uses the same test-only constant-vector callback and command
//! handlers in both checkouts. Production code and serializers are unchanged.

use crate::config::{Config, IndexesConfig, SemanticBackend};
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};
use aft_engine::test_bridge::display_data::meaning::use_constant_vectors;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const MAIN: &str = "1c6563b4c965d48c92937d6675cdbca333f37811";

// Each normalized field is process-specific; no product field is omitted.
const TIMINGS: &[(&str, &str)] = &[
    ("duration_ms", "wall-clock command/job execution duration"),
    ("elapsed_ms", "wall-clock elapsed execution time"),
    ("scan_time_ms", "wall-clock source scan duration"),
    ("analysis_time_ms", "wall-clock analysis duration"),
    ("started_at_ms", "process-observed job start timestamp"),
    ("finished_at_ms", "process-observed job finish timestamp"),
    (
        "last_progress_at_ms",
        "process-observed fill progress timestamp",
    ),
    ("since_ms", "process-observed activity start timestamp"),
    ("search_ms", "wall-clock grep search duration"),
    ("tier2_last_run", "process-observed inspect scan timestamp"),
];

fn normalize_timings(value: &mut Value) {
    match value {
        Value::Object(fields) => {
            for (name, value) in fields {
                if TIMINGS.iter().any(|(field, _)| name == field) {
                    assert!(
                        value.is_number() || value.is_null(),
                        "unexpected timing field {name}: {value}"
                    );
                    if value.is_number() {
                        *value = json!(0);
                    }
                } else {
                    normalize_timings(value);
                }
            }
        }
        Value::Array(items) => {
            for value in items {
                normalize_timings(value);
            }
        }
        _ => (),
    }
}

fn recorded_response(base: &Path, response: Response) -> String {
    let raw = serde_json::to_string(&response).unwrap();
    let mut parsed: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(
        serde_json::to_string(&parsed).unwrap(),
        raw,
        "recording must preserve untouched bytes and key order"
    );
    normalize_timings(&mut parsed);
    if let Some(generation) = parsed.pointer_mut("/structuredContent/plan/snapshot_generation") {
        assert!(
            generation.is_string(),
            "expected a publication identity: {generation}"
        );
        *generation = json!("<publication-generation>");
    }
    // The temporary checkout/storage prefix differs between capture processes.
    serde_json::to_string(&parsed)
        .unwrap()
        .replace(base.to_str().unwrap(), "<fixture>")
}

fn request(command: &str, params: Value) -> RawRequest {
    RawRequest {
        id: "main-parity".into(),
        command: command.into(),
        lsp_hints: None,
        session_id: None,
        params,
    }
}

fn ask(ctx: &AppContext, command: &str, params: Value) -> Response {
    let req = request(command, params);
    match command {
        "outline" => crate::commands::outline::handle_outline(&req, ctx),
        "zoom" => crate::commands::zoom::handle_zoom(&req, ctx),
        "semantic_search" => crate::commands::semantic_search::handle_semantic_search(&req, ctx),
        "grep" => crate::commands::grep::handle_grep(&req, ctx),
        "inspect" => crate::commands::inspect::handle_inspect(&req, ctx),
        "callers" => crate::commands::callers::handle_callers(&req, ctx),
        "impact" => crate::commands::impact::handle_impact(&req, ctx),
        "call_tree" => crate::commands::call_tree::handle_call_tree(&req, ctx),
        "trace_to" => crate::commands::trace_to::handle_trace_to(&req, ctx),
        "trace_to_symbol" => crate::commands::trace_to_symbol::handle_trace_to_symbol(&req, ctx),
        "trace_data" => crate::commands::trace_data::handle_trace_data(&req, ctx),
        _ => panic!("unhandled capture command {command}"),
    }
}

fn settled<T>(mut read: impl FnMut() -> Option<T>, what: &str) -> T {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        if let Some(value) = read() {
            return value;
        }
        assert!(Instant::now() < deadline, "{what} did not settle");
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn write_fixture(path: &Path, bytes: impl AsRef<[u8]>) {
    let bytes = bytes.as_ref();
    if std::fs::read(path).ok().as_deref() != Some(bytes) {
        std::fs::write(path, bytes).unwrap();
    }
    // Grep sorts by mtime before path. Equal, fixed input times keep that
    // product ordering contract identical across independently built fixtures.
    let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_000);
    if std::fs::metadata(path).unwrap().modified().ok() != Some(modified) {
        filetime::set_file_mtime(path, filetime::FileTime::from_unix_time(1_000, 0)).unwrap();
    }
}

fn capture_case(
    base: &Path,
    invalid_utf8: bool,
    lines: &mut Vec<String>,
    raw_lines: &mut Vec<String>,
) {
    let name = if invalid_utf8 {
        "invalid-utf8"
    } else {
        "clean"
    };
    let directory = base.join(name);
    let root = directory.join("project");
    let storage = directory.join("storage");
    std::fs::create_dir_all(&root).unwrap();
    if !root.join(".git").exists() {
        let status = std::process::Command::new("git")
            .args(["init", "--quiet", "--initial-branch=parity", "--template="])
            .arg(&root)
            .status()
            .unwrap();
        assert!(status.success());
    }
    write_fixture(&root.join("a.ts"), "// TODO: parity marker\n/** Calculates a searchable input value. */\nexport function target(value: number) { return value + 1; }\nexport function origin(input: number) { const copied = input; return target(copied); }\n");
    write_fixture(&root.join("b.ts"), "import { target } from './a';\nexport function caller(input: number) { return target(input); }\n");
    write_fixture(
        &root.join("package.json"),
        "{\"name\":\"parity\",\"version\":\"1.0.0\",\"exports\":\"./b.ts\"}\n",
    );
    if invalid_utf8 {
        write_fixture(&root.join("b.rs"), b"pub fn broken() {\n //\xff\n}\n");
    }
    use_constant_vectors(root.clone());
    let mut config = Config {
        project_root: Some(root.clone()),
        storage_dir: Some(storage.clone()),
        cache_dir_opt_out: true,
        indexes: IndexesConfig {
            trigram: true,
            semantic: true,
            callgraph: true,
        },
        ..Config::default()
    };
    config.semantic.backend = SemanticBackend::OpenAiCompatible;
    config.semantic.model = "main-parity".into();
    config.semantic.base_url = Some("http://127.0.0.1:1".into());
    // Leave unset optional settings out: a user file may not hold null.
    let mut semantic = serde_json::to_value(&config.semantic).unwrap();
    semantic
        .as_object_mut()
        .unwrap()
        .retain(|_, value| !value.is_null());
    let document = json!({"indexes":config.indexes,"semantic":semantic,"inspect":{"categories":{"diagnostics":false}}}).to_string();
    let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
    ctx.set_canonical_cache_root(root.clone());
    crate::semantic_admission::note_opened("main-parity", &root);
    let configured = crate::commands::configure::handle_configure(
        &request(
            "configure",
            json!({
                "harness":"opencode", "project_root":root,"storage_dir":storage,
                "config":[{"tier":"user","source":directory.join("aft.jsonc"),"doc":document}]
            }),
        ),
        &ctx,
    );
    assert!(configured.success, "{:?}", configured.data);
    ctx.data_checkout()
        .unwrap()
        .wait_for_memory_profile_idle_for_test();
    let meaning = settled(
        || {
            crate::data_layer::meaning_query::DataSemantic::current(&ctx)
                .and_then(|data| data.serving().cloned())
                .filter(|meaning| meaning.coverage().pending.is_empty())
        },
        "constant-vector fill",
    );
    if invalid_utf8 {
        assert!(
            meaning
                .coverage()
                .files_failed
                .iter()
                .any(|(path, reason)| path == &root.join("b.rs")
                    && reason.to_lowercase().contains("utf-8")),
            "{:?}",
            meaning.coverage()
        );
    }
    settled(
        || {
            let response = ask(&ctx, "grep", json!({"pattern":"parity"}));
            (response.data["index"]["trigram"]["status"] == "ready").then_some(())
        },
        "trigram publication",
    );

    let a = root.join("a.ts");
    let b = root.join("b.ts");
    let requests = [
        ("outline-single", "outline", json!({"file":a})),
        (
            "outline-files",
            "outline",
            json!({"file":root,"files":true}),
        ),
        ("outline-directory", "outline", json!({"directory":root})),
        (
            "zoom",
            "zoom",
            json!({"file":a,"symbol":"target","include_callgraph":true}),
        ),
        (
            "zoom-batch",
            "zoom",
            json!({"targets":[{"file":a,"symbols":"target"},{"file":b,"symbols":"caller"}],"include_callgraph":true}),
        ),
        (
            "search-identifier",
            "semantic_search",
            json!({"query":"target","top_k":5}),
        ),
        (
            "search-meaning",
            "semantic_search",
            json!({"query":"searchable input value","top_k":5}),
        ),
        ("grep", "grep", json!({"pattern":"parity|TODO"})),
        (
            "inspect-todos",
            "inspect",
            json!({"scope":[root],"sections":["todos"]}),
        ),
        (
            "inspect-dead-code",
            "inspect",
            json!({"sections":["dead_code"]}),
        ),
        ("callers", "callers", json!({"file":a,"symbol":"target"})),
        ("impact", "impact", json!({"file":a,"symbol":"target"})),
        (
            "call-tree",
            "call_tree",
            json!({"file":b,"symbol":"caller"}),
        ),
        ("trace-to", "trace_to", json!({"file":a,"symbol":"target"})),
        (
            "trace-to-symbol",
            "trace_to_symbol",
            json!({"file":b,"symbol":"caller","toSymbol":"target","toPath":a}),
        ),
        (
            "trace-data",
            "trace_data",
            json!({"file":b,"symbol":"caller","expression":"input"}),
        ),
    ];
    for (label, command, params) in requests {
        let response = if command == "semantic_search" {
            let query = params["query"].as_str().unwrap().to_string();
            crate::commands::semantic_search::with_precomputed_query_vector(
                &query,
                vec![1.0, 0.0],
                || ask(&ctx, command, params),
            )
        } else if command == "inspect" {
            settled(
                || {
                    let response = ask(&ctx, command, params.clone());
                    (response.data["code"] != "inspect_not_fresh").then_some(response)
                },
                "inspect freshness",
            )
        } else {
            ask(&ctx, command, params)
        };
        assert!(response.success, "{name}/{label}: {:?}", response.data);
        raw_lines.push(format!(
            "{name}/{label}\t{}",
            serde_json::to_string(&response).unwrap()
        ));
        lines.push(format!(
            "{name}/{label}\t{}",
            recorded_response(base, response)
        ));
    }
}

#[test]
fn luau_s4_main_pinned_serialized_responses_match() {
    let temp = tempfile::tempdir().unwrap();
    let directory = std::env::var_os("AFT_MAIN_PARITY_FIXTURE")
        .map(PathBuf::from)
        .unwrap_or_else(|| temp.path().to_path_buf());
    std::fs::create_dir_all(&directory).unwrap();
    let base = std::fs::canonicalize(&directory).unwrap();
    let mut lines = vec![format!("# main_commit={MAIN}")];
    let mut raw_lines = vec![format!("# reference_main={MAIN}")];
    lines.push("# normalized fixture-root prefix: temporary source and storage paths".into());
    for (field, reason) in TIMINGS {
        lines.push(format!("# normalized {field}: {reason}"));
    }
    lines.push("# normalized /structuredContent/plan/snapshot_generation: per-process checkout and vector publication identity".into());
    capture_case(&base, false, &mut lines, &mut raw_lines);
    capture_case(&base, true, &mut lines, &mut raw_lines);
    if let Some(output) = std::env::var_os("AFT_MAIN_PARITY_RAW") {
        std::fs::write(output, raw_lines.join("\n") + "\n").unwrap();
    }
    let recording = lines.join("\n") + "\n";
    if let Some(output) = std::env::var_os("AFT_MAIN_PARITY_CAPTURE") {
        std::fs::write(output, recording).unwrap();
        return;
    }
    let path = crate::test_support::manifest_dir()
        .join("../aft/tests/fixtures/grammars/main-1c6563b4-responses.golden");
    let expected = std::fs::read_to_string(path).unwrap();
    assert!(expected.starts_with(&format!("# main_commit={MAIN}\n")));
    if let Some(output) = std::env::var_os("AFT_MAIN_PARITY_ACTUAL") {
        std::fs::write(output, &recording).unwrap();
    }
    let differences = compare_recordings(&expected, &recording);
    assert!(differences.is_empty(), "main-pinned response bytes differ in {differences:?}; do not rewrite the recording from the current checkout");
}

fn align_callback_counts_as_set(expected: &Value, actual: &mut Value) {
    const POINTER: &str = "/structuredContent/plan/callback_counts";
    const REASON: &str = "main's iteration order is nondeterministic";
    let Some(reference) = expected.pointer(POINTER) else {
        return;
    };
    let found = actual
        .pointer_mut(POINTER)
        .expect("callback_counts missing");
    let reference_fields = reference.as_object().unwrap();
    let found_fields = found.as_object().expect("callback_counts is not an object");
    assert_eq!(
        reference_fields.len(),
        found_fields.len(),
        "callback_counts keys differ: {REASON}"
    );
    for (name, count) in reference_fields {
        let actual_count = found_fields.get(name).expect("callback_counts key missing");
        assert!(count.is_u64() && actual_count.is_u64());
        assert_eq!(
            count.to_string(),
            actual_count.to_string(),
            "callback_counts values differ: {REASON}"
        );
    }
    // Only this map's key order is a set comparison. Every enclosing key,
    // result row and text byte, including grep order, remains strict.
    *found = reference.clone();
}

fn align_intended_deltas(name: &str, reference: &Value, found: &mut Value) {
    let todo_scope = match name {
        "clean/inspect-todos" => Some(3),
        "invalid-utf8/inspect-todos" => Some(4),
        _ => None,
    };
    if let Some(files) = todo_scope {
        let text = format!(
            concat!(
                "FRESH\n\nscope: 1 root, {} files\n\n",
                "TODOs: 1 (BUG 0, FIXME 0, HACK 0, TODO 1, XXX 0)\n",
                "  a.ts:1 TODO parity marker\n\n",
                "Not checked:\n- Diagnostics: off for this project.",
            ),
            files
        );
        align_inspect_text(name, reference, found, &text);
        // A scoped request that names its sections no longer lists the
        // cross-file checks it didn't ask for (#2219).
        let summary = found["summary"].as_object_mut().expect("inspect summary");
        for check in [
            "dead_code",
            "unused_exports",
            "duplicates",
            "cycles",
            "complexity",
        ] {
            let unasked = &reference["summary"][check];
            assert_eq!(unasked["not_computed"], json!(true), "{name}: {check}");
            assert!(
                summary.insert(check.into(), unasked.clone()).is_none(),
                "{name}: {check} was not requested"
            );
        }
        return;
    }

    // Inspect no longer counts the extra line at EOF (3dfbb334a8).
    const LOC: &str = "/summary/metrics/loc";
    let (pointer, before, after) = match name {
        "clean/inspect-dead-code" => (LOC, 10, 7),
        "invalid-utf8/inspect-dead-code" => (LOC, 14, 10),
        // Callers no longer scans an empty parse for invalid UTF-8 (fcf16967fe).
        "invalid-utf8/callers" => ("/scanned_files", 3, 2),
        _ => return,
    };
    assert_eq!(reference.pointer(pointer), Some(&json!(before)), "{name}");
    let actual = found
        .pointer_mut(pointer)
        .expect("expected field to compare");
    assert_eq!(*actual, json!(after), "{name}");
    *actual = json!(before);

    let symbols_complete = match name {
        "clean/inspect-dead-code" => true,
        "invalid-utf8/inspect-dead-code" => false,
        _ => return,
    };
    // The pinned recording predates reporting symbol-count completeness in
    // the metrics fields and gaps.
    let mut additions = json!({
        "symbols_complete": symbols_complete,
        "symbols_counted_files": 3,
    });
    if !symbols_complete {
        let mut gap = json!({
            "kind": "analysis_incomplete",
            "reason": "1 file skipped (analysis did not finish)",
        });
        additions["complete"] = json!(false);
        additions["gaps"] = json!([gap.clone()]);
        additions["skipped_files"] = json!([{"file": "b.rs", "reason": "analysis did not finish"}]);
        additions["skipped_files_count"] = json!(1);
        gap["categories"] = json!(["metrics"]);
        let gaps = found["gaps"].as_array_mut().expect("expected inspect gaps");
        assert_eq!(gaps.first(), Some(&gap), "{name}: metrics gap");
        gaps.remove(0);
    }
    let metrics = found["summary"]["metrics"]
        .as_object_mut()
        .expect("expected inspect metrics");
    let additions = additions.as_object().unwrap();
    for (key, value) in additions {
        assert!(
            reference["summary"]["metrics"].get(key).is_none(),
            "{name}: pinned metrics {key}"
        );
        assert_eq!(metrics.get(key), Some(value), "{name}: metrics {key}");
    }
    metrics.retain(|key, _| !additions.contains_key(key));

    // The pinned recording also predates the flag that marks a
    // JavaScript-and-TypeScript-only section in a project holding other
    // languages. Only the invalid-UTF-8 case adds such a file (b.rs).
    let flagged = remove_coverage_flags(found);
    let expected_flags = if symbols_complete {
        vec![]
    } else {
        vec![
            "/summary/unused_exports/includes_other_source_languages",
            "/summary/cycles/includes_other_source_languages",
        ]
    };
    assert_eq!(flagged, expected_flags, "{name}: language coverage flags");
    // The count line names the languages the check covers only when the
    // fixture also holds a file it doesn't cover (the invalid-UTF-8 case adds
    // a Rust file).
    let unused_exports = if symbols_complete {
        "Unused exports: 1:\n"
    } else {
        "Unused exports: 1 (JavaScript and TypeScript only)\n"
    };
    let findings = format!(
        concat!(
            "Duplicates: 0 duplicated lines (0.0% of 6 analyzed lines) across 0 files, 0 groups\n",
            "Complexity: 0 functions at 10 or more.\n",
            "Dead code: 1 (TypeScript 1):\n  a.ts::origin\n",
            "{unused_exports}  a.ts::origin\n",
            "TODOs: 1 (BUG 0, FIXME 0, HACK 0, TODO 1, XXX 0)\n\n",
            "Not checked:\n",
        ),
        unused_exports = unused_exports,
    );
    let (header, gaps) = if symbols_complete {
        ("FRESH", "")
    } else {
        (
            "PARTIAL: Complexity: 1 file couldn't be read. 2 more gaps at the end.",
            concat!(
                "- Complexity: 1 file couldn't be read: b.rs.\n",
                "- Duplicates: 1 file couldn't be read: b.rs.\n",
                "- Metrics: 1 file couldn't be read: b.rs.\n",
            ),
        )
    };
    let inspect_text = format!("{header}\n\n{findings}{gaps}- Diagnostics: off for this project.");
    align_inspect_text(name, reference, found, &inspect_text);
}

/// Removes every `includes_other_source_languages: true` from a reply and
/// returns the JSON pointers of the removed fields in traversal order.
fn remove_coverage_flags(value: &mut Value) -> Vec<String> {
    fn visit(value: &mut Value, pointer: &str, removed: &mut Vec<String>) {
        const FLAG: &str = "includes_other_source_languages";
        match value {
            Value::Object(map) => {
                if map.get(FLAG) == Some(&Value::Bool(true)) {
                    map.shift_remove(FLAG);
                    removed.push(format!("{pointer}/{FLAG}"));
                }
                for (key, value) in map {
                    let key = key.replace('~', "~0").replace('/', "~1");
                    visit(value, &format!("{pointer}/{key}"), removed);
                }
            }
            Value::Array(items) => {
                for (index, value) in items.iter_mut().enumerate() {
                    visit(value, &format!("{pointer}/{index}"), removed);
                }
            }
            _ => (),
        }
    }

    let mut removed = Vec::new();
    visit(value, "", &mut removed);
    removed
}

fn align_inspect_text(name: &str, reference: &Value, found: &mut Value, text: &str) {
    assert_eq!(found["text"].as_str(), Some(text), "{name}");
    // The rest still uses the pinned main
    // response, including the structured details and the order of its fields.
    found["text"] = reference["text"].clone();
}

fn compare_recordings(expected: &str, actual: &str) -> Vec<String> {
    assert_eq!(expected.lines().count(), actual.lines().count());
    expected
        .lines()
        .zip(actual.lines())
        .filter_map(|(expected, actual)| {
            if expected.starts_with('#') || actual.starts_with('#') {
                return (expected != actual).then(|| format!("header: {expected}"));
            }
            let (reference_name, reference_response) = expected.split_once('\t').unwrap();
            let (name, response) = actual.split_once('\t').unwrap();
            assert_eq!(name, reference_name);
            let reference: Value = serde_json::from_str(reference_response).unwrap();
            let mut found: Value = serde_json::from_str(response).unwrap();
            align_callback_counts_as_set(&reference, &mut found);
            align_intended_deltas(name, &reference, &mut found);
            (serde_json::to_string(&found).unwrap() != reference_response).then(|| name.to_string())
        })
        .collect()
}

#[test]
fn luau_s4_main_parity_preserves_grep_order_text_and_outer_key_order() {
    for (expected, actual) in [
        (
            "case\t{\"matches\":[1,2],\"text\":\"first then second\"}",
            "case\t{\"matches\":[2,1],\"text\":\"first then second\"}",
        ),
        (
            "case\t{\"text\":\"first then second\"}",
            "case\t{\"text\":\"second then first\"}",
        ),
        ("case\t{\"a\":1,\"b\":2}", "case\t{\"b\":2,\"a\":1}"),
    ] {
        assert_eq!(compare_recordings(expected, actual), vec!["case"]);
    }
}

#[test]
#[should_panic(expected = "callback_counts values differ")]
fn luau_s4_main_parity_rejects_changed_callback_counts() {
    let expected = json!({"structuredContent":{"plan":{"callback_counts":{"lexical":1}}}});
    let mut actual = json!({"structuredContent":{"plan":{"callback_counts":{"lexical":2}}}});
    align_callback_counts_as_set(&expected, &mut actual);
}

#[test]
#[should_panic(expected = "callback_counts keys differ")]
fn luau_s4_main_parity_rejects_missing_callback_keys() {
    let expected = json!({"structuredContent":{"plan":{"callback_counts":{"lexical":1}}}});
    let mut actual = json!({"structuredContent":{"plan":{"callback_counts":{}}}});
    align_callback_counts_as_set(&expected, &mut actual);
}
