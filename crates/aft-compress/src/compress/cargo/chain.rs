//! Only the dependency progress lines are shared by Cargo's build and test output.

use std::borrow::Cow;
use std::sync::LazyLock;

use regex::Regex;

/// Recognize two or more Cargo commands joined by `&&`, `||`, `;` or line ends,
/// with nothing else between them than shell settings, assignments, `exit` and
/// `echo`. A pipe, a substitution or any other program makes the output mixed,
/// and then nothing is left out.
fn cargo_chain(command: &str) -> bool {
    // A quoted text without anything the shell would act on is one plain word.
    static QUOTED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r#""[A-Za-z0-9 _+\-./:=,@]*""#).unwrap());
    static SEPARATOR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"&&|\|\||[;\n]").unwrap());
    let command = QUOTED.replace_all(command, "quoted");
    let mut cargo_commands = 0;
    for stage in SEPARATOR.split(&command) {
        let mut words = stage
            .split_ascii_whitespace()
            .skip_while(|word| is_assignment(word))
            .peekable();
        match words.peek() {
            None => continue,
            Some(&"exit") => {
                if words.any(|word| !word.bytes().all(|b| is_plain(b) || b == b'$')) {
                    return false;
                }
                continue;
            }
            _ => {}
        }
        if !stage.bytes().all(|b| is_plain(b) || b" \t".contains(&b)) {
            return false;
        }
        match words.next() {
            Some("set" | "echo") => {}
            Some("cargo") => {
                let subcommand = words.find(|word| !word.starts_with('+'));
                if !matches!(
                    subcommand,
                    Some("build" | "check" | "clippy" | "test" | "fmt")
                ) {
                    return false;
                }
                cargo_commands += 1;
            }
            _ => return false,
        }
    }
    cargo_commands > 1
}

fn is_plain(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"_+-./:=,@".contains(&byte)
}

fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, value)| {
        !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && value.bytes().all(is_plain)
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
        for command in [
            COMMAND,
            "cargo +stable check&&cargo test && cargo build",
            "set -e; cargo fmt --all --check; cargo test --lib -- one::; cargo clippy --tests -- -D warnings",
            "rc=0; cargo test -p a -- b || rc=1; RUSTFLAGS=\"-D warnings\" cargo check -q || rc=1; exit $rc",
            "set -euo pipefail\ncargo test\necho tested\ncargo clippy\n",
        ] {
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
            ("cargo build && cargo test; ./report", Some(0)),
            ("cargo test; cargo clippy 2>&1 | tail -3", Some(0)),
            ("rc=$(cargo build); cargo test", Some(0)),
            ("echo done; cargo test", Some(0)),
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
