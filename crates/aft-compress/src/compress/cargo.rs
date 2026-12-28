use aft_base::test_support_visibility;

use crate::compress::caps::{cap_classified_blocks, ClassifiedBlock, DropClass};
use crate::compress::generic::{floor_char_boundary, GenericCompressor};
use crate::compress::line_cut::ensure_final_lines;
use crate::compress::{CompressionResult, Compressor};

pub(super) mod chain;
mod empty_targets;
mod failure_groups;
mod failure_report;

use self::failure_groups::{group_failures, is_repeat_line, panic_line, FailureGroup};
use self::failure_report::{read_failures, Failure};

pub struct CargoCompressor;

impl Compressor for CargoCompressor {
    fn matches(&self, command: &str) -> bool {
        command
            .split_whitespace()
            .next()
            .is_some_and(|head| head == "cargo")
    }

    fn compress_with_exit_code(
        &self,
        command: &str,
        output: &str,
        exit_code: Option<i64>,
    ) -> CompressionResult {
        let subcommand = cargo_subcommand(command);
        let summarize_build = subcommand.as_deref() == Some("build") && exit_code == Some(0);
        if !summarize_build {
            if let Some(raw) = short_output_passthrough(output).filter(|_| {
                subcommand.as_deref() != Some("test")
                    || !(can_group_short_output(output)
                        || empty_targets::has_filtered_targets(output))
            }) {
                return raw;
            }
        }
        match subcommand.as_deref() {
            Some("build" | "check" | "clippy") => compress_build_like(output, summarize_build),
            Some("test") => compress_test(output, exit_code),
            _ => GenericCompressor::compress_output(output).into(),
        }
    }

    fn matches_output(&self, output: &str) -> bool {
        output.lines().any(is_cargo_test_signature_line)
    }

    fn compress_output_match_with_exit_code(
        &self,
        output: &str,
        exit_code: Option<i64>,
    ) -> CompressionResult {
        if let Some(raw) = short_output_passthrough(output).filter(|_| {
            !can_group_short_output(output) && !empty_targets::has_filtered_targets(output)
        }) {
            return raw;
        }
        compress_test(output, exit_code)
    }
}

/// Short output goes back exactly as printed unless a successful build gets a
/// warning summary. 1 KiB is also the size below which `git status` is passed
/// through raw (`git::STATUS_SHORT_LIMIT`).
const SHORT_OUTPUT_BYTES: usize = 1024;

fn short_output_passthrough(output: &str) -> Option<CompressionResult> {
    (output.len() <= SHORT_OUTPUT_BYTES).then(|| CompressionResult::new(output.to_string()))
}

fn is_cargo_test_signature_line(line: &str) -> bool {
    line.starts_with("test result:")
        || line.starts_with("failures:")
        || (line.starts_with("---- ") && line.ends_with(" stdout ----"))
}

fn can_group_short_output(output: &str) -> bool {
    output
        .lines()
        .any(|line| line.starts_with("test result: FAILED."))
        && output
            .lines()
            .filter_map(libtest_stdout_name)
            .nth(1)
            .is_some()
}

fn cargo_subcommand(command: &str) -> Option<String> {
    let mut tokens = command.split_whitespace();
    while let Some(token) = tokens.next() {
        if token == "cargo" {
            break;
        }
    }
    while let Some(token) = tokens.next() {
        if crate::compress::is_shell_boundary(token) {
            return None;
        }
        if matches!(
            token,
            "-Z" | "--config"
                | "--color"
                | "--manifest-path"
                | "--target-dir"
                | "--lockfile-path"
                | "-C"
        ) {
            if tokens.next().is_none_or(crate::compress::is_shell_boundary) {
                return None;
            }
        } else if !token.starts_with('-') && !token.starts_with('+') {
            return Some(token.to_string());
        }
    }
    None
}

fn compress_build_like(output: &str, summarize_build: bool) -> CompressionResult {
    let lines: Vec<&str> = output.lines().collect();
    let has_diagnostic = lines
        .iter()
        .any(|line| is_warning_or_error(line) || line.trim_start().starts_with("error["));

    if !has_diagnostic {
        return short_output_passthrough(output)
            .unwrap_or_else(|| CompressionResult::new(output.trim_end()));
    }

    let mut blocks = Vec::new();
    let mut index = 0usize;

    while index < lines.len() {
        let line = lines[index];
        let noise = line.trim().is_empty()
            || (is_cargo_status_line(line) && !is_final_cargo_summary(line))
            || is_test_progress_line(line.trim());
        if noise {
            index += 1;
            continue;
        }

        if is_warning_or_error(line) || line.trim_start().starts_with("error[") {
            let class = if line.trim_start().starts_with("warning:") {
                DropClass::Warning
            } else {
                DropClass::Error
            };
            let start = index;
            index += 1;
            // The block owns the diagnostic's own body only. A line that does
            // not continue it (another tool's verdict in a gate script) is not
            // the diagnostic's to lose when the block is capped.
            let mut body = DiagnosticBody::default();
            while index < lines.len()
                && !starts_next_build_message(lines[index])
                && body.continues(lines[index])
            {
                index += 1;
            }
            blocks.push(ClassifiedBlock::new(class, lines[start..index].join("\n")));
            continue;
        }

        // Cargo's final summary and any line cargo did not write itself.
        blocks.push(ClassifiedBlock::unclassified(line.to_string()));
        index += 1;
    }

    if summarize_build {
        if let Some(summary) = summarize_successful_build(&blocks) {
            return summary;
        }
        if let Some(raw) = short_output_passthrough(output) {
            return raw;
        }
    }

    let capped = cap_classified_blocks(blocks);
    CompressionResult::with_class_drops(trim_trailing_lines(&capped.text), capped.dropped_by_class)
        .map_text(|text| ensure_final_lines(output, text))
}

fn summarize_successful_build(blocks: &[ClassifiedBlock]) -> Option<CompressionResult> {
    let (finished, diagnostics) = blocks.split_last()?;
    // Only reorder a recognized Cargo transcript. A line from another tool,
    // or an error despite the zero exit code, still needs the full rendering.
    if !finished.text.trim_start().starts_with("Finished ")
        || diagnostics
            .iter()
            .any(|b| b.class != Some(DropClass::Warning))
    {
        return None;
    }

    let warnings: Vec<_> = diagnostics
        .iter()
        .filter_map(compact_build_warning)
        .collect();
    let count = warnings.len();
    let label = match count {
        0 => return None,
        1 => DropClass::Warning.singular(),
        _ => DropClass::Warning.plural(),
    };
    let capped = cap_classified_blocks(warnings);
    Some(CompressionResult::with_class_drops(
        format!(
            "{}\n{count} {label}\n{}",
            finished.text.trim_end(),
            capped.text
        ),
        capped.dropped_by_class,
    ))
}

fn compact_build_warning(block: &ClassifiedBlock) -> Option<ClassifiedBlock> {
    let mut lines = block.text.lines().peekable();
    let header = lines.next()?.trim();
    let message = header.strip_prefix("warning:")?.trim_start();
    if lines.peek().is_none() && is_build_warning_total(message) {
        return None;
    }
    let text = match lines.find_map(build_warning_file_and_line) {
        Some(location) => format!("{location}: {message}"),
        None => header.to_string(),
    };
    Some(ClassifiedBlock::new(DropClass::Warning, text))
}

fn build_warning_file_and_line(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    let location = trimmed
        .strip_prefix("--> ")
        .or_else(|| trimmed.strip_prefix("::: "))?;
    // Split from the right so a Windows drive letter (or colon in a file
    // name) stays part of the path.
    let (file_line, column) = location.trim().rsplit_once(':')?;
    let (file, line) = file_line.rsplit_once(':')?;
    (!file.is_empty() && line.parse::<usize>().is_ok() && column.parse::<usize>().is_ok())
        .then_some(file_line)
}

fn is_build_warning_total(message: &str) -> bool {
    let (total, from_rustc) = if let Some(target) = message.strip_prefix('`') {
        let Some((_, total)) = target
            .split_once('`')
            .and_then(|(_, rest)| rest.split_once(" generated "))
        else {
            return false;
        };
        (total, false)
    } else {
        (message, true)
    };
    let mut words = total.splitn(3, ' ');
    if words
        .next()
        .and_then(|count| count.parse::<usize>().ok())
        .is_none()
        || !matches!(words.next(), Some("warning" | "warnings"))
    {
        return false;
    }
    let suffix = words.next();
    if from_rustc {
        suffix == Some("emitted")
    } else {
        suffix.is_none_or(|s| s.starts_with('(') && s.ends_with(')'))
    }
}

fn starts_next_build_message(line: &str) -> bool {
    is_cargo_status_line(line)
        || is_warning_or_error(line)
        || line.trim_start().starts_with("error[")
        || is_final_cargo_summary(line)
}

fn is_warning_or_error(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("warning:") || trimmed.starts_with("error:")
}

fn is_error_diagnostic(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("error:") || trimmed.starts_with("error[")
}

fn is_ignored_progress(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed == "Updating crates.io index" || is_compiling_line(trimmed)
}

fn is_compiling_line(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("Compiling ") else {
        return false;
    };
    let mut parts = rest.split_whitespace();
    let _crate_name = parts.next();
    parts.next().is_some_and(|part| {
        part.strip_prefix('v').is_some_and(|version| {
            version
                .chars()
                .all(|char| char.is_ascii_digit() || char == '.')
        })
    })
}

fn is_final_cargo_summary(line: &str) -> bool {
    let trimmed = line.trim_start();
    trimmed.starts_with("Finished ")
        || trimmed.starts_with("error: could not compile")
        || trimmed.starts_with("test result:")
}

/// Cargo status verbs. Cargo right-aligns them in a 12-column field, so a real
/// status line is indented; an unindented "Running checks" from a script is not
/// one.
const CARGO_STATUS_VERBS: &[&str] = &[
    "Adding",
    "Blocking",
    "Building",
    "Checking",
    "Compiling",
    "Doc-tests",
    "Documenting",
    "Downloaded",
    "Downloading",
    "Executable",
    "Finished",
    "Fresh",
    "Locking",
    "Running",
    "Unpacking",
    "Updating",
];

fn is_cargo_status_line(line: &str) -> bool {
    if is_ignored_progress(line) {
        return true;
    }
    let trimmed = line.trim_start();
    line.starts_with(' ')
        && CARGO_STATUS_VERBS.iter().any(|verb| {
            trimmed
                .strip_prefix(verb)
                .is_some_and(|rest| rest.starts_with(' '))
        })
}

/// libtest's per-test progress (`test name ... ok`, `... ignored`,
/// `... FAILED`) and its slow-test notice. The `test result:` line and the
/// failure list already account for every one of them.
fn is_test_progress_line(trimmed: &str) -> bool {
    trimmed.strip_prefix("test ").is_some_and(|rest| {
        rest.contains(" ... ") || rest.ends_with(" has been running for over 60 seconds")
    }) || is_nextest_progress_line(trimmed)
}

/// cargo nextest's per-test progress for tests that did not fail, which its
/// `Summary [` line accounts for: `PASS [   0.004s] name`, `SLOW [> 60.000s]
/// name`, `SKIP [ ] name` and `Starting N tests across M binaries`. `FAIL [`
/// and `TIMEOUT [` lines are not progress: they name the failures and are kept.
fn is_nextest_progress_line(trimmed: &str) -> bool {
    let bracketed = |status: &str| {
        trimmed
            .strip_prefix(status)
            .and_then(|rest| rest.trim_start().strip_prefix('['))
            .and_then(|rest| rest.split_once(']'))
            .map(|(inside, _)| inside.trim().trim_start_matches("> "))
    };
    let timed = |inside: &str| {
        inside
            .strip_suffix('s')
            .is_some_and(|seconds| seconds.parse::<f64>().is_ok())
    };
    bracketed("PASS").is_some_and(timed)
        || bracketed("SLOW").is_some_and(timed)
        || bracketed("SKIP").is_some()
        || trimmed
            .strip_prefix("Starting ")
            .is_some_and(|rest| rest.contains(" tests across "))
}

/// Follows the body of one rustc or clippy diagnostic line by line and says
/// whether each line still belongs to it. A line belongs only when it has a
/// shape the compiler prints; indentation alone proves nothing, because a gate
/// script's indented verdict (`  win-check rc=101`) is just as indented. A
/// blank line ends the body: rustc separates diagnostics with one and never
/// puts one inside.
#[derive(Default)]
struct DiagnosticBody {
    /// Column of the `=` of the last `= note:` / `= help:` line. rustc wraps a
    /// long note onto following lines aligned past that `= label: ` prefix.
    label_column: Option<usize>,
}

impl DiagnosticBody {
    fn continues(&mut self, line: &str) -> bool {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        if trimmed.is_empty() {
            self.label_column = None;
            return false;
        }
        if is_equals_label(trimmed) {
            self.label_column = Some(indent);
            return true;
        }
        // `= note: expected type `u32``
        // `           found reference `&str``
        if self
            .label_column
            .is_some_and(|column| indent > column + "= ".len())
        {
            return true;
        }
        self.label_column = None;
        trimmed.starts_with("--> ")
            || trimmed.starts_with("::: ")
            || is_diagnostic_gutter(line)
            || trimmed.starts_with('^')
            || trimmed == "..."
            || trimmed.starts_with("help:")
            || trimmed.starts_with("note:")
    }
}

/// `= note: ...`, `= help: ...` and the like: an indented `= ` followed by a
/// lowercase word and a colon.
fn is_equals_label(trimmed: &str) -> bool {
    trimmed
        .strip_prefix("= ")
        .and_then(|rest| rest.split_once(':'))
        .is_some_and(|(word, _)| {
            !word.is_empty() && word.chars().all(|char| char.is_ascii_lowercase())
        })
}

/// The source gutter rustc draws down a diagnostic: `   |` (with carets,
/// underlines or labels after it), `12 | code`, and a suggestion's diff lines
/// `12 + code`, `12 - code`, `12 ~ code`. An unnumbered gutter is always
/// indented; a diff marker always follows a line number.
fn is_diagnostic_gutter(line: &str) -> bool {
    let trimmed = line.trim_start();
    let digits = trimmed.len()
        - trimmed
            .trim_start_matches(|char: char| char.is_ascii_digit())
            .len();
    let after_number = &trimmed[digits..];
    let marker_text = after_number.trim_start();
    let mut marker = marker_text.chars();
    let Some(symbol) = marker.next() else {
        return false;
    };
    let marker_ends = marker.next().is_none_or(char::is_whitespace);
    if digits == 0 {
        return line.starts_with(char::is_whitespace) && symbol == '|' && marker_ends;
    }
    after_number.starts_with(char::is_whitespace)
        && matches!(symbol, '|' | '+' | '-' | '~')
        && marker_ends
}

/// Mark the lines of a `cargo test` run that its summary may leave out because
/// the summary already accounts for them: blank lines, per-test progress,
/// cargo's status lines and compiler warning blocks. Every other line is
/// somebody's report (a test's printed output, another check's verdict in a
/// gate script) and must be kept verbatim and in order.
fn test_noise_mask(lines: &[&str]) -> Vec<bool> {
    let mut warning: Option<DiagnosticBody> = None;
    lines
        .iter()
        .map(|line| {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                warning = None;
                return true;
            }
            if trimmed.starts_with("warning:") {
                warning = Some(DiagnosticBody::default());
                return true;
            }
            if warning.as_mut().is_some_and(|body| body.continues(line)) {
                return true;
            }
            warning = None;
            is_test_progress_line(trimmed) || is_cargo_status_line(line)
        })
        .collect()
}

fn compress_test(output: &str, exit_code: Option<i64>) -> CompressionResult {
    let lines: Vec<&str> = output.lines().collect();
    let noise = test_noise_mask(&lines);
    let failure_headers = failure_list_headers(&lines);
    let successes = success_output_mask(&lines, &failure_headers);
    let has_failures = failure_headers
        .iter()
        .zip(&successes)
        .any(|(header, success)| *header && !success);
    let total = cargo_test_total_line(&lines, &successes, exit_code);
    if !has_failures {
        let outside_successes = || {
            lines
                .iter()
                .zip(&successes)
                .filter_map(|(line, success)| (!success).then_some(*line))
        };
        let has_error_diagnostic = outside_successes().any(is_error_diagnostic);
        let has_warning_or_error = outside_successes()
            .any(|line| is_warning_or_error(line) || line.trim_start().starts_with("error["));
        if has_error_diagnostic
            || (matches!(exit_code, Some(code) if code != 0) && has_warning_or_error)
        {
            return append_cargo_test_total(compress_build_like(output, false), total.as_deref());
        }

        let result: Vec<String> = lines
            .iter()
            .zip(&noise)
            .zip(&successes)
            .filter(|((line, noise), success)| {
                let trimmed = line.trim_start();
                **success
                    || trimmed.starts_with("running ")
                    || trimmed.starts_with("test result:")
                    || is_final_cargo_summary(trimmed)
                    || !**noise
            })
            .map(|((line, _), _)| (*line).to_string())
            .collect();
        return append_cargo_test_total(
            CompressionResult::new(ensure_final_lines(
                output,
                &trim_trailing_lines(&result.join("\n")),
            )),
            total.as_deref(),
        )
        .map_text(empty_targets::fold);
    }

    // Fold while the original failure headings still delimit captured output.
    // The total above must use the original libtest result lines.
    let folded_output = empty_targets::fold(output);
    let output = folded_output.as_str();
    let lines: Vec<&str> = output.lines().collect();
    let noise = test_noise_mask(&lines);
    let failure_headers = failure_list_headers(&lines);
    let successes = success_output_mask(&lines, &failure_headers);
    let (failures, consumed) =
        read_failures(&lines, &failure_headers, &successes).select_excerpts();
    let names: Vec<_> = failures.iter().map(|failure| failure.name).collect();
    let mut summary = Vec::new();
    let mut failed_verdicts = Vec::new();
    let mixed = successes.iter().any(|success| *success)
        || lines
            .iter()
            .any(|line| line.trim_start().starts_with("test result: ok."));
    let mut warnings = 0;
    for (index, &line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if successes[index] {
            summary.push(line);
        } else if consumed[index] {
            continue;
        } else {
            if trimmed.starts_with("warning:") {
                warnings += 1;
            }
            if mixed && trimmed.starts_with("test result: FAILED.") {
                failed_verdicts.push(line);
            } else if !noise[index] {
                summary.push(line);
            }
        }
    }

    let groups = group_failures(&failures);
    let grouped_names: std::collections::HashSet<_> = groups
        .iter()
        .flat_map(|group| group.repeats.iter().copied())
        .collect();
    let list = format!("failures:\n    {}", names.join("\n    "));
    let repeated_name_bytes = names
        .iter()
        .filter(|name| grouped_names.contains(*name))
        .map(|name| name.len() + "\n    ".len())
        .sum::<usize>();
    let prioritize = !failed_verdicts.is_empty();
    // Successful test binaries can print more than the entire preview.
    // Keep that context after the failure and out of its detail budget.
    let failure_bytes = list.len()
        + failed_verdicts
            .iter()
            .map(|line| line.len() + 1)
            .sum::<usize>();
    let verdict_at = if prioritize {
        0
    } else {
        summary
            .iter()
            .position(|line| line.trim_start().starts_with("test result:"))
            .unwrap_or(summary.len())
    };
    summary.splice(
        verdict_at..verdict_at,
        std::iter::once(list.as_str()).chain(failed_verdicts),
    );
    let summary = summary.join("\n");
    // Moving the failed verdict to the front must not restore a duplicate
    // verdict at the end if it was already the command's last line.
    let text = if prioritize
        && lines
            .iter()
            .rfind(|line| !line.trim().is_empty())
            .is_some_and(|last| last.trim_start().starts_with("test result: FAILED."))
    {
        summary
    } else {
        ensure_final_lines(output, &summary)
    };
    // Compare the input and summary endings before adding the aggregate: the
    // aggregate is not an input line and would restore a verdict already kept.
    let text = match total.as_deref() {
        Some(total) => insert_cargo_test_total(&text, total),
        None => text,
    };
    let reserved = if prioritize {
        failure_bytes
    } else {
        text.len()
    };
    // Reserve room for the first panic before counting the names its group line
    // can replace. If a group doesn't fit, keep all its names in the list.
    let (mut details, mut dropped, mut elided) =
        bounded_failure_sections(&groups, reserved.saturating_sub(repeated_name_bytes));
    if details.is_empty() && list.len() >= FAILURE_DETAIL_BYTES / 2 {
        // The name list can be longer than the soft cap on its own. A preview
        // that must go over the cap for names should still explain the failure.
        (details, dropped, elided) =
            bounded_failure_sections(&groups, reserved.saturating_sub(list.len()));
    }
    let text = if details.is_empty() {
        text
    } else {
        let kept_names: Vec<_> = names
            .into_iter()
            .filter(|name| !elided.contains(name))
            .collect();
        let replacement = format!("{details}\nfailures:\n    {}", kept_names.join("\n    "));
        text.replacen(&list, &replacement, 1)
    };
    let mut drops = std::collections::BTreeMap::new();
    if warnings > 0 {
        drops.insert(DropClass::Warning, warnings);
    }
    if dropped > 0 {
        drops.insert(DropClass::Failure, dropped);
    }
    let mut result = CompressionResult::with_class_drops(text, drops);
    result.bounded_cargo_test_details = true;
    result
}

// Failed completion previews have a 512-byte head and a 1,792-byte tail,
// not a fixed line cap. Reserve the names and results before spending the tail
// on panic sections, so compiler warnings cannot displace the explanation.
test_support_visibility! {
const FAILURE_SECTION_LINES: usize = 6;
}
test_support_visibility! {
const FAILURE_DETAIL_LINES: usize = 20;
}
const FAILURE_DETAIL_BYTES: usize = super::caps::COMPLETION_FAILURE_TAIL_BYTES;

fn bounded_failure_sections<'a>(
    groups: &[FailureGroup<'a, '_>],
    summary_bytes: usize,
) -> (String, usize, std::collections::HashSet<&'a str>) {
    let mut remaining_bytes = FAILURE_DETAIL_BYTES.saturating_sub(summary_bytes + 1);
    let mut remaining_lines = FAILURE_DETAIL_LINES;
    let mut kept = Vec::new();
    let mut dropped = 0;
    let mut elided = std::collections::HashSet::new();
    for group in groups {
        let section = group.section;
        let panic = panic_line(section);
        let start = panic.unwrap_or(1);
        let mut body: Vec<&str> = section[start..]
            .iter()
            .copied()
            .filter(|line| {
                !line.trim().is_empty()
                    && !line
                        .trim_start()
                        .starts_with("note: run with `RUST_BACKTRACE")
            })
            .collect();
        let mut candidate = vec![section[0]];
        let mut bytes = section[0].len() + 1;
        // A panic location alone does not explain why the assertion failed.
        // Keep the header and the first two body lines together, or omit them.
        let split_location = body
            .first()
            .is_some_and(|line| line.trim_end().ends_with(" panicked at"));
        let minimum = body.len().min(if split_location { 3 } else { 2 });
        let mut minimum_bytes = bytes
            + body[..minimum]
                .iter()
                .map(|line| line.len() + 1)
                .sum::<usize>();
        let shortened;
        let mut clipped = false;
        let repeat_line = group.repeat_line().filter(|line| {
            remaining_lines > minimum + 1 && minimum_bytes + line.len() < remaining_bytes
        });
        let repeat_bytes = repeat_line.as_ref().map_or(0, |line| line.len() + 1);
        let section_bytes = remaining_bytes - repeat_bytes;
        let section_lines = remaining_lines - usize::from(repeat_line.is_some());
        if panic.is_some() && minimum >= 2 && minimum_bytes > section_bytes {
            // A long assertion message should not hide the panic location or
            // the start of the message. Keep the existing inline byte marker.
            let message = body[minimum - 1];
            let room = section_bytes.saturating_sub(minimum_bytes - message.len());
            let marker_len = "...<truncated  bytes>...".len() + message.len().ilog10() as usize + 1;
            let capacity = room.saturating_sub(marker_len);
            let end = floor_char_boundary(message, capacity);
            if end > 0 {
                let end = aft_base::text_boundary::preserve_token_boundaries(
                    message.as_bytes(),
                    0..end,
                    capacity,
                )
                .end;
                shortened = format!(
                    "{}...<truncated {} bytes>...",
                    &message[..end],
                    message.len() - end
                );
                minimum_bytes = minimum_bytes - message.len() + shortened.len();
                body[minimum - 1] = &shortened;
                clipped = true;
            }
        }
        dropped += group.repeats.len();
        if section_lines < minimum + 1 || section_bytes < minimum_bytes {
            dropped += 1;
            continue;
        }
        for line in &body {
            if candidate.len() == FAILURE_SECTION_LINES
                || candidate.len() == section_lines
                || bytes + line.len() + 1 > section_bytes
            {
                break;
            }
            candidate.push(line);
            bytes += line.len() + 1;
        }
        if clipped || candidate.len() < body.len() + 1 {
            dropped += 1;
        }
        remaining_lines -= candidate.len();
        remaining_bytes -= bytes;
        kept.extend(candidate.into_iter().map(str::to_owned));
        if let Some(line) = repeat_line {
            remaining_lines -= 1;
            remaining_bytes -= repeat_bytes;
            kept.push(line);
            // These come on top of the section budget: with it, a run with
            // several groups would hide the failures the repeat line stands
            // for. `FAILURE_DETAIL_LINES` bounds the groups, and with them
            // these lines.
            kept.extend(group.repeat_details());
            elided.extend(group.repeats.iter().copied());
        }
    }
    (kept.join("\n"), dropped, elided)
}

test_support_visibility! {
pub(super) fn failure_summary_preserved(raw: &str, compressed: &str) -> bool {
    let lines: Vec<_> = raw.lines().collect();
    let headers = failure_list_headers(&lines);
    let successes = success_output_mask(&lines, &headers);
    let (failures, _) = read_failures(&lines, &headers, &successes).select_excerpts();
    if failures.is_empty() {
        return false;
    }
    let mut remaining = listed_failure_counts(compressed);
    let mut grouped = accounted_for_by_group_lines(&failures, compressed);
    for failure in failures {
        if grouped.remove(failure.name) {
            continue;
        }
        match remaining.get_mut(failure.name) {
            Some(count) if *count > 0 => *count -= 1,
            _ => return false,
        }
    }
    let mut saw_result = false;
    let compressed_lines: std::collections::HashSet<_> =
        compressed.lines().map(str::trim).collect();
    let folded = empty_targets::folded_results(raw, compressed);
    for (index, line) in raw.lines().map(str::trim).enumerate() {
        if line.starts_with("test result:") {
            saw_result = true;
            if !compressed_lines.contains(line) && !folded.contains(&index) {
                return false;
            }
        }
    }
    saw_result && compressed_lines.contains("failures:")
}
}

fn accounted_for_by_group_lines<'a>(
    failures: &[Failure<'a, '_>],
    compressed: &str,
) -> std::collections::HashSet<&'a str> {
    let mut grouped = std::collections::HashSet::new();
    if !compressed.lines().any(is_repeat_line) {
        return grouped;
    }
    let mut by_header = std::collections::HashMap::new();
    let mut current_header = None;
    for line in compressed.lines() {
        if libtest_stdout_name(line).is_some() {
            current_header = Some(line);
        } else if matches!(line, "failures:" | "successes:")
            || line.trim_start().starts_with("test result:")
        {
            current_header = None;
        } else if is_repeat_line(line) {
            // A generated group line follows the representative block, not a
            // failure list or a successful test's captured output.
            if let Some(header) = current_header.take() {
                by_header.insert(header, line);
            }
        }
    }
    for group in group_failures(failures) {
        if let Some(line) = by_header.get(group.section[0]) {
            if group.repeat_line().as_deref() == Some(*line) {
                grouped.extend(group.repeats);
            }
        }
    }
    grouped
}

// Libtest introduces stdout sections with a header, then repeats the header
// before an indented name list and its verdict. A test can print the same word;
// without that surrounding structure it remains ordinary captured output.
fn failure_list_headers(lines: &[&str]) -> Vec<bool> {
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            if line.trim() != "failures:" {
                return false;
            }
            let mut saw_name = false;
            for next in &lines[index + 1..] {
                let trimmed = next.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if !saw_name && libtest_stdout_name(trimmed).is_some() {
                    return true;
                }
                if next.starts_with(char::is_whitespace) && failure_name(trimmed, true).is_some() {
                    saw_name = true;
                    continue;
                }
                return saw_name && trimmed.starts_with("test result:");
            }
            false
        })
        .collect()
}

// Libtest gives captured stdout and the name list separate `successes:`
// headings. Neither is part of the subsequent failure report or verdict.
fn success_output_mask(lines: &[&str], failure_headers: &[bool]) -> Vec<bool> {
    let mut in_successes = false;
    lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let trimmed = line.trim();
            // Captured output can hold a child's own `test result:` line. The
            // section's own result comes right after its list of passed names.
            let ends_here = trimmed.starts_with("test result:")
                && (!in_successes || follows_success_names(&lines[..index]));
            if failure_headers[index] || ends_here {
                in_successes = false;
            } else if *line == "successes:" && !in_successes {
                in_successes = lines[index + 1..]
                    .iter()
                    .find(|next| !next.trim().is_empty())
                    .is_some_and(|next| {
                        libtest_stdout_name(next).is_some()
                            || *next == "successes:"
                            || next.starts_with(char::is_whitespace)
                            || next.starts_with("test result:")
                    });
            }
            in_successes
        })
        .collect()
}

/// Whether the last lines are libtest's closing `successes:` list: the heading,
/// then only indented names and blank lines.
fn follows_success_names(before: &[&str]) -> bool {
    before
        .iter()
        .rev()
        .filter(|line| !line.trim().is_empty())
        .find(|line| !line.starts_with(char::is_whitespace))
        .is_some_and(|line| *line == "successes:")
}

fn listed_failure_counts(output: &str) -> std::collections::HashMap<&str, usize> {
    let lines: Vec<_> = output.lines().collect();
    let headers = failure_list_headers(&lines);
    let successes = success_output_mask(&lines, &headers);
    let mut counts = std::collections::HashMap::new();
    for failure in read_failures(&lines, &headers, &successes).occurrences {
        if failure.listed {
            *counts.entry(failure.name).or_default() += 1;
        }
    }
    counts
}

// Status, stdout header and final list are three views of each failure,
// not three occurrences. The summary must list each reported occurrence.
fn failure_name_kind(line: &str) -> usize {
    if line.starts_with("test ") || is_nextest_verdict(line) || quiet_failure_name(line).is_some() {
        0
    } else if line.starts_with("---- ") {
        1
    } else {
        2
    }
}

fn append_cargo_test_total(
    compressed: CompressionResult,
    total: Option<&str>,
) -> CompressionResult {
    match total {
        Some(total) => compressed.map_text(|text| insert_cargo_test_total(text, total)),
        None => compressed,
    }
}

fn insert_cargo_test_total(output: &str, total: &str) -> String {
    let mut lines = output.lines().map(str::to_string).collect::<Vec<_>>();
    let insert_at = lines
        .iter()
        .rposition(|line| line.trim_start().starts_with("test result:"))
        .map_or(lines.len(), |index| index + 1);
    lines.insert(insert_at, total.to_string());
    lines.join("\n")
}

fn cargo_test_binary_header(line: &str) -> Option<&str> {
    let trimmed = line.trim_start();
    (is_cargo_status_line(line)
        && (trimmed.starts_with("Running ") || trimmed.starts_with("Doc-tests ")))
    .then_some(trimmed)
}

enum LibtestEvent {
    Start(usize),
    Result([Option<usize>; 4]),
}

impl LibtestEvent {
    fn parse(line: &str) -> Option<Self> {
        let line = line.trim_start();
        if line.starts_with("test result:") {
            let counts = ["passed", "failed", "ignored", "measured"].map(|label| {
                line.split(';').find_map(|field| {
                    let mut words = field.split_whitespace().rev();
                    (words.next()? == label).then(|| words.next()?.parse::<usize>().ok())?
                })
            });
            return Some(Self::Result(counts));
        }
        let mut words = line.strip_prefix("running ")?.split_whitespace();
        let count = words.next()?.parse().ok()?;
        matches!(words.next(), Some("test" | "tests")).then_some(Self::Start(count))
    }
}

fn libtest_result_count(counts: &[Option<usize>; 4]) -> Option<usize> {
    let &[passed, failed, ignored, _] = counts;
    passed?.checked_add(failed?)?.checked_add(ignored?)
}

fn cargo_test_total_line(
    lines: &[&str],
    successes: &[bool],
    exit_code: Option<i64>,
) -> Option<String> {
    let mut open_starts = Vec::new();
    let mut latest_match_in_group = std::collections::HashMap::new();
    let mut verdicts = Vec::new();
    let mut current_binary = None;
    let mut start_group = 0usize;
    for (index, line) in lines.iter().enumerate() {
        if successes[index] {
            continue;
        }
        if let Some(binary) = cargo_test_binary_header(line) {
            current_binary = Some(binary);
            start_group += 1;
        }
        match LibtestEvent::parse(line) {
            Some(LibtestEvent::Start(count)) => {
                open_starts.push((count, index, current_binary, start_group));
            }
            Some(LibtestEvent::Result(counts)) => {
                let start = libtest_result_count(&counts).and_then(|reported| {
                    let at = open_starts
                        .iter()
                        .rposition(|&(count, ..)| count == reported)?;
                    let (_, index, binary, group) = open_starts.remove(at);
                    let latest = latest_match_in_group
                        .entry((reported, group))
                        .or_insert(index);
                    *latest = (*latest).max(index);
                    Some((index, binary))
                });
                verdicts.push((index, start, counts));
                start_group += 1;
                // A later libtest start without a new Cargo header may be a
                // quiet binary, or a launcher whose status arrives late. Do
                // not attribute it to the previous binary by default.
                current_binary = None;
            }
            None => {}
        }
    }
    let mut passed = 0usize;
    let mut failed = 0usize;
    let mut ignored = 0usize;
    let mut binaries = 0usize;
    let mut cut_off_binaries = 0usize;
    let mut unparsed_binaries = 0usize;
    let mut result_binaries = std::collections::HashSet::new();

    // A verdict may pair with a killed helper's start rather than its parent's
    // start. Only treat the earlier same-count start as covered if both share a
    // Cargo binary header and no verdict separates them. Headerless starts may
    // be separate binaries.
    let mut unmatched_starts = open_starts
        .into_iter()
        .rev()
        .filter_map(|(count, index, binary, group)| {
            let covered = binary.is_some()
                && latest_match_in_group
                    .get(&(count, group))
                    .is_some_and(|&matched_index| matched_index > index);
            (!covered).then_some(index)
        })
        .peekable();

    // Scan backwards: the earliest start paired with a later verdict tells us
    // whether a start or result is inside a finished run. Cargo runs its test
    // binaries sequentially, so an unmatched start inside one is a helper.
    let mut earliest_later_start = lines.len();
    for (index, start, counts) in verdicts.into_iter().rev() {
        while let Some(unmatched_index) = unmatched_starts.next_if(|&start| start > index) {
            cut_off_binaries += usize::from(unmatched_index < earliest_later_start);
        }
        // Check pairing before nested filtering: a nested result still needs
        // its own start, even though its counts are not summed separately.
        let Some((start_index, binary)) = start else {
            return None;
        };
        let nested = earliest_later_start < index;
        earliest_later_start = earliest_later_start.min(start_index);
        if nested {
            continue;
        }
        // Cargo's optional Running header is only additional evidence of a
        // repeated excerpt; quiet cargo output still has enough pairing
        // information.
        if let Some(binary) = binary {
            if !result_binaries.insert(binary) {
                return None;
            }
        }
        binaries += 1;
        match counts {
            [Some(binary_passed), Some(binary_failed), Some(binary_ignored), _] => {
                passed = passed.saturating_add(binary_passed);
                failed = failed.saturating_add(binary_failed);
                ignored = ignored.saturating_add(binary_ignored);
            }
            _ => unparsed_binaries += 1,
        }
    }
    cut_off_binaries += unmatched_starts
        .filter(|&index| index < earliest_later_start)
        .count();

    // Cargo announces each binary on stderr, which can be captured apart from
    // the tests' own lines, so a start then has no header beside it. If every
    // announced binary reported, a start left over is a test's own child. That
    // holds only for a run that succeeded: a child can also report just before
    // its parent is killed.
    let announced = lines
        .iter()
        .zip(successes)
        .filter(|(line, success)| !**success && cargo_test_binary_header(line).is_some())
        .count();
    let succeeded = exit_code == Some(0)
        && !lines
            .iter()
            .any(|line| line.trim_start().starts_with("error: test failed"));
    if succeeded && announced == binaries {
        cut_off_binaries = 0;
    }

    if binaries == 0 || binaries + cut_off_binaries < 2 {
        return None;
    }

    let binary_label = if binaries == 1 { "binary" } else { "binaries" };
    let mut total = format!(
        "cargo test total: {passed} passed, {failed} failed, {ignored} ignored across {binaries} {binary_label}"
    );
    let mut incomplete = Vec::new();
    if lines
        .iter()
        .any(|line| line.trim_start().starts_with("error: could not compile"))
    {
        incomplete.push("one or more test binaries failed to compile".to_string());
    }
    if cut_off_binaries == 1 {
        incomplete.push("1 test binary was cut off before reporting a result".to_string());
    } else if cut_off_binaries > 1 {
        incomplete.push(format!(
            "{cut_off_binaries} test binaries were cut off before reporting a result"
        ));
    }
    if unparsed_binaries == 1 {
        incomplete.push("1 test result could not be parsed".to_string());
    } else if unparsed_binaries > 1 {
        incomplete.push(format!(
            "{unparsed_binaries} test results could not be parsed"
        ));
    }
    if !incomplete.is_empty() {
        total.push_str(" (incomplete: ");
        total.push_str(&incomplete.join("; "));
        total.push(')');
    }
    Some(total)
}

fn trim_trailing_lines(input: &str) -> String {
    input
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n")
}

/// Lines to prefer over ordinary context in a byte-capped bash reply.
pub struct TestVerdict {
    pub required: Vec<usize>,
    pub empty_results: Vec<usize>,
    pub failure_names: Vec<usize>,
    pub panic_locations: Vec<usize>,
    pub failure_details: Vec<usize>,
    pub final_error: Option<usize>,
    /// Inclusive end of a failure summary already placed before other output.
    pub leading_failure_end: Option<usize>,
}

pub fn test_verdict(lines: &[&str]) -> Option<TestVerdict> {
    use std::collections::HashSet;

    if !lines.iter().any(|line| {
        is_cargo_test_signature_line(line.trim_start()) || is_nextest_verdict(line.trim_start())
    }) {
        return None;
    }

    let mut required = Vec::new();
    let mut empty_results = Vec::new();
    let mut failure_names = Vec::new();
    let mut panic_locations = Vec::new();
    let mut final_error = None;
    let mut names = std::collections::HashMap::<_, [usize; 3]>::new();
    let mut locations = HashSet::new();
    let failure_headers = failure_list_headers(lines);
    let successes = success_output_mask(lines, &failure_headers);
    let mut in_failure_list = false;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if successes[index] {
            in_failure_list = false;
            continue;
        }
        if failure_headers[index] {
            in_failure_list = true;
            continue;
        }
        let failure_name = failure_name(trimmed, in_failure_list);
        if trimmed.starts_with("---- ") || (!trimmed.is_empty() && failure_name.is_none()) {
            in_failure_list = false;
        }
        let is_name = failure_name.is_some_and(|name| {
            let counts = names.entry(name).or_default();
            let previous = *counts.iter().max().unwrap();
            let kind = failure_name_kind(trimmed);
            counts[kind] += 1;
            counts[kind] > previous
        });
        if is_name {
            failure_names.push(index);
        }
        let is_location = locations.len() < FAILURE_DETAIL_LINES
            && panic_site(lines, index).is_some_and(|site| locations.insert(site));
        if is_location {
            panic_locations.push(index);
        }
        if is_error_diagnostic(line) {
            final_error = Some(index);
        }
        if trimmed.starts_with(
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out;",
        ) {
            empty_results.push(index);
        } else if is_name
            || is_location
            || trimmed.starts_with("test result:")
            || trimmed.starts_with("cargo test total:")
            || trimmed.starts_with("Summary [")
            || trimmed.starts_with("error: test failed, to rerun")
        {
            required.push(index);
        }
    }
    let failure_details =
        bounded_failure_verdict_lines(lines, &failure_headers, &successes).unwrap_or_default();
    if !failure_details.is_empty() {
        required.extend(&failure_details);
        required.sort_unstable();
        required.dedup();
    }
    let leading_failure_end = if failure_headers[0] || libtest_stdout_name(lines[0]).is_some() {
        lines
            .iter()
            .enumerate()
            .find(|(index, line)| {
                !successes[*index] && line.trim_start().starts_with("test result:")
            })
            .and_then(|(first, _)| {
                failure_headers[..first]
                    .iter()
                    .any(|header| *header)
                    .then_some(first)
            })
            .and_then(|first| {
                lines[first..]
                    .iter()
                    .enumerate()
                    .take_while(|(_, line)| line.trim_start().starts_with("test result: FAILED."))
                    .last()
                    .map(|(offset, _)| first + offset)
            })
    } else {
        None
    };
    Some(TestVerdict {
        required,
        empty_results,
        failure_names,
        panic_locations,
        failure_details,
        final_error,
        leading_failure_end,
    })
}

fn panic_site<'a>(lines: &[&'a str], index: usize) -> Option<&'a str> {
    let line = lines[index].trim();
    if line.starts_with("thread '") {
        let (_, site) = line.rsplit_once(" panicked at ")?;
        // Older Rust versions put the quoted message before the location.
        return Some(site.rsplit_once("', ").map_or(site, |(_, site)| site));
    }
    // A panic header may end before the location, which is on the next line.
    let previous = lines.get(index.checked_sub(1)?)?.trim();
    (previous.starts_with("thread '") && previous.ends_with(" panicked at")).then_some(line)
}

fn bounded_failure_verdict_lines(
    lines: &[&str],
    failure_headers: &[bool],
    successes: &[bool],
) -> Option<Vec<usize>> {
    let mut required = Vec::new();
    let mut in_section = false;
    let mut in_list = false;
    let mut section_lines = 0;
    let mut detail_lines = 0;
    let mut bytes = 0;
    for (index, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if successes[index] {
            in_section = false;
            in_list = false;
            continue;
        }
        if libtest_stdout_name(line).is_some() {
            in_section = true;
            in_list = false;
            section_lines = 0;
        } else if failure_headers[index] {
            in_list = in_section;
            if in_list {
                required.push(index);
            }
            in_section = false;
            continue;
        } else if trimmed.starts_with("test result:")
            || trimmed.starts_with("cargo test total:")
            || trimmed.starts_with("error: test failed, to rerun")
        {
            in_section = false;
            in_list = false;
        }
        if trimmed.is_empty() {
            continue;
        }
        if in_section {
            let repeat_line = is_repeat_line(line);
            // The folded tests listed below a repeat line are context: a short
            // preview keeps the shown failure and the verdicts first.
            in_section = !repeat_line;
            section_lines += usize::from(!repeat_line);
            detail_lines += 1;
            if section_lines > FAILURE_SECTION_LINES || detail_lines > FAILURE_DETAIL_LINES {
                return None;
            }
            bytes += line.len() + 1;
            if bytes > FAILURE_DETAIL_BYTES {
                return None;
            }
            required.push(index);
        } else if in_list {
            // Names stay with their heading but do not spend the budget for
            // the panic message and its surrounding detail.
            if failure_name(trimmed, true).is_some() {
                required.push(index);
            } else {
                in_list = false;
            }
        }
    }
    (detail_lines > 0).then_some(required)
}

fn is_nextest_verdict(line: &str) -> bool {
    ["FAIL [", "TIMEOUT [", "Summary ["]
        .iter()
        .any(|prefix| line.starts_with(prefix))
}

fn libtest_stdout_name(line: &str) -> Option<&str> {
    line.strip_prefix("---- ")?.strip_suffix(" stdout ----")
}

fn quiet_failure_name(line: &str) -> Option<&str> {
    let name = line.strip_suffix(" --- FAILED")?;
    (!name.is_empty() && !name.contains(char::is_whitespace)).then_some(name)
}

fn failure_name(line: &str, in_failure_list: bool) -> Option<&str> {
    if let Some(name) = line
        .strip_prefix("test ")
        .and_then(|line| line.strip_suffix(" ... FAILED"))
    {
        return Some(name);
    }
    if let Some(name) = quiet_failure_name(line) {
        return Some(name);
    }
    if let Some(name) = libtest_stdout_name(line) {
        return Some(name);
    }
    if line.starts_with("FAIL [") || line.starts_with("TIMEOUT [") {
        return line.split_once(']').map(|(_, name)| name.trim());
    }
    // The second libtest `failures:` block lists bare names, one per line.
    if in_failure_list && !line.is_empty() && !line.contains(char::is_whitespace) {
        return Some(line);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compress::caps::DropClass;
    use crate::compress::{
        builtin_filters, compress_with_registry_exit_code, toml_filter::build_registry,
    };

    const HOST_SUPERVISOR_FAILURES: &str = include_str!(
        "../../../aft/tests/integration/fixtures/compress_filters/cargo-test/host-supervisor-two-failures.stdout"
    );

    #[test]
    fn cargo_build_success_keeps_one_pathless_warning_and_excludes_aggregates() {
        let raw = concat!(
            "   Compiling probe-demo v0.1.0\n",
            "warning: redundant linker flag\n",
            "warning: 1 warning emitted\n",
            "warning: `probe-demo` (bin \"headless-probe\") generated 1 warning\n",
            "    Finished `release` profile [optimized] target(s) in 0.16s\n",
        );
        let result = CargoCompressor.compress_with_exit_code("cargo build", raw, Some(0));
        assert_eq!(
            result.text,
            "    Finished `release` profile [optimized] target(s) in 0.16s\n1 warning\nwarning: redundant linker flag"
        );
        assert!(result.dropped_by_class.is_empty());
    }

    #[test]
    fn cargo_build_success_without_diagnostic_warnings_keeps_legacy_output() {
        let finished = "    Finished `release` profile [optimized] target(s) in 0.16s\n";
        for raw in [
            format!("   Compiling probe-demo v0.1.0\n{finished}"),
            format!(
                "warning: `probe-demo` (bin \"headless-probe\") generated 2 warnings\n{finished}"
            ),
        ] {
            let result = CargoCompressor.compress_with_exit_code("cargo build", &raw, Some(0));
            assert_eq!(result.text, raw);
            assert!(result.dropped_by_class.is_empty());
        }
    }

    #[test]
    fn cargo_build_requires_known_success_and_a_finish_line_to_compact_warnings() {
        let fixture = include_str!("../../tests/fixtures/cargo_build_release_warnings.txt");
        let (without_finish, _) = fixture.rsplit_once("    Finished ").unwrap();
        for (raw, exit) in [
            (fixture, None),
            (fixture, Some(101)),
            (without_finish, Some(0)),
        ] {
            let result = CargoCompressor.compress_with_exit_code("cargo build", raw, exit);
            assert!(result.text.starts_with("warning: variable does not need to be mutable\n --> src/main.rs:2:9\n  |\n2 |     let mut point_00 = 0;"));
        }
    }

    #[test]
    fn cargo_build_failure_keeps_a_full_error_block() {
        let error = concat!(
            "error[E0308]: mismatched types\n",
            " --> src/main.rs:3:18\n",
            "  |\n",
            "3 |     let n: u32 = \"no\";\n",
            "  |            ---   ^^^^ expected `u32`, found `&str`\n",
        );
        let raw = format!(
            "{}{error}\nerror: could not compile `probe-demo` (bin \"headless-probe\") due to 1 previous error\n",
            "   Compiling probe-demo v0.1.0\n".repeat(40),
        );
        let result = CargoCompressor.compress_with_exit_code("cargo build", &raw, Some(101));
        assert!(!result.text.contains("Compiling probe-demo"));
        assert!(result.text.contains(error));
    }

    #[test]
    fn cargo_test_printed_failure_header_is_not_a_failure_list() {
        let raw = format!("{}running 1 test\ntest tests::foo ... FAILED\n\nfailures:\n\n---- tests::foo stdout ----\nthread 'tests::foo' panicked at src/lib.rs:1:1:\nfailures:\nnot_a_test\n\nfailures:\n    tests::foo\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\nerror: test failed, to rerun pass `--lib`\n", "   Compiling fixture v0.1.0\n".repeat(80));
        let registry = build_registry(builtin_filters::ALL, None, None);
        let result = compress_with_registry_exit_code("cargo test", &raw, Some(101), &registry);
        assert!(result.bounded_cargo_test_details);
        assert!(
            result.text.contains("failures:\nnot_a_test\n"),
            "{}",
            result.text
        );
        assert!(!result.text.lines().any(|line| line == "    not_a_test"));
        assert_eq!(listed_failure_counts(&raw), [("tests::foo", 1)].into());
        assert_eq!(
            listed_failure_counts(&result.text),
            [("tests::foo", 1)].into()
        );
        assert!(failure_summary_preserved(&raw, &result.text));
    }

    #[test]
    fn cargo_test_show_output_prioritizes_the_only_failure() {
        // A long event dump and verbose successful stdout both exceed the
        // space reserved for the failure preview.
        let raw = include_str!("../../tests/fixtures/cargo_test_show_output.txt")
            .replace("{SUCCESS_OUTPUT}", &"family inventory row\n".repeat(150))
            .replace(
                "{EVENTS}",
                &"LogEvent { outcome: interrupted }, ".repeat(60),
            );
        let registry = build_registry(builtin_filters::ALL, None, None);
        let result = compress_with_registry_exit_code(
            "bash scripts/linux-preflight.sh",
            &raw,
            Some(101),
            &registry,
        );

        let failed = "store_actor::differential::warm::startup_shapes::startup_request_shape_warm_spends_its_budget_on_the_newest_idle_heads";
        assert!(result.bounded_cargo_test_details);
        assert_eq!(result.dropped_by_class.get(&DropClass::Failure), Some(&1));
        assert!(result
            .text
            .starts_with(&format!("---- {failed} stdout ----\n")));
        let (failure, context) = result.text.split_once("successes:\n").unwrap();
        assert!(failure.contains("startup_shapes.rs:83:9:"));
        assert!(failure.contains("expected one warm-pass summary, got [LogEvent"));
        assert!(failure.contains("...<truncated "));
        assert!(failure.contains(&format!(
            "failures:\n    {failed}\ntest result: FAILED. 1448 passed; 1 failed;"
        )));
        assert!(!failure.contains("test result: ok."));
        assert!(context.contains("served: compared 42 rows"));
        assert!(context.contains("readers shared one load"));
        assert!(context.contains("route opener panicked"));
        assert!(context.contains("test result: ok. 143 passed; 0 failed;"));
        assert!(result
            .text
            .contains("cargo test total: 1814 passed, 1 failed, 13 ignored across 3 binaries"));
        assert!(result
            .text
            .ends_with("lib/bin executed=1814 ignored=13 excluded=0 binaries=3"));

        let lines: Vec<_> = result.text.lines().collect();
        let verdict = test_verdict(&lines).unwrap();
        let kept: Vec<_> = verdict.required.iter().map(|&index| lines[index]).collect();
        assert!(kept
            .iter()
            .any(|line| line.starts_with("expected one warm-pass summary")));
        assert!(kept.contains(&"failures:"));
        assert!(kept.iter().any(|line| line.trim() == failed));
        assert!(!kept
            .iter()
            .any(|line| line.contains("---- account_routing::")
                || line.contains("panicked at account_routing_transport_tests.rs")));
    }

    #[test]
    fn cargo_test_reserves_final_line_before_spending_detail_budget() {
        let final_line = format!("warning: final status {}", "x".repeat(1100));
        let raw = format!("{HOST_SUPERVISOR_FAILURES}{final_line}\n");
        let result = compress_test(&raw, Some(101));
        assert_eq!(result.text.lines().last(), Some(final_line.as_str()));
        assert!(
            result.text.len() <= FAILURE_DETAIL_BYTES,
            "{} bytes",
            result.text.len()
        );
        assert!(failure_summary_preserved(&raw, &result.text));
    }

    #[test]
    fn cargo_test_ckdesk_groups_repeated_dacl_panics() {
        // The capture retains 12 of the 46 failure blocks and the original
        // Cargo verdict; the group count describes only the retained blocks.
        let raw = include_str!("../../tests/fixtures/cargo_test_ckdesk_dacl.txt");
        let registry = build_registry(builtin_filters::ALL, None, None);
        let result = compress_with_registry_exit_code("cargo test", raw, Some(101), &registry);
        let out = &result.text;

        assert!(result.bounded_cargo_test_details);
        assert_eq!(out.matches(" stdout ----").count(), 1, "{out}");
        assert!(out.contains(
            "shared_budget_race_held_apply_does_not_survive_the_same_pair_refresh stdout ----"
        ));
        assert!(out.contains(r#"Invalid { reason: "connection-file directory target/scratch\\shared-4688-0 is not owner-only: DACL grants access to another user or group" }"#));
        let group = out.lines().find(|line| is_repeat_line(line)).unwrap();
        assert!(group.starts_with("Same cause in 11 more tests: "));
        assert!(group.ends_with(", and 9 more. The task's raw output lists all of them."));
        assert!(group.contains(
            "shared_budget_race_editing_back_to_the_current_amount_leaves_nothing_to_review"
        ));
        assert!(group
            .contains("shared_budget_race_hover_hold_and_repeat_do_not_approve_an_extra_write"));
        // The first five folded tests are listed with their own location and
        // message; the rest are only counted.
        assert!(out.contains(
            r"shared_budget_race_late_check_is_discarded_after_script_cover_or_owner_loss at src\source\settings_reads\shared\transport\window_tests\service.rs:188:10: called"
        ));
        assert!(out.contains("\n  ... 6 tests omitted ...\n"), "{out}");
        assert!(!out.contains("shared_budget_reconnect_wrong_computer_cannot_observe_the_review"));
        assert!(!out.contains("Unpacking "));
        assert!(!out.contains(" --- FAILED"));
        assert!(out.contains("test result: FAILED. 2 passed; 46 failed; 2 ignored;"));
        assert!(out.ends_with(
            "error: test failed, to rerun pass `-p alfonso-desktop --bin alfonso-desktop`"
        ));
        let folded: usize = out
            .lines()
            .filter(|line| line.starts_with("  source::"))
            .map(|line| line.len() + 1)
            .sum();
        assert!(out.len() - folded <= FAILURE_DETAIL_BYTES);

        let wrong_count = out.replace(
            "Same cause in 11 more tests:",
            "Same cause in 10 more tests:",
        );
        assert!(!failure_summary_preserved(raw, &wrong_count));
    }

    #[test]
    fn cargo_test_groups_short_failure_output() {
        let raw = "running 2 tests\nfailures:\n\n\
            ---- first stdout ----\nthread 'first' panicked at lib.rs:1:2:\nrequest 41: access denied\n\n\
            ---- second stdout ----\nthread 'second' panicked at lib.rs:3:4:\nrequest 73: access denied\n\n\
            failures:\n    first\n    second\n\n\
            test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out\n";
        assert!(raw.len() < SHORT_OUTPUT_BYTES);
        let compressed = CargoCompressor.compress_with_exit_code("cargo test", raw, Some(101));
        assert!(compressed.text.contains(
            "Same cause in 1 more tests: second. The task's raw output lists all of them."
        ));
        assert!(compressed.text.contains("request 41: access denied"));
        assert!(compressed
            .text
            .contains("\n  second at lib.rs:3:4: request 73: access denied\n"));
        assert!(!compressed.text.contains("---- second stdout ----"));
    }

    #[test]
    fn cargo_test_shows_distinct_causes_and_keeps_names_of_unshown_groups() {
        let mut raw = String::from("running 6 tests\nfailures:\n");
        for (index, reason) in [
            "access denied",
            "missing key",
            "access denied",
            "missing key",
            "connection refused",
            "connection refused",
        ]
        .into_iter()
        .enumerate()
        {
            raw.push_str(&format!("---- case_{index} stdout ----\nthread 'case_{index}' panicked at src/lib.rs:5:{index}:\n"));
            if index >= 4 {
                // Leave no room for the last group's repeat line.
                raw.push_str(&format!("{}\n", "x".repeat(FAILURE_DETAIL_BYTES)));
            }
            raw.push_str(&format!("request {index}: {reason}\n\n"));
        }
        raw.push_str("failures:\n    case_0\n    case_1\n    case_2\n    case_3\n    case_4\n    case_5\ntest result: FAILED. 0 passed; 6 failed; 0 ignored; 0 measured; 0 filtered out\n");
        let out = compress_test(&raw, Some(101)).text;
        let (details, names) = out.split_once("failures:\n").unwrap();
        assert!(details.contains("request 0: access denied"), "{out}");
        assert!(details.contains("request 1: missing key"), "{out}");
        assert!(
            details.contains("Same cause in 1 more tests: case_2."),
            "{out}"
        );
        assert!(
            details.contains("Same cause in 1 more tests: case_3."),
            "{out}"
        );
        assert!(
            !names.contains("case_2") && !names.contains("case_3"),
            "{out}"
        );
        assert!(names.contains("    case_4\n    case_5\n"), "{out}");
        assert!(failure_summary_preserved(&raw, &out));
    }

    #[test]
    fn cargo_test_caps_failure_details_but_keeps_every_failure_name() {
        let mut output = String::from("running 40 tests\n\nfailures:\n\n");
        for index in 0..40 {
            output.push_str(&format!(
                "---- case_{index} stdout ----\nthread 'case_{index}' panicked at src/lib.rs:{index}:1\nstack line {index}\n\n"
            ));
        }
        output.push_str("failures:\n");
        for index in 0..40 {
            output.push_str(&format!("    case_{index}\n"));
        }
        output.push_str(
            "\ntest result: FAILED. 0 passed; 40 failed; 0 ignored; 0 measured; 0 filtered out\n",
        );

        let result = compress_test(&output, None);

        assert!(
            result
                .dropped_by_class
                .get(&DropClass::Failure)
                .copied()
                .unwrap_or(0)
                > 0
        );
        let (details, names) = result.text.split_once("failures:\n").expect("failure list");
        assert!(details.lines().count() <= FAILURE_DETAIL_LINES + 1);
        assert!(result.text.len() <= FAILURE_DETAIL_BYTES);
        assert!(details.contains("---- case_0 stdout ----"));
        assert!(details.contains("stack line 0"));
        assert!(!details.contains("---- case_39 stdout ----"));
        for index in 0..40 {
            assert!(names
                .lines()
                .any(|line| line == format!("    case_{index}")));
        }
        assert!(result.had_inner_drop);
        assert!(!result.offset_hint_eligible);
    }

    #[test]
    fn cargo_test_compile_error_preserves_diagnostic_with_unknown_exit() {
        let output = r#"   Compiling demo v0.1.0 (/tmp/demo)
error[E0432]: unresolved import `crate::missing`
 --> src/lib.rs:1:5
  |
1 | use crate::missing;
  |     ^^^^^^^^^^^^^^ no `missing` in the root

error: could not compile `demo` (lib test) due to 1 previous error
"#;

        let result = compress_test(output, None);

        assert!(result.text.contains("error[E0432]"));
        assert!(result.text.contains("unresolved import"));
        assert!(result.text.contains("error: could not compile"));
    }

    #[test]
    fn cargo_test_sums_results_even_when_output_is_wrapped() {
        // libtest's `running N tests` counts every test it lists, ignored ones included.
        let output = "runner: cargo test\nrunning 3 tests\ntest result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\nrunning 4 tests\ntest result: FAILED. 1 passed; 1 failed; 2 ignored; 0 measured; 0 filtered out\n";

        assert!(CargoCompressor.matches_output(output));
        let result = compress_test(output, Some(101));

        assert!(
            result
                .text
                .lines()
                .any(|line| line
                    == "cargo test total: 3 passed, 1 failed, 3 ignored across 2 binaries"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_total_omits_results_without_libtest_starts() {
        let output = "test result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\ntest result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";

        let result = compress_test(output, Some(0));

        assert_eq!(result.text, output.trim_end());
        assert!(!result.text.contains("cargo test total:"));
    }

    #[test]
    fn cargo_test_total_omits_mismatched_or_reused_libtest_starts() {
        let mismatch = "running 2 tests\ntest result: ok. 1 passed; 0 failed; 0 ignored\nrunning 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored\n";
        let reused = "running 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored\ntest result: ok. 1 passed; 0 failed; 0 ignored\nrunning 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored\n";
        let measured_is_not_a_listed_test = "running 1 test\ntest result: ok. 0 passed; 0 failed; 0 ignored; 1 measured\nrunning 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored\n";
        let nested_unmatched = "running 2 tests\ntest result: ok. 1 passed; 0 failed; 0 ignored\nrunning 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored\ntest result: ok. 2 passed; 0 failed; 0 ignored\nrunning 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored\n";

        for output in [
            mismatch,
            reused,
            measured_is_not_a_listed_test,
            nested_unmatched,
        ] {
            let result = compress_test(output, Some(0));
            assert!(
                !result.text.contains("cargo test total:"),
                "{}",
                result.text
            );
        }
    }

    #[test]
    fn cargo_test_quiet_output_sums_paired_libtest_results() {
        let output = "running 3 tests\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\nrunning 4 tests\ntest result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n";

        let result = compress_test(output, Some(0));

        assert!(result.text.lines().any(
            |line| line == "cargo test total: 7 passed, 0 failed, 0 ignored across 2 binaries"
        ));
    }

    #[test]
    fn cargo_test_ckdesk_repeated_result_does_not_invent_a_total() {
        let raw = include_str!("../../tests/fixtures/cargo_test_ckdesk_repeated_result.txt");
        let registry = build_registry(builtin_filters::ALL, None, None);
        let result = compress_with_registry_exit_code(
            "ck motor run --platform macos",
            raw,
            Some(1),
            &registry,
        );
        let out = &result.text;
        let name = "queue::dropping_the_service_stops_every_renderer";

        assert!(result.bounded_cargo_test_details, "{out}");
        assert!(!out.contains("cargo test total:"), "{out}");
        assert_eq!(
            out.matches("test result: FAILED. 29 passed; 1 failed; 1 ignored;")
                .count(),
            2,
            "{out}"
        );
        assert_eq!(out.matches(&format!("---- {name} stdout ----")).count(), 1);
        assert_eq!(
            out.lines()
                .filter(|line| *line == format!("    {name}"))
                .count(),
            1,
            "{out}"
        );
        assert!(out.contains("timeout: []; expected 2 running renderers"));
        assert!(failure_summary_preserved(raw, out));
    }

    #[test]
    fn cargo_test_repeated_excerpt_does_not_double_count_its_failure() {
        let binary = concat!(
            "     Running unittests src/lib.rs (target/debug/deps/example-123)\n",
            "running 1 test\n",
            "test example::fails ... FAILED\n",
            "failures:\n\n",
            "---- example::fails stdout ----\n",
            "thread 'example::fails' panicked at src/lib.rs:2:3:\n",
            "expected the renderer to stop\n\n",
            "failures:\n    example::fails\n\n",
            "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
        );
        let raw = binary.repeat(2);

        let result = compress_test(&raw, Some(101));
        let out = &result.text;

        assert!(!out.contains("cargo test total:"), "{out}");
        assert_eq!(out.matches("test result: FAILED.").count(), 2, "{out}");
        assert_eq!(out.matches("---- example::fails stdout ----").count(), 1);
        assert_eq!(
            out.lines()
                .filter(|line| *line == "    example::fails")
                .count(),
            1
        );
        assert!(failure_summary_preserved(&raw, out));

        // A second invocation of the same executable can fail at the same
        // assertion. Distinct verdicts are evidence that this is not a copy.
        let rerun = binary.replace("finished in 0.01s", "finished in 0.02s");
        let raw = format!("{binary}{rerun}");
        let out = compress_test(&raw, Some(101)).text;
        assert_eq!(
            out.matches("---- example::fails stdout ----").count(),
            2,
            "{out}"
        );
        assert!(failure_summary_preserved(&raw, &out));
    }

    #[test]
    fn cargo_test_keeps_same_name_in_separate_headerless_runs() {
        // Cargo's runner headers go to stderr; a stdout capture has only the
        // test-harness reports, even with multiple binaries and --no-fail-fast.
        let run = |path, reason| {
            format!(concat!(
                "\nrunning 1 test\n",
                "test tests::opens_config ... FAILED\n\n",
                "failures:\n\n",
                "---- tests::opens_config stdout ----\n\n",
                "thread 'tests::opens_config' panicked at {}:12:5:\n",
                "{}\n\n\n",
                "failures:\n    tests::opens_config\n\n",
                "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n",
            ), path, reason)
        };
        let first = run("src/lib.rs", "could not read the default configuration");
        let second = run("tests/cli.rs", "missing configuration did not exit");
        let registry = build_registry(builtin_filters::ALL, None, None);

        // Two binaries can also compile the same test from a shared source file.
        for (next, reason) in [
            (&second, "missing configuration did not exit"),
            (&first, "could not read the default configuration"),
        ] {
            let raw = format!("{first}{next}");
            let result = compress_with_registry_exit_code(
                "cargo test --no-fail-fast",
                &raw,
                Some(101),
                &registry,
            );
            let out = &result.text;
            assert!(result.bounded_cargo_test_details, "{out}");
            assert_eq!(
                listed_failure_counts(out).get("tests::opens_config"),
                Some(&2),
                "{out}"
            );
            assert_eq!(
                out.matches("---- tests::opens_config stdout ----").count(),
                2,
                "{out}"
            );
            assert!(
                out.contains("could not read the default configuration"),
                "{out}"
            );
            assert!(out.contains(reason), "{out}");
            assert!(failure_summary_preserved(&raw, out));
            assert!(!failure_summary_preserved(&raw, &first));
        }
    }

    #[test]
    fn cargo_test_groups_same_cause_across_repeated_excerpts() {
        let run = concat!(
            "     Running tests/worker.rs (target/debug/deps/worker-99b8703961eee412)\n\n",
            "running 2 tests\n",
            "test stops_on_cancel ... FAILED\n",
            "test stops_on_shutdown ... FAILED\n\n",
            "failures:\n\n",
            "---- stops_on_cancel stdout ----\n\n",
            "thread 'stops_on_cancel' (29004) panicked at tests/worker.rs:17:5:\n",
            "worker did not stop after 30 seconds\n\n\n",
            "---- stops_on_shutdown stdout ----\n\n",
            "thread 'stops_on_shutdown' (29005) panicked at tests/worker.rs:29:5:\n",
            "worker did not stop after 60 seconds\n\n\n",
            "failures:\n    stops_on_cancel\n    stops_on_shutdown\n\n",
            "test result: FAILED. 0 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 60.00s\n\n",
            "error: test failed, to rerun pass `--test worker`\n",
        );
        let raw = format!("{run}\n=== Linux failed; the end of its output:\n{run}");
        let registry = build_registry(builtin_filters::ALL, None, None);

        let result = compress_with_registry_exit_code("run-tests", &raw, Some(1), &registry);
        let out = &result.text;
        assert!(result.bounded_cargo_test_details, "{out}");
        assert_eq!(out.matches(" stdout ----").count(), 1, "{out}");
        assert!(out.contains("Same cause in 1 more tests: stops_on_shutdown. The task's raw output lists all of them."), "{out}");
        assert!(failure_summary_preserved(&raw, out));
    }

    #[test]
    fn cargo_test_groups_parent_failures_across_child_run() {
        let parent_start = concat!(
            "     Running tests/config.rs (target/debug/deps/config-99b8703961eee412)\n\n",
            "running 3 tests\n",
            "test opens_config ... FAILED\n\n",
        );
        let child = concat!(
            "running 1 test\n",
            "test validates_fixture ... FAILED\n\n",
            "failures:\n\n",
            "---- validates_fixture stdout ----\n\n",
            "thread 'validates_fixture' (14810) panicked at tests/child.rs:12:5:\n",
            "invalid fixture format\n\n\n",
            "failures:\n    validates_fixture\n\n",
            "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n",
        );
        let parent_end = concat!(
            "test runs_child_harness ... ok\n",
            "test reads_config ... FAILED\n\n",
            "failures:\n\n",
            "---- opens_config stdout ----\n\n",
            "thread 'opens_config' (14806) panicked at tests/config.rs:17:5:\n",
            "could not read the default configuration\n\n\n",
            "---- reads_config stdout ----\n\n",
            "thread 'reads_config' (14807) panicked at tests/config.rs:29:5:\n",
            "could not read the default configuration\n\n\n",
            "failures:\n    opens_config\n    reads_config\n\n",
            "test result: FAILED. 1 passed; 2 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n",
            "error: test failed, to rerun pass `--test config`\n",
        );
        for launcher in [
            "",
            "     Running tests/child.rs (target/debug/deps/child-021880f428a07e59)\n\n",
        ] {
            let run = format!("{parent_start}{launcher}{child}{parent_end}");
            for raw in [&run, &run.repeat(2)] {
                let out = compress_test(raw, Some(101)).text;
                let counts = listed_failure_counts(&out);
                assert_eq!(counts.get("opens_config"), Some(&1), "{out}");
                assert_eq!(counts.get("validates_fixture"), Some(&1), "{out}");
                assert!(out.contains("invalid fixture format"), "{out}");
                assert!(out.contains("Same cause in 1 more tests: reads_config. The task's raw output lists all of them."), "{out}");
                assert!(!out.contains("cargo test total:"), "{out}");
                assert!(failure_summary_preserved(raw, &out), "{out}");
            }
        }
    }

    #[test]
    fn cargo_test_total_marks_binaries_that_failed_to_compile() {
        let output = "running 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\nrunning 3 tests\ntest result: ok. 2 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\nerror: could not compile `broken` (bin test) due to 1 previous error\n";

        let result = compress_test(output, Some(101));

        assert!(result
            .text
            .contains("cargo test total: 3 passed, 0 failed, 1 ignored across 2 binaries"));
        assert!(result
            .text
            .contains("incomplete: one or more test binaries failed to compile"));
        assert!(!result.text.contains("cut off"), "{}", result.text);
    }

    #[test]
    fn cargo_test_total_marks_binaries_without_a_result_as_incomplete() {
        let output = "running 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\nrunning 2 tests\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\nrunning 1 test\n";

        let result = compress_test(output, Some(0));

        assert!(result
            .text
            .contains("cargo test total: 3 passed, 0 failed, 0 ignored across 2 binaries"));
        assert!(result
            .text
            .contains("incomplete: 1 test binary was cut off before reporting a result"));
    }

    #[test]
    fn cargo_test_total_keeps_finished_binaries_after_abort() {
        let output = concat!(
            "     Running unittests src/lib.rs (target/debug/deps/example-123)\n",
            "\nrunning 20 tests\n",
            "     Running tests/foo.rs (target/debug/deps/foo-456)\n",
            "\nrunning 3 tests\n",
            "\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
            "error: 1 target failed:\n    `--lib`\n",
        );

        let result = compress_test(output, Some(101));

        assert!(
            result.text.lines().any(|line| line
                == "cargo test total: 3 passed, 0 failed, 0 ignored across 1 binary (incomplete: 1 test binary was cut off before reporting a result)"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_total_keeps_finished_binaries_around_abort() {
        let output = concat!(
            "     Running unittests src/lib.rs (target/debug/deps/example-123)\n",
            "\nrunning 2 tests\n",
            "\ntest result: ok. 1 passed; 0 failed; 1 ignored; 0 measured; 0 filtered out\n",
            "     Running tests/foo.rs (target/debug/deps/foo-456)\n",
            "\nrunning 20 tests\n",
            "   Doc-tests example\n",
            "\nrunning 3 tests\n",
            "\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
            "error: 1 target failed:\n    `--test foo`\n",
        );

        let result = compress_test(output, Some(101));

        assert!(
            result.text.lines().any(|line| line
                == "cargo test total: 4 passed, 0 failed, 1 ignored across 2 binaries (incomplete: 1 test binary was cut off before reporting a result)"),
            "{}",
            result.text
        );
    }

    const CARGO_TEST_WITH_KILLED_CHILDREN: &str = concat!(
        "     Running unittests src/lib.rs (target/debug/deps/cerebellum-123)\n",
        "\nrunning 3 tests\n",
        "\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
        "     Running tests/config.rs (target/debug/deps/config-456)\n",
        "\nrunning 2 tests\n",
        "\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
        "     Running tests/cerebellum_linux.rs (target/debug/deps/cerebellum_linux-789)\n",
        "\nrunning 172 tests\n",
        "\nrunning 1 test\n",
        "test launcher_death_before_release ... ok\n",
        "\nrunning 1 test\n",
        "test launcher_death_during_release ... ok\n",
        "\nrunning 1 test\n",
        "test launcher_death_after_release ... ok\n",
        "\ntest result: ok. 145 passed; 0 failed; 27 ignored; 0 measured; 0 filtered out; finished in 0.42s\n",
    );

    #[test]
    fn cargo_test_total_ignores_nested_starts_without_results() {
        let result = compress_test(CARGO_TEST_WITH_KILLED_CHILDREN, Some(0));

        assert!(
            result.text.lines().any(|line| line
                == "cargo test total: 150 passed, 0 failed, 27 ignored across 3 binaries"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_total_counts_announced_binaries_when_stderr_comes_apart() {
        let tests = "\nrunning 3 tests\n\ntest result: ok. 3 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\nrunning 1 test\n\nrunning 1 test\ntest reads_the_stopped_store ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.42s\n";
        let headers = "     Running unittests src/lib.rs (target/debug/deps/vault-123)\n     Running tests/doctor.rs (target/debug/deps/doctor-456)\n";
        let total = "cargo test total: 4 passed, 0 failed, 0 ignored across 2 binaries";
        let cut_off =
            format!("{total} (incomplete: 1 test binary was cut off before reporting a result)");
        for (output, exit, expected) in [
            (format!("{tests}{headers}"), 0, total.to_string()),
            (format!("{headers}{tests}"), 0, total.to_string()),
            // The child's result can be the last thing before its parent dies.
            (format!("{tests}{headers}"), 137, cut_off.clone()),
            (
                format!("{tests}{headers}error: test failed, to rerun pass `--test doctor`\n"),
                0,
                cut_off.clone(),
            ),
            (
                format!(
                    "{tests}{headers}     Running tests/lost.rs (target/debug/deps/lost-789)\n"
                ),
                0,
                cut_off,
            ),
        ] {
            let result = compress_test(&output, Some(exit));
            assert!(
                result.text.lines().any(|line| line == expected),
                "{}",
                result.text
            );
        }
    }

    #[test]
    fn cargo_test_total_keeps_real_cut_off_after_nested_starts() {
        let output = format!(
            "{CARGO_TEST_WITH_KILLED_CHILDREN}     Running tests/aborted.rs (target/debug/deps/aborted-012)\n\nrunning 1 test\n"
        );
        let result = compress_test(&output, Some(101));

        assert!(
            result.text.lines().any(|line| line
                == "cargo test total: 150 passed, 0 failed, 27 ignored across 3 binaries (incomplete: 1 test binary was cut off before reporting a result)"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_total_does_not_count_nested_test_result() {
        let output = concat!(
            "     Running unittests src/lib.rs (target/debug/deps/aft_shell-123)\n",
            "\nrunning 354 tests\n",
            "\nrunning 1 test\n",
            "test launch::tests::parent_death_before_release_kills_the_suspended_target ... ok\n",
            "\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
            "\ntest result: ok. 339 passed; 0 failed; 15 ignored; 0 measured; 0 filtered out\n",
            "     Running tests/probe_release_isolation.rs (target/debug/deps/probe_release_isolation-456)\n",
            "\nrunning 2 tests\n",
            "\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
        );

        let result = compress_test(output, Some(0));

        assert!(
            result.text.lines().any(|line| line
                == "cargo test total: 341 passed, 0 failed, 15 ignored across 2 binaries"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_total_excludes_child_cargo_result_when_parent_finishes() {
        let output = concat!(
            "     Running unittests src/lib.rs (target/debug/deps/example-123)\n",
            "\nrunning 3 tests\n",
            "     Running tests/child.rs (target/debug/deps/child-456)\n",
            "\nrunning 1 test\n",
            "\ntest result: ok. 1 passed; 0 failed; 0 ignored\n",
            "\ntest result: ok. 2 passed; 0 failed; 1 ignored\n",
            "   Doc-tests example\n",
            "\nrunning 2 tests\n",
            "\ntest result: ok. 2 passed; 0 failed; 0 ignored\n",
        );

        let result = compress_test(output, Some(0));

        assert!(
            result
                .text
                .lines()
                .any(|line| line
                    == "cargo test total: 4 passed, 0 failed, 1 ignored across 2 binaries"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_total_keeps_child_cargo_result_when_parent_aborts() {
        let output = concat!(
            "     Running unittests src/lib.rs (target/debug/deps/example-123)\n",
            "\nrunning 3 tests\n",
            "\nrunning 1 test\n",
            "     Running tests/child.rs (target/debug/deps/child-456)\n",
            "\ntest result: ok. 1 passed; 0 failed; 0 ignored\n",
            "error: test failed, to rerun pass `--lib`\n",
        );

        let result = compress_test(output, Some(101));

        assert!(
            result.text.lines().any(|line| line
                == "cargo test total: 1 passed, 0 failed, 0 ignored across 1 binary (incomplete: 1 test binary was cut off before reporting a result)"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_total_uses_outer_result_when_child_runs_the_same_number_of_tests() {
        let output = concat!(
            "running 1 test\n",
            "test result: ok. 1 passed; 0 failed; 0 ignored\n",
            "running 1 test\n",
            "running 1 test\n",
            "test result: ok. 1 passed; 0 failed; 0 ignored\n",
            "test result: ok. 0 passed; 0 failed; 1 ignored\n",
        );

        assert!(compress_test(output, Some(0)).text.lines().any(
            |line| line == "cargo test total: 1 passed, 0 failed, 1 ignored across 2 binaries"
        ));
    }

    const CARGO_TEST_WITH_EQUAL_COUNT_CHILD: &str = concat!(
        "     Running unittests src/lib.rs (target/debug/deps/example-123)\n",
        "\nrunning 2 tests\n",
        "\ntest result: ok. 2 passed; 0 failed; 0 ignored\n",
        "     Running tests/launcher.rs (target/debug/deps/launcher-456)\n",
        "\nrunning 1 test\n",
        "\nrunning 1 test\n",
    );

    #[test]
    fn cargo_test_total_covers_same_count_killed_child() {
        let output = format!(
            "{CARGO_TEST_WITH_EQUAL_COUNT_CHILD}\ntest result: ok. 1 passed; 0 failed; 0 ignored\n"
        );
        let result = compress_test(&output, Some(0));

        assert!(
            result
                .text
                .lines()
                .any(|line| line
                    == "cargo test total: 3 passed, 0 failed, 0 ignored across 2 binaries"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_total_preserves_outer_verdict_for_same_count_reporting_child() {
        let output = format!(
            "{CARGO_TEST_WITH_EQUAL_COUNT_CHILD}\ntest result: ok. 0 passed; 0 failed; 1 ignored\n\ntest result: ok. 1 passed; 0 failed; 0 ignored\n"
        );
        let result = compress_test(&output, Some(0));

        assert!(
            result
                .text
                .lines()
                .any(|line| line
                    == "cargo test total: 3 passed, 0 failed, 0 ignored across 2 binaries"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_total_keeps_same_count_cut_off_before_next_header() {
        let output = concat!(
            "     Running unittests src/lib.rs (target/debug/deps/example-123)\n",
            "\nrunning 1 test\n",
            "     Running tests/launcher.rs (target/debug/deps/launcher-456)\n",
            "\nrunning 1 test\n",
            "\ntest result: ok. 1 passed; 0 failed; 0 ignored\n",
        );
        let result = compress_test(output, Some(101));

        assert!(
            result.text.lines().any(|line| line
                == "cargo test total: 1 passed, 0 failed, 0 ignored across 1 binary (incomplete: 1 test binary was cut off before reporting a result)"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_total_keeps_same_count_cut_off_without_headers() {
        let output = concat!(
            "running 2 tests\n",
            "test result: ok. 2 passed; 0 failed; 0 ignored\n",
            "running 1 test\n",
            "running 1 test\n",
            "test result: ok. 1 passed; 0 failed; 0 ignored\n",
        );
        let result = compress_test(output, Some(101));

        assert!(
            result.text.lines().any(|line| line
                == "cargo test total: 3 passed, 0 failed, 0 ignored across 2 binaries (incomplete: 1 test binary was cut off before reporting a result)"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_total_keeps_same_count_cut_off_across_verdicts() {
        let output = concat!(
            "running 1 test\n",
            "running 2 tests\n",
            "test result: ok. 2 passed; 0 failed; 0 ignored\n",
            "running 1 test\n",
            "test result: ok. 1 passed; 0 failed; 0 ignored\n",
        );
        let result = compress_test(output, Some(101));

        assert!(
            result.text.lines().any(|line| line
                == "cargo test total: 3 passed, 0 failed, 0 ignored across 2 binaries (incomplete: 1 test binary was cut off before reporting a result)"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_total_leaves_later_start_open_when_earlier_start_matches() {
        let output = concat!(
            "running 3 tests\n",
            "running 2 tests\n",
            "test result: ok. 3 passed; 0 failed; 0 ignored\n",
            "test result: ok. 2 passed; 0 failed; 0 ignored\n",
            "running 1 test\n",
            "test result: ok. 1 passed; 0 failed; 0 ignored\n",
        );

        let result = compress_test(output, Some(0));

        assert!(
            result
                .text
                .lines()
                .any(|line| line
                    == "cargo test total: 3 passed, 0 failed, 0 ignored across 2 binaries"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_total_marks_outer_run_without_its_own_result_as_cut_off() {
        let output = concat!(
            "running 1 test\n",
            "test result: ok. 1 passed; 0 failed; 0 ignored\n",
            "running 2 tests\n",
            "test result: ok. 2 passed; 0 failed; 0 ignored\n",
            "running 20 tests\n",
            "running 1 test\n",
            "test result: ok. 1 passed; 0 failed; 0 ignored\n",
        );

        assert!(compress_test(output, Some(101)).text.lines().any(|line| line
            == "cargo test total: 4 passed, 0 failed, 0 ignored across 3 binaries (incomplete: 1 test binary was cut off before reporting a result)"));
    }

    #[test]
    fn cargo_test_total_ignores_cargo_runner_line_arriving_after_result() {
        let output = concat!(
            "     Running unittests src/lib.rs (target/debug/deps/aft_shell-123)\n",
            "\nrunning 354 tests\n",
            "\ntest result: ok. 339 passed; 0 failed; 15 ignored; 0 measured; 0 filtered out\n",
            "\nrunning 2 tests\n",
            "\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
            "     Running tests/probe_release_isolation.rs (target/debug/deps/probe_release_isolation-456)\n",
        );

        let result = compress_test(output, Some(0));

        assert!(
            result.text.lines().any(|line| line
                == "cargo test total: 341 passed, 0 failed, 15 ignored across 2 binaries"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_total_ignores_launcher_between_its_start_and_result() {
        let output = concat!(
            "running 3 tests\n",
            "     Running unittests src/lib.rs (target/debug/deps/example-123)\n",
            "test result: ok. 3 passed; 0 failed; 0 ignored\n",
            "     Running tests/foo.rs (target/debug/deps/foo-456)\n",
            "running 2 tests\n",
            "test result: ok. 2 passed; 0 failed; 0 ignored\n",
        );

        let result = compress_test(output, Some(0));

        assert!(
            result
                .text
                .lines()
                .any(|line| line
                    == "cargo test total: 5 passed, 0 failed, 0 ignored across 2 binaries"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_verdict_keeps_aggregate_total_for_byte_capped_replies() {
        let lines = [
            "running 1 test",
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
            "cargo test total: 1 passed, 0 failed, 0 ignored across 2 binaries",
        ];
        let verdict = test_verdict(&lines).expect("cargo test output has a verdict");

        assert!(verdict.required.contains(&2));
    }

    #[test]
    fn cargo_verdict_extractor_keeps_nonfinal_rerun_with_unknown_exit() {
        let output = format!("running 1 test\n\nfailures:\n\n---- case stdout ----\nthread 'case' panicked at src/lib.rs:1:1:\n\nfailures:\n    case\n\ntest result: FAILED. 0 passed; 1 failed\nerror: test failed, to rerun pass `--lib`\n{}wrapper finished\n", "wrapper progress\n".repeat(200));
        let result = compress_test(&output, None);
        assert!(result
            .text
            .contains("error: test failed, to rerun pass `--lib`"));
        assert!(result.text.ends_with("wrapper finished"));
    }

    /// A gate script's output, verbatim: two verdicts from other tools, then
    /// four cargo test binaries.
    const GATE_SCRIPT_OUTPUT: &str = "fmt-ok\nwin-check rc=0\ntest result: ok. 803 passed; 0 failed; 19 ignored; 0 measured; 8977 filtered out; finished in 23.38s\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2592 filtered out; finished in 0.12s\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 2592 filtered out; finished in 0.16s\ntest result: ok. 114 passed; 0 failed; 3 ignored; 0 measured; 2476 filtered out; finished in 11.74s\n";

    #[test]
    fn cargo_test_summary_keeps_gate_script_verdicts_it_does_not_read() {
        let result = compress_test(GATE_SCRIPT_OUTPUT, Some(0));

        assert_eq!(result.text, GATE_SCRIPT_OUTPUT.trim_end());
    }

    #[test]
    fn cargo_test_summary_keeps_a_failed_verdict_it_does_not_read() {
        let output = GATE_SCRIPT_OUTPUT.replace("win-check rc=0", "win-check rc=101");

        let result = compress_test(&output, Some(0));

        assert!(
            result
                .text
                .starts_with("fmt-ok\nwin-check rc=101\ntest result: ok. 803 passed"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_test_summary_drops_progress_but_keeps_printed_lines_in_order() {
        let output = "   Compiling demo v0.1.0 (/tmp/demo)\n    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.50s\n     Running unittests src/lib.rs (target/debug/deps/demo-0123)\n\nrunning 2 tests\ntest a ... ok\nfmt-ok\ntest b ... ok\nwin-check rc=101\n\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n";

        let result = compress_test(output, Some(0));

        assert_eq!(
            result.text,
            "    Finished `test` profile [unoptimized + debuginfo] target(s) in 0.50s\nrunning 2 tests\nfmt-ok\nwin-check rc=101\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s"
        );
    }

    #[test]
    fn cargo_test_summary_drops_nextest_progress_but_keeps_its_failures() {
        let output = "running 1 test\ntest a ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n    Starting 3 tests across 1 binary\n        PASS [   0.004s] demo tests::a\n        SKIP [         ] demo tests::c\n        FAIL [   0.010s] demo tests::b\nPASS [lint] rc=0\n     Summary [   0.020s] 3 tests run: 1 passed, 1 failed, 1 skipped\n";

        let result = compress_test(output, Some(0));

        assert_eq!(
            result.text,
            "running 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n        FAIL [   0.010s] demo tests::b\nPASS [lint] rc=0\n     Summary [   0.020s] 3 tests run: 1 passed, 1 failed, 1 skipped"
        );
    }

    #[test]
    fn cargo_test_failure_summary_keeps_lines_it_does_not_read() {
        let output = "fmt-ok\nwin-check rc=101\nrunning 2 tests\ntest a ... ok\ntest case ... FAILED\n\nfailures:\n\n---- case stdout ----\nthread 'case' panicked at src/lib.rs:1:1\n\nfailures:\n    case\n\ntest result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\nlint-check rc=0\n";

        let result = compress_test(output, Some(101));

        assert!(
            result
                .text
                .starts_with("fmt-ok\nwin-check rc=101\nrunning 2 tests\n"),
            "{}",
            result.text
        );
        assert!(
            result.text.contains("---- case stdout ----"),
            "{}",
            result.text
        );
        assert!(
            result.text.ends_with("\nlint-check rc=0"),
            "{}",
            result.text
        );
        assert!(!result.text.contains("test a ... ok"), "{}", result.text);
    }

    /// One clippy-style warning carrying every continuation shape rustc and
    /// clippy print: locators, gutters, labels under carets and underlines,
    /// elided source, `= note:` text wrapped onto an aligned line, `= help:`,
    /// a suggestion diff and bare `help:`/`note:` sub-diagnostics. Every line
    /// names `w{index}`, so a test can tell whether the whole warning went.
    fn full_warning(index: usize) -> String {
        let line = index + 1;
        format!(
            "warning: mismatched value `w{index}`\n\
             \x20 --> src/lib.rs:{line}:9\n\
             \x20  | w{index}\n\
             {line} |     let w{index}: u32 = \"w{index}\";\n\
             \x20  |            ---   ^^^^^ expected `u32`, found `&str` for w{index}\n\
             \x20  |            |\n\
             \x20  |            expected due to this w{index}\n\
             ...\n\
             \x20  = note: expected type `u32` for w{index}\n\
             \x20             found reference `&'static str` for w{index}\n\
             \x20  = help: for further information visit https://example.invalid/w{index}\n\
             help: try a number for w{index}\n\
             \x20  |\n\
             {line} -     let w{index}: u32 = \"w{index}\";\n\
             {line} +     let w{index}: u32 = 1;\n\
             \x20  | w{index}\n\
             note: the lint level for w{index} is defined here\n\
             \x20 ::: src/main.rs:1:9 w{index}\n"
        )
    }

    /// Eleven full warnings, one over the warning cap, with `separator` and an
    /// indented verdict from another tool after the eleventh.
    fn capped_warnings_then_indented_verdict(separator: &str) -> String {
        let mut output = String::from("    Checking demo v0.1.0 (/tmp/demo)\n");
        for index in 0..11 {
            if index > 0 {
                output.push('\n');
            }
            output.push_str(&full_warning(index));
        }
        output.push_str(separator);
        output.push_str("  win-check rc=101\n    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.50s\n");
        output
    }

    #[test]
    fn build_like_diagnostic_block_owns_every_continuation_shape() {
        let output = capped_warnings_then_indented_verdict("\n");

        let result = compress_build_like(&output, false);

        assert_eq!(result.dropped_by_class.get(&DropClass::Warning), Some(&1));
        // The capped eleventh warning goes whole: none of its lines is left
        // behind as a separate line.
        assert!(!result.text.contains("w10"), "{}", result.text);
        // The kept warnings keep their whole bodies.
        for shape in [
            "  --> src/lib.rs:10:9",
            "10 |     let w9: u32 = \"w9\";",
            "expected due to this w9",
            "              found reference `&'static str` for w9",
            "   = help: for further information visit https://example.invalid/w9",
            "10 +     let w9: u32 = 1;",
            "  ::: src/main.rs:1:9 w9",
        ] {
            assert!(result.text.contains(shape), "{shape}: {}", result.text);
        }
    }

    #[test]
    fn build_like_summaries_keep_an_indented_verdict_after_a_capped_warning() {
        for separator in ["", "\n"] {
            let output = capped_warnings_then_indented_verdict(separator);
            assert!(output.len() > SHORT_OUTPUT_BYTES);
            for command in ["cargo build", "cargo check", "cargo clippy"] {
                let result = CargoCompressor.compress_with_exit_code(command, &output, Some(0));

                assert!(
                    result.text.contains("\n  win-check rc=101\n"),
                    "{command} {separator:?}: {}",
                    result.text
                );
                assert!(
                    !result.text.contains("w10"),
                    "{command} {separator:?}: {}",
                    result.text
                );
            }
        }
    }

    #[test]
    fn cargo_test_summary_keeps_an_indented_verdict_after_a_warning() {
        for separator in ["", "\n"] {
            let output = format!(
                "{}{separator}  win-check rc=101\nrunning 1 test\ntest a ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out\n",
                full_warning(0)
            );

            let result = compress_test(&output, Some(0));

            assert_eq!(
                result.text,
                "  win-check rc=101\nrunning 1 test\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
                "{separator:?}"
            );
        }
    }

    #[test]
    fn cargo_build_like_summaries_keep_lines_they_do_not_read() {
        // Eleven diagnostic warnings and cargo's own `generated 11 warnings`
        // line make twelve warning blocks, two over the cap of ten, so the
        // last two are dropped. The verdict printed between them belongs to
        // neither block and must stay.
        let mut output = String::from("fmt-ok\n    Checking demo v0.1.0 (/tmp/demo)\n");
        for index in 0..11 {
            output.push_str(&format!(
                "warning: unused variable: `x{index}`\n --> src/lib.rs:{line}:9\n  |\n{line} |     let x{index} = 1;\n  |         ^^ help: prefix it with an underscore\n  |\n  = note: `#[warn(unused_variables)]` on by default\n\n",
                line = index + 1
            ));
        }
        output.push_str("win-check rc=101\nwarning: `demo` (lib) generated 11 warnings\n    Finished `dev` profile [unoptimized + debuginfo] target(s) in 0.50s\n");
        assert!(output.len() > SHORT_OUTPUT_BYTES);

        for command in ["cargo build", "cargo check", "cargo clippy"] {
            let result = CargoCompressor.compress_with_exit_code(command, &output, Some(0));

            assert!(
                result.text.starts_with("fmt-ok\n"),
                "{command}: {}",
                result.text
            );
            assert!(
                result.text.contains("\nwin-check rc=101\n"),
                "{command}: {}",
                result.text
            );
            assert!(
                !result.text.contains("Checking demo"),
                "{command}: {}",
                result.text
            );
            assert!(
                result.text.contains("Finished `dev` profile"),
                "{command}: {}",
                result.text
            );
            assert_eq!(result.dropped_by_class.get(&DropClass::Warning), Some(&2));
        }
    }

    #[test]
    fn cargo_test_compile_error_summary_keeps_lines_it_does_not_read() {
        let output = "fmt-ok\n   Compiling demo v0.1.0 (/tmp/demo)\nerror[E0432]: unresolved import `crate::missing`\n --> src/lib.rs:1:5\n  |\n1 | use crate::missing;\n  |     ^^^^^^^^^^^^^^ no `missing` in the root\n\nwin-check rc=101\nerror: could not compile `demo` (lib test) due to 1 previous error\n";

        let result = compress_test(output, Some(101));

        assert!(
            result.text.starts_with("fmt-ok\nerror[E0432]"),
            "{}",
            result.text
        );
        assert!(
            result
                .text
                .contains("no `missing` in the root\nwin-check rc=101\nerror: could not compile"),
            "{}",
            result.text
        );
    }

    #[test]
    fn cargo_nextest_output_keeps_lines_it_does_not_read() {
        // `cargo nextest` has no extractor of its own and falls back to
        // generic dedup, which must not lose a mixed-in verdict either. Forty
        // tests put the fixture past the 1 KiB raw passthrough.
        let mut output =
            String::from("fmt-ok\nwin-check rc=101\n    Starting 40 tests across 1 binary\n");
        for index in 0..40 {
            output.push_str(&format!(
                "        PASS [   0.004s] demo tests::case_{index}\n"
            ));
        }
        output.push_str("     Summary [   0.010s] 40 tests run: 40 passed, 0 skipped\n");
        assert!(output.len() > SHORT_OUTPUT_BYTES);

        let result = CargoCompressor.compress_with_exit_code("cargo nextest run", &output, Some(0));

        assert_eq!(result.text, output);
    }

    #[test]
    fn cargo_subcommand_returns_none_for_pipe_before_subcommand() {
        assert_eq!(cargo_subcommand("cargo --verbose | grep error"), None);
    }

    #[test]
    fn cargo_subcommand_returns_subcommand_when_before_pipe() {
        assert_eq!(
            cargo_subcommand("cargo test | grep FAIL").as_deref(),
            Some("test")
        );
    }

    #[test]
    fn cargo_subcommand_unaffected_without_metacharacters() {
        assert_eq!(
            cargo_subcommand("cargo test --release").as_deref(),
            Some("test")
        );
    }
}

#[cfg(any(test, feature = "test-support"))]
mod audit_regressions {
    #[test]
    fn cargo_global_options_before_subcommand() {
        for command in [
            "cargo +nightly test",
            "cargo --locked test",
            "cargo -Z unstable-options test",
            "cargo --config k=v test",
            "cargo --config=k=v test",
            "cargo --color always test",
            "cargo -Zunstable-options test",
        ] {
            assert_eq!(
                super::cargo_subcommand(command).as_deref(),
                Some("test"),
                "{command}"
            );
        }
    }
}
