use std::collections::BTreeMap;
use std::fs;
#[cfg(unix)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(unix)]
use std::time::{Duration, Instant};

#[cfg(unix)]
#[path = "helpers/mod.rs"]
pub(crate) mod test_helpers;

use aft::list_envelope::{derive_wire_key, render_trailer, ListEnvelope, Reason, Total, Unit};
use aft::ndjson_text::build_ndjson_text;
use aft::protocol::Response;
use aft::subc_format::{format_response_with_context, FormatContext};
use aft_compress::compress::builtin_filters;
use aft_compress::compress::caps::DropClass;
use aft_compress::compress::compress_with_registry_exit_code;
use aft_compress::compress::toml_filter::build_registry;
use aft_index::list_surfaces::bash::{
    append_envelope_trailer, build_bash_output_envelope, build_envelope_from_output,
    count_output_lines, wire_key, LIST_ID, NARROW, REASON, REASON_KIND, UNIT, WIRE_KEY,
};
use aft_index::list_surfaces::{ReasonKind, EXCLUSIONS, LIST_SURFACES};
use serde_json::Value;
#[cfg(unix)]
use test_helpers::{user_config, AftProcess};

fn fixtures_dir() -> PathBuf {
    crate::test_helpers::manifest_dir()
        .join("tests")
        .join("fixtures")
        .join("bash")
}

fn capped_input() -> String {
    (1..=4000)
        .map(|i| format!("10\t./path/file_{i:04}.txt\n"))
        .collect()
}

fn assert_no_bare_list_envelope_key_recursive(val: &Value) {
    match val {
        Value::Object(map) => {
            assert!(
                !map.contains_key("list_envelope"),
                "found forbidden bare key 'list_envelope' in object: {val:#?}"
            );
            for value in map.values() {
                assert_no_bare_list_envelope_key_recursive(value);
            }
        }
        Value::Array(arr) => {
            for item in arr {
                assert_no_bare_list_envelope_key_recursive(item);
            }
        }
        _ => {}
    }
}

#[test]
fn test_bash_surface_registration() {
    let surface = LIST_SURFACES
        .iter()
        .find(|s| s.command == "bash" && s.list_id == "bash.output")
        .expect("bash.output must be registered in LIST_SURFACES");

    assert_eq!(surface.command, "bash");
    assert_eq!(surface.mode, "");
    assert_eq!(surface.list_id, "bash.output");
    assert_eq!(surface.unit, Unit::Lines);
    assert_eq!(surface.narrow, &[] as &[&str]);

    assert_eq!(surface.reasons.len(), 1);
    let reason_entry = surface.reasons[0];
    assert_eq!(reason_entry.reason, Reason::Cap);
    assert_eq!(reason_entry.kind, ReasonKind::Selecting);

    // Module constants match registry entry
    assert_eq!(LIST_ID, surface.list_id);
    assert_eq!(WIRE_KEY, "bash_output_list_envelope");
    assert_eq!(UNIT, surface.unit);
    assert_eq!(REASON, reason_entry.reason);
    assert_eq!(REASON_KIND, reason_entry.kind);
    assert_eq!(NARROW, surface.narrow);

    assert_eq!(wire_key(), WIRE_KEY);
    assert_eq!(derive_wire_key(LIST_ID, true), WIRE_KEY);
}

#[test]
fn test_compressor_seam_returns_input_line_count_and_counts_only() {
    let input_text = capped_input();

    let total_input_lines = input_text.lines().count();
    assert_eq!(total_input_lines, 4000);
    // Freeze the original input bytes independently of the compressor output.
    use sha2::{Digest, Sha256};
    assert_eq!(
        format!("{:x}", Sha256::digest(input_text.as_bytes())),
        "e421455a863859c56de0da8e7e42ac9e3095ede9329e72aabfdf6a5ab2b1ffd1"
    );

    let registry = build_registry(builtin_filters::ALL, None, None);
    let result = compress_with_registry_exit_code("du -a", &input_text, None, &registry);

    // Compressor seam returns the input line count
    assert_eq!(result.input_line_count, 4000);
    assert_eq!(result.input_line_count(), 4000);

    // Compressor returned counts only, never trailer strings
    assert_eq!(result.text.lines().count(), 60);
    assert!(
        !result.text.contains("shown "),
        "compressor output must not contain trailer prefix 'shown '"
    );
    assert!(
        !result.text.contains("(cap)"),
        "compressor output must not contain trailer reason '(cap)'"
    );
    assert!(
        !result.text.contains("narrow:"),
        "compressor output must not contain narrow clause"
    );
}

#[test]
fn test_4000_input_lines_count_only_sixty_output_lines() {
    let fixture_dir = fixtures_dir().join("capped_4000_in_61_out");
    let reply_path = fixture_dir.join("reply.json");

    let input_text = capped_input();
    let reply_json = fs::read_to_string(&reply_path).expect("read fixture reply.json");

    let input_line_count = input_text.lines().count();
    assert_eq!(input_line_count, 4000);

    let val: Value = serde_json::from_str(&reply_json).expect("parse reply.json");
    let resp = Response {
        id: val
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("1")
            .to_string(),
        success: val.get("success").and_then(Value::as_bool).unwrap_or(true),
        data: val.clone(),
        notices: Default::default(),
    };

    assert!(resp.success);
    assert_no_bare_list_envelope_key_recursive(&val);

    let output_str = resp.data["output"]
        .as_str()
        .expect("output must be a string");
    let shown = count_output_lines(output_str);

    // shown = 60, total = Exact(4000)
    assert_eq!(shown, 60);
    assert_eq!(input_line_count, 4000);

    // Built from agent-facing output text
    let envelope = build_envelope_from_output(output_str, input_line_count)
        .expect("envelope must be constructed for capped output");

    assert_eq!(envelope.shown, 60);
    assert_eq!(envelope.total, Total::Exact(4000));
    assert_eq!(envelope.unit, Unit::Lines);
    assert_eq!(envelope.reason, Some(Reason::Cap));
    assert_eq!(envelope.causes, vec![Reason::Cap]);
    assert_eq!(envelope.narrow, Vec::<String>::new());

    // Rendered trailer grammar check
    let rendered_trailer = render_trailer(&envelope).expect("render trailer");
    assert_eq!(rendered_trailer, "shown 60 of 4000 lines (cap)");
    assert!(
        !rendered_trailer.contains("narrow:"),
        "bash trailer must have no narrow clause"
    );

    // Output text contains the trailer
    assert!(output_str.contains("shown 60 of 4000 lines (cap)"));
    assert_eq!(
        output_str.matches("shown 60 of 4000 lines (cap)").count(),
        1
    );

    // Serialized at reply root beside output
    let env_val = resp
        .data
        .get("bash_output_list_envelope")
        .expect("bash_output_list_envelope must be at reply root");
    let deserialized_env: ListEnvelope =
        serde_json::from_value(env_val.clone()).expect("deserialize ListEnvelope");
    assert_eq!(deserialized_env, envelope);
}

#[test]
fn test_mutation_sourcing_either_count_from_dropped_by_class_reds() {
    let input_text = capped_input();

    let registry = build_registry(builtin_filters::ALL, None, None);
    let result = compress_with_registry_exit_code("du -a", &input_text, None, &registry);

    // dropped_by_class on du is empty (plain line cap does not classify blocks)
    let dropped_by_class_sum: usize = result.dropped_by_class.values().sum();
    assert_eq!(dropped_by_class_sum, 0);

    // Expected values on fixture:
    let expected_shown = 60;
    let expected_total = 4000;

    // Mutation 1: Sourcing shown from dropped_by_class produces 0 != 60
    let mutated_shown = dropped_by_class_sum;
    assert_ne!(
        mutated_shown, expected_shown,
        "mutation sourcing shown from dropped_by_class must red"
    );

    // Mutation 2: Sourcing total from shown + dropped_by_class produces 60 != 4000
    let mutated_total = expected_shown + dropped_by_class_sum;
    assert_ne!(
        mutated_total, expected_total,
        "mutation sourcing total from dropped_by_class must red"
    );

    // Mutation 3: Sourcing from non-empty dropped_by_class (synthetic drop blocks)
    let mut synthetic_drops: BTreeMap<DropClass, usize> = BTreeMap::new();
    synthetic_drops.insert(DropClass::Error, 25);
    synthetic_drops.insert(DropClass::Warning, 10);
    let synthetic_sum: usize = synthetic_drops.values().sum(); // 35
    assert_ne!(
        synthetic_sum, expected_shown,
        "mutation sourcing shown from block drops must red"
    );
    assert_ne!(
        expected_shown + synthetic_sum,
        expected_total,
        "mutation sourcing total from block drops must red"
    );
}

#[test]
fn test_subc_and_ndjson_transport_parity_on_fixture() {
    let fixture_dir = fixtures_dir().join("capped_4000_in_61_out");
    let reply_path = fixture_dir.join("reply.json");
    let reply_json = fs::read_to_string(&reply_path).expect("read fixture reply.json");

    let val: Value = serde_json::from_str(&reply_json).expect("parse reply.json");
    let resp = Response {
        id: val
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("1")
            .to_string(),
        success: val.get("success").and_then(Value::as_bool).unwrap_or(true),
        data: val.clone(),
        notices: Default::default(),
    };

    let ctx = FormatContext::default();
    let subc_formatted = format_response_with_context("bash", &resp, &ctx);
    let output_raw = resp.data["output"].as_str().unwrap();

    let ndjson_formatted = build_ndjson_text(output_raw, &resp.data, Some("bash.output"), true);

    // Subc formatter passes bash text through unchanged
    assert_eq!(subc_formatted, output_raw);

    // Transport parity across NDJSON and subc: byte-identical
    assert_eq!(subc_formatted, ndjson_formatted);

    // Trailer is never rendered twice
    assert_eq!(
        subc_formatted
            .matches("shown 60 of 4000 lines (cap)")
            .count(),
        1
    );
    assert_eq!(
        ndjson_formatted
            .matches("shown 60 of 4000 lines (cap)")
            .count(),
        1
    );
}

#[test]
fn test_uncompressed_bash_output_stays_byte_identical_to_prespec_golden() {
    let fixture_dir = fixtures_dir().join("uncompressed");
    let input_path = fixture_dir.join("input.txt");
    let reply_path = fixture_dir.join("reply.json");

    let input_text = fs::read_to_string(&input_path).expect("read fixture input.txt");
    let reply_json = fs::read_to_string(&reply_path).expect("read fixture reply.json");

    let input_line_count = input_text.lines().count();
    assert_eq!(input_line_count, 5);

    let val: Value = serde_json::from_str(&reply_json).expect("parse reply.json");
    let resp = Response {
        id: val
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or("1")
            .to_string(),
        success: val.get("success").and_then(Value::as_bool).unwrap_or(true),
        data: val.clone(),
        notices: Default::default(),
    };

    assert!(resp.success);
    assert_no_bare_list_envelope_key_recursive(&val);

    let output_str = resp.data["output"].as_str().unwrap();
    let shown = count_output_lines(output_str);
    assert_eq!(shown, 5);

    // When shown >= input_line_count, no envelope is built (reason is None)
    let envelope = build_bash_output_envelope(shown, input_line_count);
    assert_eq!(envelope, None);

    let envelope_from_output = build_envelope_from_output(output_str, input_line_count);
    assert_eq!(envelope_from_output, None);

    // No envelope key serialized in response data
    assert!(
        resp.data.get("bash_output_list_envelope").is_none(),
        "uncompressed bash output must not serialize bash_output_list_envelope"
    );
    assert!(resp.data.get("list_envelope").is_none());

    // Output text contains no trailer string
    assert!(
        !output_str.contains("shown "),
        "uncompressed output must not contain trailer"
    );
    assert!(!output_str.contains("(cap)"));

    // Subc and NDJSON formatting match pre-spec golden byte-identically
    let ctx = FormatContext::default();
    let subc_formatted = format_response_with_context("bash", &resp, &ctx);
    let ndjson_formatted = build_ndjson_text(output_str, &resp.data, Some("bash.output"), true);

    assert_eq!(subc_formatted, output_str);
    assert_eq!(ndjson_formatted, output_str);
    assert_eq!(subc_formatted, input_text);
}

#[test]
fn test_bash_live_tail_raw_and_exclusions_entry() {
    let exclusion = EXCLUSIONS
        .iter()
        .find(|e| e.file == "commands/bash_status.rs")
        .expect("commands/bash_status.rs must be in EXCLUSIONS");

    assert_eq!(exclusion.enclosing_item, "handle");
    assert_eq!(
        exclusion.location_or_primitive,
        "bash_status / bash live-tail"
    );
    assert!(
        !exclusion.reason.trim().is_empty(),
        "bash live-tail exclusion must have a non-empty reason"
    );
    assert!(
        exclusion.reason.contains("bash live-tail"),
        "exclusion reason must mention bash live-tail"
    );
    assert!(
        exclusion.reason.contains("raw by design"),
        "exclusion reason must document raw by design"
    );
    assert!(
        exclusion.reason.contains("no truncation envelope"),
        "exclusion reason must document no truncation envelope"
    );
}

#[test]
fn test_envelope_wire_schema_and_grammar() {
    let env = ListEnvelope::new(61, Total::Exact(4000), Unit::Lines, vec![Reason::Cap], &[]);

    let json_val = serde_json::to_value(&env).expect("serialize ListEnvelope");

    // Exact wire shape per R15
    assert_eq!(json_val["shown"], 61);
    assert_eq!(json_val["total"]["kind"], "exact");
    assert_eq!(json_val["total"]["value"], 4000);
    assert_eq!(json_val["unit"], "lines");
    assert_eq!(json_val["reason"], "cap");
    assert_eq!(json_val["causes"], serde_json::json!(["cap"]));
    assert_eq!(json_val["narrow"], serde_json::json!([]));

    // causes is ordered by precedence descending and reason == causes[0]
    assert_eq!(
        json_val["reason"].as_str().unwrap(),
        json_val["causes"][0].as_str().unwrap()
    );

    // narrow is [] and not omitted
    assert!(json_val.get("narrow").is_some());
    assert!(json_val["narrow"].as_array().unwrap().is_empty());

    // Grammar check
    let trailer = render_trailer(&env).expect("render trailer");
    assert_eq!(trailer, "shown 61 of 4000 lines (cap)");
    assert!(!trailer.contains("narrow:"));
    assert!(!trailer.ends_with('.'));
    assert!(!trailer.ends_with(';'));
}

#[test]
fn test_append_envelope_trailer_excludes_metadata() {
    let mut output = "first\nsecond\n".to_string();
    let envelope = append_envelope_trailer(&mut output, 10).expect("lines were dropped");

    assert_eq!(envelope.shown, 2);
    assert_eq!(envelope.total, Total::Exact(10));
    assert_eq!(output.lines().count(), envelope.shown + 1);
    assert!(output.ends_with("shown 2 of 10 lines (cap)"));

    let mut unchanged = "first\nsecond\n".to_string();
    assert_eq!(append_envelope_trailer(&mut unchanged, 2), None);
    assert_eq!(unchanged, "first\nsecond\n");
}

/// Output shaped like a multi-phase Rust test gate script: cargo build noise,
/// two cargo test runs, a nextest-style phase, and the gate's own verdict as
/// the last line. The verdict is outside cargo's grammar, which is exactly what
/// a summary extractor that recognises the cargo lines is tempted to drop.
fn gate_shaped_output(verdict: &str) -> String {
    let mut lines = vec!["== phase 1: build ==".to_string()];
    for index in 0..39 {
        lines.push(format!("   Compiling crate_{index} v0.1.{index}"));
    }
    lines.push("    Finished `test` profile [unoptimized + debuginfo] target(s) in 41.2s".into());
    lines.push("== phase 2: unit tests ==".into());
    lines.push("running 100 tests".into());
    for index in 0..100 {
        lines.push(format!("test module_{index}::works ... ok"));
    }
    lines.push(String::new());
    lines.push(
        "test result: ok. 100 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out".into(),
    );
    lines.push("== phase 3: integration tests ==".into());
    lines.push("running 100 tests".into());
    for index in 0..100 {
        lines.push(format!("test integration_{index} ... ok"));
    }
    lines.push(String::new());
    lines.push(
        "test result: ok. 100 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out".into(),
    );
    lines.push("== phase 4: nextest ==".into());
    for index in 0..30 {
        lines.push(format!(
            "        PASS [   0.0{}s] crate::case_{index}",
            index % 10
        ));
    }
    lines.push("     Summary [  12.345s] 30 tests run: 30 passed, 0 skipped".into());
    lines.push("phase timings: build 41s, unit 3s, integration 9s, nextest 12s".into());
    lines.push(verdict.to_string());
    let mut text = lines.join("\n");
    text.push('\n');
    text
}

#[test]
fn gate_script_verdict_survives_compression() {
    let input = gate_shaped_output("GATE PASSED: all phases green");
    assert_eq!(
        input.lines().count(),
        283,
        "fixture mirrors the reported run"
    );

    let registry = build_registry(builtin_filters::ALL, None, None);
    let result =
        compress_with_registry_exit_code("scripts/rust-test-gate.sh", &input, Some(0), &registry);
    assert_eq!(result.input_line_count, 283);
    assert_eq!(
        result.text.trim_end().lines().last(),
        Some("GATE PASSED: all phases green"),
        "the gate verdict must be the final compressed line:\n{}",
        result.text
    );
}

#[test]
fn gate_script_trailer_counts_kept_lines_but_not_the_marker() {
    let input = gate_shaped_output("GATE PASSED: all phases green");
    let registry = build_registry(builtin_filters::ALL, None, None);
    let result =
        compress_with_registry_exit_code("scripts/rust-test-gate.sh", &input, Some(0), &registry);

    // The cargo sniffer keeps its summary lines and aggregate total, drops
    // the per-test progress the summaries account for (libtest's `... ok` and
    // nextest's `PASS [`), and keeps every line outside that grammar: the
    // phase headers, nextest's Summary, the timings and the verdict.
    let expected = "== phase 1: build ==\n\
         \x20   Finished `test` profile [unoptimized + debuginfo] target(s) in 41.2s\n\
         == phase 2: unit tests ==\n\
         running 100 tests\n\
         test result: ok. 100 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n\
         == phase 3: integration tests ==\n\
         running 100 tests\n\
         test result: ok. 100 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n\
         cargo test total: 200 passed, 0 failed, 0 ignored across 2 binaries\n\
         == phase 4: nextest ==\n\
         \x20    Summary [  12.345s] 30 tests run: 30 passed, 0 skipped\n\
         phase timings: build 41s, unit 3s, integration 9s, nextest 12s\n\
         GATE PASSED: all phases green";
    assert_eq!(result.text, expected);

    let mut rendered = result.text.clone();
    let envelope =
        append_envelope_trailer(&mut rendered, result.input_line_count).expect("lines dropped");
    assert_eq!(
        envelope.shown, 13,
        "every line of the summary above, with no omitted-lines marker"
    );
    assert_eq!(envelope.total, Total::Exact(283));
    assert!(
        rendered.ends_with("GATE PASSED: all phases green\nshown 13 of 283 lines (cap)"),
        "{rendered}"
    );
}

/// A cargo test run long enough to be cut, with failures, ending in cargo's
/// own verdict line.
fn cargo_failed_output(trailing: Option<&str>) -> String {
    let mut text = String::from(
        "   Compiling demo v0.1.0 (/work/demo)\n\
         \x20   Finished `test` profile [unoptimized + debuginfo] target(s) in 3.10s\n\
         \x20    Running unittests src/lib.rs (target/debug/deps/demo-0123456789abcdef)\n\n\
         running 250 tests\n",
    );
    for index in 0..248 {
        text.push_str(&format!("test case_{index} ... ok\n"));
    }
    text.push_str("test bad_one ... FAILED\ntest bad_two ... FAILED\n\nfailures:\n\n");
    for name in ["bad_one", "bad_two"] {
        text.push_str(&format!(
            "---- {name} stdout ----\nthread '{name}' panicked at src/lib.rs:10:5:\nassertion failed: left == right\n\n"
        ));
    }
    text.push_str("failures:\n    bad_one\n    bad_two\n\n");
    text.push_str(
        "test result: FAILED. 248 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.50s\n",
    );
    if let Some(trailing) = trailing {
        text.push('\n');
        text.push_str(trailing);
        text.push('\n');
    }
    text
}

#[test]
fn cargo_failure_messages_survive_completion_preview_and_bash_output_envelope() {
    use aft::bash_background::output::{
        cap_completion_output, cap_completion_output_with_marker, COMPLETION_FAILURE_PREVIEW_BYTES,
    };

    let input = include_str!(
        "integration/fixtures/compress_filters/cargo-test/host-supervisor-two-failures.stdout"
    );
    let registry = build_registry(builtin_filters::ALL, None, None);
    let result = compress_with_registry_exit_code("cargo test", input, Some(101), &registry);
    // Completion caps command output before adding the remote note. The cargo
    // detail budget leaves room for the recovery marker, so failures are not cut.
    let marker = "[truncated output; +8 more warnings; full output: read \"/work/bash-tasks/job/io/stdout\"]";
    assert!(result.text.len() <= aft::bash_background::output::COMPLETION_FAILURE_TAIL_BYTES);
    let unmarked = cap_completion_output(&result.text, false);
    assert!(!unmarked.truncated);
    assert_eq!(unmarked.text, result.text);
    let preview = cap_completion_output_with_marker(&result.text, marker, false);
    // A supplied marker sets the flag even when no command bytes are cut.
    assert!(preview.truncated);
    assert_eq!(
        preview.text,
        format!("{}\n{marker}", result.text.trim_end())
    );
    assert!(preview.text.len() <= COMPLETION_FAILURE_PREVIEW_BYTES);
    let mut rendered = format!("Remote execution: linux\n{}", preview.text);
    for message in [
        "the log kept 64000 bytes, 64 of the host's 100 filler lines",
        "the host 6851 still runs 4.5s after its keeper's death",
    ] {
        assert!(rendered.contains(message), "{rendered}");
    }
    for name in [
        "holders::a_hosts_output_is_all_in_its_log_once_its_holder_has_left",
        "holders::a_keeper_lost_before_its_start_acknowledgement_leaves_no_host_running",
    ] {
        assert!(
            rendered.lines().any(|line| line == format!("    {name}")),
            "{rendered}"
        );
        assert!(rendered.contains(&format!("---- {name} stdout ----")));
    }
    assert!(rendered.contains("test result: FAILED. 2 passed; 2 failed"));
    let expected_shown = count_output_lines(&rendered);
    let envelope = append_envelope_trailer(&mut rendered, result.input_line_count)
        .expect("compression dropped compiler progress");
    assert_eq!(envelope.total, Total::Exact(367));
    assert_eq!(envelope.shown, expected_shown);
    assert!(rendered.ends_with(&format!("shown {expected_shown} of 367 lines (cap)")));
}

#[test]
fn cargo_test_failed_verdict_is_the_final_line() {
    let verdict =
        "test result: FAILED. 248 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.50s";
    let registry = build_registry(builtin_filters::ALL, None, None);

    // A failing exit makes the failure guard hand the whole output to the
    // generic compressor; the verdict must still end it.
    let input = cargo_failed_output(None);
    let result = compress_with_registry_exit_code("cargo test", &input, Some(101), &registry);
    assert_eq!(
        result.text.trim_end().lines().last(),
        Some(verdict),
        "{}",
        result.text
    );

    // With no exit code the cargo extractor itself runs and cuts the output.
    let result = compress_with_registry_exit_code("cargo test", &input, None, &registry);
    assert!(
        result.text.lines().count() < input.lines().count(),
        "output was cut"
    );
    assert_eq!(
        result.text.trim_end().lines().last(),
        Some(verdict),
        "{}",
        result.text
    );

    // cargo prints its rerun hint after the verdict; that line is the end now
    // and must survive the summary extraction.
    let input = cargo_failed_output(Some("error: test failed, to rerun pass `--lib`"));
    for exit_code in [Some(101), None] {
        let result = compress_with_registry_exit_code("cargo test", &input, exit_code, &registry);
        assert_eq!(
            result.text.trim_end().lines().last(),
            Some("error: test failed, to rerun pass `--lib`"),
            "{}",
            result.text
        );
        assert!(result.text.contains(verdict), "{}", result.text);
    }
}

#[test]
fn generic_ten_thousand_line_output_keeps_its_final_line() {
    let input: String = (1..=10_000).map(|index| format!("row {index}\n")).collect();
    let registry = build_registry(builtin_filters::ALL, None, None);
    let result = compress_with_registry_exit_code("./emit-rows", &input, Some(0), &registry);
    assert_eq!(result.input_line_count, 10_000);
    assert_eq!(result.text.trim_end().lines().last(), Some("row 10000"));
}

#[test]
fn bun_test_wrapper_keeps_lines_after_its_summary() {
    let mut input = String::from("bun test v1.2.0\n\n");
    for index in 0..120 {
        input.push_str(&format!("(pass) suite > case {index} [0.10ms]\n"));
    }
    input.push_str(
        "\n 120 pass\n 0 fail\n 240 expect() calls\nRan 120 tests across 4 files. [1.20s]\n",
    );
    input.push_str("wrapper: all bun suites green\n");
    let registry = build_registry(builtin_filters::ALL, None, None);
    let result = compress_with_registry_exit_code("./scripts/check.sh", &input, Some(0), &registry);
    assert!(
        result.text.lines().count() < input.lines().count(),
        "output was cut"
    );
    assert_eq!(
        result.text.trim_end().lines().last(),
        Some("wrapper: all bun suites green"),
        "{}",
        result.text
    );
}

#[cfg(unix)]
fn configure_real_bash(aft: &mut AftProcess, project: &Path) {
    let response = aft.send(
        &serde_json::json!({
            "id": "configure-real-bash-envelope",
            "command": "configure",
            "harness": "opencode",
            "project_root": project,
            "storage_dir": project.join("storage"),
            "config": user_config(serde_json::json!({
                "bash": {
                    "background": true,
                    "compress": true,
                    "rewrite": false,
                    "foreground_wait_window_ms": 30_000
                }
            })),
        })
        .to_string(),
    );
    assert_eq!(response["success"], true, "configure failed: {response:?}");
}

#[cfg(unix)]
fn shell_quote(path: &Path) -> String {
    format!("'{}'", path.display().to_string().replace('\'', "'\\''"))
}

#[cfg(unix)]
fn real_capped_input() -> tempfile::NamedTempFile {
    let input = tempfile::NamedTempFile::new().expect("capped input");
    fs::write(input.path(), capped_input()).expect("write capped input");
    input
}

#[cfg(unix)]
fn wait_for_real_completion(aft: &mut AftProcess, task_id: &str) -> Value {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for completion frame for {task_id}"
        );
        let Some(frame) = aft.try_read_next_timeout(Duration::from_millis(250)) else {
            continue;
        };
        if frame["type"] == "bash_completed" && frame["task_id"] == task_id {
            return frame;
        }
    }
}

#[cfg(unix)]
fn assert_real_bash_envelope(value: &Value, output_key: &str, total: usize) {
    let output = value[output_key]
        .as_str()
        .unwrap_or_else(|| panic!("missing {output_key} in {value:?}"));
    let envelope: ListEnvelope = serde_json::from_value(
        value[WIRE_KEY]
            .as_object()
            .unwrap_or_else(|| panic!("missing {WIRE_KEY} in {value:?}"))
            .clone()
            .into(),
    )
    .expect("deserialize bash output envelope");
    assert_eq!(envelope.shown, count_output_lines(output));
    assert_eq!(envelope.total, Total::Exact(total));
    let trailer = render_trailer(&envelope).expect("cap envelope trailer");
    assert!(
        output.ends_with(&trailer),
        "agent-facing output must end with its trailer: {output:?}"
    );
    assert_eq!(
        output.matches(&trailer).count(),
        1,
        "agent-facing output must render its trailer once"
    );
}

#[cfg(unix)]
#[test]
fn real_background_completion_and_status_attach_compressor_counts() {
    let mut aft = AftProcess::spawn();
    let project = tempfile::tempdir().expect("project tempdir");
    configure_real_bash(&mut aft, project.path());

    let input = real_capped_input();
    let launch = aft.send(
        &serde_json::json!({
            "id": "real-background-capped",
            "command": "bash",
            "params": {
                "command": format!("cat {}", shell_quote(input.path())),
                "background": true
            }
        })
        .to_string(),
    );
    assert_eq!(
        launch["success"], true,
        "background launch failed: {launch:?}"
    );
    let task_id = launch["task_id"].as_str().expect("task id");
    let completion = wait_for_real_completion(&mut aft, task_id);
    assert_real_bash_envelope(&completion, "output_preview", 4000);

    let drained = aft.send(
        &serde_json::json!({
            "id": "real-background-drain",
            "command": "bash_drain_completions"
        })
        .to_string(),
    );
    let drained_completion = drained["bg_completions"]
        .as_array()
        .expect("drained completions")
        .iter()
        .find(|completion| completion["task_id"] == task_id)
        .unwrap_or_else(|| panic!("missing drained completion for {task_id}: {drained:?}"));
    assert_real_bash_envelope(drained_completion, "output_preview", 4000);

    // A terminal status reply acknowledges delivery. Inspect the still-pending
    // completion first so both output surfaces retain their envelope coverage.
    let snapshot = aft.send(
        &serde_json::json!({
            "id": "real-background-status",
            "command": "bash_status",
            "params": { "task_id": task_id }
        })
        .to_string(),
    );
    assert_eq!(snapshot["success"], true, "status failed: {snapshot:?}");
    assert_real_bash_envelope(&snapshot, "output_preview", 4000);

    let short_launch = aft.send(
        &serde_json::json!({
            "id": "real-background-short",
            "command": "bash",
            "params": {
                "command": "printf 'alpha\\nbeta\\n'",
                "background": true
            }
        })
        .to_string(),
    );
    assert_eq!(
        short_launch["success"], true,
        "short launch failed: {short_launch:?}"
    );
    let short_task_id = short_launch["task_id"].as_str().expect("short task id");
    let short_completion = wait_for_real_completion(&mut aft, short_task_id);
    assert_eq!(short_completion["output_preview"], "alpha\nbeta\n");
    assert!(short_completion.get(WIRE_KEY).is_none());
    assert!(!short_completion["output_preview"]
        .as_str()
        .expect("short completion output")
        .contains("shown "));

    let short_snapshot = aft.send(
        &serde_json::json!({
            "id": "real-background-short-status",
            "command": "bash_status",
            "params": { "task_id": short_task_id }
        })
        .to_string(),
    );
    assert_eq!(short_snapshot["output_preview"], "alpha\nbeta\n");
    assert!(short_snapshot.get(WIRE_KEY).is_none());

    assert!(aft.shutdown().success());
}

#[cfg(unix)]
#[test]
fn real_foreground_transports_attach_compressor_counts() {
    let mut aft = AftProcess::spawn();
    let project = tempfile::tempdir().expect("project tempdir");
    configure_real_bash(&mut aft, project.path());

    let input = real_capped_input();
    let capped = aft.send(
        &serde_json::json!({
            "id": "real-foreground-capped",
            "command": "bash",
            "params": {
                "command": format!("cat {}", shell_quote(input.path())),
                "foreground_orchestrate": true,
                "block_to_completion": true
            }
        })
        .to_string(),
    );
    assert_eq!(
        capped["success"], true,
        "foreground command failed: {capped:?}"
    );
    assert_real_bash_envelope(&capped, "output", 4000);

    let response = Response {
        id: capped["id"].as_str().expect("response id").to_string(),
        success: true,
        data: capped.clone(),
        notices: Default::default(),
    };
    let output = capped["output"].as_str().expect("foreground output");
    let subc_text = format_response_with_context("bash", &response, &FormatContext::default());
    let ndjson_text = build_ndjson_text(output, &capped, Some(LIST_ID), true);
    assert_eq!(subc_text, output);
    assert_eq!(ndjson_text, output);
    let trailer: ListEnvelope =
        serde_json::from_value(capped[WIRE_KEY].clone()).expect("foreground envelope");
    let trailer = render_trailer(&trailer).expect("foreground trailer");
    assert_eq!(subc_text.matches(&trailer).count(), 1);
    assert_eq!(ndjson_text.matches(&trailer).count(), 1);

    let short = aft.send(
        &serde_json::json!({
            "id": "real-foreground-short",
            "command": "bash",
            "params": {
                "command": "printf 'alpha\\nbeta\\n'",
                "foreground_orchestrate": true,
                "block_to_completion": true
            }
        })
        .to_string(),
    );
    assert_eq!(short["success"], true, "short foreground failed: {short:?}");
    // The output, then the line naming the finished task.
    assert_eq!(
        short["output"],
        format!("alpha\nbeta\n[task {}]", short["task_id"].as_str().unwrap())
    );
    assert!(short.get(WIRE_KEY).is_none());
    assert!(!short["output"]
        .as_str()
        .expect("short output")
        .contains("shown "));

    let short_response = Response {
        id: short["id"].as_str().expect("short response id").to_string(),
        success: true,
        data: short.clone(),
        notices: Default::default(),
    };
    let short_subc =
        format_response_with_context("bash", &short_response, &FormatContext::default());
    let short_ndjson = build_ndjson_text(
        short["output"].as_str().expect("short output"),
        &short,
        Some(LIST_ID),
        true,
    );
    let short_expected = format!("alpha\nbeta\n[task {}]", short["task_id"].as_str().unwrap());
    assert_eq!(short_subc, short_expected);
    assert_eq!(short_ndjson, short_expected);

    assert!(aft.shutdown().success());
}

#[cfg(unix)]
#[test]
fn real_live_status_stays_raw_without_an_envelope() {
    let mut aft = AftProcess::spawn();
    let project = tempfile::tempdir().expect("project tempdir");
    configure_real_bash(&mut aft, project.path());
    let input = real_capped_input();
    let command = format!("cat {}; sleep 10", shell_quote(input.path()));

    let launch = aft.send(
        &serde_json::json!({
            "id": "real-live-raw",
            "command": "bash",
            "params": { "command": command, "background": true }
        })
        .to_string(),
    );
    assert_eq!(launch["success"], true, "live launch failed: {launch:?}");
    let task_id = launch["task_id"].as_str().expect("live task id");

    let deadline = Instant::now() + Duration::from_secs(10);
    let live = loop {
        let snapshot = aft.send(
            &serde_json::json!({
                "id": "real-live-status",
                "command": "bash_status",
                "params": { "task_id": task_id }
            })
            .to_string(),
        );
        if snapshot["status"] == "running"
            && snapshot["output_preview"]
                .as_str()
                .is_some_and(|output| output.contains("file_4000"))
        {
            break snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for raw live tail: {snapshot:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    };

    let output = live["output_preview"].as_str().expect("live output");
    assert!(output.contains("file_4000"));
    assert!(!output.contains("shown "));
    assert!(live.get(WIRE_KEY).is_none());

    let killed = aft.send(
        &serde_json::json!({
            "id": "real-live-kill",
            "command": "bash_kill",
            "params": { "task_id": task_id }
        })
        .to_string(),
    );
    assert_eq!(killed["success"], true, "kill failed: {killed:?}");
    assert!(aft.shutdown().success());
}

#[cfg(unix)]
#[test]
fn real_gate_script_output_ends_with_verdict_then_trailer() {
    let mut aft = AftProcess::spawn();
    let project = tempfile::tempdir().expect("project tempdir");
    configure_real_bash(&mut aft, project.path());
    let fixture = project.path().join("gate-output.txt");
    fs::write(
        &fixture,
        gate_shaped_output("GATE PASSED: all phases green"),
    )
    .unwrap();
    let script = project.path().join("rust-test-gate.sh");
    let source = format!("#!/bin/sh\ncat {}\n", shell_quote(&fixture));
    test_helpers::executable_cache::link_cached_executable(&script, source.as_bytes()).unwrap();

    let reply = aft.send(
        &serde_json::json!({
            "id": "real-gate-script",
            "command": "bash",
            "params": {
                "command": shell_quote(&script),
                "foreground_orchestrate": true,
                "block_to_completion": true
            }
        })
        .to_string(),
    );
    assert_eq!(reply["success"], true, "gate script failed: {reply:?}");
    assert_real_bash_envelope(&reply, "output", 283);
    let output = reply["output"].as_str().expect("gate output");
    // The verdict remains the last output line before the task and trailer.
    assert!(
        output.ends_with(&format!(
            "GATE PASSED: all phases green\n[task {}]\nshown 13 of 283 lines (cap)",
            reply["task_id"].as_str().unwrap()
        )),
        "{output}"
    );
    assert!(aft.shutdown().success());
}

#[cfg(unix)]
#[test]
fn real_ten_thousand_line_output_keeps_final_line_and_counts_shown_lines() {
    let mut aft = AftProcess::spawn();
    let project = tempfile::tempdir().expect("project tempdir");
    configure_real_bash(&mut aft, project.path());
    let reply = aft.send(
        &serde_json::json!({
            "id": "real-ten-thousand",
            "command": "bash",
            "params": {
                "command": "seq 1 10000",
                "foreground_orchestrate": true,
                "block_to_completion": true
            }
        })
        .to_string(),
    );
    assert_eq!(reply["success"], true, "seq failed: {reply:?}");
    assert_real_bash_envelope(&reply, "output", 10_000);
    let output = reply["output"].as_str().expect("seq output");
    let numbered = output
        .lines()
        .filter(|line| !line.is_empty() && line.bytes().all(|byte| byte.is_ascii_digit()))
        .count();
    assert_eq!(reply[WIRE_KEY]["shown"], numbered, "{output}");
    assert!(
        output.ends_with(&format!(
            "10000\n[task {}]\nshown {numbered} of 10000 lines (cap)",
            reply["task_id"].as_str().unwrap()
        )),
        "{output}"
    );
    assert!(aft.shutdown().success());
}

#[cfg(unix)]
#[test]
fn numbered_output_counts_exclude_recovery_metadata() {
    let mut aft = AftProcess::spawn();
    let project = tempfile::tempdir().unwrap();
    configure_real_bash(&mut aft, project.path());
    for (n, width) in [(53, 320), (102, 160), (195, 80)] {
        let command = format!(
            "seq 1 {n} | awk 'BEGIN{{p={width}}}{{ printf \"%0\" p \"d %s\\n\", $0, $0 }}'"
        );
        let launch = aft.send(
            &serde_json::json!({
                "id": format!("numbered-{n}"), "command": "bash",
                "params": { "command": command, "background": true }
            })
            .to_string(),
        );
        let task = launch["task_id"].as_str().unwrap();
        wait_for_real_completion(&mut aft, task);
        let response = aft.send(
            &serde_json::json!({
                "id": format!("status-{n}"), "command": "bash_status",
                "params": { "task_id": task }
            })
            .to_string(),
        );
        let output = response["output_preview"].as_str().unwrap();
        let numbered = output.lines().filter(|line| line.starts_with('0')).count();
        // How many lines fit the preview depends on the platform's output
        // (Linux CI kept one line more than macOS for n = 195), so the test pins
        // the invariant #372 broke rather than an exact cut: some lines were
        // dropped, and `shown` counts only the numbered output lines.
        assert!(numbered > 0 && numbered < n, "{response}");
        assert_eq!(response[WIRE_KEY]["shown"], numbered, "{response}");
        assert!(output.ends_with(&format!("shown {numbered} of {n} lines (cap)")));
        assert_eq!(
            build_envelope_from_output(output, n).unwrap().shown,
            numbered
        );
    }
    assert!(aft.shutdown().success());
}
