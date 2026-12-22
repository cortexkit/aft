use std::collections::HashSet;

use super::LibtestEvent;

/// Whether a passing result with nothing run had tests filtered out. Results
/// with ignored tests or measured benchmarks return `None`: those targets did
/// match something, and folding them would hide it.
fn filtered_empty_result(line: &str) -> Option<bool> {
    let rest = line
        .trim()
        .strip_prefix("test result: ok. 0 passed; 0 failed; ")?;
    let mut fields = rest.split(';');
    let count = |field: &str, suffix: &str| {
        field
            .trim()
            .strip_suffix(suffix)?
            .trim()
            .parse::<usize>()
            .ok()
    };
    let ignored = count(fields.next()?, " ignored")?;
    let measured = count(fields.next()?, " measured")?;
    let filtered = count(fields.next()?, " filtered out")?;
    (ignored == 0 && measured == 0).then_some(filtered != 0)
}

pub(super) fn has_filtered_targets(output: &str) -> bool {
    output
        .lines()
        .any(|line| filtered_empty_result(line) == Some(true))
}

fn summary(targets: usize) -> String {
    format!("test result: ok. 0 passed; 0 failed ({targets} test targets ran no tests)")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CaptureKind {
    Success,
    Failure,
}

fn capture_header(line: &str) -> Option<&str> {
    let line = line.strip_prefix("---- ")?;
    line.strip_suffix(" stdout ----")
        .or_else(|| line.strip_suffix(" stderr ----"))
}

fn result_count(counts: &[Option<usize>; 4]) -> Option<usize> {
    counts
        .iter()
        .try_fold(0usize, |total, count| total.checked_add((*count)?))
}

// A captured block ends at libtest's own name list, not at a result or a
// Cargo header printed by the test. Require the captured test's name and a
// verdict consistent with the enclosing run before trusting the boundary.
fn capture_list_end(lines: &[&str], kind: CaptureKind, name: &str, count: Option<usize>) -> bool {
    if count.is_none() {
        return false;
    }
    let heading = match kind {
        CaptureKind::Success => "successes:",
        CaptureKind::Failure => "failures:",
    };
    if lines.first().copied() != Some(heading) {
        return false;
    }
    let mut names = Vec::new();
    let mut next = None;
    for line in &lines[1..] {
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with(char::is_whitespace) {
            names.push(line.trim());
        } else {
            next = Some(*line);
            break;
        }
    }
    if !names.contains(&name) {
        return false;
    }
    let Some(next) = next else { return false };
    if kind == CaptureKind::Success && next == "failures:" {
        return true;
    }
    let status = match kind {
        CaptureKind::Success => "test result: ok.",
        CaptureKind::Failure => "test result: FAILED.",
    };
    if !next.starts_with(status) {
        return false;
    }
    matches!(LibtestEvent::parse(next), Some(LibtestEvent::Result(counts)) if count.is_some() && result_count(&counts) == count)
}

// Cargo's headers are written on a different stream from libtest's results,
// so only libtest's start and result can establish a target's boundaries.
fn target_empty_results(lines: &[&str]) -> Vec<(usize, bool, usize)> {
    let mut result = Vec::new();
    let mut started: Option<(usize, usize)> = None;
    let mut section = CaptureKind::Failure;
    let mut capture = None;
    let mut uncertain = false;
    for (index, line) in lines.iter().enumerate() {
        if let Some((kind, name)) = capture {
            if capture_list_end(&lines[index..], kind, name, started.map(|(_, count)| count)) {
                capture = None;
            } else {
                continue;
            }
        }
        if started.is_some() || uncertain {
            if *line == "successes:" {
                section = CaptureKind::Success;
            } else if *line == "failures:" {
                section = CaptureKind::Failure;
            } else if let Some(name) = capture_header(line) {
                capture = Some((section, name));
                continue;
            }
        }
        match LibtestEvent::parse(line) {
            Some(LibtestEvent::Start(count)) => {
                if started.is_some() || uncertain {
                    started = None;
                    uncertain = true;
                } else {
                    started = Some((index, count));
                    section = CaptureKind::Failure;
                }
            }
            Some(LibtestEvent::Result(counts)) => {
                if uncertain {
                    uncertain = false;
                    continue;
                }
                if let Some((start, count)) = started.take() {
                    if result_count(&counts) == Some(count) {
                        if let Some(filtered) = filtered_empty_result(line) {
                            result.push((index, filtered, start));
                        }
                    }
                }
            }
            _ => {}
        }
    }
    result
}

/// The empty result lines of `raw` that `compressed` states as one folded
/// line. Empty when that line is missing or its count is wrong.
pub(super) fn folded_results(raw: &str, compressed: &str) -> HashSet<usize> {
    let lines: Vec<_> = raw.lines().collect();
    let empty = target_empty_results(&lines);
    let expected = summary(empty.len());
    if empty.is_empty() || !compressed.lines().any(|line| line.trim() == expected) {
        return HashSet::new();
    }
    empty.into_iter().map(|(index, _, _)| index).collect()
}

pub(super) fn fold(output: &str) -> String {
    let lines: Vec<_> = output.lines().collect();
    let empty = target_empty_results(&lines);
    if !empty.iter().any(|(_, filtered, _)| *filtered) {
        return output.to_string();
    }
    let summary = summary(empty.len());
    let mut skip = vec![false; lines.len()];
    for &(index, _, start) in &empty {
        skip[index] = true;
        skip[start] = true;
    }
    let first = empty[0].0;
    let mut result = Vec::new();
    for (index, line) in lines.iter().enumerate() {
        if index == first {
            result.push(summary.as_str());
        }
        if !skip[index] {
            result.push(*line);
        }
    }
    result.join("\n")
}

#[cfg(test)]
mod tests {
    use crate::compress::cargo::CargoCompressor;
    use crate::compress::Compressor;

    #[test]
    fn cargo_test_folds_filtered_targets_and_keeps_real_results() {
        let empty = |name: &str, counts: &str| {
            format!(
            "     Running tests/{name}.rs (target/debug/deps/{name}-123)\n\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; {counts}; finished in 0.00s\n\n"
        )
        };
        let mut output = empty("filtered_a", "0 ignored; 0 measured; 8 filtered out");
        output.push_str(&empty("empty", "0 ignored; 0 measured; 0 filtered out"));
        output.push_str(&empty(
            "filtered_b",
            "0 ignored; 0 measured; 3 filtered out",
        ));
        output.push_str("     Running tests/passes.rs (target/debug/deps/passes-123)\n\nrunning 73 tests\ntest result: ok. 73 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n");
        output.push_str("     Running tests/passes2.rs (target/debug/deps/passes2-123)\n\nrunning 38 tests\ntest result: ok. 38 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n");
        output.push_str("     Running tests/failure.rs (target/debug/deps/failure-123)\n\nrunning 1 test\ntest broken ... FAILED\n\nfailures:\n\n---- broken stdout ----\nthread 'broken' panicked at src/lib.rs:1:1:\nbroken\n\nfailures:\n    broken\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\nerror: test failed, to rerun pass `--test failure`\n");
        let result = CargoCompressor.compress_with_exit_code("cargo test", &output, Some(101));
        let text = &result.text;
        println!("{text}");
        assert!(
            text.contains("test result: ok. 0 passed; 0 failed (3 test targets ran no tests)"),
            "{text}"
        );
        assert!(
            text.contains("test result: ok. 73 passed; 0 failed"),
            "{text}"
        );
        assert!(
            text.contains("test result: ok. 38 passed; 0 failed"),
            "{text}"
        );
        assert!(
            text.contains("test result: FAILED. 0 passed; 1 failed"),
            "{text}"
        );
        assert!(
            text.find("test result: FAILED.") < text.find("test result: ok. 73 passed"),
            "{text}"
        );
        assert!(
            !text.contains("filtered_a") && !text.contains("filtered_b"),
            "{text}"
        );
        assert!(
            !text.contains("8 filtered out") && !text.contains("3 filtered out"),
            "{text}"
        );
    }

    #[test]
    fn cargo_test_folds_short_filtered_output_but_not_ordinary_empty_output() {
        let filtered = "     Running tests/a.rs (target/debug/deps/a-123)\n\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 19 filtered out; finished in 0.00s\n";
        let result = CargoCompressor.compress_with_exit_code("cargo test", filtered, Some(0));
        assert_eq!(
            result.text,
            "test result: ok. 0 passed; 0 failed (1 test targets ran no tests)"
        );
        let empty = filtered.replace("19 filtered out", "0 filtered out");
        assert_eq!(
            CargoCompressor
                .compress_with_exit_code("cargo test", &empty, Some(0))
                .text,
            empty
        );
    }

    #[test]
    fn cargo_test_fold_keeps_failed_and_unparseable_results() {
        let output = "running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.00s\n\
test result: FAILED. 0 passed; 0 failed; 0 ignored; 0 measured; 1 filtered out; finished in 0.00s\n\
test result: ok. 0 passed; 0 failed; unknown ignored; 0 measured; 2 filtered out; finished in 0.00s";
        let result = super::fold(output);
        assert!(result.contains("(1 test targets ran no tests)"), "{result}");
        assert!(
            result.contains("test result: FAILED. 0 passed; 0 failed"),
            "{result}"
        );
        assert!(result.contains("unknown ignored"), "{result}");
    }

    #[test]
    fn cargo_test_fold_keeps_results_without_a_target_start() {
        let isolated = "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 11 filtered out; finished in 0.00s";
        assert_eq!(super::fold(isolated), isolated);
        let output = format!("{isolated}\nrunning 0 tests\n{isolated}");
        let folded = super::fold(&output);
        assert_eq!(
            folded,
            format!(
                "{isolated}\ntest result: ok. 0 passed; 0 failed (1 test targets ran no tests)"
            )
        );
        let indices = super::folded_results(&output, &folded);
        assert_eq!(indices, [2].into_iter().collect());
    }

    #[test]
    fn cargo_test_fold_keeps_header_only_results() {
        let result = "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 11 filtered out; finished in 0.00s";
        let output = format!("     Running tests/a.rs (target/debug/deps/a-123)\n{result}\n   Doc-tests example\n{result}");
        assert_eq!(super::fold(&output), output);
    }

    #[test]
    fn cargo_test_fold_resumes_after_uncertain_runs() {
        let empty = "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 11 filtered out; finished in 0.00s";
        let nested = format!("running 2 tests\nrunning 0 tests\n{empty}");
        let mismatch = format!("running 1 test\n{empty}");
        let clean = format!("running 0 tests\n{empty}");
        let raw = format!("{nested}\n{clean}\n{mismatch}\n{clean}");
        let expected = format!("{nested}\ntest result: ok. 0 passed; 0 failed (2 test targets ran no tests)\n{mismatch}");
        assert_eq!(super::fold(&raw), expected);
    }

    #[test]
    fn cargo_test_fold_handles_real_separately_captured_streams() {
        // Captured with `cargo test --locked -p aft-secret-rules -- __aft_filter_no_match__`;
        // The workspace path is redacted and the trailing blank line is removed.
        let stdout = include_str!("fixtures/cargo-filter-real.stdout.txt");
        let stderr = include_str!("fixtures/cargo-filter-real.stderr.txt");
        let starts: Vec<_> = stdout
            .lines()
            .filter(|line| line.starts_with("running "))
            .collect();
        let results: Vec<_> = stdout
            .lines()
            .filter(|line| line.starts_with("test result:"))
            .collect();
        let headers: Vec<_> = stderr
            .lines()
            .filter(|line| super::super::cargo_test_binary_header(line).is_some())
            .collect();
        assert!(starts.len() >= 3, "{stdout}");
        assert_eq!(starts.len(), results.len());
        assert_eq!(headers.len(), results.len(), "{stderr}");
        let mut interleaved = String::new();
        for ((start, result), header) in starts.iter().zip(&results).zip(&headers) {
            interleaved.push_str(&format!("{start}\n{header}\n{result}\n"));
        }
        for raw in [
            format!("{stdout}\n{stderr}"),
            format!("{stderr}\n{stdout}"),
            interleaved,
        ] {
            let folded = super::fold(&raw);
            let summary = format!("({} test targets ran no tests)", results.len());
            assert!(folded.contains(&summary), "{folded}");
            assert_eq!(super::folded_results(&raw, &folded).len(), results.len());
            assert!(
                !folded.lines().any(|line| line.starts_with("running ")),
                "{folded}"
            );
            for header in &headers {
                assert!(folded.lines().any(|line| line == *header), "{folded}");
            }
            let compressed = CargoCompressor.compress_with_exit_code(
                "cargo test --locked -p aft-secret-rules -- __aft_filter_no_match__",
                &raw,
                Some(0),
            );
            assert!(compressed.text.contains(&summary), "{}", compressed.text);
        }
    }

    #[test]
    fn cargo_test_fold_keeps_child_results_in_failed_output() {
        let before = "running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 0.01s";
        let after = "running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 19 filtered out; finished in 0.02s";
        let child_result = "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 99 filtered out; finished in 0.04s";
        for stream in ["stdout", "stderr"] {
            for prefix in [
                "",
                "failures:\n    child\n",
                "     Running tests/child.rs (target/debug/deps/child-123)\n",
            ] {
                let captured = format!("{prefix}running 0 tests\n{child_result}");
                let failed = format!("     Running tests/parent.rs (target/debug/deps/parent-123)\n\nrunning 1 test\ntest broken ... FAILED\n\nfailures:\n\n---- broken {stream} ----\n{captured}\n\nfailures:\n    broken\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.03s");
                let raw = format!("{before}\n{failed}\n{after}");
                let expected = raw
                    .replace(
                        before,
                        "test result: ok. 0 passed; 0 failed (2 test targets ran no tests)",
                    )
                    .replace(&format!("\n{after}"), "");
                let folded = super::fold(&raw);
                assert_eq!(folded, expected, "{stream}: {prefix:?}");
                let indices = super::folded_results(&raw, &folded);
                let lines: Vec<_> = raw.lines().collect();
                assert_eq!(indices.len(), 2);
                assert!(indices.iter().all(|&index| lines[index] != child_result));
            }
        }
    }

    #[test]
    fn cargo_test_fold_keeps_incomplete_captured_output() {
        let raw = "running 1 test\ntest broken ... FAILED\n\nfailures:\n\n---- broken stdout ----\n     Running tests/child.rs (target/debug/deps/child-123)\nrunning 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 4 filtered out; finished in 0.00s";
        assert_eq!(super::fold(raw), raw);
    }

    #[test]
    fn cargo_test_fold_survives_the_registry_check_on_a_failed_run() {
        let empty = "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 9 filtered out; finished in 0.00s\n\n";
        let failed = "running 1 test\ntest broken ... FAILED\n\nfailures:\n\n---- broken stdout ----\nthread 'broken' panicked at src/lib.rs:1:1:\nbroken\n\nfailures:\n    broken\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n";
        let raw = format!("{}{failed}{}", empty.repeat(30), empty.repeat(30));
        let result = crate::compress::compress_with_registry_exit_code(
            "cargo test broken",
            &raw,
            Some(101),
            &crate::compress::toml_filter::build_registry(
                crate::compress::builtin_filters::ALL,
                None,
                None,
            ),
        );
        assert!(
            result.text.contains("(60 test targets ran no tests)")
                && result.text.contains("FAILED. 0 passed; 1 failed")
                && !result.text.contains("9 filtered out"),
            "{}",
            result.text
        );
        let wrong_count = result.text.replace("(60 test", "(59 test");
        assert!(!super::super::failure_summary_preserved(&raw, &wrong_count));
    }

    #[test]
    fn cargo_test_fold_preserves_failed_show_output_boundaries() {
        let before = "     Running tests/before.rs (target/debug/deps/before-123)\n\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 7 filtered out; finished in 0.01s\n\n";
        let after = "     Running tests/after.rs (target/debug/deps/after-123)\n\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 19 filtered out; finished in 0.02s\n\n";
        let failed = "     Running tests/mixed.rs (target/debug/deps/mixed-123)\n\nrunning 2 tests\ntest passed ... ok\ntest broken ... FAILED\n\nsuccesses:\n\n---- passed stdout ----\npassed output\nrunning 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 99 filtered out; finished in 0.04s\n\nsuccesses:\n    passed\n\nfailures:\n\n---- broken stdout ----\nthread 'broken' panicked at src/lib.rs:1:1:\nbroken output\n\nfailures:\n    broken\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.03s\n\n";
        let raw = format!(
            "{}{failed}{}error: test failed, to rerun pass `--test mixed`\n",
            before.repeat(8),
            after.repeat(9)
        );
        let result = crate::compress::compress_with_registry_exit_code(
            "cargo test --no-fail-fast -- --show-output",
            &raw,
            Some(101),
            &crate::compress::toml_filter::build_registry(
                crate::compress::builtin_filters::ALL,
                None,
                None,
            ),
        );
        let text = &result.text;
        assert!(text.contains("(17 test targets ran no tests)"), "{text}");
        assert!(
            text.contains("thread 'broken' panicked at src/lib.rs:1:1:"),
            "{text}"
        );
        assert!(
            text.contains("test result: FAILED. 1 passed; 1 failed"),
            "{text}"
        );
        assert!(text.contains("passed output"), "{text}");
        assert!(text.contains("99 filtered out"), "{text}");
        assert!(
            !text.contains("7 filtered out") && !text.contains("19 filtered out"),
            "{text}"
        );
        assert!(
            super::super::failure_summary_preserved(&raw, text),
            "{text}"
        );
    }

    #[test]
    fn cargo_test_fold_keeps_a_captured_child_run_in_successful_output() {
        let empty = "running 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.00s";
        let shown = |child: &str| {
            format!(
                "running 1 test\ntest parent ... ok\n\nsuccesses:\n\n---- parent stdout ----\n{child}\nafter the child\n\n\nsuccesses:\n    parent\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.10s\n"
            )
        };
        let folded = "test result: ok. 0 passed; 0 failed (1 test targets ran no tests)";
        let parent = shown(empty);
        assert_eq!(super::fold(&parent), parent);
        assert_eq!(
            super::fold(&format!("{parent}\n{empty}")),
            format!("{parent}\n\n{folded}")
        );
        // A child that died before its result must not hide the parent's,
        // even when both ran the same number of tests.
        let parent =
            shown("     Running tests/child.rs (target/debug/deps/child-123)\n\nrunning 1 test");
        assert_eq!(
            super::fold(&format!("{parent}\n{empty}")),
            format!("{parent}\n\n{folded}")
        );
    }

    #[test]
    fn cargo_test_fold_keeps_targets_with_ignored_or_measured_results() {
        let ignored = "running 2 tests\ntest result: ok. 0 passed; 0 failed; 2 ignored; 0 measured; 3 filtered out; finished in 0.00s";
        let measured = "running 1 test\ntest result: ok. 0 passed; 0 failed; 0 ignored; 1 measured; 3 filtered out; finished in 0.00s";
        let empty = "running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.00s";
        assert_eq!(
            super::fold(&format!("{ignored}\n{empty}\n{measured}")),
            format!("{ignored}\ntest result: ok. 0 passed; 0 failed (1 test targets ran no tests)\n{measured}")
        );
    }
}
