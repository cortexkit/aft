use crate::compress::generic::{strip_ansi, GenericCompressor};
use crate::compress::listing_fold::{
    finish_folded, fold_consecutive_runs, shape_key_for_basename, FoldEntry,
};
use crate::compress::{CompressionResult, Compressor};
use std::path::Path;

pub struct FindCompressor;

impl Compressor for FindCompressor {
    fn matches(&self, command: &str) -> bool {
        super::runs_program(command, "find")
    }

    fn compress_with_exit_code(
        &self,
        command: &str,
        output: &str,
        exit_code: Option<i64>,
    ) -> CompressionResult {
        let stripped = strip_ansi(output);
        if stripped.trim().is_empty() {
            // Silence only means "no matches" when a match would have been
            // printed here.
            if matches!(exit_code, Some(code) if code != 0) || !prints_matches(command) {
                return GenericCompressor::compress_output(output).into();
            }
            return CompressionResult::new("find: no matches");
        }
        let folded = compress_find_paths(command, &stripped);
        CompressionResult::new(folded)
    }
}

/// Whether every match of this `find` command would show up in its output. An
/// action such as `-delete` works on matches without printing them, `-quit`
/// ends the search, and a redirect sends the list elsewhere.
fn prints_matches(command: &str) -> bool {
    !command.split_whitespace().any(|token| {
        matches!(
            token,
            "-delete"
                | "-exec"
                | "-execdir"
                | "-ok"
                | "-okdir"
                | "-fprint"
                | "-fprint0"
                | "-fprintf"
                | "-fls"
                | "-quit"
        ) || token.starts_with('>')
            || token.starts_with("1>")
            || token.starts_with("&>")
    })
}

fn compress_find_paths(_command: &str, output: &str) -> String {
    let mut entries = Vec::new();
    for line in output.lines() {
        let path = line.trim();
        if path.is_empty() {
            continue;
        }
        let path_obj = Path::new(path);
        let basename = path_obj
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(path)
            .to_string();
        let dir = path_obj
            .parent()
            .and_then(|p| p.to_str())
            .unwrap_or("")
            .to_string();
        let shape_key = shape_key_for_basename(&dir, &basename);
        entries.push(FoldEntry {
            line: line.to_string(),
            dir,
            basename,
            shape_key,
        });
    }

    if entries.is_empty() {
        return output.trim_end().to_string();
    }

    let folded = fold_consecutive_runs(entries);
    finish_folded(folded)
}

pub fn build_lebench_find_fixture() -> String {
    let mut paths = Vec::with_capacity(223);
    for i in 1..=200u32 {
        paths.push(format!("src/generated/client/module_{:03}.ts", i));
    }
    paths.insert(
        100,
        "src/generated/client/module_100_NEEDLE_FILE_marker.ts".to_string(),
    );
    for i in 1..=22u32 {
        paths.push(format!("src/generated/client/extra_distinct_{i}.txt"));
    }
    paths.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    const NEEDLE: &str = "module_100_NEEDLE_FILE_marker.ts";

    #[test]
    fn matches_find_invocations() {
        let c = FindCompressor;
        assert!(c.matches("find src -name '*.ts'"));
        assert!(c.matches("timeout 5 find src"));
        assert!(!c.matches("findstr"));
        assert!(!c.matches("rg find src"));
    }

    #[test]
    fn find_no_matches_shortcircuit() {
        let c = FindCompressor;
        let r = c.compress_with_exit_code("find . -name missing", "", None);
        assert_eq!(r.text, "find: no matches");
    }

    #[test]
    fn silent_find_with_an_action_or_a_redirect_is_not_no_matches() {
        for command in [
            "find . -name '*.tmp' -delete",
            "find . -name '*.tmp' -exec rm {} +",
            "find . -name '*.tmp' -fprintf out.txt '%p'",
            "find . -name '*.rs' > files.txt",
            "find . -name '*.rs' >files.txt",
        ] {
            let result = FindCompressor.compress_with_exit_code(command, "", Some(0));
            assert_eq!(result.text, "", "{command}");
        }
        for command in ["find . -name x 2>/dev/null", "find . -name x 2>&1"] {
            let result = FindCompressor.compress_with_exit_code(command, "", Some(0));
            assert_eq!(result.text, "find: no matches", "{command}");
        }
    }

    #[test]
    fn lebench_find_folds_and_preserves_needle() {
        let input = build_lebench_find_fixture();
        let line_count = input.lines().count();

        let out = compress_find_paths("find", &input);
        assert!(out.contains(NEEDLE), "needle must survive; got:\n{out}");
        assert!(out.contains("module_*.ts"));
        assert!(out.lines().count() < line_count / 2);
        eprintln!(
            "find fixture: {} -> {} lines",
            line_count,
            out.lines().count()
        );
    }

    #[test]
    fn small_find_listing_unchanged() {
        let input = (1..5)
            .map(|i| format!("/tmp/small/file_{i}.txt"))
            .collect::<Vec<_>>()
            .join("\n");
        let out = compress_find_paths("find", &input);
        assert_eq!(out.lines().count(), 4);
    }

    #[test]
    fn distinct_outliers_over_max_lines_middle_caps_with_note() {
        let marker = "MARKER_near_middle.txt";
        // Letter-only basenames so digit masking cannot collapse distinct entries.
        let mut paths: Vec<String> = (0..421)
            .map(|i| {
                let mut suffix = String::new();
                let mut n = i;
                for _ in 0..8 {
                    suffix.push((b'a' + (n % 26) as u8) as char);
                    n /= 26;
                }
                format!("/proj/outlier_{suffix}.rs")
            })
            .collect();
        paths.insert(410, format!("/proj/{marker}"));
        let input = paths.join("\n");
        let out = compress_find_paths("find", &input);
        assert!(
            out.contains("entries omitted"),
            "last-resort middle cap must be noted: {out}"
        );
        assert!(
            out.contains(marker),
            "marker within kept head/tail should survive: {out}"
        );
    }
}
