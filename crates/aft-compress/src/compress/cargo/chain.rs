//! Only the dependency progress lines are shared by Cargo's build and test output.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

/// Recognize literal commands only. In particular, an `&&` inside a shell
/// word, substitution or comment must never turn mixed output into Cargo output.
fn cargo_chain(command: &str) -> bool {
    command.contains("&&")
        && command.split("&&").all(|stage| {
            if !stage
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b" \t_+-./:=,@".contains(&b))
            {
                return false;
            }
            let mut words = stage.split_ascii_whitespace();
            if words.next() != Some("cargo") {
                return false;
            }
            let subcommand = words.find(|word| !word.starts_with('+'));
            matches!(subcommand, Some("build" | "check" | "clippy" | "test"))
        })
}

pub(in crate::compress) fn without_progress<'a>(command: &str, output: &'a str) -> Cow<'a, str> {
    if output.len() <= super::SHORT_OUTPUT_BYTES || !cargo_chain(command) {
        return Cow::Borrowed(output);
    }
    // Cargo aligns the verb to column 12. Keep script messages, diagnostics,
    // unfinished lines and anything besides a complete package status line.
    static PROGRESS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"(?m)^(?:   Compiling|    Checking) [a-zA-Z0-9_-]+ ",
            r"v[0-9]+\.[0-9]+\.[0-9]+(?:[-+][0-9A-Za-z.+-]+)?",
            r"(?: \([^\r\n]+\))?\r?\n"
        ))
        .unwrap()
    });
    let filtered = PROGRESS.replace_all(output, "");
    if filtered.trim().is_empty() {
        return Cow::Borrowed(output);
    }
    filtered
}

#[cfg(test)]
mod tests {
    use crate::compress::{
        compress_with_registry_exit_code, generic::GenericCompressor, FilterRegistry,
    };

    const COMMAND: &str = "cargo test --locked -p sample --lib -- one two && cargo clippy --locked -p sample --tests -- -D warnings";

    fn progress() -> String {
        (0..284)
            .map(|i| {
                format!("   Compiling crate-{i} v1.2.3\n    Checking lib_{i} v0.2.4 (/work/lib)\n")
            })
            .collect()
    }

    #[test]
    fn cargo_chain_keeps_both_verdicts_and_unknown_output() {
        let tests = "running 13 tests\ntest result: ok. 13 passed; 0 failed\n";
        let summary = "    Finished `test` profile in 5s\nwarning: keep me\n    Finished `dev` profile in 1m 19s\n";
        let output = format!("{tests}{}{summary}", progress());
        for command in [COMMAND, "cargo +stable check&&cargo test && cargo build"] {
            let result = compress_with_registry_exit_code(
                command,
                &output,
                Some(0),
                &FilterRegistry::default(),
            );
            assert_eq!(result.input_line_count, 573);
            assert_eq!(result.text, format!("{tests}{summary}"));
        }
        let other = "Compiling demo v1.2.3\n    Checking local files\n   Compiling demo v1.2.3 failed\n    Checking sample v1.2.3";
        assert_eq!(
            super::without_progress(COMMAND, &format!("{}{other}", progress())),
            other
        );
    }

    #[test]
    fn cargo_chain_leaves_ambiguous_failed_and_short_output_alone() {
        let output = format!("{}second command detail\n", progress());
        let generic = GenericCompressor::compress_output(&output);
        for (command, exit) in [
            (COMMAND, None),
            (COMMAND, Some(1)),
            ("cargo test && printf done", Some(0)),
            ("cargo check | head && cargo test", Some(0)),
            ("cargo build && cargo test; echo done", Some(0)),
            ("cargo test || cargo clippy", Some(0)),
            ("cargo test && cargo run", Some(0)),
            ("cargo test 'a && cargo build' && cargo check", Some(0)),
            ("cargo test $(echo hi) && cargo check", Some(0)),
        ] {
            let result = compress_with_registry_exit_code(
                command,
                &output,
                exit,
                &FilterRegistry::default(),
            );
            assert_eq!(result.text, generic, "{command}");
        }
        let short = "   Compiling demo v1.0.0\n    Finished `test` profile in 1s\n";
        assert_eq!(super::without_progress(COMMAND, short), short);
        assert_eq!(super::without_progress(COMMAND, &progress()), progress());
    }
}
