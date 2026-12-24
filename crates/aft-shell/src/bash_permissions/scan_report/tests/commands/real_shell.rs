//! Compares the words of a report with those that a real bash passes on.

use std::os::unix::fs::PermissionsExt;

use super::*;
use crate::bash_permissions::line_join_fuzz_tests::Rng;

/// Pieces of words without expansions, in each spelling that the scanner
/// decodes and in some that it doesn't.
const PIECES: &[&str] = &[
    "a",
    "stash",
    "-x",
    "--y=z",
    "1",
    "2",
    "7z",
    "'b c'",
    "\"d e\"",
    "''",
    "\"\"",
    "$'f\\tg'",
    "$'\\x68\\151'",
    "$'\\'q'",
    "\\ ",
    "\\$x",
    "\\*",
    "\\'",
    "\\\"",
    "\\\\",
    "\"\\$y\\\"\\\\\\k\"",
    "'$z'",
    "'*'",
    "'~'",
    "a~b",
    "#",
    "=",
    "==",
    "=~",
    ":",
    ",",
    ".",
    "/",
    "%",
    "@",
    "!",
    "^",
    "+",
    "{}",
    "{a}",
    "}",
    "]",
    "[",
    "é",
    "'\\'",
    "$\"h\"",
    "\\\n",
    "\"i\\\nj\"",
];

/// `bash` prints the words that a program gets, and `argv` must hold the same
/// ones or leave a word unknown.
#[test]
fn argv_equals_what_bash_passes_to_a_program() {
    let dir = tempfile::tempdir().unwrap();
    let show = dir.path().join("show");
    std::fs::write(
        &show,
        "#!/bin/sh\nfor word; do printf '%s\\0' \"$word\"; done\n",
    )
    .unwrap();
    std::fs::set_permissions(&show, std::fs::Permissions::from_mode(0o755)).unwrap();
    let run = |line: &str| {
        let output = std::process::Command::new("/bin/bash")
            .args(["--norc", "--noprofile", "-c", line])
            .current_dir(dir.path())
            .output()
            .unwrap();
        let text = String::from_utf8(output.stdout).unwrap();
        let mut words: Vec<_> = text.split('\0').map(str::to_owned).collect();
        words.pop();
        (output.status.success(), words)
    };

    let mut rng = Rng(0x5eed_0f_a_11ed);
    let (mut compared, mut complete) = (0, 0);
    for _ in 0..3000 {
        let mut line = String::new();
        if rng.chance(20) {
            line.push_str("A=1 B='2 3' ");
        }
        line.push_str("./show");
        for _ in 0..rng.below(5) + 1 {
            line.push_str(rng.pick(&[" ", " ", "  ", "\t", " \\\n "]));
            if rng.chance(8) {
                line.push_str(rng.pick(&["2>/dev/null ", "</dev/null ", "2>&1 "]));
            }
            for _ in 0..rng.below(3) + 1 {
                line.push_str(rng.pick(PIECES));
            }
        }
        // Such a word starts a comment.
        if line
            .replace("\\\n", "")
            .split_ascii_whitespace()
            .any(|word| word.starts_with('#'))
        {
            continue;
        }
        let report = scan(&line, dir.path(), dir.path(), Shell::Posix, TIME).unwrap();
        let Some(argv) = report.commands.first().and_then(|first| first.argv.clone()) else {
            continue;
        };
        let (ran, words) = run(&line);
        assert!(ran, "{line:?}");
        assert_eq!(report.commands.len(), 1, "{line:?}");
        assert_eq!(argv[0].as_deref(), Some("./show"), "{line:?}");
        compared += 1;
        complete += usize::from(argv.iter().all(Option::is_some));
        assert!(matches(&argv[1..], &words), "{line:?}: {argv:?}, {words:?}");
    }
    assert!(compared > 1500 && complete > 600, "{compared} {complete}");
}

/// Whether `argv` can stand for `words` when an unknown word is none, one or
/// several.
fn matches(argv: &[Option<String>], words: &[String]) -> bool {
    match argv.split_first() {
        None => words.is_empty(),
        Some((Some(word), rest)) => words.first() == Some(word) && matches(rest, &words[1..]),
        Some((None, rest)) => (0..=words.len()).any(|taken| matches(rest, &words[taken..])),
    }
}
