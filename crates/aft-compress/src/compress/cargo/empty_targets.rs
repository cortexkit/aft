use std::collections::HashSet;

use super::{failure_list_headers, success_output_mask, LibtestEvent};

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

/// The empty result lines of `raw` that `compressed` states as one folded
/// line. Empty when that line is missing or its count is wrong.
pub(super) fn folded_results<'a>(raw: &'a str, compressed: &str) -> HashSet<&'a str> {
    let lines: Vec<_> = raw.lines().collect();
    let successes = success_output_mask(&lines, &failure_list_headers(&lines));
    let empty: Vec<_> = lines
        .iter()
        .zip(&successes)
        .filter(|(line, masked)| !**masked && filtered_empty_result(line).is_some())
        .map(|(line, _)| line.trim())
        .collect();
    let expected = summary(empty.len());
    if empty.is_empty() || !compressed.lines().any(|line| line.trim() == expected) {
        return HashSet::new();
    }
    empty.into_iter().collect()
}

pub(super) fn fold(output: &str) -> String {
    let lines: Vec<_> = output.lines().collect();
    let headers = failure_list_headers(&lines);
    let successes = success_output_mask(&lines, &headers);
    let mut indices = Vec::new();
    let mut has_filtered = false;
    for (index, line) in lines.iter().enumerate() {
        if !successes[index] {
            if let Some(filtered) = filtered_empty_result(line) {
                indices.push(index);
                has_filtered |= filtered;
            }
        }
    }
    if !has_filtered {
        return output.to_string();
    }
    let summary = summary(indices.len());
    let mut skip = vec![false; lines.len()];
    for &index in &indices {
        skip[index] = true;
        if let Some(previous) = (0..index).rev().find(|&i| !lines[i].trim().is_empty()) {
            if matches!(
                LibtestEvent::parse(lines[previous]),
                Some(LibtestEvent::Start(0))
            ) {
                skip[previous] = true;
            }
        }
    }
    let first = indices[0];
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
        let output = "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 3 filtered out; finished in 0.00s\n\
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
