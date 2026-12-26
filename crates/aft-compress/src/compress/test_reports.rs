//! What a test run prints beside its verdict: a coverage table, benchmark
//! rows, slow tests, a list of tests, or the tests' own output.
//!
//! The extractors for test runners know the lines of an ordinary run and drop
//! the rest, which keeps a passing run short. That is wrong in two cases, and
//! both are decided here: the command asked for such a report with a flag, or
//! the runner was started by a script, so nobody can tell what was asked for.

use crate::compress::generic::GenericCompressor;
use crate::compress::CompressionResult;

#[derive(Clone, Copy)]
pub(super) enum TestRunner {
    Go,
    Pytest,
    Bun,
    /// Vitest and Jest.
    JavaScript,
}

/// The output with only the general shortening, if a flag of `command` asks
/// for a report that the runner's extractor would drop. `None` leaves the
/// output to the extractor.
pub(super) fn requested_report(
    runner: TestRunner,
    command: &str,
    output: &str,
    exit_code: Option<i64>,
) -> Option<CompressionResult> {
    if !asks_for_report(runner, command) {
        return None;
    }
    // The reply cuts long output in the middle, and a failure there would lose
    // its details. The extractor puts the failures first.
    if exit_code != Some(0) && output.len() > super::SHAPE_FALLBACK_BYTES {
        return None;
    }
    if matches!(runner, TestRunner::Go) {
        // `go test -v` names every test twice. The `--- PASS` line below the
        // test's own output already says which one it was.
        let named_once = output
            .split_inclusive('\n')
            .filter(|line| !super::go::is_go_test_progress(line.trim_start()))
            .collect::<String>();
        return Some(GenericCompressor::compress_output(&named_once).into());
    }
    Some(GenericCompressor::compress_output(output).into())
}

fn asks_for_report(runner: TestRunner, command: &str) -> bool {
    // The `)` belongs to a command such as `(cd pkg && go test -v)`.
    let mut words = command
        .split_whitespace()
        .map(|word| word.trim_matches(['\'', '"', ')']));
    match runner {
        TestRunner::Go => words.filter_map(flag_name).any(|flag| {
            let name = flag.trim_start_matches('-');
            matches!(
                name.strip_prefix("test.").unwrap_or(name),
                "bench" | "list" | "v" | "json"
            )
        }),
        TestRunner::Pytest => words
            .skip_while(|word| program_name(word) != "pytest")
            .skip(1)
            .any(|word| {
                word == "--capture=no"
                    || flag_name(word).is_some_and(|flag| {
                        matches!(flag, "--collect-only" | "--co")
                            || ["--cov", "--durations", "--fixtures"]
                                .iter()
                                .any(|prefix| flag.starts_with(prefix))
                            || pytest_shows_prints(flag)
                    })
            }),
        TestRunner::Bun => words.any(|word| flag_name(word) == Some("--coverage")),
        TestRunner::JavaScript => {
            let after_runner = words
                .skip_while(|word| !matches!(program_name(word), "vitest" | "jest"))
                .skip(1);
            let mut subcommand = None;
            for word in after_runner {
                let coverage = flag_name(word).is_some_and(|flag| {
                    matches!(flag, "--coverage" | "--collectCoverage")
                        || flag.starts_with("--coverage.")
                });
                if coverage {
                    return true;
                }
                if subcommand.is_none() && VITEST_COMMANDS.contains(&word) {
                    subcommand = Some(word);
                }
            }
            matches!(subcommand, Some("bench" | "list"))
        }
    }
}

/// Vitest's own subcommands. The first of them in a command is the one it
/// runs; a later word is a filter for file names, as in `vitest run list`.
const VITEST_COMMANDS: &[&str] = &["run", "watch", "dev", "related", "bench", "list", "init"];

/// The flag in `word` without its value, or `None` if it is switched off with
/// `=false` or isn't a flag.
fn flag_name(word: &str) -> Option<&str> {
    let (name, value) = word.split_once('=').unwrap_or((word, ""));
    (name.starts_with('-') && value != "false").then_some(name)
}

fn program_name(word: &str) -> &str {
    word.rsplit(['/', '\\'])
        .next()
        .unwrap_or(word)
        .trim_end_matches(".cmd")
}

/// Whether a pytest flag holds `-s`, alone or joined as in `-vs`. The letters
/// after one that takes a value, as in `-kslow` or `-rs`, are that value.
fn pytest_shows_prints(flag: &str) -> bool {
    !flag.starts_with("--")
        && flag
            .chars()
            .skip(1)
            .take_while(|letter| !"kmpcnoWr".contains(*letter))
            .any(|letter| letter == 's')
}

/// What an extractor does with a line it has no rule for.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum UnknownLines {
    Drop,
    Keep,
}

impl UnknownLines {
    /// For a run that was recognized by its output only, such as `make test`.
    /// The script may have asked for a report, or have printed something of its
    /// own, so a passing run keeps every line that isn't known noise. A failed
    /// run doesn't: its failures need the room.
    pub(super) fn of_wrapped_run(exit_code: Option<i64>, has_failures: bool) -> Self {
        if exit_code == Some(0) && !has_failures {
            Self::Keep
        } else {
            Self::Drop
        }
    }

    /// `is_noise` gets the line without the spaces around it.
    pub(super) fn keeps(self, line: &str, is_noise: impl Fn(&str) -> bool) -> bool {
        let trimmed = line.trim();
        self == Self::Keep
            && !trimmed.is_empty()
            // Bun and Yarn repeat the script's command after a `$`.
            && !line.starts_with("$ ")
            && !is_noise(trimmed)
    }
}

/// `output` without the lines `> name@1.0.0 test` and `> vitest run` that npm
/// and pnpm print above what a script prints.
pub(super) fn below_script_banner(mut output: &str) -> &str {
    while let Some((line, rest)) = output.split_once('\n') {
        if !line.trim().is_empty() && !line.starts_with("> ") {
            break;
        }
        output = rest;
    }
    output
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compress::compress_with_registry_exit_code;
    use crate::compress::toml_filter::FilterRegistry;

    fn shorten(command: &str, output: &str, exit_code: i64) -> String {
        compress_with_registry_exit_code(
            command,
            output,
            Some(exit_code),
            &FilterRegistry::default(),
        )
        .text
    }

    // `bench.test` and `ascii.test` of Go's cmd/internal/test2json/testdata,
    // with fewer repeated lines and the `ok` line that `go test` puts last.
    const GO_BENCH: &str = "goos: darwin\ngoarch: 386\nBenchmarkFoo-8   \t2000000000\t         0.00 ns/op\n--- BENCH: BenchmarkFoo-8\n\tx_test.go:8: My benchmark\n\tx_test.go:8: My benchmark\nPASS\nok  \tcommand-line-arguments\t0.009s\n";
    const GO_VERBOSE: &str = "=== RUN   TestAscii\nI can eat glass, and it doesn't hurt me. I can eat glass, and it doesn't hurt me.\n--- PASS: TestAscii\n    i can eat glass, and it doesn't hurt me. i can eat glass, and it doesn't hurt me.\nPASS\nok  \tcommand-line-arguments\t0.009s\n";
    // One name a line, as `listTests` in Go's testing/testing.go prints them.
    const GO_LIST: &str =
        "TestParse\nBenchmarkParse\nExampleParse\nok  \texample.com/parse\t0.004s\n";

    // Runs of pytest 8.4.2 with pytest-cov 7.1.0; `rootdir` is shortened.
    const PYTEST_HEAD: &str = "============================= test session starts ==============================\nplatform darwin -- Python 3.9.6, pytest-8.4.2, pluggy-1.6.0\nrootdir: /repo\nplugins: cov-7.1.0\ncollected 3 items\n\n";
    const PYTEST_PROGRESS: &str =
        "tests/test_calc.py ..s                                                   [100%]\n\n";
    const PYTEST_END: &str =
        "========================= 2 passed, 1 skipped in 0.46s =========================\n";
    const PYTEST_COVERAGE: &str = "================================ tests coverage ================================\n_______________ coverage: platform darwin, python 3.9.6-final-0 ________________\n\nName      Stmts   Miss  Cover   Missing\n---------------------------------------\ncalc.py       6      3    50%   6-8\n---------------------------------------\nTOTAL         6      3    50%\n";
    const PYTEST_DURATIONS: &str = "============================= slowest 10 durations =============================\n0.03s call     tests/test_calc.py::test_waits\n\n(7 durations < 0.005s hidden.  Use -vv to show these durations.)\n";

    // Runs of Vitest 5.1.2.
    const VITEST_RUN: &str = "\n RUN  v5.1.2 /repo\n\n ✓ sum.test.ts (2 tests | 1 skipped) 3ms\n\n Test Files  1 passed (1)\n      Tests  1 passed | 1 skipped (2)\n   Start at  05:18:34\n   Duration  237ms (transform 58%, worker 20%, import 19%, tests 3%)\n\n";
    const VITEST_COVERAGE: &str = " % Coverage report from v8\n----------|---------|----------|---------|---------|-------------------\nFile      | % Stmts | % Branch | % Funcs | % Lines | Uncovered Line #s \n----------|---------|----------|---------|---------|-------------------\nAll files |      25 |        0 |      50 |      25 |                   \n sum.ts   |      25 |        0 |      50 |      25 | 6-9               \n----------|---------|----------|---------|---------|-------------------\n";
    const VITEST_BENCH: &str = "\n RUN  v5.1.2 /repo\n\n ✓  bench  sum.bench.ts (1 test) 14269ms\n   ✓ sum (1)\n     ✓ small and large 14268ms\n       name              hz     min      max    mean     p75     p99    p995    p999      rme   samples\n       small  22,073,273.58  0.0000  45.3322  0.0001  0.0000  0.0001  0.0001  0.0002  ±10.03%  17312173   fastest\n       large  21,316,000.75  0.0000   427.65  0.0002  0.0000  0.0001  0.0002  0.0002  ±85.33%   5339647\n\n Test Files  1 passed (1)\n      Tests  1 passed (1)\n   Start at  05:18:51\n   Duration  14.49s (tests 100%)\n\n";

    // Runs of Bun 1.4.4.
    const BUN_TESTS: &str = "bun test v1.4.4 (38afee6c8)\n\nsrc/sum.test.ts:\n(pass) adds [0.94ms]\n(skip) later\n(todo) todo one\n";
    const BUN_COVERAGE: &str = "------------|---------|---------|-------------------\nFile        | % Funcs | % Lines | Uncovered Line #s\n------------|---------|---------|-------------------\nAll files   |   50.00 |   33.33 |\n src/sum.ts |   50.00 |   33.33 | 5-7,9\n------------|---------|---------|-------------------\n";
    const BUN_END: &str =
        "\n 1 pass\n 1 skip\n 1 todo\n 0 fail\n 1 expect() calls\nRan 3 tests across 1 file. [60.00ms]\n";

    #[test]
    fn a_report_asked_for_with_a_flag_survives_a_passing_run() {
        let pytest = |report: &str| format!("{PYTEST_HEAD}{PYTEST_PROGRESS}{report}{PYTEST_END}");
        // `-s` and `--collect-only` of the same pytest.
        let prints = format!("{PYTEST_HEAD}tests/test_calc.py sum is 3\n..s\n\n{PYTEST_END}");
        let collected = format!("{PYTEST_HEAD}<Dir py>\n  <Dir tests>\n    <Module test_calc.py>\n      <Function test_adds>\n\n========================== 3 tests collected in 0.05s ==========================\n");
        let fixtures = format!("{PYTEST_HEAD}capsys -- .../_pytest/capture.py:1000\n    Enable text capturing of writes to ``sys.stdout`` and ``sys.stderr``.\n");
        let bun = format!("{BUN_TESTS}{BUN_COVERAGE}{BUN_END}");
        let vitest = format!("{VITEST_RUN}{VITEST_COVERAGE}");
        // The table of Jest's own snapshot coverageThreshold.test.ts.snap.
        let jest = "PASS __tests__/product.test.js\n------------|---------|----------|---------|---------|-------------------\nFile        | % Stmts | % Branch | % Funcs | % Lines | Uncovered Line #s \n------------|---------|----------|---------|---------|-------------------\nAll files   |      75 |       50 |     100 |      75 |                   \n product.js |      75 |       50 |     100 |      75 | 6                 \n------------|---------|----------|---------|---------|-------------------\nTest Suites: 1 passed, 1 total\nTests:       1 passed, 1 total\n";

        for (command, output, row) in [
            (
                "pytest --cov=pkg --cov-report=term-missing",
                &pytest(PYTEST_COVERAGE),
                "calc.py       6      3    50%   6-8",
            ),
            (
                "python3 -m pytest --durations=10",
                &pytest(PYTEST_DURATIONS),
                "0.03s call     tests/test_calc.py::test_waits",
            ),
            ("pytest -xs", &prints, "sum is 3"),
            ("pytest --collect-only", &collected, "<Function test_adds>"),
            (
                "pytest --fixtures",
                &fixtures,
                "Enable text capturing of writes",
            ),
            (
                "go test -bench=. ./...",
                &GO_BENCH.to_string(),
                "         0.00 ns/op",
            ),
            (
                "go test -v -run TestAscii",
                &GO_VERBOSE.to_string(),
                "    i can eat glass",
            ),
            (
                "go test -list . ./...",
                &GO_LIST.to_string(),
                "BenchmarkParse\nExampleParse",
            ),
            (
                "npx vitest run --coverage",
                &vitest,
                " sum.ts   |      25 |        0 |      50 |      25 | 6-9",
            ),
            (
                "vitest bench --run",
                &VITEST_BENCH.to_string(),
                "small  22,073,273.58",
            ),
            (
                "npx jest --coverage",
                &jest.to_string(),
                " product.js |      75 |",
            ),
            (
                "bun test --coverage",
                &bun,
                " src/sum.ts |   50.00 |   33.33 | 5-7,9",
            ),
        ] {
            let shortened = shorten(command, output, 0);
            assert!(shortened.contains(row), "{command}\n{shortened}");
        }
    }

    #[test]
    fn a_verbose_go_run_names_each_test_once() {
        let output = "=== RUN   TestA\n    a_test.go:5: noted\n--- PASS: TestA (0.00s)\n=== RUN   TestB\n=== PAUSE TestB\n=== CONT  TestB\n--- PASS: TestB (0.00s)\nPASS\nok  \texample.com/a\t0.004s\n";
        assert_eq!(
            shorten("go test -v ./...", output, 0).trim_end(),
            "    a_test.go:5: noted\n--- PASS: TestA (0.00s)\n--- PASS: TestB (0.00s)\nPASS\nok  \texample.com/a\t0.004s"
        );
    }

    #[test]
    fn go_json_lines_stay_when_asked_for() {
        // From `ascii.json` of Go's cmd/internal/test2json/testdata.
        let output = "{\"Action\":\"start\"}\n{\"Action\":\"run\",\"Test\":\"TestAscii\"}\n{\"Action\":\"output\",\"Test\":\"TestAscii\",\"Output\":\"=== RUN   TestAscii\\n\"}\n{\"Action\":\"pass\",\"Test\":\"TestAscii\"}\n";
        assert_eq!(shorten("go test -json ./...", output, 0), output);
    }

    #[test]
    fn a_passing_run_without_such_a_flag_stays_short() {
        let pytest = format!(
            "{PYTEST_HEAD}{PYTEST_PROGRESS}{PYTEST_COVERAGE}{PYTEST_DURATIONS}{PYTEST_END}"
        );
        let pytest_short = format!(
            "platform darwin -- Python 3.9.6, pytest-8.4.2, pluggy-1.6.0\nrootdir: /repo\ncollected 3 items\n{}",
            PYTEST_END.trim_end()
        );
        for command in ["pytest", "pytest -v -rs -k slow", "python -m pytest tests"] {
            assert_eq!(shorten(command, &pytest, 0), pytest_short, "{command}");
        }

        let go_short = "PASS\nok  \tcommand-line-arguments\t0.009s";
        for command in ["go test ./...", "go test -v=false -run TestAscii"] {
            assert_eq!(shorten(command, GO_VERBOSE, 0), go_short, "{command}");
        }

        let vitest_short = " ✓ sum.test.ts (2 tests | 1 skipped) 3ms\n Test Files  1 passed (1)\n   Start at  05:18:34\n   Duration  237ms (transform 58%, worker 20%, import 19%, tests 3%)";
        for command in [
            "vitest run",
            "vitest run list",
            "vitest run --coverage.enabled=false",
        ] {
            let output = format!("{VITEST_RUN}{VITEST_COVERAGE}");
            assert_eq!(shorten(command, &output, 0), vitest_short, "{command}");
        }

        assert_eq!(
            shorten(
                "bun test src",
                &format!("{BUN_TESTS}printed by a test\n{BUN_END}"),
                0
            ),
            "bun test\n 1 pass\n 0 fail\n 1 expect() calls\nRan 3 tests across 1 file."
        );
    }

    #[test]
    fn a_passing_run_behind_a_script_keeps_lines_nobody_knows() {
        let banner = "\n> demo@1.0.0 test\n> vitest run\n\n";
        assert_eq!(
            shorten(
                "npm test",
                &format!("{banner}{VITEST_RUN}{VITEST_COVERAGE}"),
                0
            ),
            format!(
                " ✓ sum.test.ts (2 tests | 1 skipped) 3ms\n Test Files  1 passed (1)\n      Tests  1 passed | 1 skipped (2)\n   Start at  05:18:34\n   Duration  237ms (transform 58%, worker 20%, import 19%, tests 3%)\n{}",
                VITEST_COVERAGE
                    .lines()
                    .map(str::trim_end)
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        );

        // `make test` prints the command first.
        let pytest = format!(
            "python -m pytest --durations=10\n{PYTEST_HEAD}{PYTEST_PROGRESS}{PYTEST_DURATIONS}{PYTEST_END}"
        );
        assert_eq!(
            shorten("make test", &pytest, 0),
            format!(
                "python -m pytest --durations=10\nplatform darwin -- Python 3.9.6, pytest-8.4.2, pluggy-1.6.0\nrootdir: /repo\ncollected 3 items\n{}{}",
                PYTEST_DURATIONS.replace("\n\n", "\n"),
                PYTEST_END.trim_end()
            )
        );

        assert_eq!(shorten("make bench", GO_BENCH, 0), GO_BENCH.trim_end());

        let bun = format!("$ bun test --coverage\n{BUN_TESTS}{BUN_COVERAGE}{BUN_END}");
        assert_eq!(
            shorten("bun run test", &bun, 0),
            format!("bun test\n{BUN_COVERAGE} 1 pass\n 1 skip\n 1 todo\n 0 fail\n 1 expect() calls\nRan 3 tests across 1 file.")
        );
    }

    #[test]
    fn an_ordinary_passing_run_behind_a_script_stays_short() {
        let pytest = format!("{PYTEST_HEAD}{PYTEST_PROGRESS}{PYTEST_END}");
        assert_eq!(
            shorten("make test", &pytest, 0),
            shorten("pytest", &pytest, 0)
        );

        // `pytest -v` and `-q` progress lines.
        let verbose = format!("{PYTEST_HEAD}tests/test_calc.py::test_adds PASSED                                     [ 33%]\ntests/test_calc.py::test_net SKIPPED (no network)                        [100%]\n..s                                                                      [100%]\n\n{PYTEST_END}");
        assert_eq!(
            shorten("make test", &verbose, 0),
            shorten("pytest", &pytest, 0)
        );

        // The benchmark's capture without its failure.
        let captured = include_str!(
            "../../../../benchmarks/compression-tokens/fixtures/build-test/pytest.txt"
        );
        let head = captured[..captured.find("=== FAILURES").unwrap()].replace('F', ".");
        let head = &head[..head.rfind("[100%]").unwrap() + "[100%]".len()];
        let passing = format!("{head}\n\n{PYTEST_END}");
        assert_eq!(
            shorten("make test", &passing, 0),
            shorten("pytest", &passing, 0)
        );

        let go = "=== RUN   TestAttr\n=== PAUSE TestAttr\n=== CONT  TestAttr\n=== RUN   TestAttr/sub\n--- PASS: TestAttr (0.00s)\n    --- PASS: TestAttr/sub (0.00s)\nPASS\nok  \texample.com/a\t0.004s\n";
        assert_eq!(
            shorten("make test", go, 0),
            "PASS\nok  \texample.com/a\t0.004s"
        );
    }

    #[test]
    fn a_failed_run_shows_its_failures_with_and_without_a_flag() {
        // The capture's failure, with the coverage table in front of the end.
        let captured = include_str!(
            "../../../../benchmarks/compression-tokens/fixtures/build-test/pytest.txt"
        );
        for command in ["pytest --cov=pkg", "make test"] {
            let shortened = shorten(command, captured, 1);
            assert!(
                shortened.contains("E       assert 200 == 401"),
                "{command}\n{shortened}"
            );
        }

        // Too long to be shown whole: the details of a failure in the middle
        // must not go under in the lines around it.
        let passing: String = (0..400)
            .map(|index| format!("=== RUN   TestPass{index}\n--- PASS: TestPass{index} (0.00s)\n"))
            .collect();
        let output = format!("{passing}=== RUN   TestBar\n--- FAIL: TestBar (0.01s)\n    bar_test.go:25: expected 5, got 3\n{passing}FAIL\nFAIL\texample.com/bar\t0.123s\n");
        for command in ["go test -v ./...", "make test"] {
            assert_eq!(
                shorten(command, &output, 1),
                "--- FAIL: TestBar (0.01s)\n    bar_test.go:25: expected 5, got 3\nFAIL\nFAIL\texample.com/bar\t0.123s",
                "{command}"
            );
        }
    }
}
