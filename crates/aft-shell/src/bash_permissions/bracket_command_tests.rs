use std::{collections::BTreeSet, path::Path};

use super::{
    heredoc, heredoc_args,
    scan::{parse_tree, scan_with_project_root},
    PermissionAsk, PermissionKind,
};

fn scan(line: &str, cwd: &Path) -> Vec<PermissionAsk> {
    scan_with_project_root(line, cwd, cwd)
}

fn assert_bash_patterns(asks: &[PermissionAsk], expected: &[&str]) {
    let mut actual = Vec::new();
    for ask in asks {
        assert!(!ask.unreadable, "{expected:?}: {asks:?}");
        if ask.kind == PermissionKind::Bash {
            actual.extend(ask.patterns.iter().map(String::as_str));
        }
    }
    actual.sort_unstable();
    let mut expected = expected.to_vec();
    expected.sort_unstable();
    assert_eq!(actual, expected, "{asks:?}");
}

fn bash_patterns(asks: &[PermissionAsk]) -> Option<BTreeSet<&str>> {
    asks.iter()
        .all(|ask| ask.kind == PermissionKind::Bash && !ask.unreadable)
        .then(|| {
            asks.iter()
                .flat_map(|ask| ask.patterns.iter().map(String::as_str))
                .collect()
        })
}

#[test]
fn comparison_words_are_read_like_test() {
    let cwd = Path::new(".");
    let mut failures = Vec::new();
    for (prefix, words) in [
        ("", r#""a" \> "b""#),
        ("", r#""a" '>' "b""#),
        ("", r#""a" ">" "b""#),
        ("", r#""a" \< "b""#),
        ("", r#""a" '<' "b""#),
        ("", r#""a" "<" "b""#),
        ("", "2 -gt 1"),
        ("", "a = b"),
        ("", "a != b"),
        ("", r#"-z """#),
        ("", "-n a"),
        ("", "! -z a"),
        ("", "! ! -n a"),
        ("! ", "! -n a"),
        ("", "-n a -a -n b"),
        ("", "-n a -o -n b"),
        ("", r"\( -n a \)"),
        ("", "'(' -n a ')'"),
        ("", r"! \( -z a -o -z b \)"),
    ] {
        let bracket = format!("[ {words} ]");
        let test = format!("test {words}");
        for suffix in ["", " || echo x"] {
            let test_line = format!("{prefix}{test}{suffix}");
            let bracket_line = format!("{prefix}{bracket}{suffix}");
            let control = scan(&test_line, cwd);
            let actual = scan(&bracket_line, cwd);
            let Some(control_patterns) = bash_patterns(&control) else {
                failures.push(format!("unreadable control {test_line}: {control:?}"));
                continue;
            };
            let canonical_args = control_patterns
                .iter()
                .filter(|pattern| **pattern != test)
                .find_map(|pattern| pattern.strip_prefix("test "))
                .unwrap_or(words);
            let canonical_bracket = format!("[ {canonical_args} ']'");
            let mut expected = BTreeSet::from([bracket.as_str(), canonical_bracket.as_str()]);
            if !suffix.is_empty() {
                expected.insert("echo x");
            }
            if !control_patterns.contains(test.as_str())
                || bash_patterns(&actual).as_ref() != Some(&expected)
                || !actual
                    .iter()
                    .any(|ask| ask.patterns == [bracket.as_str()] && ask.always == ["[ *"])
            {
                failures.push(format!(
                    "{bracket_line}: {actual:?}; {test_line}: {control:?}"
                ));
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn issue_if_condition_keeps_the_branch_visible() {
    let condition = r#"[ "$N" \> "$END" ]"#;
    let line = format!("if {condition}; then break; fi");
    assert_bash_patterns(
        &scan(&line, Path::new(".")),
        &[condition, r#"[ "$N" '>' "$END" ']'"#, "break"],
    );
}

#[test]
fn real_output_redirects_are_checked_inside_and_after_the_bracket() {
    let cwd = Path::new("/workspace/project");
    for program in ["[", "test"] {
        for operands in ["a > /outside/output ]", "a ] > /outside/output"] {
            let line = format!("{program} {operands}");
            let asks = scan(&line, cwd);
            assert_bash_patterns(&asks, &[&line, &format!("{program} a ']'")]);
            assert!(
                asks.iter().any(|ask| {
                    ask.kind == PermissionKind::ExternalDirectory
                        && ask
                            .targets
                            .iter()
                            .any(|target| target.path.ends_with("outside/output"))
                }),
                "{line}: {asks:?}"
            );
        }
    }
}

#[test]
fn substitutions_in_brackets_are_checked() {
    let cwd = Path::new(".");
    for operands in [r#""$(echo marker)""#, "<(echo marker)"] {
        let line = format!("[ {operands} ]");
        assert_bash_patterns(
            &scan(&line, cwd),
            &[&line, &format!("[ {operands} ']'"), "echo marker"],
        );
    }
    let line = "[ $(echo marker) ]";
    let tree = parse_tree(line).expect("ordinary command parse");
    let (commands, _) = heredoc_args::permission_commands(tree.root_node()).unwrap();
    assert_eq!(
        commands
            .iter()
            .map(|node| &line[node.byte_range()])
            .collect::<Vec<_>>(),
        [line, "echo marker"]
    );
    // As with `test`, unquoted output could supply an unknown number of words.
    for line in [line, "test $(echo marker)"] {
        assert!(
            matches!(scan(line, cwd).as_slice(), [ask] if ask.unreadable && ask.patterns == ["*"])
        );
    }
}

#[test]
fn double_bracket_operators_are_not_redirects() {
    let cwd = Path::new(".");
    for line in [
        r#"[[ "a" > "/not/a/project/path" ]]"#,
        r#"[[ "a" < "/not/a/project/path" ]]"#,
        "[[ ( -n a ) ]]",
        "[[ -n a && -n b ]]",
        "[[ -n a || -n b ]]",
    ] {
        let asks = scan(line, cwd);
        assert_bash_patterns(&asks, &[line]);
        assert!(asks.iter().all(|ask| ask.kind == PermissionKind::Bash));
    }
    for line in [r#"[[ "a" \> "b" ]]"#, r#"[[ "a" '>' "b" ]]"#] {
        assert!(
            matches!(scan(line, cwd).as_slice(), [ask] if ask.unreadable && ask.patterns == ["*"])
        );
    }
}

#[test]
fn only_whole_command_heads_are_masked() {
    for line in [
        "ls [ab]*",
        "echo [",
        "echo ' [ ' \" [ \"",
        "echo \\[",
        "echo ok # [ not a command ]",
        "a[1]=x",
        "for item in [; do echo item; done",
        "case x in [ ) echo marker ;; esac",
        "cat <<'EOF'\n[ not a command ]\nEOF\n",
        "[[ ' [ ' == ' [ ' ]]",
    ] {
        let shape = |tree: Option<tree_sitter::Tree>| tree.map(|tree| tree.root_node().to_sexp());
        assert_eq!(
            shape(parse_tree(line)),
            shape(heredoc::parse_checked(line)),
            "{line}"
        );
    }

    let line = r#"echo ' [ '; [ "a" \> "b" ] || echo ["#;
    assert_bash_patterns(
        &scan(line, Path::new(".")),
        &["echo ' [ '", r#"[ "a" \> "b" ]"#, "[ a '>' b ']'", "echo ["],
    );
}

#[test]
fn repairing_a_bracket_command_never_accepts_a_parse_error() {
    let cwd = Path::new(".");
    for line in [r#"[ "a" \> "b" ] |"#, "if [ a > /outside/output ]; then"] {
        assert!(parse_tree(line).is_none(), "{line}");
        assert!(
            matches!(scan(line, cwd).as_slice(), [ask] if ask.unreadable && ask.patterns == ["*"])
        );
    }
}
