use std::path::Path;

use super::{indirect::ShellSyntax, scan::scan_with_syntax, PermissionKind};

#[test]
fn bare_comparison_words_keep_their_host_rule_patterns() {
    let cwd = Path::new(".");
    let mut failures = Vec::new();
    for (command, readable, deny) in [
        ("echo ==", true, "echo *"),
        ("echo x -- ==", true, "echo *"),
        ("echo =~", true, "echo *"),
        ("echo ==>", false, "echo *"),
        (r#"printf "%s\n" =="#, true, "printf *"),
        ("echo '=='", true, "echo *"),
        ("echo ===", true, "echo *"),
        ("echo !=", true, "echo *"),
        ("echo =", true, "echo *"),
        ("echo a == b", true, "echo *"),
        ("[ 1 == 1 ]", true, "[[] *"),
        ("[[ a == a ]]", true, "[[][[] *"),
        ("test a == a", true, "test *"),
    ] {
        let asks = scan_with_syntax(command, cwd, cwd, None, ShellSyntax::Bash);
        let expected = if readable { command } else { "*" };
        let deny = glob::Pattern::new(deny).unwrap();
        if !matches!(asks.as_slice(), [ask] if ask.kind == PermissionKind::Bash
            && ask.unreadable != readable
            && ask.patterns == [expected]
            && deny.matches(&ask.patterns[0]) == readable)
        {
            failures.push(format!("{command}: {asks:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
