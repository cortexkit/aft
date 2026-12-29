use std::collections::{HashMap, HashSet};

type Line<'a> = (usize, &'a str);

pub struct WrapperFailure<'a> {
    pub verdict: Line<'a>,
    pub reason: [Option<Line<'a>>; 2],
}

/// A broad search for words like "failed" is useful for rescuing diagnostics,
/// but it also matches prose and test names. Give priority only to verdicts
/// written as status lines, not to everything that mentions a failure.
pub fn scan<'a>(lines: impl IntoIterator<Item = &'a str>) -> Vec<WrapperFailure<'a>> {
    let mut failures = Vec::new();
    let mut reason = [None, None];
    for (index, line) in lines.into_iter().enumerate() {
        let trimmed = line.trim();
        let (marked, status) = without_banner(trimmed);
        if is_script_verdict(status, marked) {
            failures.push(WrapperFailure {
                verdict: (index, line),
                reason,
            });
            reason = [None, None];
        } else if marked || is_runner_boundary(status) {
            reason = [None, None];
        } else if !status.is_empty() && !is_passing_line(status) {
            reason = [reason[1], Some((index, line))];
        }
    }
    failures
}

fn without_banner(line: &str) -> (bool, &str) {
    ["==>", "-->", ">>>"]
        .into_iter()
        .find_map(|prefix| line.strip_prefix(prefix))
        .map_or((false, line), |rest| (true, rest.trim_start()))
}

fn is_script_verdict(line: &str, marked: bool) -> bool {
    let is_failure = |word: &str| {
        ["fail", "failed", "failure"]
            .iter()
            .any(|outcome| word.eq_ignore_ascii_case(outcome))
    };
    if let Some((head, tail)) = line.split_once(':') {
        if is_failure(head)
            || matches!(head, "ERROR" | "FATAL")
            || (marked && head.eq_ignore_ascii_case("error"))
        {
            return true;
        }
        if head
            .rsplit_once(' ')
            .is_some_and(|(label, word)| is_failure(word) && is_banner_name(label))
        {
            return true;
        }
        if !head.is_empty()
            && head
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
            && is_failure(tail.trim())
        {
            return true;
        }
    }
    if let Some((status, _)) = line.strip_prefix('[').and_then(|line| line.split_once(']')) {
        return is_failure(status) || status.eq_ignore_ascii_case("error");
    }
    if marked
        && line
            .split_once(' ')
            .is_some_and(|(word, _)| is_failure(word))
    {
        return true;
    }
    let (label, status) = line.rsplit_once(' ').unwrap_or(("", line));
    is_failure(status.trim_end_matches(['.', '!'])) && (marked || is_banner_name(label))
}

fn is_banner_name(label: &str) -> bool {
    label
        .bytes()
        .try_fold(false, |has_letter, byte| match byte {
            b'A'..=b'Z' => Some(true),
            b'0'..=b'9' | b' ' | b'-' | b'_' => Some(has_letter),
            _ => None,
        })
        == Some(true)
}

fn is_runner_boundary(line: &str) -> bool {
    [
        "RUN: ",
        "SKIP: ",
        "=== RUN ",
        "test result:",
        "cargo test total:",
        "Summary [",
        "[raw failure lines preserved by AFT]",
        "...<truncated ",
    ]
    .iter()
    .any(|prefix| line.starts_with(prefix))
}

/// Successful status lines cannot explain a later failure, even when their
/// description contains the word "fail". The same goes for a line that only
/// announces a check.
pub fn is_passing_line(line: &str) -> bool {
    let (_, line) = without_banner(line);
    line.starts_with(['✓', '✔', '√'])
        || [
            "ok:",
            "ok ",
            "ok\t",
            "PASS:",
            "PASS ",
            "PASS\t",
            "PASSED:",
            "[PASS]",
            "[PASSED]",
            "[OK]",
            "--- PASS:",
            "(pass) ",
            "SELF-TEST PASSED:",
            "RUN: ",
        ]
        .iter()
        .any(|prefix| line.starts_with(prefix))
        || matches!(line, "ok" | "PASS" | "PASSED")
        || [" PASS", " PASSED", " ... ok", " ... ignored"]
            .iter()
            .any(|suffix| line.ends_with(suffix))
        || (line.ends_with(" ok") && !reports_an_error(line))
        || ([" checks passed", " tests passed"]
            .iter()
            .any(|suffix| line.ends_with(suffix))
            && !counts_problems(line))
        || ["0 failed", "0 failures"].iter().any(|suffix| {
            line.strip_suffix(suffix).is_some_and(|prefix| {
                prefix
                    .chars()
                    .next_back()
                    .is_none_or(|last| !last.is_ascii_alphanumeric() && last != '_')
                    && !counts_problems(prefix)
            })
        })
}

/// "Error: Network response was not ok" ends like a passed check.
fn reports_an_error(line: &str) -> bool {
    ["not ok", "n't ok", "never ok"]
        .iter()
        .any(|ending| line.ends_with(ending))
        || [
            "rror:",
            "xception:",
            "FATAL",
            "atal:",
            "ssertion",
            "panicked",
        ]
        .iter()
        .any(|sign| line.contains(sign))
}

/// Whether a summary names a number of failures or errors other than zero.
fn counts_problems(line: &str) -> bool {
    let mut words = line
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|word| !word.is_empty())
        .peekable();
    while let Some(word) = words.next() {
        let counted =
            word.bytes().all(|byte| byte.is_ascii_digit()) && word.bytes().any(|byte| byte != b'0');
        if counted
            && words.peek().is_some_and(|next| {
                ["fail", "error"].iter().any(|problem| {
                    next.get(..problem.len())
                        .is_some_and(|start| start.eq_ignore_ascii_case(problem))
                })
            })
        {
            return true;
        }
    }
    false
}

/// Built-in non-Cargo test runners spell named failure rows differently
/// from script verdicts. The cap reserves those names alongside script names.
pub fn is_runner_failure(line: &str) -> bool {
    let line = line.trim_start();
    line.starts_with(['✗', '✘', '×'])
        || ["--- FAIL: ", "(fail) ", "FAIL ", "FAILED ", "FAIL\t"]
            .iter()
            .any(|prefix| line.starts_with(prefix))
}

/// Keep the wrapper's lines when an extractor kept only its runner's report.
/// Leave complete blocks alone; moving them would change the stream ending or
/// detach them from any extra explanation the extractor happened to keep.
pub(super) fn restore(raw: &str, shortened: &mut String) {
    if raw == shortened.as_str() {
        return;
    }
    let failures = scan(raw.lines());
    if failures.is_empty() {
        return;
    }
    let shown: HashSet<_> = shortened.lines().map(str::trim).collect();
    let mut missing = failures
        .into_iter()
        .filter(|failure| {
            !shown.contains(failure.verdict.1.trim())
                || failure
                    .reason
                    .iter()
                    .flatten()
                    .any(|&(_, line)| !shown.contains(line.trim()))
        })
        .peekable();
    if missing.peek().is_none() {
        return;
    }
    let mut prefix = String::new();
    let mut replacements = HashMap::new();
    for failure in missing {
        let verdict = failure.verdict.1.trim();
        let mut block = String::new();
        for (_, line) in failure
            .reason
            .into_iter()
            .flatten()
            .chain([failure.verdict])
        {
            block.push_str(line);
            block.push('\n');
        }
        if shown.contains(verdict) {
            replacements.entry(verdict).or_insert(block);
        } else {
            prefix.push_str(&block);
        }
    }
    for line in shortened.split_inclusive('\n') {
        if let Some(block) = replacements.remove(line.trim()) {
            prefix.push_str(&block);
        } else {
            prefix.push_str(line);
        }
    }
    *shortened = prefix;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compress::{compress_with_registry_exit_code, toml_filter::FilterRegistry};

    #[test]
    fn scan_keeps_a_reason_instead_of_neighboring_passes() {
        let output = include_str!("../../tests/fixtures/wrapped-gate/script-failed.txt");
        let failures = scan(output.lines());
        assert_eq!(failures.len(), 1);
        assert_eq!(
            failures[0].verdict.1,
            "==> FAIL: nounset scripts fail closed on EXIT (exit 1)"
        );
        let reasons: Vec<_> = failures[0]
            .reason
            .iter()
            .flatten()
            .map(|(_, line)| *line)
            .collect();
        assert_eq!(reasons, [
            "scripts/lib/x11-ignored-fixture.sh: source fail-closed-exit.sh and trap fail_closed_exit on EXIT",
            "fail-closed EXIT scan: 85 shell files, 39 nounset/EXIT scripts",
        ]);
    }

    #[test]
    fn passing_lines_and_failure_mentions_are_not_script_verdicts() {
        let output = "==> RUN: nounset scripts fail closed on EXIT\n\
            ok: a nonzero exit keeps its status after cleanup\n\
            ok: empty arrays fail closed on Bash 3 and succeed on newer Bash\n\
            test trim_fails_on_invalid_input ... ok\n\
            rollback on failure ok\n\
            0 failed\n\
            PASS\n\
            SELF-TEST PASSED: default mode collects both halves and reports a runner connection failure\n";
        let verdicts: Vec<_> = scan(output.lines())
            .into_iter()
            .map(|f| f.verdict.1)
            .collect();
        assert!(
            verdicts.is_empty(),
            "unexpected script verdicts: {verdicts:?}"
        );
        let output = format!(
            "config.ini: expected owner app, found root\n{output}PASS\n[FAIL] check ownership\n"
        );
        let failures = scan(output.lines());
        assert_eq!(failures.len(), 1);
        assert_eq!(failures[0].reason, [None, None]);
        assert!(is_passing_line(
            "fast-gate phase tests: 29 checks, 0 failures"
        ));
        for failed in [
            "fast-gate phase tests: 29 checks, 10 failures",
            "Error: Network response was not ok",
            "assertion failed: status should be ok",
            "TypeError: expected ok",
            "1 failed, 5 tests passed",
            "3 errors, 0 failed",
        ] {
            assert!(!is_passing_line(failed), "{failed}");
        }
        for passed in [
            "lint: ok",
            "0 errors, 0 failed",
            "0 failed, 5 tests passed",
            "==> RUN: scripts fail closed on EXIT",
        ] {
            assert!(is_passing_line(passed), "{passed}");
        }
    }

    #[test]
    fn wrapped_pytest_keeps_the_script_reason_as_well_as_the_failed_test() {
        let output = "config.ini: expected owner app, found root\n\
            [FAIL] check ownership\n\
            SELF-TEST PASSED: default mode collects both halves and reports a runner connection failure\n\
            =========================== short test summary info ============================\n\
            FAILED tests/test_config.py::test_defaults - AssertionError: missing default\n\
            ============================== 1 failed in 0.02s ===============================\n";
        let result = compress_with_registry_exit_code(
            "make check",
            output,
            Some(1),
            &FilterRegistry::default(),
        );
        assert!(
            result
                .text
                .contains("config.ini: expected owner app, found root\n[FAIL] check ownership"),
            "{}",
            result.text
        );
        assert!(result
            .text
            .contains("FAILED tests/test_config.py::test_defaults"));
        assert!(!result.text.contains("SELF-TEST PASSED"));
    }

    #[test]
    fn an_error_that_ends_in_ok_stays_in_a_failed_run() {
        let output = format!(
            "{}Error: Network response was not ok\n{}test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
            "fetching part\n".repeat(40),
            "cleaning up\n".repeat(40),
        );
        let result = compress_with_registry_exit_code(
            "make check",
            &output,
            Some(1),
            &FilterRegistry::default(),
        );
        assert!(
            result.text.contains("Error: Network response was not ok"),
            "{}",
            result.text
        );
    }

    #[test]
    fn passed_wrapped_cargo_output_is_unchanged() {
        let output = "==> PASS: lint (1s)\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let result = compress_with_registry_exit_code(
            "make check",
            output,
            Some(0),
            &FilterRegistry::default(),
        );
        assert_eq!(result.text.as_bytes(), output.as_bytes());
    }
}
