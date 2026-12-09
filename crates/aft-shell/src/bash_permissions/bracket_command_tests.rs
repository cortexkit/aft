use std::path::Path;

use super::{scan::scan_with_project_root, PermissionAsk, PermissionKind};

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
            let expected = if suffix.is_empty() {
                vec![bracket.as_str()]
            } else {
                vec![bracket.as_str(), "echo x"]
            };
            if control.iter().any(|ask| ask.unreadable)
                || actual.iter().any(|ask| {
                    ask.unreadable
                        || ask.kind != PermissionKind::Bash
                        || ask.patterns.iter().any(|p| {
                            !expected.contains(&p.as_str())
                                || (p == &bracket && ask.always != ["[ *"])
                        })
                })
                || !expected
                    .iter()
                    .all(|pattern| actual.iter().any(|ask| ask.patterns == [*pattern]))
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
    assert_bash_patterns(&scan(&line, Path::new(".")), &[condition, "break"]);
}

#[test]
fn real_output_redirects_are_checked_inside_and_after_the_bracket() {
    let project = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let target = outside.path().join("output");
    for program in ["[", "test"] {
        for operands in ["a > TARGET ]", "a ] > TARGET"] {
            let operands = operands.replace("TARGET", &format!("'{}'", target.display()));
            let line = format!("{program} {operands}");
            let asks = scan(&line, project.path());
            assert_bash_patterns(&asks, &[&line]);
            assert!(
                asks.iter()
                    .any(|ask| ask.kind == PermissionKind::ExternalDirectory),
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
        assert_bash_patterns(&scan(&line, cwd), &[&line, "echo marker"]);
    }
    let line = "[ $(echo marker) ]";
    let tree = super::scan::parse_tree(line).expect("ordinary command parse");
    let (commands, _) = super::heredoc_args::permission_commands(tree.root_node()).unwrap();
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
