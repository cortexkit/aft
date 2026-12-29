use serde_json::Value;

use crate::compress::generic::{dedup_consecutive, middle_truncate, strip_ansi, GenericCompressor};
use crate::compress::json_shape::Key;
use crate::compress::{CompressionResult, Compressor, OutputProbe};

const MAX_LINES: usize = 400;
const MAX_JSON_FAILURES: usize = 20;
const MAX_JSON_ERROR_LINES: usize = 20;

pub struct PlaywrightCompressor;

#[derive(Debug)]
struct PlaywrightFailure {
    file: String,
    line: Option<u64>,
    title: String,
    error: String,
}

impl Compressor for PlaywrightCompressor {
    fn matches(&self, command: &str) -> bool {
        command_tokens(command).any(|token| token == "playwright")
    }

    fn compress_with_exit_code(
        &self,
        command: &str,
        output: &str,
        exit_code: Option<i64>,
    ) -> CompressionResult {
        self.compress_with_output_probe(command, &OutputProbe::new(output), exit_code)
    }

    fn matches_output(&self, output: &str) -> bool {
        output
            .lines()
            .any(|line| is_playwright_running_signature(line.trim_start()))
            || looks_like_playwright_json_output(output)
    }

    fn matches_output_probe(&self, probe: &OutputProbe<'_>) -> bool {
        let output = probe.output();
        output
            .lines()
            .any(|line| is_playwright_running_signature(line.trim_start()))
            || (output.trim_start().starts_with('{')
                && probe
                    .json_shape()
                    .is_some_and(|shape| shape.has(&[Key::Stats, Key::Suites])))
    }

    fn compress_with_output_probe(
        &self,
        _command: &str,
        probe: &OutputProbe<'_>,
        exit_code: Option<i64>,
    ) -> CompressionResult {
        let compressed = compress_playwright_probed(probe);
        if matches!(exit_code, Some(code) if code != 0) && is_success_summary(&compressed) {
            GenericCompressor::compress_output(probe.output()).into()
        } else {
            compressed
        }
    }

    fn compress_output_probe_match(
        &self,
        probe: &OutputProbe<'_>,
        exit_code: Option<i64>,
    ) -> CompressionResult {
        self.compress_with_output_probe("", probe, exit_code)
    }
}

fn is_success_summary(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.starts_with("playwright:")
        || (lower.contains(" tests: ") && lower.contains(" passed") && lower.contains("0 failed"))
}

fn looks_like_playwright_json_output(output: &str) -> bool {
    let trimmed = output.trim_start();
    if !trimmed.starts_with('{') {
        return false;
    }
    super::parse_json_tree(trimmed).is_some_and(|value| looks_like_playwright_json_value(&value))
}

fn looks_like_playwright_json_value(value: &Value) -> bool {
    value.get("stats").is_some() && value.get("suites").is_some()
}

fn is_playwright_running_signature(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("Running ") else {
        return false;
    };
    let mut parts = rest.split_whitespace();
    let Some(test_count) = parts.next() else {
        return false;
    };
    if test_count.parse::<usize>().is_err() {
        return false;
    }
    if !matches!(parts.next(), Some("test" | "tests")) {
        return false;
    }
    if parts.next() != Some("using") {
        return false;
    }
    let Some(worker_count) = parts.next() else {
        return false;
    };
    if worker_count.parse::<usize>().is_err() {
        return false;
    }
    matches!(parts.next(), Some("worker" | "workers"))
}

#[cfg(test)]
fn compress_playwright(output: &str) -> CompressionResult {
    compress_playwright_probed(&OutputProbe::new(output))
}

fn compress_playwright_probed(probe: &OutputProbe<'_>) -> CompressionResult {
    let output = probe.output();
    if output.trim_start().starts_with('{') {
        if let Some(compressed) = probe.json().and_then(compress_json) {
            return finish(&compressed);
        }
        return GenericCompressor::compress_output(output).into();
    }

    finish(&compress_text(output))
}

fn command_tokens(command: &str) -> impl Iterator<Item = String> + '_ {
    command
        .split_whitespace()
        .map(|token| token.trim_matches(|ch| matches!(ch, '\'' | '"')))
        .map(|token| {
            token
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(token)
                .trim_end_matches(".cmd")
                .to_string()
        })
}

fn compress_json(value: &Value) -> Option<String> {
    value.get("suites")?.as_array()?;
    let stats = value.get("stats")?;
    let passed = number_field(stats, "expected")?;
    let failed = number_field(stats, "unexpected")?;
    // The reporter can record a run-wide error outside the test suites.
    if value
        .get("errors")
        .is_some_and(|errors| !errors.as_array().is_some_and(Vec::is_empty))
    {
        return None;
    }
    let [flaky, skipped] =
        ["flaky", "skipped"].map(|field| number_field(stats, field).unwrap_or(0));
    let total = passed + failed + flaky + skipped;
    let failures = json_failures(value);

    let mut summary = format!("{total} tests: {passed} passed, {failed} failed");
    for (count, label) in [(flaky, "flaky"), (skipped, "skipped")] {
        if count > 0 {
            summary.push_str(&format!(", {count} {label}"));
        }
    }
    let mut lines = vec![summary];
    for failure in failures.iter().take(MAX_JSON_FAILURES) {
        lines.push(String::new());
        let location = match failure.line {
            Some(line) => format!("{}:{line}", failure.file),
            None => failure.file.clone(),
        };
        lines.push(format!("[{location}] {}", failure.title));
        for line in first_error_lines(&failure.error, MAX_JSON_ERROR_LINES) {
            lines.push(format!("  {line}"));
        }
    }
    if failures.len() > MAX_JSON_FAILURES {
        lines.push(format!(
            "+{} more failures",
            failures.len() - MAX_JSON_FAILURES
        ));
    }

    Some(lines.join("\n"))
}

fn json_failures(value: &Value) -> Vec<PlaywrightFailure> {
    let mut failures = Vec::new();
    for suite in value
        .get("suites")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        collect_suite_failures(suite, None, &mut failures);
    }
    failures
}

fn collect_suite_failures(
    suite: &Value,
    inherited_file: Option<&str>,
    failures: &mut Vec<PlaywrightFailure>,
) {
    let suite_file = string_field(suite, "file").or(inherited_file);

    for spec in suite
        .get("specs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let title = string_field(spec, "title").unwrap_or("failed test");
        let line = number_field(spec, "line").or_else(|| number_field(spec, "column"));
        let mut spec_file = string_field(spec, "file").or(suite_file);
        let mut spec_line = line;

        for test in spec
            .get("tests")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if !is_failed_test(test) {
                continue;
            }
            spec_file = string_field(test, "file").or(spec_file);
            spec_line = number_field(test, "line").or(spec_line);

            for result in test
                .get("results")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if !is_failed_result(result) {
                    continue;
                }
                let error = result_error(result).unwrap_or_else(|| "Test failed".to_string());
                failures.push(PlaywrightFailure {
                    file: spec_file.unwrap_or("<unknown>").to_string(),
                    line: spec_line,
                    title: title.to_string(),
                    error,
                });
            }
        }
    }

    for child in suite
        .get("suites")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        collect_suite_failures(child, suite_file, failures);
    }
}

fn is_failed_test(test: &Value) -> bool {
    matches!(
        string_field(test, "status"),
        Some("unexpected" | "failed" | "timedOut" | "interrupted")
    ) || test
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(is_failed_result)
}

fn is_failed_result(result: &Value) -> bool {
    matches!(
        string_field(result, "status"),
        Some("failed" | "timedOut" | "interrupted")
    ) || result.get("error").is_some()
        || result
            .get("errors")
            .and_then(Value::as_array)
            .is_some_and(|errors| !errors.is_empty())
}

fn result_error(result: &Value) -> Option<String> {
    result
        .get("error")
        .and_then(error_message)
        .or_else(|| {
            result
                .get("errors")
                .and_then(Value::as_array)
                .and_then(|errors| errors.iter().find_map(error_message))
        })
        .or_else(|| string_field(result, "errorMessage").map(ToString::to_string))
}

fn error_message(value: &Value) -> Option<String> {
    value.as_str().map(ToString::to_string).or_else(|| {
        string_field(value, "message")
            .or_else(|| string_field(value, "value"))
            .map(ToString::to_string)
    })
}

fn compress_text(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let mut kept = Vec::new();
    let mut passed = None;
    let mut duration = None;
    let mut has_failures = false;
    let mut unknown_output = false;
    let mut index = 0;

    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim_start();

        // "Running 5 tests" says how many started, not how many passed.
        if is_playwright_running_signature(trimmed) || is_passing_test_line(trimmed) {
            index += 1;
            continue;
        }

        if is_failure_heading(trimmed) {
            has_failures = true;
            while index < lines.len() {
                let current = lines[index];
                let current_trimmed = current.trim_start();
                if !kept.is_empty()
                    && (is_summary_line(current_trimmed) || is_passing_test_line(current_trimmed))
                {
                    break;
                }
                kept.push(current.to_string());
                index += 1;
            }
            continue;
        }

        if is_summary_line(trimmed) {
            if trimmed.contains("failed") {
                has_failures = true;
            }
            if let Some(count) = summary_count(trimmed, "passed") {
                passed = Some(count);
                duration = parse_parenthesized_duration(trimmed).or(duration);
            }
            kept.push(line.to_string());
        } else if !trimmed.is_empty() {
            unknown_output = true;
        }

        index += 1;
    }

    // Skipped and flaky counts have their own summary lines. Only a run that
    // printed nothing but its passed count fits the one-line form.
    if !has_failures && kept.len() == 1 {
        if let Some(passed) = passed {
            if unknown_output {
                return GenericCompressor::compress_output(output);
            }
            return match duration {
                Some(duration) => format!("playwright: {passed} tests passed ({duration})"),
                None => format!("playwright: {passed} tests passed"),
            };
        }
    }

    if kept.is_empty() {
        return GenericCompressor::compress_output(output);
    }
    kept.join("\n")
}

fn is_passing_test_line(trimmed: &str) -> bool {
    trimmed.starts_with('✓') || trimmed.starts_with("✔")
}

fn is_failure_heading(trimmed: &str) -> bool {
    let Some((prefix, rest)) = trimmed.split_once(')') else {
        return false;
    };
    !prefix.is_empty() && prefix.chars().all(|ch| ch.is_ascii_digit()) && rest.contains('›')
}

fn is_summary_line(trimmed: &str) -> bool {
    (trimmed.chars().next().is_some_and(|ch| ch.is_ascii_digit())
        && (trimmed.contains(" failed")
            || trimmed.contains(" passed")
            || trimmed.contains(" skipped")
            || trimmed.contains(" flaky")))
        || (trimmed.starts_with('[') && trimmed.contains('›'))
}

fn parse_parenthesized_duration(line: &str) -> Option<String> {
    let start = line.rfind('(')?;
    let end = line[start + 1..].find(')')? + start + 1;
    Some(line[start + 1..end].to_string())
}

fn summary_count(trimmed: &str, word: &str) -> Option<usize> {
    let mut parts = trimmed.split_whitespace();
    let count = parts.next()?.parse().ok()?;
    if parts.next()? == word {
        Some(count)
    } else {
        None
    }
}

fn first_error_lines(message: &str, max: usize) -> Vec<String> {
    message
        .lines()
        .take(max)
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .map(ToString::to_string)
        .collect()
}

fn string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn number_field(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

fn finish(input: &str) -> CompressionResult {
    let stripped = strip_ansi(input);
    let deduped = dedup_consecutive(&stripped);
    middle_truncate(&deduped, 64 * 1024, 32 * 1024, 32 * 1024)
        .map_text(|text| crate::compress::line_cut::cap_text_head_tail(text, MAX_LINES))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passed_summary_does_not_hide_other_output() {
        let output = "Running 1 test using 1 worker\n  ✓ 1 sign-in.spec.ts:1 › works\n[WebServer] proxy unexpectedly closed\n  1 passed (1.0s)\n";
        assert!(compress_text(output).contains("proxy unexpectedly closed"));
    }

    #[test]
    fn playwright_json_does_not_infer_zero_failures_from_missing_results() {
        for output in [
            r#"{"stats":{},"suites":[],"diagnostic":"runner inactive"}"#,
            r#"{"stats":{"expected":0,"unexpected":0},"suites":[],"errors":[{"message":"runner inactive"}]}"#,
        ] {
            assert!(compress_playwright(output).contains("runner inactive"));
        }
    }

    #[test]
    fn matches_playwright_token_anywhere_and_rejects_substrings() {
        let compressor = PlaywrightCompressor;
        assert!(compressor.matches("playwright test"));
        assert!(compressor.matches("npx playwright test"));
        assert!(compressor.matches("pnpm exec playwright test"));
        assert!(compressor.matches("bun run playwright"));
        assert!(compressor.matches("./node_modules/.bin/playwright test"));
        assert!(!compressor.matches("playwright-runner test"));
        assert!(!compressor.matches("/tmp/not-playwright-output.log"));
        assert!(!compressor.matches("npm test"));
    }

    #[test]
    fn text_happy_path_drops_passing_tests_and_preserves_summary() {
        let output = r#"Running 4 tests using 2 workers

  ✓  1 [chromium] › example.spec.ts:5:1 › has title (2.3s)
  ✓  2 [chromium] › example.spec.ts:9:1 › get started link (1.8s)
  ✓  3 [chromium] › nav.spec.ts:3:1 › navigates (1.2s)
  ✓  4 [chromium] › auth.spec.ts:7:1 › logs out (1.0s)

  4 passed (6.3s)
"#;

        let compressed = compress_playwright(output);

        assert_eq!(compressed, "playwright: 4 tests passed (6.3s)");
        assert!(!compressed.contains("has title"));
    }

    #[test]
    fn text_failure_path_preserves_detail_verbatim_and_summary() {
        let failure = r#"  1) auth.spec.ts:12:1 › login flow ─────────────────────────

    Error: expect(received).toBe(expected)

    Expected: "Welcome"
    Received: undefined

       12 |   await page.click('text=Sign in');
       13 |   const title = await page.locator('h1').textContent();
    >  14 |   expect(title).toBe('Welcome');
          |                  ^

      at /tests/auth.spec.ts:14:18"#;
        let output = format!(
            "Running 3 tests using 1 workers\n  ✓  1 [chromium] › a.spec.ts:1:1 › passes (1s)\n  ✘  2 [chromium] › auth.spec.ts:12:1 › login flow (5.1s)\n\n{failure}\n\n  1 failed\n    [chromium] › auth.spec.ts:12:1 › login flow\n  2 passed (7.1s)\n"
        );

        let compressed = compress_playwright(&output);

        assert!(compressed.contains(failure));
        assert!(compressed.contains("1 failed"));
        assert!(compressed.contains("2 passed (7.1s)"));
        assert!(!compressed.contains("a.spec.ts:1:1 › passes"));
    }

    #[test]
    fn large_text_input_compresses_below_half_and_keeps_summary() {
        let mut output = String::from("Running 500 tests using 8 workers\n");
        for index in 1..=500 {
            output.push_str(&format!(
                "  ✓  {index} [chromium] › spec{index}.ts:1:1 › passes {index} (10ms)\n"
            ));
        }
        output.push_str("\n  500 passed (5.0s)\n");

        let compressed = compress_playwright(&output);

        assert!(compressed.len() < output.len() / 2);
        assert_eq!(compressed, "playwright: 500 tests passed (5.0s)");
    }

    #[test]
    fn skipped_and_flaky_tests_are_not_counted_as_passed() {
        let skipped =
            "Running 5 tests using 1 worker\n\n  -  1 a.spec.ts:3:5 › one\n\n  5 skipped\n";
        assert_eq!(compress_playwright(skipped), "  5 skipped");

        let mixed = "Running 3 tests using 1 worker\n  ✓  1 a.spec.ts:3:5 › one (1s)\n\n  1 flaky\n    a.spec.ts:4:5 › two\n  1 skipped\n  1 passed (2.0s)\n";
        assert_eq!(
            compress_playwright(mixed),
            "  1 flaky\n  1 skipped\n  1 passed (2.0s)"
        );

        let json = r#"{"stats":{"expected":0,"unexpected":0,"flaky":1,"skipped":5},"suites":[]}"#;
        assert_eq!(
            compress_playwright(json),
            "6 tests: 0 passed, 0 failed, 1 flaky, 5 skipped"
        );
    }

    #[test]
    fn json_reporter_summarizes_and_extracts_failures() {
        let output = r#"{"stats":{"expected":12,"unexpected":1,"duration":15300},"suites":[{"title":"auth","file":"auth.spec.ts","specs":[{"title":"login flow","ok":false,"line":12,"tests":[{"status":"unexpected","results":[{"status":"failed","error":{"message":"Error: expect(received).toBe(expected)\nExpected: \"Welcome\"\nReceived: undefined"}}]}]},{"title":"has title","ok":true,"tests":[{"status":"expected","results":[{"status":"passed"}]}]}]}]}"#;

        let compressed = compress_playwright(output);

        assert!(compressed.starts_with("13 tests: 12 passed, 1 failed"));
        assert!(compressed.contains("[auth.spec.ts:12] login flow"));
        assert!(compressed.contains("  Error: expect(received).toBe(expected)"));
        assert!(
            compressed.contains("Expected: \\\"Welcome\\\"")
                || compressed.contains("Expected: \"Welcome\"")
        );
        assert!(!compressed.contains("has title"));
        assert!(!compressed.trim_start().starts_with('{'));
    }
}
