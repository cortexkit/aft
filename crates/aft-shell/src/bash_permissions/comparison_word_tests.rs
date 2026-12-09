//! Bare `==` and `=~` arguments of a simple command (`echo ==`,
//! `echo a == b`). Bash passes both as literal words. tree-sitter-bash reads
//! them as comparison operators, which either fails the parse or produces an
//! operator node among the arguments. These lines must read as the command
//! bash runs, while any shape where the grammar and bash split the line
//! differently stays unreadable.

use super::{
    indirect::ShellSyntax,
    scan::{scan_with_project_root, scan_with_syntax, UNKNOWN_CWD_PERMISSION_REASON},
    PermissionAsk, PermissionKind,
};

fn asks(command: &str) -> Vec<PermissionAsk> {
    let project = tempfile::tempdir().unwrap();
    scan_with_syntax(
        command,
        project.path(),
        project.path(),
        None,
        ShellSyntax::Bash,
    )
}

fn unreadable(asks: &[PermissionAsk]) -> bool {
    matches!(asks, [ask] if ask.unreadable && ask.patterns == ["*"])
}

/// Whether the scan read `command` and reported each of `commands` as its own
/// rule pattern, every bash ask matching `deny` when one is given.
fn reads_as(asks: &[PermissionAsk], commands: &[&str], deny: Option<&str>) -> bool {
    let bash: Vec<_> = asks
        .iter()
        .filter(|ask| ask.kind == PermissionKind::Bash)
        .collect();
    let deny = deny.map(|deny| glob::Pattern::new(deny).unwrap());
    asks.iter().all(|ask| !ask.unreadable)
        && commands.iter().all(|command| {
            bash.iter()
                .any(|ask| ask.patterns.iter().any(|pattern| pattern == command))
        })
        && deny.is_none_or(|deny| {
            bash.iter()
                .any(|ask| ask.patterns.iter().any(|pattern| deny.matches(pattern)))
        })
}

#[test]
fn issue_table_rows_read_like_bash() {
    let mut failures = Vec::new();
    for (command, readable, deny) in [
        // Parse failures before the repair.
        ("echo ==", true, "echo *"),
        ("echo x -- ==", true, "echo *"),
        ("echo =~", true, "echo *"),
        (r#"printf "%s\n" =="#, true, "printf *"),
        // Operator nodes among the arguments.
        ("echo a == b", true, "echo *"),
        ("test a == a", true, "test *"),
        // A `>` with no target is a syntax error in bash too.
        ("echo ==>", false, "echo *"),
        // Controls that already read.
        ("echo '=='", true, "echo *"),
        ("echo ===", true, "echo *"),
        ("echo !=", true, "echo *"),
        ("echo =", true, "echo *"),
        // The shell passes `==` as an argument to `[`, not a comparison
        // operator. The builtin can reject its argv without a shell parse error.
        ("[ a == ]", true, "[[] *"),
        ("[ 1 == 1 ]", true, "[[] *"),
        ("[[ a == a ]]", true, "[[][[] *"),
    ] {
        let asks = asks(command);
        let ok = if readable {
            reads_as(&asks, &[command], Some(deny))
        } else {
            unreadable(&asks)
        };
        if !ok {
            failures.push(format!("{command}: {asks:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn bare_comparison_words_keep_every_command_visible() {
    let mut failures = Vec::new();
    for (command, commands, deny) in [
        ("echo ==; echo done", &["echo ==", "echo done"][..], None),
        (
            "echo == && rm -rf build",
            &["echo ==", "rm -rf build"],
            Some("rm *"),
        ),
        (
            "echo == | grep -v x",
            &["echo ==", "grep -v x"],
            Some("grep *"),
        ),
        ("echo == >out.txt", &["echo == >out.txt"], None),
        ("echo ==  # note", &["echo =="], None),
        ("echo =~|cat", &["echo =~", "cat"], None),
        ("(echo ==)", &["echo =="], None),
        (
            "echo \"$(echo ==)\"",
            &["echo ==", "echo \"$(echo ==)\""],
            None,
        ),
        ("echo a == b ==", &["echo a == b =="], None),
        ("echo =~ ==", &["echo =~ =="], None),
        ("echo a =~ b", &["echo a =~ b"], None),
        // `==` inside the string is followed by another word, so only the
        // last `==` is rewritten.
        ("echo \"a == b\" ==", &["echo \"a == b\" =="], None),
        ("echo ==\necho done", &["echo ==", "echo done"], None),
        // The grammar alone would take the next line's first word as the
        // operand and hide that command.
        (
            "echo == \nrm -rf build",
            &["echo ==", "rm -rf build"],
            Some("rm *"),
        ),
        (
            "echo a == \nrm -rf build",
            &["echo a ==", "rm -rf build"],
            Some("rm *"),
        ),
        (
            "echo == # note\nrm -rf build",
            &["rm -rf build"],
            Some("rm *"),
        ),
    ] {
        let asks = asks(command);
        if !reads_as(&asks, commands, deny) {
            failures.push(format!("{command:?}: {asks:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn shapes_where_bash_splits_the_line_differently_stay_unreadable() {
    let mut failures = Vec::new();
    for command in [
        // Bash joins the continuation; the grammar's operand reading is not
        // checked across it.
        "echo == \\\nrm",
        // A `regex` operand runs past blanks and `;` to the closing bracket.
        "{ echo == x; rm -rf build; }",
        // The checked parse refuses the `regex` token the grammar reads
        // before `)`.
        "echo \"$(echo == b)\"",
        "echo \"$(echo == b; rm -rf build)\"",
        "echo \"$(echo == b c)\"",
        // Bash reads `2>&1` as a redirect, the grammar as operand and redirect.
        "echo == 2>&1",
        // `==\r` is one word to bash.
        "echo ==\r",
        // Comparisons inside conditions keep their own rules.
        "[[ a == ]]",
        "(( a == ))",
    ] {
        let asks = asks(command);
        if !unreadable(&asks) {
            failures.push(format!("{command:?}: {asks:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn incomplete_arithmetic_comparisons_stay_unreadable() {
    // Bash can evaluate `x` before reporting the incomplete comparison, so
    // parser recovery must not turn these into commands with a literal `==`.
    for command in [
        "((x ==))",
        "echo $((x ==))",
        "echo ${v:(x ==)}",
        // Array subscripts evaluate arithmetic; the scanner only reads integer indexes.
        "echo ${a[(x ==)]}",
        // `let` evaluates its arguments as arithmetic without any `$((…))` wrapper.
        "let x ==",
    ] {
        let asks = asks(command);
        assert!(unreadable(&asks), "{command}: {asks:?}");
    }
}

/// A bare `==` is a relative path for a file command, so after an unknown
/// directory change it still needs a known base.
#[test]
fn bare_comparison_words_stay_in_argv() {
    let project = tempfile::tempdir().unwrap();
    let root = project.path().display();
    for command in [
        format!("cd \"$TARGET\" && rm {root}/a == {root}/b"),
        format!("cd \"$TARGET\" && rm {root}/a =~ {root}/b"),
        format!("cd \"$TARGET\" && rm {root}/a =="),
    ] {
        let asks = scan_with_project_root(&command, project.path(), project.path());
        assert!(
            asks.iter().any(
                |ask| ask.reason.as_deref() == Some(UNKNOWN_CWD_PERMISSION_REASON)
                    && ask.patterns == [command.as_str()]
            ),
            "{command}: {asks:?}"
        );
    }
}
