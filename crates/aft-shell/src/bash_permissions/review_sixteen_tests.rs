//! Positions where a literal `time` can name either the keyword or the utility.

use super::{
    executable_case::ExecutableNames,
    indirect::ShellSyntax,
    token_boundaries_tests::{assert_programs_with_names, in_launch_modes},
};

const BASH: &[ShellSyntax] = &[ShellSyntax::Bash];
const BOTH: &[ShellSyntax] = &[ShellSyntax::Bash, ShellSyntax::Posix];
const NAMES: [ExecutableNames; 2] = [ExecutableNames::EXACT, ExecutableNames::WINDOWS];

macro_rules! ambiguous_time {
    ($($name:ident: $line:literal),+ $(,)?) => {$(
        #[test]
        fn $name() {
            for names in NAMES {
                in_launch_modes($line, BOTH, names, |asks| {
                    asks.iter().any(|ask| ask.unreadable)
                });
            }
        }
    )+};
}

ambiguous_time! {
    time_after_pipe: "echo a | time -o /dev/null printf sample",
    time_after_pipe_without_spaces: "echo a|time -o /dev/null printf sample",
    time_in_middle_of_pipeline: "echo a | time -o /dev/null printf sample | cat",
    time_append_after_pipe: "echo a | time -a printf sample",
    time_append_to_file_after_pipe: "echo a | time -a -o /dev/null printf sample",
    time_after_pipe_in_substitution: "echo $(echo a | time -o /dev/null printf sample)",
    time_after_pipe_in_function: "f() { echo a | time -o /dev/null printf sample; }; f",
    time_after_pipe_with_stderr: "echo a |& time -o /dev/null printf sample",
    time_after_pipe_and_newline: "echo a |\ntime -o /dev/null printf sample",
    time_after_pipe_in_nested_bash: "bash -c 'echo a | time -o /dev/null printf sample'",
    time_after_if: "if time -o /dev/null printf sample; then :; fi",
    time_after_while: "while time -o /dev/null printf sample; do break; done",
    time_after_until: "until time -o /dev/null printf sample; do break; done",
    time_after_elif: "if false; then :; elif time -o /dev/null printf sample; then :; fi",
    time_after_bang: "! time -o /dev/null printf sample",
    time_after_if_bang: "if ! time -o /dev/null printf sample; then :; fi",
    time_after_while_bang: "while ! time -o /dev/null printf sample; do break; done; :",
    time_in_case_arm: "case a in a) time -o /dev/null printf sample;; esac",
    time_append_in_case_arm: "case a in a) time -a printf sample;; esac",
    time_in_parenthesized_case_arm: "case a in (a) time -o /dev/null printf sample;; esac",
    time_append_after_until: "until time -a printf sample; do break; done",
    time_after_if_in_nested_bash: "bash -c 'if time -o /dev/null printf sample; then :; fi'",
    time_with_quoted_option_after_pipe: "echo a | time '-p' printf sample",
    time_with_repeated_option_after_pipe: "echo a | time -p -p printf sample",
}

#[test]
fn time_in_agreed_keyword_positions_keeps_keyword_operands() {
    for names in NAMES {
        for (line, expected) in [
            ("time -o f printf sample", &["time", "-o"][..]),
            ("true; time -o f printf sample", &["true", "time", "-o"]),
            ("true\ntime -o f printf sample", &["true", "time", "-o"]),
            ("true & time -o f printf sample", &["true", "time", "-o"]),
            ("true && time -o f printf sample", &["true", "time", "-o"]),
            ("false || time -o f printf sample", &["false", "time", "-o"]),
            (
                "echo a | { time -o f printf sample; }",
                &["echo", "time", "-o"],
            ),
            (
                "echo a | (time -o f printf sample)",
                &["echo", "time", "-o"],
            ),
            (
                "until true; do time -o f printf sample; done",
                &["true", "time", "-o"],
            ),
            (
                "if true; then time -o f printf sample; fi",
                &["true", "time", "-o"],
            ),
            (
                "if false; then :; else time -o f printf sample; fi",
                &["false", ":", "time", "-o"],
            ),
            ("echo $(time -o f printf sample)", &["echo", "time", "-o"]),
            ("echo `time -o f printf sample`", &["echo", "time", "-o"]),
            ("f() { time -o f printf sample; }; f", &["f", "time", "-o"]),
        ] {
            assert_programs_with_names(line, BASH, expected, names);
        }
    }
}

#[test]
fn time_in_ambiguous_positions_lists_shared_operands() {
    for names in NAMES {
        for (line, expected) in [
            ("time printf sample", &["time", "printf"][..]),
            ("echo a | time printf sample", &["echo", "time", "printf"]),
            (
                "echo a | time -p printf sample",
                &["echo", "time", "printf"],
            ),
        ] {
            assert_programs_with_names(line, BOTH, expected, names);
        }
        for line in [
            "echo a | time -- printf sample",
            "echo a | time -p -- printf sample",
        ] {
            assert_programs_with_names(line, BASH, &["echo", "time", "printf"], names);
            in_launch_modes(line, &[ShellSyntax::Posix], names, |asks| {
                asks.iter().any(|ask| ask.unreadable)
            });
        }
    }
}
