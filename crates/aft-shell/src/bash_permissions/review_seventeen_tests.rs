//! Locale strings and literal dollar signs in shell words.

use super::{
    executable_case::ExecutableNames,
    indirect::ShellSyntax,
    token_boundaries_tests::{assert_programs_with_names, assert_unreadable},
};

#[test]
fn locale_string_after_word_text_is_unreadable() {
    assert_unreadable(r#"echo x$"msg""#);
}

#[test]
fn adjacent_locale_strings_are_unreadable() {
    assert_unreadable(r#"echo $"a"$"b""#);
}

#[test]
fn locale_string_in_printf_argument_is_unreadable() {
    assert_unreadable(r#"printf %s y$"z""#);
}

#[test]
fn standalone_locale_string_is_unreadable() {
    assert_unreadable(r#"echo $"a""#);
}

#[test]
fn literal_dollars_and_parameter_expansions_stay_readable() {
    let both = &[ShellSyntax::Bash, ShellSyntax::Posix];
    for names in [ExecutableNames::EXACT, ExecutableNames::WINDOWS] {
        for line in [
            r#"echo "$x""#,
            "echo x$",
            r#"echo '$"a"'"#,
            r#"echo "\$\"a\"""#,
        ] {
            assert_programs_with_names(line, both, &["echo"], names);
        }
    }
}
