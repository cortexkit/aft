//! Meta variables in languages whose identifiers can't contain `$`: the search
//! finds the code, and the substitute character that the pattern parser uses
//! never gets into a rewritten file.

use serde_json::json;

use crate::config::Config;
use crate::parser::TreeSitterProvider;
use crate::protocol::RawRequest;

const GO: &str = r#"package p

// 5µs costs $1
type Server struct { addr string }

func plain(a int) { fetch(a, "µs $HOME") }

func one(b int) error { return fetch(b, "$B") }

func two(c int) (int, error) { return 1, nil }

func (s *Server) Close(d int) { µd := d; fetch(µd, `µ$D`) }
"#;

const ZIG: &str = r#"const unit = "µs $HOME";

fn plain(a: i32) void { fetch(a, "$A µ"); }

pub fn one(_x: i32) i32 { return _x; }
"#;

/// Searches for `pattern`, then replaces it, in one file that holds `source`.
/// The file must end as `source` with each `changes` pair applied.
fn check(lang: &str, source: &str, pattern: &str, rewrite: &str, changes: &[(&str, &str)]) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let file = root.join(format!("sample.{lang}"));
    std::fs::write(&file, source).unwrap();
    let ctx = crate::test_context(
        Box::new(TreeSitterProvider::new()),
        Config {
            project_root: Some(root),
            format_on_edit: false,
            ..Config::default()
        },
    );
    let request = |command: &str| -> RawRequest {
        serde_json::from_value(json!({
            "id": command, "command": command, "lang": lang,
            "pattern": pattern, "rewrite": rewrite, "dry_run": false,
        }))
        .unwrap()
    };

    let found = super::ast_search::handle_ast_search(&request("ast_search"), &ctx);
    assert_eq!(
        found.data["total_matches"],
        changes.len(),
        "{lang}: {pattern}: {}",
        found.data
    );

    let replaced = super::ast_replace::handle_ast_replace(&request("ast_replace"), &ctx);
    assert!(replaced.success, "{lang}: {pattern}: {}", replaced.data);
    let mut expected = source.to_string();
    for (from, to) in changes {
        assert_eq!(expected.matches(from).count(), 1, "{from}");
        expected = expected.replace(from, to);
    }
    assert_eq!(
        std::fs::read_to_string(&file).unwrap(),
        expected,
        "{lang}: {pattern} -> {rewrite}"
    );
}

#[test]
fn ast_search_and_replace_bind_meta_variables_in_go() {
    check(
        "go",
        GO,
        "fetch($X, $Y)",
        "load($Y, $X)",
        &[
            (r#"fetch(a, "µs $HOME")"#, r#"load("µs $HOME", a)"#),
            (r#"fetch(b, "$B")"#, r#"load("$B", b)"#),
            ("fetch(µd, `µ$D`)", "load(`µ$D`, µd)"),
        ],
    );
    check(
        "go",
        GO,
        "func $NAME($$$ARGS) { $$$BODY }",
        "func $NAME(ctx Context, $$$ARGS) { $$$BODY }",
        &[("plain(a int)", "plain(ctx Context, a int)")],
    );
    // `$RET` stands for one result or for a parenthesised list of them.
    check(
        "go",
        GO,
        "func $NAME($$$ARGS) $RET { $$$BODY }",
        "func $NAME(ctx Context, $$$ARGS) $RET { $$$BODY }",
        &[
            ("one(b int)", "one(ctx Context, b int)"),
            ("two(c int)", "two(ctx Context, c int)"),
        ],
    );
    check(
        "go",
        GO,
        "func $NAME($$$ARGS) ($A, $B) { $$$BODY }",
        "func $NAME($$$ARGS) ($A, bool, $B) { $$$BODY }",
        &[("(int, error)", "(int, bool, error)")],
    );
    check(
        "go",
        GO,
        "func ($R $T) $NAME($$$ARGS) { $$$BODY }",
        "func ($R $T) $NAME(ctx Context, $$$ARGS) { $$$BODY }",
        &[("Close(d int)", "Close(ctx Context, d int)")],
    );
    check(
        "go",
        GO,
        "type $NAME struct { $FIELD $TYPE }",
        "type $NAME struct { $FIELD, name $TYPE }",
        &[("{ addr string }", "{ addr, name string }")],
    );
}

#[test]
fn ast_search_and_replace_bind_meta_variables_in_zig() {
    check(
        "zig",
        ZIG,
        "fetch($X, $Y)",
        "load($Y, $X)",
        &[(r#"fetch(a, "$A µ")"#, r#"load("$A µ", a)"#)],
    );
    check(
        "zig",
        ZIG,
        "pub fn $NAME($$$ARGS) $RET { $$$BODY }",
        "fn $NAME($$$ARGS) $RET { $$$BODY }",
        &[("pub fn one", "fn one")],
    );
}
