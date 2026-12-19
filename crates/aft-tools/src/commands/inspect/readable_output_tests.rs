use aft_engine::test_bridge::search_misc::inspect::InspectManagerTest as _;

use super::fresh_payload_tests::{fresh_payloads_for_all_categories, header_response};
use super::*;

#[test]
fn external_rust_scope_pages_uncovered_gaps_in_text_and_reply_data() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    let external = temp.path().join("external");
    std::fs::create_dir(&project).unwrap();
    std::fs::create_dir(&external).unwrap();
    for index in 0..64 {
        std::fs::write(
            external.join(format!("external_{index:02}.rs")),
            "fn main() {}\n",
        )
        .unwrap();
    }
    let ctx = scoped_fixture_context(&project);
    assert_eq!(ctx.lsp().server_count(), 0);

    let mut request = scoped_fixture_request(&external, "diagnostics");
    for offset in [0, 1, 63] {
        request.params["offset"] = offset.into();
        let mut response = handle_inspect(&request, &ctx);
        assert!(response.success, "{response:?}");
        let sections = parse_sections(request.params.get("sections")).unwrap();
        set_inspect_completion(response.data.as_object_mut().unwrap(), &sections);
        let text = crate::subc_format::format_inspect_for_test(&response);
        let data = &response.data;
        let diagnostics = &data["summary"]["diagnostics"];
        let details = &data["details"];
        let path = details["diagnostics_uncovered_files"][0].as_str().unwrap();
        assert!(
            path.ends_with(&format!("external_{offset:02}.rs")),
            "{path}"
        );
        assert_eq!(
            details["diagnostics_uncovered_files"],
            serde_json::json!([path])
        );
        let envelope = &details["diagnostics_uncovered_files_list_envelope"];
        assert_eq!(
            envelope["total"],
            serde_json::json!({"kind": "exact", "value": 64})
        );
        assert_eq!(envelope["shown"], 1);
        assert_eq!(
            envelope["next_offset"],
            serde_json::json!((offset < 63).then_some(offset + 1))
        );
        assert_eq!(data["scope_files"], 64);
        assert_eq!(data["complete"], false);
        assert!(data["partial_reason"]
            .as_str()
            .unwrap()
            .contains("(64 files)"));
        assert_eq!(diagnostics["complete"], false);
        assert_eq!(diagnostics["uncovered_file_groups"][0]["files"], 64);
        for gaps in [&data["gaps"], &diagnostics["gaps"]] {
            let files: Vec<_> = gaps
                .as_array()
                .unwrap()
                .iter()
                .filter(|gap| gap["kind"] == "uncovered_file")
                .map(|gap| gap["file"].as_str().unwrap())
                .collect();
            assert_eq!(files, [path]);
        }
        assert!(text.contains("64 files;"), "{text}");
        assert!(
            text.contains(&format!("Affected files:\n  {path}")),
            "{text}"
        );
        assert_eq!(
            text.contains("shown 1 of 64 items (cap) · narrow: topK, scope, sections"),
            offset < 63,
            "{text}"
        );
        let wire = serde_json::to_string(&response).unwrap();
        assert!(
            !wire.contains("external_42.rs"),
            "off-page path escaped into the reply"
        );
        assert!(wire.len() < 3 * 1024 * 1024);
    }
}

#[test]
fn large_scoped_todo_section_keeps_the_wire_reply_bounded() {
    let project = tempfile::tempdir().unwrap();
    assert!(std::process::Command::new("git")
        .args(["init", "-q"])
        .arg(project.path())
        .status()
        .unwrap()
        .success());
    let src = project.path().join("src");
    std::fs::create_dir(&src).unwrap();
    for index in 0..64 {
        std::fs::write(
            src.join(format!("item_{index:02}.rs")),
            "// TODO: fixture\n",
        )
        .unwrap();
    }
    let ctx = scoped_fixture_context(project.path());
    aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
    // The wire limit applies to a completed scan, however long the worker takes.
    let wait = ctx
        .inspect_manager()
        .non_expiring_scanner_wait_for_test(InspectCategory::Todos);
    let response = handle_inspect(&scoped_fixture_request(&src, "todos"), &ctx);
    assert!(wait.worker_was_held(), "TODO scan did not reach the gate");
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["scope_files"], 64);
    assert_eq!(
        response.data["summary"]["diagnostics"]["status"],
        "not_requested"
    );
    assert_eq!(
        response.data["summary"]["todos"]["count"], 64,
        "{response:?}"
    );
    assert_eq!(
        response.data["details"]["todos"].as_array().unwrap().len(),
        1
    );
    let text = crate::subc_format::format_inspect_for_test(&response);
    assert!(
        text.contains("shown 1 of 64 items (cap) · narrow: topK, scope, sections"),
        "{text}"
    );
    let wire = serde_json::to_string(&response).unwrap();
    assert!(
        !wire.contains("item_42.rs"),
        "off-page path escaped into the reply"
    );
    assert!(wire.len() < 3 * 1024 * 1024);
}

fn scoped_fixture_context(project: &Path) -> AppContext {
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        Config {
            project_root: Some(project.to_path_buf()),
            ..Config::default()
        },
    );
    ctx.set_harness(crate::harness::Harness::Opencode);
    ctx
}

fn scoped_fixture_request(scope: &Path, sections: &str) -> RawRequest {
    serde_json::from_value(serde_json::json!({
        "id": "scoped-large-reply",
        "command": "inspect",
        "scope": scope,
        "sections": sections,
        "topK": 1,
    }))
    .unwrap()
}

fn failure(producer: &str, reason: &str, files: &[&str]) -> Value {
    serde_json::json!({"kind": "failed_producer", "producer": producer, "root": ".", "reason": reason, "affected_files": files})
}

fn diagnostics(items: Vec<Value>, gaps: Vec<Value>) -> Value {
    let mut payload = serde_json::json!({
        "items": items, "by_producer": {"bash": {"errors": 0, "warnings": 0, "info": 0, "hints": 0}}
    });
    for (count_key, severity) in [
        ("errors", "error"),
        ("warnings", "warning"),
        ("info", "information"),
        ("hints", "hint"),
    ] {
        payload[count_key] = if gaps.is_empty() {
            payload["items"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|item| item["severity"] == severity)
                .count()
                .into()
        } else {
            Value::Null
        };
    }
    if !gaps.is_empty() {
        payload["complete"] = false.into();
        for producer in gaps.iter().filter_map(|gap| gap["producer"].as_str()) {
            payload["by_producer"][producer] =
                serde_json::json!({"errors": null, "warnings": null, "info": null, "hints": null});
        }
        payload["gaps"] = gaps.into();
    }
    payload
}

#[test]
fn whole_repo_inspect_preview_orders_errors_and_warnings_before_findings_and_gaps() {
    let mut payloads = fresh_payloads_for_all_categories();
    let items = (1..=12).flat_map(|line| {
        ["warning", "error"].map(move |severity| serde_json::json!({
            "file": "web/main.ts", "line": line, "column": 2, "severity": severity,
            "message": format!("fixture {severity} {line}"), "source": "typescript", "complete": true,
        }))
    }).collect();
    let reason = "I/O error: rust_analyzer_capacity_exhausted: daemon-wide worker-policy rust-analyzer process cap=1 reached (current=1); retry after another worker analyzer stops";
    payloads.insert(
        InspectCategory::Diagnostics,
        diagnostics(
            items,
            vec![failure("rust", reason, &["src/main.rs", "src/lib.rs"])],
        ),
    );
    let response = header_response(&payloads, &Sections::summary_only());
    let text = response.data["text"].as_str().unwrap();
    let mut lines = text.lines();
    assert_eq!(
        lines.next(),
        Some("PARTIAL: Rust wasn't checked for errors (the Rust checker was busy).")
    );
    lines.next();
    for line in 1..=10 {
        assert_eq!(
            lines.next().unwrap(),
            format!("web/main.ts:{line}: fixture error {line}")
        );
    }
    for line in 1..=5 {
        assert_eq!(
            lines.next().unwrap(),
            format!("web/main.ts:{line}: fixture warning {line}")
        );
    }
    assert_eq!(
        lines.next(),
        Some("+9 more; see sections: [\"diagnostics\"].")
    );
    let (findings, gaps) = text.split_once("\nNot checked:\n").unwrap();
    assert!(findings.contains("TODOs: 1"), "{text}");
    assert_eq!(gaps, "- Rust errors: 2 files; the Rust checker was busy.");
    assert_eq!(
        response.data["summary"]["diagnostics"]["gaps"][0]["reason"],
        reason
    );
}

#[test]
fn inspect_python_checker_crash_has_no_retry_advice() {
    for (reason, line, headline) in [
        (
            "checker_crashed: the language server's checker crashed on this file and keeps reporting that crash",
            "- Python errors: 1 file; the checker crashed. Run pyright on the file directly to check it.",
            "(the checker crashed). Run pyright on the file directly to check it.",
        ),
        (
            "checker_crashed_after_restart: the language server's checker crashed on this file again after AFT restarted the server",
            "- Python errors: 1 file; the checker crashed, even after a restart. Run pyright on the file directly to check it.",
            "(the checker crashed, even after a restart). Run pyright on the file directly to check it.",
        ),
    ] {
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(
            InspectCategory::Diagnostics,
            diagnostics(Vec::new(), vec![failure("python", reason, &["tool.py"])]),
        );
        let outcome = header_response(&payloads, &Sections::summary_only());
        let text = outcome.data["text"].as_str().unwrap();
        assert!(text.lines().any(|actual| actual == line), "{text}");
        assert!(text.contains(headline), "{text}");
        assert!(!text.contains("Retry"), "{text}");
    }
}

#[test]
fn inspect_python_checker_progress_is_distinct_from_startup() {
    for (reason, wording) in [
        (
            "server startup is in progress",
            "the checker is still starting",
        ),
        (
            "analysis_progress_pending: the server has not completed analysis after didOpen",
            "the checker is still analyzing",
        ),
        (
            "still indexing after 2.5s; retry aft_inspect after the server settles",
            "the checker is still analyzing",
        ),
        ("producer has not settled", "the checker gave no answer"),
        (
            "document pull not ready after registration",
            "the checker gave no answer",
        ),
    ] {
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(
            InspectCategory::Diagnostics,
            diagnostics(Vec::new(), vec![failure("python", reason, &["tool.py"])]),
        );
        let outcome = header_response(&payloads, &Sections::summary_only());
        let text = outcome.data["text"].as_str().unwrap();
        assert!(
            text.lines()
                .any(|line| line.starts_with(&format!("- Python errors: 1 file; {wording}."))),
            "{text}"
        );
    }
}

#[test]
fn inspect_swift_xcode_project_gap_renders_the_headline_and_list_line() {
    let mut payloads = fresh_payloads_for_all_categories();
    payloads.insert(
        InspectCategory::Diagnostics,
        diagnostics(
            Vec::new(),
            vec![serde_json::json!({
                "kind": "uncovered_file",
                "file": "App.swift",
                "cause": {"producer": "sourcekit-lsp", "reason_code": "xcode_project_only"},
            })],
        ),
    );
    let outcome = header_response(&payloads, &Sections::summary_only());
    let text = outcome.data["text"].as_str().unwrap();
    let reason =
        "they belong to an Xcode project; only Swift packages with a Package.swift are checked";
    let headline = format!("PARTIAL: Swift wasn't checked for errors ({reason}).");
    let line = format!("- Swift errors: 1 file; {reason}.");
    assert_eq!(text.lines().next(), Some(headline.as_str()), "{text}");
    assert_eq!(
        text.split_once("\nNot checked:\n").map(|(_, gaps)| gaps),
        Some(line.as_str()),
        "{text}"
    );
}

#[test]
fn inspect_gap_wording_rolls_up_languages_without_rendering_internal_reasons() {
    let mut payloads = fresh_payloads_for_all_categories();
    let limit = "server not ready: All language-server slots are busy.";
    let mut gaps = vec![
        failure("yaml", limit, &["ci.yml", "release.yml"]),
        failure("python", limit, &["tool.py"]),
        failure("vue", "vue-language-server is unavailable", &["app.vue"]),
        failure(
            "biome",
            "producer exited without an authoritative diagnostic result; retry aft_inspect",
            &["package.json"],
        ),
        failure(
            "typescript",
            "no workspace root marker found (looked for tsconfig.json, package.json)",
            &["standalone.ts"],
        ),
        serde_json::json!({"kind": "checking_producer", "producer": "rust", "root": ".", "reason": "rust-analyzer: cargo check running for 177 s; the last full check here took 3 m 37 s; retry"}),
        serde_json::json!({"kind": "cargo_check_disabled_for_worker", "reason_code": "cargo_check_disabled_for_worker", "producer": "rust", "root": ".", "reason": "cargo_check_disabled_for_worker: compile diagnostics are rust-analyzer-only for this session", "suggestion": "Run cargo check via runon: \"linux,4c\" for compiler diagnostics."}),
    ];
    gaps.push(serde_json::json!({"kind": "uncovered_file", "file": "src/main.rs", "reason": "no LSP producer has a current diagnostic report for this file", "cause": {"producer": "rust", "root": ".", "reason": "still checking: rust-analyzer's cargo check of the current files had not finished within the inspect budget, so compiler errors may be missing or out of date; retry aft_inspect"}}));
    gaps.push(serde_json::json!({
        "kind": "uncovered_file",
        "file": "/sibling/src/lib.rs",
        "reason": "outside_project_root_unverified: no LSP producer has a current diagnostic report for this file",
        "cause": {"producer": "rust", "reason_code": "outside_project_folders", "reason": "outside this session's project folder"},
    }));
    payloads.insert(InspectCategory::Diagnostics, diagnostics(Vec::new(), gaps));
    let outcome = header_response(&payloads, &Sections::summary_only());
    let text = outcome.data["text"].as_str().unwrap();
    for line in [
        "- Python errors: 1 file and YAML errors: 2 files; too many language servers were busy.",
        "- Vue errors: 1 file; no Vue language server is installed.",
        "- JavaScript/JSON lint: 1 file; the checker gave no answer. Retry in about a minute.",
        "- TypeScript errors: 1 file; no project file (such as tsconfig.json) was found for them.",
        "- Rust errors: 1 file; the checker is still starting. Retry in about 40 s.",
        "- Rust errors: 1 file; outside this session's project folder.",
        "- Rust compile errors aren't checked in worker sessions; run cargo check on a build server for them.",
    ] {
        assert_eq!(text.lines().filter(|&actual| actual == line).count(), 1, "missing or repeated: {line}\n{text}");
    }
    assert!(
        text.contains("Errors and warnings: none in Bash."),
        "{text}"
    );
    for key in [
        "lsp.max_servers",
        "inspect.categories.",
        "cargo_check_disabled_for_worker",
        "outside_project_root_unverified",
        "no project file (such as Cargo.toml)",
        "age_s=",
        "producer",
        "authoritative",
        "builder_state",
        "diagnostics authority=",
    ] {
        assert!(
            !text.lines().any(|line| line.contains(key)),
            "{key} leaked into {text}"
        );
    }
}

#[test]
fn inspect_status_ranks_missing_results_then_unsupported_languages_then_file_skips() {
    let mut payloads = fresh_payloads_for_all_categories();
    crate::inspect::job::attach_dead_code_language_coverage(
        payloads.get_mut(&InspectCategory::DeadCode).unwrap(),
        &[PathBuf::from("src/lib.rs"), PathBuf::from("tools/run.py")],
    );
    let complexity = payloads.get_mut(&InspectCategory::Complexity).unwrap();
    complexity["complete"] = false.into();
    complexity["skipped_files_count"] = 3.into();
    complexity["skipped_files"] = serde_json::json!([
        {"file": "src/big-a.rs", "reason": "over the 1 MiB size limit"},
        {"file": "src/big-b.rs", "reason": "over the 1 MiB size limit"},
        {"file": "src/big-c.rs", "reason": "over the 1 MiB size limit"}
    ]);
    let exports = payloads.get_mut(&InspectCategory::UnusedExports).unwrap();
    exports["complete"] = false.into();
    exports["parse_errors"] =
        serde_json::json!([{"file": "web/broken.mjs", "message": "parse: invalid syntax"}]);
    let complete_metrics = payloads.insert(InspectCategory::Metrics, serde_json::json!({
        "unavailable": true, "complete": false,
        "gaps": [{"kind": "analysis_incomplete", "producer": "metrics scanner", "reason": "analysis did not finish within its wait budget; retry aft_inspect"}]
    })).unwrap();
    let response = header_response(&payloads, &Sections::summary_only());
    let text = response.data["text"].as_str().unwrap();
    assert!(
        text.starts_with(
            "PARTIAL: Metrics: didn't finish this time. Retry. 3 more gaps at the end."
        ),
        "{text}"
    );
    payloads.insert(InspectCategory::Metrics, complete_metrics);

    let response = header_response(&payloads, &Sections::summary_only());
    let text = response.data["text"].as_str().unwrap();
    assert!(
        text.starts_with(
            "PARTIAL: Dead code: no analysis for Python (1 file). 2 more gaps at the end."
        ),
        "{text}"
    );
    let (_, gaps) = text.split_once("\nNot checked:\n").unwrap();
    assert_eq!(
        gaps,
        concat!(
            "- Dead code: no analysis for Python (1 file).\n",
            "- Over 1 MiB, skipped by complexity: src/big-a.rs, src/big-b.rs and 1 more.\n",
            "- Unused exports: 1 file couldn't be parsed."
        )
    );
    assert!(
        !text.contains("src/big-c.rs") && !text.contains("web/broken.mjs"),
        "{text}"
    );
}

#[test]
fn inspect_does_not_suggest_retry_when_a_checker_cannot_answer() {
    let mut payloads = fresh_payloads_for_all_categories();
    let reason =
        "typescript_sync_unsupported: semanticDiagnosticsSync is not available; retry aft_inspect";
    payloads.insert(InspectCategory::Diagnostics, diagnostics(Vec::new(), vec![serde_json::json!({
        "kind": "uncovered_file", "file": "web/main.ts",
        "reason": "the reporting LSP server has not answered the diagnostics request for this file",
        "cause": {"producer": "typescript", "root": "web", "reason": reason}
    })]));
    let response = header_response(&payloads, &Sections::summary_only());
    let text = response.data["text"].as_str().unwrap();
    assert!(
        text.contains("- TypeScript errors: 1 file; the checker gave no answer."),
        "{text}"
    );
    assert!(
        !text.contains("Retry") && !text.contains("typescript_sync_unsupported"),
        "{text}"
    );
    assert_eq!(
        response.data["summary"]["diagnostics"]["gaps"][0]["cause"]["reason"],
        reason
    );
}

#[test]
fn inspect_clean_summary_omits_a_language_with_uncovered_files() {
    let mut payloads = fresh_payloads_for_all_categories();
    let mut report = diagnostics(
        Vec::new(),
        vec![serde_json::json!({
            "kind": "uncovered_file", "file": "src/main.rs",
            "reason": "no LSP producer has a current diagnostic report for this file",
            "cause": {"producer": "rust", "root": ".", "reason": "running, but has not published diagnostics for these files"}
        })],
    );
    report["by_producer"]["rust"] =
        serde_json::json!({"errors": 0, "warnings": 0, "info": 0, "hints": 0});
    payloads.insert(InspectCategory::Diagnostics, report);
    let response = header_response(&payloads, &Sections::summary_only());
    let text = response.data["text"].as_str().unwrap();
    assert!(
        text.contains("Errors and warnings: none in Bash."),
        "{text}"
    );
    assert!(
        text.contains("- Rust errors: 1 file; the checker gave no answer."),
        "{text}"
    );
}

#[test]
fn inspect_shows_the_cached_result_with_age_without_certifying_it() {
    let mut payloads = fresh_payloads_for_all_categories();
    let last = serde_json::json!({
        "count": 1, "items": [{"cost": 120, "files": ["src/a.rs:1-20", "src/b.rs:1-20"]}]
    });
    payloads.insert(InspectCategory::Duplicates, serde_json::json!({
        "unavailable": true, "complete": false,
        "gaps": [{"kind": "analysis_incomplete", "reason": "builder_state=building since 1796773301 (age_s=3); last complete result is stale (age_s=2621115)"}],
        "building": {"state": "building", "started_at": 1796773301u64, "elapsed_ms": 3000, "progress": "scanning", "estimated_remaining_ms": 40000},
        "last_complete": {"stale": true, "generated_at": 1794152186u64, "age_s": 2621115, "payload": last}
    }));
    let response = header_response(&payloads, &Sections::all());
    let text = response.data["text"].as_str().unwrap();
    let (findings, gaps) = text.split_once("\nNot checked:\n").unwrap();
    assert!(findings.contains("Duplicates: result from 30 days ago\nDuplicates: 1 (top by cost):\n  120  src/a.rs:1-20 == src/b.rs:1-20"), "{text}");
    assert_eq!(
        gaps,
        "- Duplicates: result from 30 days ago; a new one is building. Retry in about 40 s."
    );
    assert!(
        !text.contains("age_s=") && !text.contains("1796773301"),
        "{text}"
    );
    assert_eq!(response.data["complete"], false);
    assert_eq!(
        response.data["summary"]["duplicates"]["last_complete"]["payload"],
        last
    );
    assert!(response.data["summary"]["duplicates"]
        .get("count")
        .is_none());
}

#[test]
fn inspect_discloses_a_capped_page_of_cached_findings() {
    let items = (1..=30)
        .map(|index| serde_json::json!({"file": "src/cache.rs", "symbol": format!("item_{index:02}")}))
        .collect::<Vec<_>>();
    let mut payloads = fresh_payloads_for_all_categories();
    payloads.insert(
        InspectCategory::DeadCode,
        serde_json::json!({
            "unavailable": true, "complete": false,
            "building": {"state": "building"},
            "last_complete": {"age_s": 60, "payload": {"count": 30, "items": items}},
        }),
    );
    let sections = Sections {
        detail_categories: [InspectCategory::DeadCode].into_iter().collect(),
    };
    let sample = header_response(&payloads, &sections);
    let text = render_inspect_text_with_rows(
        sample.data["summary"].as_object().unwrap(),
        sample.data["details"].as_object().unwrap(),
        None,
        &sections,
        &[],
        5,
        5,
    );
    let rows = text
        .lines()
        .filter(|line| line.starts_with("  src/cache.rs::"));
    assert_eq!(
        rows.collect::<Vec<_>>(),
        [
            "  src/cache.rs::item_06",
            "  src/cache.rs::item_07",
            "  src/cache.rs::item_08",
            "  src/cache.rs::item_09",
            "  src/cache.rs::item_10",
        ]
    );
    assert!(
        text.contains("item_10\nshown 5 of 30 items (cap) · narrow: topK, scope, sections"),
        "{text}"
    );
}

#[test]
fn inspect_reports_the_short_fixable_git_refusal_without_echoing_git_output() {
    let mut payloads = fresh_payloads_for_all_categories();
    let reason = "identity provisional: git_identity_unavailable: fatal: detected dubious ownership in repository at '/private/repo'; if you trust this repository, run git config --global --add safe.directory '/private/repo'";
    payloads.insert(
        InspectCategory::DeadCode,
        serde_json::json!({
            "callgraph_available": false, "callgraph_unavailable_reason": reason
        }),
    );
    let response = header_response(&payloads, &Sections::summary_only());
    let text = response.data["text"].as_str().unwrap();
    let gap =
        "Dead code: no result for this project (Git can't read the repository: dubious ownership).";
    assert_eq!(
        text.lines().next(),
        Some(format!("PARTIAL: {gap}").as_str())
    );
    assert!(text.contains(&format!("\nNot checked:\n- {gap}")), "{text}");
    assert!(
        !text.contains("git config") && !text.contains("/private/repo"),
        "{text}"
    );
    assert_eq!(response.data["summary"]["dead_code"]["reason"], reason);
}
