//! Comment boundaries and the distinction between the `time` keyword and utility.

use super::{
    executable_case::ExecutableNames,
    indirect::ShellSyntax,
    token_boundaries_tests::{assert_programs_with_names, assert_unreadable, in_launch_modes},
    PermissionKind,
};

const BASH: &[ShellSyntax] = &[ShellSyntax::Bash];
const POSIX: &[ShellSyntax] = &[ShellSyntax::Posix];
const BOTH: &[ShellSyntax] = &[ShellSyntax::Bash, ShellSyntax::Posix];
const NAMES: [ExecutableNames; 2] = [ExecutableNames::EXACT, ExecutableNames::WINDOWS];

#[test]
fn comment_after_closing_test_or_group_word_is_unreadable() {
    for line in [
        "[ a ]#; :",
        "[ a ]#|| :",
        "[ a ]#& :",
        "[ a ]#| :",
        "[ a]# ] && :",
        "[ -n a]# ] && :",
        "[[ -n ]]# ]] && :",
        "{ :; }#; :; }",
        "{ :; }#\n:\n}",
    ] {
        assert_unreadable(line);
    }
}

#[test]
fn comments_and_hashes_inside_words_stay_readable() {
    for names in NAMES {
        for line in [
            "# introductory comment\nprintf sample",
            "printf sample # comment",
            "printf sample\t# comment",
            "printf sample;# comment",
            "(printf sample)# comment",
        ] {
            assert_programs_with_names(line, BOTH, &["printf"], names);
        }

        for line in [
            "echo }#; true",
            "echo ]#; true",
            "echo ${x}#; true",
            "echo $x#; true",
            "echo $(echo a)#; true",
            "echo `echo a`#; true",
            "echo $((1))#; true",
            "echo \"a\"#; true",
            "echo 'a'#; true",
            "{ echo a}#; true; }",
        ] {
            assert_programs_with_names(line, BOTH, &["echo", "true"], names);
        }
        assert_programs_with_names("cat <<<a#; true", BASH, &["cat", "true"], names);
        assert_programs_with_names("[[ -n a]]# ]] && true", BASH, &["[[", "true"], names);
    }
}

#[test]
fn delegated_time_reports_the_original_permission_spelling() {
    let line = "env time -p printf sample";
    let expected = [line, "time -p printf sample", "printf sample"];
    for names in NAMES {
        in_launch_modes(line, BOTH, names, |asks| {
            let patterns: Vec<_> = asks
                .iter()
                .flat_map(|ask| ask.patterns.iter().map(String::as_str))
                .collect();
            !asks.iter().any(|ask| ask.unreadable) && patterns == expected
        });
    }
}

#[test]
fn external_time_lists_the_utility_after_shared_options() {
    for line in [
        r"\time -o /dev/null printf %s sample",
        "'time' -o /dev/null printf %s sample",
        "command time -o /dev/null printf %s sample",
        "env time -o /dev/null printf %s sample",
        "nohup time -o /dev/null printf %s sample",
        r"sh -c '\time -o /dev/null printf %s sample'",
        r"\time -a -o /dev/null printf %s sample",
        r"\time -a -o timing.log printf %s sample",
        r"\time -apo/dev/null -- printf %s sample",
        r"\time -p printf %s sample",
        "/usr/bin/time -o /dev/null printf %s sample",
        "TERM=xterm time -o /dev/null printf %s sample",
        "> /dev/null time -o /dev/null printf %s sample",
    ] {
        assert_timed_resource(line, BOTH, "printf %s sample", &NAMES);
    }
    assert_timed_resource(
        "Time.EXE -o /dev/null printf %s sample",
        BOTH,
        "printf %s sample",
        &[ExecutableNames::WINDOWS],
    );
}

#[test]
fn external_time_refuses_options_not_shared_by_gnu_and_macos() {
    for line in [
        r"\time -f %e printf %s sample",
        "'time' -f%e printf %s sample",
        "/usr/bin/time -l printf %s sample",
        "'time' -h printf %s sample",
        "command time --output=/dev/null printf %s sample",
        "env time --help printf %s sample",
    ] {
        assert_unreadable(line);
    }
}

#[test]
fn bare_time_respects_the_shell_syntax() {
    let dash_o = "time -o /dev/null printf %s sample";
    assert_timed_resource(dash_o, BASH, "-o /dev/null printf %s sample", &NAMES);
    for names in NAMES {
        for line in [dash_o, "time '-p' printf %s sample", "time cd /; pwd"] {
            in_launch_modes(line, POSIX, names, |asks| {
                asks.iter().any(|ask| ask.unreadable)
            });
        }
    }
    assert_unreadable("sh -c 'time -o /dev/null printf %s sample'");
    assert_timed_resource("time -p printf %s sample", BOTH, "printf %s sample", &NAMES);
    assert_timed_resource("time printf %s sample", BOTH, "printf %s sample", &NAMES);
}

fn assert_timed_resource(
    line: &str,
    syntaxes: &[ShellSyntax],
    expected: &str,
    names: &[ExecutableNames],
) {
    for &names in names {
        in_launch_modes(line, syntaxes, names, |asks| {
            let commands = asks
                .iter()
                .filter(|ask| ask.kind == PermissionKind::Bash && ask.reason.is_none())
                .flat_map(|ask| &ask.patterns);
            !asks.iter().any(|ask| ask.unreadable)
                && commands.clone().any(|pattern| pattern == expected)
                && !commands
                    .filter(|pattern| pattern.starts_with('-') || pattern.starts_with("printf "))
                    .any(|pattern| pattern != expected)
        });
    }
}
