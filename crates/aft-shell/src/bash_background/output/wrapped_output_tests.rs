use super::*;

const SCRIPT: &str =
    include_str!("../../../../aft-compress/tests/fixtures/wrapped-gate/script-failed.txt");
const CARGO_FAILURE: &str =
    include_str!("../../../../aft-compress/tests/fixtures/wrapped-gate/cargo-failed.txt");
const REASON_AND_VERDICT: &str = "scripts/lib/x11-ignored-fixture.sh: source fail-closed-exit.sh and trap fail_closed_exit on EXIT\n\
    fail-closed EXIT scan: 85 shell files, 39 nounset/EXIT scripts\n\
    ==> FAIL: nounset scripts fail closed on EXIT (exit 1)";
const FINAL: &str = "FAST GATE FAILED: one or more selected phases failed";

fn progress(phase: &str) -> String {
    (0..400)
        .map(|index| format!("{phase}: processed component number {index}\n"))
        .collect()
}

fn render(raw: &str) -> (CappedText, CappedText) {
    let compressed = crate::compress::compress_with_registry_exit_code(
        "bash scripts/fast-gate.sh --part linux --base HEAD",
        raw,
        Some(1),
        &crate::compress::toml_filter::FilterRegistry::default(),
    );
    let full = cap_final_output_preserving(&compressed.text, Some("[cut]"), &[FINAL.into()], true);
    let preview = cap_completion_output_with_marker(&full.text, "[cut]", false);
    assert!(full.truncated);
    assert!(full.text.len() <= FINAL_OUTPUT_CAP_BYTES);
    assert!(preview.truncated);
    assert!(preview.text.len() <= COMPLETION_FAILURE_PREVIEW_BYTES + "[cut]\n".len());
    assert!(preview.text.contains("[cut]"));
    let envelope = aft_compress::bash_list_surface::build_envelope_from_output(
        &full.text,
        compressed.input_line_count,
    )
    .expect("the shortened output still reports how much was left out");
    assert!(envelope.shown < raw.lines().count());
    (full, preview)
}

#[test]
fn script_failure_survives_beside_a_pytest_failure() {
    let raw = format!(
        "{}FAILED tests/test_config.py::test_defaults - AssertionError: missing default\n{}\
         config.ini: expected owner app, found root\n[FAIL] check ownership\n{}{FINAL}\n",
        progress("preparing"),
        progress("running tests"),
        progress("finishing"),
    );
    let preview = cap_completion_output(&raw, false);
    assert!(preview
        .text
        .contains("FAILED tests/test_config.py::test_defaults"));
    assert!(preview
        .text
        .contains("config.ini: expected owner app, found root\n[FAIL] check ownership"));
    assert!(preview.text.len() <= COMPLETION_FAILURE_PREVIEW_BYTES);
}

#[test]
fn early_script_failure_survives_when_every_cargo_step_passed() {
    let raw = format!(
        "{}{SCRIPT}{}==> PASS: Windows release CRT imports (2s)\n{FINAL}\n",
        progress("checking source"),
        progress("checking imports").repeat(3),
    );
    let (full, preview) = render(&raw);
    for output in [full, preview] {
        assert!(output.text.contains(REASON_AND_VERDICT), "{}", output.text);
        assert_eq!(
            output
                .text
                .matches(crate::compress::PRESERVED_FAILURES_LABEL)
                .count(),
            1,
            "{}",
            output.text
        );
        assert!(output.text.ends_with(FINAL));
        let failure = output.text.find("==> FAIL: nounset").unwrap();
        if let Some(pass) = output.text.find("==> PASS: Windows release CRT imports") {
            assert!(failure < pass);
        }
    }
}

#[test]
fn script_failure_survives_beside_a_cargo_failure() {
    let raw = format!(
        "{CARGO_FAILURE}{}{SCRIPT}{}==> PASS: Windows release CRT imports (5s)\n{FINAL}\n",
        progress("checking source"),
        progress("checking imports"),
    );
    let (full, preview) = render(&raw);
    for output in [full, preview] {
        assert!(output.text.contains(REASON_AND_VERDICT), "{}", output.text);
        assert!(output
            .text
            .contains("test result: FAILED. 5768 passed; 1 failed"));
        assert!(output.text.lines().any(|line| {
            line.trim() == "registration::tests::channel_routes_never_name_consumer_identity_source_check"
        }));
    }
}

#[test]
fn every_fitting_verdict_is_kept_before_spending_room_on_reasons() {
    let mut raw = progress("preparing checks");
    for index in 0..24 {
        raw.push_str(&format!(
            ">>> RUN: check component {index}\nreason {index}: {}\n>>> FAIL: check component {index}\n",
            "explanation ".repeat(150),
        ));
    }
    raw.push_str(FINAL);
    let preview = cap_completion_output(&raw, false);
    assert!(preview.text.len() <= COMPLETION_FAILURE_PREVIEW_BYTES);
    for index in 0..24 {
        assert!(
            preview
                .text
                .lines()
                .any(|line| line == format!(">>> FAIL: check component {index}")),
            "{}",
            preview.text
        );
    }
    assert!(!preview
        .text
        .lines()
        .any(|line| line.starts_with("reason ") && line.len() > 1_000));
}
