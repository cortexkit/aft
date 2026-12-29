use std::fs;
use std::path::PathBuf;

use aft_compress::compress::builtin_filters::ALL;
use aft_compress::compress::find::build_lebench_find_fixture;
use aft_compress::compress::ls::build_lebench_ls_la_fixture;
use aft_compress::compress::toml_filter::{
    apply_filter, build_registry, parse_filter, FilterSource,
};
use aft_compress::compress::tree::{
    build_lebench_tree_c_locale_ascii_fixture, build_lebench_tree_fixture,
    build_lebench_tree_utf8_nbsp_fixture,
};

fn fixture_dir(name: &str) -> PathBuf {
    crate::helpers::cargo_manifest_dir()
        .join("tests/integration/fixtures/compress_filters")
        .join(name)
}

/// Normalize `\r\n` from Windows bind mounts so fixture comparisons are portable.
fn normalize_newlines(text: &str) -> String {
    text.replace("\r\n", "\n")
}

fn load_filter(name: &str) -> aft_compress::compress::toml_filter::TomlFilter {
    let (_, content) = ALL
        .iter()
        .find(|(n, _)| *n == name)
        .unwrap_or_else(|| panic!("builtin filter {name} not registered"));
    parse_filter(name, content, FilterSource::Builtin).expect("parse builtin")
}

fn run_fixture(name: &str) {
    let dir = fixture_dir(name);
    let input = fs::read_to_string(dir.join("input.txt")).expect("input.txt");
    let filter = load_filter(name);
    let actual = apply_filter(&filter, &input).text;
    // Golden bless: `AFT_BLESS_FIXTURES=1 cargo test ...` rewrites the expected
    // files from current output. Off by default; the assert path is the gate.
    if std::env::var("AFT_BLESS_FIXTURES").is_ok() {
        fs::write(dir.join("expected.txt"), &actual).expect("write expected.txt");
        return;
    }
    let expected = fs::read_to_string(dir.join("expected.txt")).expect("expected.txt");
    assert_eq!(
        normalize_newlines(actual.trim_end()),
        normalize_newlines(expected.trim_end()),
        "fixture mismatch for {name}",
    );
}

#[test]
fn ansible_playbook_filter() {
    run_fixture("ansible-playbook");
}

#[test]
fn df_filter() {
    run_fixture("df");
}

#[test]
fn docker_filter() {
    run_fixture("docker");
}

#[test]
fn du_filter() {
    run_fixture("du");
}

#[test]
fn find_compressor_folds_and_preserves_needle() {
    let input = build_lebench_find_fixture();
    let compressed = compress_builtin("find src -name '*.ts'", &input);
    assert!(compressed.contains("module_100_NEEDLE_FILE_marker.ts"));
    assert!(compressed.contains("module_*.ts"));
    assert!(compressed.lines().count() < input.lines().count() / 2);
}

#[test]
fn find_compressor_empty_shortcircuits() {
    let compressed = compress_builtin("find . -name missing", "");
    assert_eq!(compressed, "find: no matches");
}

#[test]
fn gh_filter() {
    run_fixture("gh");
}

#[test]
fn gradle_filter() {
    run_fixture("gradle");
}

#[test]
fn helm_filter() {
    run_fixture("helm");
}

#[test]
fn kubectl_filter() {
    run_fixture("kubectl");
}

#[test]
fn ls_compressor_folds_and_preserves_needle() {
    let input = build_lebench_ls_la_fixture();
    let compressed = compress_builtin("ls -la src/generated/client", &input);
    assert!(compressed.contains("module_100_NEEDLE_FILE_marker.ts"));
    assert!(compressed.contains("module_*.ts"));
    assert!(compressed.lines().count() < 50);
}

#[test]
fn builtin_filter_count_is_nineteen_without_ls_find_and_tree() {
    assert_eq!(ALL.len(), 19);
}

#[test]
fn terraform_filter() {
    run_fixture("terraform");
}

fn assert_tree_compressor_folds_and_preserves_needle(format_name: &str, input: String) {
    let compressed = compress_builtin("tree -a src", &input);
    assert!(
        compressed.contains("module_100_NEEDLE_FILE_marker.ts"),
        "{format_name}: needle should survive: {compressed}"
    );
    assert!(
        compressed.contains("module_*.ts"),
        "{format_name}: homogeneous run should fold: {compressed}"
    );
    assert!(
        compressed.contains("2 directories, 202 files"),
        "{format_name}: trailer should survive: {compressed}"
    );
    assert!(
        compressed.lines().count() < input.lines().count() / 2,
        "{format_name}: expected dramatic compression"
    );
}

#[test]
fn tree_compressor_folds_and_preserves_needle() {
    assert_tree_compressor_folds_and_preserves_needle(
        "utf8-box ascii-space indent",
        build_lebench_tree_fixture(),
    );
}

#[test]
fn tree_compressor_folds_utf8_nbsp_indented_tree() {
    assert_tree_compressor_folds_and_preserves_needle(
        "utf8-box nbsp indent",
        build_lebench_tree_utf8_nbsp_fixture(),
    );
}

#[test]
fn tree_compressor_folds_c_locale_ascii_tree() {
    assert_tree_compressor_folds_and_preserves_needle(
        "c-locale ascii",
        build_lebench_tree_c_locale_ascii_fixture(),
    );
}

#[test]
fn wc_filter() {
    run_fixture("wc");
}

#[test]
fn xcodebuild_filter() {
    run_fixture("xcodebuild");
}

#[test]
fn builtin_filters_never_fabricate_output_for_empty_input() {
    // Empty output must stay empty: synthesizing text the tool never printed
    // (e.g. "kubectl: no resources found" for a successful empty `kubectl exec`)
    // misleads the agent about what actually happened. Only shortcircuits that
    // summarize CONTENT the output really contained are allowed.
    for (name, _) in ALL.iter() {
        let filter = load_filter(name);
        let out = apply_filter(&filter, "").text;
        assert_eq!(
            out, "",
            "builtin filter {name} fabricated output for empty input: {out:?}"
        );
    }
}

#[test]
fn make_filter_preserves_inner_blank_lines() {
    let filter = load_filter("make");
    let with_inner_blank = apply_filter(&filter, "error\n\nhint");
    assert_eq!(with_inner_blank, "error\n\nhint");
}

#[test]
fn make_strip_tail_cap_is_not_offset_eligible() {
    let filter = load_filter("make");
    let output = format!(
        "make[1]: Entering directory `/tmp`\n{}",
        (0..100)
            .map(|index| format!("compile line {index}"))
            .collect::<Vec<_>>()
            .join("\n")
    );

    let result = apply_filter(&filter, &output);

    assert!(result.had_inner_drop);
    assert!(!result.offset_hint_eligible);
    assert_eq!(result.offset_start_line, None);
    assert!(result.text.contains("compile line 99"));
}

#[test]
fn toml_filter_strip_ansi_false_sees_raw_ansi() {
    let registry = build_registry(
        &[(
            "ansi-raw",
            r#"
[filter]
matches = ["ansi-raw"]

[strip]
patterns = []

[shortcircuit]
when = "\\x1b\\[31m"
replacement = "matched raw ansi"

[ansi]
strip = false
"#,
        )],
        None,
        None,
    );

    let actual = aft_compress::compress::compress_with_registry(
        "ansi-raw",
        "\u{1b}[31mred\u{1b}[0m",
        &registry,
    );

    assert_eq!(actual, "matched raw ansi");
}

fn compress_builtin(command: &str, output: &str) -> String {
    let registry = build_registry(ALL, None, None);
    aft_compress::compress::compress_with_registry(command, output, &registry).text
}

#[test]
fn deno_check_shortcircuits_clean_output() {
    let output = "Check file:///tmp/main.ts OK";
    let compressed = compress_builtin("deno check main.ts", output);

    assert_eq!(compressed, "deno check: ok");
}

#[test]
fn pip_install_already_satisfied_shortcircuits() {
    let output = "Requirement already satisfied: numpy in /usr/lib/python3.10\nRequirement already satisfied: pandas in /usr/lib/python3.10";
    let compressed = compress_builtin("pip install numpy pandas", output);

    assert_eq!(compressed, "pip: already satisfied");
}

#[test]
fn uv_audit_shortcircuits_clean_output() {
    let output = "Audited 42 packages";
    let compressed = compress_builtin("uv pip install -r requirements.txt", output);

    assert_eq!(compressed, "uv: audited packages");
}

#[test]
fn aws_filter_strips_initialization_and_truncates_long_lines() {
    let long_value = "x".repeat(800);
    let output = format!("Initializing AWS CLI ...\n{{\"Value\":\"{long_value}\"}}");
    let compressed = compress_builtin("aws ec2 describe-instances", &output);

    assert!(!compressed.contains("Initializing AWS CLI"));
    assert!(compressed.contains("Value"));
    assert!(compressed.len() < output.len());
}

#[test]
fn psql_empty_result_shortcircuits() {
    let output = "+----+\n+----+\n(0 rows)";
    let compressed = compress_builtin("psql -c 'select * from t'", output);

    assert_eq!(compressed, "psql: (0 rows)");
}

#[test]
fn curl_filter_strips_progress_and_verbose_connection_noise() {
    let output = "  % Total    % Received % Xferd  Average Speed   Time    Time     Time  Current\n* Trying 127.0.0.1:443...\n* Connected to example.com (127.0.0.1) port 443\n{\"ok\":true}";
    let compressed = compress_builtin("curl -v https://example.com", output);

    assert!(!compressed.contains("% Total"));
    assert!(!compressed.contains("* Trying"));
    assert!(!compressed.contains("* Connected"));
    assert!(compressed.contains("{\"ok\":true}"));
    assert!(compressed.len() < output.len());
}

#[test]
fn wget_successful_download_shortcircuits() {
    let output = "Resolving example.com (example.com)... 93.184.216.34\nConnecting to example.com (example.com)|93.184.216.34|:443... connected.\nHTTP request sent, awaiting response... 200 OK\n'index.html' saved [1234/1234]";
    let compressed = compress_builtin("wget https://example.com", output);

    assert_eq!(compressed, "wget: downloaded");
}

#[test]
fn wget_download_summary_keeps_other_messages() {
    let output =
        "'index.html' saved [1234/1234]\nThe requested timestamp could not be preserved.\n";
    let compressed = compress_builtin("wget https://example.com", output);

    assert!(compressed.contains("could not be preserved"));
    assert!(compressed.contains("'index.html' saved [1234/1234]"));
}
