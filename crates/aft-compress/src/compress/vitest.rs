use serde_json::Value;

use crate::compress::caps::{cap_classified_blocks, ClassifiedBlock, DropClass};
use crate::compress::generic::{dedup_consecutive, strip_ansi, GenericCompressor};
use crate::compress::json_shape::Key;
use crate::compress::test_reports::{
    below_script_banner, requested_report, TestRunner, UnknownLines,
};
use crate::compress::{CompressionResult, Compressor, OutputProbe};

pub struct VitestCompressor;

#[derive(Debug)]
struct Failure {
    name: String,
    messages: Vec<String>,
}

impl Compressor for VitestCompressor {
    fn matches(&self, command: &str) -> bool {
        command_tokens(command).any(|token| matches!(token.as_str(), "vitest" | "jest"))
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
        looks_like_vitest_output(output)
            || looks_like_jest_output(output)
            || looks_like_jest_json_output(output)
    }

    fn matches_output_probe(&self, probe: &OutputProbe<'_>) -> bool {
        let output = probe.output();
        looks_like_vitest_output(output)
            || looks_like_jest_output(output)
            || (output.trim_start().starts_with('{')
                && probe
                    .json_shape()
                    .is_some_and(|shape| shape.has(&[Key::NumTotalTests, Key::TestResults])))
    }

    fn compress_output_match_with_exit_code(
        &self,
        output: &str,
        exit_code: Option<i64>,
    ) -> CompressionResult {
        self.compress_output_probe_match(&OutputProbe::new(output), exit_code)
    }

    fn compress_with_output_probe(
        &self,
        command: &str,
        probe: &OutputProbe<'_>,
        exit_code: Option<i64>,
    ) -> CompressionResult {
        requested_report(TestRunner::JavaScript, command, probe.output(), exit_code)
            .unwrap_or_else(|| compress_test_runner_probed(command, probe, UnknownLines::Drop))
    }

    fn compress_output_probe_match(
        &self,
        probe: &OutputProbe<'_>,
        exit_code: Option<i64>,
    ) -> CompressionResult {
        let has_failures = probe
            .output()
            .lines()
            .any(|line| is_fail_line(line.trim_start()));
        let unknown = UnknownLines::of_wrapped_run(exit_code, has_failures);
        if looks_like_jest_output(probe.output()) {
            compress_test_runner_probed("jest", probe, unknown)
        } else {
            compress_test_runner_probed("vitest", probe, unknown)
        }
    }
}

fn looks_like_vitest_output(output: &str) -> bool {
    let mut has_test_files = false;
    let mut has_duration = false;
    for line in output.lines() {
        let trimmed = line.trim_start();
        has_test_files |= trimmed.starts_with("Test Files ");
        has_duration |= trimmed.starts_with("Duration ");
    }
    has_test_files && has_duration
}

fn looks_like_jest_output(output: &str) -> bool {
    let mut has_test_suites = false;
    let mut has_tests = false;
    for line in output.lines() {
        let trimmed = line.trim_start();
        has_test_suites |= trimmed.starts_with("Test Suites: ");
        has_tests |= trimmed.starts_with("Tests: ");
    }
    has_test_suites && has_tests
}

fn looks_like_jest_json_output(output: &str) -> bool {
    let trimmed = output.trim_start();
    if !trimmed.starts_with('{') {
        return false;
    }
    super::parse_json_tree(trimmed).is_some_and(|value| looks_like_jest_json_value(&value))
}

fn looks_like_jest_json_value(value: &Value) -> bool {
    value.get("numTotalTests").is_some() && value.get("testResults").is_some()
}

fn compress_test_runner_probed(
    command: &str,
    probe: &OutputProbe<'_>,
    unknown: UnknownLines,
) -> CompressionResult {
    let output = probe.output();
    if output.trim_start().starts_with('{') {
        let report = probe.json().and_then(|value| compress_json(command, value));
        if let Some(compressed) = report {
            return finish(compressed);
        }
        return GenericCompressor::compress_output(output).into();
    }

    finish(match unknown {
        UnknownLines::Drop => compress_text(output, unknown),
        UnknownLines::Keep => compress_text(below_script_banner(output), unknown),
    })
}

fn command_tokens(command: &str) -> impl Iterator<Item = String> + '_ {
    command
        .split_whitespace()
        .map(|token| token.trim_matches(|ch| matches!(ch, '\'' | '"')))
        .filter(|token| !matches!(*token, "npx" | "pnpm" | "yarn" | "bun" | "bunx"))
        .map(|token| {
            token
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(token)
                .trim_end_matches(".cmd")
                .to_string()
        })
}

fn compress_json(command: &str, value: &Value) -> Option<CompressionResult> {
    // Both runners also print JSON that reports no run, such as the settings
    // `jest --showConfig` asks for.
    if !looks_like_jest_json_value(value) {
        return None;
    }
    value.get("testResults")?.as_array()?;
    let total = number_field(value, "numTotalTests")?;
    let passed = number_field(value, "numPassedTests")?;
    let failed = number_field(value, "numFailedTests")?;
    if failed == 0 && value.get("success").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let failures = json_failures(value);
    let runner = runner_name(command);

    let mut blocks = vec![ClassifiedBlock::unclassified(format!(
        "{runner}: {passed} pass, {failed} fail (out of {total})"
    ))];
    if failures.is_empty() {
        return Some(CompressionResult::new(
            blocks
                .into_iter()
                .map(|block| block.text)
                .collect::<Vec<_>>()
                .join("\n"),
        ));
    }

    for failure in failures {
        let mut lines = vec![format!("FAIL {}", failure.name)];
        for message in &failure.messages {
            lines.push(format!("  {message}"));
        }
        blocks.push(ClassifiedBlock::new(DropClass::Failure, lines.join("\n")));
    }

    let capped = cap_classified_blocks(blocks);
    Some(CompressionResult::with_class_drops(
        capped.text,
        capped.dropped_by_class,
    ))
}

fn json_failures(value: &Value) -> Vec<Failure> {
    let mut failures = Vec::new();
    for suite in value
        .get("testResults")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let suite_name = string_field(suite, "name").unwrap_or("<unknown>");
        let mut suite_had_assertion = false;
        for assertion in suite
            .get("assertionResults")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            suite_had_assertion = true;
            if string_field(assertion, "status") != Some("failed") {
                continue;
            }
            let full_name = string_field(assertion, "fullName")
                .or_else(|| string_field(assertion, "title"))
                .unwrap_or("failed test")
                .trim();
            failures.push(Failure {
                name: format_failure_name(suite_name, full_name),
                messages: failure_messages(assertion),
            });
        }
        if !suite_had_assertion && string_field(suite, "status") == Some("failed") {
            failures.push(Failure {
                name: suite_name.to_string(),
                messages: suite
                    .get("message")
                    .and_then(Value::as_str)
                    .map(first_message_lines)
                    .unwrap_or_default(),
            });
        }
    }
    failures
}

fn format_failure_name(suite_name: &str, full_name: &str) -> String {
    let suite_name = trim_workspace_path(suite_name);
    if full_name.is_empty() {
        suite_name.to_string()
    } else {
        format!("{suite_name} > {full_name}")
    }
}

fn trim_workspace_path(path: &str) -> &str {
    path.rsplit_once('/').map_or(path, |(_, file)| file)
}

fn failure_messages(assertion: &Value) -> Vec<String> {
    let messages: Vec<String> = assertion
        .get("failureMessages")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .flat_map(first_message_lines)
        .collect();
    if messages.is_empty() {
        assertion
            .get("failureMessage")
            .and_then(Value::as_str)
            .map(first_message_lines)
            .unwrap_or_default()
    } else {
        messages
    }
}

fn first_message_lines(message: &str) -> Vec<String> {
    message
        .lines()
        .map(str::trim_end)
        .filter(|line| !line.trim().is_empty())
        .map(ToString::to_string)
        .collect()
}

fn compress_text(output: &str, unknown: UnknownLines) -> CompressionResult {
    let lines: Vec<&str> = output.lines().collect();
    let mut blocks = Vec::new();
    let mut index = 0usize;

    while index < lines.len() {
        let line = lines[index];
        let trimmed = line.trim_start();

        if is_fail_line(trimmed) {
            let mut block = Vec::new();
            while index < lines.len() {
                let current = lines[index];
                let current_trimmed = current.trim_start();
                if index != 0
                    && index != lines.len() - 1
                    && (is_fail_line(current_trimmed)
                        || is_pass_line(current_trimmed)
                        || is_summary_line(current_trimmed))
                    && current_trimmed != trimmed
                {
                    break;
                }
                if !is_ignored_noise(current_trimmed) {
                    block.push(current.to_string());
                }
                index += 1;
            }
            blocks.push(ClassifiedBlock::new(DropClass::Failure, block.join("\n")));
            continue;
        }

        if is_pass_line(trimmed)
            || is_summary_line(trimmed)
            || unknown.keeps(line, is_passing_run_noise)
        {
            blocks.push(ClassifiedBlock::unclassified(line.to_string()));
        }
        index += 1;
    }

    if blocks.is_empty() {
        return GenericCompressor::compress_output(output).into();
    }
    let capped = cap_classified_blocks(blocks);
    CompressionResult::with_class_drops(capped.text, capped.dropped_by_class)
}

fn is_fail_line(trimmed: &str) -> bool {
    trimmed.starts_with("FAIL ") || trimmed.starts_with("FAIL\t") || trimmed.starts_with("FAIL  ")
}

fn is_pass_line(trimmed: &str) -> bool {
    trimmed.starts_with("PASS ")
        || trimmed.starts_with("PASS\t")
        || trimmed.starts_with("✓ ")
        || trimmed.starts_with("✔ ")
}

fn is_summary_line(trimmed: &str) -> bool {
    trimmed.starts_with("Tests:")
        || trimmed.starts_with("Test Suites:")
        || trimmed.starts_with("Snapshots:")
        || trimmed.starts_with("Time:")
        || trimmed.starts_with("Ran all test suites")
        || trimmed.starts_with("Test Files")
        || trimmed.starts_with("Start at")
        || trimmed.starts_with("Duration")
}

fn is_ignored_noise(trimmed: &str) -> bool {
    trimmed.starts_with("RERUN")
        || trimmed.starts_with("Test Files")
        || trimmed.chars().all(|ch| ch == '.' || ch.is_whitespace())
}

/// Lines of an ordinary passing run that say nothing beyond its summary: the
/// opening line and the skipped files or tests, which the summary counts.
fn is_passing_run_noise(trimmed: &str) -> bool {
    is_ignored_noise(trimmed)
        || ["RUN ", "↓ ", "○ "]
            .iter()
            .any(|prefix| trimmed.starts_with(prefix))
}

fn runner_name(command: &str) -> &'static str {
    if command_tokens(command).any(|token| token == "jest") {
        "jest"
    } else {
        "vitest"
    }
}

fn string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn number_field(value: &Value, key: &str) -> Option<usize> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .and_then(|number| usize::try_from(number).ok())
}

fn finish(input: CompressionResult) -> CompressionResult {
    input.map_text(|text| {
        let stripped = strip_ansi(text);
        dedup_consecutive(&stripped).trim_end().to_string()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn compress_test_runner(command: &str, output: &str) -> CompressionResult {
        VitestCompressor.compress(command, output)
    }

    #[test]
    fn jest_json_without_complete_counts_does_not_claim_zero_failures() {
        for output in [
            r#"{"numTotalTests":0,"testResults":[],"diagnostic":"runner inactive"}"#,
            r#"{"numTotalTests":0,"numPassedTests":0,"numFailedTests":0,"testResults":[],"success":false,"diagnostic":"runner inactive"}"#,
        ] {
            assert!(compress_test_runner("jest --json", output).contains("runner inactive"));
        }
    }

    #[test]
    fn matches_only_vitest_or_jest_tokens() {
        let compressor = VitestCompressor;
        assert!(compressor.matches("npx vitest run"));
        assert!(compressor.matches("./node_modules/.bin/jest --json"));
        assert!(!compressor.matches("pnpm test"));
    }

    #[test]
    fn compresses_passing_text_summary() {
        let output = r#"....

PASS src/foo.test.ts
PASS src/bar.test.ts
Tests:       4 passed, 4 total
Time:        1.23 s
"#;

        let compressed = compress_test_runner("jest", output).text;

        assert!(compressed.contains("PASS src/foo.test.ts"));
        assert!(compressed.contains("Tests:       4 passed, 4 total"));
        assert!(!compressed.contains("...."));
    }

    #[test]
    fn compresses_failure_text_blocks_and_summaries() {
        let output = r#"RERUN  src/foo.test.ts x1
FAIL src/foo.test.ts
  ● math > adds

    Expected: 1
    Received: 2

PASS src/bar.test.ts
Test Files  1 failed | 1 passed (2)
Tests       1 failed | 1 passed (2)
Duration    1.26s
"#;

        let compressed = compress_test_runner("vitest", output).text;

        assert!(compressed.contains("FAIL src/foo.test.ts"));
        assert!(compressed.contains("Expected: 1"));
        assert!(compressed.contains("PASS src/bar.test.ts"));
        assert!(!compressed.contains("RERUN"));
    }

    #[test]
    fn compresses_vitest_json_reporter_output() {
        let output = r#"{"numTotalTests":14,"numPassedTests":12,"numFailedTests":2,"testResults":[{"name":"/repo/src/foo.test.ts","status":"failed","assertionResults":[{"fullName":"math adds","status":"failed","failureMessages":["Expected: 1\nReceived: 2\n    at src/foo.test.ts:4:10"]},{"fullName":"math subtracts","status":"failed","failureMessages":["AssertionError: expected 3 to be 2"]}]}]}"#;

        let compressed = compress_test_runner("vitest --reporter=json", output).text;

        assert!(compressed.starts_with("vitest: 12 pass, 2 fail (out of 14)"));
        assert!(compressed.contains("FAIL foo.test.ts > math adds"));
        assert!(compressed.contains("  Expected: 1"));
    }

    #[test]
    fn keeps_full_json_failure_message_lines() {
        let message = (0..8)
            .map(|index| format!("stack line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let escaped = serde_json::to_string(&message).unwrap();
        let output = format!(
            r#"{{"numTotalTests":1,"numPassedTests":0,"numFailedTests":1,"testResults":[{{"name":"/repo/src/foo.test.ts","assertionResults":[{{"fullName":"math adds","status":"failed","failureMessages":[{escaped}]}}]}}]}}"#
        );

        let result = compress_test_runner("vitest --reporter=json", &output);

        assert!(result.text.contains("  stack line 0"));
        assert!(result.text.contains("  stack line 7"));
        assert!(!result.had_inner_drop);
    }

    #[test]
    fn compresses_jest_json_reporter_output() {
        let output = r#"{"numTotalTests":1,"numPassedTests":0,"numFailedTests":1,"testResults":[{"name":"/repo/src/app.test.ts","assertionResults":[{"title":"renders","fullName":"app renders","status":"failed","failureMessages":["Error: boom"]}]}]}"#;

        let compressed = compress_test_runner("npx jest --json", output).text;

        assert!(compressed.starts_with("jest: 0 pass, 1 fail (out of 1)"));
        assert!(compressed.contains("FAIL app.test.ts > app renders"));
    }

    #[test]
    fn a_printed_jest_config_is_not_a_test_report() {
        let output = r#"{
  "configs": [
    {
      "cacheDirectory": "/tmp/early-sentinel",
      "testMatch": ["**/*.test.ts"]
    }
  ],
  "globalConfig": {
    "bail": 0
  },
  "version": "29.7.0"
}"#;

        let compressed = crate::compress::compress_with_registry_exit_code(
            "npx jest --showConfig",
            output,
            Some(0),
            &crate::compress::toml_filter::FilterRegistry::default(),
        )
        .text;

        assert!(compressed.contains("/tmp/early-sentinel"), "{compressed}");
        assert!(!compressed.contains(" pass, "), "{compressed}");
    }

    #[test]
    fn caps_json_failures_and_malformed_json_falls_back() {
        let mut results = Vec::new();
        for index in 0..=crate::compress::caps::CAP_ERRORS {
            results.push(format!(
                r#"{{"fullName":"test {index}","status":"failed","failureMessages":["failure {index}"]}}"#
            ));
        }
        let total = crate::compress::caps::CAP_ERRORS + 1;
        let output = format!(
            r#"{{"numTotalTests":{total},"numPassedTests":0,"numFailedTests":{total},"testResults":[{{"name":"/repo/src/foo.test.ts","assertionResults":[{}]}}]}}"#,
            results.join(",")
        );

        let result = compress_test_runner("vitest --json", &output);
        let compressed = result.text;

        assert_eq!(result.dropped_by_class.get(&DropClass::Failure), Some(&1));
        assert!(!compressed.contains("test 20"));
        assert_eq!(
            compress_test_runner("vitest --json", "{not-json").text,
            "{not-json"
        );
    }
}
