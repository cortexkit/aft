use std::collections::BTreeMap;

use crate::compress::generic::{dedup_consecutive, middle_truncate, strip_ansi, GenericCompressor};
use crate::compress::{CompressionResult, Compressor};

const MAX_LINES: usize = 300;

pub struct MypyCompressor;

impl Compressor for MypyCompressor {
    fn matches(&self, command: &str) -> bool {
        let tokens = command_tokens(command).collect::<Vec<_>>();
        tokens.iter().any(|token| token == "mypy")
            || tokens
                .windows(3)
                .any(|window| matches!(window, [python, flag, module] if (python == "python" || python == "python3") && flag == "-m" && module == "mypy"))
    }

    fn compress_with_exit_code(
        &self,
        _command: &str,
        output: &str,
        exit_code: Option<i64>,
    ) -> CompressionResult {
        if matches!(exit_code, Some(code) if code != 0)
            && output.trim().starts_with("Success: no issues found")
        {
            return GenericCompressor::compress_output(output).into();
        }
        compress_mypy(output)
    }

    fn matches_output(&self, output: &str) -> bool {
        output.lines().any(|line| {
            let trimmed = line.trim();
            is_mypy_success_signature(trimmed) || is_mypy_error_summary_signature(trimmed)
        })
    }
}

fn is_mypy_success_signature(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("Success: no issues found in ") else {
        return false;
    };
    let Some((count, rest)) = rest.split_once(" source file") else {
        return false;
    };
    !count.is_empty() && count.chars().all(|ch| ch.is_ascii_digit()) && matches!(rest, "" | "s")
}

fn is_mypy_error_summary_signature(trimmed: &str) -> bool {
    let Some(rest) = trimmed.strip_prefix("Found ") else {
        return false;
    };
    let Some((error_count, rest)) = rest.split_once(' ') else {
        return false;
    };
    if error_count.is_empty() || !error_count.chars().all(|ch| ch.is_ascii_digit()) {
        return false;
    }
    let Some(rest) = rest
        .strip_prefix("error in ")
        .or_else(|| rest.strip_prefix("errors in "))
    else {
        return false;
    };
    let Some((file_count, rest)) = rest.split_once(' ') else {
        return false;
    };
    !file_count.is_empty()
        && file_count.chars().all(|ch| ch.is_ascii_digit())
        && (rest.starts_with("file") || rest.starts_with("files"))
}

const MAX_LINES_BESIDE_SUCCESS: usize = 10;

fn compress_mypy(output: &str) -> CompressionResult {
    let trimmed = output.trim();
    if is_mypy_success_signature(trimmed) {
        return "mypy: clean".into();
    }

    let mut by_file: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut fileless = Vec::new();
    let mut summary = None;
    let mut previous_error_file: Option<String> = None;
    let mut unrecognized = 0;
    let mut saw_success = false;

    for line in output.lines() {
        let trimmed = line.trim_end();
        if is_summary_line(trimmed) {
            saw_success |= trimmed.starts_with("Success: no issues found");
            summary = Some(trimmed.to_string());
            previous_error_file = None;
            continue;
        }

        if let Some((file, severity)) = parse_mypy_line(trimmed) {
            match severity {
                "error" => {
                    by_file
                        .entry(file.to_string())
                        .or_default()
                        .push(trimmed.to_string());
                    previous_error_file = Some(file.to_string());
                }
                "note" => {
                    // A note stands alone when `reveal_type` asked for it.
                    if previous_error_file.as_deref() == Some(file)
                        || trimmed.contains("note: Revealed type")
                    {
                        by_file
                            .entry(file.to_string())
                            .or_default()
                            .push(trimmed.to_string());
                    }
                }
                _ => previous_error_file = None,
            }
        } else if trimmed.contains("error:") && !trimmed.is_empty() {
            fileless.push(trimmed.to_string());
            previous_error_file = None;
        } else {
            unrecognized += usize::from(!trimmed.is_empty());
            previous_error_file = None;
        }
    }

    // A few unknown lines can be a warning about the check itself. Many are
    // the output of the script around it, and only its failures matter then.
    if saw_success && (1..=MAX_LINES_BESIDE_SUCCESS).contains(&unrecognized) {
        return GenericCompressor::compress_output(output).into();
    }

    let mut lines = Vec::new();
    lines.extend(fileless);
    for (_file, diagnostics) in by_file {
        if !lines.is_empty() && !diagnostics.is_empty() {
            lines.push(String::new());
        }
        lines.extend(diagnostics);
    }
    if let Some(summary) = summary {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push(summary);
    }

    if lines.is_empty() {
        return output.trim_end().into();
    }

    finish(&lines.join("\n"))
}

fn command_tokens(command: &str) -> impl Iterator<Item = String> + '_ {
    command
        .split_whitespace()
        .map(|token| token.trim_matches(|ch| matches!(ch, '\'' | '"')))
        .filter(|token| !matches!(*token, "npx" | "pnpm" | "yarn" | "bun" | "bunx" | "exec"))
        .map(|token| {
            token
                .rsplit(['/', '\\'])
                .next()
                .unwrap_or(token)
                .trim_end_matches(".cmd")
                .to_string()
        })
}

fn parse_mypy_line(line: &str) -> Option<(&str, &str)> {
    let (file, rest) = line.split_once(':')?;
    let rest = rest.trim_start();
    let (_, rest) = split_number_prefix(rest)?;
    let rest = rest.strip_prefix(':')?.trim_start();
    let rest = if let Some(stripped) = strip_column(rest) {
        stripped
    } else {
        rest
    };
    let (severity, _) = rest.split_once(':')?;
    if matches!(severity, "error" | "note") {
        Some((file, severity))
    } else {
        None
    }
}

fn strip_column(rest: &str) -> Option<&str> {
    let (maybe_column, tail) = rest.split_once(':')?;
    if maybe_column.chars().all(|ch| ch.is_ascii_digit()) {
        Some(tail.trim_start())
    } else {
        None
    }
}

fn split_number_prefix(input: &str) -> Option<(&str, &str)> {
    let digits = input
        .char_indices()
        .take_while(|(_, ch)| ch.is_ascii_digit())
        .last()
        .map(|(index, ch)| index + ch.len_utf8())?;
    Some(input.split_at(digits))
}

fn is_summary_line(trimmed: &str) -> bool {
    (trimmed.starts_with("Found ") && trimmed.contains(" error"))
        || trimmed.starts_with("Success: no issues found")
}

fn finish(input: &str) -> CompressionResult {
    let stripped = strip_ansi(input);
    let deduped = dedup_consecutive(&stripped);
    middle_truncate(&deduped, 32 * 1024, 16 * 1024, 16 * 1024)
        .map_text(|text| crate::compress::line_cut::cap_text_head_tail(text, MAX_LINES))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_mypy_invocations() {
        let compressor = MypyCompressor;
        assert!(compressor.matches("mypy src"));
        assert!(compressor.matches("python -m mypy src"));
        assert!(compressor.matches("python3 -m mypy --strict"));
        assert!(compressor.matches("uv run mypy src"));
        assert!(!compressor.matches("cargo build"));
        assert!(!compressor.matches("ls"));
    }

    #[test]
    fn compresses_real_success_case() {
        let output = "Success: no issues found in 1 source file\n";
        let compressed = compress_mypy(output);
        assert_eq!(compressed, "mypy: clean");
        assert!(compressed.len() < output.len());
    }

    #[test]
    fn mypy_success_summary_does_not_hide_other_output() {
        let output = "Success: no issues found in 1 source file\nplugin: analysis skipped\n";
        assert!(compress_mypy(output).contains("plugin: analysis skipped"));
        let output = "plugin: analysis skipped\nSuccess: no issues found in 1 source file\n";
        assert!(compress_mypy(output).contains("plugin: analysis skipped"));
    }

    #[test]
    fn preserves_error_lines_and_summary() {
        let output = "src/a.py:10: error: Incompatible types in assignment  [assignment]\nsrc/a.py:15: error: Missing return statement  [return]\nsrc/b.py:5: error: Argument 1 to \"foo\" has incompatible type \"str\"; expected \"int\"  [arg-type]\nFound 3 errors in 2 files (checked 50 source files)\n";
        let compressed = compress_mypy(output);
        assert!(compressed
            .contains("src/a.py:10: error: Incompatible types in assignment  [assignment]"));
        assert!(compressed.contains("src/a.py:15: error: Missing return statement  [return]"));
        assert!(compressed.contains("src/b.py:5: error: Argument 1 to \"foo\" has incompatible type \"str\"; expected \"int\"  [arg-type]"));
        assert!(compressed.contains("Found 3 errors in 2 files (checked 50 source files)"));
    }

    #[test]
    fn keeps_attached_notes_and_drops_standalone_notes() {
        let output = "src/a.py:1: note: Standalone note\nsrc/a.py:10: error: Incompatible types in assignment  [assignment]\nsrc/a.py:10: note: Expected int\nsrc/b.py:8: note: Use `Type[X]` for class types\nFound 1 error in 1 file (checked 2 source files)\n";
        let compressed = compress_mypy(output);
        assert!(compressed
            .contains("src/a.py:10: error: Incompatible types in assignment  [assignment]"));
        assert!(compressed.contains("src/a.py:10: note: Expected int"));
        assert!(!compressed.contains("Standalone note"));
        assert!(!compressed.contains("Use `Type[X]`"));
    }

    #[test]
    fn keeps_the_answers_of_reveal_type() {
        // `mypy a.py b.py` of mypy 1.19.1.
        let output = "a.py:2: note: Revealed type is \"builtins.int\"\nb.py:3: note: Revealed type is \"builtins.str\"\nSuccess: no issues found in 2 source files\n";
        assert_eq!(
            compress_mypy(output),
            "a.py:2: note: Revealed type is \"builtins.int\"\n\nb.py:3: note: Revealed type is \"builtins.str\"\n\nSuccess: no issues found in 2 source files"
        );
    }

    #[test]
    fn compresses_large_note_heavy_input() {
        let mut output = String::new();
        for index in 0..500 {
            output.push_str(&format!(
                "src/file{}.py:{}: note: Standalone informational note that should be dropped\n",
                index,
                index + 1
            ));
        }
        output.push_str("src/a.py:10: error: Incompatible types in assignment  [assignment]\n");
        output.push_str("Found 1 error in 1 file (checked 501 source files)\n");
        let compressed = compress_mypy(&output);
        assert!(compressed
            .contains("src/a.py:10: error: Incompatible types in assignment  [assignment]"));
        assert!(compressed.contains("Found 1 error in 1 file"));
        assert!(compressed.len() < output.len() / 2);
        assert!(!compressed.contains("Standalone informational"));
    }
}
