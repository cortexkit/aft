use std::fs;

use ast_grep_core::tree_sitter::LanguageExt;
use serde_json::json;

use super::{handle_ast_replace, render_diff};
use crate::ast_grep_lang::AstGrepLang;

fn assert_rewrite(
    lang: &str,
    file_name: &str,
    original: &str,
    pattern: &str,
    rewrite: &str,
    expected: &str,
    replacements: usize,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = fs::canonicalize(dir.path()).unwrap();
    let file = root.join(file_name);
    fs::write(&file, original).unwrap();
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root),
            format_on_edit: false,
            ..Default::default()
        },
    );
    let run = |dry_run| {
        let req = serde_json::from_value(json!({
            "id": if dry_run { "preview" } else { "apply" },
            "command": "ast_replace",
            "pattern": pattern,
            "rewrite": rewrite,
            "lang": lang,
            "paths": [file_name],
            "dry_run": dry_run,
        }))
        .unwrap();
        let response = handle_ast_replace(&req, &ctx);
        assert!(
            response.success,
            "{lang} {pattern} → {rewrite}: {response:?}"
        );
        assert_eq!(response.data["total_replacements"], replacements);
        response.data
    };

    let preview = run(true);
    assert_eq!(preview["files"][0]["syntax_valid"], true, "{preview}");
    assert_eq!(fs::read_to_string(&file).unwrap(), original);
    run(false);
    let applied = fs::read_to_string(&file).unwrap();
    assert_eq!(applied, expected, "{lang} {pattern} → {rewrite}");
    assert_eq!(
        preview["files"][0]["diff"],
        render_diff(original, &applied, &file)
    );
}

#[test]
fn variadic_layout_keeps_top_level_and_nested_call_indentation() {
    let original = "foo(\n  3,\n  4\n);\nfunction f() {\n  foo(\n    3,\n    4\n  );\n}\n";
    let expected = "bar(\n  3,\n  4\n);\nfunction f() {\n  bar(\n    3,\n    4\n  );\n}\n";
    assert_rewrite(
        "typescript",
        "calls.ts",
        original,
        "foo($$$ARGS)",
        "bar($$$ARGS)",
        expected,
        2,
    );
}

#[test]
fn variadic_layout_keeps_source_trivia_and_skips_nested_matches() {
    let original = concat!(
        "foo(\r\n\t/* ) before */\r\n\t\"[)]\",\r\n\tfoo(1),\r\n\t// ) after\r\n);\r\n",
        "foo();\r\nfoo(\r\n);\r\nfoo(1, 2);\r\nfoo(/* ) */);\r\n",
    );
    let expected = concat!(
        "bar(\r\n\t/* ) before */\r\n\t\"[)]\",\r\n\tfoo(1),\r\n\t// ) after\r\n);\r\n",
        "bar();\r\nbar(\r\n);\r\nbar(1, 2);\r\nbar(/* ) */);\r\n",
    );
    assert_rewrite(
        "typescript",
        "trivia.ts",
        original,
        "foo($$$ARGS)",
        "bar($$$ARGS)",
        expected,
        5,
    );
}

#[test]
fn variadic_layout_keeps_independent_captures_and_mixed_endings() {
    let original = "foo(\r\n  1,\n  2\r\n)[\n  3\r\n];\n";
    let expected = "bar(\r\n  1,\n  2\r\n)[\n  3\r\n];\n";
    assert_rewrite(
        "typescript",
        "mixed.ts",
        original,
        "foo($$$ARGS)[$$$INDEX]",
        "bar($$$ARGS)[$$$INDEX]",
        expected,
        1,
    );
}

#[test]
fn variadic_layout_keeps_a_braced_body() {
    assert_rewrite(
        "typescript",
        "body.ts",
        "function foo() {\n  first();\n  second();\n}\n",
        "function foo() {$$$BODY}",
        "function bar() {$$$BODY}",
        "function bar() {\n  first();\n  second();\n}\n",
        1,
    );
}

#[test]
fn variadic_layout_uses_the_old_fixer_outside_matching_pairs() {
    let args = "foo(\n  3,\n  4\n);\n";
    let body = "function foo() {\n  first();\n  second();\n}\n";
    for (original, pattern, rewrite) in [
        (args, "foo($$$ARGS)", "bar(ctx, $$$ARGS)"),
        (args, "foo($$$ARGS)", "[$$$ARGS]"),
        (args, "foo($$$ARGS)", "bar(\n    $$$ARGS\n)"),
        (args, "foo($$$ARGS)", "bar($$$ARGS); baz(ctx, $$$ARGS)"),
        (args, "foo($$$ARGS)", "bar($$$ARGS); baz($$$ARGS)"),
        (
            body,
            "function foo() { $$$BODY }",
            "function bar() {$$$BODY}",
        ),
        (
            body,
            "function foo() {$$$BODY}",
            "function bar() { $$$BODY }",
        ),
        (
            "foo(1,\n  3,\n  4,\n  2);\n",
            "foo(1,$$$ARGS,2)",
            "bar(1,$$$ARGS,2)",
        ),
    ] {
        // The unadorned upstream replacer is what the handler used before
        // preserving layout. Use one match so this control needs no edit merger.
        let lang = AstGrepLang::TypeScript;
        let compiled = lang.compile_pattern(pattern).unwrap();
        let ast = lang.ast_grep(original);
        let edits = ast.root().replace_all(&compiled, rewrite);
        let [edit] = edits.as_slice() else {
            panic!("expected one upstream edit for {pattern}")
        };
        let mut bytes = original.as_bytes().to_vec();
        bytes.splice(
            edit.position..edit.position + edit.deleted_length,
            edit.inserted_text.clone(),
        );
        let expected = String::from_utf8(bytes).unwrap();
        assert_rewrite(
            "typescript",
            "fallback.ts",
            original,
            pattern,
            rewrite,
            &expected,
            1,
        );
    }
}

#[test]
fn variadic_layout_keeps_valid_python_rust_and_go_calls() {
    for (lang, file, original, expected) in [
        (
            "python",
            "test.py",
            "def f():\n    foo(\n        3,\n        4,\n    )\n",
            "def f():\n    bar(\n        3,\n        4,\n    )\n",
        ),
        (
            "rust",
            "test.rs",
            "fn f() {\n    foo(\n        3,\n        4,\n    );\n}\n",
            "fn f() {\n    bar(\n        3,\n        4,\n    );\n}\n",
        ),
        (
            "go",
            "test.go",
            "package p\n\nfunc f() {\n\tfoo(\n\t\t3,\n\t\t4,\n\t)\n}\n",
            "package p\n\nfunc f() {\n\tbar(\n\t\t3,\n\t\t4,\n\t)\n}\n",
        ),
    ] {
        assert_rewrite(
            lang,
            file,
            original,
            "foo($$$ARGS)",
            "bar($$$ARGS)",
            expected,
            1,
        );
    }
}
