use crate::compress::caps::DropClass;
use crate::compress::compress_with_registry_exit_code;
use crate::compress::toml_filter::{apply_filter, parse_filter, FilterRegistry, FilterSource};

use crate::bash_list_surface::{
    append_envelope_trailer, build_envelope_from_output, count_output_lines,
    is_foreground_task_line,
};

fn empty_registry() -> FilterRegistry {
    FilterRegistry::default()
}

/// A gate script's verdicts followed by four cargo test binaries, as one
/// finished command printed them (417 bytes).
const SHORT_GATE_OUTPUT: &str = "fmt-ok\nwin-check rc=0\ntest result: ok. 803 passed; 0 failed; 19 ignored; 0 measured; 8977 filtered out; finished in 23.38s\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2592 filtered out; finished in 0.12s\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2592 filtered out; finished in 0.16s\ntest result: ok. 114 passed; 0 failed; 3 ignored; 0 measured; 2476 filtered out; finished in 11.74s\n";

#[test]
fn short_cargo_test_output_passes_through_raw_without_a_cap_trailer() {
    for output in [
        SHORT_GATE_OUTPUT.to_string(),
        SHORT_GATE_OUTPUT.replace("win-check rc=0", "win-check rc=101"),
    ] {
        for command in ["./scripts/gate.sh", "cargo test"] {
            let compressed =
                compress_with_registry_exit_code(command, &output, Some(0), &empty_registry());

            assert_eq!(compressed.text, output, "{command}");
            assert!(
                build_envelope_from_output(&compressed.text, compressed.input_line_count())
                    .is_none(),
                "{command}: nothing was cut, so no `shown N of M` trailer"
            );
        }
    }
}

const RELEASE_BUILD: &str = "cargo build --locked --release -p probe-demo --bin headless-probe";
const RELEASE_BUILD_SUMMARY: &str = concat!(
    "    Finished `release` profile [optimized] target(s) in 0.16s\n",
    "37 warnings\n",
    "src/main.rs:2: variable does not need to be mutable\n",
    "src/main.rs:3: variable does not need to be mutable\n",
    "src/main.rs:4: variable does not need to be mutable\n",
    "src/main.rs:5: variable does not need to be mutable\n",
    "src/main.rs:6: variable does not need to be mutable\n",
    "src/main.rs:7: variable does not need to be mutable\n",
    "src/main.rs:8: variable does not need to be mutable\n",
    "src/main.rs:9: variable does not need to be mutable\n",
    "src/main.rs:10: variable does not need to be mutable\n",
    "src/main.rs:11: variable does not need to be mutable",
);

#[test]
fn cargo_build_release_transcript_has_exact_success_summary() {
    let output = include_str!("../tests/fixtures/cargo_build_release_warnings.txt");
    let result =
        compress_with_registry_exit_code(RELEASE_BUILD, output, Some(0), &empty_registry());

    assert_eq!(result.text, RELEASE_BUILD_SUMMARY);
    assert_eq!(result.dropped_by_class, [(DropClass::Warning, 27)].into());
    assert_eq!(result.input_line_count(), 301);
    let mut displayed = result.text;
    append_envelope_trailer(&mut displayed, 301).unwrap();
    assert!(displayed.ends_with("\nshown 12 of 301 lines (cap)"));
}

#[test]
fn cap_head_keeps_head_and_final_line() {
    // keep = "head" used to drop the last lines outright. Tools print their
    // verdict last, so a head cap now keeps a tail window too and marks
    // the cut in the middle; the marker is not one of the shown lines.
    let filter = parse_filter(
        "test",
        r#"
[filter]
matches = ["x"]

[cap]
max_lines = 2
keep = "head"
"#,
        FilterSource::Builtin,
    )
    .expect("parse");
    let input = "1\n2\n3\n4";
    let out = apply_filter(&filter, input);
    assert_eq!(out.text, "1\n... 2 lines omitted ...\n4");
    assert!(out.had_inner_drop);
    assert!(!out.offset_hint_eligible);
    assert_eq!(count_output_lines(&out.text), 2);
}

#[test]
fn foreground_annotations_are_not_output_lines() {
    assert!(is_foreground_task_line("[task bash-1]"));
    assert!(is_foreground_task_line("[task bash-1 (job job-2)]"));
    assert!(!is_foreground_task_line("[task ]"));
    assert_eq!(count_output_lines("one\n[task bash-1]\ntwo\n"), 2);
}
