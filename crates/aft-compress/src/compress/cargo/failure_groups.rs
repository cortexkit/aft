use std::collections::{HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::{failure_report::Failure, libtest_stdout_name};
use crate::compress::generic::floor_char_boundary;
use crate::compress::line_cut::{omitted_marker, truncated_marker};

pub(super) const SAME_CAUSE_PLACEHOLDER: &str =
    "Same cause in {count} more tests: {names}. The task's raw output lists all of them.";
const SAMPLE_NAMES: usize = 2;
/// Most tests of one group whose own location and message are listed, and the
/// most bytes of each message.
const FOLDED_TESTS_SHOWN: usize = 5;
const FOLDED_MESSAGE_BYTES: usize = 240;
const MAX_PANIC_KEY_BYTES: usize = 8 * 1024;
const BACKTRACE_HINT: &str =
    "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace";
const SHORT_BACKTRACE_END: &str =
    "note: Some details are omitted, run with `RUST_BACKTRACE=full` for a verbose backtrace.";

pub(super) fn is_repeat_line(line: &str) -> bool {
    let (prefix, rest) = SAME_CAUSE_PLACEHOLDER.split_once("{count}").unwrap();
    let (_, suffix) = rest.split_once("{names}").unwrap();
    line.starts_with(prefix) && line.ends_with(suffix)
}

pub(super) struct FailureGroup<'a, 'lines> {
    pub section: &'lines [&'a str],
    pub repeats: Vec<&'a str>,
    /// Location and first message line of each test in `repeats`.
    details: Vec<(&'a str, String)>,
}

impl FailureGroup<'_, '_> {
    pub fn repeat_line(&self) -> Option<String> {
        if self.repeats.is_empty() {
            return None;
        }
        let names: Vec<_> = self.repeats.iter().copied().take(SAMPLE_NAMES).collect();
        let omitted = self.repeats.len() - names.len();
        let mut sample = names.join(", ");
        if omitted != 0 {
            sample.push_str(&format!(", and {omitted} more"));
        }
        Some(
            SAME_CAUSE_PLACEHOLDER
                .replace("{count}", &self.repeats.len().to_string())
                .replace("{names}", &sample),
        )
    }

    /// Where and how the repeats failed. Grouping ignores numbers and paths, so
    /// their messages can differ from the shown one in just those. Tests that
    /// add a new location or message are listed before ones that repeat it.
    pub fn repeat_details(&self) -> Vec<String> {
        let mut seen = HashSet::new();
        let (new, repeated): (Vec<usize>, Vec<usize>) =
            (0..self.details.len()).partition(|&index| seen.insert(&self.details[index]));
        let mut shown: Vec<usize> = new
            .into_iter()
            .chain(repeated)
            .take(FOLDED_TESTS_SHOWN)
            .collect();
        shown.sort_unstable();
        let mut lines: Vec<String> = shown
            .iter()
            .map(|&index| {
                let (location, message) = &self.details[index];
                let mut message = message.clone();
                if message.len() > FOLDED_MESSAGE_BYTES {
                    let end = floor_char_boundary(&message, FOLDED_MESSAGE_BYTES);
                    let end = aft_base::text_boundary::preserve_token_boundaries(
                        message.as_bytes(),
                        0..end,
                        FOLDED_MESSAGE_BYTES,
                    )
                    .end;
                    let marker = truncated_marker(message.len() - end);
                    message.replace_range(end.., &marker);
                }
                format!("  {} at {location}: {message}", self.repeats[index])
            })
            .collect();
        let omitted = self.details.len() - shown.len();
        if omitted > 0 {
            lines.push(format!("  {}", omitted_marker(omitted, "tests")));
        }
        lines
    }
}

pub(super) fn group_failures<'a, 'lines>(
    failures: &[Failure<'a, 'lines>],
) -> Vec<FailureGroup<'a, 'lines>> {
    // The same name can occur in two binaries. Keep both occurrences visible
    // instead of sampling names that do not identify which binary failed.
    let mut names = HashSet::new();
    let ambiguous: HashSet<_> = failures
        .iter()
        .map(|failure| failure.name)
        .filter(|name| !names.insert(*name))
        .collect();
    let mut groups: Vec<FailureGroup<'a, 'lines>> = Vec::new();
    let mut by_cause = HashMap::new();
    for failure in failures {
        let Some(section) = failure.section else {
            continue;
        };
        let name = failure.name;
        if let Some((panic, key)) = (!ambiguous.contains(name))
            .then(|| parse_panic(section))
            .flatten()
            .and_then(|panic| panic.key().map(|key| (panic, key)))
        {
            let first = *by_cause.entry(key).or_insert(groups.len());
            if first < groups.len() {
                groups[first].repeats.push(name);
                groups[first].details.push(panic.site_and_first_line());
                continue;
            }
        }
        groups.push(FailureGroup {
            section,
            repeats: Vec::new(),
            details: Vec::new(),
        });
    }
    groups
}

pub(super) fn panic_line(section: &[&str]) -> Option<usize> {
    section
        .iter()
        .position(|line| line.trim_start().starts_with("thread '") && line.contains(" panicked at"))
}

#[derive(Debug, PartialEq, Eq, Hash)]
struct PanicKey<'a> {
    message: String,
    location: Option<&'a str>,
}

/// The only panic of a failure section.
struct Panic<'a> {
    location: &'a str,
    message: String,
    traced: bool,
}

impl<'a> Panic<'a> {
    fn key(&self) -> Option<PanicKey<'a>> {
        normalized_key(&self.message, self.location, self.traced)
    }

    fn site_and_first_line(&self) -> (&'a str, String) {
        let first = self.message.lines().find(|line| !line.trim().is_empty());
        (self.location, first.unwrap_or_default().trim().to_string())
    }
}

#[cfg(test)]
fn panic_key<'a>(section: &[&'a str]) -> Option<PanicKey<'a>> {
    parse_panic(section)?.key()
}

fn parse_panic<'a>(section: &[&'a str]) -> Option<Panic<'a>> {
    let panic = panic_line(section)?;
    let before = &section[..panic];
    let before = match before.split_first() {
        Some((heading, rest)) if libtest_stdout_name(heading).is_some() => rest,
        _ => before,
    };
    let header = section[panic].trim_end();
    let tail = &section[panic + 1..];
    // Bound the captured tail before parsing or normalizing it. A prefix is
    // not enough to decide that two panics have the same cause.
    let mut bytes = 0usize;
    for line in tail {
        bytes = bytes.saturating_add(line.len()).saturating_add(1);
        if bytes > MAX_PANIC_KEY_BYTES {
            return None;
        }
    }
    // Output before the panic may explain it, and a second panic has its own
    // message and site. A key for a single panic cannot represent either.
    if before.iter().any(|line| !line.trim().is_empty()) || panic_line(tail).is_some() {
        return None;
    }
    let backtrace = tail.iter().position(|line| *line == "stack backtrace:");
    let tail = if let Some(start) = backtrace {
        // A later panic or other output might explain the failure. Only drop
        // the trace from the key when it is the entire tail of the block.
        if !is_backtrace_tail(&tail[start + 1..]) {
            return None;
        }
        &tail[..start]
    } else {
        tail
    };
    if let Some((_, inline)) = header.split_once(" panicked at '") {
        let (message, location) = inline.rsplit_once("', ")?;
        // The inline header already contains the message. Do not ignore
        // captured output after it, apart from Rust's exact backtrace hint.
        if tail
            .iter()
            .any(|line| !line.trim().is_empty() && (backtrace.is_some() || *line != BACKTRACE_HINT))
        {
            return None;
        }
        return Some(Panic {
            location,
            message: message.to_string(),
            traced: backtrace.is_some(),
        });
    }
    let (location, message) = if header.ends_with(" panicked at") {
        (tail.first()?.trim(), &tail[1..])
    } else {
        (header.split_once(" panicked at ")?.1, tail)
    };
    // Do not mistake unrelated captured stdout for a panic message.
    let location = location.strip_suffix(':')?;
    // Strip the test harness's trailing blank separators and Rust's exact
    // backtrace hint. Interior blank lines and custom notes can be meaningful.
    let last = message.iter().rposition(|line| !line.is_empty())?;
    let message = &message[..=last];
    let message = message.strip_suffix(&[BACKTRACE_HINT]).unwrap_or(message);
    Some(Panic {
        location,
        message: message.join("\n"),
        traced: backtrace.is_some(),
    })
}

fn is_backtrace_tail(lines: &[&str]) -> bool {
    let mut lines = lines.iter().copied().filter(|line| !line.trim().is_empty());
    if !lines
        .next()
        .is_some_and(|line| line.starts_with(' ') && line.trim_start().starts_with("0: "))
    {
        return false;
    }
    while let Some(line) = lines.next() {
        if line == SHORT_BACKTRACE_END {
            return lines.next().is_none();
        }
        if !line.starts_with(' ') {
            return false;
        }
        let line = line.trim_start();
        if !line.starts_with("at ")
            && !line.split_once(": ").is_some_and(|(index, _)| {
                !index.is_empty() && index.bytes().all(|byte| byte.is_ascii_digit())
            })
        {
            return false;
        }
    }
    true
}

fn normalized_key<'a>(message: &str, location: &'a str, traced: bool) -> Option<PanicKey<'a>> {
    // Split from the right so drive letters and other colons in paths survive.
    let (file_line, column) = location.rsplit_once(':')?;
    let (file, line) = file_line.rsplit_once(':')?;
    if file.trim().is_empty()
        || [line, column]
            .iter()
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_digit()))
        || message.trim().is_empty()
        || message.len() > MAX_PANIC_KEY_BYTES
    {
        return None;
    }
    // Generic messages do not explain why the test failed. Traced panics
    // also need the exact site because their frames are not part of the key.
    let location = (traced || is_generic_panic(message)).then_some(location);
    let message = normalize(message);
    let bytes = message
        .len()
        .saturating_add(location.map_or(0, |site| site.len() + 1));
    (bytes <= MAX_PANIC_KEY_BYTES).then_some(PanicKey { message, location })
}

fn is_generic_panic(message: &str) -> bool {
    let message = message.trim();
    if matches!(
        message,
        "called `Option::unwrap()` on a `None` value"
            | "attempt to add with overflow"
            | "attempt to subtract with overflow"
            | "attempt to multiply with overflow"
            | "attempt to divide with overflow"
            | "attempt to calculate the remainder with overflow"
            | "attempt to negate with overflow"
            | "attempt to shift right with overflow"
            | "attempt to shift left with overflow"
            | "attempt to divide by zero"
            | "attempt to calculate the remainder with a divisor of zero"
            | "explicit panic"
            | "not yet implemented"
            | "not implemented"
            | "internal error: entered unreachable code"
    ) {
        return true;
    }
    let mut nonblank = message
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let Some(first) = nonblank.next() else {
        return false;
    };
    [
        "called `Result::unwrap()` on an `Err` value:",
        "called `Result::unwrap_err()` on an `Ok` value:",
        "called `Result::expect_err()` on an `Ok` value:",
        "index out of bounds:",
        "assertion failed: ",
    ]
    .iter()
    .any(|prefix| first.starts_with(prefix))
        || (first.starts_with("assertion `")
            && first.ends_with(" failed")
            && nonblank.all(|line| line.starts_with("left:") || line.starts_with("right:")))
}

fn normalize(message: &str) -> String {
    static PATH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r#"(?x) "(?:[A-Za-z]:[\\/]|[\\/]|\.{1,2}[\\/])[^"\r\n]+""#,
            r#"| `(?:[A-Za-z]:[\\/]|[\\/]|\.{1,2}[\\/])[^`\r\n]+`"#,
            r#"| (?:[A-Za-z]:)?[\\/]+[\w.~%-]+(?:[\\/]+[\w.~%-]+)*"#,
            r#"| [\w.~%-]+(?:[\\/]+[\w.~%-]+)+"#,
        ))
        .expect("valid panic path pattern")
    });
    static VOLATILE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?i)\b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b",
            r"|\b0x[0-9a-f]+\b|\b[0-9a-f]{8,}\b",
            r"|(?:\.tmp|\b(?:tmp|temp)[-_.])[a-z0-9_-]+\b",
            r"|[0-9]+(?:\.[0-9]+)*",
        ))
        .expect("valid panic value pattern")
    });
    let paths = PATH.replace_all(message, "<path>");
    VOLATILE.replace_all(&paths, "<value>").into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_worker_panics_with_distinct_parent_failures_are_not_grouped() {
        let raw = "running 2 tests\nfailures:\n\n\
            ---- first stdout ----\n\
            thread '<unnamed>' panicked at 'worker failed', src/lib.rs:5:9\n\
            thread 'first' panicked at 'access denied', src/lib.rs:8:9\n\n\
            ---- second stdout ----\n\
            thread '<unnamed>' panicked at 'worker failed', src/lib.rs:5:9\n\
            thread 'second' panicked at 'connection refused', src/lib.rs:8:9\n\n\
            failures:\n    first\n    second\n\n\
            test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let out = super::super::compress_test(raw, Some(101)).text;
        assert!(out.contains("access denied"), "{out}");
        assert!(out.contains("connection refused"), "{out}");
        assert!(!out.contains("Same cause in"), "{out}");
    }

    #[test]
    fn untraced_unwrap_panics_at_distinct_sites_are_not_grouped() {
        let raw = "running 2 tests\nfailures:\n\n\
            ---- first stdout ----\nthread 'first' (199) panicked at src/lib.rs:5:9:\n\
            called `Option::unwrap()` on a `None` value\n\n\
            ---- second stdout ----\nthread 'second' (200) panicked at src/lib.rs:8:9:\n\
            called `Option::unwrap()` on a `None` value\n\n\
            failures:\n    first\n    second\n\n\
            test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let out = super::super::compress_test(raw, Some(101)).text;
        assert!(out.contains("panicked at src/lib.rs:5:9:"), "{out}");
        assert!(out.contains("panicked at src/lib.rs:8:9:"), "{out}");
        assert!(!out.contains("Same cause in"), "{out}");
    }

    #[test]
    fn untraced_custom_panics_at_distinct_sites_still_group() {
        let raw = "running 2 tests\nfailures:\n\n\
            ---- first stdout ----\nthread 'first' (199) panicked at src/lib.rs:5:9:\n\
            not yet implemented: LDAP authentication is unavailable\n\n\
            ---- second stdout ----\nthread 'second' (200) panicked at src/lib.rs:8:9:\n\
            not yet implemented: LDAP authentication is unavailable\n\n\
            failures:\n    first\n    second\n\n\
            test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let out = super::super::compress_test(raw, Some(101)).text;
        assert!(
            out.contains("not yet implemented: LDAP authentication is unavailable"),
            "{out}"
        );
        assert!(out.contains("Same cause in 1 more tests: second."), "{out}");
        assert!(!out.contains("panicked at src/lib.rs:8:9:"), "{out}");
        assert!(
            out.contains("\n  second at src/lib.rs:8:9: not yet implemented: LDAP"),
            "{out}"
        );
    }

    fn failures_with_statuses(statuses: &[usize]) -> String {
        let mut raw = format!("running {} tests\nfailures:\n\n", statuses.len());
        for (index, status) in statuses.iter().enumerate() {
            raw.push_str(&format!(
                "---- case_{index} stdout ----\nthread 'case_{index}' ({index}) panicked at src/case_{status}.rs:{status}:9:\nrequest failed with status {status}\n\n"
            ));
        }
        raw.push_str("failures:\n");
        for index in 0..statuses.len() {
            raw.push_str(&format!("    case_{index}\n"));
        }
        raw + &format!(
            "\ntest result: FAILED. 0 passed; {} failed; 0 ignored; 0 measured; 0 filtered out\n",
            statuses.len()
        )
    }

    #[test]
    fn grouped_failures_show_each_tests_location_and_message() {
        let raw = failures_with_statuses(&[404, 500, 502]);
        let out = super::super::compress_test(&raw, Some(101)).text;
        assert!(
            out.contains(
                "request failed with status 404\nSame cause in 2 more tests: case_1, case_2. The task's raw output lists all of them.\n  case_1 at src/case_500.rs:500:9: request failed with status 500\n  case_2 at src/case_502.rs:502:9: request failed with status 502\nfailures:"
            ),
            "{out}"
        );
        assert!(super::super::failure_summary_preserved(&raw, &out));
    }

    #[test]
    fn a_large_group_lists_the_differing_tests_first_and_counts_the_rest() {
        let mut statuses = vec![404; 40];
        statuses[30] = 500;
        let raw = failures_with_statuses(&statuses);
        let out = super::super::compress_test(&raw, Some(101)).text;
        assert!(
            out.contains("  case_30 at src/case_500.rs:500:9: request failed with status 500\n  ... 34 tests omitted ...\n"),
            "{out}"
        );
        assert_eq!(
            out.matches(" at src/case_404.rs:404:9: ").count(),
            4,
            "{out}"
        );
    }

    #[test]
    fn generic_std_panics_keep_the_exact_site_in_legacy_headers() {
        for message in [
            "called `Option::unwrap()` on a `None` value",
            "called `Result::unwrap()` on an `Err` value: 42",
            "called `Result::unwrap_err()` on an `Ok` value: 42",
            "called `Result::expect_err()` on an `Ok` value: 42",
            "index out of bounds: the len is 1 but the index is 2",
            "attempt to calculate the remainder with overflow",
            "explicit panic",
            "not yet implemented",
            "not implemented",
            "internal error: entered unreachable code",
            "assertion failed: values.is_empty()",
        ] {
            let first = format!(r"thread 'first' panicked at '{message}', C:\code\lib.rs:5:9");
            let second = format!(r"thread 'second' panicked at '{message}', C:\code\lib.rs:5:19");
            assert_ne!(
                panic_key(&[&first]).expect("first panic key"),
                panic_key(&[&second]).expect("second panic key"),
                "{message}"
            );
        }
    }

    #[test]
    fn unparseable_panic_sites_have_no_grouping_key() {
        for header in [
            "thread 'first' panicked at src/lib.rs:5:",
            "thread 'first' panicked at src/lib.rs:unknown:9:",
            "thread 'first' panicked at :5:9:",
        ] {
            assert_eq!(panic_key(&[header, "specific failure"]), None, "{header}");
        }
        let legacy = "thread 'first' panicked at 'specific failure', src/lib.rs:5";
        assert_eq!(panic_key(&[legacy]), None, "{legacy}");
    }

    #[test]
    fn distinct_panic_causes_after_a_blank_line_are_not_grouped() {
        let raw = "running 2 tests\nfailures:\n\n\
            ---- first stdout ----\nthread 'first' (199) panicked at src/lib.rs:5:9:\n\
            command failed:\n\nstderr: access denied\n\n\
            ---- second stdout ----\nthread 'second' (200) panicked at src/lib.rs:5:9:\n\
            command failed:\n\nstderr: connection refused\n\n\
            failures:\n    first\n    second\n\n\
            test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out\n";
        let out = super::super::compress_test(raw, Some(101)).text;
        assert!(out.contains("stderr: access denied"), "{out}");
        assert!(out.contains("stderr: connection refused"), "{out}");
        assert!(!out.contains("Same cause in"), "{out}");

        let same_cause = raw.replace("connection refused", "access denied");
        let out = super::super::compress_test(&same_cause, Some(101)).text;
        assert!(out.contains("Same cause in 1 more tests: second."), "{out}");
    }

    #[test]
    fn panic_key_keeps_custom_notes() {
        let mut section = [
            "thread 'first' panicked at src/lib.rs:5:9:",
            "command failed:",
            "note: access denied",
            BACKTRACE_HINT,
        ];
        let first = panic_key(&section).expect("message key");
        section[2] = "note: connection refused";
        assert_ne!(Some(first), panic_key(&section));
    }

    #[test]
    fn oversized_panics_have_no_grouping_key() {
        let line = "x".repeat(MAX_PANIC_KEY_BYTES / 2);
        let mut section = vec![
            "thread 'first' panicked at src/lib.rs:5:9:",
            "command failed:",
        ];
        assert!(panic_key(&section).is_some());
        section.extend(["", &line, &line]);
        assert_eq!(panic_key(&section), None);

        let inline = format!(
            "thread 'first' panicked at '{}', src/lib.rs:5:9",
            line.repeat(3)
        );
        assert_eq!(panic_key(&[&inline]), None);

        let expands_after_normalization = "1 ".repeat(MAX_PANIC_KEY_BYTES / 4);
        assert_eq!(panic_key(&[section[0], &expands_after_normalization]), None);
    }

    #[test]
    fn normalizes_paths_numbers_hex_and_temporary_names() {
        let first = r#"cannot open "C:\Temp Folder\case.json": attempt 12 id 0xabc123 temp .tmpKb98fc at target/scratch\\shared-4688-0 (digest deadbeef)"#;
        let other = r#"cannot open "/tmp/some folder/other.json": attempt 42 id 0xffff temp .tmpZum0fh at target/scratch\\shared-8029-11 (digest cafef00d)"#;
        assert_eq!(normalize(first), normalize(other));
        assert_ne!(normalize(first), normalize(&other.replace("open", "write")));
        assert_eq!(
            normalize("worker 173 has UUID 59b08fca-b8be-4321-9ae3-ca2decdee1ae"),
            normalize("worker 96 has UUID 4bf70a2d-fe3a-4491-a88f-116b14d1b4ef"),
        );
    }

    #[test]
    fn panic_key_ignores_location_but_keeps_multiline_reason() {
        let first = [
            "---- first stdout ----",
            "thread 'first' (199) panicked at src/a.rs:1:2:",
            "called unwrap with value 142",
            "reason: access denied",
            "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace",
        ];
        let mut other = [
            "---- second stdout ----",
            "thread 'second' panicked at",
            r"src\b.rs:5:9:",
            "called unwrap with value 87",
            "reason: access denied",
        ];
        let key = panic_key(&first).expect("message key");
        assert_eq!(Some(&key), panic_key(&other).as_ref());
        other[4] = "reason: directory is missing";
        assert_ne!(Some(key), panic_key(&other));
        assert_eq!(panic_key(&first[..2]), None);
    }

    #[test]
    fn generic_assertion_keeps_call_site() {
        let mut section = [
            "---- first stdout ----",
            "thread 'first' panicked at src/a.rs:1:2:",
            "assertion `left == right` failed",
            "  left: 1",
            " right: 2",
        ];
        let first = panic_key(&section).expect("assertion key");
        section[1] = "thread 'other' panicked at src/a.rs:1:2:";
        section[3] = "  left: 42";
        assert_eq!(Some(&first), panic_key(&section).as_ref());
        section[1] = "thread 'unrelated' panicked at src/b.rs:5:7:";
        assert_ne!(Some(first), panic_key(&section));
    }

    #[test]
    fn assertions_in_one_worker_backtrace_keep_distinct_call_sites() {
        // The worker closure has two assert_eq!(1, 2) calls in different branches.
        let raw = "running 2 tests
test first ... FAILED
test second ... FAILED

failures:

---- first stdout ----

thread '<unnamed>' (23) panicked at src/lib.rs:4:13:
assertion `left == right` failed
  left: 1
 right: 2
stack backtrace:
   0: __rustc::rust_begin_unwind
   1: core::panicking::assert_failed::<i32, i32>
   2: repro::worker::{closure#0}
             at ./src/lib.rs:4:13
note: Some details are omitted, run with `RUST_BACKTRACE=full` for a verbose backtrace.

---- second stdout ----

thread '<unnamed>' (25) panicked at src/lib.rs:6:13:
assertion `left == right` failed
  left: 1
 right: 2
stack backtrace:
   0: __rustc::rust_begin_unwind
   1: core::panicking::assert_failed::<i32, i32>
   2: repro::worker::{closure#0}
             at ./src/lib.rs:6:13
note: Some details are omitted, run with `RUST_BACKTRACE=full` for a verbose backtrace.

failures:
    first
    second

test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out
";
        let out = super::super::compress_test(raw, Some(101)).text;
        assert!(out.contains("panicked at src/lib.rs:4:13:"), "{out}");
        assert!(out.contains("panicked at src/lib.rs:6:13:"), "{out}");
        assert!(!out.contains("Same cause in"), "{out}");

        let same_call_site = raw
            .replace(
                "panicked at src/lib.rs:6:13:",
                "panicked at src/lib.rs:4:13:",
            )
            .replace(
                "2: repro::worker::{closure#0}\n             at ./src/lib.rs:6:13",
                "2: repro::different_caller\n             at ./src/other.rs:9:1",
            );
        let out = super::super::compress_test(&same_call_site, Some(101)).text;
        assert!(out.contains("Same cause in 1 more tests: second."), "{out}");
    }

    #[test]
    fn inline_panic_with_backtrace_keeps_exact_column() {
        let mut section = [
            "thread 'first' panicked at 'request denied', src/lib.rs:4:13",
            "stack backtrace:",
            "   0: repro::worker",
        ];
        let first = panic_key(&section).expect("inline panic key");
        section[0] = "thread 'second' panicked at 'request denied', src/lib.rs:4:17";
        assert_ne!(first, panic_key(&section).expect("inline panic key"));
    }

    #[test]
    fn inline_panic_with_assertion_output_is_not_grouped() {
        let section = [
            "thread 'first' panicked at 'worker failed', src/lib.rs:4:13",
            BACKTRACE_HINT,
            "assertion `left == right` failed",
            "  left: access denied",
            " right: success",
        ];
        let key = panic_key(&section[..1]).expect("inline panic key");
        assert_eq!(panic_key(&section[..2]), Some(key));
        assert_eq!(panic_key(&section), None);
    }

    #[test]
    fn modern_panics_in_one_section_are_not_grouped() {
        let section = [
            "thread '<unnamed>' panicked at src/lib.rs:4:13:",
            "worker failed",
            "thread 'first' panicked at src/lib.rs:17:9:",
            "assertion failed: request.is_ok()",
            "stack backtrace:",
            "   0: repro::parent",
        ];
        assert!(panic_key(&section[..2]).is_some());
        assert_eq!(panic_key(&section[..4]), None);
        assert_eq!(panic_key(&section), None);
    }

    #[test]
    fn panic_with_assertion_output_before_it_is_not_grouped() {
        let mut section = [
            "---- first stdout ----",
            "assertion failed: request.is_ok()",
            "thread 'first' panicked at src/lib.rs:17:9:",
            "worker failed to finish",
        ];
        assert_eq!(panic_key(&section), None);
        section[1] = "";
        assert!(panic_key(&section).is_some());
    }

    #[test]
    fn panic_with_output_after_backtrace_is_not_grouped() {
        let mut section = [
            "thread '<unnamed>' panicked at src/lib.rs:4:13:",
            "command failed",
            "stack backtrace:",
            "   0: repro::worker",
            SHORT_BACKTRACE_END,
            "thread 'first' panicked at src/lib.rs:17:9:",
            "worker failed to finish",
            "stack backtrace:",
            "   0: repro::parent",
        ];
        assert!(panic_key(&section[..5]).is_some());
        assert_eq!(panic_key(&section), None);
        section[5] = "assertion failed: request.is_ok()";
        assert_eq!(panic_key(&section[..6]), None);

        section[4] = "at this point, another worker reported a different error";
        assert_eq!(panic_key(&section[..5]), None);
    }
}
